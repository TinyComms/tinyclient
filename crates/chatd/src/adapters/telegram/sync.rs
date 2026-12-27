//! What is asked of Telegram: who we are, the chats and their folders, a page of history, a
//! forum's topics, a channel's sponsored message. Everything goes to the store as it is read.

use super::content::{self, Mapped, Want};
use super::filing::{self, Cursor, Facts, Filed};
use super::peers::{is_replies, thread_id, CallFlags, Known, Who};
use super::wire::{self, Fault};
use super::{live, presence, Account, PAGE};
use crate::store::{ConversationRow, Filing, PreviewLine, preview_text};
use grammers_tl_types as tl;
use protocol::{CallSupport, Capabilities, Card, ConversationKind, EmojiScope, MediaFile, MediaKind, Message, Relation, ReplyTo, Span, Special, Style, Watching};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::mpsc::{Receiver, channel};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Pages of the main list read at sign-on, a hundred chats each: the newest 500. The rest are
/// read a page at a time as the list is scrolled to the end of what is loaded.
const DIALOG_PAGES: usize = 5;
const ARCHIVE_PAGES: usize = 1;
/// How close to the end of the loaded list a row on screen asks for the next page.
const NEAR_END: usize = 30;
/// Topics read when a forum is opened.
const TOPICS: i32 = 50;
/// A `HistoryAfter` for the same place is not asked again within this long.
const AFTER_FRESH: Duration = Duration::from_secs(60);
/// Where a comments thread writes through, held for the connection: capped, as everything
/// the account holds while it lives.
const DISCUSSIONS: usize = 32;
/// Telegram's own rule: a channel's sponsored messages are asked again at most this often.
const ADS_FRESH: Duration = Duration::from_secs(300);
/// Rows whose newest message is fetched for one `Previews`, and the pause between them.
const PREVIEWS: usize = 20;
const PREVIEW_PACE: Duration = Duration::from_secs(1);
/// Cap the number of requests needed to isolate bad peers in the reconnect batch.
const MEMBERSHIP_BATCH_REQUESTS: usize = 24;
const UNREAD_CHECK_PAGE: u32 = 100;
const UNREAD_CHECK_CURSOR: &str = "membership:unread-cursor";
const UNREAD_CHECK_PAUSE: Duration = Duration::from_secs(2);
/// Telegram's own account, which sends login codes.
pub(super) const SERVICE: i64 = 777_000;

fn now() -> i64 {
    crate::hub::now()
}

/// Whether a chat's own setting, or the default for its kind, silences it.
fn muted(account: &Account, who: Who, settings: &tl::enums::PeerNotifySettings) -> bool {
    let tl::enums::PeerNotifySettings::Settings(settings) = settings;
    match settings.mute_until {
        Some(until) => filing::mute_holds(until),
        None => {
            let broadcast = account.dir().get(who).is_some_and(|known| known.broadcast);
            let kind = match who {
                Who::User(_) => 0,
                Who::Channel(_) if broadcast => 2,
                _ => 1,
            };
            account.live().muted[kind]
        }
    }
}

pub(super) fn is_muted(account: &Account, who: Who, settings: &tl::enums::PeerNotifySettings) -> bool {
    muted(account, who, settings)
}

/// What kind of row a peer is.
fn kind(who: Who, known: &Known) -> ConversationKind {
    match who {
        who if is_replies(who) => ConversationKind::Group,
        Who::User(_) => ConversationKind::Direct,
        Who::Group(_) => ConversationKind::Group,
        Who::Channel(_) if known.forum => ConversationKind::Forum,
        Who::Channel(_) if known.broadcast => ConversationKind::Channel,
        Who::Channel(_) => ConversationKind::Group,
    }
}

/// A chat's row. Telegram has no Spaces: the row has none, and its filing is the caller's.
fn row(account: &Account, who: Who, known: &Known) -> ConversationRow {
    let mut row = ConversationRow::new(who.text(), kind(who, known), known.name.clone());
    row.avatar = known.avatar();
    row.read_only = known.read_only;
    row.rights = if matches!(who, Who::User(_)) {
        protocol::ConversationRights {
            pin: !known.read_only,
            delete_others: !known.read_only && who != Who::User(SERVICE),
            ..protocol::ConversationRights::default()
        }
    } else {
        known.rights
    };
    row.mark = known.mark;
    row.bot = known.bot;
    // People, bots, groups and the service chat are the Inbox's; a broadcast channel only when
    // the user stars it.
    row.listed = !(matches!(who, Who::Channel(_)) && known.broadcast);
    match who {
        who if is_replies(who) => {
            row.title = "Replies".to_owned();
            row.read_only = true;
            row.bot = false;
            row.call = other_call();
        }
        Who::User(id) if id == account.me => {
            // Saved Messages: the user's own notes, with no presence and no call.
            row.title = "Saved Messages".to_owned();
            row.special = Special::Saved;
        }
        Who::User(SERVICE) => {
            // Telegram's own account: read-only, never a call.
            row.special = Special::Service;
            row.read_only = true;
            row.peer = Some(who.text());
        }
        Who::User(_) => {
            row.peer = Some(who.text());
            // Calls are a later stage: until then a person's call opens in Telegram's own app,
            // gated by the full profile's call flags once fetched.
            let call = user_call(known.bot, known.deleted, known.call_flags);
            row.call = call.support;
            row.call_video = call.video;
            if known.voice_forbidden == Some(true) {
                row.voice_notes_forbidden = if known.name.is_empty() {
                    "This person doesn't accept voice and video messages.".to_owned()
                } else {
                    format!("{} doesn't accept voice and video messages.", known.name)
                };
            }
        }
        Who::Group(_) | Who::Channel(_) => {
            if !known.broadcast && known.voice_banned {
                row.voice_notes_forbidden = "Voice and video messages aren't allowed in this group.".to_owned();
            }
            let live_call = {
                let live = account.live();
                if live.group_calls.is_live(who) {
                    true
                } else if live.group_calls.has_call(who) {
                    false
                } else {
                    known.call_active && known.call_not_empty
                }
            };
            row.call = if live_call { CallSupport::Native } else { CallSupport::None };
        }
    }
    row
}

/// Records a conversation the store does not have yet: a chat that was not among those read at
/// sign-on, a person the user is about to write to. True once it is there.
pub(super) fn ensure_row(account: &Account, who: Who, topic: Option<i32>) -> bool {
    if !member(account, who) {
        return false;
    }
    let id = match topic {
        Some(topic) => thread_id(who, topic),
        None => who.text(),
    };
    if matches!(account.ctx.known(&id), Ok(Some(_))) {
        return true;
    }
    if account.input(who).is_err() && !is_replies(who) && !matches!(who, Who::Group(_)) {
        return false;
    }
    let Some(known) = account.dir().get(who).cloned().or_else(|| is_replies(who).then(Known::default)) else {
        return false;
    };
    let fresh = |account: &Account| {
        let mut fresh = row(account, who, &known);
        let filing = {
            let mut live = account.live();
            if !live.filed.facts.contains_key(&who) {
                live.filed.note(who, Facts::default());
            }
            live.filed.filing(who, &known)
        };
        fresh.filing = Some(filing);
        fresh
    };
    if topic.is_none() {
        return account.ctx.conversation(&fresh(account)).is_ok();
    }
    // A topic nobody has listed yet: the forum is asked once, and a topic it does not list (a
    // new one, heard of before its row) is recorded under a plain name until it does.
    if !matches!(account.ctx.known(&who.text()), Ok(Some(_))) && account.ctx.conversation(&fresh(account)).is_err() {
        return false;
    }
    let _ = topics(account, who);
    if matches!(account.ctx.known(&id), Ok(Some(_))) {
        return true;
    }
    let mut thread = ConversationRow::new(id, ConversationKind::Thread, "Topic");
    thread.parent = Some(who.text());
    thread.root = topic.map(|topic| topic.to_string());
    account.ctx.conversation(&thread).is_ok()
}

/// Records a non-member public channel or group as a read-only preview row outside the sidebar.
/// Never subscribes or joins. True once the row is in the store.
pub(super) fn ensure_preview_row(account: &Account, who: Who) -> bool {
    if member(account, who) {
        return ensure_row(account, who, None);
    }
    if !matches!(who, Who::Channel(_)) {
        return false;
    }
    let id = who.text();
    if matches!(account.ctx.known(&id), Ok(Some(_))) {
        return true;
    }
    if account.input(who).is_err() {
        return false;
    }
    let Some(known) = account.dir().get(who).cloned() else {
        return false;
    };
    let mut fresh = row(account, who, &known);
    fresh.joined = false;
    fresh.read_only = true;
    fresh.listed = false;
    account.ctx.conversation(&fresh).is_ok()
}

/// Records a public chat a `t.me` link named, without joining it. A row already stored is left
/// as it is. A person is a normal chat. A group or channel we have not joined is a preview:
/// readable, absent from the inbox, not a membership.
pub(super) fn preview(account: &Account, who: Who) -> Result<Option<String>, Fault> {
    let id = who.text();
    if super::secret::is_row(&id) {
        return Ok(None);
    }
    if let Some(stored) = account.ctx.known(&id).map_err(|err| Fault::Net(err.to_string()))? {
        return Ok(Some(stored.title));
    }
    let Some(known) = account.dir().get(who).cloned() else {
        return Ok(None);
    };
    let mut fresh = row(account, who, &known);
    if !matches!(who, Who::User(_)) && known.member != Some(true) {
        fresh.joined = false;
        fresh.read_only = true;
        fresh.listed = false;
    }
    account.ctx.conversation(&fresh).map_err(|err| Fault::Net(err.to_string()))?;
    Ok(Some(fresh.title))
}

/// A group or channel was renamed, or its picture or our rights in it changed. Its filing is
/// left as stored.
pub(super) fn refresh_row(account: &Account, who: Who) {
    let Some(known) = account.dir().get(who).cloned() else {
        return;
    };
    if known.member == Some(false) {
        if matches!(account.ctx.known(&who.text()), Ok(Some(stored)) if !stored.joined) {
            return;
        }
        remove_chat(account, who);
        return;
    }
    let Ok(Some(stored)) = account.ctx.known(&who.text()) else {
        return;
    };
    let mut fresh = row(account, who, &known);
    fresh.position = stored.position;
    fresh.topic = stored.topic;
    let _ = account.ctx.conversation(&fresh);
}

/// A group is allowed to count unread only when Telegram has confirmed membership.
/// Knowing its access hash is enough to read comments, but says nothing about membership.
pub(super) fn member(account: &Account, who: Who) -> bool {
    membership(account, who) == Some(true)
}

pub(super) fn membership(account: &Account, who: Who) -> Option<bool> {
    if matches!(who, Who::User(_)) {
        return Some(true);
    }
    account.dir().get(who).and_then(|known| known.member)
}

pub(super) fn message_peer(message: &tl::enums::Message) -> Option<Who> {
    match message {
        tl::enums::Message::Message(message) => Some(Who::of(&message.peer_id)),
        tl::enums::Message::Service(message) => Some(Who::of(&message.peer_id)),
        tl::enums::Message::Empty(_) => None,
    }
}

/// The dialog supplies counts, read position, archive and notification settings before any
/// held messages are written. Its top message is the boundary of that unread snapshot.
pub(super) fn recover_live_chat(account: &Account, who: Who) -> Result<Option<i32>, Fault> {
    if membership(account, who) == Some(false) {
        return Ok(None);
    }
    let peer = match account.input(who) {
        Ok(peer) => peer,
        Err(_) => {
            let username = account.dir().get(who).map(|known| known.handle.clone()).filter(|name| !name.is_empty());
            if let Some(username) = username {
                let request = tl::functions::contacts::ResolveUsername { username, referer: None };
                match wire::call(account.wire.as_ref(), &request) {
                    Ok(tl::enums::contacts::ResolvedPeer::Peer(found)) if Who::of(&found.peer) == who => {
                        account.learn(&found.users, &found.chats);
                    }
                    Err(fault) if !fault.is("USERNAME_NOT_OCCUPIED") && !fault.is("USERNAME_INVALID") => return Err(fault),
                    _ => {}
                }
            }
            // A private min peer may have no usable hash. Continue the dialog lists with
            // their ordinary cursors, where a joined group is addressable by Telegram.
            if account.input(who).is_err() {
                for list in 0..2 {
                    advance_dialogs(account, list, false)?;
                    if account.input(who).is_ok() {
                        break;
                    }
                }
            }
            let Ok(peer) = account.input(who) else { return Ok(None) };
            peer
        }
    };
    if membership(account, who) == Some(false) {
        return Ok(None);
    }
    let request = tl::functions::messages::GetPeerDialogs {
        peers: vec![tl::types::InputDialogPeer { peer }.into()],
    };
    let found = match wire::call(account.wire.as_ref(), &request) {
        Ok(tl::enums::messages::PeerDialogs::Dialogs(found)) => found,
        Err(fault) if fault.is("CHANNEL_PRIVATE") => {
            super::live::left(account, who);
            return Ok(None);
        }
        Err(fault) => return Err(fault),
    };
    account.learn(&found.users, &found.chats);
    let Some(dialog) = found.dialogs.iter().find_map(|dialog| match dialog {
        tl::enums::Dialog::Dialog(dialog) if Who::of(&dialog.peer) == who => Some(dialog),
        _ => None,
    }) else { return Ok(None) };
    if !member(account, who) {
        return Ok(None);
    }
    let newest = found.messages.iter().find(|message| {
        message.id() == dialog.top_message && message_peer(message) == Some(who)
    });
    let through = record(account, usize::from(dialog.folder_id == Some(1)), dialog, newest)
        .map_err(|error| Fault::Net(error.to_string()))?;
    if through.is_none() {
        return Ok(None);
    }
    if account.dir().get(who).is_some_and(|known| known.forum) {
        topics(account, who)?;
    }
    Ok(through)
}

