//! Telegram: the one network whose terms welcome a third-party client. Chat first; calls hand
//! off to Telegram's own app for now.
//!
//! # The library: grammers, in this process (decided 2026-10-13, by measurement on this Mac)
//!
//! | | TDLib (C++, Telegram's own) | grammers 0.10 (pure Rust MTProto) |
//! | --- | --- | --- |
//! | Builds here | No: needs CMake, which Command Line Tools lack. Usable only prebuilt. | Yes, 27 s cold, once `glass_pumpkin` is pinned (see `Cargo.toml`). |
//! | Prebuilt | None from Telegram. npm `@prebuilt-tdlib/darwin-arm64` (one maintainer's CI, ad-hoc signed, static OpenSSL, needs macOS 14) is the only shippable one; PyPI `tdjson` bundles end-of-life OpenSSL 1.1.1; Homebrew's bottle is TDLib 1.8.0 from 2021 and links Homebrew's OpenSSL. | Not needed. |
//! | On disk | 31.9 MB dylib (11.7 MB compressed). | Linked in; see the README's size table. |
//! | Idle memory | +2.8 MB footprint loaded with no parameters set: a floor. With its database and a connection it could not be measured without an app id; the docs' estimate is 20 to 50 MB. | +0.2 MB footprint, +1.2 MB RSS over an empty process, measured connected to a datacenter with the key exchange done. |
//! | Second cache | Its own SQLite beside ours: every message stored twice. | None: messages go to chatd's store as they arrive. |
//! | Maintained | By Telegram. | One maintainer plus contributors; archived on GitHub 2026-02-10 and moved to Codeberg, where it is active: 0.10.0 on 2026-07-02, schema layer bumped 2026-10-10, commits the day this was written. |
//! | Covers | Everything, secret chats and call signalling included. | Phone login and 2FA as methods; QR login, folders, topics, reactions, typing, read state and files through its raw request call, which reaches the whole schema. A secret chat is a row that says it stays in Telegram's phone apps. No calls. |
//!
//! grammers wins on the two things this app is about, weight and one cache, and it is the only
//! one of the two that can be built on the machine tinyclient is developed on. What it costs: a
//! schema change at Telegram waits on one maintainer, secret-chat messages are not carried, and calls (a later
//! stage, tgcalls either way) will need their signalling written here. If grammers is ever
//! abandoned, everything above `wire::Wire` speaks Telegram's schema, not grammers, so the
//! transport can be replaced without touching the mapping.
//!
//! chatd stays inside its budget, so Telegram is not a process of its own. grammers is async:
//! one current-thread tokio runtime, on the adapter's own thread (`real`), built when an account
//! exists or a sign-in begins and at no other time.
//!
//! # The app id
//!
//! Telegram wants one registered `api_id` per app, shipped in the binary and kept out of the
//! repository. It is read at build time from `TINYCLIENT_TELEGRAM_API_ID` and
//! `TINYCLIENT_TELEGRAM_API_HASH`. Built without them, Telegram is `Unsupported` and says why.
//!
//! # The session
//!
//! One keychain item, like every network. It holds every Telegram account signed in here:
//! one `Saved`, or a list of them. The keys Telegram issued (256 bytes a datacenter), the
//! home datacenter and whose they are. Nothing of it is on disk. Removing one leaves the rest.
//!
//! # What the terms bind (`docs/product/08-sign-in-accounts.md`)
//!
//! Reading is told to Telegram exactly when the shell says a message was seen, typing while the
//! user types, and being here when the user acts; no setting hides any of the three. Nothing is
//! automated. A flood wait is slept in full or told to the user, never cut short. A channel's
//! sponsored message is asked when the channel is opened (at most every five minutes) and told
//! as viewed once it is on screen.
//!
//! # Unproven
//!
//! Nobody has signed in through this yet: there was no app id and no account when it was
//! written. The mapping, the choice of requests and the sign-in steps are tested through chatd's
//! socket against a scripted wire (`fake`); `real` has only been run as far as a datacenter's
//! refusal of a missing app id.

mod call;
mod catalog;
mod conference;
mod content;
mod open_link;
mod translate;
mod fake;
mod files;
mod filing;
mod group_call;
mod info;
mod live;
mod location;
mod manage;
mod members;
mod peers;
mod premium;
pub(crate) mod react;
mod real;
mod secret;
mod send;
pub mod signin;
mod stories;
mod sync;

pub(crate) fn capability_ceiling() -> protocol::Capabilities {
    sync::capability_ceiling()
}

/// Live group and channel voice chats join natively (`#461`).
pub(crate) fn group_call_ceiling() -> protocol::CallSupport {
    sync::group_call_ceiling()
}

pub fn prove_wave18a() -> Result<(), String> {
    conference::prove_wave18a()
}

/// Replies or chats without an active live video chat.
pub(crate) fn other_call() -> protocol::CallSupport {
    sync::other_call()
}
mod wire;

use super::{keep_connected, serve_commands, Command, Context, Failure, Refusal, Signed};
use crate::session;
use grammers_tl_types as tl;
use peers::{Directory, Who};
use protocol::{Link, Person, Presence, RelateAction, Relation};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use wire::{Event, Fault, Wire};

/// The pause after a history fetch.
const PACE: Duration = Duration::from_millis(300);
/// Messages asked for in one page of history.
const PAGE: i32 = 50;
/// Others are told the user is typing at most this often per conversation (budget rule 8).
/// Telegram shows it for six seconds and its own apps renew it every five; less is never an
/// anomaly.
const TYPING_EVERY: Duration = Duration::from_secs(8);
/// How long "is typing" stays without another signal.
const TYPING_SHOWN: i64 = 6;
/// Being here is told at most this often: when the connection opens, on a cadence while it
/// lives, and when the user acts. Telegram lets it lapse by itself, so going away is never sent.
const HERE_EVERY: Duration = Duration::from_secs(240);
/// Messages whose conversation is remembered, for a deletion that names only the message.
const PLACED: usize = 4_096;

/// The registered app id, when this build was given one.
pub fn credentials() -> Option<(i32, &'static str)> {
    let id = option_env!("TINYCLIENT_TELEGRAM_API_ID")?.trim().parse().ok()?;
    let hash = option_env!("TINYCLIENT_TELEGRAM_API_HASH")?.trim();
    (id > 0 && !hash.is_empty()).then_some((id, hash))
}

/// A test in a scratch directory asked for the scripted wire.
fn scripted() -> bool {
    !session::enabled() && std::env::var_os("TINYCLIENT_TELEGRAM_FAKE").is_some()
}

pub fn supported() -> bool {
    credentials().is_some() || scripted()
}

/// Why Telegram cannot be used in this build, for the sign-in sheet.
pub fn unsupported_reason() -> String {
    "This build of tinyclient was made without a Telegram app id, so it cannot sign in to Telegram.".to_owned()
}

/// What the keychain holds for Telegram. Not `Debug`: it is the account's keys.
#[derive(Clone, Serialize, Deserialize)]
pub struct Saved {
    pub user: i64,
    #[serde(default)]
    pub name: String,
    pub home: i32,
    #[serde(default)]
    pub dcs: Vec<SavedDc>,
}

/// One datacenter's key, in hex, and where the datacenter is.
#[derive(Clone, Serialize, Deserialize)]
pub struct SavedDc {
    pub id: i32,
    pub v4: String,
    pub v6: String,
    pub key: String,
}

fn parse(session: &str) -> Result<Saved, String> {
    serde_json::from_str(session).map_err(|_| "the Telegram session is unreadable".to_owned())
}

fn unreadable() -> String {
    "the Telegram session is unreadable".to_owned()
}

/// One stored sign-in, or a list of them. A session from before several accounts were kept
/// is the one object.
fn rows(session: &str) -> Result<Vec<Saved>, String> {
    if session.trim_start().starts_with('[') {
        let saved: Vec<Saved> = serde_json::from_str(session).map_err(|_| unreadable())?;
        if saved.is_empty() {
            return Err(unreadable());
        }
        return Ok(saved);
    }
    Ok(vec![parse(session)?])
}

/// One account stays one object. Several are a list.
fn pack(saved: &[Saved]) -> Result<String, String> {
    match saved {
        [] => Err(unreadable()),
        [one] => serde_json::to_string(one).map_err(|_| unreadable()),
        many => serde_json::to_string(many).map_err(|_| unreadable()),
    }
}

fn signed_for(saved: &Saved) -> Result<Signed, String> {
    Ok(Signed {
        account: saved.user.to_string(),
        name: if saved.name.is_empty() { "Telegram".to_owned() } else { saved.name.clone() },
        session: serde_json::to_string(saved).map_err(|_| unreadable())?,
    })
}

pub fn accounts(session: &str) -> Result<Vec<Signed>, String> {
    let mut found = Vec::new();
    for saved in rows(session)? {
        if found.iter().any(|signed: &Signed| signed.account == saved.user.to_string()) {
            continue;
        }
        found.push(signed_for(&saved)?);
    }
    if found.is_empty() {
        return Err(unreadable());
    }
    Ok(found)
}

/// The session with one account taken out. `None` only when that was the last one. An
/// account that is not in it leaves the original string untouched.
pub fn without(session: &str, account: &str) -> Option<String> {
    let mut saved = rows(session).ok()?;
    let before = saved.len();
    saved.retain(|one| one.user.to_string() != account);
    if saved.len() == before {
        return Some(session.to_owned());
    }
    match saved.len() {
        0 => None,
        _ => pack(&saved).ok(),
    }
}

/// A finished sign-in joins the accounts already stored. The same user replaces their own keys.
pub(super) fn combine(existing: &str, fresh: &str) -> Result<String, String> {
    let fresh_saved = parse(fresh)?;
    let mut kept = rows(existing)?;
    kept.retain(|saved| saved.user != fresh_saved.user);
    kept.push(fresh_saved);
    pack(&kept)
}

/// A wire for this session, or for a sign-in when there is none yet.
fn open(saved: Option<&Saved>) -> Result<Box<dyn Wire>, String> {
    if scripted() {
        return Ok(Box::new(fake::Fake::open(saved)));
    }
    let (api_id, _) = credentials().ok_or_else(unsupported_reason)?;
    Ok(Box::new(real::Real::open(api_id, saved)?))
}

/// Small things remembered while connected. All bounded.
#[derive(Default)]
struct Live {
    /// Where recent messages are, for the updates that name a message and not its place: a
    /// deletion outside a channel, anything inside a forum.
    placed: VecDeque<((Who, i32), String)>,
    /// Users blocked on this connection. A second Block of one of them unblocks them.
    blocked: HashSet<i64>,
    /// Messages we sent and the id the shell knows each by, until the echo has passed.
    sent: VecDeque<(i32, String)>,
    random: VecDeque<(i64, String)>,
    typed: HashMap<String, (Instant, protocol::Compose)>,
    here: Option<Instant>,
    /// Whether people, groups and channels are muted when a chat has no setting of its own.
    muted: [bool; 3],
    /// A default mute changed, which only reading the chats again shows. Pins and folders
    /// never need it: they are told row by row (`filing`).
    stale: bool,
    /// Conversations a `HistoryAfter` was served for, so reading on does not ask twice.
    after: VecDeque<(String, String, Instant)>,
    /// The discussion group a comments thread writes through and the echo of its post
    /// there (`discussion`): what the open learned, for its sends and its mapping back.
    discussion: VecDeque<(String, Who, i32)>,
    /// How the chats are filed: folders, pins, archive, and where each list continues.
    filed: filing::Filed,
    /// Pictures already queued this connection, so a row on screen is fetched once.
    pictured: HashSet<String>,
    /// Channels whose sponsored messages were asked, and when (asked again after 5 minutes).
    ads: Vec<(String, Instant)>,
    /// Sponsored messages recorded: the channel, the ad's id, and whether it was told as viewed.
    shown: Vec<(String, Vec<u8>, bool)>,
    /// The message effects Telegram offers, once asked on this connection (`catalog::effects`),
    /// and whether a message that carries one has already made us ask.
    effects: Option<Vec<protocol::CatalogItem>>,
    effects_asked: bool,
    /// Recent phone calls seen on this connection: `(call_id, access_hash, peer)` so
    /// `phoneCallDiscarded` can prompt for a rating and `phone.setCallRating` can name the call.
    phone_calls: VecDeque<(i64, i64, Option<Who>)>,
    /// Cached DH parameters from `messages.getDhConfig` for 1:1 calls (`#469`).
    dh_params: Option<call::DhParams>,
    /// Currently ringing or active 1:1 Telegram voice call (`#451`, `#469`).
    active_call: Option<call::ActiveCall>,
    /// Live and scheduled group/channel video chats (`#462`, `#465`, `#461`).
    group_calls: group_call::GroupCalls,
    /// Encrypted Telegram group conferences (`#450`).
    conferences: conference::Conferences,
    /// Messages whose link preview Telegram was still building, as `(page id, chat, message)`:
    /// the finished preview comes later in an update that names only the page.
    pending_pages: VecDeque<(i64, Who, i32)>,
    /// The newest post of each broadcast channel told to Telegram as viewed (`sync::viewed`).
    viewed: HashMap<Who, i32>,
    /// What the picker's items send.
    picks: VecDeque<(String, catalog::Pick)>,
    /// Sticker tab pages, from the first page: recent, favourites, featured, then installed packs.
    sticker_sets: Option<Vec<catalog::StickerPage>>,
    /// The installed custom-emoji packs, kept apart from stickers so one tab does not blank the other.
    emoji_sets: Option<Vec<(i64, i64, String)>>,
    /// `:alt:` labels the emoji tab offered, newest last, so a send can name the document.
    emoji_labels: VecDeque<content::EmojiLabel>,
    /// Scheduled sends shown until Telegram sends them: the chat, the text, the placeholder.
    scheduled: VecDeque<(String, String, String)>,
    /// The next slice of cached unread channels to check after sign-on.
    unread_check: Option<Instant>,
    /// Unread snapshots from recovered dialogs already include messages up to these IDs.
    recovered_through: VecDeque<(Who, i32)>,
    /// Telegram's reaction emoji, whether each needs Premium, and whether it carries an `around_animation`, once asked (`react`).
    reactions: Option<Vec<(String, bool, bool)>>,
    /// The account's default quick reaction from `help.getConfig` (`reactions_default`), once asked.
    default_reaction: Option<Option<String>>,
    /// File, caption and reaction limits from `help.getAppConfig`, or the documented defaults.
    limits: premium::Limits,
    /// One conversation's member list, so the next page does not ask Telegram again.
    roster: Option<members::Held>,
    /// Photo albums still arriving or open, so a later item, edit, reaction or deletion
    /// finds the row they share.
    albums: VecDeque<live::HeldAlbum>,
    /// Forum topic paging cursors per forum: `(offset_date, offset_id, offset_topic, loaded, total, done)`.
    topic_pages: HashMap<Who, (i32, i32, i32, u32, u32, bool)>,
    /// Cached `contacts.resolveUsername` lookups (lowercased bare username -> peer or miss),
    /// populated only on explicit clicks so repeated clicks never repeat flood-limited RPCs.
    resolved_usernames: HashMap<String, Option<Who>>,
    /// Voice/round messages we already sent `readMessageContents` for on this connection.
    played_sent: VecDeque<(String, i32)>,
    /// Messages whose `readMessageContents` mention consumption has already been accounted for.
    contents_read: VecDeque<(String, i32)>,
    /// Active stories and shared-story hydration cache (#540).
    stories: stories::State,
    /// Active live location shares and rate-limited edits (#452).
    live_geo: location::State,
}

/// Telegram's own send options, which Telegram carries out.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Options {
    pub silent: bool,
    pub no_webpage: bool,
    /// Unix seconds: Telegram sends it then.
    pub schedule: Option<i32>,
    /// Explicit consent to pay up to this many Stars for a paid message.
    pub allow_paid_stars: Option<i64>,
    /// Optional peer to post as (channel or anonymous admin, from `channels.getSendAs`).
    pub send_as: Option<Who>,
    /// The message effect to send with it (`messages.getAvailableEffects`).
    pub effect: Option<i64>,
}

/// One connection's worth of an account: what every thread of the adapter shares.
pub(super) struct Account {
    ctx: Context,
    wire: Box<dyn Wire>,
    me: i64,
    name: String,
    dir: Mutex<Directory>,
    live: Mutex<Live>,
    pending: Arc<Mutex<live::PendingChats>>,
    /// Scrolling and recovery may advance a dialog list from different threads.
    dialog_pages: Mutex<()>,
    files: files::Files,
}

impl Account {
    fn dir(&self) -> MutexGuard<'_, Directory> {
        self.dir.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn live(&self) -> MutexGuard<'_, Live> {
        self.live.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn pending(&self) -> MutexGuard<'_, live::PendingChats> {
        self.pending.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// One request, with Telegram's flood waits honored.
    fn ask<R: tl::RemoteCall>(&self, request: &R) -> Result<R::Return, Fault> {
        wire::patient(self.wire.as_ref(), &|time| self.ctx.pause(time), request)
    }

    /// Interactive send request: caps flood-wait sleep at [`wire::SEND_PATIENCE`] so long waits
    /// fail promptly with the duration instead of stalling the send timeout.
    fn ask_send<R: tl::RemoteCall>(&self, request: &R) -> Result<R::Return, Fault> {
        wire::patient_capped(self.wire.as_ref(), &|time| self.ctx.pause(time), request, wire::SEND_PATIENCE)
    }

    /// Takes in the people and chats an answer or update named: the directory, the hashes kept
    /// for the next run, and the people's rows.
    fn learn(&self, users: &[tl::enums::User], chats: &[tl::enums::Chat]) {
        if users.is_empty() && chats.is_empty() {
            return;
        }
        let learned = self.dir().learn(users, chats);
        for chat in chats {
            match chat {
                tl::enums::Chat::Channel(channel) if !channel.min => self.wire.channel_membership(channel.id, !channel.left),
                tl::enums::Chat::ChannelForbidden(channel) => self.wire.channel_membership(channel.id, false),
                _ => {}
            }
        }
        for (key, note) in &learned.notes {
            self.ctx.set_note(key, note);
        }
        if !learned.people.is_empty() {
            let _ = self.ctx.people(&learned.people);
            let _ = self.ctx.details(&learned.details);
        }
        for who in learned.chats {
            sync::refresh_row(self, who);
        }
    }

