//! What Telegram says unasked, applied to the store and the hub as it arrives.

use super::content::{self, Mapped};
use super::peers::{thread_id, Who};
use super::sync::{self, conversation_of, ensure_row, finish};
use super::{filing, presence, Account, Options, TYPING_SHOWN};
use grammers_tl_types as tl;
use protocol::Message;
use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};
use tl::enums::Update;

/// The conversation a peer's update is about; in a forum, the thread of the topic it names,
/// and in a discussion group the comments thread when the update names the echo it answers.
fn place(account: &Account, who: Who, topic: Option<i32>) -> String {
    match who {
        Who::Channel(_) if account.dir().get(who).is_some_and(|known| known.forum) => thread_id(who, topic.unwrap_or(1)),
        Who::Channel(_) => sync::echo_thread(account, who, topic).unwrap_or_else(|| who.text()),
        who => who.text(),
    }
}

/// Maps a message and makes sure its conversation is recorded. `None` for one that cannot be
/// placed (an empty message, a chat Telegram never described).
fn placed(account: &Account, raw: &tl::enums::Message) -> Option<(String, Mapped)> {
    super::catalog::name_effects(account, std::iter::once(raw));
    let mut mapped = content::map(&account.dir(), raw)?;
    let conversation = conversation_of(account, &mapped);
    // A topic's first message has the forum's row made for it (`ensure_row`); a comment of
    // the discussion group is mapped under the row the post already wrote, and the group's
    // own row is not what this message calls for.
    let ensure = if conversation == mapped.peer.text() {
        Some((mapped.peer, None))
    } else if account.dir().get(mapped.peer).is_some_and(|known| known.forum) {
        Some((mapped.peer, Some(mapped.topic.unwrap_or(1))))
    } else {
        None
    };
    if !match ensure {
        Some((who, topic)) => ensure_row(account, who, topic),
        None => matches!(account.ctx.known(&conversation), Ok(Some(_))),
    } {
        return None;
    }
    finish(account, &conversation, &mut mapped, &HashMap::new());
    Some((conversation, mapped))
}

/// Albums held while connected. Each is at most ten items, and the list itself is capped.
const ALBUMS: usize = 64;
const ALBUM_PARTS: usize = 10;

pub(super) struct HeldAlbum {
    pub group: i64,
    pub peer: Who,
    pub conversation: String,
    pub written: i32,
    pub parts: Vec<Mapped>,
}

pub(super) struct Folded {
    pub message: Message,
    pub wants: Vec<content::Want>,
    pub peer: Who,
    pub members: Vec<i32>,
    pub replaced: Option<i32>,
}

fn upsert_part(parts: &mut Vec<Mapped>, mut part: Mapped) {
    if let Some(existing) = parts.iter_mut().find(|one| one.id == part.id) {
        if part.message.client_id.is_none() {
            part.message.client_id = existing.message.client_id.clone();
        }
        *existing = part;
        return;
    }
    if parts.len() >= ALBUM_PARTS {
        return;
    }
    parts.push(part);
}

fn album_mut<'a>(live: &'a mut super::Live, peer: Who, group: i64, conversation: &str) -> &'a mut HeldAlbum {
    if !live.albums.iter().any(|album| album.peer == peer && album.group == group) && live.albums.len() >= ALBUMS {
        live.albums.pop_front();
    }
    if let Some(at) = live.albums.iter().position(|album| album.peer == peer && album.group == group) {
        live.albums[at].conversation = conversation.to_owned();
        return &mut live.albums[at];
    }
    live.albums.push_back(HeldAlbum { group, peer, conversation: conversation.to_owned(), written: 0, parts: Vec::new() });
    live.albums.back_mut().expect("the album was just stored")
}

/// Folds one item into its album and returns the row to write. `None` when the item is not grouped.
pub(super) fn fold(account: &Account, conversation: &str, part: Mapped) -> Option<Folded> {
    let group = part.group?;
    let peer = part.peer;
    let mut live = account.live();
    let album = album_mut(&mut live, peer, group, conversation);
    let previous = album.written;
    upsert_part(&mut album.parts, part);
    let merged = content::merge_album(&album.parts);
    album.written = merged.id;
    let replaced = (previous != 0 && previous != merged.id).then_some(previous);
    Some(Folded { message: merged.message, wants: merged.wants, peer, members: merged.members, replaced })
}

/// Remembers the albums on a history page, so a later edit, reaction or deletion finds them.
pub(super) fn remember(account: &Account, conversation: &str, items: &[Mapped]) {
    let mut groups = Vec::new();
    for item in items {
        if let Some(group) = item.group {
            if !groups.contains(&(item.peer, group)) {
                groups.push((item.peer, group));
            }
        }
    }
    if groups.is_empty() {
        return;
    }
    let mut live = account.live();
    for (peer, group) in groups {
        let mut parts: Vec<Mapped> = items.iter().filter(|item| item.peer == peer && item.group == Some(group)).cloned().collect();
        let album = album_mut(&mut live, peer, group, conversation);
        for part in &mut parts {
            if part.message.client_id.is_none() {
                part.message.client_id = album.parts.iter().find(|old| old.id == part.id).and_then(|old| old.message.client_id.clone());
            }
        }
        let previous = album.written;
        album.parts = parts;
        album.written = album.parts.iter().map(|part| part.id).min().unwrap_or(previous);
    }
}

/// The row id an album item was written under.
pub(super) fn written_id(account: &Account, message: i32) -> Option<i32> {
    account.live().albums.iter().find(|album| album.parts.iter().any(|part| part.id == message) || album.written == message).map(|album| album.written)
}

fn group_of(account: &Account, conversation: &str, message: i32) -> Option<i64> {
    account.live().albums.iter().find(|album| album.conversation == conversation && album.parts.iter().any(|part| part.id == message)).map(|album| album.group)
}

fn keep_client_id(account: &Account, conversation: &str, message: &mut Message) {
    if message.client_id.is_some() {
        return;
    }
    if let Ok(Some(stored)) = account.ctx.stored_message(conversation, &message.id) {
        message.client_id = stored.client_id;
    }
}