fn fetch_channel_membership(account: &Account, peers: &[(Who, tl::enums::InputChannel)]) -> Result<(), Fault> {
    let request = tl::functions::channels::GetChannels { id: peers.iter().map(|(_, input)| input.clone()).collect() };
    match wire::call(account.wire.as_ref(), &request) {
        Ok(found) => account.learn(&[], &found.chats()),
        Err(fault) => match peers {
            // Only a single-peer error identifies the channel the user has left. CHANNEL_INVALID
            // can also be an unusable reference, so it does not establish nonmembership.
            [(who, _)] if fault.is("CHANNEL_PRIVATE") => super::live::left(account, *who),
            _ => return Err(fault),
        },
    }
    Ok(())
}

pub(super) fn remove_chat(account: &Account, who: Who) {
    {
        let mut live = account.live();
        let filed = &mut live.filed;
        filed.facts.remove(&who);
        for list in filed.order.iter_mut().chain(filed.pins.iter_mut()) {
            list.retain(|held| *held != who);
        }
        if filed.open.is_some_and(|(held, _)| held == who) {
            filed.open = None;
        }
    }
    let id = who.text();
    if matches!(account.ctx.known(&id), Ok(Some(_))) {
        let _ = account.ctx.conversation_gone(&id);
    }
}

/// A person's call, once the row knows whether they are a bot and what the full profile said.
pub(super) struct UserCall {
    pub support: CallSupport,
    pub video: bool,
}

pub(super) fn user_call(bot: bool, deleted: bool, flags: Option<CallFlags>) -> UserCall {
    if bot || deleted {
        return UserCall { support: CallSupport::None, video: false };
    }
    match flags {
        None => UserCall { support: CallSupport::Native, video: false },
        Some(flags) if flags.phone_private => UserCall { support: CallSupport::Restricted, video: false },
        Some(flags) if !flags.phone_available => UserCall { support: CallSupport::None, video: false },
        Some(flags) => UserCall { support: CallSupport::Native, video: flags.video_available },
    }
}

/// Group and channel live video chats join natively (`#461`).
pub(super) fn group_call_ceiling() -> CallSupport {
    CallSupport::Native
}

/// Replies or chats without an active live video chat.
pub(super) fn other_call() -> CallSupport {
    CallSupport::None
}

/// Premium, at the documented limits. That is the ceiling the capability table prints.
pub(super) fn capability_ceiling() -> Capabilities {
    capabilities(true, &super::premium::Limits::default())
}

/// What this account may send, from what Telegram says of it. Premium raises the file size
/// and the caption. Custom emoji are listed for every account; a send names the document
/// only with Premium, or in Saved Messages (`prepared`). The numbers are `help.getAppConfig`
/// when it answered, otherwise the documented defaults.
fn capabilities(premium: bool, limits: &super::premium::Limits) -> Capabilities {
    Capabilities {
        max_file_bytes: limits.file(premium),
        max_files: 10,
        caption_limit: limits.caption(premium),
        spoiler: true,
        as_file: true,
        gifs: true,
        stickers: true,
        search: true,
        search_global: true,
        custom_emoji: EmojiScope::All,
        silent: true,
        schedule: true,
        suppress_embeds: true,
        reply_ping: false,
        text_limit: 0,
        // Telegram lets a message be edited for 48 hours (unverified for every chat kind).
        edit_window: 48 * 3_600,
        file_scan: false,
        allow_archives: false,
        abuse_reports: true,
        voice_notes: true,
        video_notes: true,
        direct_calls: true,
        revisions: false,
        close_direct: false,
        clear_history: true,
        reply: true,
        edit: true,
        edit_media: true,
        delete: true,
        delete_for_me: true,
        threads: false,
        direct_threads: false,
        pins: true,
        forward: true,
        polls: None,
        reactions: true,
        reactors: true,
        read_by: true,
        burst_reactions: true,
        gif_file: false,
        mention_format: protocol::MentionFormat::Plain,
        mention_spans: true,
        profile_name: true,
        profile_about: true,
        profile_avatar: true,
        profile_username: true,
        profile_birthday: true,
        rich_status: premium,
        pin_chats: if premium { 10 } else { 5 },
        archive: true,
        folders_edit: true,
        disappearing: true,
        groups: 200,
        effects: true,
        view_once: false,
        blocks: true,
        join_space_by_invite: true,
        share_contact: true,
        save_gif: true,
        notify_defaults: true,
        saved_subdialogs: true,
        active_sessions: true,
        unread_jumps: true,
        transcribe: true,
        translate: true,
        ..Capabilities::default()
    }
}

/// Initial sync on connect/reconnect: verifies session (`GetState`), reads self user, app config
/// limits, notify defaults, dialog pages, unread channel verification, contacts, blocked list,
/// story rings, and recovered live location shares.
pub(super) fn sign_on(account: &Arc<Account>) -> Result<(), Fault> {
    account.ask(&tl::functions::updates::GetState {})?;
    let me = account.ask(&tl::functions::users::GetUsers { id: vec![tl::enums::InputUser::UserSelf] })?;
    account.learn(&me, &[]);
    let (name, premium) = {
        let dir = account.dir();
        (dir.name(Who::User(account.me)), dir.get(Who::User(account.me)).is_some_and(|known| known.premium))
    };
    let limits = super::premium::read(account);
    account.live().limits = limits.clone();
    // Settings shows the account name. The plan is part of it when this account is Premium.
    let shown = if premium { format!("{name} · Premium") } else { name };
    let _ = account.ctx.describe(&shown, &Who::User(account.me).text());
    account.ctx.capabilities(capabilities(premium, &limits));

    let kinds = [
        tl::enums::InputNotifyPeer::InputNotifyUsers,
        tl::enums::InputNotifyPeer::InputNotifyChats,
        tl::enums::InputNotifyPeer::InputNotifyBroadcasts,
    ];
    for (index, peer) in kinds.into_iter().enumerate() {
        let tl::enums::PeerNotifySettings::Settings(settings) = account.ask(&tl::functions::account::GetNotifySettings { peer })?;
        account.live().muted[index] = settings.mute_until.is_some_and(filing::mute_holds);
    }
    // Before the dialog list maps its newest messages. The stored gates apply without
    // the Accounts page, and the Wi-Fi caps come with them when Telegram answers.
    super::info::load_remembered_download(account);
    dialogs(account)?;
    // An earlier build kept every chat in one invented Space. The rows read just now have left
    // it; what is left (chats past the newest 500) goes with it, and comes back on scroll.
    let _ = account.ctx.spaces(&[]);
    account.live().unread_check = Some(Instant::now());
    retry_unread_channels(account);
    contacts(account)?;
    blocked_list(account)?;
    // Load active story rings without marking any story read (#540), and recover any still-live
    // location shares across restarts/reconnects (#452).
    let _ = super::stories::load_all(account);
    super::location::recover_on_reconnect(account);
    Ok(())
}

/// People this account has blocked. Recorded one at a time so the contact list `contacts`
/// just wrote is left as it is.
fn blocked_list(account: &Account) -> Result<(), Fault> {
    let mut offset = 0i32;
    loop {
        let page = account.ask(&tl::functions::contacts::GetBlocked { my_stories_from: false, offset, limit: 100 })?;
        let list = page.blocked();
        let total = match &page {
            tl::enums::contacts::Blocked::Slice(page) => page.count,
            tl::enums::contacts::Blocked::Blocked(_) => list.len() as i32,
        };
        account.learn(&page.users(), &page.chats());
        if list.is_empty() {
            break;
        }
        for one in &list {
            let tl::enums::PeerBlocked::Blocked(one) = one;
            let who = Who::of(&one.peer_id);
            if let Who::User(id) = who {
                account.set_user_blocked(id, true);
            }
            let _ = account.ctx.relation(&who.text(), Relation::Blocked);
        }
        offset += list.len() as i32;
        if offset >= total || offset >= 500 {
            break;
        }
    }
    Ok(())
}

/// A channel or supergroup left while we were offline may be missing from the new dialog list.
/// Confirm older unread rows without treating a capped dialog list as proof of leaving.
pub(super) fn retry_unread_channels(account: &Account) {
    let now = Instant::now();
    if !account.live().unread_check.is_some_and(|next| next <= now) {
        return;
    }
    if let Some(until) = live::flood_until(account) {
        account.live().unread_check = Some(until);
        return;
    }
    account.live().unread_check = None;
    let after = account.ctx.note(UNREAD_CHECK_CURSOR).unwrap_or_default();
    let rows = match account.ctx.unread_telegram_channels(&after, UNREAD_CHECK_PAGE) {
        Ok(rows) => rows,
        Err(_) => {
            account.live().unread_check = Some(now + UNREAD_CHECK_PAUSE);
            return;
        }
    };
    let peers: Vec<_> = rows.iter()
        .filter_map(|id| Who::parse(id).filter(|(_, topic)| topic.is_none()).map(|(who, _)| who))
        .filter(|who| membership(account, *who).is_none())
        .filter_map(|who| account.input_channel(who).ok().map(|input| (who, input)))
        .collect();
    // Process ordered ranges so the store's cursor can resume at the first unfinished
    // range after a transient error, a request budget, or a reconnect.
    let mut batches = VecDeque::from([peers.as_slice()]);
    let mut delay = UNREAD_CHECK_PAUSE;
    for _ in 0..MEMBERSHIP_BATCH_REQUESTS {
        let Some(batch) = batches.pop_front() else { break };
        if batch.is_empty() {
            break;
        }
        match fetch_channel_membership(account, batch) {
            Ok(()) => {}
            Err(fault) if fault.is("CHANNEL_PRIVATE") || fault.is("CHANNEL_INVALID") => {
                if batch.len() > 1 {
                    let (first, rest) = batch.split_at(batch.len() / 2);
                    batches.push_front(rest);
                    batches.push_front(first);
                    continue;
                }
            }
            Err(fault) => {
                live::pause_for_flood(account, &fault);
                delay = Duration::from_secs(fault.flood().unwrap_or(5)).max(delay);
                batches.push_front(batch);
                break;
            }
        }
        if let Some((last, _)) = batch.last() {
            account.ctx.set_note(UNREAD_CHECK_CURSOR, &last.text());
        }
        if account.ctx.stopped() {
            return;
        }
    }
    if batches.is_empty() && rows.len() < UNREAD_CHECK_PAGE as usize {
        account.ctx.set_note(UNREAD_CHECK_CURSOR, "");
        return;
    }
    if batches.is_empty() {
        if let Some(last) = rows.last() {
            account.ctx.set_note(UNREAD_CHECK_CURSOR, last);
        }
    }
    account.live().unread_check = Instant::now().checked_add(delay);
}

/// Telegram's caching hash over a list of numbers (`core.telegram.org/api/offsets`, "Hash
/// generation"): Telegram answers "not modified" when it matches what it would send.
pub(super) fn telegram_hash(numbers: impl IntoIterator<Item = i64>) -> i64 {
    let mut hash: u64 = 0;
    for number in numbers {
        hash ^= hash >> 21;
        hash ^= hash << 35;
        hash ^= hash >> 4;
        hash = hash.wrapping_add(number as u64);
    }
    hash as i64
}

/// The hash `contacts.getContacts` takes: the saved count it last answered, then the contacts'
/// user ids in order.
pub(super) fn contacts_hash(saved_count: i32, users: &[i64]) -> i64 {
    let mut ids = users.to_vec();
    ids.sort_unstable();
    telegram_hash(std::iter::once(i64::from(saved_count)).chain(ids))
}