    /// How a peer is addressed. One seen in an earlier run is recalled from its note.
    fn input(&self, who: Who) -> Result<tl::enums::InputPeer, Fault> {
        let mut dir = self.dir();
        if dir.input_peer(who).is_none() {
            if let Some(note) = self.ctx.note(&peers::note_key(who)) {
                dir.recall(who, &note);
            }
        }
        dir.input_peer(who).ok_or_else(|| Fault::Rpc { code: 400, name: "PEER_ID_INVALID".to_owned(), value: None })
    }

    fn input_channel(&self, who: Who) -> Result<tl::enums::InputChannel, Fault> {
        self.input(who)?;
        self.dir().input_channel(who).ok_or_else(|| Fault::Rpc { code: 400, name: "CHANNEL_INVALID".to_owned(), value: None })
    }

    /// Remembers where a message is, in this connection and in a note that outlives it.
    fn place(&self, who: Who, message: i32, conversation: &str) {
        // A channel that is not a forum says where its messages are by itself.
        if matches!(who, Who::Channel(_)) && !conversation.contains('_') {
            return;
        }
        let channel = matches!(who, Who::Channel(_)).then(|| who.text());
        self.ctx.set_note(&message_note(channel.as_deref(), message), conversation);
        let mut live = self.live();
        if live.placed.len() >= PLACED {
            live.placed.pop_front();
        }
        live.placed.push_back(((who, message), conversation.to_owned()));
    }

    fn placed(&self, who: Option<Who>, message: i32) -> Option<String> {
        let memory = {
            let live = self.live();
            live.placed.iter().rev().find(|((peer, id), _)| *id == message && match who {
                Some(who) => *peer == who,
                None => !matches!(peer, Who::Channel(_)),
            }).map(|(_, conversation)| conversation.clone())
        };
        let channel = match who {
            Some(Who::Channel(_)) => who.map(|who| who.text()),
            _ => None,
        };
        remembered(memory.as_deref(), self.ctx.note(&message_note(channel.as_deref(), message)).as_deref())
    }

    /// The id was deleted, so a later message must not inherit its chat.
    fn forget_placed(&self, who: Option<Who>, message: i32) {
        let channel = match who {
            Some(Who::Channel(_)) => who.map(|who| who.text()),
            _ => None,
        };
        self.ctx.set_note(&message_note(channel.as_deref(), message), "");
        let mut live = self.live();
        live.placed.retain(|((peer, id), _)| {
            !(*id == message && match who {
                Some(who) => *peer == who,
                None => !matches!(peer, Who::Channel(_)),
            })
        });
    }

    fn user_blocked(&self, id: i64) -> bool {
        self.live().blocked.contains(&id)
    }

    fn set_user_blocked(&self, id: i64, blocked: bool) {
        let mut live = self.live();
        if blocked {
            live.blocked.insert(id);
        } else {
            live.blocked.remove(&id);
        }
    }

    /// Writes the session out again when a key was made for another datacenter. The stored
    /// item may hold other accounts; only this one is replaced.
    fn keep_session(&self) {
        if self.wire.unsaved() {
            let fresh = self.wire.session(self.me, &self.name);
            self.ctx.save_session(|stored| match combine(stored, &fresh) {
                Ok(joined) if joined != stored => Some(joined),
                _ => None,
            });
        }
    }

    /// The user did something only a person at the keyboard does: they are here. Telegram's own
    /// apps say so while their window is in use, and the terms rule out hiding it.
    fn here(&self) {
        {
            let mut live = self.live();
            if live.here.is_some_and(|told| told.elapsed() < HERE_EVERY) {
                return;
            }
            live.here = Some(Instant::now());
        }
        let _ = wire::call(self.wire.as_ref(), &tl::functions::account::UpdateStatus { offline: false });
    }
}

fn refused(fault: Fault) -> Refusal {
    Refusal::Refused(fault.words())
}

/// The note a message's conversation is kept under. A private chat and a basic group share
/// one id space, so the id is enough. A channel's ids are its own.
pub(super) fn message_note(who: Option<&str>, message: i32) -> String {
    match who {
        Some(who) => format!("tg-msg:{who}:{message}"),
        None => format!("tg-msg:{message}"),
    }
}

/// The conversation a message was seen in. This connection wins. An empty note was cleared.
pub(super) fn remembered(memory: Option<&str>, note: Option<&str>) -> Option<String> {
    let kept = |place: Option<&str>| place.filter(|place| !place.is_empty()).map(str::to_owned);
    kept(memory).or_else(|| kept(note))
}

/// The lab's telegram-delete-placed driver. A build without this stays up and the driver fails.
pub fn prove_telegram_delete_placed() -> Result<(), String> {
    if message_note(None, 13) != "tg-msg:13" {
        return Err("a private message is remembered by its id".to_owned());
    }
    if message_note(Some("c9002"), 41) != "tg-msg:c9002:41" {
        return Err("a channel message is remembered with its channel".to_owned());
    }
    if remembered(None, Some("u7002")).as_deref() != Some("u7002") {
        return Err("a note finds the chat after a reconnect".to_owned());
    }
    if remembered(Some("u7002"), Some("")).as_deref() != Some("u7002") {
        return Err("this connection's place wins over a cleared note".to_owned());
    }
    if remembered(None, Some("")).is_some() {
        return Err("a cleared note is not a chat".to_owned());
    }
    Ok(())
}

/// The lab's telegram-view-once driver. A build without this stays up and the driver fails.
pub fn prove_telegram_view_once() -> Result<(), String> {
    content::prove_view_once()
}

/// The lab's telegram-wave15c driver (#540 stories & #452 live location sharing).
pub fn prove_telegram_wave15c() -> Result<(), String> {
    // 1. Validate GeoPoint parsing and live period bounds.
    let pt = protocol::GeoPoint::parse_typed("37.7749, -122.4194")
        .ok_or_else(|| "typed coordinates did not parse".to_owned())?;
    if !pt.is_valid() {
        return Err("parsed point was not valid".to_owned());
    }
    if protocol::GeoPoint::parse_typed("91.5, 0.0").is_some() {
        return Err("out-of-range latitude was accepted".to_owned());
    }
    for &(period, _) in protocol::LIVE_LOCATION_PRESETS {
        if !protocol::valid_live_period(period) {
            return Err(format!("live preset period {period} rejected"));
        }
    }
    // 2. Verify indefinite live location maps to "Until turned off" and "Still sharing".
    let dir = peers::Directory::new(7_001);
    let mut live_msg = tl::types::Message {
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
        id: 77,
        from_id: Some(Who::User(7_001).peer()),
        from_boosts_applied: None,
        from_rank: None,
        peer_id: Who::User(7_002).peer(),
        saved_peer_id: None,
        fwd_from: None,
        via_bot_id: None,
        via_business_bot_id: None,
        reply_to: None,
        date: 1_700_000_000,
        message: String::new(),
        media: Some(
            tl::types::MessageMediaGeoLive {
                geo: tl::types::GeoPoint {
                    long: -122.4194,
                    lat: 37.7749,
                    access_hash: 0,
                    accuracy_radius: Some(15),
                }
                .into(),
                heading: Some(180),
                period: protocol::LIVE_LOCATION_INDEFINITE as i32,
                proximity_notification_radius: Some(250),
            }
            .into(),
        ),
        reply_markup: None,
        entities: None,
        views: None,
        forwards: None,
        replies: None,
        edit_date: None,
        post_author: None,
        grouped_id: None,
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
    };
    let mapped_live = content::map(&dir, &live_msg.clone().into())
        .ok_or_else(|| "indefinite live location did not map".to_owned())?;
    let card = mapped_live
        .message
        .card
        .as_ref()
        .ok_or_else(|| "indefinite live location produced no card".to_owned())?;
    if !card.fields.iter().any(|(k, v)| k == "Shared for" && v == "Until turned off") {
        return Err(format!("missing 'Until turned off' field: {:?}", card.fields));
    }
    if !card.fields.iter().any(|(k, v)| k == "Status" && v == "Still sharing") {
        return Err(format!("indefinite live location not marked Still sharing: {:?}", card.fields));
    }
    // 3. Verify forwarded story maps as a normal message with SharedStory (not Unsupported).
    live_msg.id = 78;
    live_msg.media = Some(
        tl::types::MessageMediaStory {
            via_mention: false,
            peer: Who::User(7_002).peer(),
            id: 301,
            story: None,
        }
        .into(),
    );
    let mapped_story = content::map(&dir, &live_msg.into())
        .ok_or_else(|| "forwarded story did not map".to_owned())?;
    if !matches!(mapped_story.message.kind, protocol::MessageKind::Normal) {
        return Err("forwarded story fell back to Unsupported".to_owned());
    }
    if mapped_story.pending_story != Some((Who::User(7_002), 301)) {
        return Err("forwarded story did not schedule getStoriesByID hydration".to_owned());
    }
    let shared = mapped_story
        .message
        .story
        .as_ref()
        .ok_or_else(|| "forwarded story missing SharedStory metadata".to_owned())?;
    if shared.story_id != "301" {
        return Err(format!("unexpected story_id {}", shared.story_id));
    }
    Ok(())
}

/// A user's last-seen as the contract's presence. Where Telegram hides the time ("recently",
/// "within a week") the person is not known to be offline, so nothing is claimed.
pub(super) fn presence(status: Option<&tl::enums::UserStatus>) -> Presence {
    match status {
        Some(tl::enums::UserStatus::Online(_)) => Presence::Online,
        Some(tl::enums::UserStatus::Offline(_)) => Presence::Offline,
        _ => Presence::Unknown,
    }
}

pub fn start(ctx: Context, session: &str, inbox: Receiver<Command>) -> Result<(), String> {
    let saved = parse(session)?;
    if saved.user.to_string() != ctx.account.account {
        return Err("the Telegram session is for another account".to_owned());
    }
    if !supported() {
        return Err(unsupported_reason());
    }
    // The command thread serves whichever connection is current; with none, commands that need
    // the network are answered as offline.
    let current: Arc<Mutex<Option<Arc<Account>>>> = Arc::default();
    let (socket_ctx, held) = (ctx.clone(), current.clone());
    std::thread::Builder::new()
        .name("telegram-events".into())
        .spawn(move || {
            let pending = Arc::default();
            keep_connected(&socket_ctx, || connect(&socket_ctx, &saved, &held, &pending));
            held.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take();
        })
        .map_err(|err| err.to_string())?;

    let (cmd_tx, cmd_rx) = std::sync::mpsc::channel::<Command>();
    let (send_tx, send_rx) = std::sync::mpsc::channel::<Command>();
    let (preview_tx, preview_rx) = std::sync::mpsc::channel::<Vec<String>>();

    // Dedicated FIFO send worker: handles `Command::Send` and non-file `Command::SendWith` so
    // sends never wait behind `Previews`, `Backfill`, `EditMedia`, or general commands.
    let (send_ctx, send_current) = (ctx.clone(), current.clone());
    std::thread::Builder::new()
        .name("telegram-send".into())
        .spawn(move || {
            let account = || send_current.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone();
            while let Ok(command) = send_rx.recv() {
                if send_ctx.stopped() {
                    break;
                }
                match account() {
                    Some(account) => match command {
                        Command::Send { conversation_id, client_id, text, reply_to } => {
                            let outcome = crate::sendtime::run(&client_id, || {
                                send_text(&account, &conversation_id, &client_id, &text, reply_to.as_deref(), Options::default(), &[])
                            });
                            send_ctx.sent(&conversation_id, &client_id, outcome.map_err(|fault| fault.words()));
                        }
                        Command::SendWith { conversation_id, client_id, text, reply_to, with } => {
                            send::send_with(&account, &conversation_id, &client_id, &text, reply_to.as_deref(), *with);
                        }
                        other => serve(&account, other),
                    },
                    None => offline(&send_ctx, command),
                }
            }
        })
        .map_err(|err| err.to_string())?;

    // Dedicated low-priority preview worker: its 1 s × 20 loop never stalls sends or commands.
    let (preview_ctx, preview_current) = (ctx.clone(), current.clone());
    std::thread::Builder::new()
        .name("telegram-previews".into())
        .spawn(move || {
            let account = || preview_current.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone();
            while let Ok(ids) = preview_rx.recv() {
                if preview_ctx.stopped() {
                    break;
                }
                if let Some(account) = account() {
                    sync::previews(&account, &ids);
                }
            }
        })
        .map_err(|err| err.to_string())?;

    // Non-blocking router thread: dispatches sends, file uploads, cancels, previews, and media
    // edits off `telegram-commands`.
    let (router_ctx, router_current) = (ctx.clone(), current.clone());
    std::thread::Builder::new()
        .name("telegram-router".into())
        .spawn(move || {
            let account = || router_current.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone();
            while let Ok(command) = inbox.recv() {
                match command {
                    command @ Command::Send { .. } => {
                        let _ = send_tx.send(command);
                    }
                    Command::SendWith { conversation_id, client_id, text, reply_to, with } => {
                        if with.files.is_empty() {
                            let _ = send_tx.send(Command::SendWith { conversation_id, client_id, text, reply_to, with });
                        } else {
                            match account() {
                                Some(account) => send::send_with(&account, &conversation_id, &client_id, &text, reply_to.as_deref(), *with),
                                None => router_ctx.sent(&conversation_id, &client_id, Err("Telegram is offline.".to_owned())),
                            }
                        }
                    }
                    Command::CancelSend { conversation_id, client_id } => {
                        crate::blobs::upload::cancel(&router_ctx.account, &client_id);
                        if let Some(account) = account() {
                            let _ = std::thread::Builder::new()
                                .name("telegram-cancel".into())
                                .spawn(move || deliver_cancel(&account, &conversation_id));
                        }
                    }
                    // Off `telegram-commands`, like a send's cancel: a history fetch held there
                    // must not hold the stop too.
                    Command::CancelDownload { id } => {
                        if let Some(account) = account() {
                            account.files.cancel(&id);
                        }
                    }
                    Command::Previews(ids) => {
                        let _ = preview_tx.send(ids);
                    }
                    // What the user is looking at is asked for here, never queued behind a
                    // history page or its pacing on `telegram-commands`: a file the shell asks
                    // for goes in line the moment it asks. With no connection yet the ask is
                    // answered as before, by the command thread.
                    Command::Wanted { ids, retry, conversation } => match account() {
                        Some(account) => drop(account.files.asked(&ids, retry, conversation)),
                        None => {
                            if cmd_tx.send(Command::Wanted { ids, retry, conversation }).is_err() {
                                break;
                            }
                        }
                    },
                    Command::WantedSpan { ids, span, conversation } => match account() {
                        Some(account) => drop(account.files.asked_span(&ids, span, conversation)),
                        None => {
                            if cmd_tx.send(Command::WantedSpan { ids, span, conversation }).is_err() {
                                break;
                            }
                        }
                    },
                    // What is on screen changed: rows that scrolled back put their pictures back
                    // in line now; the rest of the watch (more chats, the open chat's calls,
                    // advertisements) is not urgent and goes on with the other commands.
                    Command::Watch(watching) => {
                        if let Some(account) = account() {
                            account.files.look();
                        }
                        if cmd_tx.send(Command::Watch(watching)).is_err() {
                            break;
                        }
                    }
                    Command::EditMedia { conversation_id, message_id, file, text, spans, invert_media, reply } => {
                        match account() {
                            Some(account) => {
                                let spawned = std::thread::Builder::new().name("telegram-edit-media".into()).spawn(move || {
                                    let _ = reply.send(
                                        edit_media(&account, &conversation_id, &message_id, &file, &text, &spans, invert_media)
                                            .map_err(refused),
                                    );
                                });
                                if let Err(err) = spawned {
                                    tracing::warn!("chatd: Telegram: edit media worker: {err}");
                                }
                            }
                            None => drop(reply.send(Err(Refusal::Refused("Telegram is offline.".to_owned())))),
                        }
                    }
                    command => {
                        let stop = matches!(&command, Command::Stop);
                        if cmd_tx.send(command).is_err() || stop {
                            break;
                        }
                    }
                }
            }
        })
        .map_err(|err| err.to_string())?;

    std::thread::Builder::new()
        .name("telegram-commands".into())
        .spawn(move || {
            let account = || current.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone();
            serve_commands(
                &ctx,
                cmd_rx,
                PACE,
                |id| {
                    match account() {
                        Some(account) => sync::backfill(&account, id),
                        // The link is down. The store holds its answer already and the ask waits
                        // for the next connect, where it fills what was opened.
                        None => held_back(&ctx.account.account, id.to_owned()),
                    }
                    true
                },
                |command| match account() {
                    Some(account) => serve(&account, command),
                    None => offline(&ctx, command),
                },
            );
            // The adapter was dropped (a sign-out, a new sign-in): the connection goes with it,
            // which is also what lets the thread that follows its events end.
            if let Some(account) = account() {
                account.wire.close();
            }
            held_drop(&ctx.account.account);
        })
        .map_err(|err| err.to_string())?;
    Ok(())
}