/// Drops one item from its album and rewrites the grid. `false` when `message` is not in one.
pub(super) fn drop_member(account: &Account, conversation: &str, message: i32) -> bool {
    let outcome = {
        let mut live = account.live();
        let Some(at) = live.albums.iter().position(|album| {
            album.conversation == conversation && (album.parts.iter().any(|part| part.id == message) || album.written == message)
        }) else {
            return false;
        };
        let album = &mut live.albums[at];
        let previous = album.written;
        album.parts.retain(|part| part.id != message);
        if album.parts.is_empty() {
            let written = album.written;
            live.albums.remove(at);
            drop(live);
            let _ = account.ctx.deleted(conversation, &written.to_string());
            if message != written {
                let _ = account.ctx.deleted(conversation, &message.to_string());
            }
            return true;
        } else {
            let merged = content::merge_album(&album.parts);
            let written = if album.parts.iter().any(|part| part.id == previous) { previous } else { merged.id };
            album.written = written;
            let mut row = merged.message;
            row.id = written.to_string();
            Some((written, row, previous))
        }
    };
    if let Some((written, mut row, previous)) = outcome {
        keep_client_id(account, conversation, &mut row);
        let _ = account.ctx.history(conversation, std::slice::from_ref(&row));
        if previous != written {
            let _ = account.ctx.deleted(conversation, &previous.to_string());
        }
        if message != written {
            let _ = account.ctx.deleted(conversation, &message.to_string());
        }
    }
    true
}

const PENDING_CHATS: usize = 100;
const PENDING_MESSAGES: usize = 32;
const CHAT_RETRY: Duration = Duration::from_secs(3);
const CHAT_RETRY_MAX: Duration = Duration::from_secs(120);

struct PendingChat {
    peer: Who,
    messages: VecDeque<Box<tl::enums::Message>>,
    next: Instant,
    retry: Duration,
}

/// Live messages waiting for their chat's dialog and notification settings. These carry over
/// a reconnect, where Telegram may resume the update stream after the messages it already sent.
#[derive(Default)]
pub(super) struct PendingChats {
    chats: VecDeque<PendingChat>,
    flood_until: Option<Instant>,
}

pub(super) fn pending_deadline(account: &Account) -> Option<Instant> {
    let pending = account.pending();
    let next = pending.chats.iter().map(|chat| chat.next).min()?;
    Some(next.max(pending.flood_until.unwrap_or(next)))
}

pub(super) fn flood_until(account: &Account) -> Option<Instant> {
    account.pending().flood_until.filter(|until| Instant::now() < *until)
}

pub(super) fn pause_for_flood(account: &Account, fault: &super::Fault) {
    if let Some(until) = fault.flood().and_then(|seconds| Instant::now().checked_add(Duration::from_secs(seconds))) {
        let mut pending = account.pending();
        pending.flood_until = Some(pending.flood_until.unwrap_or(until).max(until));
    }
}

pub(super) fn retry_pending(account: &Account) {
    let now = Instant::now();
    let peer = {
        let pending = account.pending();
        if pending.flood_until.is_some_and(|until| now < until) {
            return;
        }
        pending.chats.iter().find(|chat| chat.next <= now).map(|chat| chat.peer)
    };
    let Some(peer) = peer else { return };
    let result = sync::recover_live_chat(account, peer);
    if let Err(fault) = &result {
        pause_for_flood(account, fault);
    }
    let mut pending = account.pending();
    let Some(at) = pending.chats.iter().position(|chat| chat.peer == peer) else { return };
    match result {
        Ok(Some(through)) => {
            let Some(chat) = pending.chats.remove(at) else { return };
            drop(pending);
            {
                let mut live = account.live();
                live.recovered_through.retain(|(who, _)| *who != peer);
                if live.recovered_through.len() >= PENDING_CHATS {
                    live.recovered_through.pop_front();
                }
                live.recovered_through.push_back((peer, through));
            }
            for raw in chat.messages {
                // Telegram's dialog already counted these. An update that arrived after the
                // snapshot still counts live. A read on another device also comes with the dialog.
                deliver_message(account, &raw, false, raw.id() <= through);
            }
        }
        _ if sync::membership(account, peer) == Some(false) => {
            pending.chats.remove(at);
        }
        _ => {
            if let Some(mut chat) = pending.chats.remove(at) {
                chat.next = Instant::now() + chat.retry;
                chat.retry = (chat.retry * 2).min(CHAT_RETRY_MAX);
                pending.chats.push_back(chat);
            }
        }
    }
}

/// Queue an arriving update until we know the chat belongs here and how to notify for it.
/// Link previews waited for at once. Past this the oldest is forgotten and shows on a reload.
const PENDING_PAGES: usize = 64;

/// The id of the link preview Telegram is still building for this message.
fn pending_page(raw: &tl::enums::Message) -> Option<i64> {
    let tl::enums::Message::Message(message) = raw else {
        return None;
    };
    match message.media.as_ref()? {
        tl::enums::MessageMedia::WebPage(media) => match &media.webpage {
            tl::enums::WebPage::Pending(pending) => Some(pending.id),
            _ => None,
        },
        _ => None,
    }
}

/// A link preview finished: the message that waited for it is read again, now with its card.
fn page_ready(account: &Account, page: &tl::enums::WebPage) {
    let id = match page {
        tl::enums::WebPage::Page(page) => page.id,
        tl::enums::WebPage::Empty(page) => page.id,
        _ => return,
    };
    let waiting = {
        let mut live = account.live();
        let found = live.pending_pages.iter().position(|(page, _, _)| *page == id);
        found.and_then(|at| live.pending_pages.remove(at))
    };
    let Some((_, who, msg_id)) = waiting else {
        return;
    };
    if let Ok(Some(fresh)) = super::location::fetch_message(account, who, msg_id) {
        message(account, &fresh, true);
    }
}

fn message(account: &Account, raw: &tl::enums::Message, edit: bool) {
    let Some(peer) = sync::message_peer(raw) else { return };
    let membership = sync::membership(account, peer);
    if !matches!(peer, Who::User(_)) && membership != Some(false) {
        let needs_dialog = membership.is_none() || !matches!(account.ctx.known(&peer.text()), Ok(Some(_)));
        let mut pending = account.pending();
        if let Some(chat) = pending.chats.iter_mut().find(|chat| chat.peer == peer) {
            if let Some(held) = chat.messages.iter_mut().find(|held| held.id() == raw.id()) {
                **held = raw.clone();
            } else if !edit {
                if chat.messages.len() >= PENDING_MESSAGES {
                    chat.messages.pop_front();
                }
                chat.messages.push_back(Box::new(raw.clone()));
            }
            return;
        }
        if needs_dialog {
            if !edit {
                if pending.chats.len() >= PENDING_CHATS {
                    pending.chats.pop_front();
                }
                pending.chats.push_back(PendingChat {
                    peer, messages: VecDeque::from([Box::new(raw.clone())]), next: Instant::now(), retry: CHAT_RETRY,
                });
            }
            return;
        }
    }
    if let Some(page) = pending_page(raw) {
        let mut live = account.live();
        if live.pending_pages.len() >= PENDING_PAGES {
            live.pending_pages.pop_front();
        }
        live.pending_pages.push_back((page, peer, raw.id()));
    }
    let covered_by_dialog = account.live().recovered_through.iter().any(|(who, through)| *who == peer && raw.id() <= *through);
    deliver_message(account, raw, edit, covered_by_dialog);
}