/// Where the hash of the contacts last read is kept.
const CONTACTS_HASH: &str = "contacts:hash";

/// The contacts, which are the list the user owns on Telegram, and whether each is online.
/// Asked with the hash of the list last read: an unchanged list costs Telegram nothing, and
/// what was stored of it stands.
fn contacts(account: &Account) -> Result<(), Fault> {
    let hash = account.ctx.note(CONTACTS_HASH).and_then(|hash| hash.parse::<i64>().ok()).unwrap_or(0);
    let tl::enums::contacts::Contacts::Contacts(found) = account.ask(&tl::functions::contacts::GetContacts { hash })? else {
        return Ok(());
    };
    let ids: Vec<i64> = found.contacts.iter().map(|tl::enums::Contact::Contact(contact)| contact.user_id).collect();
    account.ctx.set_note(CONTACTS_HASH, &contacts_hash(found.saved_count, &ids).to_string());
    account.learn(&found.users, &[]);
    let mut owned = Vec::with_capacity(found.users.len());
    for user in &found.users {
        let tl::enums::User::User(user) = user else {
            continue;
        };
        let id = Who::User(user.id).text();
        let mine = user.id == account.me;
        let line = super::peers::row_status(mine, user.premium, &super::peers::rough_seen(user.status.as_ref()));
        account.ctx.presence(&id, presence(user.status.as_ref()), &line, true);
        owned.push((id, Relation::Contact));
    }
    let _ = account.ctx.relations(&owned);
    Ok(())
}

/// One page of chats: the dialogs with what they need (their newest messages, the peers).
struct Page {
    dialogs: Vec<tl::types::Dialog>,
    newest: HashMap<(Who, i32), tl::enums::Message>,
    /// False when Telegram has no more.
    more: bool,
}

/// One page of a list, and where the next page starts, if Telegram has one.
type PageRead = (Page, Option<Cursor>);

fn page(account: &Account, folder: Option<i32>, offset: (i32, i32, tl::enums::InputPeer), patient: bool) -> Result<Page, Fault> {
    let request = tl::functions::messages::GetDialogs {
        exclude_pinned: false,
        folder_id: folder,
        offset_date: offset.0,
        offset_id: offset.1,
        offset_peer: offset.2,
        limit: 100,
        hash: 0,
    };
    let answer = if patient { account.ask(&request) } else { wire::call(account.wire.as_ref(), &request) }?;
    let (dialogs, messages, chats, users, more) = match answer {
        tl::enums::messages::Dialogs::Dialogs(all) => (all.dialogs, all.messages, all.chats, all.users, false),
        tl::enums::messages::Dialogs::Slice(slice) => {
            let more = slice.dialogs.len() >= 100;
            (slice.dialogs, slice.messages, slice.chats, slice.users, more)
        }
        tl::enums::messages::Dialogs::NotModified(_) => (Vec::new(), Vec::new(), Vec::new(), Vec::new(), false),
    };
    account.learn(&users, &chats);
    let newest = messages
        .into_iter()
        .filter_map(|message| {
            let (peer, id) = match &message {
                tl::enums::Message::Message(message) => (Who::of(&message.peer_id), message.id),
                tl::enums::Message::Service(message) => (Who::of(&message.peer_id), message.id),
                tl::enums::Message::Empty(_) => return None,
            };
            Some(((peer, id), message))
        })
        .collect();
    let dialogs = dialogs.into_iter().filter_map(|dialog| match dialog {
        tl::enums::Dialog::Dialog(dialog) => Some(dialog),
        // The archive's own row: its chats are read as a folder of their own.
        tl::enums::Dialog::Folder(_) => None,
    });
    Ok(Page { dialogs: dialogs.collect(), newest, more })
}

/// Reads the chats at sign-on (and again when a default mute changed): the folders first, so
/// every row is written once with its filing; then the newest 500 of the main list and the
/// newest of the archive. Each row names its folders, its pin and whether it is archived;
/// nothing is grouped. A page is written while the one after it is asked for, so the lists
/// paint what exists as it exists, and the boot does not wait for the writing it need not.
pub(super) fn dialogs(account: &Arc<Account>) -> Result<(), Fault> {
    let _pages = account.dialog_pages.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let rules = match filing::ask_rules(account) {
        Ok(rules) => rules,
        Err(fault) if fault.flood().is_some() || fault.signed_out() => return Err(fault),
        Err(_) => Vec::new(),
    };
    account.live().filed = Filed { rules, ..Filed::default() };
    filing::report(account);
    for (list, most) in [(0usize, DIALOG_PAGES), (1usize, ARCHIVE_PAGES)] {
        let mut offset = None;
        let mut inflight = Some(ask_page(account, list, offset));
        let mut caught = 0usize;
        while caught < most {
            let read = match inflight.take() {
                Some(landed) => landed.recv().unwrap_or_else(|_| Err(Fault::Net("the page ask ended".into()))),
                None => fetch_page(account, list, offset, true),
            };
            let (mut page, next) = read?;
            caught += 1;
            // The page after this one is asked while this one is written, so long as more of
            // the list is due at sign-on.
            if next.is_some() && caught < most && !account.ctx.stopped() {
                inflight = Some(ask_page(account, list, next));
            }
            record_page(account, list, &mut page, next);
            match next {
                Some(next) if caught < most && !account.ctx.stopped() => offset = Some(next),
                _ => break,
            }
        }
    }
    // Folder pins name chats the pages may never have carried: a pin whose dialog lies past
    // the newest 500 would sit missing for ever, so what nothing stored says of is asked
    // for alone. The order the folders hold is already in the store.
    pinned_missing(account);
    Ok(())
}

/// The chats the folder rules pin that no dialog page carried: each one dialog, asked of
/// `getPeerDialogs`, so a pin never sits missing only because it lies far down the list.
fn pinned_missing(account: &Account) {
    let rules = account.live().filed.rules.clone();
    let mut asked = HashSet::new();
    for rule in rules {
        for who in rule.pinned {
            if !asked.insert(who) {
                continue;
            }
            let id = who.text();
            if matches!(account.ctx.known(&id), Ok(Some(_))) {
                continue;
            }
            let Ok(peer) = account.input(who) else {
                continue;
            };
            let request = tl::functions::messages::GetPeerDialogs {
                peers: vec![tl::enums::InputDialogPeer::Peer(tl::types::InputDialogPeer { peer })],
            };
            let found = match account.ask(&request) {
                Ok(tl::enums::messages::PeerDialogs::Dialogs(found)) => found,
                _ => {
                    continue;
                }
            };
            account.learn(&found.users, &found.chats);
            for dialog in found.dialogs {
                if let tl::enums::Dialog::Dialog(dialog) = dialog {
                    let list = usize::from(dialog.folder_id == Some(1));
                    let newest = found
                        .messages
                        .iter()
                        .find(|message| match message {
                            tl::enums::Message::Message(before) => before.id == dialog.top_message,
                            tl::enums::Message::Service(before) => before.id == dialog.top_message,
                            tl::enums::Message::Empty(_) => false,
                        });
                    let _ = record(account, list, &dialog, newest);
                }
            }
        }
    }
}

/// One page of a list (0 the main list, 1 the archive) from `offset`, read whole and written
/// whole, as the scrolling list reads it. Answers where the next page starts, if Telegram has
/// one.
fn advance_dialogs(account: &Account, list: usize, patient: bool) -> Result<(), Fault> {
    let _pages = account.dialog_pages.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let offset = account.live().filed.ends[list];
    if offset.is_none() {
        return Ok(());
    }
    let (mut page, next) = fetch_page(account, list, offset, patient)?;
    record_page(account, list, &mut page, next);
    Ok(())
}

/// One page read (0 the main list, 1 the archive) from `offset`, with nothing written yet:
/// its dialogs in the order Telegram gave, and where the next page starts, if Telegram has
/// one. The next page is asked before this one is written, so the sign-on is not chained to
/// the writing of every page it asked for.
fn fetch_page(account: &Account, list: usize, offset: Option<Cursor>, patient: bool) -> Result<PageRead, Fault> {
    let start = match offset {
        Some((date, id, who)) => (date, id, account.input(who).unwrap_or(tl::enums::InputPeer::Empty)),
        None => (0, 0, tl::enums::InputPeer::Empty),
    };
    let page = page(account, Some(list as i32), start, patient)?;
    let next = page.dialogs.last().and_then(|dialog| {
        let who = Who::of(&dialog.peer);
        let date = match page.newest.get(&(who, dialog.top_message)) {
            Some(tl::enums::Message::Message(newest)) => newest.date,
            Some(tl::enums::Message::Service(newest)) => newest.date,
            _ => 0,
        };
        Some((date, dialog.top_message, who))
    });
    let next = next.filter(|_| page.more);
    Ok((page, next))
}

/// The next page, read on its own so it is at the wire while the page before it is written.
/// Answers on a channel of its own; where no thread could be had, the page is read where the
/// caller stands, as the sign-on always did.
fn ask_page(account: &Arc<Account>, list: usize, offset: Option<Cursor>) -> Receiver<Result<PageRead, Fault>> {
    let (sent, landed) = channel();
    let spare = sent.clone();
    let speak = account.clone();
    let asked = std::thread::Builder::new().name("telegram-pages".into()).spawn(move || {
        let _ = sent.send(fetch_page(&speak, list, offset, true));
    });
    if asked.is_err() {
        let _ = spare.send(fetch_page(account, list, offset, true));
    }
    landed
}

/// A page of the list, written row by row after it was read: its dialogs in the order Telegram
/// gave, and then where the list goes on.
fn record_page(account: &Account, list: usize, page: &mut Page, next: Option<Cursor>) {
    for dialog in std::mem::take(&mut page.dialogs) {
        let who = Who::of(&dialog.peer);
        let newest = page.newest.remove(&(who, dialog.top_message));
        let _ = record(account, list, &dialog, newest.as_ref());
    }
    account.live().filed.ends[list] = next;
}