/// One connection, from opening the wire to losing it.
fn connect(
    ctx: &Context,
    saved: &Saved,
    current: &Mutex<Option<Arc<Account>>>,
    pending: &Arc<Mutex<live::PendingChats>>,
) -> Failure {
    let wire = match open(Some(saved)) {
        Ok(wire) => wire,
        Err(why) => return Failure::Dropped(why),
    };
    let Some(events) = wire.events() else {
        return Failure::Dropped("the wire has no events".to_owned());
    };
    let account = Arc::new(Account {
        files: files::Files::start(ctx),
        ctx: ctx.clone(),
        wire,
        me: saved.user,
        name: saved.name.clone(),
        dir: Mutex::new(Directory::new(saved.user)),
        live: Mutex::default(),
        pending: pending.clone(),
        dialog_pages: Mutex::default(),
    });
    // Files are fetched over this connection from the moment it is open and signed in, not
    // from the end of the sign-on below, which reads dialog pages, contacts and stories first:
    // a picture the shell asks for has no reason to wait for those.
    account.files.attach(&account);
    // Complete initial sign-on before announcing `Link::Connected`, so dialogs, contacts,
    // blocked list, unread channel checks, stories, and recovered live locations are all in place
    // when the account becomes connected; offload held backfills onto a background worker so live
    // updates and interactive sends never stall behind them.
    let ready = loop {
        match sync::sign_on(&account) {
            Err(fault) => match fault.flood() {
                Some(seconds) => {
                    ctx.attention(&wire::wait_words(seconds));
                    if ctx.pause(Duration::from_secs(seconds)) {
                        return Failure::Dropped("stopped".to_owned());
                    }
                    ctx.attention("");
                }
                None => break Err(fault),
            },
            Ok(()) => break Ok(()),
        }
    };
    if let Err(fault) = ready {
        return match fault.signed_out() {
            true => Failure::SignedOut("Telegram ended this session.".to_owned()),
            false => Failure::Dropped(fault.to_string()),
        };
    }
    *current.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(account.clone());
    // Dropped while signing on: the command thread has gone and will not close this wire.
    if ctx.stopped() {
        return Failure::Dropped("stopped".to_owned());
    }
    account.keep_session();
    // Announce presence right as the connection opens, before any user commands run.
    account.here();
    ctx.link(Link::Connected);
    // Offload held backfills onto a background worker so live updates and sends are not blocked.
    let held = held_take(&ctx.account.account);
    if !held.is_empty() {
        let bg_account = account.clone();
        let _ = std::thread::Builder::new().name("telegram-sync".into()).spawn(move || {
            for id in held {
                if bg_account.ctx.stopped() {
                    break;
                }
                sync::backfill(&bg_account, &id);
            }
        });
    }
    let mut said = Instant::now();
    let ended = loop {
        if said.elapsed() >= HERE_EVERY {
            account.here();
            said = Instant::now();
        }
        live::retry_pending(&account);
        sync::retry_unread_channels(&account);
        group_call::tick_keepalive(&account);
        location::tick(&account);
        let unread_check = account.live().unread_check;
        let keepalive = group_call::keepalive_deadline(&account);
        let wait = [
            Some(said + HERE_EVERY),
            live::pending_deadline(&account),
            unread_check,
            keepalive,
            location::next_deadline(&account),
        ]
        .into_iter()
        .flatten()
        .min()
        .unwrap_or(said + HERE_EVERY)
        .saturating_duration_since(Instant::now())
        .min(group_call::poll_cap());
        match events.recv_timeout(wait) {
            Ok(Event::Update { update, users, chats }) => {
                account.learn(&users, &chats);
                live::apply(&account, &update);
            }
            Ok(Event::Closed(why)) => break why,
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break "the connection closed".to_owned(),
        }
        if ctx.stopped() {
            break "stopped".to_owned();
        }
    };
    current.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take();
    // Whether the session is over is asked of the wire that just failed: a revoked session
    // closes the connection first and says why only when asked.
    let outcome = match wire::call(account.wire.as_ref(), &tl::functions::updates::GetState {}) {
        Err(fault) if fault.signed_out() => Failure::SignedOut("Telegram ended this session.".to_owned()),
        _ => Failure::Dropped(ended),
    };
    location::on_session_lost(&account, matches!(outcome, Failure::SignedOut(_)));
    outcome
}

struct Held {
    /// Conversation ids to fill, newest last, each with the account that asked. One read
    /// twice is still one look. Two accounts do not share a list.
    backs: VecDeque<(String, String)>,
}

/// Asks the shell made while the link was down, that the network hears at the next
/// connect: the conversation the user opened, whose store answer remains until then. One
/// ask once, at most this many, and gone the moment the session ends (a sign-out), so
/// nothing held outlives the account it was asked for.
static HELD: Mutex<Held> = Mutex::new(Held { backs: VecDeque::new() });

const HELD_BACKS: usize = 32;

fn held_lock() -> MutexGuard<'static, Held> {
    HELD.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn held_back(account: &str, id: String) {
    let mut held = held_lock();
    held.backs.retain(|(who, held_id)| who != account || held_id != &id);
    held.backs.push_back((account.to_owned(), id));
    while held.backs.iter().filter(|(who, _)| who == account).count() > HELD_BACKS {
        if let Some(at) = held.backs.iter().position(|(who, _)| who == account) {
            held.backs.remove(at);
        }
    }
}

fn held_take(account: &str) -> VecDeque<String> {
    let mut held = held_lock();
    let mut mine = VecDeque::new();
    let mut keep = VecDeque::new();
    for (who, id) in held.backs.drain(..) {
        if who == account {
            mine.push_back(id);
        } else {
            keep.push_back((who, id));
        }
    }
    held.backs = keep;
    mine
}

fn held_drop(account: &str) {
    held_lock().backs.retain(|(who, _)| who != account);
}

/// Answers a command while there is no connection.
fn offline(ctx: &Context, command: Command) {
    let down = || Refusal::Refused("Telegram is offline.".to_owned());
    match command {
        Command::Send { conversation_id, client_id, .. } => ctx.sent(&conversation_id, &client_id, Err("Telegram is offline.".to_owned())),
        Command::React { reply, .. }
        | Command::SendPaidReaction { reply, .. }
        | Command::TogglePaidReactionPrivacy { reply, .. }
        | Command::SetDefaultReaction { reply, .. }
        | Command::Edit { reply, .. } | Command::EditMedia { reply, .. }
        | Command::Delete { reply, .. }
        | Command::DeleteMany { reply, .. }
        | Command::DeleteParticipantHistory { reply, .. }
        | Command::ReportSpamMessages { reply, .. } => drop(reply.send(Err(down()))),
        Command::StarsBalance { reply } => drop(reply.send(Err(down()))),
        Command::Members { reply, .. } => drop(reply.send(Err(down()))),
        Command::Profile { reply, .. } | Command::ProfileIn { reply, .. } => drop(reply.send(Err(down()))),
        Command::ConversationInfo { reply, .. } => drop(reply.send(Err(down()))),
        Command::SetMute { reply, .. }
        | Command::SetDisappearing { reply, .. }
        | Command::SetDefaultDisappearing { reply, .. }
        | Command::Leave { reply, .. }
        | Command::ClearHistory { reply, .. } => drop(reply.send(Err(down()))),
        Command::File { reply, .. } | Command::ReorderPinned { reply, .. } => drop(reply.send(Err(down()))),
        Command::GetDefaultDisappearing { reply } => drop(reply.send(Err(down()))),
        Command::FolderSave { reply, .. } => drop(reply.send(Err(down()))),
        Command::FolderDelete { reply, .. } | Command::FoldersReorder { reply, .. } => drop(reply.send(Err(down()))),
        Command::SuggestedFolders { reply } => drop(reply.send(Err(down()))),
        Command::LoadTopics { reply, .. } => drop(reply.send(Err(down()))),
        Command::TopicCreate { reply, .. } => drop(reply.send(Err(down()))),
        Command::TopicUpdate { reply, .. } | Command::TopicDelete { reply, .. } => drop(reply.send(Err(down()))),
        Command::TopicIcons { reply } | Command::MessageEffects { reply } => drop(reply.send(Err(down()))),
        Command::CallRate { reply, .. } => drop(reply.send(Err(down()))),
        Command::ScheduledList { reply, .. } => drop(reply.send(Err(down()))),
        Command::CancelScheduled { reply, .. } | Command::SendScheduledNow { reply, .. } => drop(reply.send(Err(down()))),
        Command::Reschedule { reply, .. } => drop(reply.send(Err(down()))),
        Command::Pinned { reply, .. } => drop(reply.send(Err(down()))),
        Command::Pin { reply, .. } | Command::UnpinAll { reply, .. } => drop(reply.send(Err(down()))),
        Command::Reactors { reply, .. } => drop(reply.send(Err(down()))),
        Command::ReadBy { reply, .. } => drop(reply.send(Err(down()))),
        Command::Forward { reply, .. } => drop(reply.send(Err(down()))),
        Command::Report { reply, .. } => drop(reply.send(Err(down()))),
        Command::ReportReasons { reply, .. } => drop(reply.send(Err(down()))),
        Command::SearchShared { reply, .. } => drop(reply.send(Err(down()))),
        Command::CallHistory { reply, .. } => drop(reply.send(Err(down()))),
        Command::DeleteCallEntries { reply, .. } => drop(reply.send(Err(down()))),
        Command::GetPrivacy { reply, .. } | Command::SetPrivacy { reply, .. } => drop(reply.send(Err(down()))),
        Command::GetAutoDownload { reply } | Command::SetAutoDownload { reply, .. } => drop(reply.send(Err(down()))),
        Command::GetBoosts { reply, .. } | Command::ApplyBoost { reply, .. } => drop(reply.send(Err(down()))),
        Command::GetBotMenu { reply, .. } => drop(reply.send(Err(down()))),
        Command::StartBot { reply, .. } | Command::SharePhone { reply, .. } => drop(reply.send(Err(down()))),
        Command::Search { reply, .. } => drop(reply.send(Err(down()))),
        Command::JumpToDate { reply, .. } => drop(reply.send(Err(down()))),
        Command::SearchCalendar { reply, .. } => drop(reply.send(Err(down()))),
        Command::Catalog { reply, .. } => drop(reply.send(Err(down()))),
        Command::OpenLink { reply, .. } => drop(reply.send(Err(down()))),
        Command::TranslateMessages { reply, .. } => drop(reply.send(Err(down()))),
        Command::SaveGif { reply, .. } | Command::StickerSet { reply, .. } | Command::FaveSticker { reply, .. } => drop(reply.send(Err(down()))),
        Command::PressButton { reply, .. } => drop(reply.send(Err(down()))),
        Command::GetNotifyDefaults { reply }
        | Command::SetNotifyDefault { reply, .. }
        | Command::ResetNotifyDefaults { reply } => drop(reply.send(Err(down()))),
        Command::SavedDialogs { reply } => drop(reply.send(Err(down()))),
        Command::SavedHistory { reply, .. } => drop(reply.send(Err(down()))),
        Command::ActiveSessions { reply } => drop(reply.send(Err(down()))),
        Command::EndSession { reply, .. } => drop(reply.send(Err(down()))),
        Command::UnreadItems { reply, .. } => drop(reply.send(Err(down()))),
        Command::MarkUnreadItemsRead { reply, .. } => drop(reply.send(Err(down()))),
        Command::Transcribe { reply, .. } => drop(reply.send(Err(down()))),
        Command::RateTranscript { reply, .. } => drop(reply.send(Err(down()))),
        Command::Stories { reply, .. } => drop(reply.send(Err(down()))),
        Command::ReadStory { reply, .. }
        | Command::ReactStory { reply, .. }
        | Command::StopLiveLocation { reply, .. }
        | Command::StopAllLiveLocations { reply } => drop(reply.send(Err(down()))),
        Command::ReplyStory { reply, .. } => drop(reply.send(Err(down()))),
        Command::SendLocation { reply, .. } => drop(reply.send(Err(down()))),
        Command::StartLiveLocation { reply, .. }
        | Command::UpdateLiveLocation { reply, .. } => drop(reply.send(Err(down()))),
        Command::ActiveLiveLocations { reply } => drop(reply.send(Ok(Vec::new()))),
        Command::Translate { reply, .. } => drop(reply.send(Err(down()))),
        Command::SendWith { conversation_id, client_id, .. } => ctx.sent(&conversation_id, &client_id, Err("Telegram is offline.".to_owned())),
        Command::StartDirect { reply, .. }
        | Command::StartGroup { reply, .. }
        | Command::CreateGroup { reply, .. }
        | Command::CreateChannel { reply, .. }
        | Command::Handoff { reply, .. } => drop(reply.send(Err(down()))),
        Command::MembersAdd { reply, .. }
        | Command::SetProfile { reply, .. }
        | Command::SetAvatar { reply, .. }
        | Command::SetPresence { reply, .. }
        | Command::HandleJoinRequest { reply, .. } => drop(reply.send(Err(down()))),
        Command::InvitePreview { reply, .. } => drop(reply.send(Err(down()))),
        Command::InviteJoin { reply, .. } => drop(reply.send(Err(down()))),
        Command::ChatInvites { reply, .. } => drop(reply.send(Err(down()))),
        Command::CreateInvite { reply, .. } | Command::RevokeInvite { reply, .. } => drop(reply.send(Err(down()))),
        Command::JoinRequests { reply, .. } => drop(reply.send(Err(down()))),
        Command::OpenForum { reply, .. } => drop(reply.send(Err(down()))),
        Command::ResolveUsername { reply, .. } => drop(reply.send(Err(down()))),
        Command::PreviewChannel { reply, .. } | Command::Join { reply, .. } => drop(reply.send(Err(down()))),
        Command::GroupCallSchedule { reply, .. }
        | Command::GroupCallStart { reply, .. }
        | Command::GroupCallSubscribe { reply, .. }
        | Command::GroupCallJoin { reply, .. }
        | Command::GroupCallSaveDefaultJoinAs { reply, .. }
        | Command::GroupCallEditTitle { reply, .. }
        | Command::GroupCallDiscard { reply, .. }
        | Command::GroupCallSettings { reply, .. }
        | Command::GroupCallRaiseHand { reply, .. }
        | Command::GroupCallModerate { reply, .. }
        | Command::GroupCallRtmpQuality { reply, .. }
        | Command::ConferenceJoin { reply, .. }
        | Command::ConferenceRemove { reply, .. } => drop(reply.send(Err(down()))),
        Command::GroupCallRecord { reply, .. } => drop(reply.send(Err(down()))),
        Command::GroupCallRtmpUrl { reply, .. } => drop(reply.send(Err(down()))),
        Command::GroupCallJoinAs { reply, .. } => drop(reply.send(Err(down()))),
        Command::GroupCallCreate { reply, .. }
        | Command::GroupCallExportInvite { reply, .. } => drop(reply.send(Err(down()))),
        Command::GroupCallInvite { reply, .. } => drop(reply.send(Err(down()))),
        Command::ConferenceResolve { reply, .. } | Command::ConferenceCreate { reply, .. } => {
            drop(reply.send(Err(down())));
        }
        Command::CallAddPeople { reply, .. } => drop(reply.send(Err(down()))),
        Command::SearchPeople(query) => ctx.searched(&query),
        other => other.unsupported(ctx),
    }
}