fn dialog_counts(account: &Account, conversation: &str, peer: Who, covered_by_dialog: bool) -> bool {
    let forum = account.dir().get(peer).is_some_and(|known| known.forum);
    covered_by_dialog && (forum || conversation == peer.text())
}

fn publish(account: &Account, conversation: &str, message: &Message, raw_id: i32, fresh: bool, member: bool, counted: bool) {
    if fresh && member && !counted {
        let _ = account.ctx.message(conversation, message);
    } else if fresh && member && past_read(account, conversation, raw_id) {
        let _ = account.ctx.counted_message(conversation, message);
    } else {
        let _ = account.ctx.history(conversation, std::slice::from_ref(message));
    }
}

fn deliver_message(account: &Account, raw: &tl::enums::Message, edit: bool, covered_by_dialog: bool) {
    let Some((conversation, mut mapped)) = placed(account, raw) else {
        return;
    };
    if let tl::enums::Message::Message(msg) = raw {
        super::location::observe_message(account, &conversation, msg);
    }
    if let tl::enums::Message::Service(svc) = raw {
        match &svc.action {
            tl::enums::MessageAction::SetMessagesTtl(ttl) => {
                let _ = account.ctx.disappearing(&conversation, (ttl.period > 0).then_some(ttl.period as u32));
            }
            tl::enums::MessageAction::TopicCreate(created) => {
                let forum = Who::of(&svc.peer_id);
                sync::note_topic_create(account, forum, svc.id, &created.title, created.icon_color, created.icon_emoji_id, i64::from(svc.date));
            }
            tl::enums::MessageAction::TopicEdit(edited) => {
                let forum = Who::of(&svc.peer_id);
                let topic_id = svc.reply_to.as_ref().and_then(|r| match r {
                    tl::enums::MessageReplyHeader::Header(h) => h.reply_to_top_id.or(h.reply_to_msg_id),
                    _ => None,
                }).unwrap_or(1);
                sync::note_topic_edit(account, forum, topic_id, edited.title.as_deref(), edited.icon_emoji_id, edited.closed, edited.hidden);
            }
            tl::enums::MessageAction::NoForwardsToggle(toggle) => {
                let peer = Who::of(&svc.peer_id);
                account.dir().set_noforwards(peer, toggle.new_value);
                let _ = account.ctx.commands.send(crate::adapters::Command::Backfill(conversation.clone()));
            }
            tl::enums::MessageAction::ConferenceCall(conf) if !svc.out && !covered_by_dialog => {
                let inviter = svc.from_id.as_ref().map(Who::of).unwrap_or_else(|| Who::of(&svc.peer_id));
                super::conference::on_invite_message(account, svc.id, inviter, conf);
            }
            _ => {}
        }
    }
    let watching = account.ctx.watching();
    let open = watching.conversation.as_ref().is_some_and(|open| open.account() == account.ctx.account && open.id == conversation);
    let member = sync::member(account, mapped.peer);
    // Nonmembers can view comments. Only the thread on screen gets its live copy;
    // Telegram sends a separate @replies message for anything that needs their attention.
    if !member && !open {
        return;
    }
    if mapped.group.is_none() {
        mapped.group = group_of(account, &conversation, mapped.id);
    }
    let in_album = mapped.group.is_some();
    // An edit of something never stored is not news: it would count as a new unread message.
    // An album item was stored under the group's id, not its own.
    if edit && !in_album && !matches!(account.ctx.stored_message(&conversation, &mapped.message.id), Ok(Some(_))) {
        return;
    }
    // Our own message coming back: it replaces the one the shell is showing as pending.
    if mapped.message.outgoing {
        let mut live = account.live();
        if let Some(at) = live.sent.iter().position(|(id, _)| *id == mapped.id) {
            mapped.message.client_id = live.sent.remove(at).map(|(_, client_id)| client_id);
        }
    }
    if in_album {
        let Some(folded) = fold(account, &conversation, mapped) else {
            return;
        };
        if let Some(old) = folded.replaced {
            let _ = account.ctx.deleted(&conversation, &old.to_string());
        }
        let mut message = folded.message;
        keep_client_id(account, &conversation, &mut message);
        if edit && message.views.is_none() {
            if let Ok(Some(stored)) = account.ctx.stored_message(&conversation, &message.id) {
                message.views = stored.views;
            }
        }
        let fresh = folded.members.len() == 1 && folded.replaced.is_none() && !edit;
        let counted = dialog_counts(account, &conversation, folded.peer, covered_by_dialog);
        publish(account, &conversation, &message, raw.id(), fresh, member, counted);
        for id in &folded.members {
            account.place(folded.peer, *id, &conversation);
        }
        if open {
            sync::reaction_emoji(account, &conversation, std::slice::from_ref(&message));
            sync::text_emoji(account, &conversation, std::slice::from_ref(&message));
            account.files.want(folded.wants);
        }
        return;
    }
    // An edit says nothing of a channel post's views: the count the page read kept stands.
    if edit && mapped.message.views.is_none() {
        if let Ok(Some(stored)) = account.ctx.stored_message(&conversation, &mapped.message.id) {
            mapped.message.views = stored.views;
        }
    }
    let counted = dialog_counts(account, &conversation, mapped.peer, covered_by_dialog);
    publish(account, &conversation, &mapped.message, raw.id(), true, member, counted);
    // What it shows is fetched only when the user is looking at the conversation; otherwise
    // opening it fetches the page it is on.
    if open {
        sync::reaction_emoji(account, &conversation, std::slice::from_ref(&mapped.message));
        sync::text_emoji(account, &conversation, std::slice::from_ref(&mapped.message));
        account.files.want(mapped.wants);
    }
}

/// The message is newer than the conversation's read marker, or the conversation has none.
fn past_read(account: &Account, conversation: &str, id: i32) -> bool {
    account.ctx.read_up_to(conversation).and_then(|read| read.parse::<i32>().ok()).is_none_or(|read| id > read)
}