/// One dialog to the store: its row with its filing, its newest message, counts, mute and
/// whether the other side has read my last message.
fn record(account: &Account, list: usize, dialog: &tl::types::Dialog, newest: Option<&tl::enums::Message>) -> rusqlite::Result<Option<i32>> {
    let who = Who::of(&dialog.peer);
    let id = who.text();
    let Some(known) = account.dir().get(who).cloned() else {
        return Ok(None);
    };
    if known.member == Some(false) {
        return Ok(None);
    }
    let is_muted = muted(account, who, &dialog.notify_settings);
    let unread = unread_of(dialog.unread_count, dialog.unread_mark);
    let filing = {
        let mut live = account.live();
        let filed = &mut live.filed;
        filed.note(who, Facts {
            archived: list == 1,
            muted: is_muted,
            read: unread == 0,
            unread_mark: dialog.unread_mark,
            mute_until: filing::mute_stamp(&dialog.notify_settings),
        });
        if !filed.order[list].contains(&who) {
            filed.order[list].push(who);
        }
        // Telegram lists the pins first, in their order.
        if dialog.pinned && !filed.pins[list].contains(&who) {
            filed.pins[list].push(who);
        }
        filed.filing(who, &known)
    };
    let mut fresh = row(account, who, &known);
    fresh.filing = Some(filing);
    fresh.disappearing = dialog.ttl_period.filter(|&s| s > 0).map(|s| s as u32);
    account.ctx.conversation(&fresh)?;
    if matches!(who, Who::Group(_) | Who::Channel(_)) && !account.live().group_calls.has_call(who) {
        if known.call_active {
            account.ctx.group_call_occupants(
                &id,
                protocol::Occupants { live: true, ..protocol::Occupants::default() },
            );
        }
    }
    if dialog.ttl_period.is_some() {
        account.ctx.disappearing(&id, fresh.disappearing)?;
    }
    account.ctx.muted(&id, is_muted)?;
    let mut updated = 0;
    // The dialog list carries each chat's newest message: that is its preview, for free.
    if let Some(mapped) = newest.and_then(|newest| content::map(&account.dir(), newest)) {
        updated = mapped.message.sent;
        // A forum's newest message belongs to one of its topics. An album's newest item is
        // one photo of the grid: the row shows the line, and opening the chat reads the rest.
        if known.forum || mapped.group.is_some() {
            let line = PreviewLine {
                id: mapped.message.id.clone(),
                text: mapped.message.text.clone(),
                sender: mapped.message.sender.name.clone(),
                mine: mapped.message.outgoing,
                sent: mapped.message.sent,
                expires_at: mapped.message.expires_at,
            };
            let _ = account.ctx.preview(&id, &line);
        } else {
            let _ = account.ctx.history(&id, std::slice::from_ref(&mapped.message));
        }
    }
    // Telegram's word on what is unread here. Where this user read further than the dialog says,
    // the read was told while the link was down and lost on the whole: the tell goes again, and
    // the counts are asked of the dialog once more, for the read may not have been the last word
    // on the unread (`GetPeerDialogs` answers what the tell left). If that answer fails, the row
    // stands untouched: the tell is on its way and the next dialog count is the truth.
    let mut unread = unread;
    let mut mentions = dialog.unread_mentions_count.max(0) as u32;
    let mut unread_reactions = dialog.unread_reactions_count.max(0) as u32;
    let mut read = (dialog.read_inbox_max_id > 0).then(|| dialog.read_inbox_max_id.to_string());
    let mut through = Some(dialog.top_message);
    if let Some(up_to) = account.ctx.read_up_to(&id) {
        let mine = up_to.parse::<i32>().ok();
        let theirs = read.as_deref().and_then(|value| value.parse::<i32>().ok());
        if mine.is_some_and(|mine| theirs.is_some_and(|theirs| mine > theirs)) {
            super::mark_read(account, &id, &up_to);
            match peer_dialog(account, who) {
                Some(fresh) => {
                    unread = unread_of(fresh.unread_count, fresh.unread_mark);
                    mentions = fresh.unread_mentions_count.max(0) as u32;
                    unread_reactions = fresh.unread_reactions_count.max(0) as u32;
                    read = (fresh.read_inbox_max_id > 0).then(|| fresh.read_inbox_max_id.to_string());
                    through = Some(fresh.top_message);
                    filing::facts_changed(account, who, |facts| {
                        facts.read = unread == 0;
                        facts.unread_mark = fresh.unread_mark;
                    });
                }
                None => through = None,
            }
        }
    }
    if through.is_some() {
        account.ctx.counts(&id, unread, mentions, read.as_deref(), updated)?;
        let _ = account.ctx.unread_reactions(&id, unread_reactions);
    }
    // The cloud draft rides the dialog: what the phone left on this chat shows on its row as
    // "Draft:", and a draft the phone dropped is dropped here too. An empty one clears.
    let draft_text = match &dialog.draft {
        Some(tl::enums::DraftMessage::Message(draft)) => content::draft_text(&draft.message, draft.entities.as_deref()),
        _ => String::new(),
    };
    let _ = account.ctx.draft(&id, &draft_text);
    // ✓✓: the other side read my messages up to here. Not for my own notes or a broadcast.
    if dialog.read_outbox_max_id > 0 && who != Who::User(account.me) && !known.broadcast {
        let _ = account.ctx.seen(&id, &dialog.read_outbox_max_id.to_string());
    }
    Ok(through)
}

/// A dialog's badge: the unread messages, or one when only the manual mark is set.
pub(super) fn unread_of(count: i32, mark: bool) -> u32 {
    (count.max(0) as u32).max(u32::from(mark))
}

/// One dialog as the network counts it right now, what a read told again leaves.
pub(super) fn peer_dialog(account: &Account, who: Who) -> Option<tl::types::Dialog> {
    let peer = account.input(who).ok()?;
    let request = tl::functions::messages::GetPeerDialogs { peers: vec![tl::enums::InputDialogPeer::Peer(tl::types::InputDialogPeer { peer })] };
    match account.ask(&request) {
        Ok(tl::enums::messages::PeerDialogs::Dialogs(found)) => {
            found.dialogs.into_iter().find_map(|dialog| match dialog {
                tl::enums::Dialog::Dialog(dialog) => Some(dialog),
                _ => None,
            })
        }
        Err(fault) => {
            eprintln!("chatd: Telegram: the read told again: {fault}");
            None
        }
    }
}

/// What the shell has on screen changed: the pictures of the rows on it are fetched, each once,
/// and a list scrolled near the end of what is loaded reads its next page.
pub(super) fn on_screen(account: &Account, watching: &Watching) {
    // The open chat's read fact freezes while it is open, so a folder that excludes read
    // chats keeps it until another conversation takes its place.
    let open = watching
        .conversation
        .as_ref()
        .filter(|open| open.account() == account.ctx.account)
        .and_then(|open| Who::parse(&open.id))
        .and_then(|(who, topic)| topic.is_none().then_some(who));
    let left = {
        let mut live = account.live();
        match (live.filed.open.take(), open) {
            // The same chat stays open: its read fact stays as it was when it opened.
            (Some((held, read)), Some(who)) if held == who => {
                live.filed.open = Some((held, read));
                None
            }
            // Another chat takes its place: the one that left is filed by the live facts.
            (left, Some(who)) => {
                let read = live.filed.facts.get(&who).copied().unwrap_or_default().read;
                live.filed.open = Some((who, read));
                left
            }
            (left, None) => left,
        }
    };
    if let Some((held, _)) = left {
        filing::refile(account, [held]);
    }
    if let Some(who @ (Who::Group(_) | Who::Channel(_))) = open {
        super::group_call::open_chat(account, who);
    }
    let rows: Vec<Who> = watching
        .rows
        .iter()
        .filter(|row| row.account() == account.ctx.account)
        .filter_map(|row| Who::parse(&row.id))
        .filter_map(|(who, topic)| topic.is_none().then_some(who))
        .collect();
    let mut pictures = Vec::new();
    for who in &rows {
        let Some(mut want) = avatar(account, *who) else {
            continue;
        };
        // A row the shell lists: its picture waits while the row is scrolled away.
        want.watched = true;
        let mut live = account.live();
        if live.pictured.len() >= 4_096 {
            live.pictured.clear();
        }
        if live.pictured.insert(want.file.id.clone()) {
            pictures.push(want);
        }
    }
    // The screen changed with this `Watch`: rows that scrolled back go first, in line,
    // then what is on it now is asked for.
    account.files.look();
    account.files.want(pictures);
    for list in 0..2 {
        let next = {
            let live = account.live();
            let order = &live.filed.order[list];
            let tail = &order[order.len().saturating_sub(NEAR_END)..];
            live.filed.ends[list].filter(|_| rows.iter().any(|who| tail.contains(who)))
        };
        if next.is_some() {
            if let Err(fault) = advance_dialogs(account, list, true) {
                tracing::warn!("chatd: Telegram: more chats: {fault}");
            }
        }
    }
    ads_on_screen(account, watching);
}

/// Rows on screen with no preview line: each one's newest message, one request a second. A row
/// read with the dialog list already has its line; these are what that did not cover.
pub(super) fn previews(account: &Account, ids: &[String]) {
    for (at, id) in ids.iter().take(PREVIEWS).enumerate() {
        let Some((who, topic)) = Who::parse(id) else {
            continue;
        };
        // A forum's own row shows its newest topic's line, set with the dialog list.
        if topic.is_none() && account.dir().get(who).is_some_and(|known| known.forum) {
            continue;
        }
        if at > 0 && account.ctx.pause(PREVIEW_PACE) {
            return;
        }
        let raw = match fetch(account, who, topic, &Around::Newest, 1) {
            Ok((raw, _)) => raw,
            Err(fault) => {
                tracing::warn!("chatd: Telegram: preview: {fault}");
                continue;
            }
        };
        super::catalog::name_effects(account, raw.iter());
        let mut mapped: Vec<Mapped> = {
            let dir = account.dir();
            raw.iter().filter_map(|message| content::map(&dir, message)).collect()
        };
        // One photo of an album is not the grid. A group already seen is folded into it.
        // One that is not yet seen stays a list line until the chat is opened.
        if mapped.len() == 1 && mapped[0].group.is_some() {
            let known = live::written_id(account, mapped[0].id).is_some();
            if known {
                if let Some(folded) = mapped.pop().and_then(|part| live::fold(account, id, part)) {
                    let _ = account.ctx.history(id, std::slice::from_ref(&folded.message));
                }
            } else if let Some(one) = mapped.first() {
                let line = PreviewLine {
                    id: one.message.id.clone(),
                    text: one.message.text.clone(),
                    sender: one.message.sender.name.clone(),
                    mine: one.message.outgoing,
                    sent: one.message.sent,
                    expires_at: one.message.expires_at,
                };
                let _ = account.ctx.preview(id, &line);
            }
            continue;
        }
        for one in &mut mapped {
            finish(account, id, one, &HashMap::new());
        }
        let messages: Vec<Message> = mapped.into_iter().map(|one| one.message).collect();
        let _ = account.ctx.history(id, &messages);
    }
}

/// A peer's picture as something to fetch.
pub(super) fn avatar(account: &Account, who: Who) -> Option<Want> {
    let dir = account.dir();
    let known = dir.get(who)?;
    let mut file = MediaFile::new(known.avatar()?, MediaKind::Avatar);
    (file.width, file.height) = (160, 160);
    Some(Want {
        file,
        dc: known.photo_dc,
        location: tl::types::InputPeerPhotoFileLocation { big: false, peer: dir.input_peer(who)?, photo_id: known.photo }.into(),
        inline: None,
        row: Some(who.text()),
        watched: false,
        original: false,
        auto_fetch: false,
        supports_streaming: false,
        source: None,
    })
}

/// Writes one page of forum topics into the store and returns `(written, last_cursor)` where
/// `last_cursor` is `(offset_date, offset_id, offset_topic)` for the next `GetForumTopics` page.
fn record_topics(
    account: &Account,
    forum: Who,
    found: &tl::types::messages::ForumTopics,
    base_index: i32,
) -> (usize, Option<(i32, i32, i32)>) {
    account.learn(&found.users, &found.chats);
    let dates: HashMap<i32, i64> = found
        .messages
        .iter()
        .filter_map(|message| match message {
            tl::enums::Message::Message(message) => Some((message.id, i64::from(message.date))),
            tl::enums::Message::Service(message) => Some((message.id, i64::from(message.date))),
            tl::enums::Message::Empty(_) => None,
        })
        .collect();
    let (mut count, mut pinned) = (0, 0);
    let mut last_cursor = None;
    for (at, topic) in found.topics.iter().enumerate() {
        let tl::enums::ForumTopic::Topic(topic) = topic else {
            continue;
        };
        let id = thread_id(forum, topic.id);
        let mut thread = ConversationRow::new(id.clone(), ConversationKind::Thread, topic.title.clone());
        // The topic's own icon color: the tile it draws wherever its list shows. Its picture:
        // the custom emoji the icon names, shown wherever the row stands.
        thread.icon = Some(topic.icon_color);
        if let Some(icon) = topic.icon_emoji_id {
            thread.avatar = Some(format!("e{icon}"));
        }
        thread.parent = Some(forum.text());
        thread.root = Some(topic.id.to_string());
        // Pinned topics first, then as Telegram lists them: the most recently active first.
        thread.position = base_index + at as i32 - if topic.pinned { TOPICS } else { 0 };
        thread.read_only = topic.closed && !topic.my;
        // The forum's own pins, in Telegram's order.
        let pin = topic.pinned.then(|| {
            pinned += 1;
            pinned - 1
        });
        thread.filing = Some(Filing { pin, hidden: topic.hidden, ..Filing::default() });
        let updated = dates.get(&topic.top_message).copied().unwrap_or(i64::from(topic.date));
        last_cursor = Some((updated as i32, topic.top_message, topic.id));
        if account.ctx.conversation(&thread).is_err() {
            continue;
        }
        count += 1;
        let read = (topic.read_inbox_max_id > 0).then(|| topic.read_inbox_max_id.to_string());
        let _ = account.ctx.counts(&id, topic.unread_count.max(0) as u32, topic.unread_mentions_count.max(0) as u32, read.as_deref(), updated);
        let _ = account.ctx.unread_reactions(&id, topic.unread_reactions_count.max(0) as u32);
        let _ = account.ctx.muted(&id, muted(account, forum, &topic.notify_settings));
    }
    fetch_icons(account, forum, &found.topics);
    (count, last_cursor)
}

/// A forum's first page of topics, as `Thread` rows under it. Returns how many it has.
fn topics(account: &Account, forum: Who) -> Result<usize, Fault> {
    let request = tl::functions::messages::GetForumTopics {
        peer: account.input(forum)?,
        q: None,
        offset_date: 0,
        offset_id: 0,
        offset_topic: 0,
        limit: TOPICS,
    };
    let tl::enums::messages::ForumTopics::Topics(found) = account.ask(&request)?;
    let total = found.count.max(0) as u32;
    let (count, last) = record_topics(account, forum, &found, 0);
    let done = count == 0 || (count as i32) < TOPICS || (count as u32) >= total;
    if let Some((d, mid, tid)) = last {
        account.live().topic_pages.insert(forum, (d, mid, tid, count as u32, total, done));
    } else {
        account.live().topic_pages.insert(forum, (0, 0, 0, count as u32, total, true));
    }
    Ok(count)
}