fn serve(account: &Arc<Account>, command: Command) {
    let ctx = &account.ctx;
    match command {
        Command::History { conversation_id, before } => drop(sync::history_off(account, &conversation_id, sync::Around::Before(&before))),
        Command::HistoryAfter { conversation_id, after } => drop(sync::history_off(account, &conversation_id, sync::Around::After(&after))),
        Command::HistoryAround { conversation_id, around } => drop(sync::history_off(account, &conversation_id, sync::Around::At(&around))),
        // The chat list is current from updates; only a default mute changing needs it read
        // again, and then only when the user opens it.
        Command::OpenHome => {
            if std::mem::take(&mut account.live().stale) {
                if let Err(fault) = sync::dialogs(account) {
                    tracing::warn!("chatd: Telegram: chats: {fault}");
                }
            }
        }
        Command::Watch(watching) => sync::on_screen(account, &watching),
        // Opening a forum lists its topics, once per open; the landing the shell then reads
        // from the store is named by what this read left.
        Command::OpenForum { conversation_id, reply, .. } => {
            sync::backfill(account, &conversation_id);
            let _ = reply.send(Ok(None));
        }
        Command::LoadTopics { conversation_id, query, offset, limit, reply } => {
            let _ = reply.send(sync::load_topics(account, &conversation_id, query.as_deref(), offset, limit).map_err(refused));
        }
        Command::TopicCreate { conversation_id, title, icon_color, icon_emoji_id, reply } => {
            let _ = reply.send(
                sync::create_topic(account, &conversation_id, &title, icon_color, icon_emoji_id.as_deref()).map_err(refused),
            );
        }
        Command::TopicUpdate { conversation_id, title, icon_emoji_id, closed, hidden, pinned, reply } => {
            let _ = reply.send(
                sync::update_topic(account, &conversation_id, title.as_deref(), icon_emoji_id.as_deref(), closed, hidden, pinned)
                    .map_err(refused),
            );
        }
        Command::TopicDelete { conversation_id, reply } => {
            let _ = reply.send(sync::delete_topic(account, &conversation_id).map_err(refused));
        }
        Command::TopicIcons { reply } => {
            let _ = reply.send(catalog::topic_icons(account).map_err(refused));
        }
        Command::MessageEffects { reply } => {
            let _ = reply.send(catalog::effects(account).map(|items| crate::adapters::CatalogPage { items, cursor: None }).map_err(refused));
        }
        Command::CallRate { call_id, rating, reasons, comment, user_initiative, reply } => {
            let _ = reply.send(rate_call(account, &call_id, rating, &reasons, &comment, user_initiative).map_err(refused));
        }
        Command::ScheduledList { conversation_id, reply } => {
            let _ = reply.send(info::scheduled_list(account, &conversation_id).map_err(refused));
        }
        Command::CancelScheduled { conversation_id, scheduled_id, reply } => {
            let _ = reply.send(info::cancel_scheduled(account, &conversation_id, &scheduled_id).map_err(refused));
        }
        Command::SendScheduledNow { conversation_id, scheduled_id, reply } => {
            let _ = reply.send(info::send_scheduled_now(account, &conversation_id, &scheduled_id).map_err(refused));
        }
        Command::Reschedule { conversation_id, scheduled_id, text, post_at, reply } => {
            let _ = reply.send(
                info::reschedule(account, &conversation_id, &scheduled_id, text.as_deref(), post_at).map_err(refused),
            );
        }
        Command::Wanted { ids, retry, conversation } => drop(account.files.asked(&ids, retry, conversation)),
        Command::WantedSpan { ids, span, conversation } => drop(account.files.asked_span(&ids, span, conversation)),
        Command::Previews(ids) => sync::previews(account, &ids),
        Command::MarkRead { conversation_id, message_id } => mark_read(account, &conversation_id, &message_id),
        Command::MarkUnread { conversation_id, .. } => mark_dialog_unread(account, &conversation_id, true),
        Command::Send { conversation_id, client_id, text, reply_to } => {
            let outcome = crate::sendtime::run(&client_id, || {
                send_text(account, &conversation_id, &client_id, &text, reply_to.as_deref(), Options::default(), &[])
            });
            ctx.sent(&conversation_id, &client_id, outcome.map_err(|fault| fault.words()));
        }
        Command::SendWith { conversation_id, client_id, text, reply_to, with } => {
            send::send_with(account, &conversation_id, &client_id, &text, reply_to.as_deref(), *with);
        }
        Command::CancelSend { conversation_id, client_id } => send::cancel(account, &conversation_id, &client_id),
        Command::React { conversation_id, message_id, emoji, on, burst, reply } => {
            let _ = reply.send(react::react(account, &conversation_id, &message_id, &emoji, on, burst).map_err(refused));
        }
        Command::ReactionRules { conversation_id, reply } => {
            let _ = reply.send(react::rules(account, &conversation_id).map_err(refused));
        }
        Command::Reactors { conversation_id, message_id, emoji, burst: _, after, limit, reply } => {
            let _ = reply.send(react::reactors(account, &conversation_id, &message_id, &emoji, after, limit).map_err(refused));
        }
        Command::ReadBy { conversation_id, message_id, reply } => {
            // The same name refuses a call elsewhere; here it is about read times.
            let _ = reply.send(react::read_by(account, &conversation_id, &message_id).map_err(|fault| match fault.is("USER_PRIVACY_RESTRICTED") {
                true => Refusal::Refused("This person does not share when they read messages.".to_owned()),
                false => refused(fault),
            }));
        }
        Command::StarsBalance { reply } => {
            let _ = reply.send(react::stars_balance(account).map_err(refused));
        }
        Command::SendPaidReaction { conversation_id, message_id, count, anonymous, reply } => {
            let _ = reply.send(react::send_paid(account, &conversation_id, &message_id, count, anonymous).map_err(refused));
        }
        Command::TogglePaidReactionPrivacy { conversation_id, message_id, anonymous, reply } => {
            let _ = reply.send(react::toggle_paid_privacy(account, &conversation_id, &message_id, anonymous).map_err(refused));
        }
        Command::SetDefaultReaction { emoji, reply } => {
            let _ = reply.send(react::set_default(account, &emoji).map_err(refused));
        }
        Command::SendRules { conversation_id, reply } => {
            let _ = reply.send(info::send_rules(account, &conversation_id).map_err(refused));
        }
        Command::Edit { conversation_id, message_id, text, spans, suppress_embeds: _, keep_attachments: _, reply } => {
            let _ = reply.send(edit(account, &conversation_id, &message_id, &text, &spans).map_err(refused));
        }
        Command::EditMedia { conversation_id, message_id, file, text, spans, invert_media, reply } => {
            let _ = reply.send(edit_media(account, &conversation_id, &message_id, &file, &text, &spans, invert_media).map_err(refused));
        }
        Command::Delete { conversation_id, message_id, scope, reply } => {
            let _ = reply.send(delete(account, &conversation_id, &message_id, scope).map_err(refused));
        }
        Command::DeleteMany { conversation_id, message_ids, scope, reply } => {
            let _ = reply.send(delete_many(account, &conversation_id, &message_ids, scope).map_err(refused));
        }
        Command::DeleteParticipantHistory { conversation_id, person_id, reply } => {
            let _ = reply.send(info::delete_participant_history(account, &conversation_id, &person_id).map_err(refused));
        }
        Command::ReportSpamMessages { conversation_id, person_id, message_ids, reply } => {
            let _ = reply.send(info::report_spam_messages(account, &conversation_id, &person_id, &message_ids).map_err(refused));
        }
        Command::Typing { conversation_id, activity } => typing(account, &conversation_id, activity),
        Command::FollowLink { conversation_id, message_id } => sync::followed(account, &conversation_id, &message_id),
        Command::MarkPlayed { conversation_id, message_id } => mark_played(account, &conversation_id, &message_id),
        Command::Draft { conversation_id, text } => save_draft(account, &conversation_id, &text),
        Command::SearchPeople(query) => {
            // `broadcasts` asks for public channels. Bots stay out: the shell hides them.
            let request = tl::functions::contacts::Search { broadcasts: true, bots: false, q: query.clone(), limit: 25 };
            if let Ok(tl::enums::contacts::Found::Found(found)) = account.ask(&request) {
                account.learn(&found.users, &found.chats);
                // Learn runs first. A non-member has no preview yet, so refresh drops it; the row is recorded after.
                keep_found(account, &found.my_results);
                keep_found(account, &found.results);
            }
            // Resolving is tightly flood-limited: only an explicit, complete @username asks
            // for it, after ranked search. Never hold queued sends up waiting out a flood.
            if let Some(username) = query.trim().strip_prefix('@').filter(|name| {
                (5..=32).contains(&name.len()) && name.as_bytes()[0].is_ascii_alphabetic()
                    && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
            }) {
                let request = tl::functions::contacts::ResolveUsername { username: username.to_owned(), referer: None };
                if let Ok(tl::enums::contacts::ResolvedPeer::Peer(found)) = wire::call(account.wire.as_ref(), &request) {
                    account.learn(&found.users, &found.chats);
                    keep_found(account, std::slice::from_ref(&found.peer));
                }
            }
            // A channel on screen is searched too. The contact search above already stands.
            members::search_open(account, &query);
            ctx.searched(&query);
        }
        Command::ResolveUsername { username, reply } => {
            let _ = reply.send(resolve_username(account, &username).map_err(refused));
        }
        Command::Members { conversation_id, offset, limit, reply } => {
            let _ = reply.send(members::list(account, &conversation_id, offset, limit).map_err(refused));
        }
        Command::MembersAdd { conversation_id, people, reply, .. } => {
            let _ = reply.send(members::add_members(account, &conversation_id, &people).map_err(refused));
        }
        Command::StartGroup { people, title, reply } => {
            let _ = reply.send(members::start_group(account, &people, title.as_deref()).map_err(refused));
        }
        Command::CreateGroup { members: people, name, reply } => {
            let _ = reply.send(members::start_group(account, &people, name.as_deref()).map_err(refused));
        }
        Command::CreateChannel { name, kind, private, description, username, reply, .. } => {
            let _ = reply.send(
                members::create_channel(account, &name, kind, private, description.as_deref(), username.as_deref())
                    .map_err(refused),
            );
        }
        Command::MembersRemove { conversation_id, person, reply } => {
            let _ = reply.send(manage::members_remove(account, &conversation_id, &person).map_err(refused));
        }
        Command::ConversationUpdate { conversation_id, title, topic, description, reply } => {
            let _ = reply.send(
                manage::update_conversation(account, &conversation_id, title.as_deref(), topic.as_deref(), description.as_deref())
                    .map_err(refused),
            );
        }
        Command::ConversationPicture { conversation_id, path, reply } => {
            let _ = reply.send(manage::update_picture(account, &conversation_id, &path).map_err(refused));
        }
        Command::ModerateMember { conversation_id, person, action, reply } => {
            let _ = reply.send(manage::moderate_member(account, &conversation_id, &person, &action).map_err(refused));
        }
        Command::SetAdmin { conversation_id, person, rights, reply } => {
            let _ = reply.send(manage::set_admin(account, &conversation_id, &person, &rights).map_err(refused));
        }
        Command::TransferOwnership { conversation_id, person, password, reply } => {
            let _ = reply.send(manage::transfer_ownership(account, &conversation_id, &person, &password).map_err(refused));
        }
        Command::UpdateChatSettings { conversation_id, settings, reply } => {
            let _ = reply.send(manage::update_settings(account, &conversation_id, &settings).map_err(refused));
        }
        Command::AdminLog { conversation_id, limit, reply } => {
            let _ = reply.send(manage::admin_log(account, &conversation_id, limit).map_err(refused));
        }
        Command::SendAsOptions { conversation_id, reply } => {
            let _ = reply.send(manage::send_as_options(account, &conversation_id).map_err(refused));
        }
        Command::SetDefaultSendAs { conversation_id, peer, reply } => {
            let _ = reply.send(manage::set_default_send_as(account, &conversation_id, &peer).map_err(refused));
        }
        Command::StartDirect { person_id, reply } => {
            // Nothing reaches the other person: the chat exists on Telegram once a message does.
            let started = match Who::parse(&person_id) {
                Some((who @ Who::User(_), None)) => sync::ensure_row(account, who, None).then_some(person_id),
                _ => None,
            };
            let _ = reply.send(started.ok_or_else(|| Refusal::Refused("That person can't be messaged from here.".to_owned())));
        }
        Command::Profile { person_id, reply } => {
            let _ = reply.send(info::profile(account, &person_id).map_err(refused));
        }
        Command::ProfileIn { person_id, space_id, reply } => {
            let _ = reply.send(info::profile_in(account, &person_id, &space_id).map_err(refused));
        }
        Command::SetProfile { name, about, pronouns: _, username, emoji, birthday, reply, .. } => {
            let _ = reply.send(info::set_profile(account, name, about, username, emoji, birthday).map_err(refused));
        }
        Command::SetAvatar { path, reply } => {
            let _ = reply.send(info::set_avatar(account, &path).map_err(refused));
        }
        Command::SetPresence { status_emoji, clear_at, reply, .. } => {
            // Telegram has no manual offline/away switch (and must never send updateStatus offline);
            // the status slot carries Telegram Premium emoji status with an optional expiry timer.
            let outcome = match status_emoji {
                Some(emoji) => info::set_emoji_status(account, &emoji, clear_at).map_err(refused),
                None => Err(Refusal::Unsupported),
            };
            let _ = reply.send(outcome);
        }
        Command::ConversationInfo { conversation_id, reply } => {
            let _ = reply.send(info::conversation(account, &conversation_id).map_err(refused));
        }
        Command::InvitePreview { code, reply, .. } => {
            let _ = reply.send(info::invite_preview(account, &code).map_err(refused));
        }
        Command::InviteJoin { code, reply } => {
            let _ = reply.send(info::invite_join(account, &code).map_err(refused));
        }
        Command::PreviewChannel { conversation_id, reply } => {
            let _ = reply.send(info::preview_public(account, &conversation_id).map_err(refused));
        }
        Command::Join { conversation_id, reply } => {
            let _ = reply.send(info::join_public(account, &conversation_id).map_err(refused));
        }
        Command::ChatInvites { conversation_id, revoked, reply } => {
            let _ = reply.send(info::chat_invites(account, &conversation_id, revoked).map_err(refused));
        }
        Command::CreateInvite { conversation_id, title, expire_date, usage_limit, request_needed, reply } => {
            let _ = reply.send(
                info::create_invite(account, &conversation_id, title, expire_date, usage_limit, request_needed)
                    .map_err(refused),
            );
        }
        Command::RevokeInvite { conversation_id, link, reply } => {
            let _ = reply.send(info::revoke_invite(account, &conversation_id, &link).map_err(refused));
        }
        Command::JoinRequests { conversation_id, link, limit, reply } => {
            let _ = reply.send(info::join_requests(account, &conversation_id, link, limit).map_err(refused));
        }
        Command::HandleJoinRequest { conversation_id, user_id, approved, link, reply } => {
            let _ = reply.send(
                info::handle_join_request(account, &conversation_id, user_id.as_deref(), approved, link)
                    .map_err(refused),
            );
        }
        Command::SetMute { conversation_id, notify, until, reply } => {
            let _ = reply.send(info::set_mute(account, &conversation_id, notify, until).map_err(refused));
        }
        Command::SetDisappearing { conversation_id, seconds, reply } => {
            let _ = reply.send(info::set_disappearing(account, &conversation_id, seconds).map_err(refused));
        }
        Command::GetDefaultDisappearing { reply } => {
            let _ = reply.send(info::get_default_disappearing(account).map_err(refused));
        }
        Command::SetDefaultDisappearing { seconds, reply } => {
            let _ = reply.send(info::set_default_disappearing(account, seconds).map_err(refused));
        }
        Command::Leave { conversation_id, silent: _, reply } => {
            let _ = reply.send(info::leave(account, &conversation_id).map_err(refused));
        }
        Command::ClearHistory { conversation_id, delete_chat, revoke, reply } => {
            let _ = reply.send(info::clear_history(account, &conversation_id, delete_chat, revoke).map_err(refused));
        }
        Command::File { conversation_id, pinned, archived, folder_add, folder_remove, reply } => {
            let _ = reply.send(
                filing::file(account, &conversation_id, pinned, archived, folder_add.as_deref(), folder_remove.as_deref())
                    .map_err(refused),
            );
        }
        Command::ReorderPinned { folder, conversation_ids, reply } => {
            let _ = reply.send(filing::reorder_pins(account, folder.as_deref(), &conversation_ids).map_err(refused));
        }
        Command::FolderSave { folder, reply } => {
            let _ = reply.send(filing::save_folder(account, &folder).map_err(refused));
        }
        Command::FolderDelete { folder_id, reply } => {
            let _ = reply.send(filing::delete_folder(account, &folder_id).map_err(refused));
        }
        Command::FoldersReorder { order, reply } => {
            let _ = reply.send(filing::reorder_folders(account, &order).map_err(refused));
        }
        Command::SuggestedFolders { reply } => {
            let _ = reply.send(filing::suggested_folders(account).map_err(refused));
        }
        Command::Pinned { conversation_id, reply } => {
            let _ = reply.send(info::pinned(account, &conversation_id).map_err(refused));
        }
        Command::Pin { conversation_id, message_id, pinned, notify, me_only, reply } => {
            let _ = reply.send(info::pin(account, &conversation_id, &message_id, pinned, notify, me_only).map_err(refused));
        }
        Command::UnpinAll { conversation_id, reply } => {
            let _ = reply.send(info::unpin_all(account, &conversation_id).map_err(refused));
        }
        Command::Forward { from_conversation_id, message_ids, to_conversation_ids, note, reply } => {
            let _ = reply.send(info::forward(account, &from_conversation_id, &message_ids, &to_conversation_ids, &note).map_err(refused));
        }
        Command::Report { target, reason, note, block, reply } => {
            let _ = reply.send(info::report(account, &target, reason, &note, block).map_err(refused));
        }
        Command::ReportReasons { reply, .. } => {
            let _ = reply.send(Ok(protocol::ReportReason::ALL.to_vec()));
        }
        Command::Search { query, scope, filters, cursor, reply, .. } => {
            let result = match scope {
                super::SearchScope::Conversation(id) => {
                    info::search_messages(account, &id, &query, &filters, cursor.as_deref()).map_err(refused)
                }
                super::SearchScope::Account => {
                    info::search_global(account, &query, &filters, cursor.as_deref()).map_err(refused)
                }
                super::SearchScope::Space(_) | super::SearchScope::Home => Err(Refusal::Unsupported),
            };
            let _ = reply.send(result.map(super::SearchPage::from));
        }
        Command::JumpToDate { conversation_id, date, reply } => {
            let _ = reply.send(info::jump_to_date(account, &conversation_id, date).map_err(refused));
        }
        Command::SearchCalendar { conversation_id, kind, offset_date, reply } => {
            let _ = reply.send(info::search_calendar(account, &conversation_id, kind, offset_date).map_err(refused));
        }
        Command::SearchShared { conversation_id, kind, before, limit, reply } => {
            let _ = reply.send(info::shared(account, &conversation_id, kind, before.as_deref(), limit).map_err(refused));
        }
        Command::CallHistory { missed, before, limit, reply } => {
            let _ = reply.send(info::call_history(account, missed, before.as_deref(), limit).map_err(refused));
        }
        Command::DeleteCallEntries { message_ids, revoke, reply } => {
            let _ = reply.send(info::delete_call_entries(account, &message_ids, revoke).map_err(refused));
        }
        Command::GetPrivacy { key, reply } => {
            let _ = reply.send(info::get_privacy(account, key).map_err(refused));
        }
        Command::SetPrivacy { key, policy, reply } => {
            let _ = reply.send(info::set_privacy(account, key, &policy).map_err(refused));
        }
        Command::GetAutoDownload { reply } => {
            let _ = reply.send(info::get_auto_download(account).map_err(refused));
        }
        Command::SetAutoDownload { settings, reply } => {
            let _ = reply.send(info::set_auto_download(account, &settings).map_err(refused));
        }
        Command::GetBoosts { conversation_id, reply } => {
            let _ = reply.send(info::get_boosts(account, &conversation_id).map_err(refused));
        }
        Command::ApplyBoost { conversation_id, reply } => {
            let _ = reply.send(info::apply_boost(account, &conversation_id).map_err(refused));
        }
        Command::GetBotMenu { conversation_id, reply } => {
            let _ = reply.send(info::bot_menu(account, &conversation_id).map_err(refused));
        }
        Command::StartBot { conversation_id, start_param, reply } => {
            let _ = reply.send(info::start_bot(account, &conversation_id, &start_param).map_err(refused));
        }
        Command::SharePhone { conversation_id, reply } => {
            let _ = reply.send(info::share_phone(account, &conversation_id).map_err(refused));
        }
        Command::Catalog { kind, space_id, query, cursor, reply, .. } => {
            let _ = reply.send(catalog::catalog(account, kind, space_id.as_deref(), &query, cursor.as_deref()).map_err(refused));
        }
        Command::OpenLink { url, reply } => {
            let _ = reply.send(open_link::open(account, &url).map_err(refused));
        }
        Command::TranslateMessages { conversation_id, message_ids, to, reply } => {
            let _ = reply.send(translate::translate(account, &conversation_id, &message_ids, &to).map_err(refused));
        }
        Command::MessageAction { conversation_id, message_id, block_id, action_id, value, reply, .. } => {
            let action = action_id.as_str();
            let answer = match action {
                "tg:giveaway_info" => {
                    let target_id = value.parse::<i32>().ok().or_else(|| message_id.parse::<i32>().ok()).unwrap_or(0);
                    info::giveaway_info(account, &conversation_id, target_id).map(Some).map_err(refused)
                }
                "tg:game" => {
                    let target_id = value.parse::<i32>().ok().or_else(|| message_id.parse::<i32>().ok()).unwrap_or(0);
                    info::game_play(account, &conversation_id, target_id).map(Some).map_err(refused)
                }
                "tg:game_scores" => {
                    let target_id = value.parse::<i32>().ok().or_else(|| message_id.parse::<i32>().ok()).unwrap_or(0);
                    info::game_scores(account, &conversation_id, target_id).map(Some).map_err(refused)
                }
                "tg:webapp"
                | "tg:webapp_simple"
                | "tg:webapp_main"
                | "tg:webapp_app"
                | "tg:webapp_prolong"
                | "tg:webapp_data"
                | "tg:webapp_result"
                | "tg:attach_menu"
                | "tg:url_auth"
                | "tg:url_auth_accept" => {
                    let target_id = message_id.parse::<i32>().unwrap_or(0);
                    info::webapp_action(account, &conversation_id, target_id, action, &block_id, &value).map(Some).map_err(refused)
                }
                _ => Err(Refusal::Unsupported),
            };
            let _ = reply.send(answer);
        }
        Command::SaveGif { id, unsave, reply } => {
            let _ = reply.send(catalog::save_gif(account, &id, unsave).map_err(refused));
        }
        Command::StickerSet { set, install, order, reply } => {
            let _ = reply.send(catalog::sticker_set(account, &set, install, &order).map_err(refused));
        }
        Command::FaveSticker { id, unfave, reply } => {
            let _ = reply.send(catalog::fave_sticker(account, &id, unfave).map_err(refused));
        }
        Command::PressButton { conversation_id, message_id, data, reply } => {
            let _ = reply.send(info::press_button(account, &conversation_id, &message_id, &data).map_err(refused));
        }
        Command::GetNotifyDefaults { reply } => {
            let _ = reply.send(info::get_notify_defaults(account).map_err(refused));
        }
        Command::SetNotifyDefault { scope, muted, reply } => {
            let _ = reply.send(info::set_notify_default(account, scope, muted).map_err(refused));
        }
        Command::ResetNotifyDefaults { reply } => {
            let _ = reply.send(info::reset_notify_defaults(account).map_err(refused));
        }
        Command::SavedDialogs { reply } => {
            let _ = reply.send(info::saved_dialogs(account).map_err(refused));
        }
        Command::SavedHistory { peer_id, tag, limit, reply } => {
            let _ = reply.send(info::saved_history(account, peer_id.as_deref(), tag.as_deref(), limit).map_err(refused));
        }
        Command::ActiveSessions { reply } => {
            let _ = reply.send(info::active_sessions(account).map_err(refused));
        }
        Command::EndSession { session_id, reply } => {
            let res = info::end_session(account, &session_id).map_err(|fault| match &fault {
                Fault::Rpc { name, .. } if name == "CURRENT_SESSION_FORBIDDEN" => {
                    Refusal::Refused("Use Sign out to end this device's session.".to_owned())
                }
                Fault::Rpc { name, .. } if name == "FRESH_RESET_AUTHORISATION_FORBIDDEN" => {
                    Refusal::Refused("Telegram requires a session to be at least 24 hours old before ending other devices.".to_owned())
                }
                _ => refused(fault),
            });
            let _ = reply.send(res);
        }
        Command::UnreadItems { conversation_id, kind, limit, reply } => {
            let _ = reply.send(info::unread_items(account, &conversation_id, kind, limit).map_err(refused));
        }
        Command::MarkUnreadItemsRead { conversation_id, kind, message_ids, reply } => {
            let _ = reply.send(info::mark_unread_items_read(account, &conversation_id, kind, &message_ids).map_err(refused));
        }
        Command::Transcribe { conversation_id, message_id, reply } => {
            let _ = reply.send(info::transcribe(account, &conversation_id, &message_id).map_err(refused));
        }
        Command::RateTranscript { conversation_id, message_id, transcription_id, good, reply } => {
            let _ = reply.send(info::rate_transcript(account, &conversation_id, &message_id, transcription_id, good).map_err(refused));
        }
        Command::Stories { peer_id, reply } => {
            let _ = reply.send(stories::list(account, peer_id.as_deref()).map_err(refused));
        }
        Command::ReadStory { peer_id, story_id, reply } => {
            let _ = reply.send(stories::read_story(account, &peer_id, &story_id).map_err(refused));
        }
        Command::ReactStory { peer_id, story_id, emoji, reply } => {
            let _ = reply.send(stories::react_story(account, &peer_id, &story_id, emoji.as_deref()).map_err(refused));
        }
        Command::ReplyStory { peer_id, story_id, client_id, text, reply } => {
            let _ = reply.send(stories::reply_story(account, &peer_id, &story_id, &client_id, &text).map_err(refused));
        }
        Command::SendLocation { conversation_id, client_id, point, reply_to, reply } => {
            let _ = reply.send(location::send_one_time(account, &conversation_id, &client_id, point, reply_to.as_deref()).map_err(refused));
        }
        Command::StartLiveLocation { conversation_id, client_id, point, period_secs, proximity_alert_radius, reply_to, reply } => {
            let _ = reply.send(location::start_live(account, &conversation_id, &client_id, point, period_secs, proximity_alert_radius, reply_to.as_deref()).map_err(refused));
        }
        Command::UpdateLiveLocation { conversation_id, message_id, point, proximity_alert_radius, reply } => {
            let _ = reply.send(location::update_live(account, &conversation_id, &message_id, point, proximity_alert_radius).map_err(refused));
        }
        Command::StopLiveLocation { conversation_id, message_id, reply } => {
            let _ = reply.send(location::stop_live(account, &conversation_id, &message_id).map_err(refused));
        }
        Command::StopAllLiveLocations { reply } => {
            let _ = reply.send(location::stop_all(account).map_err(refused));
        }
        Command::ActiveLiveLocations { reply } => {
            let _ = reply.send(Ok(location::active_list(account)));
        }
        Command::Translate { conversation_id, message_id, to, reply } => {
            let _ = reply.send(translate::one(account, &conversation_id, &message_id, &to).map_err(refused));
        }
        Command::Handoff { conversation_id, reply } => {
            let link = Who::parse(&conversation_id).map(|(who, _)| {
                let handle = account.dir().get(who).map(|known| known.handle.clone()).unwrap_or_default();
                match (who, handle.as_str()) {
                    (_, handle) if !handle.is_empty() => format!("tg://resolve?domain={handle}"),
                    (Who::User(id), _) => format!("tg://user?id={id}"),
                    (Who::Group(id), _) => format!("tg://openmessage?chat_id={id}"),
                    (Who::Channel(id), _) => format!("tg://privatepost?channel={id}&post=1"),
                }
            });
            let _ = reply.send(link.ok_or(Refusal::Unsupported));
        }
        Command::Relate { person_id, action, reply } => {
            let answer = match action {
                RelateAction::Accept | RelateAction::Ignore | RelateAction::Cancel => {
                    Err(Refusal::Refused("Telegram has no friend request.".to_owned()))
                }
                RelateAction::IgnoreUser | RelateAction::UnignoreUser => {
                    Err(Refusal::Refused("Telegram does not support ignoring users.".to_owned()))
                }
                action => relate(account, &person_id, action).map_err(refused),
            };
            let _ = reply.send(answer);
        }
        Command::CallJoin(conversation_id) => {
            if conference::is_conference_id(&conversation_id) {
                let _ = conference::join(account, None, Some(conversation_id), None, false);
            } else {
                match Who::parse(&conversation_id) {
                    Some((who @ Who::User(_), None)) => call::join_direct(account, who, false),
                    Some((who @ (Who::Group(_) | Who::Channel(_)), None)) => group_call::join_group(account, who),
                    _ => ctx.call_failed(&conversation_id, protocol::CallFailure::Refused, "Calls aren't available in this conversation."),
                }
            }
        }
        Command::CallJoinVideo(conversation_id) => match Who::parse(&conversation_id) {
            Some((who @ Who::User(_), None)) => call::join_direct(account, who, true),
            _ => ctx.call_failed(&conversation_id, protocol::CallFailure::Refused, "Video calls aren't available in this conversation."),
        },
        Command::CallLeave(conversation_id) => {
            if !conference::leave_or_decline(account, &conversation_id) {
                match Who::parse(&conversation_id) {
                    Some((who @ Who::User(_), None)) => call::leave_direct(account, who),
                    Some((who @ (Who::Group(_) | Who::Channel(_)), None)) => group_call::leave_group(account, who),
                    _ => {}
                }
            }
        }
        Command::CallAudio { muted, deafened } => group_call::set_group_audio(account, muted, deafened),
        Command::CallPicture(picture) => {
            match &picture {
                crate::adapters::Picture::Camera(on) => group_call::on_camera(account, *on),
                crate::adapters::Picture::Share { on, .. } => group_call::on_share(account, *on),
                crate::adapters::Picture::Watch(_) | crate::adapters::Picture::WatchList(_) => {}
            }
            call::on_call_picture(account, picture);
        }
        Command::CallAddPeople { conversation_id, people, reply } => {
            let _ = reply.send(conference::add_people(account, &conversation_id, &people).map_err(refused));
        }
        Command::GroupCallSchedule { conversation_id, schedule_date, title, reply } => {
            let _ = reply.send(group_call::schedule(account, &conversation_id, schedule_date, title).map_err(refused));
        }
        Command::GroupCallStart { conversation_id, reply } => {
            let _ = reply.send(group_call::start(account, &conversation_id).map_err(refused));
        }
        Command::GroupCallSubscribe { conversation_id, subscribed, reply } => {
            let _ = reply.send(group_call::subscribe(account, &conversation_id, subscribed).map_err(refused));
        }
        Command::GroupCallJoinAs { conversation_id, reply } => {
            let _ = reply.send(group_call::join_as_peers(account, &conversation_id).map_err(refused));
        }
        Command::GroupCallJoin { conversation_id, join_as, invite_hash, save_default, reply } => {
            let _ = reply.send(
                group_call::join_group_with(account, &conversation_id, join_as, invite_hash, save_default)
                    .map_err(refused),
            );
        }
        Command::GroupCallSaveDefaultJoinAs { conversation_id, peer_id, reply } => {
            let _ = reply.send(group_call::save_default_join_as(account, &conversation_id, &peer_id).map_err(refused));
        }
        Command::GroupCallCreate { conversation_id, title, rtmp_stream, join, reply } => {
            let _ = reply.send(
                group_call::create(account, &conversation_id, title, rtmp_stream, join).map_err(refused),
            );
        }
        Command::GroupCallEditTitle { conversation_id, title, reply } => {
            let _ = reply.send(group_call::edit_title(account, &conversation_id, &title).map_err(refused));
        }
        Command::GroupCallDiscard { conversation_id, reply } => {
            let _ = reply.send(group_call::discard(account, &conversation_id).map_err(refused));
        }
        Command::GroupCallInvite { conversation_id, users, reply } => {
            let _ = reply.send(group_call::invite(account, &conversation_id, users).map_err(refused));
        }
        Command::GroupCallExportInvite { conversation_id, can_self_unmute, reply } => {
            let _ = reply.send(group_call::export_invite(account, &conversation_id, can_self_unmute).map_err(refused));
        }
        Command::GroupCallSettings { conversation_id, join_muted, reset_invite_hash, reply } => {
            let _ = reply.send(
                group_call::settings(account, &conversation_id, join_muted, reset_invite_hash).map_err(refused),
            );
        }
        Command::GroupCallRaiseHand { conversation_id, raised, reply } => {
            let _ = reply.send(group_call::raise_hand(account, &conversation_id, raised).map_err(refused));
        }
        Command::GroupCallModerate { conversation_id, participant_id, muted, remove, reply } => {
            let _ = reply.send(
                group_call::moderate(account, &conversation_id, &participant_id, muted, remove).map_err(refused),
            );
        }
        Command::GroupCallRecord { conversation_id, start, video, video_portrait, title, reply } => {
            let _ = reply.send(
                group_call::toggle_record(account, &conversation_id, start, video, video_portrait, title)
                    .map_err(refused),
            );
        }
        Command::GroupCallParticipantGain { conversation_id, participant_id, percent, muted } => {
            group_call::queue_participant_gain(account, &conversation_id, &participant_id, percent, muted);
        }
        Command::GroupCallRtmpUrl { conversation_id, revoke, reply } => {
            let _ = reply.send(group_call::rtmp_url(account, &conversation_id, revoke).map_err(refused));
        }
        Command::GroupCallRtmpQuality { conversation_id, quality, reply } => {
            let _ = reply.send(group_call::set_rtmp_quality(account, &conversation_id, quality).map_err(refused));
        }
        Command::ConferenceResolve { slug, reply } => {
            let _ = reply.send(conference::resolve_slug(account, &slug).map_err(refused));
        }
        Command::ConferenceCreate { video, join, reply } => {
            let _ = reply.send(conference::create(account, video, join).map_err(refused));
        }
        Command::ConferenceJoin { slug, call_id, msg_id, video, reply } => {
            let _ = reply.send(conference::join(account, slug, call_id, msg_id, video).map_err(refused));
        }
        Command::ConferenceRemove { people, kick, reply, .. } => {
            let _ = reply.send(conference::remove_participants(account, &people, kick).map_err(refused));
        }
        Command::TelegramCallSignal { conversation_id, data } => {
            call::send_signal(account, &conversation_id, &data);
        }
        Command::TelegramAcceptLoginToken { token, reply } => {
            // The other device's sign-in finishes on its own once this is accepted. The token
            // is used once and never logged.
            let accepted = account.ask(&tl::functions::auth::AcceptLoginToken { token }).map_err(refused);
            // With a two-step password the other device stops at it: say so, or it waits unseen.
            let password = accepted.map(|_| {
                matches!(
                    account.ask(&tl::functions::account::GetPassword {}),
                    Ok(tl::enums::account::Password::Password(password)) if password.has_password
                )
            });
            let _ = reply.send(password);
        }
        Command::TelegramCallSpeaking { speaking, .. } => {
            group_call::on_local_speaking(account, speaking);
        }
        Command::Played { conversation_id, message_id } => played(account, &conversation_id, &message_id),
        Command::SignOut(reply) => {
            // Ends the session on Telegram, so the device list no longer shows it. What the
            // link was down for belongs to this session and not the next.
            held_take(&account.ctx.account.account);
            let _ = account.ask(&tl::functions::auth::LogOut {});
            let _ = reply.send(Ok(()));
        }
        // CONTRACT: the media cache fetches over HTTPS from hosts it trusts and has none for
        // Telegram, whose files come over the session itself; it never asks this adapter for one.
        // What a row shows is fetched here when its conversation is opened (`files`); an original
        // (a full photo, a file, a video) cannot be fetched until the cache hands Telegram's
        // `Fetch`es to the adapter.
        other => other.unsupported(ctx),
    }
}