/// What an incoming action is. `None` means they stopped.
pub(super) fn noted(action: &tl::enums::SendMessageAction) -> Option<protocol::Compose> {
    use tl::enums::SendMessageAction::*;
    match action {
        SendMessageCancelAction => None,
        SendMessageRecordAudioAction => Some(protocol::Compose::RecordingVoice),
        SendMessageRecordVideoAction | SendMessageRecordRoundAction => Some(protocol::Compose::RecordingVideo),
        SendMessageUploadPhotoAction(_) => Some(protocol::Compose::UploadingPhoto),
        SendMessageUploadVideoAction(_) | SendMessageUploadRoundAction(_) => Some(protocol::Compose::UploadingVideo),
        SendMessageUploadAudioAction(_) => Some(protocol::Compose::UploadingAudio),
        SendMessageUploadDocumentAction(_) | SendMessageHistoryImportAction(_) => Some(protocol::Compose::UploadingFile),
        SendMessageChooseStickerAction => Some(protocol::Compose::ChoosingSticker),
        SendMessageGamePlayAction => Some(protocol::Compose::PlayingGame),
        SpeakingInGroupCallAction => Some(protocol::Compose::Speaking),
        _ => Some(protocol::Compose::Typing),
    }
}

/// The word a scripted wire logs for an action.
pub(super) fn action_word(action: &tl::enums::SendMessageAction) -> &'static str {
    match noted(action) {
        None => "cancel",
        Some(protocol::Compose::Typing) => "typing",
        Some(protocol::Compose::RecordingVoice) => "record-audio",
        Some(protocol::Compose::RecordingVideo) => "record-video",
        Some(protocol::Compose::UploadingPhoto) => "upload-photo",
        Some(protocol::Compose::UploadingVideo) => "upload-video",
        Some(protocol::Compose::UploadingAudio) => "upload-audio",
        Some(protocol::Compose::UploadingFile) => "upload-file",
        Some(protocol::Compose::ChoosingSticker) => "sticker",
        Some(protocol::Compose::PlayingGame) => "game",
        Some(protocol::Compose::Speaking) => "speaking",
        Some(protocol::Compose::Cancel) => "cancel",
    }
}

fn typing(account: &Account, conversation: String, from: Who, action: &tl::enums::SendMessageAction) {
    if from == Who::User(account.me) {
        return;
    }
    match noted(action) {
        None => account.ctx.typing_stopped(&conversation, &from.text()),
        Some(activity) => account.ctx.typing_as(&conversation, &from.text(), &account.dir().name(from), TYPING_SHOWN, activity),
    }
}

/// Another device read up to `max_id`, leaving `unread`.
fn read(account: &Account, conversation: &str, max_id: i32, unread: i32) {
    let Ok(Some(row)) = account.ctx.known(conversation) else {
        return;
    };
    let unread = unread.max(0) as u32;
    // Telegram counts mentions apart and does not repeat the count here: with nothing left
    // unread there are none, otherwise what was known stands.
    let mentions = if unread == 0 { 0 } else { row.mentions.min(unread) };
    let _ = account.ctx.counts(conversation, unread, mentions, Some(&max_id.to_string()), row.updated);
    if let Some((who, None)) = Who::parse(conversation) {
        filing::facts_changed(account, who, |facts| facts.read = unread == 0);
    }
}

fn reactions(account: &Account, conversation: &str, message: i32, update: &tl::enums::MessageReactions) {
    let Ok(Some(mut stored)) = account.ctx.stored_message(conversation, &message.to_string()) else {
        return;
    };
    stored.reactions = content::reactions_of(update);
    let _ = account.ctx.history(conversation, std::slice::from_ref(&stored));
    // The custom ones' pictures are asked for only while they are on screen; a page read
    // later covers a reaction that arrives to a conversation nobody is in.
    if account.ctx.watching().conversation.as_ref().is_some_and(|open| open.account() == account.ctx.account && open.id == conversation) {
        sync::reaction_emoji(account, conversation, std::slice::from_ref(&stored));
    }
}

/// Clears `media_unread` on a stored message (for both ours and theirs) and keeps the
/// conversation's unread mention count in sync when `readMessageContents` also consumed a mention.
pub(super) fn mark_contents_read(account: &Account, conversation: &str, id: i32) {
    let id_str = id.to_string();
    let stored = account.ctx.stored_message(conversation, &id_str).ok().flatten();
    let _ = account.ctx.mark_media_played(conversation, &id_str);
    let key = (conversation.to_owned(), id);
    let first_time = {
        let mut live = account.live();
        if live.contents_read.contains(&key) {
            false
        } else {
            if live.contents_read.len() >= 512 {
                live.contents_read.pop_front();
            }
            live.contents_read.push_back(key);
            true
        }
    };
    if first_time {
        if let Some(msg) = stored {
            if !msg.outgoing && msg.mentions_me {
                let _ = account.ctx.consume_mention(conversation);
            }
        }
    }
}