/// Loads additional pages or searches topics in a forum (`messages.getForumTopics`).
/// Returns the network's total topic count for the forum/query.
pub(super) fn load_topics(
    account: &Account,
    conversation_id: &str,
    query: Option<&str>,
    offset: u32,
    limit: u32,
) -> Result<u32, Fault> {
    let Some((forum, None)) = Who::parse(conversation_id) else {
        return Err(Fault::Rpc { code: 400, name: "PEER_ID_INVALID".to_owned(), value: None });
    };
    let peer = account.input(forum)?;
    if let Some(q) = query.map(str::trim).filter(|q| !q.is_empty()) {
        let request = tl::functions::messages::GetForumTopics {
            peer,
            q: Some(q.to_owned()),
            offset_date: 0,
            offset_id: 0,
            offset_topic: 0,
            limit: limit.clamp(1, 100) as i32,
        };
        let tl::enums::messages::ForumTopics::Topics(found) = account.ask(&request)?;
        record_topics(account, forum, &found, 0);
        return Ok(found.count.max(0) as u32);
    }

    let wanted = offset.saturating_add(limit);
    loop {
        let state = account.live().topic_pages.get(&forum).copied();
        let (offset_date, offset_id, offset_topic, loaded, total, done) = match state {
            Some(s) => s,
            None => (0, 0, 0, 0, 0, false),
        };
        if done || (loaded >= wanted && loaded > 0) {
            return Ok(total.max(loaded));
        }
        let page_size = TOPICS;
        let request = tl::functions::messages::GetForumTopics {
            peer: peer.clone(),
            q: None,
            offset_date,
            offset_id,
            offset_topic,
            limit: page_size,
        };
        let tl::enums::messages::ForumTopics::Topics(found) = account.ask(&request)?;
        let remote_total = found.count.max(0) as u32;
        let (count, last) = record_topics(account, forum, &found, loaded as i32);
        let new_loaded = loaded.saturating_add(count as u32);
        let advanced = last.is_some_and(|(d, mid, tid)| (d, mid, tid) != (offset_date, offset_id, offset_topic));
        let now_done = count == 0 || !advanced || (count as i32) < page_size || new_loaded >= remote_total;
        let (nd, nmid, ntid) = last.unwrap_or((offset_date, offset_id, offset_topic));
        account.live().topic_pages.insert(forum, (nd, nmid, ntid, new_loaded, remote_total, now_done));
        if now_done || new_loaded >= wanted {
            return Ok(remote_total.max(new_loaded));
        }
    }
}

fn parse_emoji_id(raw: Option<&str>) -> Option<i64> {
    raw.and_then(|s| s.strip_prefix('e').unwrap_or(s).parse::<i64>().ok())
}

/// Creates a new forum topic (`messages.createForumTopic`). Returns its conversation id.
pub(super) fn create_topic(
    account: &Account,
    forum_id: &str,
    title: &str,
    icon_color: Option<i32>,
    icon_emoji_id: Option<&str>,
) -> Result<String, Fault> {
    let Some((forum, None)) = Who::parse(forum_id) else {
        return Err(Fault::Rpc { code: 400, name: "PEER_ID_INVALID".to_owned(), value: None });
    };
    let trimmed = title.trim();
    if trimmed.is_empty() {
        return Err(Fault::Rpc { code: 400, name: "TOPIC_TITLE_EMPTY".to_owned(), value: None });
    }
    let peer = account.input(forum)?;
    let emoji_id = parse_emoji_id(icon_emoji_id);
    let random_id = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(1, |d| d.as_nanos() as i64);
    let answer = account.ask(&tl::functions::messages::CreateForumTopic {
        title_missing: false,
        peer,
        title: trimmed.to_owned(),
        icon_color,
        icon_emoji_id: emoji_id,
        random_id,
        send_as: None,
    })?;
    let mut topic_id: Option<i32> = None;
    let updates_list: &[tl::enums::Update] = match &answer {
        tl::enums::Updates::Updates(all) => &all.updates,
        tl::enums::Updates::Combined(all) => &all.updates,
        _ => &[],
    };
    for upd in updates_list {
        match upd {
            tl::enums::Update::NewChannelMessage(new) => {
                if let tl::enums::Message::Service(svc) = &new.message {
                    if matches!(svc.action, tl::enums::MessageAction::TopicCreate(_)) {
                        topic_id = Some(svc.id);
                        break;
                    }
                }
            }
            tl::enums::Update::MessageId(named) if named.random_id == random_id => {
                topic_id = Some(named.id);
            }
            _ => {}
        }
    }
    let topic_id = topic_id.ok_or_else(|| Fault::Net("Telegram did not name the new topic.".to_owned()))?;
    note_topic_create(account, forum, topic_id, trimmed, icon_color.unwrap_or(0x6FB9F0), emoji_id, now());
    live::answered(account, &answer);
    Ok(thread_id(forum, topic_id))
}

/// Closing, hiding, pinning, or deleting a topic needs the forum's `manage_topics` right.
/// A title or icon edit does not.
fn require_manage_topics(account: &Account, forum: Who) -> Result<(), Fault> {
    let allowed = account.ctx.known(&forum.text()).ok().flatten().is_some_and(|row| row.rights.manage_topics);
    if allowed {
        Ok(())
    } else {
        Err(Fault::Rpc { code: 400, name: "CHAT_ADMIN_REQUIRED".to_owned(), value: None })
    }
}

/// Edits a forum topic (title, icon, closed, hidden, pinned).
pub(super) fn update_topic(
    account: &Account,
    topic_conv_id: &str,
    title: Option<&str>,
    icon_emoji_id: Option<&str>,
    closed: Option<bool>,
    hidden: Option<bool>,
    pinned: Option<bool>,
) -> Result<(), Fault> {
    let Some((forum, Some(topic_id))) = Who::parse(topic_conv_id) else {
        return Err(Fault::Rpc { code: 400, name: "TOPIC_ID_INVALID".to_owned(), value: None });
    };
    if closed.is_some() || hidden.is_some() || pinned.is_some() {
        require_manage_topics(account, forum)?;
    }
    let peer = account.input(forum)?;
    let emoji_id = parse_emoji_id(icon_emoji_id);
    if title.is_some() || emoji_id.is_some() || closed.is_some() || hidden.is_some() {
        let answer = account.ask(&tl::functions::messages::EditForumTopic {
            peer: peer.clone(),
            topic_id,
            title: title.map(|t| t.trim().to_owned()),
            icon_emoji_id: emoji_id,
            closed,
            hidden,
        })?;
        note_topic_edit(account, forum, topic_id, title.map(str::trim), emoji_id, closed, hidden);
        live::answered(account, &answer);
    }
    if let Some(pin) = pinned {
        if pin {
            let pinned_now = account.ctx.pinned_topics(&forum.text()).unwrap_or_default();
            let mine = thread_id(forum, topic_id);
            if pinned_now.iter().filter(|row| row.key.id != mine).count() >= 5 {
                return Err(Fault::Rpc { code: 400, name: "PINNED_TOO_MUCH".to_owned(), value: None });
            }
        }
        let answer = account.ask(&tl::functions::messages::UpdatePinnedForumTopic {
            peer,
            topic_id,
            pinned: pin,
        })?;
        note_topic_pin(account, forum, topic_id, pin);
        live::answered(account, &answer);
    }
    Ok(())
}

/// Deletes a forum topic and all its messages (`messages.deleteTopicHistory`).
pub(super) fn delete_topic(account: &Account, topic_conv_id: &str) -> Result<(), Fault> {
    let Some((forum, Some(topic_id))) = Who::parse(topic_conv_id) else {
        return Err(Fault::Rpc { code: 400, name: "TOPIC_ID_INVALID".to_owned(), value: None });
    };
    require_manage_topics(account, forum)?;
    let peer = account.input(forum)?;
    for _ in 0..200 {
        let tl::enums::messages::AffectedHistory::History(affected) =
            account.ask(&tl::functions::messages::DeleteTopicHistory { peer: peer.clone(), top_msg_id: topic_id })?;
        if affected.offset == 0 {
            break;
        }
    }
    let _ = account.ctx.conversation_gone(topic_conv_id);
    Ok(())
}

/// Applies a live or locally created `MessageAction::TopicCreate` into the store.
pub(super) fn note_topic_create(
    account: &Account,
    forum: Who,
    topic_id: i32,
    title: &str,
    icon_color: i32,
    icon_emoji_id: Option<i64>,
    updated: i64,
) {
    let id = thread_id(forum, topic_id);
    let mut thread = ConversationRow::new(id.clone(), ConversationKind::Thread, title.to_owned());
    thread.icon = Some(icon_color);
    if let Some(icon) = icon_emoji_id {
        thread.avatar = Some(format!("e{icon}"));
    }
    thread.parent = Some(forum.text());
    thread.root = Some(topic_id.to_string());
    let _ = account.ctx.conversation(&thread);
    let _ = account.ctx.counts(&id, 0, 0, None, updated);
}

/// Applies a live or locally edited `MessageAction::TopicEdit` into the store.
pub(super) fn note_topic_edit(
    account: &Account,
    forum: Who,
    topic_id: i32,
    title: Option<&str>,
    icon_emoji_id: Option<i64>,
    closed: Option<bool>,
    hidden: Option<bool>,
) {
    let id = thread_id(forum, topic_id);
    let existing = account.ctx.known(&id).ok().flatten();
    let final_title = title
        .map(str::to_owned)
        .or_else(|| existing.as_ref().map(|c| c.title.clone()))
        .unwrap_or_else(|| format!("Topic {topic_id}"));
    let mut thread = ConversationRow::new(id.clone(), ConversationKind::Thread, final_title);
    thread.parent = Some(forum.text());
    thread.root = Some(topic_id.to_string());
    thread.icon = existing.as_ref().and_then(|c| c.topic_icon);
    thread.avatar = match icon_emoji_id {
        Some(0) => None,
        Some(icon) => Some(format!("e{icon}")),
        None => existing.as_ref().and_then(|c| c.avatar.as_ref().map(|a| a.id.clone())),
    };
    thread.read_only = closed.unwrap_or_else(|| existing.as_ref().is_some_and(|c| c.read_only));
    let _ = account.ctx.conversation(&thread);
    if let Some(is_hidden) = hidden {
        let pin = existing.as_ref().and_then(|c| c.pin);
        let _ = account.ctx.filing(&id, &Filing { pin, hidden: is_hidden, ..Filing::default() });
    }
}

/// Applies a topic pin/unpin update to the store.
pub(super) fn note_topic_pin(account: &Account, forum: Who, topic_id: i32, pinned: bool) {
    let id = thread_id(forum, topic_id);
    let _ = account.ctx.filing(&id, &Filing { pin: pinned.then_some(0), ..Filing::default() });
}

/// Applies an ordered list of pinned topic ids (`Update::PinnedForumTopics`).
pub(super) fn note_topic_pins(account: &Account, forum: Who, order: &[i32]) {
    for (idx, &topic_id) in order.iter().enumerate() {
        let id = thread_id(forum, topic_id);
        let _ = account.ctx.filing(&id, &Filing { pin: Some(idx as i32), ..Filing::default() });
    }
}

/// An emoji document asked whole: the animated file itself (its Lottie play), so the tile
/// animates like the official apps', and a still emoji is the same file whole. The still
/// thumbnail inside the document is neither: it is smaller than the play it belongs to.
fn emoji_want(document: &tl::types::Document, row: Option<String>) -> Want {
    Want {
        file: MediaFile::new(format!("e{}", document.id), MediaKind::Emoji),
        dc: document.dc_id,
        location: tl::enums::InputFileLocation::InputDocumentFileLocation(tl::types::InputDocumentFileLocation {
            id: document.id,
            access_hash: document.access_hash,
            file_reference: document.file_reference.clone(),
            thumb_size: String::new(),
        }),
        inline: None,
        row,
        watched: false,
        original: false,
        auto_fetch: false,
        supports_streaming: false,
        source: None,
    }
}

/// The custom emoji a set of document ids names, asked in one batch. Telegram answers only
/// what it knows; an error leaves the caller without documents (the tiles fall back to text).
fn emoji_documents(account: &Account, ids: &[i64], why: &str) -> Vec<tl::types::Document> {
    let documents = match account.ask(&tl::functions::messages::GetCustomEmojiDocuments { document_id: ids.to_vec() }) {
        Ok(documents) => documents,
        Err(fault) => {
            eprintln!("chatd: Telegram: {why}: {fault}");
            return Vec::new();
        }
    };
    documents.into_iter().map(|document| match document {
        tl::enums::Document::Document(document) => Some(document),
        tl::enums::Document::Empty(_) => None,
    }).flatten().collect()
}