const RESOLVED_CACHE: usize = 256;

/// A chat named by search. A member is a normal row. Anyone else is a preview, and is not joined.
fn keep_found(account: &Account, peers: &[tl::enums::Peer]) {
    for peer in peers {
        let who = Who::of(peer);
        if matches!(who, Who::User(_)) {
            continue;
        }
        if sync::member(account, who) {
            sync::ensure_row(account, who, None);
        } else {
            sync::ensure_preview_row(account, who);
        }
    }
}

/// Resolves a public Telegram `@username` on click, checking the local directory and
/// in-connection cache before issuing `contacts.resolveUsername`. Never joins a channel.
fn resolve_username(account: &Account, username: &str) -> Result<Option<(String, String)>, Fault> {
    let bare = username.trim().trim_start_matches('@');
    if !(3..=32).contains(&bare.len()) || !bare.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_') {
        return Ok(None);
    }
    let lower = bare.to_ascii_lowercase();
    let who = if let Some(known) = account.dir().find_by_handle(bare) {
        Some(known)
    } else if let Some(cached) = account.live().resolved_usernames.get(&lower).copied() {
        cached
    } else {
        let request = tl::functions::contacts::ResolveUsername { username: bare.to_owned(), referer: None };
        match wire::call(account.wire.as_ref(), &request) {
            Ok(tl::enums::contacts::ResolvedPeer::Peer(found)) => {
                account.learn(&found.users, &found.chats);
                let peer = Who::of(&found.peer);
                let mut live = account.live();
                if live.resolved_usernames.len() >= RESOLVED_CACHE {
                    live.resolved_usernames.clear();
                }
                live.resolved_usernames.insert(lower, Some(peer));
                Some(peer)
            }
            Err(fault) if fault.is("USERNAME_NOT_OCCUPIED") || fault.is("USERNAME_INVALID") => {
                let mut live = account.live();
                if live.resolved_usernames.len() >= RESOLVED_CACHE {
                    live.resolved_usernames.clear();
                }
                live.resolved_usernames.insert(lower, None);
                None
            }
            Err(fault) => return Err(fault),
        }
    };
    let Some(who) = who else {
        return Ok(None);
    };
    let recorded = if matches!(who, Who::User(_)) || sync::member(account, who) {
        sync::ensure_row(account, who, None)
    } else {
        sync::ensure_preview_row(account, who)
    };
    if !recorded {
        return Ok(None);
    }
    Ok(Some((who.text(), account.dir().name(who))))
}

/// A round video message started. Telegram is told the contents were played, the same call
/// the official apps send for a voice or video message. A channel uses the channel form.
fn played(account: &Account, conversation: &str, message: &str) {
    let (Some((who, _)), Ok(id)) = (Who::parse(conversation), message.parse::<i32>()) else {
        return;
    };
    if id <= 0 {
        return;
    }
    let told = match who {
        Who::Channel(_) => match account.input_channel(who) {
            Ok(channel) => account.ask(&tl::functions::channels::ReadMessageContents { channel, id: vec![id] }).map(drop),
            Err(fault) => Err(fault),
        },
        _ => account.ask(&tl::functions::messages::ReadMessageContents { id: vec![id] }).map(drop),
    };
    if let Err(fault) = told {
        tracing::warn!("chatd: Telegram: played: {fault}");
    }
}