pub(super) fn apply(account: &Account, update: &Update) {
    // A pin or a folder: told row by row from what is held, never by reading every chat.
    if filing::apply(account, update) {
        return;
    }
    match update {
        Update::NewMessage(new) => {
            gone_from_schedule(account, &new.message);
            message(account, &new.message, false)
        }
        Update::NewChannelMessage(new) => message(account, &new.message, false),
        Update::EditMessage(edit) => message(account, &edit.message, true),
        Update::EditChannelMessage(edit) => message(account, &edit.message, true),
        Update::WebPage(ready) => page_ready(account, &ready.webpage),
        Update::ChannelWebPage(ready) => page_ready(account, &ready.webpage),
        Update::MessageId(named) => record_message_id(account, named.id, named.random_id),
        // Outside a channel a deletion names the messages and not their chat. The chat is
        // the one this connection saw, or the note written when the message arrived, which
        // outlives a reconnect. A channel that is not a forum names itself.
        Update::DeleteMessages(gone) => {
            for chat in &mut account.pending().chats {
                if matches!(chat.peer, Who::Group(_)) {
                    chat.messages.retain(|message| !gone.messages.contains(&message.id()));
                }
            }
            for id in &gone.messages {
                if let Some(conversation) = account.placed(None, *id) {
                    if !drop_member(account, &conversation, *id) {
                        let _ = account.ctx.deleted(&conversation, &id.to_string());
                    }
                    account.forget_placed(None, *id);
                }
            }
        }
        Update::DeleteChannelMessages(gone) => {
            let who = Who::Channel(gone.channel_id);
            if let Some(chat) = account.pending().chats.iter_mut().find(|chat| chat.peer == who) {
                chat.messages.retain(|message| !gone.messages.contains(&message.id()));
            }
            let forum = account.dir().get(who).is_some_and(|known| known.forum);
            for id in &gone.messages {
                let conversation = if forum { account.placed(Some(who), *id) } else { Some(who.text()) };
                if let Some(conversation) = conversation {
                    if !drop_member(account, &conversation, *id) {
                        let _ = account.ctx.deleted(&conversation, &id.to_string());
                    }
                    if forum {
                        account.forget_placed(Some(who), *id);
                    }
                }
            }
        }
        Update::UserTyping(typed) => {
            let from = Who::User(typed.user_id);
            typing(account, from.text(), from, &typed.action);
        }
        Update::ChatUserTyping(typed) => {
            let who = Who::Group(typed.chat_id);
            let from = Who::of(&typed.from_id);
            if matches!(typed.action, tl::enums::SendMessageAction::SpeakingInGroupCallAction) {
                super::group_call::on_speaking_typing(account, who, from);
            }
            typing(account, who.text(), from, &typed.action);
        }
        Update::ChannelUserTyping(typed) => {
            let who = Who::Channel(typed.channel_id);
            let from = Who::of(&typed.from_id);
            if matches!(typed.action, tl::enums::SendMessageAction::SpeakingInGroupCallAction) {
                super::group_call::on_speaking_typing(account, who, from);
            }
            let conversation = place(account, who, typed.top_msg_id);
            typing(account, conversation, from, &typed.action);
        }
        Update::UserStatus(status) => {
            let who = Who::User(status.user_id);
            let mine = status.user_id == account.me;
            let seen = super::peers::rough_seen(Some(&status.status));
            if !mine {
                if let Some(row) = account.dir().note_seen(who, seen.clone()) {
                    let _ = account.ctx.people(std::slice::from_ref(&row));
                }
            }
            let (owned, premium) = account.dir().get(who).map(|known| (known.contact, known.premium)).unwrap_or((false, false));
            let line = super::peers::row_status(mine, premium, &seen);
            account.ctx.presence(&who.text(), presence(Some(&status.status)), &line, owned || mine);
        }
        // The name rides the update itself. A short update carries no user object, so the
        // directory is patched here. A phone change is not stored: the next card reads it.
        Update::UserName(renamed) => {
            if let Some(row) = account.dir().rename(renamed.user_id, &renamed.first_name, &renamed.last_name, &renamed.usernames) {
                let _ = account.ctx.people(std::slice::from_ref(&row));
            }
        }
        Update::ReadHistoryInbox(seen) => {
            let conversation = place(account, Who::of(&seen.peer), seen.top_msg_id);
            read(account, &conversation, seen.max_id, seen.still_unread_count);
        }
        Update::ReadChannelInbox(seen) => read(account, &Who::Channel(seen.channel_id).text(), seen.max_id, seen.still_unread_count),
        // A channel post's counts, told while the channel is open.
        Update::ChannelMessageViews(seen) => {
            let _ = account.ctx.post_counts(&Who::Channel(seen.channel_id).text(), &seen.id.to_string(), Some(seen.views.max(0) as u32), None);
        }
        Update::ChannelMessageForwards(shared) => {
            let _ = account.ctx.post_counts(&Who::Channel(shared.channel_id).text(), &shared.id.to_string(), None, Some(shared.forwards.max(0) as u32));
        }
        // A pin or an unpin made on another device, or by someone else in the chat.
        Update::PinnedMessages(p) => {
            let conversation = Who::of(&p.peer).text();
            for id in &p.messages {
                let _ = account.ctx.pinned(&conversation, &id.to_string(), p.pinned);
            }
        }
        Update::PinnedChannelMessages(p) => {
            let who = Who::Channel(p.channel_id);
            let forum = account.dir().get(who).is_some_and(|known| known.forum);
            for id in &p.messages {
                let conversation = if forum { account.placed(Some(who), *id) } else { Some(who.text()) };
                if let Some(conversation) = conversation {
                    let _ = account.ctx.pinned(&conversation, &id.to_string(), p.pinned);
                }
            }
        }
        Update::PinnedForumTopic(p) => sync::note_topic_pin(account, Who::of(&p.peer), p.topic_id, p.pinned),
        Update::PinnedForumTopics(p) => {
            if let Some(order) = &p.order {
                sync::note_topic_pins(account, Who::of(&p.peer), order);
            }
        }
        Update::ChatParticipantDelete(changed) if changed.user_id == account.me => left(account, Who::Group(changed.chat_id)),
        Update::ChannelParticipant(changed) if changed.user_id == account.me => {
            use tl::enums::ChannelParticipant;
            if match &changed.new_participant {
                None | Some(ChannelParticipant::Left(_)) => true,
                Some(ChannelParticipant::Banned(banned)) => banned.left || matches!(&banned.banned_rights, tl::enums::ChatBannedRights::Rights(rights) if rights.view_messages),
                _ => false,
            } {
                left(account, Who::Channel(changed.channel_id));
            }
        }
        // Telegram's second tick: the other side read my messages up to here.
        Update::ReadHistoryOutbox(seen) => {
            let who = Who::of(&seen.peer);
            if who != Who::User(account.me) {
                let _ = account.ctx.seen(&who.text(), &seen.max_id.to_string());
            }
        }
        Update::ReadChannelOutbox(seen) => {
            let who = Who::Channel(seen.channel_id);
            if !account.dir().get(who).is_some_and(|known| known.broadcast || known.forum) {
                let _ = account.ctx.seen(&who.text(), &seen.max_id.to_string());
            }
        }
        // Voice / round video messages listened to (or unread mentions/reactions consumed):
        // clears the unplayed dot for both outgoing and incoming messages.
        Update::ReadMessagesContents(read) => {
            for &id in &read.messages {
                let conversation = account
                    .placed(None, id)
                    .or_else(|| account.ctx.conversation_of_message(&id.to_string()).ok().flatten());
                if let Some(conversation) = conversation {
                    mark_contents_read(account, &conversation, id);
                }
            }
        }
        Update::ChannelReadMessagesContents(read) => {
            let who = Who::Channel(read.channel_id);
            let forum = account.dir().get(who).is_some_and(|known| known.forum);
            for &id in &read.messages {
                let conversation = if read.top_msg_id.is_some() {
                    place(account, who, read.top_msg_id)
                } else if forum {
                    account.placed(Some(who), id).unwrap_or_else(|| place(account, who, None))
                } else {
                    who.text()
                };
                mark_contents_read(account, &conversation, id);
            }
        }
        // A scheduled message went, or was dropped: its placeholder goes.
        Update::DeleteScheduledMessages(gone) => {
            let conversation = Who::of(&gone.peer).text();
            for id in &gone.messages {
                let _ = account.ctx.deleted(&conversation, &format!("s{id}"));
            }
        }
        Update::MessageReactions(reacted) => {
            let conversation = place(account, Who::of(&reacted.peer), reacted.top_msg_id);
            let message = written_id(account, reacted.msg_id).unwrap_or(reacted.msg_id);
            reactions(account, &conversation, message, &reacted.reactions);
        }
        Update::TranscribedAudio(tr) => {
            let who = Who::of(&tr.peer);
            let conversation = account
                .placed(Some(who), tr.msg_id)
                .or_else(|| (!matches!(who, Who::Channel(_))).then(|| account.placed(None, tr.msg_id)).flatten())
                .unwrap_or_else(|| who.text());
            super::info::apply_transcript_update(account, &conversation, tr.msg_id, tr.transcription_id, &tr.text, tr.pending);
        }
        // A full poll replaces the card. Counts alone name each option by its bytes, which the
        // stored card does not keep, so a results-only update is left as it is.
        Update::MessagePoll(changed) => {
            let (Some(peer), Some(msg_id), Some(poll)) = (&changed.peer, changed.msg_id, changed.poll.as_ref()) else {
                return;
            };
            let tl::enums::Poll::Poll(poll) = poll;
            let tl::enums::PollResults::Results(results) = &changed.results;
            let conversation = place(account, Who::of(peer), changed.top_msg_id);
            let Ok(Some(mut stored)) = account.ctx.stored_message(&conversation, &msg_id.to_string()) else {
                return;
            };
            let card = content::poll_card(poll, results);
            stored.text = format!("Poll: {}", card.title);
            stored.card = Some(Box::new(card));
            let _ = account.ctx.history(&conversation, std::slice::from_ref(&stored));
        }
        // A draft typed (or cleared) on the phone while we are here, or ours echoed back.
        Update::PeerBlocked(changed) => {
            let who = Who::of(&changed.peer_id);
            if let Who::User(id) = who {
                account.set_user_blocked(id, changed.blocked);
                let contact = account.dir().get(who).is_some_and(|known| known.contact);
                let relation = super::block_choice(!changed.blocked, contact).1;
                let _ = account.ctx.relation(&who.text(), relation);
            }
        }
        Update::PendingJoinRequests(pending) => {
            // Kept by chatd, so it rides on the chat's row; the Details pane asks again.
            let who = Who::of(&pending.peer);
            account.ctx.set_pending_requests(&who.text(), pending.requests_pending.max(0) as u32);
            account.ctx.info_stale(&who.text());
        }
        Update::DraftMessage(drafted) => {
            let who = Who::of(&drafted.peer);
            let id = if account.dir().get(who).is_some_and(|known| known.forum) {
                // The draft of a forum belongs to the topic it was typed in; none named is
                // Telegram's naming of General.
                thread_id(who, drafted.top_msg_id.unwrap_or(1))
            } else {
                // A comments thread's draft rides the discussion group, kept under the
                // echo of its post: the thread's own id is where this row's draft belongs.
                sync::echo_thread(account, who, drafted.top_msg_id).unwrap_or_else(|| who.text())
            };
            let text = match &drafted.draft {
                tl::enums::DraftMessage::Message(draft) => content::draft_text(&draft.message, draft.entities.as_deref()),
                _ => String::new(),
            };
            let _ = account.ctx.draft(&id, &text);
        }
        Update::NotifySettings(settings) => match &settings.peer {
            tl::enums::NotifyPeer::Peer(peer) => {
                let who = Who::of(&peer.peer);
                let muted = sync::is_muted(account, who, &settings.notify_settings);
                let _ = account.ctx.muted(&who.text(), muted);
                let stamp = filing::mute_stamp(&settings.notify_settings);
                filing::facts_changed(account, who, |facts| {
                    facts.muted = muted;
                    facts.mute_until = stamp;
                });
            }
            tl::enums::NotifyPeer::NotifyForumTopic(topic) => {
                let who = Who::of(&topic.peer);
                let _ = account.ctx.muted(&thread_id(who, topic.top_msg_id), sync::is_muted(account, who, &settings.notify_settings));
            }
            // A default changed: every chat without a setting of its own follows it, which only
            // reading the chats again shows.
            _ => account.live().stale = true,
        },
        // A secret chat. Named here and left in Telegram's phone apps. Never accepted.
        Update::Encryption(changed) => super::secret::apply(account, changed),
        // Another device marked the chat unread, or took that mark off. The mark is not the
        // unread count: taking it off asks the dialog what is still unread.
        Update::DialogUnreadMark(marked) => {
            if let tl::enums::DialogPeer::Peer(dialog) = &marked.peer {
                let who = Who::of(&dialog.peer);
                let id = who.text();
                if marked.unread {
                    let _ = account.ctx.mark_unread(&id);
                    filing::facts_changed(account, who, |facts| {
                        facts.read = false;
                        facts.unread_mark = true;
                    });
                } else if let Some(fresh) = sync::peer_dialog(account, who) {
                    let unread = sync::unread_of(fresh.unread_count, fresh.unread_mark);
                    let mentions = fresh.unread_mentions_count.max(0) as u32;
                    let unread_reactions = fresh.unread_reactions_count.max(0) as u32;
                    let read = (fresh.read_inbox_max_id > 0).then(|| fresh.read_inbox_max_id.to_string());
                    let _ = account.ctx.counts(&id, unread, mentions, read.as_deref(), 0);
                    let _ = account.ctx.unread_reactions(&id, unread_reactions);
                    filing::facts_changed(account, who, |facts| {
                        facts.read = unread == 0;
                        facts.unread_mark = fresh.unread_mark;
                    });
                } else {
                    filing::facts_changed(account, who, |facts| facts.unread_mark = false);
                }
            }
        }
        // Server config changed (including default quick reaction): re-read next time rules are asked.
        Update::Config => {
            account.live().default_reaction = None;
        }
        // Call lifecycle updates (`#451`, `#469`): incoming rings, DH handshake, discard & rating.
        Update::PhoneCall(phone) => super::call::on_phone_call(account, &phone.phone_call),
        Update::PhoneCallSignalingData(sig) => super::call::on_signaling_data(account, sig),
        // Group / channel video chat & encrypted conference updates (`#462`, `#465`, `#461`, `#450`).
        Update::GroupCall(gc) => super::group_call::on_group_call(account, gc),
        Update::GroupCallParticipants(gp) => {
            if !super::conference::on_participants(account, gp) {
                super::group_call::on_participants(account, gp);
            }
        }
        Update::GroupCallConnection(conn) => {
            if !super::conference::on_connection(account, conn) {
                super::group_call::on_connection(account, conn);
            }
        }
        Update::GroupCallChainBlocks(cb) => super::conference::on_chain_blocks(account, cb),
        Update::Story(story) => super::stories::apply_story(account, story),
        Update::ReadStories(read) => super::stories::apply_read(account, read),
        // A chat joined, left or changed: what changed came with the update's chats, which
        // `learn` has already written.
        _ => {}
    }
}