/// The documents an id asks of a set: Telegram answers only the emoji it still keeps.
fn documents_of<'a>(documents: &'a [tl::types::Document], id: i64) -> Option<&'a tl::types::Document> {
    documents.iter().find(|document| document.id == id)
}

/// The topics' own pictures: one request for every icon the pages say, and a fetch for each
/// that is not on disk yet (the same file may hang off several topics). The pictures are the
/// emoji documents Telegram names in the topic list, small and shown at list size.
fn fetch_icons(account: &Account, forum: Who, topics: &[tl::enums::ForumTopic]) {
    // The topics that carry an icon: one pair per (emoji, row), so the rows that hang off
    // the same picture are each told when their picture lands.
    let mut icons: Vec<(i64, String)> = Vec::new();
    for topic in topics {
        let tl::enums::ForumTopic::Topic(topic) = topic else {
            continue;
        };
        let Some(icon) = topic.icon_emoji_id else {
            continue;
        };
        let row = thread_id(forum, topic.id);
        if icons.iter().any(|(held, held_row)| *held == icon && *held_row == row) {
            continue;
        }
        icons.push((icon, row));
    }
    let mut ids = icons.iter().map(|(icon, _)| *icon).collect::<Vec<i64>>();
    ids.sort_unstable();
    ids.dedup();
    if ids.is_empty() {
        return;
    }
    let documents = emoji_documents(account, &ids, "topic icons");
    // The picture's row: the topic whose row hung it, so the list refreshes on its turn.
    let wants = icons.iter().filter_map(|(icon, row)| {
        documents_of(&documents, *icon).map(|document| emoji_want(document, Some(row.clone())))
    }).collect();
    account.files.want(wants);
}

/// The custom emoji a set of document ids names, fetched whole into the media cache under the
/// name each id carries, so the rows that show them draw the picture instead of their text.
/// The rows named by `conversation` read again when the files land.
fn fetch_emoji(account: &Account, mut ids: Vec<i64>, conversation: &str, why: &str) {
    ids.sort_unstable();
    ids.dedup();
    if ids.is_empty() {
        return;
    }
    let documents = emoji_documents(account, &ids, why);
    let wants = ids.iter().filter_map(|id| {
        documents_of(&documents, *id).map(|document| emoji_want(document, Some(conversation.to_owned())))
    }).collect();
    account.files.want(wants);
}

/// A reaction's custom emoji: its document asked for and the file fetched into the media
/// cache under the same name the reaction carries, whole, the way a topic's icon is. The
/// rows read again when the pictures land, and the chips draw them instead of `:emoji:`.
pub(super) fn reaction_emoji(account: &Account, conversation: &str, messages: &[Message]) {
    fetch_emoji(
        account,
        messages.iter().flat_map(|message| content::reaction_emoji_ids(&message.reactions)).collect(),
        conversation,
        "reaction emoji",
    );
}

/// A message's own custom emoji: the premium emoji its text names, fetched whole under the
/// name its span carries (`e<document id>`). The text is the alt glyph Telegram chose; the row
/// draws the picture in its place once the file lands, and the glyph until then.
pub(super) fn text_emoji(account: &Account, conversation: &str, messages: &[Message]) {
    fetch_emoji(account, messages.iter().flat_map(content::text_emoji_ids).collect(), conversation, "message emoji");
}