fn mark_read(account: &Account, conversation: &str, message: &str) {
    let (Some((who, topic)), Ok(max_id)) = (Who::parse(conversation), message.parse::<i32>()) else {
        return;
    };
    account.here();
    // Told exactly as Telegram's own apps tell it: reading is never withheld (the terms).
    let told = match (who, topic) {
        (who, Some(topic)) => account.input(who).and_then(|peer| {
            account.ask(&tl::functions::messages::ReadDiscussion { peer, msg_id: topic, read_max_id: max_id }).map(drop)
        }),
        (who @ Who::Channel(_), None) => account
            .input_channel(who)
            .and_then(|channel| account.ask(&tl::functions::channels::ReadHistory { channel, max_id }).map(drop)),
        (who, None) => {
            account.input(who).and_then(|peer| account.ask(&tl::functions::messages::ReadHistory { peer, max_id }).map(drop))
        }
    };
    let read = told.is_ok();
    if let Err(fault) = told {
        tracing::warn!("chatd: Telegram: read: {fault}");
    }
    if read && topic.is_none() {
        sync::viewed(account, conversation, who, max_id);
    }
    // Reading does not clear a manual unread mark. Only send `messages.markDialogUnread(false)`
    // when the dialog actually carries a manual unread mark (avoiding an extra RPC on every read).
    if topic.is_none() {
        let needs_clear = match account.live().filed.facts.get(&who) {
            Some(facts) => facts.unread_mark,
            None => account.ctx.known(conversation).ok().flatten().is_some_and(|row| row.unread > 0),
        };
        if needs_clear {
            mark_dialog_unread(account, conversation, false);
        }
    }
    // The comments were read: the badge on the post they hang off goes with them.
    if let (true, who @ Who::Channel(_), Some(root)) = (read, who, topic) {
        if account.dir().get(who).is_some_and(|known| known.broadcast) {
            sync::comment_unread(account, who, root, 0);
        }
    }
}

/// Tells Telegram a voice or round video message's contents were listened to, once per message.
/// Follows the same rule as `mark_read`: reported when playback starts, with no opt-out switch.
fn mark_played(account: &Account, conversation: &str, message: &str) {
    let (Some((who, _topic)), Ok(id)) = (Who::parse(conversation), message.parse::<i32>()) else {
        return;
    };
    let Ok(Some(stored)) = account.ctx.stored_message(conversation, message) else {
        return;
    };
    if stored.outgoing || !stored.media_unread || stored.attachments.iter().any(|a| a.view_once) {
        return;
    }
    let key = (conversation.to_owned(), id);
    {
        let mut live = account.live();
        if live.played_sent.contains(&key) {
            return;
        }
        if live.played_sent.len() >= 512 {
            live.played_sent.pop_front();
        }
        live.played_sent.push_back(key.clone());
    }
    let target = sync::comment_target(account, conversation)
        .ok()
        .flatten()
        .map(|(group, _)| group)
        .unwrap_or(who);
    account.here();
    let told = match target {
        Who::Channel(_) => account
            .input_channel(target)
            .and_then(|channel| account.ask(&tl::functions::channels::ReadMessageContents { channel, id: vec![id] }).map(drop)),
        _ => account.ask(&tl::functions::messages::ReadMessageContents { id: vec![id] }).map(drop),
    };
    match told {
        Ok(()) => live::mark_contents_read(account, conversation, id),
        Err(fault) => {
            account.live().played_sent.retain(|entry| entry != &key);
            tracing::warn!("chatd: Telegram: readMessageContents: {fault}");
        }
    }
}

/// `messages.markDialogUnread`. A topic has no dialog mark of its own; the forum's does.
fn mark_dialog_unread(account: &Account, conversation: &str, unread: bool) {
    let Some((who, None)) = Who::parse(conversation) else {
        return;
    };
    let Ok(peer) = account.input(who) else {
        return;
    };
    account.here();
    let request = tl::functions::messages::MarkDialogUnread {
        unread,
        parent_peer: None,
        peer: tl::enums::InputDialogPeer::Peer(tl::types::InputDialogPeer { peer }),
    };
    if let Err(fault) = account.ask(&request) {
        tracing::warn!("chatd: Telegram: unread mark: {fault}");
    }
    filing::facts_changed(account, who, |facts| {
        facts.read = !unread;
        facts.unread_mark = unread;
    });
}

/// The nonce Telegram dedupes a send by, from the shell's client id.
fn random_id(client_id: &str) -> i64 {
    client_id.parse().unwrap_or_else(|_| {
        client_id.bytes().fold(0xcbf2_9ce4_8422_2325u64, |hash, byte| (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)) as i64
    })
}

/// How a send names what it answers. In a forum a post names its topic the way a reply names
/// its message; General needs none.
fn reply_header(reply: Option<i32>, topic: Option<i32>) -> Option<tl::enums::InputReplyTo> {
    let reply_to = match (reply, topic.filter(|topic| *topic != 1)) {
        (None, None) => None,
        (Some(reply), top) => Some((reply, top)),
        (None, Some(topic)) => Some((topic, None)),
    };
    reply_to.map(|(reply_to_msg_id, top_msg_id)| {
        tl::types::InputReplyToMessage {
            reply_to_msg_id,
            top_msg_id,
            reply_to_peer_id: None,
            quote_text: None,
            quote_entities: None,
            quote_offset: None,
            monoforum_peer_id: None,
            todo_item_id: None,
            poll_option: None,
        }
        .into()
    })
}

/// Remembers which pending message a nonce belongs to, so the echo replaces it.
fn remember_random(account: &Account, random: i64, client_id: &str) {
    let mut live = account.live();
    if live.random.len() >= 64 {
        live.random.pop_front();
    }
    live.random.push_back((random, client_id.to_owned()));
}

fn check_schedule_target(account: &Account, who: Who, opts: Options) -> Result<(), Fault> {
    if opts.schedule == Some(protocol::SCHEDULE_WHEN_ONLINE as i32) {
        match who {
            Who::User(uid) if uid != account.me => {
                let dir = account.dir();
                let known = dir.get(who);
                if known.as_ref().is_some_and(|known| known.bot || !known.seen.is_empty()) {
                    return Err(Fault::Rpc { code: 400, name: "SCHEDULE_STATUS_PRIVATE".to_owned(), value: None });
                }
            }
            _ => {
                return Err(Fault::Rpc { code: 400, name: "SCHEDULE_STATUS_PRIVATE".to_owned(), value: None });
            }
        }
    }
    Ok(())
}

fn send_text(account: &Account, conversation: &str, client_id: &str, text: &str, reply_to: Option<&str>, opts: Options, spans: &[protocol::Span]) -> Result<protocol::Message, Fault> {
    let invalid = || Fault::Rpc { code: 400, name: "PEER_ID_INVALID".to_owned(), value: None };
    let (who, topic) = Who::parse(conversation).ok_or_else(invalid)?;
    check_schedule_target(account, who, opts)?;
    // The comments of a channel post are held in the discussion group behind it: the send
    // names that, under the echo of the post itself, where Telegram's own apps write them.
    let (who, topic) = sync::comment_target(account, conversation)?.map(|(group, echo)| (group, Some(echo))).unwrap_or((who, topic));
    let peer = account.input(who)?;
    let reply = reply_to.and_then(|id| id.parse::<i32>().ok());
    let random = random_id(client_id);
    remember_random(account, random, client_id);
    let (plain, entities) = prepared_with_spans(account, conversation, text, spans);
    let request = tl::functions::messages::SendMessage {
        no_webpage: opts.no_webpage,
        silent: opts.silent,
        background: false,
        clear_draft: true,
        noforwards: false,
        update_stickersets_order: false,
        invert_media: false,
        allow_paid_floodskip: false,
        peer,
        reply_to: reply_header(reply, topic),
        message: plain.clone(),
        random_id: random,
        reply_markup: None,
        entities,
        schedule_date: opts.schedule,
        schedule_repeat_period: None,
        send_as: opts.send_as.and_then(|who| account.input(who).ok()),
        quick_reply_shortcut: None,
        effect: opts.effect,
        allow_paid_stars: opts.allow_paid_stars,
        suggested_post: None,
        rich_message: None,
    };
    crate::sendtime::stage("prepare");
    let answer = account.ask_send(&request)?;
    crate::sendtime::stage("rpc");
    let out = live::answered_scheduled(account, conversation, &plain, opts, &answer)
        .or_else(|| live::sent(account, conversation, who, &plain, reply, &answer))
        .ok_or_else(|| Fault::Net("Telegram accepted the message but did not name it".to_owned()));
    crate::sendtime::stage("reconcile");
    out
}

fn edit(account: &Account, conversation: &str, message: &str, text: &str, spans: &[protocol::Span]) -> Result<(), Fault> {
    let invalid = || Fault::Rpc { code: 400, name: "MESSAGE_ID_INVALID".to_owned(), value: None };
    let ((who, _), id) = (Who::parse(conversation).ok_or_else(invalid)?, message.parse::<i32>().map_err(|_| invalid())?);
    let (plain, mut entities) = content::outgoing(text);
    if entities.is_none() {
        if let Ok(Some(stored)) = account.ctx.stored_message(conversation, message) {
            entities = content::with_stored(&plain, &stored.spans);
        }
    }
    let (plain, entities) = if spans.is_empty() {
        dress(account, conversation, plain, entities)
    } else {
        let dir = account.dir();
        let next = content::apply_mention_spans(&plain, entities.unwrap_or_default(), spans, |uid| {
            dir.get(Who::User(uid)).and_then(|known| known.hash)
        });
        (plain, (!next.is_empty()).then_some(next))
    };
    let request = tl::functions::messages::EditMessage {
        no_webpage: false,
        invert_media: false,
        peer: account.input(who)?,
        id,
        message: Some(plain),
        media: None,
        reply_markup: None,
        entities,
        schedule_date: None,
        schedule_repeat_period: None,
        quick_reply_shortcut_id: None,
        rich_message: None,
    };
    let answer = account.ask(&request)?;
    // Reported before the answer, as the contract asks: nothing was changed locally.
    live::answered(account, &answer);
    Ok(())
}

fn edit_media(
    account: &Arc<Account>,
    conversation: &str,
    message: &str,
    file: &protocol::OutgoingFile,
    text: &str,
    spans: &[protocol::Span],
    invert_media: bool,
) -> Result<(), Fault> {
    let invalid = || Fault::Rpc { code: 400, name: "MESSAGE_ID_INVALID".to_owned(), value: None };
    let ((who, _), id) = (Who::parse(conversation).ok_or_else(invalid)?, message.parse::<i32>().map_err(|_| invalid())?);
    let media = send::upload_single(account, conversation, &format!("edit-{message}"), file).map_err(Fault::Refused)?;
    let (plain, mut entities) = content::outgoing(text);
    if !plain.is_empty() && entities.is_none() {
        if let Ok(Some(stored)) = account.ctx.stored_message(conversation, message) {
            entities = content::with_stored(&plain, &stored.spans);
        }
    }
    let (plain, entities) = if plain.is_empty() {
        (String::new(), None)
    } else if spans.is_empty() {
        dress(account, conversation, plain, entities)
    } else {
        let dir = account.dir();
        let next = content::apply_mention_spans(&plain, entities.unwrap_or_default(), spans, |uid| {
            dir.get(Who::User(uid)).and_then(|known| known.hash)
        });
        (plain, (!next.is_empty()).then_some(next))
    };
    let request = tl::functions::messages::EditMessage {
        no_webpage: false,
        invert_media,
        peer: account.input(who)?,
        id,
        message: Some(plain),
        media: Some(media),
        reply_markup: None,
        entities,
        schedule_date: None,
        schedule_repeat_period: None,
        quick_reply_shortcut_id: None,
        rich_message: None,
    };
    let answer = account.ask(&request)?;
    live::answered(account, &answer);
    Ok(())
}

fn delete(account: &Account, conversation: &str, message: &str, scope: protocol::DeleteScope) -> Result<(), Fault> {
    delete_many(account, conversation, &[message.to_owned()], scope)
}

fn delete_many(account: &Account, conversation: &str, message_ids: &[String], scope: protocol::DeleteScope) -> Result<(), Fault> {
    let invalid = || Fault::Rpc { code: 400, name: "MESSAGE_ID_INVALID".to_owned(), value: None };
    if message_ids.is_empty() {
        return Err(invalid());
    }
    let (who, _) = Who::parse(conversation).ok_or_else(invalid)?;
    let mut parsed: Vec<(String, i32)> = Vec::with_capacity(message_ids.len());
    let mut seen = HashSet::new();
    for raw in message_ids {
        let id = raw.parse::<i32>().map_err(|_| invalid())?;
        if !seen.insert(id) {
            return Err(invalid());
        }
        parsed.push((raw.clone(), id));
    }
    match who {
        Who::Channel(_) => {
            if scope == protocol::DeleteScope::Me {
                return Err(Fault::Rpc {
                    code: 400,
                    name: "CHANNEL_DELETE_FOR_EVERYONE_ONLY".to_owned(),
                    value: None,
                });
            }
            let channel = account.input_channel(who)?;
            for chunk in parsed.chunks(100) {
                let ids: Vec<i32> = chunk.iter().map(|(_, id)| *id).collect();
                account.ask(&tl::functions::channels::DeleteMessages { channel: channel.clone(), id: ids })?;
            }
        }
        _ => {
            let revoke = scope == protocol::DeleteScope::Everyone;
            for chunk in parsed.chunks(100) {
                let ids: Vec<i32> = chunk.iter().map(|(_, id)| *id).collect();
                account.ask(&tl::functions::messages::DeleteMessages { revoke, id: ids })?;
            }
        }
    }
    let noted = match who {
        Who::Channel(_) => Some(who),
        _ => None,
    };
    for (raw, id) in parsed {
        let _ = account.ctx.deleted(conversation, &raw);
        account.forget_placed(noted, id);
    }
    Ok(())
}

fn typing(account: &Account, conversation: &str, activity: protocol::Compose) {
    if activity == protocol::Compose::Cancel {
        deliver_cancel(account, conversation);
        return;
    }
    // Repeated signals for the same activity are paced at TYPING_EVERY (8 s); switching activities
    // (e.g. typing -> recording a voice message) goes out right away.
    deliver(account, conversation, activity_action(activity, 0), Some(activity));
}

/// An upload's progress, 0 to 100. Throttled to once every [`TYPING_EVERY`] (8 s) per
/// conversation/activity and dispatched asynchronously so upload chunks never stall on
/// `messages.SetTyping` RPCs.
pub(super) fn show_upload(account: &Arc<Account>, conversation: &str, activity: protocol::Compose, progress: i32) {
    let Some((who, topic)) = Who::parse(conversation) else {
        return;
    };
    {
        let mut live = account.live();
        if live.typed.get(conversation).is_some_and(|(told, prev)| *prev == activity && told.elapsed() < TYPING_EVERY) {
            return;
        }
        live.typed.retain(|_, (told, _)| told.elapsed() < TYPING_EVERY);
        live.typed.insert(conversation.to_owned(), (Instant::now(), activity));
    }
    let Ok(peer) = account.input(who) else {
        return;
    };
    let action = activity_action(activity, progress);
    let account = account.clone();
    let _ = std::thread::Builder::new()
        .name("telegram-upload-typing".into())
        .spawn(move || {
            let request = tl::functions::messages::SetTyping { peer, top_msg_id: topic, action };
            let _ = wire::call(account.wire.as_ref(), &request);
        });
}

/// The other person should see that a recording or upload was abandoned.
pub(super) fn deliver_cancel(account: &Account, conversation: &str) {
    account.live().typed.remove(conversation);
    deliver(account, conversation, tl::enums::SendMessageAction::SendMessageCancelAction, None);
}

fn deliver(account: &Account, conversation: &str, action: tl::enums::SendMessageAction, pace_as: Option<protocol::Compose>) {
    let Some((who, topic)) = Who::parse(conversation) else {
        return;
    };
    if let Some(activity) = pace_as {
        let mut live = account.live();
        if live.typed.get(conversation).is_some_and(|(told, prev)| *prev == activity && told.elapsed() < TYPING_EVERY) {
            return;
        }
        live.typed.retain(|_, (told, _)| told.elapsed() < TYPING_EVERY);
        live.typed.insert(conversation.to_owned(), (Instant::now(), activity));
    }
    account.here();
    if let Ok(peer) = account.input(who) {
        let request = tl::functions::messages::SetTyping { peer, top_msg_id: topic, action };
        // Not `ask`: a typing signal is not worth waiting out a flood for.
        let _ = wire::call(account.wire.as_ref(), &request);
    }
}

fn activity_action(activity: protocol::Compose, progress: i32) -> tl::enums::SendMessageAction {
    let progress = progress.clamp(0, 100);
    use tl::enums::SendMessageAction::*;
    match activity {
        protocol::Compose::Typing => SendMessageTypingAction,
        protocol::Compose::RecordingVoice => SendMessageRecordAudioAction,
        protocol::Compose::RecordingVideo => SendMessageRecordRoundAction,
        protocol::Compose::UploadingPhoto => SendMessageUploadPhotoAction(tl::types::SendMessageUploadPhotoAction { progress }),
        protocol::Compose::UploadingVideo => SendMessageUploadVideoAction(tl::types::SendMessageUploadVideoAction { progress }),
        protocol::Compose::UploadingAudio => SendMessageUploadAudioAction(tl::types::SendMessageUploadAudioAction { progress }),
        protocol::Compose::UploadingFile => SendMessageUploadDocumentAction(tl::types::SendMessageUploadDocumentAction { progress }),
        protocol::Compose::ChoosingSticker => SendMessageChooseStickerAction,
        protocol::Compose::PlayingGame => SendMessageGamePlayAction,
        protocol::Compose::Speaking => SpeakingInGroupCallAction,
        protocol::Compose::Cancel => SendMessageCancelAction,
    }
}

/// Keeps the cloud draft of this conversation on Telegram: the text as it stands here, or an
/// empty one to clear it on the phone too. Telegram's own apps save a draft as their user
/// types; the same draft arriving back is written nowhere, being what the store already says.
/// Not `ask` for the plain paths: a draft is not worth waiting out a flood for. A comment's
/// thread may have to `ask` where its discussion fell out of the held few — rare, and the
/// row stays read-only until the thread was open, which is what fills the held few.
fn save_draft(account: &Account, conversation: &str, text: &str) {
    let Some((mut who, mut topic)) = Who::parse(conversation) else {
        return;
    };
    // A comments thread's draft is kept where its sends go: in the discussion group behind
    // the post, under the echo of it — not against the channel post itself.
    match sync::comment_target(account, conversation) {
        Ok(Some((group, echo))) => {
            who = group;
            topic = Some(echo);
        }
        Ok(None) => {}
        Err(fault) => {
            tracing::warn!("chatd: Telegram: draft: {fault}");
            return;
        }
    }
    let Ok(peer) = account.input(who) else {
        return;
    };
    let (plain, entities) = prepared(account, conversation, text);
    let request = tl::functions::messages::SaveDraft {
        no_webpage: false,
        invert_media: false,
        // In a forum the draft belongs to the topic it was typed in.
        reply_to: reply_header(None, topic),
        peer,
        message: plain,
        entities,
        media: None,
        effect: None,
        suggested_post: None,
        rich_message: None,
    };
    if let Err(fault) = wire::call(account.wire.as_ref(), &request) {
        tracing::warn!("chatd: Telegram: draft: {fault}");
    }
}