pub(super) fn left(account: &Account, who: Who) {
    account.dir().left(who);
    account.pending().chats.retain(|chat| chat.peer != who);
    account.live().recovered_through.retain(|(peer, _)| *peer != who);
    if let Who::Channel(id) = who {
        account.wire.channel_membership(id, false);
    }
    sync::remove_chat(account, who);
}

/// Applies what a request of ours changed, from its own answer: the caller reports the change
/// before it answers the shell. The same updates also arrive in order with the rest, where
/// recording them again changes nothing.
pub(super) fn answered(account: &Account, answer: &tl::enums::Updates) {
    match answer {
        tl::enums::Updates::Updates(all) => {
            account.learn(&all.users, &all.chats);
            all.updates.iter().for_each(|update| apply(account, update));
        }
        tl::enums::Updates::Combined(all) => {
            account.learn(&all.users, &all.chats);
            all.updates.iter().for_each(|update| apply(account, update));
        }
        tl::enums::Updates::UpdateShort(short) => apply(account, &short.update),
        _ => {}
    }
}

fn record_message_id(account: &Account, id: i32, random_id: i64) {
    let mut live = account.live();
    if let Some(at) = live.random.iter().position(|(random, _)| *random == random_id) {
        if let Some((_, client_id)) = live.random.remove(at) {
            if live.sent.len() >= 64 {
                live.sent.pop_front();
            }
            live.sent.push_back((id, client_id));
        }
    }
}