/// Where in a conversation a page of history is wanted.
pub(super) enum Around<'a> {
    Newest,
    Before(&'a str),
    After(&'a str),
    At(&'a str),
}

/// The answered message when it is already known: the same page, or the store.
fn known_reply(account: &Account, conversation: &str, page: &HashMap<i32, (String, String, String)>, reply: i32) -> Option<(String, String, String)> {
    page.get(&reply).cloned().or_else(|| {
        let stored = account.ctx.stored_message(conversation, &reply.to_string()).ok().flatten()?;
        Some((stored.sender.id, stored.sender.name, stored.text))
    })
}

/// The reply line, including a partial quote or a reply that points at another chat.
fn reply_line(account: &Account, conversation: &str, page: &HashMap<i32, (String, String, String)>, reply: i32, note: Option<&content::ReplyNote>) -> ReplyTo {
    let elsewhere = note.is_some_and(|note| note.elsewhere);
    let known = if elsewhere { None } else { known_reply(account, conversation, page, reply) };
    let mut line = content::line_for(reply, known.as_ref(), note);
    let person = if elsewhere {
        note.and_then(|note| (!note.author_id.is_empty()).then(|| note.author_id.clone()))
    } else {
        known.and_then(|(person, _, _)| (!person.is_empty()).then_some(person))
    };
    if let Some(person) = person {
        line.person = Some(account.ctx.key(&person));
    }
    line
}

/// Where a message belongs: its chat, in a forum the thread of its topic, and in a
/// discussion group the thread of the comments a reply of it answers.
pub(super) fn conversation_of(account: &Account, mapped: &Mapped) -> String {
    match mapped.peer {
        Who::Channel(_) if account.dir().get(mapped.peer).is_some_and(|known| known.forum) => {
            thread_id(mapped.peer, mapped.topic.unwrap_or(1))
        }
        Who::Channel(_) => comments_thread(account, mapped).unwrap_or_else(|| mapped.peer.text()),
        peer => peer.text(),
    }
}

/// Finishes a mapped message for the conversation it goes to: the reply's line.
pub(super) fn finish(account: &Account, conversation: &str, mapped: &mut Mapped, page: &HashMap<i32, (String, String, String)>) {
    if let Some(reply) = mapped.reply {
        // The echo of the post is the thread's own anchor, not a message anyone has before
        // them: a comment that answers the post carries no quote line for it. A comment
        // answering another comment in the thread names that one.
        let anchor = account.live().discussion.iter().any(|(held, _, echo)| *held == conversation && *echo == reply);
        if !anchor {
            mapped.message.reply_to = Some(reply_line(account, conversation, page, reply, mapped.reply_note.as_ref()));
        }
    } else if mapped.reply_note.as_ref().is_some_and(|note| note.story) {
        mapped.message.reply_to = Some(reply_line(account, conversation, page, 0, mapped.reply_note.as_ref()));
    }
    // A pin names the message it points at. The words are filled once that message is known.
    content::quote_pin(&mut mapped.message);
    // Normalize forwarded/shared story peer key and hydrate deferred story media via
    // `stories.getStoriesByID` (never `stories.readStories`).
    if let Some(shared) = mapped.message.story.as_mut() {
        shared.peer = account.ctx.key(&shared.peer.id);
    }
    if let Some((story_peer, story_id)) = mapped.pending_story.take() {
        super::stories::hydrate_shared(account, story_peer, story_id, mapped);
    }
    // Preserve any previously saved speech-to-text transcripts across history refreshes.
    if !mapped.message.attachments.is_empty() {
        if let Ok(Some(stored)) = account.ctx.stored_message(conversation, &mapped.message.id) {
            for att in &mut mapped.message.attachments {
                if att.transcription.is_none() {
                    if let Some(prev) = stored.attachments.iter().find(|old| old.file.id == att.file.id) {
                        att.transcription = prev.transcription.clone();
                    }
                }
            }
        }
    }
    account.place(mapped.peer, mapped.id, conversation);
    comment_thread(account, conversation, mapped);
    for want in &mapped.wants {
        if let tl::enums::InputFileLocation::InputDocumentFileLocation(loc) = &want.location {
            if loc.thumb_size.is_empty() {
                super::catalog::remember_document(account, loc);
            }
        }
    }
}

/// The thread a channel post's comments hang off. The post carries the count; the row it opens
/// under is written with it, so the footer's ask never lands on a conversation that is not
/// there. The newest comment's time and the comments' unread only come with the pages that
/// read them, so the values a stored post keeps are kept on its way in again.
fn comment_thread(account: &Account, conversation: &str, mapped: &mut Mapped) {
    let Some(thread) = &mut mapped.message.thread else {
        return;
    };
    if let Ok(Some(stored)) = account.ctx.stored_message(conversation, &mapped.message.id) {
        if let Some(old) = &stored.thread {
            if old.id == thread.id {
                if old.last > thread.last {
                    thread.last = old.last;
                }
                thread.unread = old.unread;
            }
        }
    }
    let id = thread.id.clone();
    if matches!(account.ctx.known(&id), Ok(Some(_))) {
        return;
    }
    let mut row = ConversationRow::new(id, ConversationKind::Thread, "Comments");
    row.parent = Some(mapped.peer.text());
    row.root = Some(mapped.message.id.clone());
    // The row stands shut until the open of it learned where its comments go: without
    // that, a comment has nowhere to be written in Telegram's own terms.
    row.read_only = true;
    let _ = account.ctx.conversation(&row);
}

/// The discussion group behind a channel post and the echo of the post there: what
/// `getDiscussionMessage` names for the thread. Asked once (the cache of the connection
/// holds the answer), for its sends and for the comments Telegram maps back into it.
fn discussion(account: &Account, channel: Who, post: i32) -> Result<(Who, i32), Fault> {
    let thread = thread_id(channel, post);
    let held = account.live().discussion.iter().find(|(place, _, _)| *place == thread).map(|(_, who, echo)| (*who, *echo));
    if let Some(held) = held {
        return Ok(held);
    }
    let request = tl::functions::messages::GetDiscussionMessage { peer: account.input(channel)?, msg_id: post };
    let tl::enums::messages::DiscussionMessage::Message(found) = account.ask(&request)?;
    account.learn(&found.users, &found.chats);
    // How many comments the user has not read comes with the discussion, not with the post.
    comment_unread(account, channel, post, found.unread_count);
    // The answer is newest first, so the forwarded post that starts the thread comes last.
    // Its id is what a send answers, in the group that holds the thread.
    let Some((group, echo)) = found.messages.iter().rev().find_map(|message| match message {
        tl::enums::Message::Message(echo) => Some((Who::of(&echo.peer_id), echo.id)),
        _ => None,
    }) else {
        return Err(Fault::Net("Telegram said the discussion with nothing in it.".to_owned()));
    };
    let mut live = account.live();
    if live.discussion.len() >= DISCUSSIONS {
        live.discussion.pop_front();
    }
    live.discussion.push_back((thread, group, echo));
    Ok((group, echo))
}

/// Where a send in a comments thread goes: the discussion group behind the post, answering
/// the echo of the post there, as Telegram's own apps keep them. `None` for any other
/// conversation, which sends under its own peer and header.
pub(super) fn comment_target(account: &Account, conversation: &str) -> Result<Option<(Who, i32)>, Fault> {
    let Some((who @ Who::Channel(_), Some(post))) = Who::parse(conversation) else {
        return Ok(None);
    };
    // A broadcast channel, and not a forum: its threads are the comments of a post, which
    // are held in the linked discussion group.
    if !account.dir().get(who).is_some_and(|known| known.broadcast) {
        return Ok(None);
    }
    Ok(Some(discussion(account, who, post)?))
}

/// The row of a comments thread was written read-only, because a comment had nowhere to
/// go until Telegram named the discussion group behind the post. It does now: an open
/// that got its answer says post, once, and keeps everything else the row stood for.
fn comment_row(account: &Account, thread: &str, channel: Who, post: i32) {
    let Ok(Some(row)) = account.ctx.known(thread) else {
        return;
    };
    if !row.read_only {
        return;
    }
    let mut fresh = ConversationRow::new(thread, ConversationKind::Thread, row.title.as_str());
    fresh.parent = Some(channel.text());
    fresh.root = Some(post.to_string());
    let _ = account.ctx.conversation(&fresh);
}

/// The comments thread a message in the discussion group belongs to: one already opened
/// names the echo its reply answers. `None` leaves the message with the group's own id,
/// for a conversation of the group itself.
fn comments_thread(account: &Account, mapped: &Mapped) -> Option<String> {
    if let Some(top) = mapped.discussion_top {
        return echo_thread(account, mapped.peer, Some(top));
    }
    let reply = mapped.reply?;
    // A send may be echoed without a top id. If it answers a comment we already
    // placed, it belongs with that comment. Only use threads of a linked post here.
    echo_thread(account, mapped.peer, Some(reply)).or_else(|| {
        let placed = account.placed(Some(mapped.peer), reply)?;
        account.live().discussion.iter()
            .any(|(thread, group, _)| *thread == placed && *group == mapped.peer)
            .then_some(placed)
    })
}

/// The comments thread of the discussion group an update belongs to: the thread that was
/// opened names the echo its post says again there, and the update carries it as its `top`.
/// `None` for the group's own messages.
pub(super) fn echo_thread(account: &Account, group: Who, top: Option<i32>) -> Option<String> {
    let echo = top?;
    account.live().discussion.iter().find(|(_, held, at)| *held == group && *at == echo).map(|(thread, _, _)| thread.clone())
}

/// The footer's "last reply": the newest comment's time, written onto the post it hangs off
/// once its comments were read. A page of the channel read later would otherwise stamp the
/// post anew without one (`comment_thread` keeps the value on its way in).
fn comment_time(account: &Account, post_at: Who, root: i32, sent: i64) {
    let Ok(Some(mut post)) = account.ctx.stored_message(&post_at.text(), &root.to_string()) else {
        return;
    };
    let Some(section) = post.thread.as_mut().filter(|section| section.last < sent) else {
        return;
    };
    section.last = sent;
    let _ = account.ctx.history(&post_at.text(), std::slice::from_ref(&post));
}

/// The comments' unread count, which comes with where the discussion is, onto the post whose
/// footer shows it. A count that did not change writes nothing.
pub(super) fn comment_unread(account: &Account, channel: Who, root: i32, unread: i32) {
    let Ok(Some(mut post)) = account.ctx.stored_message(&channel.text(), &root.to_string()) else {
        return;
    };
    let Some(section) = post.thread.as_mut() else {
        return;
    };
    let unread = unread.max(0) as u32;
    if section.unread == unread {
        return;
    }
    section.unread = unread;
    let _ = account.ctx.history(&channel.text(), std::slice::from_ref(&post));
}

fn raw_id(message: &tl::enums::Message) -> i32 {
    match message {
        tl::enums::Message::Message(message) => message.id,
        tl::enums::Message::Service(message) => message.id,
        tl::enums::Message::Empty(message) => message.id,
    }
}

/// A full page can start or end in the middle of an album. Telegram keeps at most ten items
/// in one, so one short read on that edge brings the rest. A short page is already whole.
fn complete_group(account: &Account, who: Who, topic: Option<i32>, raw: &mut Vec<tl::enums::Message>, older: bool) {
    if (raw.len() as i32) < PAGE {
        return;
    }
    let Some(edge) = (if older { raw.last() } else { raw.first() }) else {
        return;
    };
    let Some(group) = content::grouped_id(edge) else {
        return;
    };
    let edge_id = raw_id(edge);
    let edge_text = edge_id.to_string();
    let around = if older { Around::Before(&edge_text) } else { Around::After(&edge_text) };
    let extra = match fetch(account, who, topic, &around, 9) {
        Ok((extra, _)) => extra,
        Err(fault) => {
            tracing::warn!("chatd: Telegram: album: {fault}");
            return;
        }
    };
    let mut taken = Vec::new();
    for message in extra {
        let id = raw_id(&message);
        if id == edge_id || raw.iter().any(|have| raw_id(have) == id) {
            continue;
        }
        if content::grouped_id(&message) == Some(group) {
            taken.push(message);
        }
    }
    if older {
        raw.extend(taken);
    } else if !taken.is_empty() {
        taken.append(raw);
        *raw = taken;
    }
}

/// One request for a page of a conversation's messages, newest first as Telegram answers, and
/// whether Telegram said nothing is older than it.
fn fetch(account: &Account, who: Who, topic: Option<i32>, around: &Around, limit: i32) -> Result<(Vec<tl::enums::Message>, bool), Fault> {
    let peer = account.input(who)?;
    let number = |id: &str| id.parse::<i32>().unwrap_or(0);
    let (offset_id, add_offset) = match around {
        Around::Newest => (0, 0),
        Around::Before(id) => (number(id), 0),
        // Telegram counts back from the offset: a negative shift reads forward of it.
        Around::After(id) => (number(id), -limit),
        Around::At(id) => (number(id), -limit / 2),
    };
    let answer = match topic {
        // Unverified against a real forum: the General topic (id 1) is read the same way as any
        // other, as the replies to its first message.
        Some(msg_id) => account.ask(&tl::functions::messages::GetReplies {
            peer,
            msg_id,
            offset_id,
            offset_date: 0,
            add_offset,
            limit,
            max_id: 0,
            min_id: 0,
            hash: 0,
        })?,
        None => account.ask(&tl::functions::messages::GetHistory {
            peer,
            offset_id,
            offset_date: 0,
            add_offset,
            limit,
            max_id: 0,
            min_id: 0,
            hash: 0,
        })?,
    };
    // `count` is everything the conversation holds, so a newest page that long is all of it.
    let (messages, chats, users, count) = match answer {
        tl::enums::messages::Messages::Messages(page) => (page.messages, page.chats, page.users, Some(0)),
        tl::enums::messages::Messages::Slice(page) => (page.messages, page.chats, page.users, Some(page.count)),
        tl::enums::messages::Messages::ChannelMessages(page) => (page.messages, page.chats, page.users, Some(page.count)),
        tl::enums::messages::Messages::NotModified(_) => (Vec::new(), Vec::new(), Vec::new(), None),
    };
    account.learn(&users, &chats);
    let start = count.is_some_and(|count| match around {
        Around::Newest => messages.len() as i32 >= count,
        Around::Before(_) => messages.is_empty(),
        _ => false,
    });
    Ok((messages, start))
}

/// Runs `work` on a thread of its own, behind whatever the user is waiting on: a page's
/// messages and pictures never wait for its view counts, its emoji files or its sponsored post.
/// With no `away` connection to hand to that thread, `work` is done here, in order.
fn later(account: &Account, away: Option<&Arc<Account>>, name: &str, work: impl FnOnce(&Account) + Send + 'static) {
    let Some(away) = away else {
        work(account);
        return;
    };
    let away = away.clone();
    let spawned = std::thread::Builder::new().name(name.to_owned()).spawn(move || {
        if !away.ctx.stopped() {
            work(&away);
        }
    });
    if let Err(err) = spawned {
        tracing::warn!("chatd: Telegram: {name}: {err}");
    }
}

/// Reads one page and records it, and answers its newest message. What a row of it shows is
/// queued to be fetched: the user is looking at this conversation. The page is recorded and its
/// pictures queued before anything else is asked of Telegram: what came inside the messages (a
/// stripped preview) is on disk in one write before the page is, so the first read of it
/// already names a path for each, and the rest (a broadcast's view counts, the emoji files, the
/// comments' time) follows on its own thread.
pub(super) fn history(account: &Account, conversation: &str, around: Around) -> Option<Message> {
    read_page(account, None, conversation, around)
}

/// [`history`] for the conversation the user is waiting on: what is asked of Telegram besides
/// the page and its pictures is asked on a thread of its own.
pub(super) fn history_off(account: &Arc<Account>, conversation: &str, around: Around) -> Option<Message> {
    read_page(account, Some(account), conversation, around)
}

fn read_page(account: &Account, away: Option<&Arc<Account>>, conversation: &str, around: Around) -> Option<Message> {
    let (who, topic) = Who::parse(conversation)?;
    if topic.is_none() {
        filing::refresh_timed_mute(account, who);
    }
    if let Around::After(after) = &around {
        let mut live = account.live();
        live.after.retain(|(_, _, at)| at.elapsed() < AFTER_FRESH);
        if live.after.iter().any(|(place, id, _)| place == conversation && id == after) {
            return None;
        }
        if live.after.len() >= 32 {
            live.after.pop_front();
        }
        live.after.push_back((conversation.to_owned(), (*after).to_owned(), Instant::now()));
    }
    let (mut raw, start) = match fetch(account, who, topic, &around, PAGE) {
        Ok(page) => page,
        Err(fault) => {
            tracing::warn!("chatd: Telegram: history: {fault}");
            return None;
        }
    };
    if (raw.len() as i32) >= PAGE {
        complete_group(account, who, topic, &mut raw, true);
        if !matches!(around, Around::Newest) {
            complete_group(account, who, topic, &mut raw, false);
        }
    }
    super::catalog::name_effects(account, raw.iter());
    let mapped: Vec<Mapped> = {
        let dir = account.dir();
        raw.iter().filter_map(|message| content::map(&dir, message)).collect()
    };
    live::remember(account, conversation, &mapped);
    let mut grouped = content::group_albums(mapped);
    for one in &mut grouped {
        if let Some(reply) = one.reply {
            if let Some(written) = live::written_id(account, reply) {
                if written != reply && written != one.id {
                    one.reply = Some(written);
                }
            }
        }
        if one.group.is_some() && one.message.client_id.is_none() {
            if let Ok(Some(stored)) = account.ctx.stored_message(conversation, &one.message.id) {
                one.message.client_id = stored.client_id;
            }
        }
    }
    let mut page: HashMap<i32, (String, String, String)> = HashMap::new();
    for one in &grouped {
        let entry = (one.message.sender.id.clone(), one.message.sender.name.clone(), one.message.text.clone());
        page.insert(one.id, entry.clone());
        for member in &one.members {
            page.insert(*member, entry.clone());
        }
    }
    let mut wants = Vec::new();
    let mut authors = HashSet::new();
    for one in &mut grouped {
        finish(account, conversation, one, &page);
        for member in &one.members {
            if *member != one.id {
                account.place(one.peer, *member, conversation);
            }
        }
        wants.append(&mut one.wants);
        if let Some((author, None)) = Who::parse(&one.message.sender.id) {
            authors.insert(author);
        }
    }
    let messages: Vec<Message> = grouped.iter().map(|one| one.message.clone()).collect();
    // A broadcast channel's posts show how many saw them: one ask covers the page, made after
    // the page is shown, and the counts are written to the posts when they arrive.
    let broadcast = topic.is_none() && account.dir().get(who).is_some_and(|known| known.broadcast);
    // The newest page is whole: a stored message inside its range that Telegram no longer
    // lists was deleted while we were away. An album keeps one id, so a photo that used to
    // be its own row and now belongs to that grid is deleted too.
    if let Around::Newest = &around {
        let mut ids: Vec<i32> = raw.iter().map(raw_id).collect();
        ids.sort_unstable();
        if let (Some(oldest), Some(newest)) = (ids.first(), ids.last()) {
            let kept: HashSet<i32> = grouped.iter().map(|one| one.id).collect();
            let stored = account.ctx.stored_ids(conversation, &oldest.to_string(), &newest.to_string(), 200).unwrap_or_default();
            for gone in stored.into_iter().filter(|id| id.parse::<i32>().ok().is_none_or(|id| !kept.contains(&id))) {
                let _ = account.ctx.deleted(conversation, &gone);
            }
        }
    }
    wants.extend(avatar(account, who));
    wants.extend(authors.into_iter().take(20).filter_map(|author| avatar(account, author)));
    // What came inside the messages is on disk, in one write, before the page is told to the
    // shell: its first read of the page already has a path for every stripped preview.
    account.files.keep_inline(&mut wants);
    if !start && matches!(around, Around::Newest) {
        account.ctx.history_goes_on(conversation);
    }
    let _ = account.ctx.history(conversation, &messages);
    if start {
        account.ctx.history_starts(conversation, &messages, if let Around::Before(id) = &around { Some(id) } else { None });
    }
    // The pictures go in line at once: nothing asked of Telegram below waits for them.
    account.files.want(wants);
    let newest = messages.first().map(|message| message.sent);
    let (place, page) = (conversation.to_owned(), messages.clone());
    later(account, away, "telegram-page", move |account| {
        if broadcast {
            let ids: Vec<i32> = page.iter().filter_map(|message| message.id.parse().ok()).collect();
            for (id, (views, shares)) in post_counts(account, who, ids, false) {
                let _ = account.ctx.post_counts(&place, &id.to_string(), views, shares);
            }
        }
        // A thread of comments read: its newest time is the post's footer's "last reply", and the
        // post carries the count but not the time. A forum's topics are asked the same way, but
        // they carry no comment section and stand as rows of their own.
        if let Some((parent, Some(root))) = Who::parse(&place) {
            if account.dir().get(parent).is_some_and(|known| known.broadcast) {
                if let Some(newest) = newest {
                    comment_time(account, parent, root, newest);
                }
            }
        }
        // The reactions' custom emoji on this page: their files land for the chips while the
        // user is looking at the conversation.
        reaction_emoji(account, &place, &page);
        // The premium emoji in the page's own text: their files land for the rows the same way,
        // and the alt glyph stands only until they do.
        text_emoji(account, &place, &page);
    });
    messages.into_iter().next()
}

/// `messages.getMessagesViews` for these posts: each one's views and shares, where Telegram
/// counts them. With `increment` Telegram counts this account as having seen each.
fn post_counts(account: &Account, channel: Who, ids: Vec<i32>, increment: bool) -> HashMap<i32, (Option<u32>, Option<u32>)> {
    if ids.is_empty() {
        return HashMap::new();
    }
    let Ok(peer) = account.input(channel) else {
        return HashMap::new();
    };
    let request = tl::functions::messages::GetMessagesViews { peer, id: ids, increment };
    let Ok(tl::enums::messages::MessageViews::Views(found)) = account.ask(&request) else {
        return HashMap::new();
    };
    account.learn(&found.users, &found.chats);
    // Telegram answers in the order it was asked: no id comes back with a count.
    let count = |count: Option<i32>| count.map(|count| count.max(0) as u32);
    request
        .id
        .iter()
        .zip(found.views.iter())
        .map(|(id, one)| {
            let tl::enums::MessageViews::Views(counts) = one;
            (*id, (count(counts.views), count(counts.forwards)))
        })
        .collect()
}

/// The user read a broadcast channel up to `max_id` on screen: those posts are told to
/// Telegram as viewed, once each, and their new counts are written.
/// shortcut: only the posts read since the last telling count (the first telling counts the
/// one post named), so a post scrolled back to is not counted; upgrade when the shell says
/// which rows are on screen.
pub(super) fn viewed(account: &Account, conversation: &str, channel: Who, max_id: i32) {
    if !account.dir().get(channel).is_some_and(|known| known.broadcast) {
        return;
    }
    let from = {
        let mut live = account.live();
        let before = live.viewed.insert(channel, max_id);
        match before {
            Some(before) if before >= max_id => {
                live.viewed.insert(channel, before);
                return;
            }
            Some(before) => before + 1,
            None => max_id,
        }
    };
    let ids: Vec<i32> = account
        .ctx
        .stored_ids(conversation, &from.to_string(), &max_id.to_string(), 100)
        .unwrap_or_default()
        .iter()
        .filter_map(|id| id.parse().ok())
        .collect();
    for (id, (views, shares)) in post_counts(account, channel, ids, true) {
        let _ = account.ctx.post_counts(conversation, &id.to_string(), views, shares);
    }
}

/// The user opened a conversation.
pub(super) fn backfill(account: &Arc<Account>, conversation: &str) {
    let Some((who, topic)) = Who::parse(conversation) else {
        return;
    };
    account.here();
    let (forum, broadcast) = {
        let dir = account.dir();
        let known = dir.get(who);
        (known.is_some_and(|known| known.forum), known.is_some_and(|known| known.broadcast))
    };
    // A forum's own row holds no messages: opening it lists its topics.
    if forum && topic.is_none() {
        if let Err(fault) = topics(account, who) {
            tracing::warn!("chatd: Telegram: topics: {fault}");
        }
        return;
    }
    // A comments thread under a channel post: its open asks Telegram once where the
    // comments are written — the row said read-only until it did — and with the answer
    // the page of the thread reads as any other's, under the post's id as before.
    if broadcast {
        if let Some(post) = topic {
            match discussion(account, who, post) {
                Ok(_) => comment_row(account, conversation, who, post),
                Err(fault) => tracing::warn!("chatd: Telegram: comments: {fault}"),
            }
        }
    }
    let newest = history_off(account, conversation, Around::Newest);
    let calls = topic.is_none() && matches!(who, Who::Group(_) | Who::Channel(_));
    // The sponsored post belongs at the foot of the channel's own page; a comments thread
    // under one of its posts is read the same way but is not that page.
    let ads = broadcast && topic.is_none();
    // Neither is asked before the page's messages and pictures are on their way to the shell:
    // each is a round trip of its own, and the user is waiting on the page.
    if calls || ads {
        let place = conversation.to_owned();
        later(account, Some(account), "telegram-open", move |account| {
            if calls {
                super::group_call::open_chat(account, who);
            }
            if ads {
                sponsored(account, who, &place, newest);
            }
        });
    }
}

/// A channel's sponsored message, which the terms require a client that shows channels to show.
/// Asked when the channel is opened, at most once in five minutes as Telegram asks; told to
/// Telegram as viewed once it is on screen (`ads_on_screen`), once for each, and told of a
/// follow when its link is followed (`followed`).
// CONTRACT: there is no kind for an advertisement, so it is a message at the foot of the
// channel with a card marked `sponsored` that says "Sponsored".
fn sponsored(account: &Account, channel: Who, conversation: &str, newest: Option<Message>) {
    let Ok(peer) = account.input(channel) else {
        return;
    };
    {
        let mut live = account.live();
        live.ads.retain(|(_, at)| at.elapsed() < ADS_FRESH);
        if live.ads.iter().any(|(place, _)| place == conversation) {
            drop(live);
            ads_on_screen(account, &account.ctx.watching());
            return;
        }
        if live.ads.len() >= 32 {
            live.ads.remove(0);
        }
        live.ads.push((conversation.to_owned(), Instant::now()));
    }
    let note = format!("sponsored:{conversation}");
    if let Some(old) = account.ctx.note(&note).filter(|old| !old.is_empty()) {
        let _ = account.ctx.deleted(conversation, &old);
        account.ctx.set_note(&note, "");
    }
    let request = tl::functions::messages::GetSponsoredMessages { peer, msg_id: None };
    let Ok(tl::enums::messages::SponsoredMessages::Messages(found)) = account.ask(&request) else {
        return;
    };
    account.learn(&found.users, &found.chats);
    let Some(tl::enums::SponsoredMessage::Message(ad)) = found.messages.first() else {
        return;
    };
    let id = format!("ad{}", ad.random_id.iter().map(|byte| format!("{byte:02x}")).collect::<String>());
    // It sorts after the channel's newest message without moving the channel in the Inbox.
    let sent = newest.as_ref().map_or_else(now, |newest| newest.sent);
    let mut message = Message::plain(id.clone(), ad.title.clone(), ad.message.clone(), sent, false);
    message.spans = content::spans(&ad.message, ad.entities.as_deref().unwrap_or(&[]));
    // The button is the last line, and the whole of it is the link.
    if !ad.url.is_empty() && !ad.button_text.is_empty() {
        let start = message.text.len() + usize::from(!message.text.is_empty());
        if start > 0 {
            message.text.push('\n');
        }
        message.text.push_str(&ad.button_text);
        message.spans.push(Span { start: start as u32, end: message.text.len() as u32, style: Style::Link { url: ad.url.clone() } });
    }
    message.card = Some(Box::new(Card {
        title: if ad.recommended { "Recommended".to_owned() } else { "Sponsored".to_owned() },
        footer: ad.sponsor_info.clone().or_else(|| ad.additional_info.clone()).unwrap_or_default(),
        sponsored: true,
        ..Card::default()
    }));
    if account.ctx.history(conversation, std::slice::from_ref(&message)).is_ok() {
        account.ctx.set_note(&note, &id);
        // The store previews whatever it recorded last at the newest time, and the advertisement
        // shares that time so it takes the line. The channel's own post is put back on the row:
        // an advertisement is never what the Inbox shows of a channel.
        if let Some(newest) = newest {
            let line = PreviewLine {
                id: newest.id.clone(),
                text: preview_text(&newest),
                sender: newest.sender.name.clone(),
                mine: newest.outgoing,
                sent: newest.sent,
                expires_at: newest.expires_at,
            };
            let _ = account.ctx.preview(conversation, &line);
        }
        {
            // The same advertisement asked again later is still told as viewed only once.
            let mut live = account.live();
            let viewed = live.shown.iter().any(|(_, random, viewed)| *random == ad.random_id && *viewed);
            live.shown.push((conversation.to_owned(), ad.random_id.clone(), viewed));
        }
        ads_on_screen(account, &account.ctx.watching());
    }
}

/// The open conversation is a channel whose sponsored message has not been told as viewed: it
/// is now, once.
fn ads_on_screen(account: &Account, watching: &Watching) {
    let Some(open) = watching.conversation.as_ref().filter(|open| open.account() == account.ctx.account) else {
        return;
    };
    let due: Vec<Vec<u8>> = {
        let mut live = account.live();
        if live.shown.len() > 64 {
            let extra = live.shown.len() - 64;
            live.shown.drain(..extra);
        }
        let mut due = Vec::new();
        for (place, random, viewed) in live.shown.iter_mut() {
            if *place == open.id && !*viewed {
                *viewed = true;
                due.push(random.clone());
            }
        }
        due
    };
    for random_id in due {
        let _ = account.ask(&tl::functions::messages::ViewSponsoredMessage { random_id });
    }
}

/// The user followed a link out of a message (the shell is opening it). Only a broadcast
/// channel's ad names a `random_id` (`random_of`): a post's id or anything else decodes to
/// nothing, and Telegram hears nothing, though the link opens all the same.
pub(super) fn followed(account: &Account, conversation: &str, message_id: &str) {
    let Some((who, _)) = Who::parse(conversation) else {
        return;
    };
    if !account.dir().get(who).is_some_and(|known| known.broadcast) {
        return;
    }
    let Some(random_id) = random_of(message_id) else {
        return;
    };
    let _ = account.ask(&tl::functions::messages::ClickSponsoredMessage { media: false, fullscreen: false, random_id });
}

/// The ad id the store knows the ad by is its `random_id` in hex behind "ad" (`sponsored`);
/// the bytes come back.
fn random_of(message_id: &str) -> Option<Vec<u8>> {
    let hex = message_id.strip_prefix("ad")?;
    if hex.is_empty() || hex.len() % 2 != 0 {
        return None;
    }
    (0..hex.len()).step_by(2).map(|at| u8::from_str_radix(&hex[at..at + 2], 16).ok()).collect()
}

/// A list of Telegram's messages as the contract's, for the conversation they are in, and the
/// pictures they show. Nothing is recorded.
pub(super) fn mapped(account: &Account, conversation: &str, raw: &[tl::enums::Message]) -> (Vec<Message>, Vec<Want>) {
    super::catalog::name_effects(account, raw.iter());
    let mut mapped: Vec<Mapped> = {
        let dir = account.dir();
        raw.iter().filter_map(|message| content::map(&dir, message)).collect()
    };
    let page: HashMap<i32, (String, String, String)> =
        mapped.iter().map(|one| (one.id, (one.message.sender.id.clone(), one.message.sender.name.clone(), one.message.text.clone()))).collect();
    let mut wants = Vec::new();
    for one in &mut mapped {
        finish(account, conversation, one, &page);
        wants.append(&mut one.wants);
    }
    (mapped.into_iter().map(|one| one.message).collect(), wants)
}

/// What a `messages.search` answer holds, and the count Telegram keeps for it.
pub(super) fn searched(account: &Account, answer: tl::enums::messages::Messages) -> (Vec<tl::enums::Message>, Option<u32>) {
    let (messages, chats, users, count) = match answer {
        tl::enums::messages::Messages::Messages(page) => {
            let count = page.messages.len() as u32;
            (page.messages, page.chats, page.users, Some(count))
        }
        tl::enums::messages::Messages::Slice(page) => (page.messages, page.chats, page.users, Some(page.count.max(0) as u32)),
        tl::enums::messages::Messages::ChannelMessages(page) => (page.messages, page.chats, page.users, Some(page.count.max(0) as u32)),
        tl::enums::messages::Messages::NotModified(_) => (Vec::new(), Vec::new(), Vec::new(), None),
    };
    account.learn(&users, &chats);
    (messages, count)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_contacts_hash_is_telegrams_over_the_saved_count_and_the_sorted_ids() {
        assert_eq!(telegram_hash([]), 0);
        assert_eq!(telegram_hash([5]), 5);
        // One more step by hand: 5 shifted and folded, then 7 added.
        let mut hash: u64 = 5;
        hash ^= hash >> 21;
        hash ^= hash << 35;
        hash ^= hash >> 4;
        assert_eq!(telegram_hash([5, 7]), hash.wrapping_add(7) as i64);
        // The order Telegram listed them in does not matter; the saved count does.
        assert_eq!(contacts_hash(2, &[30, 10]), contacts_hash(2, &[10, 30]));
        assert_ne!(contacts_hash(2, &[10, 30]), contacts_hash(3, &[10, 30]));
        assert_ne!(contacts_hash(1, &[10]), 0);
    }

    #[test]
    fn an_ad_id_decodes_to_its_random_id_and_any_other_id_decodes_to_nothing() {
        assert_eq!(random_of("adad01"), Some(vec![0xad, 0x01]));
        assert_eq!(random_of("adc0ffee"), Some(vec![0xc0, 0xff, 0xee]));
        assert_eq!(random_of("5"), None);
        assert_eq!(random_of("adlemon"), None);
        assert_eq!(random_of("ad"), None);
    }
}