fn person(account: &Account, who: Who, relation: Relation, rank: &str) -> Person {
    let known = {
        let dir = account.dir();
        dir.get(who).cloned().unwrap_or_default()
    };
    let row = peers::shown_person(account.me, who, &known);
    Person {
        key: account.ctx.key(&row.id),
        presence: account.ctx.presence_of(&row.id),
        name: row.name,
        handle: row.handle,
        avatar: row.avatar.map(|id| protocol::MediaFile::new(id, protocol::MediaKind::Avatar)),
        bot: row.bot,
        relation,
        status: row.status,
        link: row.link,
        // The title Telegram gave them in this chat. Status stays the Premium badge.
        title: rank.to_owned(),
        ..Person::new(account.ctx.key(&row.id), "")
    }
}

/// Composer text as Telegram should receive it: markers become entities, a custom emoji
/// the catalog offered (`:alt:`) becomes that emoji's fallback glyph, and `@Display Name`
/// becomes a username or a text mention.
fn prepared(account: &Account, conversation: &str, text: &str) -> (String, Option<Vec<tl::enums::MessageEntity>>) {
    let (plain, entities) = content::outgoing(text);
    dress(account, conversation, plain, entities)
}

fn dress(
    account: &Account,
    conversation: &str,
    plain: String,
    entities: Option<Vec<tl::enums::MessageEntity>>,
) -> (String, Option<Vec<tl::enums::MessageEntity>>) {
    let (plain, entities) = if plain.contains(':') {
        let labels: Vec<content::EmojiLabel> = account.live().emoji_labels.iter().cloned().collect();
        if labels.is_empty() {
            (plain, entities)
        } else {
            let allow = custom_allowed(account, conversation);
            let (plain, entities) = content::apply_emoji(&plain, entities.unwrap_or_default(), &labels, allow);
            (plain, (!entities.is_empty()).then_some(entities))
        }
    } else {
        (plain, entities)
    };
    named(account, plain, entities)
}

fn prepared_with_spans(
    account: &Account,
    conversation: &str,
    text: &str,
    spans: &[protocol::Span],
) -> (String, Option<Vec<tl::enums::MessageEntity>>) {
    if spans.is_empty() {
        return prepared(account, conversation, text);
    }
    let (plain, entities) = content::outgoing(text);
    let dir = account.dir();
    let next = content::apply_mention_spans(&plain, entities.unwrap_or_default(), spans, |uid| {
        dir.get(Who::User(uid)).and_then(|known| known.hash)
    });
    (plain, (!next.is_empty()).then_some(next))
}

/// Premium may send a custom emoji in any chat. Anyone may send one in Saved Messages.
/// Everywhere else only the fallback glyph goes out.
fn custom_allowed(account: &Account, conversation: &str) -> bool {
    if account.dir().get(Who::User(account.me)).is_some_and(|known| known.premium) {
        return true;
    }
    matches!(Who::parse(conversation), Some((Who::User(id), _)) if id == account.me)
}

fn named(account: &Account, plain: String, entities: Option<Vec<tl::enums::MessageEntity>>) -> (String, Option<Vec<tl::enums::MessageEntity>>) {
    if !plain.contains('@') {
        return (plain, entities);
    }
    let people = mention_people(account);
    if people.is_empty() {
        return (plain, entities);
    }
    let (plain, entities) = content::apply_mentions(&plain, entities.unwrap_or_default(), &people);
    (plain, (!entities.is_empty()).then_some(entities))
}

/// People a typed `@Full Name` can notify. The same name twice is skipped: a send cannot know which.
fn mention_people(account: &Account) -> Vec<content::MentionTarget> {
    let dir = account.dir();
    let mut people = Vec::new();
    for (id, known) in dir.users() {
        if id == account.me || known.deleted {
            continue;
        }
        let Some(access_hash) = known.hash else {
            continue;
        };
        let name = known.name.trim();
        if name.is_empty() || name == "Unknown" || name == "Deleted Account" {
            continue;
        }
        let first = name.split_once(' ').map(|(first, _)| first).unwrap_or(name);
        if first.is_empty() {
            continue;
        }
        people.push(content::MentionTarget {
            name: name.to_owned(),
            first: first.to_owned(),
            handle: known.handle.clone(),
            user_id: id,
            access_hash,
        });
    }
    let names: Vec<String> = people.iter().map(|person| person.name.clone()).collect();
    people.retain(|person| names.iter().filter(|name| *name == &person.name).count() == 1);
    people
}

/// The lab's telegram-markers driver. A build without this returns to the server below and stays up.
pub fn prove_telegram_markers() -> Result<(), String> {
    let text = "né 🇵🇹 🦀 code";
    let entities = vec![
        tl::types::MessageEntityBold { offset: 0, length: 2 }.into(),
        tl::types::MessageEntityItalic { offset: 3, length: 4 }.into(),
        tl::types::MessageEntityTextUrl { offset: 8, length: 2, url: "https://crab.example".into() }.into(),
    ];
    let once = content::spans(text, &entities);
    let twice = content::spans(text, &content::entities_of(text, &once));
    if twice != once {
        return Err("styled ranges did not survive a trip through Telegram entities".into());
    }
    let (plain, styled) = content::from_markers("**hi** _there_");
    if plain != "hi there" {
        return Err(format!("markers were left in the text: {plain}"));
    }
    let bold = styled.iter().any(|span| matches!(span.style, protocol::Style::Bold) && span.start == 0 && span.end == 2);
    let italic = styled.iter().any(|span| matches!(span.style, protocol::Style::Italic) && span.start == 3 && span.end == 8);
    if !bold || !italic {
        return Err("bold and italic did not land on the words".into());
    }
    let kept = content::with_stored(&plain, &styled).ok_or("an edit with no markers dropped the bold")?;
    let still = content::spans(&plain, &kept);
    if !still.iter().any(|span| matches!(span.style, protocol::Style::Bold) && span.start == 0 && span.end == 2) {
        return Err("the bold run was not kept on edit".into());
    }
    Ok(())
}

/// The lab's reaction-reactors driver, Telegram's half. The list sent with the message names
/// each reactor where Telegram shows it; a hidden list (`can_see_list` unset) leaves the chip
/// a number.
pub fn prove_telegram_reactors() -> Result<(), String> {
    let emoji = |emoticon: &str| tl::enums::Reaction::Emoji(tl::types::ReactionEmoji { emoticon: emoticon.to_owned() }.into());
    let reacted = |user: i64, emoticon: &str| tl::types::MessagePeerReaction {
        big: false,
        unread: false,
        my: false,
        peer_id: tl::enums::Peer::User(tl::types::PeerUser { user_id: user }),
        date: 0,
        reaction: emoji(emoticon),
    };
    let results = |count: i32, emoticon: &str| tl::enums::ReactionCount::Count(tl::types::ReactionCount {
        chosen_order: None,
        reaction: emoji(emoticon),
        count,
    });
    let mut shown = tl::types::MessageReactions {
        min: false,
        can_see_list: true,
        reactions_as_tags: false,
        results: vec![results(2, "👍")],
        recent_reactions: Some(vec![reacted(42, "👍").into(), reacted(43, "👍").into()]),
        top_reactors: None,
    };
    let read = content::reactions_of(&shown.clone().into());
    if read.first().map(|one| one.who.as_slice()) != Some(&["u42".to_owned(), "u43".to_owned()][..]) {
        return Err(format!("the reactors the message carried were dropped: {:?}", read.first().map(|one| &one.who)));
    }
    shown.can_see_list = false;
    if content::reactions_of(&shown.into()).iter().any(|one| !one.who.is_empty()) {
        return Err("a list Telegram hides was shown anyway".into());
    }
    Ok(())
}

/// The lab's telegram-custom-emoji driver. A build without this stays up and the driver fails.
pub fn prove_telegram_custom_emoji() -> Result<(), String> {
    let labels = vec![content::EmojiLabel {
        label: ":\u{2B50}:".to_owned(),
        document_id: 6_402,
        fallback: "\u{2B50}".to_owned(),
        ambiguous: false,
    }];
    let (plain, entities) = content::outgoing("**go** :\u{2B50}:");
    let (plain, entities) = content::apply_emoji(&plain, entities.unwrap_or_default(), &labels, true);
    if plain != "go \u{2B50}" {
        return Err(format!("the fallback did not replace the label: {plain}"));
    }
    let bold = entities.iter().any(|entity| matches!(entity, tl::enums::MessageEntity::Bold(bold) if bold.offset == 0 && bold.length == 2));
    let emoji = entities.iter().any(|entity| {
        matches!(entity, tl::enums::MessageEntity::CustomEmoji(emoji) if emoji.document_id == 6_402 && emoji.offset == 3 && emoji.length == 1)
    });
    if !bold || !emoji {
        return Err("the custom emoji was not named on the send".into());
    }
    let (plain, entities) = content::apply_emoji("go :\u{2B50}:", Vec::new(), &labels, false);
    if plain != "go \u{2B50}" {
        return Err(format!("a chat without Premium did not keep the fallback: {plain}"));
    }
    if entities.iter().any(|entity| matches!(entity, tl::enums::MessageEntity::CustomEmoji(_))) {
        return Err("a chat without Premium kept the custom emoji".into());
    }
    Ok(())
}

/// The lab's telegram-service-lines driver. A build without this stays up and the driver fails.
pub fn prove_telegram_service_lines() -> Result<(), String> {
    content::prove_service_lines()
}

/// The lab's telegram-edited driver. A build without this stays up and the driver fails.
pub fn prove_telegram_edited() -> Result<(), String> {
    content::prove_edited()
}

/// The lab's telegram-premium driver. A build without this stays up and the driver fails.
pub fn prove_telegram_premium() -> Result<(), String> {
    premium::prove()
}

/// The lab's telegram-accounts driver. A build without this stays up and the driver fails.
pub fn prove_telegram_accounts() -> Result<(), String> {
    let mira = r#"{"user":7001,"name":"Mira Kessler","home":2,"dcs":[]}"#;
    let lea = r#"{"user":7101,"name":"Lea Hart","home":2,"dcs":[]}"#;
    let both = format!("[{mira},{lea}]");
    let signed = accounts(&both)?;
    if signed.len() != 2 || signed[0].account == signed[1].account {
        return Err(format!("two accounts were not keyed apart: {}", signed.len()));
    }
    let left = without(&both, &signed[1].account).ok_or("removing one dropped the session")?;
    let still = accounts(&left)?;
    if still.len() != 1 || still[0].account != signed[0].account {
        return Err("the account that stayed was not the first".into());
    }
    let again = combine(mira, lea)?;
    if accounts(&again)?.len() != 2 {
        return Err("a second sign-in replaced the first".into());
    }
    if accounts(&combine(&again, lea)?)?.len() != 2 {
        return Err("signing in again duplicated an account".into());
    }
    if accounts(mira)?.len() != 1 {
        return Err("an older session was not one account".into());
    }
    Ok(())
}

/// The lab's telegram-invoices driver. A build without this stays up and the driver fails.
pub fn prove_telegram_invoices() -> Result<(), String> {
    content::prove_invoices()
}

/// The lab's telegram-giveaways driver. A build without this stays up and the driver fails.
pub fn prove_telegram_giveaways() -> Result<(), String> {
    content::prove_giveaways()
}

/// The lab's telegram-games driver. A build without this stays up and the driver fails.
pub fn prove_telegram_games() -> Result<(), String> {
    content::prove_games()
}

/// The lab's telegram-webapps driver. A build without this stays up and the driver fails.
pub fn prove_telegram_webapps() -> Result<(), String> {
    content::prove_webapps()
}

pub fn prove_telegram_round() -> Result<(), String> {
    protocol::prove_round_video()
}

pub fn prove_telegram_round_record() -> Result<(), String> {
    protocol::prove_round_record()
}

/// The lab's telegram-location driver. A build without this stays up and the driver fails.
pub fn prove_telegram_location() -> Result<(), String> {
    content::prove_location()?;
    match send::pasted_place("37.7749, -122.4194") {
        Some(send::PastedPlace::Point { lat, long }) if (lat - 37.7749).abs() < 1e-6 && (long + 122.4194).abs() < 1e-6 => {}
        _ => return Err("pasted coordinates are not a location".into()),
    }
    let venue = send::pasted_place("venue: Ferry Building | 1 The Embarcadero | 37.7955, -122.3937").ok_or("a venue line is not a venue")?;
    match send::pasted_media(&venue) {
        tl::enums::InputMedia::Venue(media) if media.title == "Ferry Building" && media.address == "1 The Embarcadero" => {}
        _ => return Err("a venue line is not sent as a venue".into()),
    }
    if send::pasted_place("see you at 37.7749, -122.4194").is_some() {
        return Err("words around coordinates were sent as a place".into());
    }
    Ok(())
}

/// The lab's telegram-polls driver. A build without this stays up and the driver fails.
pub fn prove_telegram_polls() -> Result<(), String> {
    content::prove_polls()
}

/// The lab's telegram-profile driver. A build without this stays up and the driver fails.
pub fn prove_telegram_profile() -> Result<(), String> {
    let recently = tl::enums::UserStatus::Recently(tl::types::UserStatusRecently { by_me: false });
    let week = tl::enums::UserStatus::LastWeek(tl::types::UserStatusLastWeek { by_me: false });
    let month = tl::enums::UserStatus::LastMonth(tl::types::UserStatusLastMonth { by_me: false });
    let empty = tl::enums::UserStatus::Empty;
    if peers::rough_seen(Some(&recently)) != "last seen recently" {
        return Err("recently did not read as last seen recently".into());
    }
    if peers::rough_seen(Some(&week)) != "last seen within a week" || peers::rough_seen(Some(&month)) != "last seen within a month" {
        return Err("a week or a month was not named".into());
    }
    if !peers::rough_seen(Some(&empty)).is_empty() || presence(Some(&recently)) != Presence::Unknown {
        return Err("a hidden or empty last seen was treated as offline".into());
    }
    if !peers::row_status(true, true, "last seen recently").is_empty() {
        return Err("our own row carried a last seen".into());
    }
    if info::birthday_line(14, 3, None).as_deref() != Some("14 March") || info::birthday_line(14, 3, Some(1990)).as_deref() != Some("14 March 1990") {
        return Err("a birthday was not named".into());
    }
    Ok(())
}

/// The lab's telegram-inline-bots driver. A build without this stays up and the driver fails.
pub fn prove_telegram_inline_bots() -> Result<(), String> {
    content::prove_inline_bots()?;
    match catalog::bot_query("@wiki rust") {
        Some(("wiki", "rust")) => {}
        other => return Err(format!("@wiki rust was not that bot's query, got {other:?}")),
    }
    if catalog::bot_query("hike").is_some() {
        return Err("a GIF search was treated as a bot".into());
    }
    Ok(())
}

/// The lab's telegram-live-location driver. A build without this stays up and the driver fails.
pub fn prove_telegram_live_location() -> Result<(), String> {
    content::prove_live_location()
}

/// The lab's telegram-mark-unread driver. A build without this stays up and the driver fails.
pub fn prove_telegram_mark_unread() -> Result<(), String> {
    if sync::unread_of(0, true) != 1 || sync::unread_of(4, true) != 4 {
        return Err("a manual unread mark does not leave a badge of at least one".into());
    }
    if sync::unread_of(0, false) != 0 || sync::unread_of(3, false) != 3 {
        return Err("clearing the mark did not keep the dialog's own unread count".into());
    }
    Ok(())
}

/// `TINYCLIENT_PROVE=telegram-unread-jumps`. A mention jump marks that message. A reaction
/// jump names the one just opened until the last, which clears the chat.
pub fn prove_telegram_unread_jumps() -> Result<(), String> {
    if protocol::jump_mark_ids(protocol::UnreadItemKind::Mentions, "21", true) != ["21"] {
        return Err("a mention jump marks that message".into());
    }
    if protocol::jump_mark_ids(protocol::UnreadItemKind::Reactions, "24", false) != ["24"] {
        return Err("a reaction jump names the one just opened".into());
    }
    if !protocol::jump_mark_ids(protocol::UnreadItemKind::Reactions, "25", true).is_empty() {
        return Err("the last reaction jump clears the chat".into());
    }
    if protocol::badge_after_jump(3, 1) != 2 || protocol::badge_after_jump(3, 0) != 0 {
        return Err("the badge drops by what was just read, and a clear ends it".into());
    }
    Ok(())
}

/// The lab's telegram-member-sections driver. A build without this stays up and the driver fails.
pub fn prove_telegram_member_sections() -> Result<(), String> {
    members::prove()
}

/// The lab's telegram-quote driver. A build without this stays up and the driver fails.
pub fn prove_telegram_quote() -> Result<(), String> {
    content::prove_quote()
}

/// The lab's telegram-album driver. A build without this stays up and the driver fails.
pub fn prove_telegram_album() -> Result<(), String> {
    content::prove_album()
}

/// The lab's telegram-stickers driver. A build without this stays up and the driver fails.
pub fn prove_telegram_stickers() -> Result<(), String> {
    content::prove_stickers()
}

/// The lab's telegram-mute-until driver. A build without this stays up and the driver fails.
pub fn prove_telegram_mute_until() -> Result<(), String> {
    if !filing::mute_holds(i32::MAX) {
        return Err("a mute until it is turned off does not stay muted".into());
    }
    if filing::mute_holds(1) {
        return Err("a mute that already ended still silences the chat".into());
    }
    let soon = (crate::hub::now() + 3_600).clamp(0, i64::from(i32::MAX)) as i32;
    if !filing::mute_holds(soon) {
        return Err("a mute until a later time is not muted".into());
    }
    Ok(())
}