/// The message Telegram made of a send, from the answer to it.
pub(super) fn sent(account: &Account, conversation: &str, who: Who, text: &str, reply: Option<i32>, answer: &tl::enums::Updates) -> Option<Message> {
    // The short answer names only the id and the time: the rest is what we sent.
    if let tl::enums::Updates::UpdateShortSentMessage(short) = answer {
        let mut message = Message::plain(short.id.to_string(), "", text, i64::from(short.date), true);
        // A send into a chat that keeps its messages only for a while comes back with the
        // timer the chat gave it, like any other message there.
        message.expires_at = short.ttl_period.filter(|ttl| *ttl > 0).map(|ttl| i64::from(short.date) + i64::from(ttl));
        let me = Who::User(account.me);
        message.sender = protocol::Sender { id: me.text(), name: account.dir().name(me), ..protocol::Sender::default() };
        message.spans = content::spans(text, short.entities.as_deref().unwrap_or(&[]));
        let mut mapped = Mapped {
            peer: who,
            id: short.id,
            topic: None,
            discussion_top: None,
            reply,
            reply_note: None,
            message,
            wants: Vec::new(),
            group: None,
            members: Vec::new(),
            pending_story: None,
        };
        finish(account, conversation, &mut mapped, &HashMap::new());
        return Some(mapped.message);
    }
    let (updates, users, chats) = match answer {
        tl::enums::Updates::Updates(all) => (&all.updates, &all.users, &all.chats),
        tl::enums::Updates::Combined(all) => (&all.updates, &all.users, &all.chats),
        _ => return None,
    };
    account.learn(users, chats);
    // Process `Update::MessageId` entries first so `live.sent` maps server ids -> `client_id`
    // for both single messages and albums before any `UpdateNewMessage` is processed.
    for update in updates {
        if let Update::MessageId(named) = update {
            record_message_id(account, named.id, named.random_id);
        }
    }
    let mut outgoing = Vec::new();
    for update in updates {
        let raw = match update {
            Update::NewMessage(new) => &new.message,
            Update::NewChannelMessage(new) => &new.message,
            _ => continue,
        };
        outgoing.push(raw);
    }
    outgoing.sort_by_key(|raw| raw.id());
    if outgoing.iter().any(|raw| content::grouped_id(raw).is_some()) {
        let mut last = None;
        for raw in outgoing {
            let Some((place, mut mapped)) = placed(account, raw) else {
                continue;
            };
            if place != conversation || !mapped.message.outgoing {
                continue;
            }
            if mapped.message.outgoing {
                let mut live = account.live();
                if let Some(at) = live.sent.iter().position(|(id, _)| *id == mapped.id) {
                    mapped.message.client_id = live.sent.remove(at).map(|(_, client_id)| client_id);
                }
            }
            if let Some(folded) = fold(account, conversation, mapped) {
                if let Some(old) = folded.replaced {
                    let _ = account.ctx.deleted(conversation, &old.to_string());
                }
                for id in &folded.members {
                    account.place(folded.peer, *id, conversation);
                }
                last = Some(folded.message);
            }
        }
        return last;
    }
    outgoing.into_iter().find_map(|raw| {
        let (place, mut mapped) = placed(account, raw)?;
        if place != conversation || !mapped.message.outgoing {
            return None;
        }
        let mut live = account.live();
        if let Some(at) = live.sent.iter().position(|(id, _)| *id == mapped.id) {
            mapped.message.client_id = live.sent.remove(at).map(|(_, client_id)| client_id);
        }
        Some(mapped.message)
    })
}

/// A scheduled message Telegram has now sent is a message like any other; the placeholder the
/// schedule left goes. Telegram also says so itself (`DeleteScheduledMessages`); this covers
/// an account that hears the new message first.
fn gone_from_schedule(account: &Account, raw: &tl::enums::Message) {
    let tl::enums::Message::Message(sent) = raw else {
        return;
    };
    if !sent.from_scheduled || !sent.out {
        return;
    }
    let conversation = Who::of(&sent.peer_id).text();
    let held = {
        let mut live = account.live();
        let at = live.scheduled.iter().position(|(place, text, _)| *place == conversation && *text == sent.message);
        at.and_then(|at| live.scheduled.remove(at)).map(|(_, _, id)| id)
    };
    if let Some(id) = held {
        let _ = account.ctx.deleted(&conversation, &id);
    }
}