/// The lab's telegram-mention-name driver. A build without this stays up and the driver fails.
pub fn prove_telegram_mention_name() -> Result<(), String> {
    let nameless = content::MentionTarget {
        name: "Ada Stone".to_owned(),
        first: "Ada".to_owned(),
        handle: String::new(),
        user_id: 7_003,
        access_hash: 7,
    };
    let named = content::MentionTarget {
        name: "Bea Moss".to_owned(),
        first: "Bea".to_owned(),
        handle: "bea_m".to_owned(),
        user_id: 7_002,
        access_hash: 8,
    };
    let (plain, entities) = content::apply_mentions("see @Ada Stone", Vec::new(), std::slice::from_ref(&nameless));
    if plain != "see Ada" {
        return Err(format!("a person with no username was not reduced to their first name: {plain}"));
    }
    let told = entities.iter().any(|entity| {
        matches!(entity, tl::enums::MessageEntity::InputMessageEntityMentionName(mention)
            if mention.offset == 4 && mention.length == 3 && matches!(&mention.user_id, tl::enums::InputUser::User(user) if user.user_id == 7_003))
    });
    if !told {
        return Err("the text mention was not named on the send".into());
    }
    let (plain, entities) = content::apply_mentions("see @Ada Stone and @Bea Moss", Vec::new(), &[nameless, named]);
    if plain != "see Ada and @bea_m" {
        return Err(format!("a username was not written as the handle: {plain}"));
    }
    if entities.iter().filter(|entity| matches!(entity, tl::enums::MessageEntity::InputMessageEntityMentionName(_))).count() != 1 {
        return Err("a person with a username was also given a text mention".into());
    }
    Ok(())
}

/// The lab's telegram-secret-chat driver. A build without this stays up and the driver fails.
pub fn prove_telegram_secret_chat() -> Result<(), String> {
    secret::prove()
}

/// The lab's telegram-large-files driver. A build without this stays up and the driver fails.
pub fn prove_telegram_large_files() -> Result<(), String> {
    files::prove_large_files()
}

/// The lab's telegram-link-preview driver. A build without this stays up and the driver fails.
pub fn prove_telegram_link_preview() -> Result<(), String> {
    content::prove_link_preview()
}

/// The lab's telegram-typing-activity driver. A build without this stays up and the driver fails.
pub fn prove_telegram_typing_activity() -> Result<(), String> {
    use tl::enums::SendMessageAction::*;
    if live::noted(&SendMessageRecordAudioAction) != Some(protocol::Compose::RecordingVoice) {
        return Err("a voice recording was read as typing".into());
    }
    if live::noted(&SendMessageCancelAction).is_some() {
        return Err("a cancelled action was still shown".into());
    }
    let photo = SendMessageUploadPhotoAction(tl::types::SendMessageUploadPhotoAction { progress: 40 });
    if live::noted(&photo) != Some(protocol::Compose::UploadingPhoto) {
        return Err("sending a photo was read as typing".into());
    }
    if live::noted(&SendMessageChooseStickerAction) != Some(protocol::Compose::ChoosingSticker) {
        return Err("choosing a sticker was read as typing".into());
    }
    if live::noted(&SendMessageRecordRoundAction) != Some(protocol::Compose::RecordingVideo) {
        return Err("recording a round video was read as typing".into());
    }
    if live::noted(&SpeakingInGroupCallAction) != Some(protocol::Compose::Speaking) {
        return Err("speaking in a call was read as typing".into());
    }
    if live::action_word(&activity_action(protocol::Compose::RecordingVoice, 0)) != "record-audio" {
        return Err("recording a voice note was not told as a recording".into());
    }
    if live::action_word(&activity_action(protocol::Compose::RecordingVideo, 0)) != "record-video" {
        return Err("recording a video note was not told as a recording".into());
    }
    if live::action_word(&activity_action(protocol::Compose::Cancel, 0)) != "cancel" {
        return Err("cancelling a recording was not told as cancel".into());
    }
    Ok(())
}

/// The lab's telegram-dice driver. A build without this stays up and the driver fails.
pub fn prove_telegram_dice() -> Result<(), String> {
    content::prove_dice_roll()?;
    if send::dice_emoticon("\u{1F3B2}") != Some("\u{1F3B2}") {
        return Err("a lone dice emoji is sent as a roll".into());
    }
    if send::dice_emoticon("\u{1F3B2} please").is_some() {
        return Err("words around a dice emoji stay ordinary text".into());
    }
    Ok(())
}

/// Whether `Block` blocks or, when they are already blocked, unblocks, and the relation that leaves.
fn block_choice(already: bool, contact: bool) -> (bool, Relation) {
    if already {
        (true, if contact { Relation::Contact } else { Relation::None })
    } else {
        (false, Relation::Blocked)
    }
}

fn split_name(name: &str) -> (String, String) {
    match name.split_once(' ') {
        Some((first, last)) => (first.to_owned(), last.to_owned()),
        None => (name.to_owned(), String::new()),
    }
}

fn learn_updates(account: &Account, answer: &tl::enums::Updates) {
    match answer {
        tl::enums::Updates::Updates(updates) => account.learn(&updates.users, &updates.chats),
        tl::enums::Updates::Combined(updates) => account.learn(&updates.users, &updates.chats),
        _ => {}
    }
}

fn relate(account: &Account, person_id: &str, action: RelateAction) -> Result<(), Fault> {
    let invalid = || Fault::Rpc { code: 400, name: "USER_ID_INVALID".to_owned(), value: None };
    let (who @ Who::User(user_id), None) = Who::parse(person_id).ok_or_else(invalid)? else {
        return Err(invalid());
    };
    match action {
        RelateAction::Block => {
            let peer = account.input(who)?;
            let contact = account.dir().get(who).is_some_and(|known| known.contact);
            let (unblock, relation) = block_choice(account.user_blocked(user_id), contact);
            if unblock {
                account.ask(&tl::functions::contacts::Unblock { my_stories_from: false, id: peer })?;
            } else {
                account.ask(&tl::functions::contacts::Block { my_stories_from: false, id: peer })?;
            }
            account.set_user_blocked(user_id, !unblock);
            let _ = account.ctx.relation(person_id, relation);
        }
        RelateAction::Add => {
            let id = account.dir().input_user(who).ok_or_else(invalid)?;
            let known = account.dir().get(who).cloned().unwrap_or_default();
            let (first_name, last_name) = split_name(&known.name);
            let answer = account.ask(&tl::functions::contacts::AddContact {
                add_phone_privacy_exception: false,
                id,
                first_name,
                last_name,
                phone: String::new(),
                note: None,
            })?;
            learn_updates(account, &answer);
            let _ = account.ctx.relation(person_id, Relation::Contact);
        }
        RelateAction::Remove => {
            let id = account.dir().input_user(who).ok_or_else(invalid)?;
            let answer = account.ask(&tl::functions::contacts::DeleteContacts { id: vec![id] })?;
            learn_updates(account, &answer);
            if !account.user_blocked(user_id) {
                let _ = account.ctx.relation(person_id, Relation::None);
            }
        }
        RelateAction::Unblock => {
            let peer = account.input(who)?;
            let contact = account.dir().get(who).is_some_and(|known| known.contact);
            account.ask(&tl::functions::contacts::Unblock { my_stories_from: false, id: peer })?;
            account.set_user_blocked(user_id, false);
            let _ = account.ctx.relation(person_id, if contact { Relation::Contact } else { Relation::None });
        }
        RelateAction::Accept | RelateAction::Ignore | RelateAction::Cancel | RelateAction::IgnoreUser | RelateAction::UnignoreUser => {}
    }
    Ok(())
}

/// The lab's telegram-block-contact driver. A build without this returns to the server below and stays up.
pub fn prove_telegram_block_contact() -> Result<(), String> {
    let (unblock, relation) = block_choice(false, true);
    if unblock || relation != Relation::Blocked {
        return Err("block did not mark the person blocked".into());
    }
    let (unblock, relation) = block_choice(true, true);
    if !unblock || relation != Relation::Contact {
        return Err("blocking someone already blocked did not unblock a contact".into());
    }
    let (unblock, relation) = block_choice(true, false);
    if !unblock || relation != Relation::None {
        return Err("unblocking a stranger did not clear the block".into());
    }
    let (first, last) = split_name("Wren Halloran");
    if first != "Wren" || last != "Halloran" {
        return Err(format!("contact name split left {first} {last}"));
    }
    if !split_name("Wren").1.is_empty() {
        return Err("a one-word name invented a last name".into());
    }
    Ok(())
}

/// The lab's telegram-checklist driver. A build without this stays up and the driver fails.
pub fn prove_telegram_checklist() -> Result<(), String> {
    content::prove_checklist()
}

/// Formats Telegram's `phone.setCallRating` comment from selected issue tags and optional note.
/// Reason chips apply only below five stars; five-star ratings send the trimmed note alone.
pub(super) fn format_call_rating_comment(rating: u8, reasons: &[String], comment: &str) -> String {
    let mut tags = Vec::new();
    if rating < 5 {
        for raw in reasons {
            let slug: String = raw
                .trim()
                .to_ascii_lowercase()
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
                .collect();
            let slug = slug.trim_matches('_');
            if !slug.is_empty() {
                let tag = format!("#{slug}");
                if !tags.contains(&tag) {
                    tags.push(tag);
                }
            }
        }
    }
    let note = comment.trim();
    match (tags.is_empty(), note.is_empty()) {
        (true, true) => String::new(),
        (true, false) => note.to_owned(),
        (false, true) => tags.join(" "),
        (false, false) => format!("{}\n{note}", tags.join(" ")),
    }
}

/// Sends `phone.setCallRating` for a call seen on this connection.
fn rate_call(
    account: &Account,
    call_id: &str,
    rating: u8,
    reasons: &[String],
    comment: &str,
    user_initiative: bool,
) -> Result<(), Fault> {
    if !(1..=5).contains(&rating) {
        return Err(Fault::Refused("Choose a rating between one and five stars.".to_owned()));
    }
    let id: i64 = call_id
        .trim()
        .parse()
        .map_err(|_| Fault::Refused("That call couldn't be identified.".to_owned()))?;
    let access_hash = account
        .live()
        .phone_calls
        .iter()
        .rev()
        .find_map(|(known_id, hash, _)| (*known_id == id).then_some(*hash))
        .ok_or_else(|| Fault::Refused("Telegram only accepts ratings for calls from this session.".to_owned()))?;
    let comment = format_call_rating_comment(rating, reasons, comment);
    let answer = account.ask(&tl::functions::phone::SetCallRating {
        user_initiative,
        peer: tl::types::InputPhoneCall { id, access_hash }.into(),
        rating: i32::from(rating),
        comment,
    })?;
    live::answered(account, &answer);
    Ok(())
}

#[cfg(test)]
mod call_rating_tests {
    use super::format_call_rating_comment;

    #[test]
    fn rating_comment_formats_reason_tags_only_below_five_stars() {
        let reasons = vec!["Echo".into(), "Distorted speech".into(), "echo".into()];
        assert_eq!(format_call_rating_comment(3, &reasons, "  kept dropping  "), "#echo #distorted_speech\nkept dropping");
        assert_eq!(format_call_rating_comment(2, &reasons, "   "), "#echo #distorted_speech");
        assert_eq!(format_call_rating_comment(5, &reasons, "  Crystal clear  "), "Crystal clear");
        assert_eq!(format_call_rating_comment(5, &reasons, ""), "");
    }

    #[test]
    fn previews_do_not_stall_send() {
        use super::*;
        use std::sync::atomic::{AtomicBool, Ordering};

        struct SlowPreviewWire {
            preview_entered: Arc<AtomicBool>,
        }
        impl Wire for SlowPreviewWire {
            fn invoke(&self, _dc: Option<i32>, body: Vec<u8>) -> Result<Vec<u8>, Fault> {
                use tl::Identifiable;
                let ctor = body.get(..4).and_then(|s| <[u8; 4]>::try_from(s).ok()).map(u32::from_le_bytes);
                if ctor == Some(tl::functions::messages::GetHistory::CONSTRUCTOR_ID) {
                    self.preview_entered.store(true, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_secs(2));
                    let empty: tl::enums::messages::Messages = tl::types::messages::Messages {
                        messages: Vec::new(),
                        topics: Vec::new(),
                        chats: Vec::new(),
                        users: Vec::new(),
                    }
                    .into();
                    return Ok(tl::Serializable::to_bytes(&empty));
                }
                if ctor == Some(tl::functions::messages::SendMessage::CONSTRUCTOR_ID) {
                    let sent: tl::enums::Updates = tl::types::UpdateShortSentMessage {
                        out: true,
                        id: 77,
                        pts: 1,
                        pts_count: 1,
                        date: 1_700_000_000,
                        media: None,
                        entities: None,
                        ttl_period: None,
                    }
                    .into();
                    return Ok(tl::Serializable::to_bytes(&sent));
                }
                Err(Fault::Net("unexpected rpc".into()))
            }
            fn events(&self) -> Option<Receiver<Event>> { None }
            fn home(&self) -> i32 { 2 }
            fn set_home(&self, _dc: i32) {}
            fn signed_in(&self, _user: &tl::types::User) {}
            fn session(&self, _user: i64, _name: &str) -> String { String::new() }
            fn unsaved(&self) -> bool { false }
            fn close(&self) {}
        }

        let db = std::env::temp_dir().join(format!("tinyclient-tg-previews-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&db);
        let store = crate::store::Store::open(&db).unwrap();
        let hub = Arc::new(crate::hub::Hub::new(store));
        let account_key = protocol::AccountKey { network: protocol::Network::Telegram, account: "100".into() };
        let (adapter, ctx, rx) = crate::adapters::local(account_key, hub);
        let tx = ctx.commands.clone();
        let row = crate::store::ConversationRow::new("u200", protocol::ConversationKind::Direct, "Alice");
        ctx.conversation(&row).unwrap();

        let preview_entered = Arc::new(AtomicBool::new(false));
        let account = Arc::new(Account {
            files: files::Files::start(&ctx),
            ctx: ctx.clone(),
            wire: Box::new(SlowPreviewWire { preview_entered: preview_entered.clone() }),
            me: 100,
            name: "Me".into(),
            dir: Mutex::new(Directory::new(100)),
            live: Mutex::default(),
            pending: Arc::default(),
            dialog_pages: Mutex::default(),
        });
        // Teach the directory about peer u200 so `account.input(Who::User(200))` succeeds.
        let user: tl::enums::User = tl::types::User {
            is_self: false,
            contact: true,
            mutual_contact: true,
            deleted: false,
            bot: false,
            bot_chat_history: false,
            bot_nochats: false,
            verified: false,
            restricted: false,
            min: false,
            bot_inline_geo: false,
            support: false,
            scam: false,
            apply_min_photo: false,
            fake: false,
            bot_attach_menu: false,
            premium: false,
            attach_menu_enabled: false,
            bot_can_edit: false,
            close_friend: false,
            stories_hidden: false,
            stories_unavailable: false,
            contact_require_premium: false,
            bot_business: false,
            bot_has_main_app: false,
            bot_forum_view: false,
            bot_forum_can_manage_topics: false,
            bot_can_manage_bots: false,
            bot_guard: false,
            bot_guestchat: false,
            id: 200,
            access_hash: Some(12345),
            first_name: Some("Alice".into()),
            last_name: None,
            username: None,
            phone: None,
            photo: None,
            status: None,
            bot_info_version: None,
            restriction_reason: None,
            bot_inline_placeholder: None,
            lang_code: None,
            emoji_status: None,
            usernames: None,
            stories_max_id: None,
            color: None,
            profile_color: None,
            bot_active_users: None,
            bot_verification_icon: None,
            send_paid_messages_stars: None,
        }
        .into();
        account.learn(&[user], &[]);

        // Mirror `start()` routing: Previews -> preview worker, Send -> send worker.
        let (send_tx, send_rx) = std::sync::mpsc::channel::<Command>();
        let (preview_tx, preview_rx) = std::sync::mpsc::channel::<Vec<String>>();
        let (sent_tx, sent_rx) = std::sync::mpsc::channel::<Result<protocol::Message, Fault>>();

        let send_acct = account.clone();
        let send_worker = std::thread::spawn(move || {
            while let Ok(Command::Send { conversation_id, client_id, text, reply_to }) = send_rx.recv() {
                let res = send_text(&send_acct, &conversation_id, &client_id, &text, reply_to.as_deref(), Options::default(), &[]);
                let _ = sent_tx.send(res);
            }
        });
        let prev_acct = account.clone();
        let prev_worker = std::thread::spawn(move || {
            while let Ok(ids) = preview_rx.recv() {
                sync::previews(&prev_acct, &ids);
            }
        });
        let router = std::thread::spawn(move || {
            while let Ok(cmd) = rx.recv() {
                match cmd {
                    cmd @ Command::Send { .. } => { let _ = send_tx.send(cmd); }
                    Command::Previews(ids) => { let _ = preview_tx.send(ids); }
                    Command::Stop => break,
                    _ => {}
                }
            }
        });

        tx.send(Command::Previews(vec!["u200".into(), "u200".into()])).unwrap();
        let wait_preview = Instant::now();
        while !preview_entered.load(Ordering::SeqCst) && wait_preview.elapsed() < Duration::from_secs(2) {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(preview_entered.load(Ordering::SeqCst), "preview worker should be mid-fetch");

        let began = Instant::now();
        tx.send(Command::Send {
            conversation_id: "u200".into(),
            client_id: "tg-fast-1".into(),
            text: "hi".into(),
            reply_to: None,
        })
        .unwrap();
        let msg = sent_rx.recv_timeout(Duration::from_millis(500)).expect("Send must not stall behind Previews").unwrap();
        assert_eq!(msg.id, "77");
        assert!(began.elapsed() < Duration::from_millis(500), "Send waited {:?}", began.elapsed());

        drop(adapter);
        let _ = tx.send(Command::Stop);
        let _ = router.join();
        let _ = send_worker.join();
        let _ = prev_worker.join();
    }
}