/// A send Telegram scheduled rather than sent: shown as sent now, under an id of its own
/// (`s<id>`), until Telegram sends it at its time and it is replaced by the real message.
// CONTRACT: a message has no "scheduled" state (nor a time it will go), so a scheduled one reads
// as sent now; dated at its time it would sit at the top of the Inbox until then.
pub(super) fn answered_scheduled(account: &Account, conversation: &str, text: &str, opts: Options, answer: &tl::enums::Updates) -> Option<Message> {
    let at = opts.schedule?;
    let updates = match answer {
        tl::enums::Updates::Updates(all) => &all.updates,
        tl::enums::Updates::Combined(all) => &all.updates,
        _ => return None,
    };
    let id = updates.iter().find_map(|update| match update {
        Update::NewScheduledMessage(new) => match &new.message {
            tl::enums::Message::Message(message) => Some(message.id),
            _ => None,
        },
        _ => None,
    })?;
    let me = Who::User(account.me);
    let id = format!("s{id}");
    let _ = at;
    let mut message = Message::plain(id.clone(), account.dir().name(me), text, crate::hub::now(), true);
    message.sender.id = me.text();
    let mut live = account.live();
    if live.scheduled.len() >= 64 {
        live.scheduled.pop_front();
    }
    live.scheduled.push_back((conversation.to_owned(), text.to_owned(), id));
    Some(message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::telegram::wire::{Event, Fault, Wire};
    use crate::adapters::telegram::{files, peers::Directory, remember_random, Account};
    use std::sync::mpsc::Receiver;
    use std::sync::{Arc, Mutex};

    struct DummyWire;
    impl Wire for DummyWire {
        fn invoke(&self, _dc: Option<i32>, _body: Vec<u8>) -> Result<Vec<u8>, Fault> {
            Err(Fault::Net("unused".into()))
        }
        fn events(&self) -> Option<Receiver<Event>> { None }
        fn home(&self) -> i32 { 2 }
        fn set_home(&self, _dc: i32) {}
        fn signed_in(&self, _user: &tl::types::User) {}
        fn session(&self, _user: i64, _name: &str) -> String { String::new() }
        fn unsaved(&self) -> bool { false }
        fn close(&self) {}
    }

    fn test_account() -> Account {
        let db = std::env::temp_dir().join(format!("tinyclient-tg-live-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&db);
        let store = crate::store::Store::open(&db).unwrap();
        let hub = Arc::new(crate::hub::Hub::new(store));
        let account_key = protocol::AccountKey { network: protocol::Network::Telegram, account: "100".into() };
        let (_adapter, ctx, _rx) = crate::adapters::local(account_key, hub);
        let account = Account {
            files: files::Files::start(&ctx),
            ctx,
            wire: Box::new(DummyWire),
            me: 100,
            name: "Me".into(),
            dir: Mutex::new(Directory::new(100)),
            live: Mutex::default(),
            pending: Arc::default(),
            dialog_pages: Mutex::default(),
        };
        let row = crate::store::ConversationRow::new("u200", protocol::ConversationKind::Direct, "Alice");
        account.ctx.conversation(&row).unwrap();
        account
    }

    fn raw_msg(id: i32, peer_user: i64, text: &str, grouped_id: Option<i64>) -> tl::enums::Message {
        tl::types::Message {
            out: true,
            mentioned: false,
            media_unread: false,
            silent: false,
            post: false,
            from_scheduled: false,
            legacy: false,
            edit_hide: false,
            pinned: false,
            noforwards: false,
            invert_media: false,
            offline: false,
            video_processing_pending: false,
            paid_suggested_post_stars: false,
            paid_suggested_post_ton: false,
            guestchat_via_from: None,
            id,
            from_id: Some(tl::types::PeerUser { user_id: 100 }.into()),
            from_boosts_applied: None,
            from_rank: None,
            peer_id: tl::types::PeerUser { user_id: peer_user }.into(),
            saved_peer_id: None,
            fwd_from: None,
            via_bot_id: None,
            via_business_bot_id: None,
            reply_to: None,
            date: 1_700_000_000,
            message: text.to_owned(),
            media: None,
            reply_markup: None,
            entities: None,
            views: None,
            forwards: None,
            replies: None,
            edit_date: None,
            post_author: None,
            grouped_id,
            reactions: None,
            restriction_reason: None,
            ttl_period: None,
            quick_reply_shortcut_id: None,
            effect: None,
            factcheck: None,
            report_delivery_until_date: None,
            paid_message_stars: None,
            suggested_post: None,
            schedule_repeat_period: None,
            summary_from_language: None,
            rich_message: None,
        }
        .into()
    }

    #[test]
    fn sent_reconciles_update_message_id_random_id_to_client_id() {
        let account = test_account();
        // Single message: Update::MessageId precedes Update::NewMessage in RPC Updates slice.
        remember_random(&account, 555_001, "client-single-1");
        let answer: tl::enums::Updates = tl::types::Updates {
            updates: vec![
                tl::types::UpdateMessageId { id: 42, random_id: 555_001 }.into(),
                tl::types::UpdateNewMessage {
                    message: raw_msg(42, 200, "hello", None),
                    pts: 1,
                    pts_count: 1,
                }
                .into(),
            ],
            users: Vec::new(),
            chats: Vec::new(),
            date: 1_700_000_000,
            seq: 1,
        }
        .into();
        let message = sent(&account, "u200", Who::User(200), "hello", None, &answer)
            .expect("single sent message");
        assert_eq!(message.id, "42");
        assert_eq!(message.client_id.as_deref(), Some("client-single-1"));

        // Album: Update::MessageId maps random_id -> client_id before Update::NewMessage folds.
        remember_random(&account, 555_002, "client-album-1");
        let album_answer: tl::enums::Updates = tl::types::Updates {
            updates: vec![
                tl::types::UpdateMessageId { id: 43, random_id: 555_002 }.into(),
                tl::types::UpdateNewMessage {
                    message: raw_msg(43, 200, "caption", Some(999)),
                    pts: 2,
                    pts_count: 1,
                }
                .into(),
                tl::types::UpdateNewMessage {
                    message: raw_msg(44, 200, "", Some(999)),
                    pts: 3,
                    pts_count: 1,
                }
                .into(),
            ],
            users: Vec::new(),
            chats: Vec::new(),
            date: 1_700_000_001,
            seq: 2,
        }
        .into();
        let album_msg = sent(&account, "u200", Who::User(200), "caption", None, &album_answer)
            .expect("album sent message");
        assert_eq!(album_msg.client_id.as_deref(), Some("client-album-1"));
    }
}
