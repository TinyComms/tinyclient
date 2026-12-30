//! The composer: the draft, sending it, editing and replying, the typing row above it, and what
//! replaces it when nothing can be sent. One `Composer` per place a message is written: the
//! conversation, the thread pane, and a conversation window when that window owns the draft.
//!
//! The card holds only what the account can do (`controls`): attach, the field, GIF, emoji and
//! send. Files come in by ⌘U, by pasting a screenshot or Finder files, or by a drop anywhere on
//! the conversation, and wait as chips (`attach`, `tray`) until Return; pasted pixels become a
//! file in `outbox/`. The one picker (`picker`) is shared with reactions.
//!
//! For the other views, all on `Shell`:
//! - `composer(open, link, cx)` is the whole dock: the 20 pt typing row, the card, and the line
//!   under it. Nothing else needs to reserve the typing slot. `thread_composer(key, title, rights, link, cx)`
//!   is the same for the thread pane; it sends to the thread's key and follows that thread's
//!   slowmode, lock, and archive.
//! - `composer_edit(message, cx)` and `composer_reply(message, cx)` put the open conversation's
//!   composer in edit or reply mode; `composer_editing(cx)` is the id of the message being
//!   edited, for tinting its row.
//! - `composer_type(text, window, cx)` and `composer_focus(window, cx)`: keys pressed with no
//!   field focused go to the composer.
//! - `composer_upload(conversation, client_id)` is how far a pending message's files have gone
//!   (`Change::Upload`), and `composer_cancel_upload(conversation, client_id, cx)` stops them.
//! - `unsent_line(conversation, message, cx)` is what a failed row shows under its body: the
//!   reason, Retry and Delete. `None` for a message that went.
//! - `held_sends(conversation)` are text sends chatd refused (signed out, or the queue is
//!   full). chatd stores a text send while the link is offline. A refusal waits 60 s for the
//!   link (`hold`), drawn with `held_line(conversation, held, cx)`. One that never goes is not lost:
//!   what was typed comes back to the composer it was typed in (`held_back`).
//! - `send_failed_in(conversation)`: a message sent from here did not go and is unresolved.
//! - `composer_links_changed(cx)` and `composer_changed(change, cx)` are called by the shell.

mod attach;
mod colon;
mod complete;
mod controls;
pub(super) mod edit;
pub(super) mod format;
mod hold;
mod length;
mod mention;
mod niceties;
mod rec;
pub(in crate::gui) mod schedule;
mod slash;
// The picker is the composer's and the reactions'; it lives in `gui/picker`.
#[path = "picker/mod.rs"]
pub(in crate::gui) mod picker;
mod tray;
mod typing;

pub use typing::preview_for as typing_preview_for;
pub(super) use typing::wording_for as typing_wording_for;

use super::components::place::{max_height, placed, Layer, Place};
use super::components::{
    button, ended_soon_words, glyph, menu, menu_item, menu_item_check, menu_item_disabled, menu_label, menu_separator, tip, ButtonKind,
};
use super::input::{InputEvent, InputKey, InputList, InputPaste, PickEmoji, PickGifs, SubmitSilently, TextInput};
use super::people::{ask_later, rough_last_seen, Hub};
use super::playing;
use super::state::Shell;
use super::theme::{self, Type};
#[cfg(test)]
use crate::client::ask;
use crate::client::ask_async;
use crate::view::now;
use attach::{Found, Staged};
use complete::List;
use controls::{controls, Controls};
use gpui::{
    canvas, deferred, div, prelude::*, px, App, Bounds, Context, Div, Entity, ExternalPaths, FocusHandle, Focusable,
    PathPromptOptions, Pixels, Point, Rgba, Subscription, Task, WeakEntity, Window,
};
use hold::{Flight, Held, Hold, Outcome, Typed};
use mention::Token;
use picker::emoji::Custom;
use picker::images::Images;
use picker::{Picker, PickerEvent, Setup, Tab};
use protocol::{
    AccountKey, BotCommand, BotKey, BotKeyKind, Capabilities, CatalogKind, Change, Conversation, ConversationKind, ConversationRights, EmojiScope, ErrorCode, Key,
    Link,
    Message, MessageKind, Network, OutgoingFile, Page, Person, Pick, RecordRequest, RecordState, ReplyKeyboard, Request, Response,
    SendState, DRAFT_LIMIT,
};
use std::cell::{Cell, OnceCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use typing::TypingRow;

/// How long a peer's cached out-of-office banner stays fresh before re-querying.
const PEER_AWAY_TTL: Duration = Duration::from_secs(5 * 60);

/// Drafts remembered by this window, one per conversation visited. chatd keeps every draft;
/// these are the ones newer than the rows the lists hold.
const DRAFTS: usize = 64;
/// The card and the bars that replace it are the same height, so the layout never moves.
const CARD: f32 = 52.;
/// The narrowest the field gets beside the controls. Below it they take a line of their own.
const FIELD_MIN: f32 = 140.;
/// The same on a phone, where a second row costs more of the screen.
const PHONE_FIELD_MIN: f32 = 120.;

/// The card's height: 52 on the desktop, 48 on a phone, whose dock is closer to the edge.
fn card_height() -> f32 {
    if crate::gui::phone::active() {
        48.
    } else {
        CARD
    }
}

/// A button on the card's own row, beside the field: 36 on the desktop, 44 on a phone.
fn row_control() -> f32 {
    if crate::gui::phone::active() {
        44.
    } else {
        36.
    }
}

/// A button on the bars over the field: 28 on the desktop, 44 on a phone.
fn card_control() -> f32 {
    if crate::gui::phone::active() {
        44.
    } else {
        theme::CONTROL
    }
}
/// A draft goes to chatd once the keys have been still this long.
const DRAFT_QUIET: Duration = Duration::from_millis(500);
/// A completion is looked up once the keys have been still this long.
const LOOKUP_QUIET: Duration = Duration::from_millis(150);
/// Messages read to find my last one, and to learn what became of a send.
const LAST_MINE: u32 = 50;
const SETTLE: u32 = 20;
/// Upload progress kept for pending rows, most recent last.
const UPLOADS: usize = 32;
const NOT_ANSWERING: &str = "tinyclient's background process is not answering.";
/// How often the recording's clock is drawn again while one is under way.
const REC_TICK: Duration = Duration::from_millis(200);

/// A recorded voice message, as chatd says it (`Change::Recording`).
type Rec = protocol::Recording;

/// What the composer keeps between frames: the composers themselves, made when first drawn,
/// and the sends that are not chatd's yet or not settled.
#[derive(Default)]
pub struct State {
    main: OnceCell<Entity<Composer>>,
    thread: OnceCell<Entity<Composer>>,
    /// Composers of conversation windows. The main window keeps `main` and `thread`.
    extra: Vec<Entity<Composer>>,
    hold: Hold,
    flight: Flight,
    /// The one timer of the hold: it exists only while a message waits, and ends at the
    /// moment the oldest runs out of time.
    expiry: Option<Task<()>>,
    /// Files the shell made for sends on their way (pastes, JPEGs), deleted once each send
    /// has gone or was discarded.
    outbox: Vec<(Key, String, Vec<PathBuf>)>,
    /// How far each pending message's files have gone, in bytes: (sent, total).
    uploads: VecDeque<((Key, String), (u64, u64))>,
    /// A Tiny file send that finished before the composer heard it was stored. The chip hold
    /// reads this once, then it goes.
    tiny_files: Vec<(String, Result<(), String>)>,
    /// The one recording (`Change::Recording`), as chatd last said it.
    pub(super) recording: Option<Rec>,
    /// The clock of a recording under way, as the players' ticking is.
    ticking: bool,
}

/// A message sent while its account was offline, for the conversation to draw as a row.
#[derive(Debug, Clone, PartialEq)]
pub struct HeldSend {
    pub client_id: String,
    pub text: String,
    /// Unix seconds of the Return.
    pub since: i64,
    pub failed: bool,
}

/// A build that takes pictures and runs driven tests never changes anything on a network or
/// in the store: it draws, and that is all.
fn live() -> bool {
    !cfg!(feature = "gui-shot")
}

/// `--composer <state>`: the state a picture is taken of.
#[cfg(feature = "gui-shot")]
fn staged(what: &str) -> bool {
    std::env::args().skip_while(|arg| arg != "--composer").nth(1).is_some_and(|state| state == what)
}

/// A name for a message that has not been sent yet: digits only and never repeated, because
/// networks take it as their nonce.
pub(super) fn client_id() -> String {
    static LAST: AtomicU64 = AtomicU64::new(0);
    let micros = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_micros() as u64);
    let next = |last: u64| micros.max(last + 1);
    let last = LAST.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |last| Some(next(last)));
    next(last.unwrap_or(0)).to_string()
}

thread_local! {
    /// My messages sent without notification while this shell runs, by client id.
    static SILENT: std::cell::RefCell<HashSet<String>> = std::cell::RefCell::new(HashSet::new());
}

/// Whether my message went without notification, for the bell-off after its time.
// CONTRACT: `Message` carries no silent flag, so the mark is the shell's own: it shows on the
// pending row and on the echo while this shell runs, and is gone after a restart.
pub(in crate::gui) fn sent_silently(client_id: &str) -> bool {
    SILENT.with_borrow(|silent| silent.contains(client_id))
}

/// Whether others see that we are typing: Settings › Privacy (P1), per account. chatd checks
/// again; asking here saves a request per keystroke burst.
fn sends_typing(account: &protocol::AccountKey) -> bool {
    super::app::prefs::values().typing(account)
}

/// How often a network needs to hear that we are still typing for its line to stay up.
fn typing_interval(network: Network) -> Duration {
    Duration::from_secs(match network {
        Network::Discord | Network::Signal | Network::Messages | Network::Tiny | Network::Mattermost => 8,
        Network::Teams => 6,
        Network::Slack | Network::Telegram => 4,
    })
}

fn placeholder(title: &str, thread: bool) -> String {
    if thread {
        "Reply in thread".to_owned()
    } else {
        format!("Message {title}")
    }
}

fn placeholder_for(target: &Target, thread: bool, replying: bool) -> String {
    if thread {
        "Reply in thread".to_owned()
    } else if target.key.network == Network::Teams && target.kind == ConversationKind::Channel {
        if replying {
            "Reply to post".to_owned()
        } else {
            format!("Start a new post in {}", target.title)
        }
    } else {
        placeholder(&target.title, false)
    }
}

/// A bot menu button opens only an http or https address.
fn http_menu(url: &str) -> Option<&str> {
    (url.starts_with("https://") || url.starts_with("http://")).then_some(url)
}

/// Most scheduled messages the send menu lists: a menu, not a page.
const SCHEDULED_SHOWN: usize = 8;

/// One scheduled message as the send menu names it: when it goes, and how it starts.
fn scheduled_label(message: &protocol::ScheduledMessage) -> String {
    let start: String = message.text.chars().take(40).collect();
    let more = if message.text.chars().count() > 40 { "…" } else { "" };
    format!("{} · {start}{more}", crate::gui::time::tooltip(message.post_at))
}

/// Why the scheduled list could not be read or changed, in the composer's words.
fn scheduled_trouble(answer: std::io::Result<Response>) -> String {
    match answer {
        Ok(Response::Error { detail, .. }) => format!("Scheduled messages: {detail}"),
        Ok(_) => "Scheduled messages: tinyclient's background process answered something it should not have.".to_owned(),
        Err(_) => NOT_ANSWERING.to_owned(),
    }
}

/// The one of `fields` that writes to `key`. A field aimed elsewhere is never the answer:
/// an edit or a reply that landed there would be sent to the wrong conversation.
fn aimed_at<T>(mut fields: impl Iterator<Item = (Option<Key>, T)>, key: &Key) -> Option<T> {
    fields.find(|(target, _)| target.as_ref() == Some(key)).map(|(_, field)| field)
}

/// While switching chats, the shell, snapshot and input can still refer to
/// different rows. Never route a press to the previous draft.
fn picked_chat<'a>(
    picked: &Key,
    selected: Option<&Key>,
    open: Option<&'a Conversation>,
    phone: bool,
    gated: bool,
) -> Option<&'a Conversation> {
    open.filter(|row| {
        !phone && !gated && selected == Some(picked) && &row.key == picked
            && row.special != protocol::Special::Service && row.kind != ConversationKind::Forum
    })
}

/// Slack has no reply outside a thread, so its composer has no reply mode.
fn replies_inline(network: Network) -> bool {
    network != Network::Slack
}

/// A message of mine that the network holds: the only kind that can be edited.
fn editable(message: &Message) -> bool {
    message.outgoing && !message.deleted && message.kind == MessageKind::Normal && message.state == SendState::Sent
}

/// One line of a message for the reply bar.
fn snippet(message: &Message) -> String {
    let mut line = message.text.lines().find(|line| !line.trim().is_empty()).unwrap_or_default().trim().to_owned();
    if line.is_empty() && !message.attachments.is_empty() {
        line = "Attachment".to_owned();
    }
    protocol::clip(&mut line, 160);
    line
}

/// The draft as chatd keeps it: nothing for only spaces, and no longer than it stores.
fn draft_text(field: &str) -> String {
    if field.trim().is_empty() {
        return String::new();
    }
    let mut text = field.to_owned();
    protocol::clip(&mut text, DRAFT_LIMIT);
    text
}

/// Deletes files the shell made, off the main thread.
fn delete_later(paths: Vec<PathBuf>) {
    if paths.is_empty() {
        return;
    }
    let _ = std::thread::Builder::new().name("outbox".into()).stack_size(64 * 1024).spawn(move || attach::delete_made(&attach::outbox(), &paths));
}

/// Remaining slowmode cooldown in seconds, or 0 when clear.
fn slowmode_remaining(until: Option<i64>, now: i64) -> u32 {
    until.map_or(0, |end| {
        let left = end.saturating_sub(now).max(0);
        u32::try_from(left).unwrap_or(u32::MAX)
    })
}

/// Formats a slowmode duration in concise units (`30 s`, `2 m`, `1 m 30 s`, `1 h`, `1 h 1 m`).
fn format_slowmode(seconds: u32) -> String {
    if seconds >= 3600 {
        let hours = seconds / 3600;
        let minutes = (seconds % 3600) / 60;
        if minutes == 0 {
            format!("{hours} h")
        } else {
            format!("{hours} h {minutes} m")
        }
    } else if seconds >= 60 && seconds % 60 == 0 {
        format!("{} m", seconds / 60)
    } else if seconds >= 60 {
        format!("{} m {} s", seconds / 60, seconds % 60)
    } else {
        format!("{seconds} s")
    }
}

/// Quiet line under the composer describing slowmode, or `None` when off.
fn slowmode_words(seconds: u32, until: Option<i64>, now: i64) -> Option<String> {
    let left = slowmode_remaining(until, now);
    if left > 0 {
        Some(format!("Slowmode · {} remaining", format_slowmode(left)))
    } else if seconds > 0 {
        Some(format!("Slowmode · {}", format_slowmode(seconds)))
    } else {
        None
    }
}
/// Formats a slow-mode countdown in seconds as `m:ss` (or `h:mm:ss` for >= 1 hour).
pub(crate) fn format_countdown(seconds: u32) -> String {
    if seconds >= 3600 {
        format!("{}:{:02}:{:02}", seconds / 3600, (seconds % 3600) / 60, seconds % 60)
    } else {
        format!("{}:{:02}", seconds / 60, seconds % 60)
    }
}

/// Formats a timed mute expiry (`ban_until`) as a human-readable local time sentence.
pub(crate) fn format_ban_until(until: i64, now: i64) -> String {
    let clock = crate::gui::time::clock(until);
    if until - now >= 24 * 3600 {
        let date = crate::gui::time::date(until);
        format!("You can send messages again on {date} at {clock}.")
    } else {
        format!("You can send messages again at {clock}.")
    }
}

/// Where the composer writes to.
#[derive(Clone, PartialEq)]
struct Target {
    topic: String,
    key: Key,
    title: String,
    kind: ConversationKind,
    link: Link,
    /// With `Expired`: the network ended the session within a minute of the sign-in that made
    /// it (#1121). The card then says so; its button stays.
    ended_soon_after_sign_in: bool,
    /// The Space it is in, for `#` completion and the Space's own emoji. A thread pane is not told.
    space: Option<String>,
    /// Peer person id for a 1:1 Direct chat (used for out-of-office banner).
    peer: Option<String>,
    read_only: bool,
    read_only_reason: String,
    /// Why voice and round video messages are not allowed in this conversation. Empty when allowed.
    voice_notes_forbidden: String,
    joined: bool,
    /// When this direct conversation's peer is blocked, the composer is replaced by an unblock bar.
    blocked_peer: Option<protocol::Person>,
    special: protocol::Special,
    /// A Telegram bot, so `/` lists its commands and an empty chat can Start.
    bot: bool,
    /// The direct peer hides an exact last-seen time (Telegram's rough "last seen …" words).
    hidden_last_seen: bool,
    /// What the account may send.
    can: Capabilities,
    /// Selectable sending identities or lines (e.g. dual-SIM cards on Messages).
    send_as: Vec<protocol::SendAs>,
    /// Slowmode interval in seconds (the raw interval; 0 when off). Exemption is `rights.slowmode_exempt`.
    slowmode_seconds: u32,
    /// Unix seconds until the next send is allowed in this conversation.
    slowmode_until: Option<i64>,
    /// Per-conversation rights (used for Discord thread creation in the composer).
    rights: protocol::ConversationRights,
    /// Thread is archived (Discord).
    archived: bool,
    /// Thread is locked by a moderator (Discord).
    locked: bool,
}

/// Why nothing can be typed here, when that is so.
enum Locked {
    SignedOut,
    Expired,
    NotJoined,
    ReadOnly(String),
    Blocked(protocol::Person),
    MessageRequest,
}

impl Target {
    fn can_edit(&self, message: &Message, at: i64) -> bool {
        editable(message) && super::conversation::message_edit_allowed(
            message, self.key.network, &self.can, self.kind, self.special, &self.topic, at,
        )
    }

    fn locked(&self) -> Option<Locked> {
        match (self.link, self.kind) {
            (Link::SignedOut, _) => Some(Locked::SignedOut),
            (Link::Expired, _) => Some(Locked::Expired),
            _ if !self.joined => Some(Locked::NotJoined),
            // Messages files spam and blocked chats here. The phone unblocks them; nothing here can.
            _ if self.special == protocol::Special::Request && self.key.network == Network::Messages => Some(Locked::ReadOnly(
                "Blocked or marked as spam on your phone. Unblock it in the Messages app to reply.".to_owned(),
            )),
            _ if self.special == protocol::Special::Request => Some(Locked::MessageRequest),
            _ if self.blocked_peer.is_some() => Some(Locked::Blocked(self.blocked_peer.clone().unwrap())),
            _ if self.read_only => {
                let why = if self.read_only_reason.is_empty() {
                    format!("You can read {} but not post in it.", self.title)
                } else {
                    self.read_only_reason.clone()
                };
                Some(Locked::ReadOnly(why))
            }
            (_, ConversationKind::Forum) => Some(Locked::ReadOnly("Start a post with New post.".to_owned())),
            _ => None,
        }
    }

    fn space_key(&self) -> Option<Key> {
        self.space.as_ref().map(|space| Key { id: space.clone(), ..self.key.clone() })
    }
}

/// What stands where the card would be for an expired account: its words, and the label of the
/// button that signs in again. `soon`: the network ended the session within a minute of the
/// sign-in that made it (#1121), which is said in place of "signed you out". The button stays:
/// a person must be able to try again.
fn expired_card(name: &str, soon: bool) -> (String, &'static str) {
    let words = if soon {
        ended_soon_words(name, "this session")
    } else {
        format!("{name} signed you out. Your messages are still here.")
    };
    (words, "Sign in again")
}

/// What was typed, the mentions in it, and the files staged with it.
#[derive(Clone, Default, PartialEq)]
struct Draft {
    text: String,
    subject: String,
    tokens: Vec<Token>,
    files: Vec<Staged>,
    /// A refusal or note that belongs to this conversation, shown again on the way back.
    note: Option<(String, Tone)>,
    /// The message this draft answers. It is still a reply on the way back.
    reply: Option<Reply>,
}

// A handoff can put two different composers' files in the same tray.
fn next_chip_id() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

fn finish_conversion(files: &mut [Staged], id: u64, jpeg: &Option<PathBuf>) -> bool {
    let Some(chip) = files.iter_mut().find(|chip| chip.id == id) else { return false };
    chip.converting = false;
    chip.converted.clone_from(jpeg);
    true
}

impl Draft {
    /// An earlier visit can have identical contents. Only the same submission
    /// can release its send lock, and only unchanged contents can be acted on.
    fn finish_action(pending: &mut Option<Rc<Draft>>, sending: &mut bool, sent: &Rc<Draft>, current: &Draft) -> bool {
        if pending.take_if(|request| Rc::ptr_eq(request, sent)).is_none() {
            return false;
        }
        *sending = false;
        sent.as_ref() == current
    }

    /// A send went while this draft was parked. The reply it carried went with it; one chosen
    /// since is the next message's and stays.
    fn reply_went(&mut self, sent: Option<&str>) {
        if self.reply.as_ref().map(|reply| reply.id.as_str()) == sent {
            self.reply = None;
        }
    }
}

/// What the field shows when a composer is aimed here. A draft handed over
/// from the composer that just owned the conversation wins, including an
/// empty one. What this composer remembered when it left is next. The row
/// is only the fallback.
fn draft_on_open(handed: Option<Draft>, remembered: Option<Draft>, stored: &str) -> Draft {
    handed.or(remembered).unwrap_or_else(|| Draft { text: stored.to_owned(), ..Draft::default() })
}

/// The parked text is still the message that went. A follow-up typed before the
/// answer arrived is a different draft and stays.
fn parked_text_is_the_send(parked: &str, sent_field: &str) -> bool {
    parked == draft_text(sent_field)
}

/// A held message never went: what was typed goes back into `draft`, on a line of its own in
/// front of anything typed since, with its mentions and the message it answered.
fn put_back(draft: &mut Draft, typed: Typed, note: (String, Tone)) {
    if draft.text.trim().is_empty() {
        draft.text = typed.field;
        draft.tokens = typed.tokens;
    } else {
        let shift = typed.field.len() + 1;
        let since = std::mem::replace(&mut draft.tokens, typed.tokens);
        draft.tokens.extend(since.into_iter().map(|mut token| {
            token.range = token.range.start + shift..token.range.end + shift;
            token
        }));
        draft.text = format!("{}\n{}", typed.field, draft.text);
    }
    if draft.reply.is_none() {
        draft.reply = typed.reply;
    }
    draft.note = Some(note);
}

/// What the composer says of a held message that came back.
fn back_words(reason: &str) -> (String, Tone) {
    (format!("Not sent. {reason} Your text is kept."), Tone::Offline)
}

/// The lab's push-to-talk-release driver (`rec::prove_push_to_talk_release`).
pub(crate) fn prove_push_to_talk_release() -> Result<(), &'static str> {
    rec::prove_push_to_talk_release()
}

/// The lab's offline-send-kept driver. Two messages are sent while their accounts are offline.
/// One link returns: that message is sent once and is never put back. The other stays down
/// past the window: what was typed is back in the empty field, once, and is held no longer.
pub(crate) fn prove_offline_send_kept() -> Result<(), &'static str> {
    let key = |account: &str| Key { network: Network::Tiny, account: account.into(), id: "general".into() };
    let (down, up) = (key("down"), key("up"));
    let start = Instant::now();
    let held = |key: &Key, id: &str, field: &str| {
        let typed = Typed { field: field.to_owned(), ..Typed::default() };
        Held::new(key.clone(), id.to_owned(), field.to_owned(), field.to_owned(), None, 0, start).typed(typed)
    };
    let mut hold = Hold::default();
    if !hold.hold(held(&down, "1", "Back in ten"), start) || !hold.hold(held(&up, "2", "On my way"), start) {
        return Err("a message sent while offline was not held");
    }
    let link = |key: &Key| if *key == up { Link::Connected } else { Link::Offline };
    let ready = hold.linked(start + Duration::from_secs(5), link);
    if ready.len() != 1 || ready[0].client_id != "2" || !hold.linked(start + Duration::from_secs(6), link).is_empty() {
        return Err("the message whose link returned was not sent exactly once");
    }
    hold.sent(&up, "2");
    hold.linked(start + hold::WINDOW, link);
    let mut back = hold.take_failed();
    if back.len() != 1 || back[0].client_id != "1" || hold.has(&down, "1") || !hold.take_failed().is_empty() {
        return Err("the message that never went was not handed back exactly once");
    }
    let Some(gave_up) = back.pop() else {
        return Err("the message that never went was not handed back");
    };
    let mut field = Draft::default();
    let note = back_words(gave_up.failed().unwrap_or_default());
    put_back(&mut field, gave_up.typed, note);
    if field.text != "Back in ten" || field.note.is_none() {
        return Err("a message that never went did not come back to the field");
    }
    if !hold.linked(start + Duration::from_secs(3600), |_| Link::Connected).is_empty() {
        return Err("a message that came back to the field was sent later as well");
    }
    Ok(())
}

/// The lab's schedule-send driver. A network that schedules gets an hour, tomorrow, and Monday.
/// One that does not is refused, and a time that has passed is not sent now.
pub(crate) fn prove_schedule_send() -> Result<(), &'static str> {
    schedule::prove()
}

#[derive(Debug, Clone, PartialEq)]
struct Reply {
    id: String,
    name: String,
    snippet: String,
}

struct PollComposer {
    question: Entity<TextInput>,
    options: Vec<Entity<TextInput>>,
    multiple: bool,
    allow_multiple: bool,
    max_options: usize,
    duration_secs: Option<u32>,
}

/// Inline location sharing panel for Telegram (#452):
/// - Phone: "Send current location" or explicit live duration choice (15m / 1h / 8h / until turned off),
///   plus optional proximity alert radius in direct chats. Never starts without explicit chat + duration.
/// - Desktop: honest one-time typed coordinates only, never estimated from IP.
struct LocationComposer {
    coords: Entity<TextInput>,
    proximity: Entity<TextInput>,
    selected_period: Option<u32>,
    error: Option<String>,
    sending: bool,
}

struct ThreadComposer {
    name: Entity<TextInput>,
    first_message: Entity<TextInput>,
    private: bool,
    allow_private: bool,
    auto_archive_minutes: u32,
}

struct ThreadSettings {
    name: Entity<TextInput>,
    confirm_delete: bool,
}

/// What Save actually submitted. Its identity also distinguishes a canceled edit
/// from a second edit of the same message while the first answer is in flight.
#[derive(Clone)]
struct EditSave {
    text: String,
    tokens: Vec<Token>,
    files: Vec<Staged>,
    attachments: Vec<(String, String)>,
}

struct Editing {
    message: Box<Message>,
    pending: Option<Rc<EditSave>>,
    /// The message as it was put in the field: saving this unchanged is a cancel.
    original: String,
    original_tokens: Vec<Token>,
    /// Removable attachments present when edit mode started: `(file_id, display_name)`.
    original_attachments: Vec<(String, String)>,
    /// Remaining attachments kept by the user during this edit.
    attachments: Vec<(String, String)>,
    /// The message being edited carries media (photo/file), so an empty caption is allowed
    /// and networks with `Capabilities::edit_media` may replace the attachment.
    has_media: bool,
    /// What was in the field before, and the reply it was for. Back on save or cancel.
    stash: Draft,
    reply: Option<Reply>,
}

/// The ordinary draft and its optional unfinished edit have one owner. Move the
/// pending save identity with them, even when the old window is about to close.
struct Handoff {
    draft: Draft,
    edit: Option<(Editing, Draft)>,
    pending_file: Option<String>,
    scans: Vec<Outgoing>,
    unanswered: Option<String>,
    note: Option<Rec>,
    held_voice: Option<(Key, String, Rec, Staged)>,
}

impl Handoff {
    fn take(key: &Key, draft: Draft, parked: &mut HashMap<Key, (Editing, Draft)>) -> Self {
        Self { draft, edit: parked.remove(key), pending_file: None, scans: Vec::new(), unanswered: None, note: None, held_voice: None }
    }

    fn install(self, key: &Key, parked: &mut HashMap<Key, (Editing, Draft)>) -> Draft {
        if let Some(edit) = self.edit {
            parked.insert(key.clone(), edit);
        }
        self.draft
    }

    fn resume(mut self) -> (Draft, Option<Editing>) {
        if let Some((mut edit, revision)) = self.edit {
            edit.reply = self.draft.reply.take();
            edit.stash = self.draft;
            (revision, Some(edit))
        } else {
            (self.draft, None)
        }
    }
}

impl Editing {
    fn original_matches(&self, text: &str, tokens: &[Token]) -> bool {
        text == self.original && tokens == self.original_tokens
    }

    fn awaiting(&self, save: &Rc<EditSave>) -> bool {
        self.pending.as_ref().is_some_and(|pending| Rc::ptr_eq(pending, save))
    }

    fn answer_away(&mut self, save: &EditSave, revision: &mut Draft, refused: Option<(String, Tone)>) -> bool {
        revision.note = refused;
        if revision.note.is_some() {
            self.pending = None;
            return false;
        }
        self.accept(save, &revision.text, &revision.tokens, &revision.files)
    }

    /// A newer revision stays in the editor, based on the now-saved revision.
    fn accept(&mut self, save: &EditSave, text: &str, tokens: &[Token], files: &[Staged]) -> bool {
        self.pending = None;
        self.original.clone_from(&save.text);
        self.original_tokens.clone_from(&save.tokens);
        self.original_attachments.clone_from(&save.attachments);
        text == save.text && tokens == save.tokens && files == save.files && self.attachments == save.attachments
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Tone {
    Offline,
    Refused,
    Note,
    /// The large-ping confirm.
    Warning,
}

/// A send on its way to chatd, as it was when Return was pressed.
struct Outgoing {
    key: Key,
    /// The field then, to tell whether more was typed since.
    field: String,
    shown: String,
    wire: String,
    client_id: String,
    reply_to: Option<String>,
    /// The mentions and the reply as they were then, to put back if a held send never goes.
    tokens: Vec<Token>,
    reply: Option<Reply>,
    /// The chips that went, and the files the shell made for them.
    chips: Vec<u64>,
    made: Vec<PathBuf>,
    /// The send carried a voice note, so its facts and file can leave with it.
    note: bool,
    /// Recorded voice note & chip kept until chatd confirms the send succeeded (so a refusal keeps the note in the tray).
    voice_chip: Option<(Rec, Staged)>,
}

/// A drag of files over the window, while it is over this composer's conversation.
#[derive(Clone, PartialEq)]
struct DragOver {
    paths: Vec<PathBuf>,
    folders: bool,
    inside: bool,
}

struct Picking {
    picker: Entity<Picker>,
    _listening: Subscription,
}

/// The buttons whose popovers or menus anchor to them.
#[derive(Clone, Copy)]
enum Trigger {
    Actions,
    Smile,
    Mic,
}

/// Bounds drawn last frame, for placing what opens from them.
#[derive(Default)]
struct Anchors {
    dock: Cell<Option<Bounds<Pixels>>>,
    card: Cell<Option<Bounds<Pixels>>>,
    actions: Cell<Option<Bounds<Pixels>>>,
    smile: Cell<Option<Bounds<Pixels>>>,
    mic: Cell<Option<Bounds<Pixels>>>,
    send: Cell<Option<Bounds<Pixels>>>,
    chip: Cell<Option<Bounds<Pixels>>>,
}

/// Which left-side composer actions are available in the current conversation.
/// When only file attachment is available, the card renders a direct paperclip button;
/// otherwise a single `+` button opens a menu containing all available actions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) struct LeftActions {
    pub attach: bool,
    pub gif_file: bool,
    pub location: bool,
    pub poll: bool,
    pub thread: bool,
    pub subject: bool,
    pub video_note: bool,
    /// On a phone, whose row has no room for "Aa".
    pub format: bool,
    /// On a phone, where Send is not there to be held until something is written.
    pub scheduled: bool,
}

impl LeftActions {
    pub(super) fn count(self) -> usize {
        [self.attach, self.gif_file, self.location, self.poll, self.thread, self.subject, self.video_note, self.format, self.scheduled]
            .into_iter()
            .filter(|&on| on)
            .count()
    }

    pub(super) fn any(self) -> bool {
        self.count() > 0
    }

    pub(super) fn uses_menu(self) -> bool {
        self.count() > 1 || (self.count() == 1 && !self.attach)
    }

    /// Number of leading buttons placed directly inside the composer card (always 0 or 1).
    pub(super) fn leading_button_count(self) -> usize {
        usize::from(self.any())
    }
}

/// The composer card's edge: none, as its fill sets it off the page and the caret is the focus.
/// Only a send that waits for a second Return draws one.
pub(super) fn card_edge(armed: bool) -> gpui::Rgba {
    if armed { theme::warning() } else { gpui::rgba(0) }
}

/// Whether the bar above the composer card should render. At rest (default importance, no effect,
/// and not a thread broadcast), nothing floats above the card.
pub(super) fn send_options_visible(importance: protocol::Importance, has_effect: bool, broadcast_in_thread: bool) -> bool {
    importance != protocol::Importance::Normal || has_effect || broadcast_in_thread
}

/// Whether the optional Teams channel subject row is shown inside the card.
pub(super) fn subject_visible(can_subject: bool, subject_open: bool, subject_text: &str) -> bool {
    can_subject && (subject_open || !subject_text.trim().is_empty())
}

/// Whether right-clicking Send opens a send options menu.
pub(super) fn has_send_menu_for(silent: bool, schedule: bool, importance: bool, has_effects: bool) -> bool {
    schedule::send_menu_for(silent, schedule) || importance || has_effects
}

/// Whether a network accepts markdown-style formatting in the composer.
/// A menu of the card's, `wide` on the desktop. On a phone its rows are the sheet's own.
fn menu_of(wide: f32, window: &Window) -> Div {
    if crate::gui::phone::active() {
        return div().w_full().flex().flex_col();
    }
    menu().w(px(wide.min((f32::from(window.viewport_size().width) - 16.).max(180.))))
}

fn supports_formatting(network: Network) -> bool {
    format::supports_any(network)
}

/// Keep a long SIM or channel label from pushing Send out of the card.
const SEND_AS_WIDTH: f32 = 76.;

/// Two SIMs can have the same carrier. Keep the last digits of the already masked
/// number visible even when neither carrier name would fit in the control.
fn sender_label(network: Network, sender: &protocol::SendAs) -> String {
    if network == Network::Messages {
        if let Some((_, masked)) = sender.detail.rsplit_once('·') {
            // Messages preserves the country code and only the final two digits.
            let mut digits = masked.chars().rev().take_while(|&c| c != '•').filter(char::is_ascii_digit);
            if let (Some(last), Some(previous)) = (digits.next(), digits.next()) {
                return format!("••{previous}{last}");
            }
        }
    }
    sender.label.clone()
}

/// Whether the card's controls sit on the field's own row. `controls` counts the 36 pt buttons.
/// A card not measured yet takes the row it nearly always ends with.
fn one_row(card_width: f32, controls: usize, send_as: bool) -> bool {
    let taken = controls as f32 * (row_control() + 2.) + if send_as { SEND_AS_WIDTH + 4. } else { 0. } + 16.;
    card_width <= 0. || card_width - taken >= FIELD_MIN
}

pub struct Composer {
    input: Entity<TextInput>,
    subject: Entity<TextInput>,
    typing: Entity<TypingRow>,
    shell: WeakEntity<Shell>,
    hub: Hub,
    /// The formatting row's state as last logged, for the lab's drivers.
    format_said: Rc<Cell<Option<(Network, bool)>>>,
    media_seen: u64,
    thread: bool,
    target: Option<Target>,
    drafts: HashMap<Key, Draft>,
    /// A draft handed over by the composer that owned this conversation. The
    /// next aim at that key shows it, ahead of what this composer remembered.
    incoming: Option<Key>,
    draft_order: VecDeque<Key>,
    /// The draft chatd holds for this conversation, as far as this window knows.
    saved: String,
    /// The draft the conversation's row last carried, to notice a row that arrives late.
    offered: String,
    /// Something was typed here since the conversation opened.
    touched: bool,
    /// One timer, alive only between a keystroke and the save 500 ms after the last one.
    draft_timer: Option<Task<()>>,
    /// The mentions in the field, and the text they were last placed against.
    tokens: Vec<Token>,
    seen: String,
    reply: Option<Reply>,
    editing: Option<Editing>,
    /// An edit belongs to its conversation, separate from its ordinary draft.
    parked_edits: HashMap<Key, (Editing, Draft)>,
    /// One line under the card, until the text changes: why something did not happen.
    caption: Option<(String, Tone)>,
    sending: bool,
    /// A broadcast count or slash command tied to this visit to the dock.
    pending_action: Option<Rc<Draft>>,
    /// A join is already on its way. Another click does not send a second one.
    joining: bool,
    /// Which click `joining` belongs to. A late answer for an older click does not clear a newer one.
    join_epoch: u64,
    /// The conversation just joined, until the user leaves it or undoes the join.
    undo_join: Option<Key>,
    /// The conversation the network was last told we are typing in, and when.
    told_typing: Option<(Key, Instant)>,
    list: Option<List>,
    /// The sigil whose list was closed by Escape or by a space with no match.
    dismissed: Option<usize>,
    /// One timer and one read, alive only while a completion is being looked up.
    lookup: Option<Task<()>>,
    focus_next: bool,
    blur_next: bool,
    // Files.
    tray: Vec<Staged>,
    chip_menu: Option<u64>,
    /// The chip whose description is being typed, and the field.
    alt_for: Option<(u64, Entity<TextInput>)>,
    thumbs: Images,
    video_posters: tray::VideoPosters,
    drag: Option<DragOver>,
    // The picker and `:`.
    picking: Option<Picking>,
    colon: Option<colon::List>,
    colon_dismissed: Option<usize>,
    /// The account's custom emoji for `:`, asked once per account and Space.
    customs: Vec<Custom>,
    customs_for: Option<(AccountKey, Option<Key>)>,
    /// Monotonic generation for in-flight custom emoji catalog paging so late pages from an
    /// earlier request or another space on the same account cannot overwrite active results.
    customs_generation: u64,
    // Niceties.
    /// The link chip's ×: the network is asked not to unfurl this message's links.
    no_preview: bool,
    /// Accounts whose replies do not mention the author ("@ Off"), as the user last chose.
    ping_off: HashSet<AccountKey>,
    /// The large-ping confirm: the field it was armed for.
    armed: Option<String>,
    /// Member counts learned for the confirm: (members, online).
    counts: HashMap<Key, (Option<u32>, Option<u32>)>,
    send_menu: bool,
    actions_menu: bool,
    phone_format_open: bool,
    mic_menu: bool,
    subject_open: bool,
    /// The day whose hours are open in the send menu. None: the presets and the days.
    schedule_day: Option<schedule::Day>,
    /// A time the send menu chose, kept while a confirm asks how many people a broadcast reaches.
    schedule_at: Option<i64>,
    /// The send menu's list of this conversation's messages that wait for their time. `None`:
    /// not shown. `Some(None)`: asked of chatd, not yet answered.
    scheduled: Option<Option<Vec<protocol::ScheduledMessage>>>,
    anchors: Rc<Anchors>,
    /// The recording of this conversation, as chatd said it (`Change::Recording`).
    recording: Option<Rec>,
    /// The mic records a round video message instead of a voice note. Telegram only.
    video_note: bool,
    /// The mic held down (push-to-talk), and the conversation the hold began in: the next
    /// release stops that one's recording after the grace, wherever the composer has gone since.
    holding: Option<Key>,
    /// One timer, alive only between that release and the end of the release grace. A press
    /// inside the grace drops it, so the recording a new press starts is not stopped by it.
    release: Option<Task<()>>,
    /// The conversation a stop is owed to: the mic was let go before chatd said its recording
    /// runs, so the stop is sent when it does (`rec::on_owed_stop`). The next press clears it.
    owed_stop: Option<Key>,
    /// The facts of the note that arrived (`Recorded`): a send is sent with them, and this
    /// composer answers a removed chip with them.
    note: Option<Rec>,
    /// Voice note send waiting on network settlement: restored to the tray if Telegram refuses it.
    held_voice: Option<(Key, String, Rec, Staged)>,
    /// Tiny file sends whose chips stay until the upload and the message have both settled.
    /// One hold per client id, so a second channel does not discard the first.
    held_files: crate::tiny_attach::Holds<Outgoing>,
    /// A Tiny file client id whose verdict may arrive before the send ack. Cleared once that
    /// ack opens the hold (the id is in flight from then) or the send does not hold.
    pending_files: HashMap<Key, String>,
    /// The send of each conversation that chatd has not answered yet, by client id. It goes with
    /// the draft, so the answer finds the composer that holds the text.
    unanswered: HashMap<Key, String>,
    /// Inline poll creation form when the user clicks "Create poll".
    poll_composer: Option<PollComposer>,
    /// Inline location / live-location sharing panel on Telegram (#452).
    location_composer: Option<LocationComposer>,
    /// Inline Discord thread creation form when the user clicks "Create thread".
    thread_composer: Option<ThreadComposer>,
    /// Inline Discord thread management panel when the user clicks "Thread settings".
    thread_settings: Option<ThreadSettings>,
    /// Explicit per-conversation `send_as` choice (e.g. SIM card on a dual-SIM phone).
    /// Never changed unless the user explicitly clicks the selector.
    send_as: HashMap<Key, String>,
    /// Per-message send options (Issue #776): Teams importance, Slack thread broadcast, Telegram effect.
    importance: protocol::Importance,
    broadcast: bool,
    /// The effect the next send carries: its id (`Outgoing::effect`).
    effect: Option<String>,
    /// The effects one account offers (`Request::MessageEffects`), asked when its option first shows.
    effects: Option<(protocol::AccountKey, Vec<protocol::CatalogItem>)>,
    /// Cached out-of-office `(fetched_at, Option<(note, until)>)` for 1:1 direct chat peers.
    peer_away: HashMap<Key, (Instant, Option<(String, Option<i64>)>)>,
    /// Peers whose out-of-office profile fetch is currently in flight.
    peer_away_asked: HashSet<Key>,
    /// Bumped when a peer's cache is dropped, so an older profile answer cannot write it back.
    peer_away_gen: HashMap<Key, u64>,
    /// Cached mentionable team tags per Space (Teams `@tag` completion).
    space_tags: HashMap<Key, Vec<protocol::TeamTag>>,
    space_tags_asked: HashSet<Key>,
    /// One-second ticker while a slowmode countdown is active; never auto-sends.
    discord_slowmode_timer: Option<Task<()>>,
    /// Slash command completion popover (`/` at start of composer) and cached commands per conversation.
    app_slash: Option<slash::List>,
    app_commands: HashMap<Key, Vec<protocol::AppCommand>>,
    slash_loaded: HashSet<Key>,
    app_slash_dismissed: bool,
    slash_lookup: Option<Task<()>>,
    /// Per-conversation send rules (slow mode, media bans, timed mute, paid Stars) keyed by conversation.
    send_rules: HashMap<Key, protocol::SendRules>,
    /// 1-second ticker while the current conversation has an active slow-mode countdown.
    slowmode_timer: Option<Task<()>>,
    /// Explicit confirmation for a paid-message Stars send (`(conversation, field text)`).
    paid_confirmed: Option<(Key, String)>,
    /// Bot commands for `/` completion, loaded when a bot chat is opened.
    commands: Vec<BotCommand>,
    menu_label: String,
    menu_url: String,
    /// Escape closed the slash list for this query. A different query shows it again.
    slash_closed: Option<String>,
    slash_at: usize,
    /// Message id of a single-use reply keyboard already pressed in this chat.
    used_keyboard: Option<(Key, String)>,
    /// Phone, location, or chat share waiting on an explicit confirm.
    bot_confirm: Option<BotAsk>,
    /// Reply-keyboard placeholder last applied, so a frame does not reset it.
    keyboard_hint: Option<String>,
    /// Slack `/` slash-command completion state and cached workspace commands (#602).
    slash: Option<SlashList>,
    slash_dismissed: bool,
    slash_commands: HashMap<AccountKey, Vec<protocol::SlashCommand>>,
    slash_asked: HashSet<AccountKey>,
    /// Conversations whose out-of-office banner was dismissed by the user this session.
    ooo_dismissed: HashSet<Key>,
}

/// A reply-keyboard button that shares something, held until the person confirms.
struct BotAsk {
    kind: BotKeyKind,
    message_id: String,
    single_use: bool,
}

struct SlashList {
    rows: Vec<protocol::SlashCommand>,
    selected: usize,
}

impl SlashList {
    fn step(&mut self, down: bool) {
        if self.rows.is_empty() {
            return;
        }
        self.selected = if down {
            (self.selected + 1) % self.rows.len()
        } else {
            (self.selected + self.rows.len() - 1) % self.rows.len()
        };
    }
}

/// Built-in Slack slash commands supported directly by chatd (used immediately before `commands.list` loads).
const SLACK_BUILTIN_COMMANDS: &[(&str, &str, &str)] = &[
    ("/me", "Send an italicized action", "[action]"),
    ("/shrug", "Append ¯\\_(ツ)_/¯ to a message", "[message]"),
    ("/topic", "Set the channel topic", "[topic]"),
    ("/invite", "Invite a member to this channel", "@user"),
    ("/kick", "Remove a member from this channel", "@user"),
    ("/remove", "Remove a member from this channel", "@user"),
    ("/leave", "Leave this channel", ""),
    ("/join", "Join a channel", "#channel"),
    ("/archive", "Archive this channel", ""),
    ("/rename", "Rename this channel", "[name]"),
    ("/description", "Set the channel description", "[text]"),
    ("/mute", "Mute or unmute this channel", ""),
    ("/away", "Set yourself as away", ""),
    ("/active", "Set yourself as active", ""),
    ("/status", "Set or clear your status", "[text]"),
    ("/dnd", "Pause notifications", "[minutes | 2 hours | until 5pm | off]"),
    ("/remind", "Set a reminder", "[@someone or #channel] [what] [when]"),
];

fn default_slack_slash_commands() -> Vec<protocol::SlashCommand> {
    SLACK_BUILTIN_COMMANDS
        .iter()
        .map(|(command, description, usage)| protocol::SlashCommand {
            command: (*command).to_owned(),
            description: (*description).to_owned(),
            usage: (*usage).to_owned(),
            builtin: true,
        })
        .collect()
}

fn slack_slash_trigger(text: &str, caret: usize) -> Option<&str> {
    if !text.starts_with('/') || caret == 0 || caret > text.len() || !text.is_char_boundary(caret) {
        return None;
    }
    let prefix = &text[..caret];
    if prefix.chars().any(char::is_whitespace) {
        return None;
    }
    Some(prefix)
}

impl Composer {
    fn new(shell: WeakEntity<Shell>, hub: Hub, thread: bool, cx: &mut Context<Self>) -> Composer {
        let input = cx.new(|cx| {
            let mut field = TextInput::multiline(placeholder("", thread), cx);
            field.set_checking(true);
            field
        });
        let subject = cx.new(|cx| TextInput::new("Add a subject (optional)", cx));
        cx.subscribe(&subject, |this, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Submit) {
                this.focus_next = true;
                cx.notify();
            }
        })
        .detach();
        cx.subscribe(&input, |this, _, event: &InputEvent, cx| match event {
            InputEvent::Submit => this.send(false, cx),
            InputEvent::Changed => this.typed(cx),
        })
        .detach();
        // Keep formatting toolbar active states in sync as the caret or selection moves.
        cx.observe(&input, |_, _, cx| cx.notify()).detach();
        cx.subscribe(&input, |this, _, _: &SubmitSilently, cx| this.send(true, cx)).detach();
        cx.subscribe(&input, |this, _, key: &InputKey, cx| match key {
            InputKey::Escape => this.escape(cx),
            // The field passes Up on only when it is empty.
            InputKey::Up => this.edit_last(cx),
            InputKey::Down => {}
        })
        .detach();
        cx.subscribe(&input, |this, _, key: &InputList, cx| match key {
            InputList::Up => this.step(false, cx),
            InputList::Down => this.step(true, cx),
            InputList::Complete => this.complete_selected(cx),
        })
        .detach();
        cx.subscribe(&input, |this, _, paste: &InputPaste, cx| match paste {
            InputPaste::Files(paths) => this.stage_paths(paths.clone(), cx),
            InputPaste::Image(image) => this.stage_pasted(image.clone(), cx),
        })
        .detach();
        if !thread {
            // What earlier runs left in the outbox, long settled.
            cx.background_executor()
                .spawn(async { attach::sweep(&attach::outbox(), attach::OUTBOX_KEEP, SystemTime::now()) })
                .detach();
        }
        Composer {
            input,
            subject,
            typing: cx.new(|_| TypingRow::new(hub.clone())),
            shell,
            media_seen: hub.media_rev(),
            hub,
            format_said: Rc::default(),
            thread,
            target: None,
            drafts: HashMap::new(),
            incoming: None,
            draft_order: VecDeque::new(),
            saved: String::new(),
            offered: String::new(),
            touched: false,
            draft_timer: None,
            tokens: Vec::new(),
            seen: String::new(),
            reply: None,
            editing: None,
            parked_edits: HashMap::new(),
            caption: None,
            sending: false,
            pending_action: None,
            joining: false,
            join_epoch: 0,
            undo_join: None,
            told_typing: None,
            list: None,
            dismissed: None,
            lookup: None,
            focus_next: false,
            blur_next: false,
            tray: Vec::new(),
            chip_menu: None,
            alt_for: None,
            // Chips and the `:` list are small: each moving one holds little.
            thumbs: Images::with_limits(crate::frames::SMALL),
            video_posters: tray::VideoPosters::default(),
            drag: None,
            picking: None,
            colon: None,
            colon_dismissed: None,
            customs: Vec::new(),
            customs_for: None,
            customs_generation: 0,
            no_preview: false,
            ping_off: HashSet::new(),
            armed: None,
            counts: HashMap::new(),
            send_menu: false,
            actions_menu: false,
            phone_format_open: false,
            mic_menu: false,
            subject_open: false,
            schedule_day: None,
            schedule_at: None,
            scheduled: None,
            anchors: Rc::new(Anchors::default()),
            recording: None,
            video_note: false,
            holding: None,
            release: None,
            owed_stop: None,
            note: None,
            held_voice: None,
            held_files: crate::tiny_attach::Holds::default(),
            pending_files: HashMap::new(),
            unanswered: HashMap::new(),
            poll_composer: None,
            location_composer: None,
            thread_composer: None,
            thread_settings: None,
            send_as: HashMap::new(),
            importance: protocol::Importance::Normal,
            broadcast: false,
            effect: None,
            effects: None,
            peer_away: HashMap::new(),
            peer_away_asked: HashSet::new(),
            peer_away_gen: HashMap::new(),
            space_tags: HashMap::new(),
            space_tags_asked: HashSet::new(),
            discord_slowmode_timer: None,
            app_slash: None,
            app_commands: HashMap::new(),
            slash_loaded: HashSet::new(),
            app_slash_dismissed: false,
            slash_lookup: None,
            send_rules: HashMap::new(),
            slowmode_timer: None,
            paid_confirmed: None,
            commands: Vec::new(),
            menu_label: String::new(),
            menu_url: String::new(),
            slash_closed: None,
            slash_at: 0,
            used_keyboard: None,
            bot_confirm: None,
            keyboard_hint: None,
            slash: None,
            slash_dismissed: false,
            slash_commands: HashMap::new(),
            slash_asked: HashSet::new(),
            ooo_dismissed: HashSet::new(),
        }
    }

    /// Tells the shell something once this update is over. The composer is often updated from
    /// inside the shell's own update or render, where the shell cannot be reached.
    fn shell_later(&self, cx: &mut Context<Self>, then: impl FnOnce(&mut Shell, &mut Context<Shell>) + 'static) {
        let shell = self.shell.clone();
        cx.defer(move |cx| {
            let _ = shell.update(cx, then);
        });
    }

    fn current_send_rules(&self) -> Option<&protocol::SendRules> {
        self.target.as_ref().and_then(|target| self.send_rules.get(&target.key))
    }

    fn slowmode_wait(&self) -> u32 {
        if self.editing.is_some() {
            return 0;
        }
        self.current_send_rules().map_or(0, |rules| rules.slowmode_remaining(now()))
    }

    fn locked_for(&self, target: &Target) -> Option<Locked> {
        let rules = self.send_rules.get(&target.key);
        let timed_mute = rules.and_then(|r| {
            let until = r.ban_until?;
            let current = now();
            (!r.send_messages && until > current).then(|| format_ban_until(until, current))
        });
        match target.locked() {
            Some(Locked::ReadOnly(_)) if timed_mute.is_some() => Some(Locked::ReadOnly(timed_mute.unwrap())),
            Some(locked) => Some(locked),
            None => timed_mute.map(Locked::ReadOnly).or_else(|| {
                rules.filter(|r| !r.send_messages).map(|_| {
                    Locked::ReadOnly(format!("You can read {} but not post in it.", target.title))
                })
            }),
        }
    }

    fn ensure_slowmode_timer(&mut self, cx: &mut Context<Self>) {
        if self.slowmode_wait() == 0 {
            self.slowmode_timer = None;
            return;
        }
        if self.slowmode_timer.is_some() {
            return;
        }
        self.slowmode_timer = Some(cx.spawn(async move |this, cx| loop {
            cx.background_executor().timer(Duration::from_secs(1)).await;
            let keep = this.update(cx, |this, cx| {
                let remaining = this.slowmode_wait();
                cx.notify();
                if remaining == 0 {
                    this.slowmode_timer = None;
                    false
                } else {
                    true
                }
            });
            if !matches!(keep, Ok(true)) {
                return;
            }
        }));
    }

    fn controls(&self) -> Controls {
        match &self.target {
            Some(target) => {
                let mut c = controls(&target.can, self.editing.is_some());
                // An effect plays in a private chat only.
                c.effects = c.effects && target.kind == ConversationKind::Direct;
                if target.can.edit_media && target.can.max_file_bytes > 0 && self.editing.as_ref().is_some_and(|e| e.has_media) {
                    c.attach = true;
                }
                match self.send_rules.get(&target.key) {
                    Some(rules) => c.apply_rules(rules),
                    None => c,
                }
            }
            None => Controls::default(),
        }
    }

    /// Points the composer at a conversation. Another conversation swaps the draft: what was
    /// typed here is saved and waits for the next visit. `stored` is the draft on the
    /// conversation's row, which is what a conversation not visited before opens with.
    fn aim(&mut self, target: Target, stored: &str, cx: &mut Context<Self>) {
        let formatted = supports_formatting(target.key.network).then_some(target.key.network);
        let media_rev = self.hub.media_rev();
        let media_changed = media_rev != self.media_seen;
        if media_changed {
            self.media_seen = media_rev;
        }
        if self.target.as_ref() == Some(&target) && self.offered == stored {
            self.input.update(cx, |input, cx| input.set_format_network(formatted, cx));
            if media_changed && self.list.is_some() {
                cx.notify();
            }
            return;
        }
        let moved = self.target.as_ref().map(|old| &old.key) != Some(&target.key);
        let renamed = self.target.as_ref().map(|old| &old.title) != Some(&target.title);
        if moved {
            self.leave(cx);
            // Typing in the composer that just owned this conversation wins.
            // What this one parked when it left is the fallback, then the row.
            let handed = self.take_incoming(&target.key);
            let draft = draft_on_open(handed, self.drafts.get(&target.key).cloned(), stored);
            self.saved = draft_text(&draft.text);
            self.offered = stored.to_owned();
            self.touched = false;
            let (draft, edit) = Handoff::take(&target.key, draft, &mut self.parked_edits).resume();
            self.sending = edit.as_ref().is_some_and(|edit| edit.pending.is_some()) || self.unanswered.contains_key(&target.key);
            self.editing = edit;
            self.set_field(&draft, cx);
            self.tray = draft.files;
            self.reply = draft.reply;
            self.caption = self.scan_caption_for(&target.key).or(draft.note);
            self.joining = false;
            self.undo_join = None;
            self.no_preview = false;
            self.importance = protocol::Importance::Normal;
            self.broadcast = false;
            self.effect = None;
            self.actions_menu = false;
            self.mic_menu = false;
            self.subject_open = !draft.subject.trim().is_empty();
            self.armed = None;
            self.paid_confirmed = None;
            self.slowmode_timer = None;
            self.commands.clear();
            self.menu_label.clear();
            self.menu_url.clear();
            self.slash_closed = None;
            self.slash_at = 0;
            self.bot_confirm = None;
            self.keyboard_hint = None;
            self.used_keyboard = None;
            self.focus_next = true;
            picker::emoji::set_account(Some(&target.key.account()));
            if live() && target.link == Link::Connected {
                let key = target.key.clone();
                let this = cx.weak_entity();
                ask_later(cx, Request::SendRules { conversation: key.clone() }, move |answer, cx| {
                    if let Ok(Response::SendRules { conversation, rules }) = answer {
                        let _ = this.update(cx, |this, cx| {
                            this.send_rules.insert(conversation, rules);
                            this.ensure_slowmode_timer(cx);
                            cx.notify();
                        });
                    }
                });
            }
        } else if self.offered != stored {
            // The row was read after the conversation opened: its draft is still wanted if
            // nothing has been typed in the meantime.
            let late = !self.touched && self.editing.is_none() && self.input.read(cx).text().is_empty() && !stored.is_empty();
            self.offered = stored.to_owned();
            if late {
                self.saved = stored.to_owned();
                self.set_field(&Draft { text: stored.to_owned(), ..Draft::default() }, cx);
            }
        }
        if moved || renamed {
            let hint = placeholder_for(&target, self.thread, self.reply.is_some());
            self.input.update(cx, |input, cx| {
                input.set_placeholder(hint);
                cx.notify();
            });
        }
        let silent = controls(&target.can, false).silent;
        self.input.update(cx, |input, cx| {
            input.set_alt_submits(silent);
            input.set_format_network(formatted, cx);
        });
        self.maybe_fetch_peer_away(&target, cx);
        self.target = Some(target);
        self.schedule_slowmode_tick(cx);
        if moved {
            self.ensure_slowmode_timer(cx);
            self.load_bot_menu(cx);
        }
        cx.notify();
    }

    fn maybe_fetch_peer_away(&mut self, target: &Target, cx: &mut Context<Self>) {
        if target.kind != ConversationKind::Direct
            || target.link != Link::Connected
            || !live()
            || !(target.key.network == Network::Teams || target.can.out_of_office)
        {
            return;
        }
        let Some(peer_id) = target.peer.as_deref().filter(|id| !id.is_empty()) else {
            return;
        };
        let peer_key = Key::new(&target.key.account(), peer_id);
        if self.peer_away.get(&peer_key).is_some_and(|(at, _)| at.elapsed() < PEER_AWAY_TTL) {
            return;
        }
        if !self.peer_away_asked.insert(peer_key.clone()) {
            return;
        }
        let this = cx.weak_entity();
        let asked_key = peer_key.clone();
        let gen = self.peer_away_gen.get(&peer_key).copied().unwrap_or(0);
        ask_later(cx, Request::Profile { person: peer_key, space: None }, move |answer, cx| {
            let _ = this.update(cx, |this, cx| {
                if this.peer_away_gen.get(&asked_key).copied().unwrap_or(0) != gen {
                    return;
                }
                this.peer_away_asked.remove(&asked_key);
                if let Ok(Response::Profile { profile }) = answer {
                    let away = (!profile.away.is_empty()).then_some((profile.away, profile.away_until));
                    this.peer_away.insert(asked_key, (Instant::now(), away));
                    cx.notify();
                }
            });
        });
    }

    fn bump_peer_away(&mut self, person: &Key) {
        let entry = self.peer_away_gen.entry(person.clone()).or_insert(0);
        *entry = entry.wrapping_add(1);
    }

    fn forget_peer_away_account(&mut self, account: &AccountKey, cx: &mut Context<Self>) {
        let mut keys: HashSet<Key> = self.peer_away.keys().filter(|key| key.account() == *account).cloned().collect();
        keys.extend(self.peer_away_asked.iter().filter(|key| key.account() == *account).cloned());
        for key in &keys {
            self.bump_peer_away(key);
        }
        let had = self.peer_away.keys().any(|key| key.account() == *account);
        self.peer_away.retain(|key, _| key.account() != *account);
        self.peer_away_asked.retain(|key| key.account() != *account);
        if had {
            cx.notify();
        }
        if let Some(target) = self.target.take() {
            if target.key.account() == *account {
                self.maybe_fetch_peer_away(&target, cx);
            }
            self.target = Some(target);
        }
    }

    fn forget_peer_away_person(&mut self, person: &Key, cx: &mut Context<Self>) {
        self.bump_peer_away(person);
        self.peer_away_asked.remove(person);
        let had = self.peer_away.remove(person).is_some();
        if had {
            cx.notify();
        }
        if let Some(target) = self.target.take() {
            if target.peer.as_deref().is_some_and(|id| Key::new(&target.key.account(), id) == *person) {
                self.maybe_fetch_peer_away(&target, cx);
            }
            self.target = Some(target);
        }
    }

    fn slowmode_left(&self) -> u32 {
        self.target
            .as_ref()
            .map_or(0, |target| slowmode_remaining(target.slowmode_until, now()))
    }

    /// True while a non-exempt account is still inside its slowmode cooldown.
    fn slowmode_blocks(&self) -> bool {
        let exempt = self.target.as_ref().is_some_and(|target| target.rights.slowmode_exempt);
        !exempt && self.slowmode_left() > 0
    }

    /// Runs a 1-second repaint ticker only while a slowmode countdown is active. Never auto-sends.
    fn schedule_slowmode_tick(&mut self, cx: &mut Context<Self>) {
        if self.slowmode_left() == 0 {
            self.discord_slowmode_timer = None;
            return;
        }
        if self.discord_slowmode_timer.is_some() {
            return;
        }
        self.discord_slowmode_timer = Some(cx.spawn(async move |this, cx| loop {
            cx.background_executor().timer(Duration::from_secs(1)).await;
            let keep = this.update(cx, |this, cx| {
                let left = this.slowmode_left();
                let _ = this.shell.update(cx, |_, cx| cx.notify());
                cx.notify();
                if left == 0 {
                    this.discord_slowmode_timer = None;
                    false
                } else {
                    true
                }
            });
            if !matches!(keep, Ok(true)) {
                return;
            }
        }));
    }

    fn load_bot_menu(&mut self, cx: &mut Context<Self>) {
        let Some(target) = self.target.clone() else {
            return;
        };
        if !target.bot || target.key.network != Network::Telegram {
            return;
        }
        let key = target.key.clone();
        let this = cx.weak_entity();
        ask_later(cx, Request::GetBotMenu { conversation: key }, move |answer, cx| {
            let _ = this.update(cx, |this, cx| {
                let Ok(Response::BotMenu { conversation, menu }) = answer else {
                    return;
                };
                if this.target.as_ref().is_some_and(|target| target.key == conversation) {
                    this.commands = menu.commands;
                    this.menu_label = menu.menu_label;
                    this.menu_url = menu.menu_url;
                    this.sync_slash_keys(cx);
                    cx.notify();
                }
            });
        });
    }

    fn slash_query(&self, cx: &App) -> Option<String> {
        let rest = self.input.read(cx).text().strip_prefix('/')?;
        if rest.chars().any(char::is_whitespace) {
            return None;
        }
        Some(rest.to_owned())
    }

    fn slash_rows(&self, query: &str) -> Vec<BotCommand> {
        let query = query.trim_start_matches('/').to_ascii_lowercase();
        self.commands
            .iter()
            .filter(|cmd| query.is_empty() || cmd.command.to_ascii_lowercase().starts_with(&query))
            .take(8)
            .cloned()
            .collect()
    }

    fn slash_open(&self, cx: &App) -> bool {
        if self.editing.is_some() {
            return false;
        }
        let Some(query) = self.slash_query(cx) else {
            return false;
        };
        self.slash_closed.as_deref() != Some(query.as_str()) && !self.slash_rows(&query).is_empty()
    }

    /// Return and the arrows belong to the command list while it has a row.
    fn sync_slash_keys(&mut self, cx: &mut Context<Self>) {
        if self.list.is_some() || self.colon.is_some() {
            return;
        }
        let open = self.slash_open(cx);
        if open {
            let n = self.slash_rows(&self.slash_query(cx).unwrap_or_default()).len();
            if n == 0 || self.slash_at >= n {
                self.slash_at = 0;
            }
        }
        self.input.update(cx, |input, _| input.set_list_open(open));
    }

    fn highlighted_slash(&self, cx: &App) -> Option<String> {
        if !self.slash_open(cx) {
            return None;
        }
        let query = self.slash_query(cx)?;
        self.slash_rows(&query).get(self.slash_at).map(|cmd| cmd.command.clone())
    }

    fn accept_slash(&mut self, command: String, cx: &mut Context<Self>) {
        self.slash_closed = Some(command.clone());
        let text = format!("/{command}");
        self.input.update(cx, |input, cx| input.set_text(&text, cx));
        self.input.update(cx, |input, _| input.set_list_open(false));
        self.follow_text(cx);
        self.send(false, cx);
    }

    fn open_bot_url(&self, url: &str, window: &mut Window, cx: &mut Context<Self>) {
        if !(url.starts_with("https://") || url.starts_with("http://")) {
            return;
        }
        let url = url.to_owned();
        let _ = self.shell.update(cx, |shell, cx| shell.open_pane_link(&url, window, cx));
    }

    fn note_keyboard_hint(&mut self, hint: Option<String>, cx: &mut Context<Self>) {
        if self.keyboard_hint == hint {
            return;
        }
        self.keyboard_hint = hint.clone();
        let target = self.target.clone();
        let thread = self.thread;
        let replying = self.reply.is_some();
        let this = cx.weak_entity();
        cx.defer(move |cx| {
            let _ = this.update(cx, |this, cx| {
                let shown = hint.filter(|hint| !hint.is_empty()).unwrap_or_else(|| {
                    target.as_ref().map(|target| placeholder_for(target, thread, replying)).unwrap_or_default()
                });
                this.input.update(cx, |input, cx| {
                    input.set_placeholder(shown);
                    cx.notify();
                });
            });
        });
    }

    fn shown_keyboard(&self, cx: &App) -> Option<(String, ReplyKeyboard)> {
        let target = self.target.as_ref()?;
        if target.key.network != Network::Telegram {
            return None;
        }
        let shell = self.shell.upgrade()?;
        let found = shell.read(cx).bot_reply_keyboard(&target.key, cx)?;
        if self.used_keyboard.as_ref().is_some_and(|(key, id)| key == &target.key && id == &found.0) {
            return None;
        }
        Some(found)
    }

    fn press_bot_key(&mut self, key: BotKey, message_id: String, single_use: bool, window: &mut Window, cx: &mut Context<Self>) {
        match key.kind {
            BotKeyKind::Url => {
                if let Some(url) = key.url.clone() {
                    self.open_bot_url(&url, window, cx);
                }
                if single_use {
                    self.mark_keyboard(message_id);
                }
            }
            // What cannot be shared is said at once, never after asking for consent to it.
            BotKeyKind::Peer => {
                self.caption = Some(("Picking a chat for a bot is not supported here yet. Use Telegram for this button.".to_owned(), Tone::Note));
                cx.notify();
            }
            BotKeyKind::Location if protocol::location::provider().is_none() => {
                self.caption = Some(("This device has no location to share. Send the bot a place from the attach menu.".to_owned(), Tone::Note));
                cx.notify();
            }
            BotKeyKind::Phone | BotKeyKind::Location => {
                self.bot_confirm = Some(BotAsk { kind: key.kind, message_id, single_use });
                cx.notify();
            }
            BotKeyKind::Text => {
                self.mark_keyboard_if(message_id, single_use);
                self.input.update(cx, |input, cx| input.set_text(&key.text, cx));
                self.follow_text(cx);
                self.send(false, cx);
            }
        }
    }

    fn mark_keyboard_if(&mut self, message_id: String, single_use: bool) {
        if single_use {
            self.mark_keyboard(message_id);
        }
    }

    fn mark_keyboard(&mut self, message_id: String) {
        if let Some(key) = self.target.as_ref().map(|target| target.key.clone()) {
            self.used_keyboard = Some((key, message_id));
        }
    }

    fn confirm_bot_share(&mut self, cx: &mut Context<Self>) {
        let Some(ask) = self.bot_confirm.take() else {
            return;
        };
        let Some(target) = self.target.clone() else {
            return;
        };
        self.mark_keyboard_if(ask.message_id, ask.single_use);
        match ask.kind {
            BotKeyKind::Phone => {
                let this = cx.weak_entity();
                ask_later(cx, Request::SharePhone { conversation: target.key }, move |answer, cx| {
                    let _ = this.update(cx, |this, cx| {
                        let detail = match answer {
                            Ok(Response::Error { detail, .. }) => Some(detail),
                            Err(err) => Some(err.to_string()),
                            _ => None,
                        };
                        if let Some(detail) = detail {
                            this.caption = Some((detail, Tone::Refused));
                            cx.notify();
                        }
                    });
                });
            }
            BotKeyKind::Location => match protocol::location::provider().map(|provider| provider.current_location()) {
                Some(Ok(point)) => {
                    let this = cx.weak_entity();
                    let client_id = format!("loc{}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis());
                    ask_later(cx, Request::SendLocation { conversation: target.key, client_id, point, reply_to: None }, move |answer, cx| {
                        let _ = this.update(cx, |this, cx| {
                            let detail = match answer {
                                Ok(Response::Error { detail, .. }) => Some(detail),
                                Err(err) => Some(err.to_string()),
                                _ => None,
                            };
                            if let Some(detail) = detail {
                                this.caption = Some((detail, Tone::Refused));
                                cx.notify();
                            }
                        });
                    });
                }
                Some(Err(why)) => self.caption = Some((why, Tone::Refused)),
                None => {}
            },
            BotKeyKind::Peer | BotKeyKind::Text | BotKeyKind::Url => {}
        }
        cx.notify();
    }

    fn bot_strip(&mut self, target: &Target, _window: &mut Window, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        if target.key.network != Network::Telegram {
            return None;
        }
        if let Some(ask) = self.bot_confirm.as_ref() {
            let words = match ask.kind {
                BotKeyKind::Phone => "Share your phone number with this bot?",
                BotKeyKind::Location => "Share your location with this bot?",
                BotKeyKind::Peer => "Share a chat with this bot?",
                BotKeyKind::Text | BotKeyKind::Url => "Send this?",
            };
            let row = div()
                .mt(px(8.))
                .flex()
                .items_center()
                .gap(px(8.))
                .child(div().flex_1().min_w_0().type_small().child(words))
                .child(button("bot-share", ButtonKind::Primary, "Share").on_click(cx.listener(|this, _, _, cx| this.confirm_bot_share(cx))))
                .child(button("bot-share-cancel", ButtonKind::Secondary, "Cancel").on_click(cx.listener(|this, _, _, cx| {
                    this.bot_confirm = None;
                    cx.notify();
                })));
            return Some(row.into_any_element());
        }
        let mut column = div().flex().flex_col().gap(px(6.));
        let mut any = false;
        if target.bot && self.shell.upgrade().is_some_and(|shell| shell.read(cx).bot_can_start(&target.key, cx)) {
            any = true;
            column = column.child(
                button("bot-start", ButtonKind::Primary, "Start").on_click(cx.listener(|this, _, _, cx| {
                    let Some(key) = this.target.as_ref().map(|target| target.key.clone()) else {
                        return;
                    };
                    let _ = this.shell.update(cx, |shell, cx| shell.start_bot(key, String::new(), cx));
                })),
            );
        }
        if let Some(url) = http_menu(&self.menu_url) {
            any = true;
            let label: gpui::SharedString = if self.menu_label.is_empty() { "Menu".into() } else { self.menu_label.clone().into() };
            let url = url.to_owned();
            column = column.child(button("bot-menu", ButtonKind::Secondary, label).on_click(cx.listener(move |this, _, window, cx| {
                let url = url.clone();
                this.open_bot_url(&url, window, cx);
            })));
        }
        if let Some((message_id, board)) = self.shown_keyboard(cx) {
            any = true;
            let hint = board.placeholder.clone().filter(|_| self.input.read(cx).text().is_empty());
            self.note_keyboard_hint(hint, cx);
            let single_use = board.single_use;
            let mut keys = div().flex().gap(px(6.)).when(board.resize, |row| row.flex_wrap());
            for (row_ix, row) in board.rows.iter().enumerate() {
                for (col, key) in row.iter().enumerate() {
                    let pressed = key.clone();
                    let id = message_id.clone();
                    keys = keys.child(button(("bot-key", row_ix * 8 + col), ButtonKind::Secondary, key.text.clone()).on_click(cx.listener(
                        move |this, _, window, cx| {
                            this.press_bot_key(pressed.clone(), id.clone(), single_use, window, cx);
                        },
                    )));
                }
            }
            column = column.child(keys);
        } else if self.keyboard_hint.is_some() {
            self.note_keyboard_hint(None, cx);
        }
        any.then(|| column.mt(px(8.)).into_any_element())
    }

    /// Keep an unfinished edit apart from the normal draft. A refusal may arrive
    /// while this composer is already sending something in a different chat.
    fn leave(&mut self, cx: &mut Context<Self>) {
        self.pending_action = None;
        if let Some(mut edit) = self.editing.take() {
            self.follow_text(cx);
            let revision = Draft {
                text: self.input.read(cx).text().to_owned(),
                tokens: self.tokens.clone(),
                files: std::mem::take(&mut self.tray),
                note: self.caption.take(),
                ..Draft::default()
            };
            self.set_field(&edit.stash, cx);
            self.tray = std::mem::take(&mut edit.stash.files);
            self.reply = edit.reply.take();
            edit.stash = Draft::default();
            if let Some(target) = &self.target {
                self.parked_edits.insert(target.key.clone(), (edit, revision));
            }
        }
        self.save_draft(cx);
        self.send_menu = false;
        self.actions_menu = false;
        self.phone_format_open = false;
        self.mic_menu = false;
        self.subject_open = false;
        self.schedule_day = None;
        self.schedule_at = None;
        self.draft_timer = None;
        self.thread_composer = None;
        self.thread_settings = None;
        self.close_picker(cx);
        self.chip_menu = None;
        self.alt_for = None;
        let files = std::mem::take(&mut self.tray);
        let Some(old) = self.target.as_ref().map(|old| old.key.clone()) else {
            return;
        };
        let draft = Draft { text: draft_text(self.input.read(cx).text()), subject: self.subject.read(cx).text().trim().to_owned(), tokens: self.tokens.clone(), files,
            note: self.caption.clone(), reply: self.reply.take(), };
        self.remember(old, draft);
    }

    /// The draft this composer holds for `key`. The field, when it is aimed
    /// there, including keystrokes the quiet timer has not saved yet.
    fn held_draft(&self, key: &Key, cx: &App) -> Option<Draft> {
        if self.target.as_ref().is_some_and(|target| target.key == *key) {
            if let Some(editing) = &self.editing {
                return Some(editing.stash.clone());
            }
            return Some(Draft {
                text: draft_text(self.input.read(cx).text()),
                subject: self.subject.read(cx).text().trim().to_owned(),
                tokens: self.tokens.clone(),
                files: self.tray.clone(),
                note: self.caption.clone(),
                reply: self.reply.clone(),
            });
        }
        self.drafts.get(key).cloned()
    }

    fn aimed_at(&self, key: &Key) -> bool {
        self.target.as_ref().is_some_and(|target| target.key == *key)
    }

    /// Writes the field to chatd when this composer is aimed at `key`, and
    /// drops the quiet timer so a later drop cannot cancel the save.
    fn flush_aimed(&mut self, key: &Key, cx: &mut Context<Self>) {
        if self.editing.is_some() || self.target.as_ref().is_none_or(|target| target.key != *key) {
            return;
        }
        self.save_draft(cx);
        self.draft_timer = None;
    }

    fn take_incoming(&mut self, key: &Key) -> Option<Draft> {
        // Keep one copy while parked so conversion and scan results survive the next aim.
        self.incoming.take_if(|incoming| incoming == key)?;
        self.drafts.get(key).cloned()
    }

    /// Parks `draft` as what the next aim shows. A draft this composer
    /// remembered when it left loses.
    fn offer_draft(&mut self, key: Key, draft: Draft) {
        self.incoming = Some(key.clone());
        self.remember(key, draft);
    }

    /// The composer that owns `key` now shows `draft`, in the field when it
    /// is already aimed there.
    fn accept_draft(&mut self, key: Key, mut handoff: Handoff, cx: &mut Context<Self>) {
        if let Some(id) = handoff.pending_file.take() {
            self.pending_files.insert(key.clone(), id);
        }
        for out in handoff.scans.drain(..) {
            self.held_files.insert(out.client_id.clone(), out);
        }
        let unanswered = handoff.unanswered.take();
        let sending = unanswered.is_some();
        if let Some(id) = unanswered {
            self.unanswered.insert(key.clone(), id);
        }
        // One recording exists at a time, so what this one had is an older note's.
        if let Some(note) = handoff.note.take() {
            self.note = Some(note);
        }
        if let Some(held) = handoff.held_voice.take() {
            self.held_voice = Some(held);
        }
        let showing = self.editing.is_none() && self.aimed_at(&key);
        if !showing {
            let draft = handoff.install(&key, &mut self.parked_edits);
            self.offer_draft(key, draft);
            return;
        }
        self.remember(key, handoff.draft.clone());
        self.pending_action = None;
        self.incoming = None;
        self.saved = draft_text(&handoff.draft.text);
        self.offered = self.saved.clone();
        let (draft, edit) = handoff.resume();
        self.sending = sending || edit.as_ref().is_some_and(|edit| edit.pending.is_some());
        self.editing = edit;
        self.set_field(&draft, cx);
        self.tray = draft.files;
        self.reply = draft.reply;
        self.caption = draft.note;
        self.touched = true;
        self.draft_timer = None;
        cx.notify();
    }

    /// Saves the field and returns the draft, files and reply included, so
    /// another composer can show it after this one is dropped.
    fn release_draft(&mut self, key: &Key, cx: &mut Context<Self>) -> Option<Handoff> {
        if self.aimed_at(key) && self.pending_action.take().is_some() {
            self.sending = false;
            self.schedule_at = None;
        }
        if self.aimed_at(key) && self.editing.is_some() {
            self.leave(cx);
            self.target = None;
            self.sending = false;
        } else {
            self.flush_aimed(key, cx);
        }
        let draft = self.held_draft(key, cx)?;
        let mut handoff = Handoff::take(key, draft, &mut self.parked_edits);
        handoff.unanswered = self.unanswered.remove(key);
        if handoff.unanswered.is_some() && self.aimed_at(key) {
            self.sending = false;
        }
        if handoff.draft.files.iter().any(|chip| rec::holds_the_note(&self.note, chip)) {
            handoff.note = self.note.take();
        }
        handoff.held_voice = self.held_voice.take_if(|(held, ..)| held == key);
        handoff.pending_file = self.pending_files.remove(key);
        for id in self.held_scan_ids(key) {
            if let Some(out) = self.held_files.remove(&id) {
                handoff.scans.push(out);
            }
        }
        Some(handoff)
    }

    fn remember(&mut self, key: Key, draft: Draft) {
        if self.drafts.insert(key.clone(), draft).is_none() {
            self.draft_order.push_back(key);
            if self.draft_order.len() > DRAFTS {
                if let Some(oldest) = self.draft_order.pop_front() {
                    if let Some((_, revision)) = self.parked_edits.remove(&oldest) {
                        delete_later(revision.files.iter().flat_map(Staged::made).collect());
                    }
                    // A draft dropped takes the files made for it.
                    if let Some(dropped) = self.drafts.remove(&oldest) {
                        delete_later(dropped.files.iter().flat_map(Staged::made).collect());
                    }
                }
            }
        }
    }

    /// Puts another text in the field. Not an edit: no draft is saved and nobody is told.
    fn set_field(&mut self, draft: &Draft, cx: &mut Context<Self>) {
        self.tokens = draft.tokens.clone();
        self.seen = draft.text.clone();
        let highlights = self.tokens.iter().map(|token| token.range.clone()).collect();
        self.input.update(cx, |input, cx| {
            input.set_text(&draft.text, cx);
            input.set_highlights(highlights, cx);
        });
        self.subject.update(cx, |input, cx| input.set_text(&draft.subject, cx));
        self.close_list(cx);
        self.dismissed = None;
        self.colon_dismissed = None;
    }

    /// Brings the tokens up to the text as it is now.
    fn follow_text(&mut self, cx: &mut Context<Self>) {
        let text = self.input.read(cx).text().to_owned();
        if text != self.seen {
            mention::shift(&mut self.tokens, &self.seen, &text);
            self.seen = text;
        }
        let highlights = self.tokens.iter().map(|token| token.range.clone()).collect();
        self.input.update(cx, |input, cx| input.set_highlights(highlights, cx));
    }

    /// Stores the draft with chatd and tells the sidebar, when it differs from what is stored.
    /// Edit mode is not a draft: the text being edited is never saved as one.
    fn save_draft(&mut self, cx: &mut Context<Self>) {
        let Some(key) = self.target.as_ref().map(|target| target.key.clone()) else {
            return;
        };
        if self.editing.is_some() {
            return;
        }
        let text = draft_text(self.input.read(cx).text());
        self.store_draft(key, text, cx);
    }

    fn store_draft(&mut self, key: Key, text: String, cx: &mut Context<Self>) {
        let here = self.target.as_ref().is_some_and(|target| target.key == key);
        if (here && text == self.saved) || !live() {
            return;
        }
        if here {
            self.saved = text.clone();
        }
        ask_later(cx, Request::SetDraft { conversation: key.clone(), text: text.clone() }, |_, _| {});
        self.shell_later(cx, move |shell, cx| shell.draft_changed(&key, &text, cx));
    }

    fn typed(&mut self, cx: &mut Context<Self>) {
        self.hub.watch_input(cx);
        self.follow_text(cx);
        self.touched = true;
        self.caption = None;
        // Any edit disarms the large-ping confirm and paid-message confirm.
        self.armed = None;
        self.paid_confirmed = None;
        self.look_up(cx);
        self.sync_slash_keys(cx);
        cx.notify();
        let Some(target) = &self.target else {
            return;
        };
        if self.editing.is_some() || !live() {
            return;
        }
        // Rescheduled by each key: the old timer is dropped with its task.
        self.draft_timer = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(DRAFT_QUIET).await;
            let _ = this.update(cx, |this, cx| this.save_draft(cx));
        }));
        let network = target.key.network;
        if target.link != Link::Connected || !sends_typing(&target.key.account()) || self.input.read(cx).text().trim().is_empty() {
            return;
        }
        let recently = self
            .told_typing
            .as_ref()
            .is_some_and(|(key, at)| *key == target.key && at.elapsed() < typing_interval(network));
        if recently {
            return;
        }
        self.told_typing = Some((target.key.clone(), Instant::now()));
        ask_later(cx, Request::Typing { conversation: target.key.clone(), activity: protocol::Compose::Typing }, |_, _| {});
    }

    /// Escape: the first that applies. It never clears what was typed.
    fn escape(&mut self, cx: &mut Context<Self>) {
        let app_slash = self.app_slash.take();
        if self.slash_open(cx) {
            self.slash_closed = self.slash_query(cx);
            self.input.update(cx, |input, _| input.set_list_open(false));
            cx.notify();
            return;
        }
        let slash = self.slash.take();
        let list = self.list.take();
        let colon = self.colon.take();
        self.close_list(cx);
        // A list with no row was never on screen, so Escape is not spent on it.
        if app_slash.is_some_and(|s| !s.is_empty()) {
            self.app_slash_dismissed = true;
        } else if slash.is_some_and(|slash| !slash.rows.is_empty()) {
            self.slash_dismissed = true;
        } else if let Some(list) = list.filter(|list| !list.rows.is_empty()) {
            self.dismissed = Some(list.trigger.start);
        } else if let Some(colon) = colon.filter(|colon| !colon.cells.is_empty()) {
            self.colon_dismissed = Some(colon.trigger.start);
        } else if self.armed.take().is_some() || self.paid_confirmed.take().is_some() {
            self.caption = None;
            self.schedule_at = None;
        } else if self.chip_menu.take().is_some() || self.send_menu || self.actions_menu || self.mic_menu {
            self.send_menu = false;
            self.actions_menu = false;
            self.mic_menu = false;
            self.schedule_day = None;
        } else if self.phone_format_open && crate::gui::phone::active() {
            self.phone_format_open = false;
        } else if self.poll_composer.take().is_some()
            || self.location_composer.take().is_some()
            || self.thread_composer.take().is_some()
            || self.thread_settings.take().is_some()
        {
            // Closed inline composer panel.
        } else if self.editing.is_some() {
            self.end_edit(cx);
        } else if self.reply.take().is_some() {
            self.refresh_placeholder(cx);
        } else {
            // Nothing of the composer's own is up: the next step of the ladder is the window's
            // (a thread, a card), and the composer keeps its focus.
            let shell = self.shell.clone();
            cx.defer(move |cx| {
                let _ = shell.update(cx, |shell, cx| shell.composer_escaped(cx));
            });
        }
        cx.notify();
    }

    // Sending.

    /// Return, or Option-Return for `silent`. A time kept in `schedule_at` is the moment the
    /// network sends it; an ordinary Return leaves that unset. chatd answers as soon as the
    /// message is stored as pending, and the row comes from that; the text and chips leave
    /// only then, so a refused send loses nothing. A text send while the link is offline is
    /// stored by chatd. A refusal (signed out, or a file) stays here: text is held for a
    /// minute, and files wait in the tray.
    pub fn send(&mut self, silent: bool, cx: &mut Context<Self>) {
        // Return on an open command list sends that command. The list is closed first, so this
        // does not ask the list again.
        if let Some(command) = self.highlighted_slash(cx) {
            self.slash_closed = Some(command.clone());
            let text = format!("/{command}");
            self.input.update(cx, |input, cx| input.set_text(&text, cx));
            self.input.update(cx, |input, _| input.set_list_open(false));
            self.follow_text(cx);
        }
        let Some(target) = self.target.clone() else {
            self.schedule_at = None;
            return;
        };
        // A member count for a broadcast is already in flight. Leave the chosen time for it.
        if self.sending {
            return;
        }
        if self.scan_blocks(&target.key) || self.locked_for(&target).is_some() {
            self.schedule_at = None;
            return;
        }
        // An unavailable replacement must not silently become a caption-only edit.
        // The caption below the card follows the live tray, including conversions.
        if attach::blocking_chip(&self.tray).is_some() {
            self.schedule_at = None;
            self.send_menu = false;
            cx.notify();
            return;
        }
        if self.editing.is_some() {
            self.schedule_at = None;
            self.save_edit(&target, cx);
            return;
        }
        // A whole-message `+:name:` shortcut reacts to the newest message here instead of
        // posting the text. It is not a message, so slow mode and send options do not apply.
        // Anything staged in the tray stays staged. A reply or a scheduled send names its own
        // message or time, so there the text is a message.
        let text = self.input.read(cx).text().to_owned();
        let plain = self.reply.is_none() && self.schedule_at.is_none();
        if let Some(emoji) = protocol::reaction_shortcut(&text).filter(|_| plain) {
            self.react_shortcut(target, emoji.to_owned(), text, cx);
            return;
        }
        if self.slowmode_blocks() {
            self.schedule_at = None;
            self.schedule_slowmode_tick(cx);
            cx.notify();
            return;
        }
        if self.schedule_at.is_none() {
            let wait = self.slowmode_wait();
            if wait > 0 {
                self.caption = Some((format!("Slow mode is on. You can send again in {}.", format_countdown(wait)), Tone::Note));
                self.ensure_slowmode_timer(cx);
                cx.notify();
                return;
            }
        }
        self.follow_text(cx);
        self.send_menu = false;
        self.actions_menu = false;
        self.mic_menu = false;
        self.schedule_day = None;
        let field = self.input.read(cx).text().to_owned();
        if field.trim().is_empty() && self.tray.is_empty() {
            if self.schedule_at.take().is_some() {
                self.caption = Some(("Write a message to schedule.".to_owned(), Tone::Refused));
                cx.notify();
            }
            return;
        }
        if !live() {
            self.schedule_at = None;
            return;
        }
        if field.trim_start().starts_with('/') {
            let matched = self
                .app_commands
                .get(&target.key)
                .and_then(|cmds| slash::parse_invocation(&field, cmds))
                .map(|(cmd, args)| (cmd.clone(), args));
            if let Some((cmd, arguments)) = matched {
                self.schedule_at = None;
                self.run_slash_command(target.key.clone(), cmd, arguments, cx);
                return;
            }
        }
        let network = target.key.network;
        let emoticons = super::app::prefs::choices().emoticons;
        let (wired, mention_spans) = length::wire_with_spans(&field, &self.tokens, &target.can, emoticons);
        let Some(as_file) = self.stage_over_limit(&field, &wired, &target, cx) else {
            return;
        };
        let confirmed = self.armed.as_ref().is_some_and(|armed| *armed == field);
        // A role or user group reaches people no count here says: it always asks first.
        let mut roles: Vec<String> = Vec::new();
        for token in self.tokens.iter().filter(|token| token.kind == mention::Kind::Role) {
            if field.get(token.range.clone()) == Some(token.label.as_str()) && !roles.contains(&token.label) {
                roles.push(token.label.clone());
            }
        }
        let broadcast = !as_file && niceties::broadcast(&field, network).is_some();
        if !as_file && !confirmed && (broadcast || !roles.is_empty()) {
            let count = match (broadcast, self.counts.get(&target.key).copied()) {
                (false, _) => None,
                (true, None) => {
                    self.count_members(&target.key, silent, cx);
                    return;
                }
                (true, Some((members, online))) => niceties::needs_confirm(&field, network, members, online),
            };
            if let Some(words) = niceties::confirm_words(count, &self.place(), &roles) {
                self.arm(field, words, cx);
                return;
            }
        }
        self.armed = None;
        let paid_stars = self
            .current_send_rules()
            .and_then(|rules| rules.paid_stars)
            .filter(|&stars| stars > 0);
        let allow_paid_stars = if let Some(stars) = paid_stars {
            let paid_ok = self.paid_confirmed.as_ref().is_some_and(|(k, text)| *k == target.key && *text == field);
            if !paid_ok {
                self.paid_confirmed = Some((target.key.clone(), field));
                self.caption = Some((
                    format!("Sending here costs {stars} Telegram Stars. Press Send again to confirm."),
                    Tone::Warning,
                ));
                cx.notify();
                return;
            }
            self.paid_confirmed = None;
            Some(stars)
        } else {
            self.paid_confirmed = None;
            None
        };
        let controls = self.controls();
        let hosts = niceties::link_hosts(&field);
        let reply_to = self.reply.as_ref().map(|reply| reply.id.clone());
        let mut files: Vec<OutgoingFile> = self.tray.iter().filter_map(Staged::outgoing).collect();
        let voice = rec::sent_as(&self.note, &files);
        let voice_chip = voice.as_ref().and_then(|_| {
            let rec = self.note.clone()?;
            let chip = self.tray.iter().find(|chip| rec::holds_the_note(&self.note, chip)).cloned()?;
            Some((rec, chip))
        });
        let video = rec::sent_video(&self.note, &files);
        if let Some(note) = &video {
            if let Some(file) = files.first_mut() {
                file.as_file = false;
                file.media = Some(protocol::OutgoingMedia {
                    duration_ms: Some(note.duration),
                    width: Some(note.side),
                    height: Some(note.side),
                    thumb: self.note.as_ref().and_then(|recording| recording.frame.clone()),
                    ..protocol::OutgoingMedia::default()
                });
            }
        }
        let chosen = self.schedule_at.take();
        let schedule = match schedule::for_send(controls.schedule, chosen, now()) {
            Ok(at) => at,
            Err(why) => {
                self.caption = Some((why.to_owned(), Tone::Refused));
                cx.notify();
                return;
            }
        };
        let tiny_previews_off = target.key.network == Network::Tiny && !super::app::prefs::choices().send_link_previews;
        let subject = self
            .show_subject(cx)
            .then(|| self.subject.read(cx).text().trim().to_owned())
            .filter(|s| !s.is_empty());
        let with = protocol::Outgoing {
            files,
            voice: voice.clone(),
            video: video.clone(),
            silent: silent && controls.silent,
            suppress_embeds: tiny_previews_off || (self.no_preview && controls.link_chip && !hosts.is_empty()),
            ping: reply_to.is_none() || !controls.ping || !self.ping_off.contains(&target.key.account()),
            pick: None,
            schedule,
            spans: if as_file { Vec::new() } else { mention_spans },
            poll: None,
            importance: if controls.importance { self.importance } else { protocol::Importance::Normal },
            broadcast: controls.broadcast && self.thread && self.broadcast,
            effect: if controls.effects { self.effect.clone() } else { None },
            contact: None,
            send_as: self.send_as.get(&target.key).cloned(),
            snippet_type: None,
            subject,
            allow_paid_stars,
        };
        self.importance = protocol::Importance::Normal;
        self.broadcast = false;
        self.effect = None;
        self.phone_format_open = false;
        let (shown, wire) = match as_file {
            true => (String::new(), String::new()),
            false => {
                let shown = field.trim().to_owned();
                let shown = if emoticons { niceties::emoticons(&shown) } else { shown };
                (shown, wired)
            }
        };
        let out = Outgoing {
            key: target.key.clone(),
            shown,
            wire,
            field,
            client_id: client_id(),
            reply_to,
            tokens: self.tokens.clone(),
            reply: self.reply.clone(),
            chips: self.tray.iter().map(|chip| chip.id).collect(),
            made: self.tray.iter().flat_map(Staged::made).collect(),
            note: voice.is_some() || video.is_some(),
            voice_chip,
        };
        self.dispatch(out, with, cx);
    }

    /// Return on a `+:name:` shortcut: chatd adds that reaction to the newest message here.
    /// The text stays until chatd accepts it, so a refusal loses nothing.
    fn react_shortcut(&mut self, target: Target, emoji: String, field: String, cx: &mut Context<Self>) {
        self.schedule_at = None;
        self.armed = None;
        self.paid_confirmed = None;
        self.send_menu = false;
        self.actions_menu = false;
        self.mic_menu = false;
        self.schedule_day = None;
        if !live() {
            return;
        }
        let key = target.key;
        let request = Request::ReactLatest { conversation: key.clone(), emoji };
        let this = cx.weak_entity();
        ask_later(cx, request, move |answer, cx| {
            let _ = this.update(cx, |this, cx| this.shortcut_answered(&key, &field, answer, cx));
        });
        cx.notify();
    }

    fn shortcut_answered(&mut self, key: &Key, field: &str, answer: std::io::Result<Response>, cx: &mut Context<Self>) {
        match answer {
            Ok(Response::Ok) => {
                if self.target.as_ref().is_some_and(|target| &target.key == key) {
                    self.caption = None;
                    if self.input.read(cx).text() == field {
                        self.set_field(&Draft::default(), cx);
                        self.subject_open = false;
                        self.draft_timer = None;
                        self.save_draft(cx);
                    }
                } else {
                    let same = self.drafts.get_mut(key).is_some_and(|draft| {
                        if draft.text != field {
                            return false;
                        }
                        draft.text.clear();
                        draft.subject.clear();
                        draft.tokens.clear();
                        draft.note = None;
                        true
                    });
                    if same {
                        self.store_draft(key.clone(), String::new(), cx);
                    }
                }
            }
            Ok(Response::Error { detail, .. }) => self.tell(key, (format!("Couldn't react: {detail}"), Tone::Refused), cx),
            Ok(_) => self.tell(
                key,
                ("Couldn't react: tinyclient's background process answered something it should not have.".to_owned(), Tone::Refused),
                cx,
            ),
            Err(_) => self.tell(key, (format!("{NOT_ANSWERING} Couldn't react."), Tone::Refused), cx),
        }
        cx.notify();
    }

    fn dispatch(&mut self, out: Outgoing, with: protocol::Outgoing, cx: &mut Context<Self>) {
        let files = !with.files.is_empty();
        let scan = self.target.as_ref().is_some_and(|target| {
            target.key == out.key && crate::tiny_attach::hold_chips(target.key.network, files, &target.can)
        });
        if scan {
            self.pending_files.insert(out.key.clone(), out.client_id.clone());
        }
        if with.silent {
            SILENT.with_borrow_mut(|silent| silent.insert(out.client_id.clone()));
        }
        // Kept beside the request: a send held for a connection goes again with the same.
        let kept = with.clone();
        let request = Request::Send {
            conversation: out.key.clone(),
            client_id: out.client_id.clone(),
            text: out.wire.clone(),
            reply_to: out.reply_to.clone(),
            with,
        };
        self.sending = true;
        self.unanswered.insert(out.key.clone(), out.client_id.clone());
        self.told_typing = None;
        cx.notify();
        let shell = self.shell.clone();
        ask_later(cx, request, move |answer, cx| {
            let owner = shell.upgrade().and_then(|shell| {
                shell.read(cx).composers().into_iter().find(|composer| {
                    composer.read(cx).unanswered.get(&out.key) == Some(&out.client_id)
                })
            });
            if let Some(owner) = owner {
                owner.update(cx, |this, cx| this.sent(out, kept, files, scan, answer, cx));
            }
        });
    }

    /// A GIF or a sticker from the picker: sent at once, with the reply target; what is typed
    /// stays.
    fn send_pick(&mut self, pick: Pick, cx: &mut Context<Self>) {
        let Some(target) = self.target.clone().filter(|target| self.locked_for(target).is_none()) else {
            return;
        };
        if self.sending || self.slowmode_blocks() || !live() {
            return;
        }
        let wait = self.slowmode_wait();
        if wait > 0 {
            self.caption = Some((format!("Slow mode is on. You can send again in {}.", format_countdown(wait)), Tone::Note));
            self.ensure_slowmode_timer(cx);
            cx.notify();
            return;
        }
        if let Some(stars) = self.current_send_rules().and_then(|r| r.paid_stars).filter(|&s| s > 0) {
            self.caption = Some((
                format!("Sending here costs {stars} Telegram Stars. Send a text message to confirm payment."),
                Tone::Warning,
            ));
            cx.notify();
            return;
        }
        let reply_to = self.reply.as_ref().map(|reply| reply.id.clone());
        let ping = reply_to.is_none() || !self.controls().ping || !self.ping_off.contains(&target.key.account());
        let out = Outgoing {
            key: target.key.clone(),
            field: String::new(),
            shown: String::new(),
            wire: String::new(),
            client_id: client_id(),
            reply_to,
            tokens: Vec::new(),
            reply: None,
            chips: Vec::new(),
            made: Vec::new(),
            note: false,
            voice_chip: None,
        };
        self.dispatch(out, protocol::Outgoing { pick: Some(pick), ping, ..protocol::Outgoing::default() }, cx);
    }

    fn action_draft(&self, cx: &App) -> Draft {
        Draft {
            text: self.input.read(cx).text().to_owned(),
            subject: self.subject.read(cx).text().to_owned(),
            tokens: self.tokens.clone(),
            files: self.tray.clone(),
            reply: self.reply.clone(),
            note: None,
        }
    }

    fn begin_action(&mut self, cx: &App) -> Rc<Draft> {
        let sent = Rc::new(self.action_draft(cx));
        self.pending_action = Some(sent.clone());
        self.sending = true;
        sent
    }

    fn action_answered(&mut self, key: &Key, sent: &Rc<Draft>, cx: &mut Context<Self>) -> bool {
        if !self.aimed_at(key) || self.editing.is_some() || self.pending_action.is_none() {
            return false;
        }
        let current = self.action_draft(cx);
        let unchanged = Draft::finish_action(&mut self.pending_action, &mut self.sending, sent, &current);
        if self.pending_action.is_none() {
            if !unchanged {
                self.schedule_at = None;
            }
            cx.notify();
        }
        unchanged
    }

    /// The first Return on a broadcast: how many it would reach is asked once.
    fn count_members(&mut self, key: &Key, silent: bool, cx: &mut Context<Self>) {
        let sent = self.begin_action(cx);
        let key = key.clone();
        let this = cx.weak_entity();
        ask_later(cx, Request::ConversationInfo { conversation: key.clone() }, move |answer, cx| {
            let counts = match answer {
                Ok(Response::ConversationInfo { info }) => (info.members, info.online),
                _ => (None, None),
            };
            let _ = this.update(cx, |this, cx| {
                if this.action_answered(&key, &sent, cx) {
                    this.counts.insert(key, counts);
                    this.send(silent, cx);
                }
            });
        });
    }

    /// The open conversation as the confirm names it: "#general", or a title.
    fn place(&self) -> String {
        self.target.as_ref().map_or_else(String::new, |target| match target.kind {
            ConversationKind::Channel if !target.title.starts_with('#') => format!("#{}", target.title),
            _ => target.title.clone(),
        })
    }

    fn arm(&mut self, field: String, words: String, cx: &mut Context<Self>) {
        self.armed = Some(field);
        self.caption = Some((words, Tone::Warning));
        cx.notify();
    }

    /// `None` when this Return only offered to send the text as a file, or that file could not
    /// be written. `Some(true)` when message.txt is in the tray and the body should go out empty.
    fn stage_over_limit(&mut self, field: &str, wired: &str, target: &Target, cx: &mut Context<Self>) -> Option<bool> {
        let (counted, limit, unit) = length::measure(wired, &target.can);
        if !length::over(counted, limit) {
            return Some(false);
        }
        if self.armed.as_ref().is_some_and(|armed| armed == field) {
            match self.message_file(wired, &target.can, target.key.network) {
                Some(chip) => {
                    self.tray.push(chip);
                    self.armed = None;
                    Some(true)
                }
                None => {
                    self.caption = Some(("Could not write message.txt.".to_owned(), Tone::Refused));
                    cx.notify();
                    None
                }
            }
        } else {
            self.arm(field.to_owned(), length::line(counted, limit, unit).unwrap_or_default(), cx);
            None
        }
    }

    /// The wire text as message.txt in the outbox, the same place a paste lands.
    fn message_file(&mut self, text: &str, can: &Capabilities, network: Network) -> Option<Staged> {
        let dir = attach::outbox();
        std::fs::create_dir_all(&dir).ok()?;
        let path = attach::free_path(&dir, "message.txt");
        if std::fs::write(&path, text.as_bytes()).is_err() {
            return None;
        }
        let id = next_chip_id();
        let mut chip = Staged::new(id, path.clone(), Found::File(text.len() as u64), can, network);
        chip.owned = true;
        if chip.refused.is_some() {
            let _ = std::fs::remove_file(&path);
            return None;
        }
        Some(chip)
    }

    fn sent(&mut self, out: Outgoing, with: protocol::Outgoing, files: bool,
        scan: bool, answer: std::io::Result<Response>, cx: &mut Context<Self>) {
        if self.target.as_ref().is_some_and(|now| now.key == out.key) {
        self.sending = false;
        }
        self.unanswered.remove(&out.key);
        if scan {
            self.pending_files.remove(&out.key);
        }
        let refused = match answer {
            Ok(Response::Sent { message }) => {
                let (key, client_id, made) = (out.key.clone(), out.client_id.clone(), out.made.clone());
                // Hold the recorded note until the network accepts it so a refusal (e.g. Telegram's
                // VOICE_MESSAGES_FORBIDDEN) can restore it to the tray without losing the audio.
                if let Some((rec, chip)) = out.voice_chip.clone() {
                    self.held_voice = Some((out.key.clone(), out.client_id.clone(), rec, chip));
                    self.note = None;
                } else if out.note {
                    self.note = None;
                    ask_later(cx, Request::Record(RecordRequest::Forget), |_, _| {});
                }
                let _ = self.shell.update(cx, |shell, cx| {
                    if !made.is_empty() {
                        shell.composer_state.outbox.push((key.clone(), client_id.clone(), made));
                    }
                    shell.send_started(&key, &client_id, Some(message), cx)
                });
                None
            }
            Ok(Response::Error { code: ErrorCode::Offline, .. }) if files => {
                self.tell(&out.key, ("Files need a connection. Your text and files are kept.".to_owned(), Tone::Offline), cx);
                return;
            }
            Ok(Response::Error { code: ErrorCode::Offline, .. }) => {
                let held = Held::new(
                    out.key.clone(),
                    out.client_id.clone(),
                    out.shown.clone(),
                    out.wire.clone(),
                    out.reply_to.clone(),
                    now(),
                    Instant::now(),
                )
                .typed(Typed { thread: self.thread, field: out.field.clone(), tokens: out.tokens.clone(), reply: out.reply.clone() })
                .with(with);
                let held = self.shell.update(cx, |shell, cx| shell.hold_send(held, cx)).unwrap_or(false);
                (!held).then(|| "Not sent. Too many messages are already waiting for a connection.".to_owned())
            }
            Ok(Response::Error { detail, .. }) => Some(format!("Not sent. {detail}")),
            Ok(_) => Some("Not sent. tinyclient's background process answered something it should not have.".to_owned()),
            Err(_) => Some(format!("{NOT_ANSWERING} Not sent.")),
        };
        match refused {
            Some(words) => self.tell(&out.key, (words, Tone::Refused), cx),
            None if scan => self.hold_tiny_files(out, cx),
            None => self.went(&out, cx),
        }
        cx.notify();
    }

    /// A voice note send settled on the network. When refused (e.g. `VOICE_MESSAGES_FORBIDDEN`),
    /// restore the recorded note to the tray with the refusal words so it is not lost.
    fn voice_settled(&mut self, key: &Key, client_id: &str, outcome: Result<(), String>, cx: &mut Context<Self>) {
        let matches = self
            .held_voice
            .as_ref()
            .is_some_and(|(held_key, held_id, _, _)| held_key == key && held_id == client_id);
        if !matches {
            return;
        }
        let Some((held_key, held_id, rec, chip)) = self.held_voice.take() else {
            return;
        };
        match outcome {
            Ok(()) => {
                ask_later(cx, Request::Record(RecordRequest::Forget), |_, _| {});
            }
            Err(reason) => {
                self.note = Some(rec);
                let here = self.target.as_ref().is_some_and(|now| now.key == held_key);
                if here {
                    if !self.tray.iter().any(|existing| existing.path == chip.path) {
                        self.tray.push(chip);
                    }
                } else if let Some(draft) = self.drafts.get_mut(&held_key) {
                    if !draft.files.iter().any(|existing| existing.path == chip.path) {
                        draft.files.push(chip);
                    }
                } else {
                    self.remember(
                        held_key.clone(),
                        Draft {
                            files: vec![chip],
                            ..Draft::default()
                        },
                    );
                }
                self.tell(&held_key, (reason, Tone::Refused), cx);
                ask_later(
                    cx,
                    Request::Discard { conversation: held_key, client_id: held_id },
                    |_, _| {},
                );
            }
        }
        cx.notify();
    }

    /// A sentence about `key`. On screen it is the caption. Parked, it waits on that draft.
    fn tell(&mut self, key: &Key, note: (String, Tone), cx: &mut Context<Self>) {
        if self.target.as_ref().is_some_and(|now| &now.key == key) {
            self.caption = Some(note);
        } else if let Some(draft) = self.drafts.get_mut(key) {
            draft.note = Some(note);
        } else {
            self.remember(
                key.clone(),
                Draft {
                    note: Some(note),
                    ..Draft::default()
                },
            );
        }
        cx.notify();
    }

    fn open_scan(&self, key: &Key) -> Option<crate::tiny_attach::OpenScan> {
        let mut chips = 0usize;
        let mut found = false;
        for held in self.held_files.values() {
            if held.key == *key {
                found = true;
                chips += held.chips.len();
            }
        }
        found.then(|| crate::tiny_attach::OpenScan { conversation: key.clone(), chips })
    }

    /// Client ids of scans still open in `key`.
    fn held_scan_ids(&self, key: &Key) -> Vec<String> {
        self.held_files.values().filter(|held| held.key == *key).map(|held| held.client_id.clone()).collect()
    }

    fn scan_blocks(&self, key: &Key) -> bool {
        self.pending_files.contains_key(key) || crate::tiny_attach::scan_blocks_send(self.open_scan(key).as_ref(), key)
    }

    fn scan_blocks_current(&self) -> bool {
        self.target.as_ref().is_some_and(|target| self.scan_blocks(&target.key))
    }

    fn scan_caption_for(&self, key: &Key) -> Option<(String, Tone)> {
        crate::tiny_attach::scan_caption(self.open_scan(key).as_ref(), key).map(|words| (words, Tone::Note))
    }

    /// The pending row is stored, and the file is still with the server. The chips stay, named
    /// once the verdict arrives. A verdict that arrived first is applied now.
    fn hold_tiny_files(&mut self, out: Outgoing, cx: &mut Context<Self>) {
        self.tell(&out.key, (crate::tiny_attach::scanning_words(out.chips.len()), Tone::Note), cx);
        let settled = self.shell.update(cx, |shell, _| shell.take_tiny_file(&out.client_id)).ok().flatten();
        match settled {
            Some(Ok(())) => self.went(&out, cx),
            Some(Err(reason)) => self.refuse_tiny_files(&out, &reason, cx),
            None => self.held_files.insert(out.client_id.clone(), out),
        }
    }

    /// The upload settled. True when this composer was holding that send.
    fn tiny_file_settled(&mut self, client_id: &str, outcome: Result<(), String>, cx: &mut Context<Self>) -> bool {
        let Some(out) = self.held_files.remove(client_id) else {
            return false;
        };
        match outcome {
            Ok(()) => self.went(&out, cx),
            Err(reason) => self.refuse_tiny_files(&out, &reason, cx),
        }
        true
    }

    /// A blocked file stays in the tray, with the server's reason on the chip.
    fn refuse_tiny_files(&mut self, out: &Outgoing, reason: &str, cx: &mut Context<Self>) {
        let Some(words) = crate::tiny_attach::blocked_reason(reason) else {
            self.tell(&out.key, (format!("Not sent. {reason}"), Tone::Refused), cx);
            return;
        };
        let mark = |chips: &mut [Staged]| {
            for chip in chips.iter_mut() {
                if out.chips.contains(&chip.id) {
                    chip.refused = Some(words.clone());
                }
            }
        };
        let here = self.target.as_ref().is_some_and(|now| now.key == out.key);
        if here {
            mark(&mut self.tray);
        } else if let Some(draft) = self.drafts.get_mut(&out.key) {
            mark(&mut draft.files);
        }
        self.tell(&out.key, (format!("Not sent. {words}"), Tone::Refused), cx);
    }

    /// The message is chatd's or the hold's now: the field empties, the chips that went leave
    /// the tray, and the draft is forgotten.
    fn went(&mut self, out: &Outgoing, cx: &mut Context<Self>) {
        if let Some(rules) = self.send_rules.get_mut(&out.key) {
            if rules.slowmode_seconds > 0 {
                rules.slowmode_next_send = Some(now() + i64::from(rules.slowmode_seconds));
            }
        }
        let here = self.target.as_ref().is_some_and(|now| now.key == out.key);
        if here {
            self.ensure_slowmode_timer(cx);
        }
        if !here {
            if let Some(draft) = self.drafts.get_mut(&out.key) {
                draft.reply_went(out.reply_to.as_deref());
            }
            // A GIF or sticker sent nothing that was typed. The follow-up stays.
            if out.field.is_empty() && out.chips.is_empty() {
                return;
            }
            let keep = self
                .drafts
                .get(&out.key)
                .is_some_and(|draft| !parked_text_is_the_send(&draft.text, &out.field));
            if let Some(draft) = self.drafts.get_mut(&out.key) {
                draft.files.retain(|chip| !out.chips.contains(&chip.id));
                if !keep {
                    draft.text.clear();
                    draft.subject.clear();
                    draft.tokens.clear();
                    draft.note = None;
                }
            }
            if !keep {
                self.store_draft(out.key.clone(), String::new(), cx);
            }
            return;
        }
        self.caption = None;
        self.reply = None;
        self.refresh_placeholder(cx);
        if out.field.is_empty() && out.chips.is_empty() {
            // A GIF or sticker: what was typed is the next message.
            return;
        }
        self.tray.retain(|chip| !out.chips.contains(&chip.id));
        self.no_preview = false;
        // More was typed while chatd answered: that is the next message, and stays.
        if self.input.read(cx).text() == out.field {
            self.set_field(&Draft::default(), cx);
            self.subject_open = false;
            self.draft_timer = None;
            self.save_draft(cx);
        }
    }

    /// A held message never went (its minute ran out, its account signed out, or chatd refused
    /// it when the link returned). What was typed comes back so it is not lost: into the field
    /// when this conversation is on screen, else into its parked draft for the way back.
    fn held_back(&mut self, held: Held, cx: &mut Context<Self>) {
        let Some(note) = held.failed().map(back_words) else {
            return;
        };
        // A GIF or sticker typed nothing.
        if held.typed.field.trim().is_empty() {
            return;
        }
        let (key, typed) = (held.conversation, held.typed);
        if self.target.as_ref().is_none_or(|now| now.key != key) {
            let mut draft = self.drafts.get(&key).cloned().unwrap_or_default();
            put_back(&mut draft, typed, note);
            let text = draft_text(&draft.text);
            self.remember(key.clone(), draft);
            self.store_draft(key, text, cx);
            return;
        }
        if let Some(editing) = self.editing.as_mut() {
            // The edit keeps the field: the message waits with the draft the edit put aside.
            put_back(&mut editing.stash, typed, note);
            let reply = editing.stash.reply.take();
            if editing.reply.is_none() {
                editing.reply = reply;
            }
            return;
        }
        self.follow_text(cx);
        let mut draft = Draft {
            text: self.input.read(cx).text().to_owned(),
            subject: self.subject.read(cx).text().trim().to_owned(),
            tokens: self.tokens.clone(),
            reply: self.reply.take(),
            ..Draft::default()
        };
        put_back(&mut draft, typed, note);
        self.set_field(&draft, cx);
        self.reply = draft.reply;
        self.refresh_placeholder(cx);
        self.caption = draft.note;
        self.armed = None;
        self.draft_timer = None;
        self.save_draft(cx);
        cx.notify();
    }

    // Files.

    /// Paths from ⌘U, a paste or a drop: each is looked at off the main thread (a size and
    /// whether it is a folder) and staged as a chip, refused there if the network cannot take
    /// it. Nothing is uploaded until Return.
    fn stage_paths(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        self.stage_files(paths, false, cx);
    }

    fn stage_files(&mut self, paths: Vec<PathBuf>, owned: bool, cx: &mut Context<Self>) {
        let Some(target) = self.target.clone().filter(|target| target.locked().is_none()) else {
            if owned {
                delete_later(paths);
            }
            return;
        };
        self.stage_files_for(target, paths, owned, cx);
    }

    /// Stages into `target`, the conversation the files were offered to, even if the user has
    /// moved on while they were read.
    fn stage_files_for(
        &mut self,
        target: Target,
        paths: Vec<PathBuf>,
        owned: bool,
        cx: &mut Context<Self>,
    ) {
        if paths.is_empty() {
            return;
        }
        let allowed = match self.send_rules.get(&target.key) {
            Some(rules) => controls(&target.can, false).apply_rules(rules).attach,
            None => controls(&target.can, false).attach,
        };
        if !allowed {
            let why = if self.send_rules.get(&target.key).is_some_and(|r| !r.allows_any_attachment()) {
                "Admins don't allow media in this chat.".to_owned()
            } else {
                format!("{} can't take files here.", target.key.network.label())
            };
            self.tell(&target.key, (why, Tone::Note), cx);
            if owned {
                delete_later(paths);
            }
            return;
        }
        let this = cx.weak_entity();
        cx.spawn(async move |_, cx| {
            let found: Vec<(PathBuf, Found)> = cx
                .background_executor()
                .spawn(async move { paths.into_iter().map(|path| (attach::look(&path), path)).map(|(found, path)| (path, found)).collect() })
                .await;
            let _ = this.update(cx, |this, cx| this.admit(target, found, owned, cx));
        })
        .detach();
    }

    fn admit(&mut self,
        target: Target, found: Vec<(PathBuf, Found)>, owned: bool, cx: &mut Context<Self>) {
        let here = self.target.as_ref().is_some_and(|now| now.key == target.key);
        if !here && !self.drafts.contains_key(&target.key) {
            self.remember(target.key.clone(), Draft::default());
            }
        let network = target.key.network;
        let can = target.can.clone();
        let room = if here {
            self.tray.len()
        } else {
            self.drafts
                .get(&target.key)
                .map_or(0, |draft| draft.files.len())
        };
        let downsize = super::app::prefs::choices().downsize_images;
        let incoming: Vec<Staged> = found
            .into_iter()
            .map(|(path, found)| {
                let id = next_chip_id();
                let mut chip = Staged::new(id, path, found, &can, network);
                chip.owned = owned;
                if downsize && chip.refused.is_none() && attach::Kind::downsizeable(&chip.name) {
                    chip.converting = true;
                }
                chip
            })
            .collect();
        let editing_media = here && self.editing.as_ref().is_some_and(|e| e.has_media) && can.edit_media;
        let incoming: Vec<Staged> = if editing_media {
            incoming.into_iter().take(1).collect()
        } else {
            incoming
        };
        let converting: Vec<(u64, PathBuf)> = incoming.iter().filter(|chip| chip.converting).map(|chip| (chip.id, chip.path.clone())).collect();
        let kept: Vec<u64> = incoming.iter().map(|chip| chip.id).collect();
        let turned_away: Vec<PathBuf> = incoming.iter().skip(attach::most(&can).saturating_sub(room)).filter(|chip| chip.owned).map(|chip| chip.path.clone()).collect();
        if editing_media && !incoming.is_empty() {
            let replaced: Vec<PathBuf> = self.tray.drain(..).filter(|chip| chip.owned).map(|chip| chip.path).collect();
            delete_later(replaced);
        }
        let destination = if here {
            &mut self.tray
        } else {
            let Some(draft) = self.drafts.get_mut(&target.key) else {
                if owned {
                    delete_later(
                        incoming
                            .into_iter()
                            .filter(|chip| chip.owned)
                            .map(|chip| chip.path)
                            .collect(),
                    );
                }
                return;
            };
            &mut draft.files
        };
        let left = attach::admit(destination, incoming, &can);
        delete_later(turned_away);
        if left > 0 {
            self.tell(&target.key, (attach::overflow_words(network, &can, left), Tone::Note), cx);
        } else if here {
            self.caption = None;
        }
        let staged: Vec<(u64, PathBuf)> = converting.into_iter().filter(|(id, _)| kept.contains(id) && self.chip_held(&target.key, *id))
            .collect();
        let key = target.key.clone();
        for (id, heic) in staged {
            self.convert(key.clone(), id, heic, cx);
        }
        if here {
            self.focus_next = true;
        }
        cx.notify();
    }

    fn chip_held(&self, key: &Key, id: u64) -> bool {
        let in_tray = self.target.as_ref().is_some_and(|now| &now.key == key)
            && self.tray.iter().any(|chip| chip.id == id);
        in_tray
            || self
                .drafts
                .get(key)
                .is_some_and(|draft| draft.files.iter().any(|chip| chip.id == id))
    }

    /// A chip can have moved to another window or be hidden behind an edit.
    fn finish_conversion(&mut self, key: &Key, id: u64, jpeg: &Option<PathBuf>) -> bool {
        if self.aimed_at(key) {
            return finish_conversion(&mut self.tray, id, jpeg)
                || self.editing.as_mut().is_some_and(|edit| finish_conversion(&mut edit.stash.files, id, jpeg));
        }
        if self.parked_edits.get_mut(key).is_some_and(|(_, revision)| finish_conversion(&mut revision.files, id, jpeg)) {
            return true;
        }
        self.drafts.get_mut(key).is_some_and(|draft| finish_conversion(&mut draft.files, id, jpeg))
    }

    fn convert(&mut self, key: Key, id: u64, attachment: PathBuf, cx: &mut Context<Self>) {
        let shell = self.shell.clone();
        let downsize = super::app::prefs::choices().downsize_images;
        cx.spawn(async move |_, cx| {
            let prepared = cx.background_executor().spawn(async move { attach::prepare(&attach::outbox(), &attachment, downsize) }).await;
            let mut applied = false;
            let _ = shell.update(cx, |shell, cx| {
                for composer in shell.composers() {
                    composer.update(cx, |this, cx| {
                        if this.finish_conversion(&key, id, &prepared) {
                            applied = true;
                            cx.notify();
                        }
                    });
                }
            });
            if !applied {
                delete_later(prepared.into_iter().collect());
            }
        })
        .detach();
    }

    /// Files offered where none can go: said under the card, and nothing is kept.
    fn refuse_files(&mut self, cx: &mut Context<Self>) {
        let Some(network) = self.target.as_ref().map(|target| target.key.network) else {
            return;
        };
        let why = match self.editing {
            Some(_) => "Files can't be added while editing a message.".to_owned(),
            None => format!("{} can't take files here.", network.label()),
        };
        self.caption = Some((why, Tone::Note));
        cx.notify();
    }

    /// A screenshot pasted: its pixels are written to `outbox/` off the main thread, then
    /// staged like any file.
    fn stage_pasted(&mut self, image: gpui::Image, cx: &mut Context<Self>) {
        let Some(target) = self.target.clone().filter(|target| target.locked().is_none())
        else {
            return;
        };
        if !self.controls().attach {
            self.refuse_files(cx);
            return;
        }
        let format = image.format;
        let key = target.key.clone();
        cx.spawn(async move |this, cx| {
            let written = cx
                .background_executor()
                .spawn(async move {
                    // Windows pastes a screenshot as a BMP, and the server takes no BMP: it goes up as PNG.
                    let (bytes, extension) = match format {
                        gpui::ImageFormat::Bmp => match attach::bmp_as_png(&image.bytes) {
                            Some(png) => (png, "png"),
                            None => return Err(std::io::Error::other("the bitmap can't be read")),
                        },
                        _ => (image.bytes, format.extension()),
                    };
                    attach::write_pasted(&attach::outbox(), &bytes, extension, SystemTime::now())
                })
                .await;
            let _ = this.update(cx, |this, cx| match written {
                Ok(path) => this.stage_files_for(target, vec![path], true, cx),
                Err(err) => this.tell(&key, (format!("The picture couldn't be kept for sending: {err}."), Tone::Refused), cx),
            });
        })
        .detach();
    }

    /// Asks the account's effects once, when its composer first offers them.
    fn load_effects(&mut self, cx: &mut Context<Self>) {
        let Some(target) = self.target.as_ref() else {
            return;
        };
        if !live() || target.link != Link::Connected {
            return;
        }
        let account = target.key.account();
        if !self.controls().effects || self.effects.as_ref().is_some_and(|(held, _)| *held == account) {
            return;
        }
        self.effects = Some((account.clone(), Vec::new()));
        self.effect = None;
        cx.spawn(async move |this, cx| {
            let request = Request::MessageEffects { account: account.clone() };
            let answer = ask_async(request).await;
            let _ = this.update(cx, |this, cx| {
                if let (Ok(Response::Catalog { items, .. }), Some((held, effects))) = (answer, this.effects.as_mut()) {
                    if *held == account {
                        *effects = items;
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    /// Active non-default send options above the card (e.g. chosen Importance or Effect, or
    /// Slack's thread broadcast toggle). Empty at rest so nothing floats above the composer.
    fn send_options_bar(&self, cx: &mut Context<Self>) -> Option<Div> {
        let controls = self.controls();
        let active_importance = if controls.importance { self.importance } else { protocol::Importance::Normal };
        let active_effect = if controls.effects { self.effect.as_deref() } else { None };
        let show_broadcast = controls.broadcast && self.thread;
        let phone = crate::gui::phone::active();
        if !send_options_visible(active_importance, active_effect.is_some(), show_broadcast) {
            return None;
        }
        let mut bar = div().pb(px(4.)).pl(px(4.)).flex().flex_wrap().items_center().gap(px(6.));
        if active_importance != protocol::Importance::Normal {
            let (label, color) = match active_importance {
                protocol::Importance::Important => ("Important", theme::warning()),
                protocol::Importance::Urgent => ("Urgent", theme::danger()),
                protocol::Importance::Normal => unreachable!(),
            };
            bar = bar.child(
                div()
                    .id("opt-importance")
                    .role(gpui::Role::Button)
                    .aria_label(format!("Clear {label} importance"))
                    .tab_index(0)
                    .focus_visible(|style| style.shadow(theme::focus_ring_inset()))
                    .px(px(6.))
                    .py(px(2.))
                    .rounded(px(theme::R_CONTROL))
                    .when(phone, |chip| chip.min_h(px(card_control())).px(px(12.)))
                    .bg(theme::raised())
                    .border_1()
                    .border_color(theme::border())
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .type_small()
                    .text_color(color)
                    .cursor_pointer()
                    .hover(|s| s.bg(theme::hover()))
                    .tooltip(tip("Clear importance", None))
                    .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.importance = protocol::Importance::Normal;
                        cx.notify();
                    }))
                    .child(label)
                    .child(glyph("icons/x.svg", 10., theme::text_faint())),
            );
        }
        if show_broadcast {
            let on = self.broadcast;
            let dest = self.target.as_ref().map(|t| t.title.as_str()).unwrap_or("");
            let dest = dest
                .strip_prefix("Thread in ")
                .or_else(|| dest.strip_prefix("Thread with "))
                .unwrap_or(dest)
                .trim();
            let label = if dest.is_empty() || dest == "Thread" {
                "Also send to channel".to_owned()
            } else {
                format!("Also send to {dest}")
            };
            bar = bar.child(
                div()
                    .id("opt-broadcast")
                    .role(gpui::Role::Button)
                    .aria_label(label.clone())
                    .tab_index(0)
                    .focus_visible(|style| style.shadow(theme::focus_ring_inset()))
                    .px(px(6.))
                    .py(px(2.))
                    .rounded(px(theme::R_CONTROL))
                    .when(phone, |chip| chip.min_h(px(card_control())).px(px(12.)))
                    .bg(theme::raised())
                    .border_1()
                    .border_color(theme::border())
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .type_small()
                    .text_color(if on { theme::accent_text() } else { theme::text_faint() })
                    .cursor_pointer()
                    .hover(|s| s.bg(theme::hover()))
                    .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.broadcast = !this.broadcast;
                        cx.notify();
                    }))
                    .child(glyph(
                        if on { "icons/square-check.svg" } else { "icons/square.svg" },
                        13.,
                        if on { theme::accent_text() } else { theme::text_faint() },
                    ))
                    .child(label),
            );
        }
        if let Some(id) = active_effect {
            let offered = self.effects.as_ref().map(|(_, items)| items.as_slice()).unwrap_or_default();
            let name = offered.iter().find(|item| item.id == id).map_or(id, |item| item.name.as_str());
            bar = bar.child(
                div()
                    .id("opt-effect")
                    .role(gpui::Role::Button)
                    .aria_label(format!("Remove {name} effect"))
                    .tab_index(0)
                    .focus_visible(|style| style.shadow(theme::focus_ring_inset()))
                    .px(px(6.))
                    .py(px(2.))
                    .rounded(px(theme::R_CONTROL))
                    .when(phone, |chip| chip.min_h(px(card_control())).px(px(12.)))
                    .bg(theme::raised())
                    .border_1()
                    .border_color(theme::border())
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .type_small()
                    .text_color(theme::accent_text())
                    .cursor_pointer()
                    .hover(|s| s.bg(theme::hover()))
                    .tooltip(tip("Remove effect", None))
                    .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.effect = None;
                        cx.notify();
                    }))
                    .child(glyph("icons/star.svg", 11., theme::accent_text()))
                    .child(format!("Effect: {name}"))
                    .child(glyph("icons/x.svg", 10., theme::text_faint())),
            );
        }
        Some(bar)
    }

    fn can_create_thread(&self) -> bool {
        !self.thread
            && self.editing.is_none()
            && self.target.as_ref().is_some_and(|target| {
                target.key.network == Network::Discord
                    && matches!(target.kind, ConversationKind::Channel | ConversationKind::Announcement)
                    && (target.rights.create_public_threads || target.rights.create_private_threads)
            })
    }

    fn toggle_thread_composer(&mut self, cx: &mut Context<Self>) {
        if self.thread_composer.is_some() {
            self.thread_composer = None;
            cx.notify();
            return;
        }
        let Some(target) = self.target.as_ref() else {
            return;
        };
        if !self.can_create_thread() {
            return;
        }
        let allow_private = target.kind == ConversationKind::Channel && target.rights.create_private_threads;
        let private = allow_private && !target.rights.create_public_threads;
        let name = cx.new(|cx| TextInput::new("Thread name", cx));
        let first_message = cx.new(|cx| TextInput::new("First message (optional)", cx));
        self.thread_composer = Some(ThreadComposer {
            name,
            first_message,
            private,
            allow_private,
            auto_archive_minutes: 1440,
        });
        cx.notify();
    }

    fn submit_thread(&mut self, cx: &mut Context<Self>) {
        let Some(target) = self.target.clone() else { return };
        let Some(form) = self.thread_composer.as_ref() else { return };
        let name = form.name.read(cx).text().trim().to_owned();
        if name.is_empty() {
            return;
        }
        let first_message = form.first_message.read(cx).text().trim().to_owned();
        let private = form.private && form.allow_private;
        let auto_archive_minutes = Some(form.auto_archive_minutes);
        self.thread_composer = None;
        cx.notify();
        if !live() {
            return;
        }
        let request = Request::StartThread {
            conversation: target.key,
            message: None,
            name: name.clone(),
            private,
            auto_archive_minutes,
            first_message,
        };
        cx.spawn(async move |composer, cx| {
            let answer = ask_async(request).await;
            let _ = composer.update(cx, |this, cx| match answer {
                Ok(Response::Conversation { conversation: created }) => {
                    let key = created.key;
                    let title = created.title;
                    this.shell_later(cx, move |shell, cx| shell.open_now(key, &title, cx));
                }
                Ok(Response::Error { detail, .. }) => {
                    this.shell_later(cx, move |shell, cx| shell.toast(Some(("icons/circle-alert.svg", theme::danger())), detail, cx));
                }
                Ok(_) => {
                    this.shell_later(cx, |shell, cx| {
                        shell.toast(Some(("icons/circle-alert.svg", theme::danger())), "Could not create thread.".to_owned(), cx)
                    });
                }
                Err(err) => {
                    let detail = crate::client::trouble_words("thread", &err);
                    this.shell_later(cx, move |shell, cx| shell.toast(Some(("icons/circle-alert.svg", theme::danger())), detail, cx));
                }
            });
        })
        .detach();
    }

    fn thread_composer_panel(&self, window: &Window, cx: &mut Context<Self>) -> Option<Div> {
        let form = self.thread_composer.as_ref()?;
        let ready = !form.name.read(cx).text().trim().is_empty();
        let durations: [(u32, &'static str); 4] = [(60, "1h"), (1440, "24h"), (4320, "3d"), (10080, "1w")];
        let mut archive_row = div().flex().items_center().gap(px(4.)).child(
            div().type_small().text_color(theme::text_faint()).child("Auto-archive:"),
        );
        for (mins, label) in durations {
            let active = form.auto_archive_minutes == mins;
            archive_row = archive_row.child(
                div()
                    .id(("thread-archive", mins as usize))
                    .px(px(6.))
                    .py(px(2.))
                    .rounded(px(theme::R_CHIP))
                    .type_small()
                    .cursor_pointer()
                    .when(active, |el| el.bg(theme::selected()).text_color(theme::text()))
                    .when(!active, |el| el.text_color(theme::text_soft()).hover(|s| s.bg(theme::hover())))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(form) = this.thread_composer.as_mut() {
                            form.auto_archive_minutes = mins;
                            cx.notify();
                        }
                    }))
                    .child(label),
            );
        }
        let private_toggle = form.allow_private.then(|| {
            let priv_on = form.private;
            div()
                .id("thread-toggle-private")
                .flex()
                .items_center()
                .gap(px(4.))
                .type_small()
                .text_color(if priv_on { theme::accent_text() } else { theme::text_soft() })
                .cursor_pointer()
                .hover(|s| s.underline())
                .on_click(cx.listener(|this, _, _, cx| {
                    let can_public = this.target.as_ref().is_some_and(|target| target.rights.create_public_threads);
                    if let Some(form) = this.thread_composer.as_mut() {
                        if can_public {
                            form.private = !form.private;
                            cx.notify();
                        }
                    }
                }))
                .child(glyph(
                    if priv_on { "icons/square-check.svg" } else { "icons/square.svg" },
                    13.,
                    if priv_on { theme::accent_text() } else { theme::text_soft() },
                ))
                .child("Private thread")
        });
        let field_box = |input: Entity<TextInput>, cx: &Context<Self>| {
            let focused = input.focus_handle(cx).is_focused(window);
            crate::gui::components::field_on(focused, theme::raised())
                .child(div().flex_1().min_w_0().child(input))
        };
        Some(
            div()
                .mb(px(6.))
                .p(px(10.))
                .rounded(px(theme::R_FLOAT))
                .bg(theme::raised())
                .border_1()
                .border_color(theme::hairline())
                .flex()
                .flex_col()
                .gap(px(6.))
                .child(div().type_small().font_weight(theme::SEMIBOLD).text_color(theme::text()).child("New thread"))
                .child(field_box(form.name.clone(), cx))
                .child(field_box(form.first_message.clone(), cx))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(8.))
                        .child(archive_row)
                        .children(private_toggle),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_end()
                        .gap(px(6.))
                        .child(
                            button("thread-cancel", ButtonKind::Ghost, "Cancel").on_click(cx.listener(|this, _, _, cx| {
                                this.thread_composer = None;
                                cx.notify();
                            })),
                        )
                        .child(
                            button("thread-submit", if ready { ButtonKind::Primary } else { ButtonKind::Ghost }, "Create thread")
                                .when(ready, |b| b.on_click(cx.listener(|this, _, _, cx| this.submit_thread(cx)))),
                        ),
                ),
        )
    }

    fn toggle_thread_settings(&mut self, cx: &mut Context<Self>) {
        if self.thread_settings.is_some() {
            self.thread_settings = None;
            cx.notify();
            return;
        }
        let Some(target) = self.target.as_ref() else {
            return;
        };
        if target.key.network != Network::Discord
            || target.kind != ConversationKind::Thread
            || !(target.rights.manage_threads || target.rights.rename)
        {
            return;
        }
        let current_title = target.title.clone();
        let name = cx.new(|cx| {
            let mut input = TextInput::new("Thread name", cx);
            input.set_text(&current_title, cx);
            input
        });
        self.thread_settings = Some(ThreadSettings { name, confirm_delete: false });
        cx.notify();
    }

    fn send_thread_update(
        &mut self,
        name: Option<String>,
        archived: Option<bool>,
        locked: Option<bool>,
        auto_archive_minutes: Option<u32>,
        slowmode_seconds: Option<u32>,
        cx: &mut Context<Self>,
    ) {
        let Some(target) = self.target.clone() else { return };
        if !live() {
            return;
        }
        let conversation = target.key.clone();
        let request = Request::ThreadUpdate {
            conversation: conversation.clone(),
            name,
            archived,
            locked,
            auto_archive_minutes,
            slowmode_seconds,
        };
        cx.spawn(async move |composer, cx| {
            let answer = ask_async(request).await;
            let _ = composer.update(cx, |this, cx| match answer {
                Ok(Response::Ok) => {
                    this.shell_later(cx, move |shell, cx| shell.refresh_row(conversation, cx));
                }
                Ok(Response::Error { detail, .. }) => {
                    this.shell_later(cx, move |shell, cx| {
                        shell.toast(Some(("icons/circle-alert.svg", theme::danger())), detail, cx)
                    });
                }
                Ok(_) => {
                    this.shell_later(cx, |shell, cx| {
                        shell.toast(Some(("icons/circle-alert.svg", theme::danger())), "Could not update thread.".to_owned(), cx)
                    });
                }
                Err(err) => {
                    let detail = crate::client::trouble_words("thread", &err);
                    this.shell_later(cx, move |shell, cx| {
                        shell.toast(Some(("icons/circle-alert.svg", theme::danger())), detail, cx)
                    });
                }
            });
        })
        .detach();
    }

    fn confirm_delete_thread(&mut self, cx: &mut Context<Self>) {
        let Some(target) = self.target.clone() else { return };
        self.thread_settings = None;
        cx.notify();
        if !live() {
            return;
        }
        let request = Request::DeleteThread { conversation: target.key };
        cx.spawn(async move |composer, cx| {
            let answer = ask_async(request).await;
            let _ = composer.update(cx, |this, cx| match answer {
                Ok(Response::Ok) => {}
                Ok(Response::Error { detail, .. }) => {
                    this.shell_later(cx, move |shell, cx| {
                        shell.toast(Some(("icons/circle-alert.svg", theme::danger())), detail, cx)
                    });
                }
                Ok(_) => {
                    this.shell_later(cx, |shell, cx| {
                        shell.toast(Some(("icons/circle-alert.svg", theme::danger())), "Could not delete thread.".to_owned(), cx)
                    });
                }
                Err(err) => {
                    let detail = crate::client::trouble_words("thread", &err);
                    this.shell_later(cx, move |shell, cx| {
                        shell.toast(Some(("icons/circle-alert.svg", theme::danger())), detail, cx)
                    });
                }
            });
        })
        .detach();
    }

    fn thread_settings_panel(&self, window: &Window, cx: &mut Context<Self>) -> Option<Div> {
        let form = self.thread_settings.as_ref()?;
        let target = self.target.as_ref()?;
        let can_manage = target.rights.manage_threads;
        let archived = target.archived;
        let locked = target.locked;
        let name_ready = !form.name.read(cx).text().trim().is_empty();
        let durations: [(u32, &'static str); 4] = [(60, "1h"), (1440, "24h"), (4320, "3d"), (10080, "1w")];
        let mut archive_row = div().flex().items_center().gap(px(4.)).child(
            div().type_small().text_color(theme::text_faint()).child("Auto-archive:"),
        );
        for (mins, label) in durations {
            archive_row = archive_row.child(
                div()
                    .id(("thread-set-archive", mins as usize))
                    .px(px(6.))
                    .py(px(2.))
                    .rounded(px(theme::R_CHIP))
                    .type_small()
                    .text_color(theme::text_soft())
                    .cursor_pointer()
                    .hover(|s| s.bg(theme::hover()).text_color(theme::text()))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.send_thread_update(None, None, None, Some(mins), None, cx);
                    }))
                    .child(label),
            );
        }
        let slowmodes: [(u32, &'static str); 5] = [(0, "Off"), (5, "5s"), (15, "15s"), (30, "30s"), (60, "1m")];
        let mut slow_row = div().flex().items_center().gap(px(4.)).child(
            div().type_small().text_color(theme::text_faint()).child("Slowmode:"),
        );
        for (secs, label) in slowmodes {
            let active = target.slowmode_seconds == secs;
            slow_row = slow_row.child(
                div()
                    .id(("thread-set-slow", secs as usize))
                    .px(px(6.))
                    .py(px(2.))
                    .rounded(px(theme::R_CHIP))
                    .type_small()
                    .cursor_pointer()
                    .when(active, |el| el.bg(theme::selected()).text_color(theme::text()))
                    .when(!active, |el| el.text_color(theme::text_soft()).hover(|s| s.bg(theme::hover())))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.send_thread_update(None, None, None, None, Some(secs), cx);
                    }))
                    .child(label),
            );
        }
        let rename_focused = form.name.focus_handle(cx).is_focused(window);
        let rename_row = div()
            .flex()
            .items_center()
            .gap(px(6.))
            .child(
                crate::gui::components::field_on(rename_focused, theme::raised())
                    .flex_1()
                    .min_w_0()
                    .child(div().flex_1().min_w_0().child(form.name.clone())),
            )
            .child(
                button("thread-rename-save", if name_ready { ButtonKind::Primary } else { ButtonKind::Ghost }, "Rename")
                    .when(name_ready, |b| {
                        b.on_click(cx.listener(|this, _, _, cx| {
                            if let Some(form) = this.thread_settings.as_ref() {
                                let name = form.name.read(cx).text().trim().to_owned();
                                if !name.is_empty() {
                                    this.send_thread_update(Some(name), None, None, None, None, cx);
                                }
                            }
                        }))
                    }),
            );
        let delete_btn = can_manage.then(|| {
            if form.confirm_delete {
                button("thread-delete-confirm", ButtonKind::Danger, "Confirm delete")
                    .on_click(cx.listener(|this, _, _, cx| this.confirm_delete_thread(cx)))
            } else {
                button("thread-delete", ButtonKind::Ghost, "Delete thread").on_click(cx.listener(|this, _, _, cx| {
                    if let Some(form) = this.thread_settings.as_mut() {
                        form.confirm_delete = true;
                        cx.notify();
                    }
                }))
            }
        });
        let lock_btn = can_manage.then(|| {
            button("thread-lock-toggle", ButtonKind::Secondary, if locked { "Unlock" } else { "Lock" })
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.send_thread_update(None, None, Some(!locked), None, None, cx);
                }))
        });
        Some(
            div()
                .mb(px(6.))
                .p(px(10.))
                .rounded(px(theme::R_FLOAT))
                .bg(theme::raised())
                .border_1()
                .border_color(theme::hairline())
                .flex()
                .flex_col()
                .gap(px(6.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(div().type_small().font_weight(theme::SEMIBOLD).text_color(theme::text()).child("Thread settings"))
                        .child(button("thread-settings-close", ButtonKind::Ghost, "Done").on_click(cx.listener(|this, _, _, cx| {
                            this.thread_settings = None;
                            cx.notify();
                        }))),
                )
                .child(rename_row)
                .child(archive_row)
                .when(can_manage, |panel| panel.child(slow_row))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .child(
                            button(
                                "thread-archive-toggle",
                                ButtonKind::Secondary,
                                if archived { "Reopen thread" } else { "Close thread" },
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.send_thread_update(None, Some(!archived), None, None, None, cx);
                            })),
                        )
                        .children(lock_btn)
                        .children(delete_btn),
                ),
        )
    }

    fn toggle_poll_composer(&mut self, cx: &mut Context<Self>) {
        if self.poll_composer.is_some() {
            self.poll_composer = None;
            cx.notify();
            return;
        }
        let Some(caps) = self.target.as_ref().and_then(|t| t.can.polls) else {
            return;
        };
        let max_options = usize::from(caps.max_options).clamp(2, protocol::POLL_OPTIONS);
        let question = cx.new(|cx| TextInput::new("Ask a question…", cx));
        let options = vec![
            cx.new(|cx| TextInput::new("Option 1", cx)),
            cx.new(|cx| TextInput::new("Option 2", cx)),
        ];
        self.poll_composer = Some(PollComposer {
            question,
            options,
            multiple: false,
            allow_multiple: caps.multiple,
            max_options,
            duration_secs: self.target.as_ref().filter(|target| target.key.network == Network::Discord).map(|_| 24 * 3600),
        });
        cx.notify();
    }

    fn submit_poll(&mut self, cx: &mut Context<Self>) {
        let Some(target) = self.target.clone() else { return };
        let Some(form) = self.poll_composer.as_ref() else { return };
        let question = form.question.read(cx).text().trim().to_owned();
        let options: Vec<String> = form
            .options
            .iter()
            .map(|opt| opt.read(cx).text().trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect();
        if question.is_empty() || options.len() < 2 {
            return;
        }
        let draft = protocol::PollDraft {
            question: question.clone(),
            options,
            multiple: form.multiple && form.allow_multiple,
            duration_secs: form.duration_secs,
            ..protocol::PollDraft::default()
        };
        self.poll_composer = None;
        cx.notify();
        if !live() {
            return;
        }
        let client_id = client_id();
        let request = Request::Send {
            conversation: target.key,
            client_id,
            text: format!("Poll: {question}"),
            reply_to: None,
            with: protocol::Outgoing { poll: Some(draft), ..protocol::Outgoing::default() },
        };
        cx.spawn(async move |composer, cx| {
            let answer = ask_async(request).await;
            if let Ok(Response::Error { detail, .. }) = answer {
                let _ = composer.update(cx, |this, cx| {
                    this.shell_later(cx, move |shell, cx| shell.toast(None, detail, cx));
                });
            }
        })
        .detach();
    }

    fn poll_composer_panel(&self, window: &Window, cx: &mut Context<Self>) -> Option<Div> {
        let form = self.poll_composer.as_ref()?;
        let can_add = form.options.len() < form.max_options;
        let can_remove = form.options.len() > 2;
        let ready = !form.question.read(cx).text().trim().is_empty()
            && form.options.iter().filter(|o| !o.read(cx).text().trim().is_empty()).count() >= 2;
        let mut opt_rows = div().flex().flex_col().gap(px(4.));
        for (idx, opt) in form.options.iter().enumerate() {
            let opt_focused = opt.focus_handle(cx).is_focused(window);
            let row = div()
                .flex()
                .items_center()
                .gap(px(6.))
                .child(
                    crate::gui::components::field_on(opt_focused, theme::raised())
                        .flex_1()
                        .min_w_0()
                        .child(div().flex_1().min_w_0().child(opt.clone())),
                )
                .when(can_remove, |el| {
                    el.child(
                        div()
                            .id(("poll-opt-rm", idx))
                            .size(px(22.))
                            .rounded(px(theme::R_CONTROL))
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .hover(|s| s.bg(theme::hover()))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(form) = this.poll_composer.as_mut() {
                                    if form.options.len() > 2 && idx < form.options.len() {
                                        form.options.remove(idx);
                                        cx.notify();
                                    }
                                }
                            }))
                            .child(glyph("icons/x.svg", 12., theme::text_faint())),
                    )
                });
            opt_rows = opt_rows.child(row);
        }

        let mut footer = div().mt(px(6.)).flex().items_center().justify_between().gap(px(8.));
        let mut left = div().flex().items_center().gap(px(8.));
        if can_add {
            left = left.child(
                div()
                    .id("poll-add-opt")
                    .type_small()
                    .text_color(theme::accent_text())
                    .cursor_pointer()
                    .hover(|s| s.underline())
                    .on_click(cx.listener(|this, _, _, cx| {
                        if let Some(form) = this.poll_composer.as_mut() {
                            if form.options.len() < form.max_options {
                                let label = format!("Option {}", form.options.len() + 1);
                                form.options.push(cx.new(|cx| TextInput::new(label, cx)));
                                cx.notify();
                            }
                        }
                    }))
                    .child("+ Add option"),
            );
        }
        if form.allow_multiple {
            let mult = form.multiple;
            left = left.child(
                div()
                    .id("poll-toggle-multi")
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .type_small()
                    .text_color(if mult { theme::accent_text() } else { theme::text_faint() })
                    .cursor_pointer()
                    .hover(|s| s.underline())
                    .on_click(cx.listener(|this, _, _, cx| {
                        if let Some(form) = this.poll_composer.as_mut() {
                            form.multiple = !form.multiple;
                            cx.notify();
                        }
                    }))
                    .child(glyph(
                        if mult { "icons/square-check.svg" } else { "icons/square.svg" },
                        13.,
                        if mult { theme::accent_text() } else { theme::text_faint() },
                    ))
                    .child("Multiple choices"),
            );
        }
        if let Some(duration) = form.duration_secs {
            let choices = [(1, "1 hour"), (4, "4 hours"), (8, "8 hours"), (24, "1 day"), (72, "3 days"), (168, "1 week")];
            left = left.child(div()
                .id("poll-duration")
                .type_small()
                .text_color(theme::accent_text())
                .cursor_pointer()
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(form) = this.poll_composer.as_mut() {
                        let ix = choices.iter().position(|(hours, _)| *hours * 3600 == duration).unwrap_or(0);
                        form.duration_secs = Some(choices[(ix + 1) % choices.len()].0 * 3600);
                        cx.notify();
                    }
                }))
                .child(format!("Duration · {}", choices.iter().find(|(hours, _)| *hours * 3600 == duration).map_or("1 day", |(_, label)| *label))));
        }
        footer = footer.child(left).child(
            div()
                .flex()
                .items_center()
                .gap(px(6.))
                .child(
                    button("poll-cancel", ButtonKind::Ghost, "Cancel")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.poll_composer = None;
                            cx.notify();
                        })),
                )
                .child(
                    button("poll-submit", if ready { ButtonKind::Primary } else { ButtonKind::Ghost }, "Create poll")
                        .when(ready, |b| b.on_click(cx.listener(|this, _, _, cx| this.submit_poll(cx)))),
                ),
        );

        Some(
            div()
                .mb(px(6.))
                .p(px(10.))
                .rounded(px(theme::R_FLOAT))
                .bg(theme::raised())
                .border_1()
                .border_color(theme::hairline())
                .flex()
                .flex_col()
                .gap(px(6.))
                .child(div().type_small().font_weight(theme::SEMIBOLD).text_color(theme::text()).child("Create a poll"))
                .child(
                    crate::gui::components::field_on(form.question.focus_handle(cx).is_focused(window), theme::raised())
                        .child(div().flex_1().min_w_0().child(form.question.clone())),
                )
                .child(opt_rows)
                .child(footer),
        )
    }

    fn toggle_location_composer(&mut self, cx: &mut Context<Self>) {
        if self.location_composer.is_some() {
            self.location_composer = None;
            cx.notify();
            return;
        }
        let coords = cx.new(|cx| TextInput::new("Latitude, Longitude (e.g. 37.7749, -122.4194)", cx));
        let proximity = cx.new(|cx| TextInput::new("Proximity alert radius in meters (optional)", cx));
        self.location_composer = Some(LocationComposer {
            coords,
            proximity,
            selected_period: None,
            error: None,
            sending: false,
        });
        cx.notify();
    }

    fn resolve_location_point(&self, cx: &Context<Self>, allow_device_gps: bool) -> Result<protocol::GeoPoint, String> {
        let Some(form) = self.location_composer.as_ref() else {
            return Err("Location panel is closed.".to_owned());
        };
        let typed = form.coords.read(cx).text().trim().to_owned();
        if !typed.is_empty() {
            return protocol::GeoPoint::parse_typed(&typed)
                .ok_or_else(|| "Enter valid coordinates as lat, lon (for example 37.7749, -122.4194).".to_owned());
        }
        if allow_device_gps {
            if let Some(provider) = protocol::location::provider() {
                return provider.current_location();
            }
            return Err("No device GPS fix is available. Enter coordinates as lat, lon.".to_owned());
        }
        Err("Enter coordinates as lat, lon. tinyclient never estimates your location from your IP.".to_owned())
    }

    fn submit_one_time_location(&mut self, cx: &mut Context<Self>) {
        let Some(target) = self.target.clone() else { return };
        let phone = crate::gui::phone::active();
        let point = match self.resolve_location_point(cx, phone) {
            Ok(pt) => pt,
            Err(why) => {
                if let Some(form) = self.location_composer.as_mut() {
                    form.error = Some(why);
                }
                cx.notify();
                return;
            }
        };
        let reply_to = self.reply.as_ref().map(|r| r.id.clone());
        let client_id = format!("loc{}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis());
        if let Some(form) = self.location_composer.as_mut() {
            form.sending = true;
            form.error = None;
        }
        cx.notify();

        let conv = target.key;
        cx.spawn(async move |this, cx| {
            let answer = ask_async(Request::SendLocation {
                conversation: conv,
                client_id,
                point,
                reply_to,
            })
            .await;
            let _ = this.update(cx, |this, cx| {
                match answer {
                    Ok(Response::Ok) => {
                        this.location_composer = None;
                        this.reply = None;
                    }
                    Ok(Response::Error { detail, .. }) => {
                        if let Some(form) = this.location_composer.as_mut() {
                            form.sending = false;
                            form.error = Some(detail);
                        }
                    }
                    Err(err) => {
                        if let Some(form) = this.location_composer.as_mut() {
                            form.sending = false;
                            form.error = Some(err.to_string());
                        }
                    }
                    _ => {
                        this.location_composer = None;
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn submit_live_location(&mut self, period_secs: u32, cx: &mut Context<Self>) {
        let Some(target) = self.target.clone() else { return };
        let point = match self.resolve_location_point(cx, true) {
            Ok(pt) => pt,
            Err(why) => {
                if let Some(form) = self.location_composer.as_mut() {
                    form.error = Some(why);
                }
                cx.notify();
                return;
            }
        };
        let proximity = if target.kind == ConversationKind::Direct {
            self.location_composer
                .as_ref()
                .and_then(|f| f.proximity.read(cx).text().trim().parse::<u32>().ok())
                .filter(|&r| r > 0)
        } else {
            None
        };
        let reply_to = self.reply.as_ref().map(|r| r.id.clone());
        let client_id = format!("live{}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis());
        if let Some(form) = self.location_composer.as_mut() {
            form.sending = true;
            form.error = None;
        }
        cx.notify();

        let conv = target.key;
        cx.spawn(async move |this, cx| {
            let answer = ask_async(Request::StartLiveLocation {
                conversation: conv,
                client_id,
                point,
                period_secs,
                proximity_alert_radius: proximity,
                reply_to,
            })
            .await;
            let _ = this.update(cx, |this, cx| {
                match answer {
                    Ok(Response::LiveLocation { .. }) => {
                        this.location_composer = None;
                        this.reply = None;
                    }
                    Ok(Response::Error { detail, .. }) => {
                        if let Some(form) = this.location_composer.as_mut() {
                            form.sending = false;
                            form.error = Some(detail);
                        }
                    }
                    Err(err) => {
                        if let Some(form) = this.location_composer.as_mut() {
                            form.sending = false;
                            form.error = Some(err.to_string());
                        }
                    }
                    _ => {
                        this.location_composer = None;
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn location_composer_panel(&self, window: &Window, cx: &mut Context<Self>) -> Option<Div> {
        let form = self.location_composer.as_ref()?;
        let target = self.target.as_ref()?;
        let phone = crate::gui::phone::active();
        let is_direct = target.kind == ConversationKind::Direct;

        let heading = if phone {
            format!("Share location in {}", target.title)
        } else {
            format!("Send coordinates to {}", target.title)
        };
        let note = if phone {
            "Choose current location or pick a live duration. Live sharing never starts until you pick a chat and duration."
        } else {
            "Typed coordinates only — tinyclient never guesses your location from your IP."
        };

        let live_row = phone.then(|| {
            let selected = form.selected_period;
            let presets = protocol::LIVE_LOCATION_PRESETS.iter().enumerate().map(|(ix, &(secs, label))| {
                let is_selected = selected == Some(secs);
                button(
                    ("live-loc-preset", ix),
                    if is_selected { ButtonKind::Primary } else { ButtonKind::Secondary },
                    label,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(f) = this.location_composer.as_mut() {
                        f.selected_period = Some(secs);
                        f.error = None;
                    }
                    cx.notify();
                }))
            });
            div()
                .flex()
                .flex_col()
                .gap(px(6.))
                .child(div().type_small().font_weight(theme::MEDIUM).text_color(theme::text_soft()).child("Share live location for:"))
                .child(div().flex().flex_wrap().items_center().gap(px(6.)).children(presets))
                .children(is_direct.then(|| {
                    crate::gui::components::field_on(form.proximity.focus_handle(cx).is_focused(window), theme::raised())
                        .child(div().flex_1().min_w_0().child(form.proximity.clone()))
                }))
                .children(selected.map(|secs| {
                    button("live-loc-start", ButtonKind::Primary, if form.sending { "Starting…" } else { "Start live location" })
                        .when(!form.sending, |b| b.on_click(cx.listener(move |this, _, _, cx| this.submit_live_location(secs, cx))))
                }))
        });

        Some(
            div()
                .mb(px(6.))
                .p(px(10.))
                .rounded(px(theme::R_FLOAT))
                .bg(theme::raised())
                .border_1()
                .border_color(theme::hairline())
                .flex()
                .flex_col()
                .gap(px(8.))
                .child(div().type_small().font_weight(theme::SEMIBOLD).text_color(theme::text()).child(heading))
                .child(div().type_small().text_color(theme::text_faint()).child(note))
                .child(
                    crate::gui::components::field_on(form.coords.focus_handle(cx).is_focused(window), theme::raised())
                        .child(div().flex_1().min_w_0().child(form.coords.clone())),
                )
                .children(live_row)
                .children(form.error.as_ref().map(|err| {
                    div().type_small().text_color(theme::danger()).child(err.clone())
                }))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_end()
                        .gap(px(6.))
                        .child(button("loc-cancel", ButtonKind::Ghost, "Cancel").on_click(cx.listener(|this, _, _, cx| {
                            this.location_composer = None;
                            cx.notify();
                        })))
                        .child(
                            button(
                                "loc-send-once",
                                ButtonKind::Primary,
                                if form.sending {
                                    "Sending…"
                                } else if phone {
                                    "Send current location"
                                } else {
                                    "Send location"
                                },
                            )
                            .when(!form.sending, |b| b.on_click(cx.listener(|this, _, _, cx| this.submit_one_time_location(cx)))),
                        ),
                ),
        )
    }

    fn attach_files(&mut self, cx: &mut Context<Self>) {
        let Some(target) = self.target.clone().filter(|target| target.locked().is_none())
        else {
            return;
        };
        if !self.controls().attach {
            return;
        }
        #[cfg(any(target_os = "android", target_os = "ios"))]
        {
            let Some(picked) = crate::mobile_share::pick() else { return };
            cx.spawn(async move |this, cx| {
                match picked.await {
                    Ok(Ok(mut items)) => {
                        let _ = this.update(cx, |this, cx| {
                            this.stage_files_for(target, std::mem::take(&mut items.files), true, cx);
                        });
                    }
                    Ok(Err(message)) => {
                        let _ = this.update(cx, |this, cx| this.tell(&target.key, (message.into(), Tone::Refused), cx));
                    }
                    Err(_) => {}
                }
            }).detach();
        }
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        {
            let asked = cx.prompt_for_paths(PathPromptOptions { files: true, directories: false, multiple: true, prompt: Some("Attach".into()) });
            cx.spawn(async move |this, cx| {
                if let Ok(Ok(Some(paths))) = asked.await {
                    let _ = this.update(cx, |this, cx| this.stage_files_for(target, paths, false, cx));
                }
            })
            .detach();
        }
    }

    /// When a network has no GIF catalog (`!can.gifs`), the button asks for a `.gif` file and stages it like any other attachment.
    fn attach_gif(&mut self, cx: &mut Context<Self>) {
        let controls = self.controls();
        if !controls.gif || controls.tabs.contains(&Tab::Gifs) || self.target.as_ref().is_none_or(|target| target.locked().is_some()) {
            return;
        }
        let Some(target) = self.target.clone() else {
            return;
        };
        let key = target.key.clone();
        let asked = cx.prompt_for_paths(PathPromptOptions { files: true, directories: false, multiple: true, prompt: Some("Attach a GIF file".into()) });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = asked.await {
                let _ = this.update(cx, |this, cx| {
                    let gifs: Vec<PathBuf> = paths
                        .into_iter()
                        .filter(|path| path.extension().and_then(|ext| ext.to_str()).is_some_and(|ext| ext.eq_ignore_ascii_case("gif")))
                        .collect();
                    if gifs.is_empty() {
                        this.tell(&key, ("Choose a GIF.".to_owned(), Tone::Refused), cx);
                        return;
                    }
                    this.stage_files_for(target, gifs, false, cx);
                });
            }
        })
        .detach();
    }

    pub(super) fn remove_chip(&mut self, id: u64, cx: &mut Context<Self>) {
        if let Some(at) = self.tray.iter().position(|chip| chip.id == id) {
            let chip = self.tray.remove(at);
            // The note is chatd's file: taking the chip back gives the recording in.
            if rec::holds_the_note(&self.note, &chip) {
                ask_later(cx, Request::Record(RecordRequest::Forget), |_, _| {});
                self.note = None;
            }
            delete_later(chip.made());
        }
        self.chip_menu = None;
        if self.alt_for.as_ref().is_some_and(|(open, _)| !self.tray.iter().any(|chip| chip.id == *open)) {
            self.alt_for = None;
        }
        self.caption = None;
        self.focus_next = true;
        cx.notify();
    }

    pub(super) fn toggle_chip(&mut self, id: u64, change: impl FnOnce(&mut Staged), cx: &mut Context<Self>) {
        if let Some(chip) = self.tray.iter_mut().find(|chip| chip.id == id) {
            change(chip);
        }
        self.chip_menu = None;
        cx.notify();
    }

    /// A drag of files moved: whether it is over this conversation, and whether it is only
    /// folders. `bounds` are the dock's.
    fn drag_moved(&mut self, position: Point<Pixels>, bounds: Bounds<Pixels>, paths: &[PathBuf], cx: &mut Context<Self>) {
        self.anchors.dock.set(Some(bounds));
        let accepts = self.controls().attach && self.target.as_ref().is_some_and(|target| target.locked().is_none());
        let inside = accepts
            && position.x >= bounds.left()
            && position.x <= bounds.right()
            && position.y <= bounds.bottom()
            && f32::from(position.y) >= theme::STRIP;
        let folders = match &self.drag {
            Some(drag) if drag.paths == paths => drag.folders,
            _ => !paths.is_empty() && paths.iter().all(|path| path.is_dir()),
        };
        let next = Some(DragOver { paths: paths.to_vec(), folders, inside });
        if self.drag != next {
            self.drag = next;
            cx.notify();
        }
    }

    fn dropped(&mut self, paths: &ExternalPaths, cx: &mut Context<Self>) {
        let inside = self.drag.take().is_some_and(|drag| drag.inside);
        if inside || self.drag.is_none() {
            self.stage_paths(paths.paths().to_vec(), cx);
        }
        cx.notify();
    }

    // The picker.

    fn toggle_picker(&mut self, tab: Tab, window: &mut Window, cx: &mut Context<Self>) {
        let Some(target) = self.target.clone().filter(|target| target.locked().is_none()) else {
            return;
        };
        let controls = self.controls();
        if !controls.tabs.contains(&tab) {
            return;
        }
        if let Some(picking) = &self.picking {
            let open = picking.picker.read(cx).tab();
            if open == tab {
                self.close_picker(cx);
                self.focus_next = true;
            } else {
                picking.picker.update(cx, |picker, cx| picker.switch(tab, cx));
            }
            cx.notify();
            return;
        }
        self.close_list(cx);
        let space = match target.can.custom_emoji {
            EmojiScope::Space => target.space_key(),
            _ => None,
        };
        let setup = Setup {
            account: Some(target.key.account()),
            network: Some(target.key.network),
            space,
            tabs: controls.tabs.clone(),
            open: tab,
            custom: controls.custom_emoji,
            known: Vec::new(),
            reacting: false,
            rules: None,
            save_gif: target.can.save_gif,
        };
        let picker = cx.new(|cx| Picker::open(setup, window, cx));
        let listening = cx.subscribe_in(&picker, window, |this, _, event: &PickerEvent, window, cx| {
            // Shift-Return: chosen, and the picker stays open with its search focused.
            let (event, keep) = match event {
                PickerEvent::Kept(inner) => (inner.as_ref(), true),
                // A refetch lands in place; the picker stays open for it.
                PickerEvent::Refreshed => (event, true),
                event => (event, false),
            };
            match event {
                PickerEvent::Picked(text) => this.insert_text(text, cx),
                PickerEvent::Custom { name, id, animated } => this.insert_custom(name, id, *animated, cx),
                PickerEvent::Send(pick) => this.send_pick(pick.clone(), cx),
                PickerEvent::OpenUrl(url) => {
                    let url = url.clone();
                    let _ = this.shell.update(cx, |shell, cx| shell.open_external_link(&url, window, cx));
                }
                // The picker's list was refetched: ours is stale, to be asked again on next use.
                PickerEvent::Refreshed => {
                    this.customs_generation = this.customs_generation.wrapping_add(1);
                    this.customs_for = None;
                    this.customs.clear();
                }
                PickerEvent::Kept(_) | PickerEvent::Closed => {}
            }
            if !keep {
                this.close_picker(cx);
                window.focus(&this.input.focus_handle(cx), cx);
            }
        });
        self.picking = Some(Picking { picker, _listening: listening });
        cx.notify();
    }

    fn close_picker(&mut self, cx: &mut Context<Self>) {
        if self.picking.take().is_some() {
            cx.notify();
        }
    }

    fn insert_text(&mut self, text: &str, cx: &mut Context<Self>) {
        self.input.update(cx, |input, cx| input.insert(text, cx));
    }

    /// A custom emoji goes in as its `:name:`, a token the network's own form replaces at send.
    fn insert_custom(&mut self, name: &str, id: &str, animated: bool, cx: &mut Context<Self>) {
        self.follow_text(cx);
        let start = self.input.read(cx).cursor();
        self.input.update(cx, |input, cx| input.insert(name, cx));
        self.follow_text(cx);
        let id = mention::emoji_token_id(id, animated);
        self.tokens.push(Token { range: start..start + name.len(), label: name.to_owned(), kind: mention::Kind::Emoji, id });
        self.follow_text(cx);
        cx.notify();
    }

    /// The window's own file landed: a picker's still or a custom emoji.
    fn media_landed(&mut self, file: &protocol::MediaFile, cx: &mut Context<Self>) {
        if let Some(picking) = &self.picking {
            picking.picker.update(cx, |picker, cx| picker.media_landed(file, cx));
        }
        if let Some(custom) = self.customs.iter_mut().find(|custom| custom.file.as_ref().is_some_and(|held| held.id == file.id)) {
            if let Some(held) = custom.file.as_mut() {
                held.path = file.path.clone();
            }
            cx.notify();
        }
    }

    /// Keys pressed with no field focused: they are typed here.
    fn type_text(&mut self, text: &str, cx: &mut Context<Self>) {
        self.input.update(cx, |input, cx| input.insert(text, cx));
    }

    pub(in crate::gui) fn can_type(&self) -> bool {
        self.target.as_ref().is_some_and(|target| self.locked_for(target).is_none())
    }

    fn refresh_placeholder(&mut self, cx: &mut Context<Self>) {
        if let Some(target) = &self.target {
            let hint = placeholder_for(target, self.thread, self.reply.is_some());
            self.input.update(cx, |input, cx| {
                input.set_placeholder(hint);
                cx.notify();
            });
        }
    }

    // Reply and edit.

    fn reply_to(&mut self, message: &Message, cx: &mut Context<Self>) {
        let Some(target) = &self.target else {
            return;
        };
        if target.locked().is_some() || !replies_inline(target.key.network) || message.state != SendState::Sent || message.deleted {
            return;
        }
        self.end_edit(cx);
        self.reply = Some(Reply { id: message.id.clone(), name: message.sender.name.clone(), snippet: snippet(message) });
        self.refresh_placeholder(cx);
        self.focus_next = true;
        cx.notify();
    }

    /// Puts one of my messages in the field to be changed. What was being typed is set aside,
    /// its chips with it: an edit is text only.
    fn edit(&mut self, message: &Message, cx: &mut Context<Self>) {
        // An existing revision owns its tray. A scan must settle against the
        // ordinary draft before an edit can take its place.
        if self.sending || self.editing.is_some() || self.scan_blocks_current()
            || self.target.as_ref().is_none_or(|target| target.locked().is_some() || !target.can_edit(message, now()))
        {
            return;
        }
        self.save_draft(cx);
        self.draft_timer = None;
        self.follow_text(cx);
        let stash = Draft {
            text: self.input.read(cx).text().to_owned(),
            subject: self.subject.read(cx).text().trim().to_owned(),
            tokens: self.tokens.clone(),
            files: std::mem::take(&mut self.tray),
            note: self.caption.clone(),
            reply: None,
        };
        let reply = self.reply.take();
        let (text, tokens) = mention::source(message);
        let has_media = !message.attachments.is_empty();
        let removable: Vec<(String, String)> = message
            .attachments
            .iter()
            .filter(|a| !a.sticker && a.file.id.starts_with("att:"))
            .map(|a| {
                let name = if a.name.is_empty() { a.file.id.clone() } else { a.name.clone() };
                (a.file.id.clone(), name)
            })
            .collect();
        self.editing = Some(Editing {
            message: Box::new(message.clone()),
            pending: None,
            original: text.clone(),
            original_tokens: tokens.clone(),
            original_attachments: removable.clone(),
            attachments: removable,
            has_media,
            stash,
            reply,
        });
        self.set_field(&Draft { text, subject: String::new(), tokens, files: Vec::new(), note: None, reply: None }, cx);
        self.close_picker(cx);
        self.caption = None;
        self.armed = None;
        self.focus_next = true;
        if live() {
            if let Some(target) = self.target.as_ref().filter(|t| t.key.network == Network::Discord) {
                let key = target.key.clone();
                let id = message.id.clone();
                let msg = message.clone();
                let this = cx.weak_entity();
                ask_later(cx, Request::Source { conversation: key.clone(), message_id: id.clone() }, move |answer, cx| {
                    let Ok(Response::Source { text: raw }) = answer else {
                        return;
                    };
                    let _ = this.update(cx, |this, cx| {
                        let same_target = this.target.as_ref().is_some_and(|t| t.key == key);
                        let unchanged = this.editing.as_ref().is_some_and(|e| {
                            e.message.id == id && e.pending.is_none() && e.original_matches(this.input.read(cx).text(), &this.tokens)
                        });
                        if same_target && unchanged {
                            let (field, tokens) = mention::from_source(&raw, &msg);
                            if let Some(editing) = this.editing.as_mut() {
                                editing.original = field.clone();
                                editing.original_tokens.clone_from(&tokens);
                            }
                            this.set_field(&Draft { text: field, subject: String::new(), tokens, files: Vec::new(), note: None, reply: None }, cx);
                            cx.notify();
                        }
                    });
                });
            }
        }
        cx.notify();
    }

    /// Leaves edit mode, saved or not, and puts back what was being typed.
    fn end_edit(&mut self, cx: &mut Context<Self>) {
        let Some(editing) = self.editing.take() else {
            return;
        };
        if editing.pending.is_some() {
            self.sending = false;
        }
        self.set_field(&editing.stash, cx);
        let replaced = std::mem::replace(&mut self.tray, editing.stash.files);
        delete_later(replaced.into_iter().filter(|chip| chip.owned).map(|chip| chip.path).collect());
        self.reply = editing.reply;
        self.refresh_placeholder(cx);
        self.caption = None;
        cx.notify();
    }

    /// Up in an empty field: my newest message here, from the store.
    fn edit_last(&mut self, cx: &mut Context<Self>) {
        let Some(target) = self.target.as_ref().filter(|target| target.locked().is_none()) else {
            return;
        };
        if self.editing.is_some() || !self.tray.is_empty() {
            return;
        }
        let key = target.key.clone();
        let request = Request::Messages { conversation: key.clone(), page: Page::Newest, limit: LAST_MINE };
        let this = cx.weak_entity();
        ask_later(cx, request, move |answer, cx| {
            let Ok(Response::Messages { messages, .. }) = answer else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                let Some(target) = this.target.as_ref().filter(|target| target.key == key) else {
                    return;
                };
                if this.editing.is_none() && this.tray.is_empty() && this.input.read(cx).text().is_empty() {
                    let at = now();
                    if let Some(mine) = messages.iter().rev().find(|message| target.can_edit(message, at)) {
                        this.edit(mine, cx);
                    }
                }
            });
        });
    }

    fn save_edit(&mut self, target: &Target, cx: &mut Context<Self>) {
        if self.editing.as_ref().is_some_and(|edit| !target.can_edit(&edit.message, now())) {
            self.caption = Some(("This message can no longer be edited.".into(), Tone::Refused));
            cx.notify();
            return;
        }
        self.follow_text(cx);
        let field = self.input.read(cx).text().to_owned();
        let Some((id, unchanged, attachments_changed, kept_ids, has_media)) = self.editing.as_ref().map(|editing| {
            let changed = editing.attachments != editing.original_attachments;
            let ids: Vec<String> = editing.attachments.iter().map(|(id, _)| id.clone()).collect();
            // Media this pane cannot take off the message still keeps it from being empty.
            let has_media = editing.has_media && editing.original_attachments.is_empty();
            (editing.message.id.clone(), editing.original_matches(&field, &self.tokens), changed, ids, has_media)
        }) else {
            return;
        };
        let replacement = self.tray.iter().filter_map(Staged::outgoing).next();
        if replacement.is_none() && unchanged && !attachments_changed {
            self.end_edit(cx);
            return;
        }
        if replacement.is_none() && !has_media && field.trim().is_empty() && kept_ids.is_empty() {
            // Nothing left in the message: leave edit mode and offer Delete confirmation.
            let delete_id = id.clone();
            self.end_edit(cx);
            let _ = self.shell.update(cx, |shell, cx| shell.confirm_delete_message(&delete_id, cx));
            return;
        }
        if !live() {
            return;
        }
        let key = target.key.clone();
        let (wire, spans) = length::edit_with_spans(&field, &self.tokens, &target.can);
        // A caption keeps its own limit in characters; a text is counted as its network counts it.
        let (counted, limit, unit) = if has_media || replacement.is_some() {
            (wire.chars().count(), target.can.caption_limit, "")
        } else {
            length::measure(&wire, &target.can)
        };
        if let Some(words) = length::edit_refusal(counted, limit, unit) {
            self.caption = Some((words, Tone::Refused));
            cx.notify();
            return;
        }
        let request = match replacement {
            Some(file) => Request::EditMedia {
                conversation: key.clone(),
                message_id: id.clone(),
                file,
                text: wire,
                spans,
                invert_media: false,
            },
            None => Request::Edit {
                conversation: key.clone(),
                message_id: id.clone(),
                text: wire,
                spans,
                suppress_embeds: false,
                keep_attachments: attachments_changed.then_some(kept_ids),
            },
        };
        let Some(edit) = self.editing.as_mut() else { return };
        let save = Rc::new(EditSave {
            text: field,
            tokens: self.tokens.clone(),
            files: self.tray.clone(),
            attachments: edit.attachments.clone(),
        });
        edit.pending = Some(save.clone());
        self.sending = true;
        cx.notify();
        // The originating window may close or hand the draft to another field
        // before the answer. Find the current owner of this exact submission.
        let shell = self.shell.clone();
        ask_later(cx, request, move |answer, cx| {
            let Some(shell) = shell.upgrade() else { return };
            let owner = shell.read(cx).composers().into_iter().find(|composer| {
                let composer = composer.read(cx);
                composer.editing.as_ref().is_some_and(|edit| edit.awaiting(&save))
                    || composer.parked_edits.get(&key).is_some_and(|(edit, _)| edit.awaiting(&save))
            });
            if let Some(owner) = owner {
                owner.update(cx, |this, cx| this.edit_answered(&key, &save, answer, cx));
            }
        });
    }

    fn edit_answered(&mut self, key: &Key, save: &Rc<EditSave>, answer: std::io::Result<Response>, cx: &mut Context<Self>) {
        let refused = match answer {
            Ok(Response::Ok) => None,
            Ok(Response::Error { detail, .. }) => Some((format!("Not saved. {detail}"), Tone::Refused)),
            Ok(_) => Some(("Not saved. tinyclient's background process answered something it should not have.".to_owned(), Tone::Refused)),
            Err(_) => Some((format!("{NOT_ANSWERING} Not saved."), Tone::Refused)),
        };
        if let Some((edit, revision)) = self.parked_edits.get_mut(key).filter(|(edit, _)| edit.awaiting(save)) {
            if edit.answer_away(save, revision, refused) {
                let files = revision.files.iter().flat_map(Staged::made).collect();
                self.parked_edits.remove(key);
                delete_later(files);
            }
            return;
        }
        let Some(edit) = self.editing.as_mut().filter(|edit| edit.awaiting(save)) else { return };
        self.sending = false;
        self.caption = refused;
        if self.caption.is_some() {
            edit.pending = None;
        } else if edit.accept(save, self.input.read(cx).text(), &self.tokens, &self.tray) {
            self.end_edit(cx);
        }
        cx.notify();
    }

    // Completion.

    fn close_list(&mut self, cx: &mut Context<Self>) {
        self.list = None;
        self.colon = None;
        self.app_slash = None;
        self.slash = None;
        self.lookup = None;
        self.slash_lookup = None;
        self.input.update(cx, |input, _| input.set_list_open(false));
    }

    fn show_list(&mut self, list: List, cx: &mut Context<Self>) {
        // Return and the arrows are the list's only while it has a row to give.
        let open = !list.rows.is_empty();
        self.list = Some(list);
        self.colon = None;
        self.app_slash = None;
        self.slash = None;
        self.input.update(cx, |input, _| input.set_list_open(open));
    }

    /// Runs a slash command via `Request::RunCommand`, clearing the composer on acceptance.
    fn run_slash_command(
        &mut self,
        conversation: Key,
        cmd: protocol::AppCommand,
        arguments: Vec<protocol::CommandArg>,
        cx: &mut Context<Self>,
    ) {
        let files: Vec<OutgoingFile> = self.tray.iter().filter_map(Staged::outgoing).collect();
        let request = Request::RunCommand {
            conversation: conversation.clone(),
            command_id: cmd.id,
            application_id: cmd.application_id,
            version: cmd.version,
            kind: cmd.kind,
            name: cmd.name.clone(),
            arguments,
            target_id: None,
            files,
        };
        let sent = self.begin_action(cx);
        self.close_list(cx);
        self.app_slash_dismissed = false;
        cx.notify();
        let this = cx.weak_entity();
        ask_later(cx, request, move |answer, cx| {
            let _ = this.update(cx, |this, cx| {
                if !this.action_answered(&conversation, &sent, cx) {
                    return;
                }
                match answer {
                    Ok(Response::Ok) => {
                        this.input.update(cx, |input, cx| input.clear(cx));
                        this.tokens.clear();
                        this.seen.clear();
                        this.tray.clear();
                        this.reply = None;
                        this.caption = None;
                        this.store_draft(conversation, String::new(), cx);
                    }
                    Ok(Response::Error { detail, .. }) => {
                        this.caption = Some((detail, Tone::Refused));
                    }
                    Err(_) => {
                        this.caption = Some((NOT_ANSWERING.to_owned(), Tone::Refused));
                    }
                    _ => {}
                }
                cx.notify();
            });
        });
    }

    /// Lazily fetches the conversation's slash commands once per conversation.
    fn ask_slash_commands(&mut self, key: &Key, cx: &mut Context<Self>) {
        if self.slash_loaded.contains(key) || !live() {
            return;
        }
        self.slash_loaded.insert(key.clone());
        let key = key.clone();
        let request = Request::Commands {
            conversation: key.clone(),
            query: String::new(),
            kind: Some(protocol::CommandKind::ChatInput),
        };
        let this = cx.weak_entity();
        ask_later(cx, request, move |answer, cx| {
            let Ok(Response::Commands { commands }) = answer else {
                // A refusal or a dropped answer must not stick, or the next `/` never asks again.
                let _ = this.update(cx, |this, _| {
                    this.slash_loaded.remove(&key);
                });
                return;
            };
            let _ = this.update(cx, |this, cx| {
                this.app_commands.insert(key.clone(), commands);
                if this.target.as_ref().is_some_and(|t| t.key == key) {
                    this.look_up(cx);
                }
                cx.notify();
            });
        });
    }

    /// Fills the composer with `/name ` and opens command completion/options.
    fn fill_command(&mut self, name: &str, cx: &mut Context<Self>) {
        let name = name.trim().trim_start_matches('/');
        if name.is_empty() {
            return;
        }
        let filled = format!("/{name} ");
        self.app_slash_dismissed = false;
        self.input.update(cx, |input, cx| input.set_text(&filled, cx));
        self.follow_text(cx);
        self.look_up(cx);
        cx.notify();
    }

    fn look_up_slash(&mut self, target: &Target, text: &str, caret: usize, cx: &mut Context<Self>) -> bool {
        // Only Discord has app commands to ask for. Elsewhere a `/` belongs to the lists that
        // come after this one (Slack's commands, a Telegram bot's), and nothing is asked.
        if self.editing.is_some() || !text.starts_with('/') || target.key.network != Network::Discord {
            self.app_slash_dismissed = false;
            self.app_slash = None;
            self.slash_lookup = None;
            return false;
        }
        self.ask_slash_commands(&target.key, cx);
        if self.app_slash_dismissed {
            self.close_list(cx);
            return true;
        }
        let commands = self.app_commands.get(&target.key).cloned().unwrap_or_default();
        if let Some(query) = slash::command_trigger(text, caret) {
            let matched = slash::filter(&commands, query);
            let open = !matched.is_empty();
            self.list = None;
            self.colon = None;
            self.lookup = None;
            self.slash_lookup = None;
            self.app_slash = open.then_some(slash::List { mode: slash::Mode::Commands(matched), selected: 0 });
            self.input.update(cx, |input, _| input.set_list_open(open));
            return true;
        }
        if let Some(active) = slash::active_option(text, caret, &commands) {
            if !active.option.autocomplete {
                let choices = slash::filter_choices(&active.option.choices, &active.typed);
                let open = !choices.is_empty();
                self.list = None;
                self.colon = None;
                self.lookup = None;
                self.slash_lookup = None;
                self.app_slash = open.then_some(slash::List {
                    mode: slash::Mode::Choices {
                        command: active.command,
                        option: active.option.name,
                        replace_start: active.replace_start,
                        choices,
                    },
                    selected: 0,
                });
                self.input.update(cx, |input, _| input.set_list_open(open));
                return true;
            }
            if live() {
                let conversation = target.key.clone();
                let command = active.command.clone();
                let option_name = active.option.name.clone();
                let replace_start = active.replace_start;
                let mut options = active.filled.clone();
                if let Some(existing) = options.iter_mut().find(|a| a.name == option_name) {
                    existing.value = active.typed.clone();
                } else {
                    options.push(protocol::CommandArg {
                        name: option_name.clone(),
                        value: active.typed.clone(),
                        kind: active.option.kind,
                    });
                }
                let request = Request::CommandAutocomplete {
                    conversation: conversation.clone(),
                    command_id: command.id.clone(),
                    application_id: command.application_id.clone(),
                    version: command.version.clone(),
                    name: command.name.clone(),
                    options,
                    focused: option_name.clone(),
                };
                self.slash_lookup = Some(cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(LOOKUP_QUIET).await;
                    let answer = ask_async(request).await;
                    let _ = this.update(cx, |this, cx| {
                        if this.target.as_ref().is_none_or(|t| t.key != conversation) {
                            return;
                        }
                        if let Ok(Response::CommandChoices { choices }) = answer {
                            let open = !choices.is_empty();
                            this.app_slash = open.then_some(slash::List {
                                mode: slash::Mode::Choices {
                                    command,
                                    option: option_name,
                                    replace_start,
                                    choices,
                                },
                                selected: 0,
                            });
                            this.input.update(cx, |input, _| input.set_list_open(open));
                            cx.notify();
                        }
                    });
                }));
                return true;
            }
        }
        self.app_slash = None;
        self.slash_lookup = None;
        false
    }

    fn complete_app_slash(&mut self, row: usize, cx: &mut Context<Self>) {
        let Some(list) = self.app_slash.take() else {
            return;
        };
        self.close_list(cx);
        self.follow_text(cx);
        let (caret, text_len) = {
            let input = self.input.read(cx);
            (input.cursor(), input.text().len())
        };
        match list.mode {
            slash::Mode::Commands(commands) => {
                let Some(cmd) = commands.get(row) else {
                    return;
                };
                let replacement = if cmd.options.is_empty() {
                    format!("/{}", cmd.name)
                } else {
                    format!("/{} ", cmd.name)
                };
                let end = caret.min(text_len);
                self.input.update(cx, |input, cx| input.replace(0..end, &replacement, cx));
                self.follow_text(cx);
                self.look_up(cx);
            }
            slash::Mode::Choices { replace_start, choices, .. } => {
                let Some(choice) = choices.get(row) else {
                    return;
                };
                let start = replace_start.min(caret).min(text_len);
                let end = caret.min(text_len);
                let val = if choice.value.contains(char::is_whitespace) {
                    format!("\"{}\" ", choice.value)
                } else {
                    format!("{} ", choice.value)
                };
                self.input.update(cx, |input, cx| input.replace(start..end, &val, cx));
                self.follow_text(cx);
                self.look_up(cx);
            }
        }
        cx.notify();
    }

    /// The people the shell already holds who could be meant: those typing here.
    fn known(&self, key: &Key) -> Vec<Person> {
        let typists = self.hub.typists_in(key);
        typists.iter().filter_map(|typist| self.hub.person(&Key { id: typist.id.clone(), ..key.clone() })).collect()
    }

    /// After a keystroke: what the caret is completing, narrowed at once from the rows on show
    /// and asked of the store once the keys rest. `:` is answered here, from the table.
    fn look_up(&mut self, cx: &mut Context<Self>) {
        let Some(target) = self.target.clone() else {
            return;
        };
        let (text, caret) = {
            let input = self.input.read(cx);
            (input.text().to_owned(), input.cursor())
        };
        if self.look_up_slash(&target, &text, caret, cx) {
            return;
        }
        if target.key.network == Network::Slack && self.editing.is_none() {
            if let Some(prefix) = slack_slash_trigger(&text, caret) {
                if self.slash_dismissed {
                    self.close_list(cx);
                    return;
                }
                self.ask_slash(&target, cx);
                let needle = prefix.to_ascii_lowercase();
                let source = self
                    .slash_commands
                    .get(&target.key.account())
                    .cloned()
                    .unwrap_or_else(default_slack_slash_commands);
                let rows: Vec<protocol::SlashCommand> = source
                    .into_iter()
                    .filter(|cmd| cmd.command.to_ascii_lowercase().starts_with(&needle))
                    .take(8)
                    .collect();
                let open = !rows.is_empty();
                self.list = None;
                self.colon = None;
                self.lookup = None;
                self.slash = Some(SlashList { rows, selected: 0 });
                self.input.update(cx, |input, _| input.set_list_open(open));
                return;
            }
        }
        self.slash = None;
        self.slash_dismissed = false;
        if let Some(found) = colon::trigger(&text, caret) {
            if self.colon_dismissed == Some(found.start) {
                self.close_list(cx);
                return;
            }
            self.ask_customs(&target, cx);
            let list = colon::List::new(found, &picker::emoji::recent(), &self.customs);
            let open = !list.cells.is_empty();
            self.list = None;
            self.lookup = None;
            self.colon = Some(list);
            self.input.update(cx, |input, _| input.set_list_open(open));
            return;
        }
        self.colon = None;
        self.colon_dismissed = None;
        let Some(trigger) = mention::trigger(&text, caret, &self.tokens) else {
            self.dismissed = None;
            self.close_list(cx);
            return;
        };
        if target.key.network == Network::Teams && trigger.kind == mention::Kind::Person && live() {
            if let Some(space_key) = target.space_key() {
                if self.space_tags_asked.insert(space_key.clone()) {
                    let this = cx.weak_entity();
                    ask_later(cx, Request::SpaceTags { space: space_key.clone() }, move |answer, cx| {
                        if let Ok(Response::SpaceTags { space, tags }) = answer {
                            let _ = this.update(cx, |this, cx| {
                                this.space_tags.insert(space, tags);
                                this.look_up(cx);
                                cx.notify();
                            });
                        }
                    });
                }
            }
        }
        let request = complete::request(&trigger, &target.key, target.space.as_deref());
        let (Some(request), false) = (request, self.dismissed == Some(trigger.start)) else {
            self.close_list(cx);
            return;
        };
        let rows = match &self.list {
            Some(list) => list.narrowed(&trigger),
            None if trigger.kind == mention::Kind::Person => complete::people(self.known(&target.key), Vec::new(), &target.key.account(), &trigger.query),
            None => Vec::new(),
        };
        // A space after no match: this is a sentence, not a name.
        if rows.is_empty() && trigger.query.contains(char::is_whitespace) {
            self.dismissed = Some(trigger.start);
            self.close_list(cx);
            return;
        }
        self.show_list(List { trigger: trigger.clone(), rows, selected: 0 }, cx);
        // One timer, replaced by each key; a read that was overtaken is dropped with its task,
        // so the newest answer is the only one that lands.
        self.lookup = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(LOOKUP_QUIET).await;
            let answer = ask_async(request).await;
            let _ = this.update(cx, |this, cx| this.looked_up(&target, &trigger, answer, cx));
        }));
    }

    /// The Slack workspace's slash commands (built-ins + cached `commands.list`), asked once per account.
    fn ask_slash(&mut self, target: &Target, cx: &mut Context<Self>) {
        let account = target.key.account();
        if self.slash_asked.contains(&account) || !live() {
            return;
        }
        self.slash_asked.insert(account.clone());
        let this = cx.weak_entity();
        ask_later(cx, Request::SlashCommands { account: account.clone() }, move |answer, cx| {
            let Ok(Response::SlashCommands { commands }) = answer else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                this.slash_commands.insert(account, commands);
                this.look_up(cx);
                cx.notify();
            });
        });
    }

    /// The account's own emoji for `:`, asked the first time a colon list opens on it.
    fn ask_customs(&mut self, target: &Target, cx: &mut Context<Self>) {
        let account = target.key.account();
        let space = match target.can.custom_emoji {
            EmojiScope::None => return,
            EmojiScope::Space => target.space_key(),
            EmojiScope::All => None,
        };
        let scope = (account.clone(), space.clone());
        let wanted = Some(scope.clone());
        if self.customs_for == wanted {
            return;
        }
        self.customs_generation = self.customs_generation.wrapping_add(1);
        let generation = self.customs_generation;
        self.customs_for = wanted;
        self.customs.clear();
        let this = cx.weak_entity();
        cx.spawn(async move |_, cx| {
            // Catalogs page a few hundred at a time and `:` search reads everything loaded, so
            // every page is asked for, each page shown as it lands.
            let mut customs: Vec<Custom> = Vec::new();
            let mut cursor = None;
            for _ in 0..128 {
                let request = Request::Catalog { account: account.clone(), kind: CatalogKind::Emoji, space: space.clone(), query: String::new(), cursor: cursor.clone(), refresh: false };
                let Ok(Response::Catalog { items, cursor: next }) = ask_async(request).await else {
                    break;
                };
                customs.extend(items.into_iter().map(|item| Custom {
                    name: if item.name.starts_with(':') { item.name } else { format!(":{}:", item.name) },
                    id: item.id,
                    file: item.file,
                    pack: item.pack,
                    animated: item.animated,
                }));
                let shown = customs.clone();
                let mut stale = false;
                let _ = this.update(cx, |this, cx| {
                    if !customs_answer_is_current(this.customs_for.as_ref(), this.customs_generation, &scope, generation) {
                        stale = true;
                        return;
                    }
                    this.customs = shown;
                    this.look_up(cx);
                    cx.notify();
                });
                if stale {
                    return;
                }
                cursor = next;
                if cursor.is_none() {
                    break;
                }
            }
            let _ = this.update(cx, |this, cx| {
                if !customs_answer_is_current(this.customs_for.as_ref(), this.customs_generation, &scope, generation) {
                    return;
                }
                let missing: Vec<String> = this.customs.iter().filter_map(|custom| custom.file.as_ref()).filter(|file| file.path.is_none()).map(|file| file.id.clone()).collect();
                if !missing.is_empty() && live() {
                    ask_later(cx, Request::Fetch { account, ids: missing, size: Some(40), retry: false, span: None }, |_, _| {});
                }
                this.look_up(cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn looked_up(&mut self, target: &Target, trigger: &mention::Trigger, answer: std::io::Result<Response>, cx: &mut Context<Self>) {
        if self.list.as_ref().is_none_or(|list| list.trigger != *trigger) {
            return;
        }
        let account = target.key.account();
        let rows = match (answer, target.space.as_deref()) {
            (Ok(Response::People { people, .. }), _) => {
                self.hub.learn(&people);
                let mut rows = complete::people(self.known(&target.key), people, &account, &trigger.query);
                if target.key.network == protocol::Network::Tiny {
                    if let Some(shell) = self.shell.upgrade() {
                        let shell = shell.read(cx);
                        if let Some(community) = shell.tiny_state.community.as_ref().filter(|_| shell.tiny_state.account.as_ref() == Some(&account)) {
                            let can_everyone = community.access.as_ref().is_some_and(|a| a.has(protocol::TINY_MENTION_EVERYONE));
                            if can_everyone && mention::rank("everyone", "", &trigger.query).is_some() {
                                rows.push(complete::Row {
                                    kind: mention::Kind::Role,
                                    key: Key::new(&account, "everyone"),
                                    name: "everyone".to_owned(),
                                    handle: String::new(),
                                    second: "Notify everyone in this channel".to_owned(),
                                    person: None,
                                });
                            }
                            for role in &community.roles {
                                if role.default || (!role.mentionable && !can_everyone) {
                                    continue;
                                }
                                if mention::rank(&role.name, "", &trigger.query).is_some() {
                                    rows.push(complete::Row {
                                        kind: mention::Kind::Role,
                                        key: Key::new(&account, &role.id),
                                        name: role.name.clone(),
                                        handle: String::new(),
                                        second: "Role".to_owned(),
                                        person: None,
                                    });
                                }
                            }
                            rows.truncate(complete::ROWS);
                        }
                    }
                }
                if target.key.network == protocol::Network::Teams {
                    if let Some(space_key) = target.space_key() {
                        if let Some(tags) = self.space_tags.get(&space_key) {
                            for tag in tags {
                                if mention::rank(&tag.name, &tag.description, &trigger.query).is_some() {
                                    rows.push(complete::Row {
                                        kind: mention::Kind::Role,
                                        key: Key::new(&account, &tag.id),
                                        name: tag.name.clone(),
                                        handle: String::new(),
                                        second: format!("Tag · {} members", tag.member_count),
                                        person: None,
                                    });
                                }
                            }
                            rows.truncate(complete::ROWS);
                        }
                    }
                }
                rows
            }
            (Ok(Response::Members { members, .. }), _) => {
                self.hub.learn(&members);
                complete::people(self.known(&target.key), members, &account, &trigger.query)
            }
            (Ok(Response::Conversations { conversations, .. }), Some(space)) => complete::channels(conversations, &account, space, &trigger.query),
            _ => Vec::new(),
        };
        if rows.is_empty() && trigger.query.contains(char::is_whitespace) {
            self.dismissed = Some(trigger.start);
            self.close_list(cx);
        } else {
            self.show_list(List { trigger: trigger.clone(), rows, selected: 0 }, cx);
        }
        cx.notify();
    }

    fn step(&mut self, down: bool, cx: &mut Context<Self>) {
        if self.slash_open(cx) {
            let n = self.slash_rows(&self.slash_query(cx).unwrap_or_default()).len();
            if n > 0 {
                self.slash_at = if down { (self.slash_at + 1) % n } else { (self.slash_at + n - 1) % n };
            }
            cx.notify();
            return;
        }
        if let Some(commands) = &mut self.app_slash {
            commands.step(down);
        } else if let Some(slash) = &mut self.slash {
            slash.step(down);
        } else if let Some(colon) = &mut self.colon {
            colon.step(down);
        } else if let Some(list) = &mut self.list {
            list.step(down);
        }
        cx.notify();
    }

    fn complete_selected(&mut self, cx: &mut Context<Self>) {
        if let Some(command) = self.highlighted_slash(cx) {
            self.accept_slash(command, cx);
            return;
        }
        if let Some(selected) = self.app_slash.as_ref().map(|commands| commands.selected) {
            self.complete_app_slash(selected, cx);
        } else if let Some(selected) = self.slash.as_ref().map(|slash| slash.selected) {
            self.complete_slash(selected, cx);
        } else if let Some(selected) = self.colon.as_ref().map(|colon| colon.selected) {
            self.complete_colon(selected, cx);
        } else {
            let selected = self.list.as_ref().map_or(0, |list| list.selected);
            self.complete(selected, cx);
        }
    }

    fn complete_slash(&mut self, row: usize, cx: &mut Context<Self>) {
        let Some(list) = self.slash.take() else {
            return;
        };
        self.close_list(cx);
        self.follow_text(cx);
        let (caret, text_len) = {
            let input = self.input.read(cx);
            (input.cursor(), input.text().len())
        };
        let Some(cmd) = list.rows.get(row).filter(|_| caret <= text_len) else {
            return;
        };
        self.input.update(cx, |input, cx| input.replace(0..caret, &format!("{} ", cmd.command), cx));
        self.follow_text(cx);
        cx.notify();
    }

    /// Tab, Return or a click: the row's name takes the place of what was typed to find it,
    /// and is a mention from then on.
    fn complete(&mut self, row: usize, cx: &mut Context<Self>) {
        let Some(list) = self.list.take() else {
            return;
        };
        self.close_list(cx);
        self.follow_text(cx);
        let (caret, text_len) = {
            let input = self.input.read(cx);
            (input.cursor(), input.text().len())
        };
        let start = list.trigger.start;
        let Some(row) = list.rows.get(row).filter(|_| start < caret && caret <= text_len) else {
            return;
        };
        let label = row.label();
        self.input.update(cx, |input, cx| input.replace(start..caret, &format!("{label} "), cx));
        // The tokens are moved for this edit here, so the new one is not taken for part of it.
        self.follow_text(cx);
        self.tokens.push(Token { range: start..start + label.len(), label, kind: row.kind, id: row.key.id.clone() });
        self.follow_text(cx);
        cx.notify();
    }

    /// The `:` list's row: a glyph takes the place of `:tad`, or a custom emoji's `:name:` as
    /// a token.
    fn complete_colon(&mut self, row: usize, cx: &mut Context<Self>) {
        let Some(list) = self.colon.take() else {
            return;
        };
        self.close_list(cx);
        self.follow_text(cx);
        let (caret, text_len) = {
            let input = self.input.read(cx);
            (input.cursor(), input.text().len())
        };
        let start = list.trigger.start;
        let Some(cell) = list.cells.get(row).filter(|_| start < caret && caret <= text_len) else {
            return;
        };
        let text = picker::emoji::text_of(cell, picker::emoji::tone(), &self.customs);
        picker::emoji::used(&text);
        let insert = if list.trigger.shortcut { colon::shortcut_text(&text) } else { text };
        let custom = match cell {
            picker::emoji::Cell::Custom(ix) => self.customs.get(*ix as usize).cloned().filter(|custom| !custom.id.is_empty()),
            _ => None,
        };
        self.input.update(cx, |input, cx| input.replace(start..caret, &insert, cx));
        self.follow_text(cx);
        if let Some(custom) = custom {
            let id = mention::emoji_token_id(&custom.id, custom.animated);
            self.tokens.push(Token { range: start..start + insert.len(), label: insert, kind: mention::Kind::Emoji, id });
            self.follow_text(cx);
        }
        cx.notify();
    }

    // Drawing.

    fn sign_in(&mut self, cx: &mut Context<Self>) {
        let Some(account) = self.target.as_ref().map(|target| target.key.account()) else {
            return;
        };
        let _ = self.shell.update(cx, |shell, cx| shell.sign_in_account(account, cx));
    }

    /// Subscribe on a Telegram channel. Join on a Telegram group. Other networks keep the old label.
    fn join_label(network: Network, kind: ConversationKind) -> &'static str {
        match (network, kind) {
            (Network::Telegram, ConversationKind::Channel | ConversationKind::Announcement) => "Subscribe",
            (Network::Telegram, _) => "Join",
            _ => "Join channel",
        }
    }

    /// A join finished. Success offers one Undo, which leaves. A refusal stays on the preview.
    fn note_join(&mut self, conversation: Key, answer: std::io::Result<Response>, cx: &mut Context<Self>) {
        if self.target.as_ref().is_none_or(|target| target.key != conversation) {
            return;
        }
        match answer {
            Ok(Response::Ok | Response::Conversation { .. }) => self.undo_join = Some(conversation),
            Ok(Response::Error { detail, .. }) => self.caption = Some((detail, Tone::Refused)),
            _ => self.caption = Some(("Telegram did not confirm the join.".to_owned(), Tone::Refused)),
        }
        cx.notify();
    }

    /// One click undoes a join that just succeeded. Moving to another conversation clears it.
    fn undo_join_bar(&self, target: &Target, cx: &mut Context<Self>) -> Option<Div> {
        let key = self.undo_join.clone().filter(|key| key == &target.key)?;
        let word = match target.kind {
            ConversationKind::Channel | ConversationKind::Announcement => "Subscribed",
            _ => "Joined",
        };
        Some(
            div()
                .min_h(px(36.))
                .mb(px(6.))
                .px(px(12.))
                .py(px(4.))
                .rounded(px(theme::R_FLOAT))
                .border_1()
                .border_color(theme::border())
                .flex()
                .items_center()
                .gap(px(8.))
                .type_ui()
                .text_color(theme::text_soft())
                .child(div().flex_1().child(word))
                .child(button("undo-join", ButtonKind::Secondary, "Undo").on_click(cx.listener(move |this, _, _, cx| {
                    if this.undo_join.as_ref() != Some(&key) {
                        return;
                    }
                    this.undo_join = None;
                    let conversation = key.clone();
                    ask_later(cx, Request::Leave { conversation, silent: false }, |_, _| {});
                    cx.notify();
                }))),
        )
    }

    /// The bar that stands where the card would be, at the card's height.
    fn bar(&self, locked: Locked, network: Network, cx: &mut Context<Self>) -> Div {
        let phone = crate::gui::phone::active();
        let edge = if phone { 1. } else { 6. };
        // A thumb's height, inside the bar's own.
        let button = |id, kind, label| button(id, kind, label).when(phone, |button| button.h(px(card_control())).px(px(14.)).rounded(px(theme::R_FLOAT - 1.)));
        if matches!(locked, Locked::NotJoined) {
            let key = self.target.as_ref().map(|t| t.key.clone());
            let kind = self.target.as_ref().map(|t| t.kind).unwrap_or(ConversationKind::Channel);
            let title = self.target.as_ref().map(|t| t.title.clone()).unwrap_or_else(|| "this channel".to_owned());
            let label = Self::join_label(network, kind);
            return div()
                .h(px(card_height()))
                .pl(px(12.))
                .pr(px(edge))
                .rounded(px(theme::R_SHEET))
                .bg(theme::raised())
                .flex()
                .items_center()
                .gap(px(8.))
                .type_ui()
                .text_color(theme::text_soft())
                .child(glyph("icons/hash.svg", 16., theme::text_faint()))
                .child(div().flex_1().min_w_0().truncate().child(format!("Previewing {title}")))
                .child(
                    button("join-channel", ButtonKind::Primary, label).on_click(cx.listener(move |this, _, _, cx| {
                        if this.joining {
                            return;
                        }
                        let Some(conversation) = key.clone() else { return };
                        this.join_epoch = this.join_epoch.wrapping_add(1);
                        let epoch = this.join_epoch;
                        this.joining = true;
                        let joined = conversation.clone();
                        let entity = cx.weak_entity();
                        ask_later(cx, Request::Join { conversation }, move |answer, cx| {
                            let _ = entity.update(cx, |this, cx| {
                                // A newer click, or a click after this one was superseded, owns the guard.
                                if this.join_epoch != epoch {
                                    return;
                                }
                                this.joining = false;
                                this.note_join(joined, answer, cx);
                            });
                        });
                    })),
                );
        }
        if matches!(locked, Locked::MessageRequest) {
            let key = self.target.as_ref().map(|t| t.key.clone());
            let (accept_key, decline_key) = (key.clone(), key);
            return div()
                .h(px(card_height()))
                .pl(px(12.))
                .pr(px(edge))
                .rounded(px(theme::R_SHEET))
                .bg(theme::raised())
                .flex()
                .items_center()
                .gap(px(8.))
                .type_ui()
                .text_color(theme::text_soft())
                .child(glyph("icons/mail.svg", 16., theme::text_faint()))
                .child(div().flex_1().min_w_0().truncate().child("Message request"))
                .child(
                    button("request-ignore", ButtonKind::Secondary, "Ignore").on_click(cx.listener(move |_, _, _, cx| {
                        if let Some(conversation) = decline_key.clone() {
                            ask_later(cx, Request::AnswerMessageRequest { conversation, accept: false }, |_, _| {});
                        }
                    })),
                )
                .child(
                    button("request-accept", ButtonKind::Primary, "Accept").on_click(cx.listener(move |_, _, _, cx| {
                        if let Some(conversation) = accept_key.clone() {
                            ask_later(cx, Request::AnswerMessageRequest { conversation, accept: true }, |_, _| {});
                        }
                    })),
                );
        }
        if let Locked::Blocked(person) = locked {
            return div()
                .h(px(card_height()))
                .pl(px(12.))
                .pr(px(edge))
                .rounded(px(theme::R_SHEET))
                .bg(theme::raised())
                .flex()
                .items_center()
                .gap(px(8.))
                .type_ui()
                .text_color(theme::text_soft())
                .child(glyph("icons/circle-alert.svg", 16., theme::text_faint()))
                .child(div().flex_1().min_w_0().truncate().child("You blocked this person."))
                .child(button("composer-unblock", ButtonKind::Secondary, "Unblock").on_click(cx.listener(
                    move |this, _, _, cx| {
                        let target = person.clone();
                        let _ = this.shell.update(cx, |shell, cx| {
                            shell.relate(&target, protocol::RelateAction::Unblock, cx);
                        });
                    },
                )));
        }
        let name = if network == Network::Tiny {
            self.target
                .as_ref()
                .and_then(|target| {
                    let key = target.key.account();
                    self.shell.upgrade().and_then(|shell| {
                        shell
                            .read(cx)
                            .snapshot
                            .as_ref()
                            .and_then(|s| s.account(&key))
                            .map(|status| protocol::join_host(&status.name))
                            .filter(|host| !host.is_empty())
                    })
                })
                .unwrap_or_else(|| network.label().to_owned())
        } else {
            network.label().to_owned()
        };
        // Read with `Expired` alone: a link that is up says nothing of a sign-in.
        let soon = matches!(locked, Locked::Expired) && self.target.as_ref().is_some_and(|target| target.ended_soon_after_sign_in);
        let (icon, words, action) = match locked {
            Locked::SignedOut => ("icons/lock.svg", format!("{name} is signed out."), Some("Sign in")),
            Locked::Expired => {
                let (words, action) = expired_card(&name, soon);
                ("icons/circle-alert.svg", words, Some(action))
            },
            Locked::ReadOnly(sentence) => {
                let action = if sentence == "Accept the rules to talk here" {
                    Some("Accept the rules")
                } else if sentence.contains("verified phone") || sentence.contains("verified email") {
                    Some("Open Discord")
                } else {
                    None
                };
                ("icons/lock.svg", sentence, action)
            }
            Locked::MessageRequest | Locked::Blocked(_) | Locked::NotJoined => unreachable!(),
        };
        let expired = action == Some("Sign in again");
        div()
            .h(px(card_height()))
            .pl(px(12.))
            .pr(px(edge))
            .rounded(px(theme::R_SHEET))
            .bg(if expired { theme::danger_soft() } else { theme::raised() })
            .flex()
            .items_center()
            .gap(px(8.))
            .type_ui()
            .text_color(if expired { theme::text() } else { theme::text_soft() })
            .child(glyph(icon, 16., if expired { theme::danger() } else { theme::text_faint() }))
            // The words truncate to one line: hovering shows the long ones whole.
            .child(
                div()
                    .id("composer-lock-words")
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .when(soon, |line| line.tooltip(tip(words.clone(), None)))
                    .child(words),
            )
            .children(action.map(|label| {
                button("composer-sign-in", ButtonKind::Primary, label).on_click(cx.listener(move |this, _, window, cx| {
                    if label == "Accept the rules" {
                        let space = this.target.as_ref().and_then(|target| target.space_key());
                        if let Some(space) = space {
                            let _ = this.shell.update(cx, |shell, cx| shell.open_server_gate(space, cx));
                        }
                    } else if label == "Open Discord" {
                        let _ = this.shell.update(cx, |shell, cx| shell.open_external_link("https://discord.com/app", window, cx));
                    } else {
                        this.sign_in(cx);
                    }
                }))
            }))
    }

    /// The formatting row is shown. A phone opens it for one message; the desktop keeps the choice.
    fn format_open(&self) -> bool {
        if crate::gui::phone::active() {
            self.phone_format_open
        } else {
            crate::gui::app::prefs::choices().format_bar
        }
    }

    fn toggle_format(&mut self, cx: &mut Context<Self>) {
        self.actions_menu = false;
        self.send_menu = false;
        self.mic_menu = false;
        self.close_picker(cx);
        if crate::gui::phone::active() {
            self.phone_format_open = !self.phone_format_open;
        } else {
            let mut choices = crate::gui::app::prefs::choices();
            choices.format_bar = !choices.format_bar;
            crate::gui::app::prefs::set_choices(choices);
            let _ = self.shell.update(cx, |shell, cx| shell.save_prefs(cx));
            self.focus_next = true;
            // Threads and pop-out windows follow the same choice.
            cx.refresh_windows();
        }
        cx.notify();
    }

    /// "Aa" keeps the formatting tools out of the way until requested.
    fn format_toggle(&self, network: Network, cx: &mut Context<Self>) -> gpui::Stateful<Div> {
        let open = self.format_open();
        let phone = crate::gui::phone::active();
        let said = self.format_said.clone();
        // Not before the card has a width: the first frame lays the row out without one.
        let card = self.anchors.card.get().filter(|b| f32::from(b.size.width) > 0.);
        let controls: usize = format::toolbar_groups(network).iter().map(Vec::len).sum();
        div()
            .id("format-toggle")
            .relative()
            .role(gpui::Role::Button)
            .aria_label("Text formatting")
            .aria_expanded(open)
            .tab_index(0)
            .focus_visible(|style| style.shadow(theme::focus_ring_inset()))
            .size(px(row_control()))
            .flex_none()
            .rounded(px(theme::R_FLOAT))
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .map(|button| if phone { button.text_size(px(16.)).line_height(px(20.)).font_weight(theme::SEMIBOLD) } else { button.type_ui() })
            .text_color(if open { theme::text() } else { theme::text_soft() })
            .when(open, |button| button.bg(theme::selected()))
            .when(!open, |button| button.hover(|style| style.bg(theme::hover())))
            .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .when(!phone, |button| button.tooltip(tip(if open { "Hide formatting" } else { "Formatting" }, None)))
            .on_click(cx.listener(|this, _, _, cx| this.toggle_format(cx)))
            .child("Aa")
            .child(
                canvas(
                    move |bounds, _, _| {
                        let Some(card) = card else { return };
                        if said.replace(Some((network, open))) != Some((network, open)) {
                            tracing::info!(
                                "tinyclient: {} composer: formatting {}, {controls} controls, toggle at {},{},{},{} in the card at {},{},{},{}",
                                network.word(),
                                if open { "shown" } else { "hidden" },
                                f32::from(bounds.origin.x),
                                f32::from(bounds.origin.y),
                                f32::from(bounds.size.width),
                                f32::from(bounds.size.height),
                                f32::from(card.origin.x),
                                f32::from(card.origin.y),
                                f32::from(card.size.width),
                                f32::from(card.size.height),
                            );
                        }
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .top_0()
                .left_0()
                .size_full(),
            )
    }

    /// Grouped formatting buttons for the current network. Stop the card's own press to
    /// preserve the selection while applying a style.
    fn format_controls(&self, network: Network, cx: &mut Context<Self>) -> Div {
        let phone = crate::gui::phone::active();
        let active = {
            let input = self.input.read(cx);
            format::active(input.text(), input.selection())
        };
        let groups = format::toolbar_groups(network);
        let btn_size = card_control();
        let icon_size = if phone { 18. } else { 15. };
        let mut bar = div()
            .flex()
            .items_center()
            // A phone's one line scrolls sideways.
            .when(!phone, |bar| bar.flex_wrap())
            .gap(px(2.));
        for (group_ix, group) in groups.into_iter().enumerate() {
            for (ix, spec) in group.into_iter().enumerate() {
                let kind = spec.kind;
                let on = active.is_on(kind);
                let icon_color = if on { theme::text() } else { theme::text_soft() };
                bar = bar.child(
                    div()
                        .id(spec.id)
                        .role(gpui::Role::Button)
                        .aria_label(spec.name)
                        .tab_index(0)
                        .focus_visible(|style| style.shadow(theme::focus_ring_inset()))
                        .size(px(btn_size))
                        .flex_none()
                        // Space parts the groups: a drawn divider could end a wrapped line alone.
                        .when(group_ix > 0 && ix == 0 && !phone, |button| button.ml(px(8.)))
                        .rounded(px(theme::R_CONTROL))
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .when(on, |button| button.bg(theme::selected()))
                        .when(!on, |button| button.hover(|style| style.bg(theme::hover())))
                        .tooltip(tip(spec.name, Some(spec.shortcut)))
                        .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.input.update(cx, |input, cx| input.format_with(kind, cx));
                            this.focus_next = true;
                            cx.notify();
                        }))
                        .child(glyph(spec.icon, icon_size, icon_color)),
                );
            }
        }
        bar
    }

    fn can_add_subject(&self) -> bool {
        self.controls().subject
            && !self.thread
            && self.reply.is_none()
            && self.target.as_ref().is_some_and(|t| t.kind == ConversationKind::Channel && t.locked().is_none())
    }

    fn show_subject(&self, cx: &App) -> bool {
        subject_visible(self.can_add_subject(), self.subject_open, self.subject.read(cx).text())
    }

    fn can_share_location(&self) -> bool {
        self.editing.is_none()
            && self
                .target
                .as_ref()
                .is_some_and(|t| t.key.network == Network::Telegram)
    }

    fn left_actions(&self, controls: &Controls) -> LeftActions {
        let video_note = controls.voice && self.target.as_ref().is_some_and(|t| t.can.video_notes);
        let phone = crate::gui::phone::active();
        LeftActions {
            attach: controls.attach,
            gif_file: controls.gif && !controls.tabs.contains(&Tab::Gifs),
            location: self.can_share_location(),
            poll: controls.poll,
            thread: self.can_create_thread(),
            subject: self.can_add_subject(),
            video_note,
            format: phone && self.target.as_ref().is_some_and(|t| supports_formatting(t.key.network)),
            scheduled: phone && controls.schedule && self.editing.is_none(),
        }
    }

    fn has_send_menu(&self, controls: &Controls) -> bool {
        let has_effects = controls.effects && self.effects.as_ref().is_some_and(|(_, items)| !items.is_empty());
        has_send_menu_for(controls.silent, controls.schedule, controls.importance, has_effects)
    }

    /// Optional one-line subject input inside the composer card for Teams channel posts,
    /// shown only when toggled from the `+` menu (or when a restored draft already has a subject).
    fn subject_bar(&self, cx: &mut Context<Self>) -> Option<Div> {
        if !self.show_subject(cx) {
            return None;
        }
        let focus = self.subject.focus_handle(cx);
        let phone = crate::gui::phone::active();
        Some(
            div()
                .h(px(if phone { card_control() } else { 32. }))
                .flex_none()
                .pl(px(12.))
                .pr(px(if phone { 0. } else { 4. }))
                .border_b_1()
                .border_color(theme::hairline())
                .flex()
                .items_center()
                .gap(px(6.))
                .type_ui()
                .font_weight(theme::SEMIBOLD)
                .text_color(theme::text())
                .cursor_text()
                .on_mouse_down(gpui::MouseButton::Left, move |_, window, cx| {
                    cx.stop_propagation();
                    window.focus(&focus, cx);
                })
                .child(self.subject.clone())
                .child(
                    div()
                        .id("subject-close")
                        .role(gpui::Role::Button)
                        .aria_label("Remove subject")
                        .tab_index(0)
                        .focus_visible(|style| style.shadow(theme::focus_ring_inset()))
                        .size(px(if phone { card_control() } else { 24. }))
                        .flex_none()
                        .rounded(px(theme::R_CONTROL))
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .hover(|style| style.bg(theme::hover()))
                        .tooltip(tip("Remove subject", None))
                        .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.subject.update(cx, |input, cx| input.set_text("", cx));
                            this.subject_open = false;
                            this.focus_next = true;
                            cx.notify();
                        }))
                        .child(glyph("icons/x.svg", 14., theme::text_soft())),
                ),
        )
    }

    /// The 32 pt bar inside the card that says what Return will do: reply, or save an edit.
    fn mode_bar(&self, cx: &mut Context<Self>) -> Option<Div> {
        // A phone's bar is the same line at the phone's run, 44 tall as its buttons are.
        let phone = crate::gui::phone::active();
        let bar = div()
            .relative()
            .overflow_hidden()
            .h(px(if phone { (crate::gui::phone::tokens::scaled(18.) + 22.).max(45.) } else { 32. }))
            .flex_none()
            .pl(px(18.))
            .pr(px(4.))
            .rounded_t(px(theme::R_SHEET - 1.))
            .bg(theme::hover())
            .border_b_1()
            .border_color(theme::hairline())
            .flex()
            .items_center()
            .gap(px(6.))
            .type_small()
            .when(phone, |bar| {
                use crate::gui::phone::tokens::PhoneType;
                bar.phone_preview()
            })
            .text_color(theme::text_soft())
            .cursor_default()
            // Clear of the card's round corner.
            .child(div().absolute().top(px(8.)).bottom(px(8.)).left(px(8.)).w(px(2.)).rounded(px(1.)).bg(theme::accent()));
        let strong = |words: String| div().flex_initial().min_w_0().max_w(px(if phone { 140. } else { 200. })).truncate().font_weight(theme::SEMIBOLD).text_color(theme::text()).child(words);
        let faint = |words: String| div().flex_1().min_w_0().truncate().text_color(theme::text_faint()).child(words);
        let close = div()
            .id("mode-close")
            .size(px(if phone { crate::gui::phone::tokens::TOUCH } else { 24. }))
            .flex_none()
            .rounded(px(theme::R_CONTROL))
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .tab_index(0)
            .focus_visible(|style| style.shadow(theme::focus_ring_inset()))
            .hover(|style| style.bg(theme::selected()))
            .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(|this, _, _, cx| {
                if this.editing.is_some() {
                    this.end_edit(cx);
                } else {
                    this.reply = None;
                    this.refresh_placeholder(cx);
                }
                this.focus_next = true;
                cx.notify();
            }))
            .child(glyph("icons/x.svg", 14., theme::text_soft()));
        if let Some(editing) = &self.editing {
            let can_replace = editing.has_media && self.target.as_ref().is_some_and(|t| t.can.edit_media && t.can.max_file_bytes > 0);
            let replace_btn = can_replace.then(|| {
                div()
                    .id("edit-replace-file")
                    .flex_none()
                    .h(px(if phone { card_control() } else { 22. }))
                    .px(px(6.))
                    .rounded(px(theme::R_CONTROL))
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .cursor_pointer()
                    .hover(|style| style.bg(theme::selected()))
                    .font_weight(theme::MEDIUM)
                    .text_color(theme::accent_text())
                    .child("Replace file")
                    .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(|this, _, _, cx| this.attach_files(cx)))
            });
            let left = div()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .flex()
                .items_center()
                .gap(px(6.))
                .child(div().flex_none().child(glyph("icons/pencil.svg", 14., theme::accent_text())))
                .child(strong("Editing message".to_owned()))
                .children(replace_btn);
            let edit_hint = crate::gui::shortcuts::label("Return to save · Esc to cancel");
            return Some(
                bar.child(left)
                    // A phone's keyboard has no Esc, and narrow thread panes don't have room for the full hint.
                    .when(!phone && !self.thread, |bar| {
                        bar.child(div().flex_initial().min_w_0().truncate().text_color(theme::text_faint()).child(edit_hint))
                    })
                    .child(close),
            );
        }
        let reply = self.reply.as_ref()?;
        let account = self.target.as_ref().map(|target| target.key.account());
        let ping = self.controls().ping.then(|| {
            let on = account.as_ref().is_none_or(|account| !self.ping_off.contains(account));
            let first = reply.name.split_whitespace().next().unwrap_or("them").to_owned();
            div()
                .id("reply-ping")
                .flex_none()
                .h(px(if phone { card_control() } else { 24. }))
                .px(px(if phone { 8. } else { 6. }))
                .rounded(px(theme::R_CONTROL))
                .flex()
                .items_center()
                .gap(px(2.))
                .cursor_pointer()
                .tab_index(0)
                .focus_visible(|style| style.shadow(theme::focus_ring_inset()))
                .hover(|style| style.bg(theme::selected()))
                .font_weight(theme::MEDIUM)
                .text_color(if on { theme::accent_text() } else { theme::text_soft() })
                .child("@")
                .child(if on { "On" } else { "Off" })
                .tooltip(tip(format!("Mention {first} in the reply"), None))
                .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(account) = this.target.as_ref().map(|target| target.key.account()) {
                        if !this.ping_off.remove(&account) {
                            this.ping_off.insert(account);
                        }
                    }
                    cx.notify();
                }))
        });
        let left = div()
            .flex_1()
            .min_w_0()
            .overflow_hidden()
            .flex()
            .items_center()
            .gap(px(6.))
            .child(div().flex_none().child(glyph("icons/corner-up-left.svg", 14., theme::accent_text())))
            // A phone or narrow thread pane says only whom: the column has no room for the whole phrase.
            .when(!phone && !self.thread, |bar| bar.child(div().flex_none().child("Replying to")))
            .child(strong(reply.name.clone()))
            .child(faint(reply.snippet.clone()));
        Some(bar.child(left).children(ping).child(close))
    }

    /// A 28 pt icon button on the card, its bounds kept for what it opens.
    /// The mic on the card. A recording under way shows a stop square in its place, and the next
    /// press stops it — or, with push-to-talk on, holding records and letting go stops it once
    /// the release grace has run. The gate (`Controls::voice`) decides it is on the card at all.
    fn mic_button(&self, on: bool, cx: &mut Context<Self>) -> Option<gpui::Stateful<Div>> {
        if !on {
            return None;
        }
        if let Some(reason) = self
            .target
            .as_ref()
            .and_then(|target| rec::blocked_reason(&target.voice_notes_forbidden))
        {
            let size = if crate::gui::phone::active() { 18. } else { 20. };
            return Some(
                div()
                    .id("mic")
                    .relative()
                    .flex_none()
                    .size(px(row_control()))
                    .rounded(px(theme::R_CONTROL))
                    .flex()
                    .items_center()
                    .justify_center()
                    .opacity(0.4)
                    .tooltip(tip(reason.to_owned(), None))
                    .child(glyph("icons/mic.svg", size, theme::text_soft())),
            );
        }
        let hot = self
            .recording
            .as_ref()
            .is_some_and(|recording| Some(&recording.conversation) == self.target.as_ref().map(|target| &target.key) && matches!(recording.state, RecordState::Active));
        let push = crate::gui::app::prefs::values().on(protocol::settings::PUSH_TO_TALK);
        let can_video = self.target.as_ref().is_some_and(|target| target.can.video_notes);
        let video = self.video_note && can_video;
        let (icon, mut words) = match (hot, push, video) {
            (true, true, _) => ("icons/square.svg", "Release to stop recording".to_owned()),
            (true, false, _) => ("icons/square.svg", "Stop recording".to_owned()),
            (false, true, true) => ("icons/video.svg", "Hold to record a video message".to_owned()),
            (false, false, true) => ("icons/video.svg", "Record a video message".to_owned()),
            (false, true, false) => ("icons/mic.svg", "Hold to record".to_owned()),
            (false, false, false) => ("icons/mic.svg", "Record a voice message".to_owned()),
        };
        if !hot && can_video {
            words.push_str(if video { " · Right-click for voice message" } else { " · Right-click for video message" });
        }
        let slot = can_video.then_some(Trigger::Mic);
        let button = self
            .card_button("mic", icon, self.mic_menu, slot)
            .aria_label(if video { "Record video message" } else { "Record voice message" })
            .tooltip(tip(words, None))
            // A recording's dot is its own: the button says what the next press does.
            .map(|button| match hot {
                true => button.bg(theme::danger_soft()),
                false => button,
            })
            .when(can_video && !hot, |button| {
                button
                    .on_mouse_down(gpui::MouseButton::Right, cx.listener(|this, _, _, cx| this.toggle_mic_menu(cx)))
                    .when(crate::gui::phone::active(), |button| {
                        button.child(crate::gui::phone::long_press(cx.listener(|this, _: &gpui::LongPressEvent, _, cx| this.toggle_mic_menu(cx))))
                    })
            });
        // Push-to-talk listens on the press and on the release, in or out of the button: a hold
        // ends wherever the finger lets go. A release with no hold behind it does nothing. A
        // keyboard has no hold to give, so Enter or Space on the mic is the press that records
        // and the press that stops, as it is with push-to-talk off.
        Some(if push {
            button
                .on_mouse_down(gpui::MouseButton::Left, cx.listener(Self::mic_held_down))
                .on_mouse_up(gpui::MouseButton::Left, cx.listener(Self::mic_released))
                .on_mouse_up_out(gpui::MouseButton::Left, cx.listener(Self::mic_released))
                .on_click(cx.listener(|this, event: &gpui::ClickEvent, _, cx| {
                    if event.is_keyboard() {
                        this.record_pressed(cx);
                    }
                }))
        } else {
            button.on_click(cx.listener(|this, _, _, cx| this.record_pressed(cx)))
        })
    }

    /// The mic records a round video when the account offers one and the switch is on.
    fn wants_video(&self) -> bool {
        self.video_note && self.target.as_ref().is_some_and(|target| target.can.video_notes && rec::available(&target.can))
    }

    fn record_input(&self, video: bool) -> Option<String> {
        let key = if video { protocol::settings::CAMERA } else { protocol::settings::INPUT };
        crate::gui::app::prefs::values().device(key)
    }

    /// A circular live preview while a round video message records.
    fn round_live(&self) -> Option<Div> {
        let recording = self.recording.as_ref()?;
        if !recording.video || !matches!(recording.state, RecordState::Active) {
            return None;
        }
        let target = self.target.as_ref()?;
        if recording.conversation != target.key {
            return None;
        }
        let path = recording.frame.clone()?;
        Some(
            div().flex().justify_center().py(px(8.)).child(
                div()
                    .size(px(96.))
                    .rounded(px(48.))
                    .overflow_hidden()
                    .child(gpui::img(PathBuf::from(path)).size_full().object_fit(gpui::ObjectFit::Cover)),
            ),
        )
    }

    /// The conversation a recording may start for now, if there is one.
    fn record_target(&self) -> Option<Key> {
        self.target
            .as_ref()
            .filter(|target| target.locked().is_none() && target.voice_notes_forbidden.is_empty())
            .filter(|_| live())
            .map(|target| target.key.clone())
    }

    /// The mic. The first press on a conversation records, the next stops; everything else is
    /// chatd's, told back as `Change::Recording`.
    fn record_pressed(&mut self, cx: &mut Context<Self>) {
        self.owed_stop = None;
        let Some(target) = self.record_target() else {
            return;
        };
        let video = self.wants_video();
        let input = self.record_input(video);
        ask_later(cx, Request::Record(rec::on_press(&self.recording, &target, input, video)), |_, _| {});
    }

    /// Push-to-talk, the press: record now. A press inside the previous release's grace drops
    /// that pending stop, so the recording this press starts is not the one it ends.
    fn mic_held_down(&mut self, _: &gpui::MouseDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.release = None;
        self.owed_stop = None;
        let Some(target) = self.record_target() else {
            return;
        };
        let video = self.wants_video();
        let input = self.record_input(video);
        ask_later(cx, Request::Record(rec::on_hold_down(&target, input, video)), |_, _| {});
        self.holding = Some(target);
    }

    /// Push-to-talk, the release: the stop waits out the release grace, so the word's tail is
    /// kept with the rest. A release where no hold began is any click's, not the mic's.
    fn mic_released(&mut self, _: &gpui::MouseUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        let Some(held) = self.holding.take() else {
            return;
        };
        let ms = u64::from(crate::gui::app::prefs::values().number(protocol::settings::PTT_RELEASE_MS).min(1000));
        self.release = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_millis(ms)).await;
            let _ = this.update(cx, |this, cx| this.mic_grace_over(held, cx));
        }));
    }

    /// The grace ran out: stop the recording of the conversation the hold began in (`held`),
    /// while it still runs. It is that one whatever is open by now: a composer that moved on
    /// during the grace neither leaves it running nor stops another's. The start is asked for
    /// later and said back later still, so a quick tap ends its grace with nothing running yet:
    /// the stop is owed then, and `recording_changed` pays it. A note that arrived already (a
    /// quick word, or a failure) settles that debt without a stop.
    fn mic_grace_over(&mut self, held: Key, cx: &mut Context<Self>) {
        self.release = None;
        match rec::on_hold_up(&self.recording, &held) {
            Some(request) => ask_later(cx, Request::Record(request), |_, _| {}),
            None => self.owed_stop = Some(held),
        }
    }

    /// `Change::Recording`: the recording on show here, and a finished note staged as a chip so
    /// it is sent like any file. The note came from chatd's recorder, so a removed chip gives the
    /// recording in rather than taking the file with it.
    fn recording_changed(&mut self, recording: &Option<Rec>, cx: &mut Context<Self>) {
        self.recording = recording.clone();
        if let Some(owed) = self.owed_stop.clone() {
            match rec::on_owed_stop(recording, &owed) {
                rec::Owed::Stop => {
                    self.owed_stop = None;
                    ask_later(cx, Request::Record(protocol::RecordRequest::Stop), |_, _| {});
                }
                rec::Owed::Paid => self.owed_stop = None,
                rec::Owed::Wait => {}
            }
        }
        let on = recording.as_ref().filter(|recording| self.target.as_ref().is_some_and(|target| target.key == recording.conversation));
        cx.notify();
        let Some(recording) = on else { return };
        let RecordState::Recorded { path, .. } = &recording.state else { return };
        self.note = Some(recording.clone());
        let mut target = self.target.clone().expect("the conversation matched");
        let known = self.tray.iter().any(|chip| chip.path.to_string_lossy() == *path)
            || self.drafts.get(&target.key).is_some_and(|draft| draft.files.iter().any(|chip| chip.path.to_string_lossy() == *path));
        if !known {
            // Voice-note-only accounts (e.g. Teams AMS audio) keep general file uploads disabled
            // (`max_file_bytes == 0`), so lift the staging cap for the recorded note only.
            if target.can.voice_notes && target.can.max_file_bytes == 0 {
                target.can.max_file_bytes = 25 * 1024 * 1024;
                target.can.max_files = target.can.max_files.max(1);
            }
            self.stage_files_for(target, vec![PathBuf::from(path)], false, cx);
        }
    }

    /// The mic's voice/video switch: a right click, or a long press on a phone.
    fn toggle_mic_menu(&mut self, cx: &mut Context<Self>) {
        self.mic_menu = !self.mic_menu;
        self.actions_menu = false;
        self.send_menu = false;
        self.close_picker(cx);
        cx.notify();
    }

    /// Send's menu (silent, scheduled, importance, effects): a right click, or a long press on a phone.
    fn open_send_menu(&mut self, cx: &mut Context<Self>) {
        let controls = self.controls();
        self.schedule_day = None;
        self.scheduled = None;
        self.actions_menu = false;
        self.mic_menu = false;
        self.close_picker(cx);
        self.send_menu = self.has_send_menu(&controls);
        cx.notify();
    }

    fn card_button(&self, id: &'static str, icon: &'static str, toggled: bool, slot: Option<Trigger>) -> gpui::Stateful<Div> {
        let anchors = self.anchors.clone();
        let content = glyph(icon, if crate::gui::phone::active() { 18. } else { 20. }, if toggled { theme::text() } else { theme::text_soft() });
        div()
            .id(id)
            .role(gpui::Role::Button)
            .tab_index(0)
            .focus_visible(|style| style.shadow(theme::focus_ring_inset()))
            .relative()
            .flex_none()
            .size(px(row_control()))
            .rounded(px(theme::R_FLOAT))
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .when(toggled, |button| button.bg(theme::selected()))
            .hover(|style| style.bg(theme::hover()))
            .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(content)
            .children(slot.map(|slot| {
                let keep = move |bounds| match slot {
                    Trigger::Actions => anchors.actions.set(Some(bounds)),
                    Trigger::Smile => anchors.smile.set(Some(bounds)),
                    Trigger::Mic => anchors.mic.set(Some(bounds)),
                };
                canvas(move |bounds, _, _| keep(bounds), |_, _, _, _| {}).absolute().top_0().left_0().size_full()
            }))
    }

    fn edit_attachments_bar(&self, cx: &mut Context<Self>) -> Option<Div> {
        let editing = self.editing.as_ref()?;
        if editing.attachments.is_empty() {
            return None;
        }
        let phone = crate::gui::phone::active();
        let action = if phone { crate::gui::phone::tokens::TOUCH } else { 28. };
        let chips = editing.attachments.iter().enumerate().map(|(ix, (id, name))| {
            let remove_id = id.clone();
            div()
                .flex_none()
                .h(px(action + 2.))
                .pl(px(8.))
                .pr(px(4.))
                .rounded(px(theme::R_CHIP))
                .bg(theme::field())
                .border_1()
                .border_color(theme::border())
                .flex()
                .items_center()
                .gap(px(5.))
                .type_small()
                .text_color(theme::text())
                .child(glyph("icons/paperclip.svg", 12., theme::text_soft()))
                .child(div().max_w(px(if phone { 132. } else { 180. })).truncate().child(tray::middle(name, if phone { 15 } else { 22 })))
                .child(
                    div()
                        .id(("edit-att-remove", ix))
                        .role(gpui::Role::Button)
                        .aria_label(format!("Remove {name}"))
                        .tab_index(0)
                        .focus_visible(|style| style.shadow(theme::focus_ring_inset()))
                        .size(px(action))
                        .rounded(px(theme::R_CONTROL))
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .hover(|s| s.bg(theme::selected()))
                        .tooltip(tip("Remove attachment", None))
                        .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(editing) = this.editing.as_mut() {
                                editing.attachments.retain(|(att_id, _)| att_id != &remove_id);
                                cx.notify();
                            }
                        }))
                        .child(glyph("icons/x.svg", 16., theme::text_soft())),
                )
        });
        let row = div().id("edit-attachments").px(px(8.)).py(px(6.)).flex().gap(px(6.)).overflow_x_scroll().children(chips);
        Some(div().flex_none().border_b_1().border_color(theme::hairline())
            .child(crate::gui::components::scroll::scroll_content("edit-attachments-scroll", row)))
    }

    fn card(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let controls = self.controls();
        let editing_media = self.editing.as_ref().is_some_and(|e| e.has_media);
        let slowmode_wait = self.slowmode_wait();
        let blocked = attach::blocker(&self.tray);
        let ready = !self.sending
            && blocked.is_none()
            && slowmode_wait == 0
            && !self.scan_blocks_current()
            && (self.editing.is_some() || !self.slowmode_blocks())
            && (editing_media || !self.input.read(cx).text().trim().is_empty() || !self.tray.is_empty() || self.editing.is_some());
        let focus = self.input.focus_handle(cx);
        let open_tab = self.picking.as_ref().map(|picking| picking.picker.read(cx).tab());
        let send_icon = if self.editing.is_some() { "icons/check.svg" } else { "icons/send-horizontal.svg" };
        let send_tip = if let Some(why) = blocked {
            why
        } else if slowmode_wait > 0 {
            format!("Slow mode: wait {}", format_countdown(slowmode_wait))
        } else {
            let mut tip_text = match (self.editing.is_some(), controls.silent) {
                (true, _) => "Save  ↩".to_owned(),
                (false, true) => "Send  ↩ · Silently  ⌥↩".to_owned(),
                (false, false) => "Send  ↩".to_owned(),
            };
            if self.editing.is_none() && self.has_send_menu(&controls) {
                if controls.schedule && !controls.importance && !controls.effects {
                    tip_text.push_str(" · Right-click to schedule");
                } else {
                    tip_text.push_str(" · Right-click for options");
                }
            }
            tip_text
        };
        let actions = self.left_actions(&controls);
        let fmt_network = self
            .target
            .as_ref()
            .map(|target| target.key.network)
            .filter(|&network| supports_formatting(network));
        let leading = if !actions.any() {
            None
        } else if let Some(network) = fmt_network.filter(|_| actions.format && actions.count() == 1) {
            // An edit that takes no files: "Aa" is all there is behind `+`.
            Some(self.format_toggle(network, cx))
        } else if actions.uses_menu() {
            let active = self.actions_menu
                || self.poll_composer.is_some()
                || self.location_composer.is_some()
                || self.thread_composer.is_some();
            Some(
                self.card_button("composer-actions", "icons/plus.svg", active, Some(Trigger::Actions))
                    .aria_label("Attach and more")
                    .tooltip(tip("Attach and more", actions.attach.then_some("⌘U")))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.actions_menu = !this.actions_menu;
                        this.send_menu = false;
                        this.mic_menu = false;
                        this.close_picker(cx);
                        cx.notify();
                    })),
            )
        } else {
            Some(
                self.card_button("attach", "icons/paperclip.svg", false, None)
                    .aria_label("Attach files")
                    .tooltip(tip("Attach files", Some("⌘U")))
                    .on_click(cx.listener(|this, _, _, cx| this.attach_files(cx))),
            )
        };
        let smile_tip = if controls.tabs.contains(&Tab::Gifs) { "Emoji & GIFs" } else { "Emoji" };
        let smile = controls.emoji.then(|| {
            self.card_button("emoji", "icons/smile.svg", open_tab.is_some(), Some(Trigger::Smile))
                .aria_label(smile_tip)
                .tooltip(tip(smile_tip, Some("⌘E")))
                .on_click(cx.listener(|this, _, window, cx| {
                    this.actions_menu = false;
                    this.send_menu = false;
                    this.mic_menu = false;
                    this.toggle_picker(Tab::Emoji, window, cx);
                }))
        });
        let phone = crate::gui::phone::active();
        // A phone has one place at the row's end: Send once there is something to send, else the
        // mic. A recording keeps its stop button there, beside what is written.
        let recording = self.recording.as_ref().is_some_and(|recording| {
            Some(&recording.conversation) == self.target.as_ref().map(|target| &target.key) && matches!(recording.state, RecordState::Active)
        });
        let voice_blocked = self.target.as_ref().is_some_and(|target| rec::blocked_reason(&target.voice_notes_forbidden).is_some());
        let something = ready
            || self.sending
            || slowmode_wait > 0
            || self.editing.is_some()
            || !self.tray.is_empty()
            || !self.input.read(cx).text().trim().is_empty();
        let mic = self.mic_button(controls.voice && (!phone || recording || (!something && !voice_blocked)), cx);
        let shows_send = !phone || something || mic.is_none();
        let sim_btn = self
            .target
            .as_ref()
            .filter(|t| t.send_as.len() > 1 && self.editing.is_none())
            .map(|target| {
                let key = target.key.clone();
                let options = target.send_as.clone();
                let current_id = self.send_as.get(&key);
                let idx = current_id
                    .and_then(|id| options.iter().position(|o| o.id == *id))
                    .unwrap_or(0);
                let active = &options[idx];
                let next_id = options[(idx + 1) % options.len()].id.clone();
                let identity = if active.detail.is_empty() {
                    active.label.clone()
                } else {
                    format!("{} · {}", active.label, active.detail)
                };
                div()
                    .id("send-as")
                    .role(gpui::Role::Button)
                    .aria_label(format!("Sending via {identity}. Switch sender"))
                    .tab_index(0)
                    .focus_visible(|style| style.shadow(theme::focus_ring_inset()))
                    .h(px(card_control()))
                    .max_w(px(SEND_AS_WIDTH))
                    .min_w_0()
                    .px(px(8.))
                    .flex_initial()
                    .rounded(px(theme::R_CONTROL))
                    .bg(theme::canvas())
                    .border_1()
                    .border_color(theme::hairline())
                    .cursor_pointer()
                    .hover(|s| s.border_color(theme::border_strong()))
                    .flex()
                    .items_center()
                    .gap(px(5.))
                    .tooltip(tip(format!("Sending via {identity} (click to switch)"), None))
                    .children(active.color.map(|rgb| {
                        div()
                            .flex_none()
                            .size(px(7.))
                            .rounded_full()
                            .bg(gpui::rgb(rgb))
                    }))
                    .child(div().min_w_0().truncate().type_small().font_weight(theme::MEDIUM).text_color(theme::text_soft()).child(sender_label(key.network, active)))
                    .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.send_as.insert(key.clone(), next_id.clone());
                        cx.notify();
                    }))
            });
        let anchors = self.anchors.clone();
        // A phone's send is the desktop's filled square drawn at 36 inside a 44 pt target, so a
        // ready one reads as a button and not as a slab beside the field.
        let send_body: gpui::AnyElement = if slowmode_wait > 0 {
            div()
                .px(px(4.))
                .type_small()
                .font_weight(theme::SEMIBOLD)
                .text_color(theme::text_soft())
                .child(format_countdown(slowmode_wait))
                .into_any_element()
        } else {
            glyph(send_icon, if phone { 18. } else { 20. }, if ready { theme::on_accent() } else { theme::text_soft() }).into_any_element()
        };
        let send = div()
            .id("send")
            .role(gpui::Role::Button)
            .aria_label(match (self.editing.is_some(), self.tray.len()) {
                (true, _) if self.sending => "Saving changes".to_owned(),
                (false, _) if self.sending => "Sending message".to_owned(),
                (true, _) => "Save edited message".to_owned(),
                (_, 0) => "Send message".to_owned(),
                (_, 1) => format!("Send message with {}", self.tray[0].name),
                (_, n) => format!("Send message with {n} attachments"),
            })
            .aria_disabled(!ready)
            .when(ready, |send| send.tab_index(0))
            .focus_visible(|style| style.shadow(theme::focus_ring_gap(theme::canvas())))
            .relative()
            .h(px(row_control()))
            .min_w(px(row_control()))
            .flex_none()
            .rounded(px(theme::R_FLOAT))
            .flex()
            .items_center()
            .justify_center()
            .when(ready && !phone, |send| {
                send.bg(theme::accent())
                    .cursor_pointer()
                    .hover(|style| style.bg(theme::accent_hover()))
                    .active(|style| style.bg(theme::accent_pressed()))
            })
            .when(ready && phone, |send| {
                send.cursor_pointer().child(
                    div()
                        .absolute()
                        .top(px(4.))
                        .left(px(4.))
                        .size(px(36.))
                        .rounded(px(theme::R_FLOAT))
                        .bg(theme::accent()),
                )
            })
            .tooltip(tip(send_tip, None))
            .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_down(gpui::MouseButton::Right, cx.listener(|this, _, _, cx| this.open_send_menu(cx)))
            .on_click(cx.listener(|this, _, _, cx| this.send(false, cx)))
            .child(send_body)
            .when(phone, |send| send.child(crate::gui::phone::long_press(cx.listener(|this, _: &gpui::LongPressEvent, _, cx| this.open_send_menu(cx)))))
            .child(canvas(move |bounds, _, _| anchors.send.set(Some(bounds)), |_, _, _, _| {}).absolute().top_0().left_0().size_full());
        // The field: grows up to MAX_ROWS lines at any text size, and never wider than its container.
        let field = div()
            .flex_1()
            .min_w_0()
            .flex()
            .items_center()
            // One line stands level with the controls beside it, which stay on the last.
            .when(phone, |field| field.min_h(px(card_control())).py(px(8.)).pl(px(2.)))
            .when(!phone, |field| field.min_h(px(row_control())).py(px(4.)))
            .type_body()
            // The phone's typing size follows its run, as the messages above it do.
            .when(phone, |field| {
                use crate::gui::phone::tokens::scaled;
                field.text_size(px(scaled(16.))).line_height(px(scaled(22.)))
            })
            .text_color(theme::text())
            .on_scroll_wheel(cx.listener(|this, event: &gpui::ScrollWheelEvent, _, cx| {
                if this.input.update(cx, |input, cx| input.scroll_wheel(event, cx)) {
                    cx.stop_propagation();
                }
            }))
            .child(self.input.clone());
        let has_leading = leading.is_some();
        let has_mic = mic.is_some();
        let toggle = fmt_network.filter(|_| !phone).map(|network| self.format_toggle(network, cx));
        let tools = fmt_network.filter(|_| self.format_open()).map(|network| self.format_controls(network, cx));
        // The dock includes both outside gutters. Only the card is available to the controls.
        let card_w = self.anchors.card.get().map(|b| f32::from(b.size.width)).unwrap_or(0.);
        let buttons = [has_leading, toggle.is_some(), smile.is_some(), has_mic, shows_send].into_iter().filter(|shown| *shown).count();
        // The card's own padding is the field's too: a wheel over it scrolls the words.
        let wheel = cx.listener(|this, event: &gpui::ScrollWheelEvent, _, cx| {
            if this.input.update(cx, |input, cx| input.scroll_wheel(event, cx)) {
                cx.stop_propagation();
            }
        });
        let row = if !phone {
            let one_row = one_row(card_w, buttons, sim_btn.is_some());
            let trailing = div()
                .flex_none()
                .flex()
                .items_center()
                .gap(px(2.))
                .children(sim_btn)
                .children(toggle)
                .children(smile)
                .children(mic)
                .child(send);
            div()
                .flex()
                .flex_col()
                // Above the field, so "Aa" and the words stay where they were when it opens.
                .children(tools.map(|tools| div().w_full().px(px(7.)).py(px(4.)).border_b_1().border_color(theme::hairline()).child(tools)))
                .child(if one_row {
                    div()
                        .min_h(px(CARD - 2.))
                        .pl(px(if has_leading { 7. } else { 15. }))
                        .pr(px(7.))
                        .py(px(7.))
                        .flex()
                        .items_end()
                        .gap(px(4.))
                        .on_scroll_wheel(wheel)
                        .children(leading)
                        .child(field)
                        .child(trailing)
                } else {
                    div()
                        .flex()
                        .flex_col()
                        .on_scroll_wheel(wheel)
                        .child(div().w_full().px(px(15.)).pt(px(5.)).child(field))
                        .child(div().w_full().px(px(7.)).pb(px(7.)).flex().items_center().children(leading).child(div().flex_1()).child(trailing))
                })
        } else {
            // One row: `[+] field [emoji] [mic or send]`. A real flex row: every button keeps its
            // size and only the field gives way, so nothing can overlap at any text size. Where
            // that leaves the field too little (a second SIM's selector on a narrow phone) the
            // controls take a row of their own.
            let taken = buttons as f32 * card_control() + if sim_btn.is_some() { SEND_AS_WIDTH } else { 0. } + 8.;
            let one_row = card_w <= 0. || card_w - taken >= PHONE_FIELD_MIN;
            let trailing = div().flex_none().flex().items_center().children(sim_btn).children(smile).children(mic).children(shows_send.then_some(send));
            div()
                .flex()
                .flex_col()
                .children(tools.map(|tools| {
                    div()
                        .w_full()
                        .pl(px(2.))
                        .border_b_1()
                        .border_color(theme::hairline())
                        .flex()
                        .items_center()
                        .child(div().id("format-tools").flex_1().min_w_0().overflow_x_scroll().child(tools))
                        .child(
                            self.card_button("format-close", "icons/x.svg", false, None)
                                .aria_label("Hide formatting")
                                .on_click(cx.listener(|this, _, _, cx| this.toggle_format(cx))),
                        )
                }))
                .child(if one_row {
                    div()
                        // Without the leading button the words keep the desktop's 12 from the edge.
                        .pl(px(if has_leading { 1. } else { 10. }))
                        .pr(px(1.))
                        .py(px(1.))
                        .flex()
                        .items_end()
                        .on_scroll_wheel(wheel)
                        .children(leading)
                        .child(field)
                        .child(trailing)
                } else {
                    div()
                        .flex()
                        .flex_col()
                        .on_scroll_wheel(wheel)
                        .child(div().w_full().px(px(10.)).child(field))
                        .child(div().w_full().px(px(1.)).pb(px(1.)).flex().items_center().children(leading).child(div().flex_1()).child(trailing))
                })
        };
        let armed = self.armed.is_some();
        div()
            .min_h(px(card_height()))
            .rounded(px(theme::R_SHEET))
            .overflow_hidden()
            .bg(theme::over(theme::raised(), theme::canvas()))
            // Its room is always kept, so arming a send moves nothing.
            .border_1()
            .border_color(card_edge(armed))
            .flex()
            .flex_col()
            .cursor_text()
            // A click anywhere on the card is a click into the field.
            .on_mouse_down(gpui::MouseButton::Left, move |_, window, cx| window.focus(&focus, cx))
            .children(self.mode_bar(cx))
            .children(self.edit_attachments_bar(cx))
            .children(self.subject_bar(cx))
            .children(self.tray(window, cx))
            .children(self.round_live())
            .child(row)
    }

    /// The one line under the card: the link chip, then why the last thing did not happen,
    /// else what the tray will do, else that the network is away.
    fn caption_line(&self, target: &Target, cx: &mut Context<Self>) -> Option<Div> {
        let offline = || {
            let name = target.key.network.label();
            (format!("{name} is offline. A message sent now waits up to 60 seconds for it to come back."), Tone::Offline)
        };
        let unlocked = self.locked_for(target).is_none();
        let text = self.input.read(cx).text().to_owned();
        let note = || attach::sending_note(target.key.network, &target.can, &self.tray, &text).map(|words| (words, Tone::Note));
        let paid_note = || {
            unlocked
                .then(|| self.send_rules.get(&target.key).and_then(|r| r.paid_stars).filter(|&s| s > 0))
                .flatten()
                .map(|stars| (format!("Messages here cost {stars} Telegram Stars."), Tone::Note))
        };
        let recording = rec::foot(&self.recording, &target.key, playing::now_ms(), crate::gui::app::prefs::values().on(protocol::settings::PUSH_TO_TALK));
        let length_note = || {
            // An edit cannot become a file, so the offer is only for a new message. Emoticons
            // count only where the send would convert them.
            let editing = self.editing.is_some();
            let emoticons = !editing && super::app::prefs::choices().emoticons;
            let wire = length::wire_text(&text, &self.tokens, &target.can, emoticons);
            let (counted, limit, unit) = length::measure(&wire, &target.can);
            if editing {
                if let Some(words) = length::edit_refusal(counted, limit, unit) {
                    return Some((words, Tone::Refused));
                }
            }
            let tone = if length::over(counted, limit) { Tone::Warning } else { Tone::Note };
            length::line(counted, limit, unit).map(|words| (words, tone))
        };
        let slowmode_active = || {
            (unlocked && self.editing.is_none() && self.slowmode_blocks())
                .then(|| slowmode_words(target.slowmode_seconds, target.slowmode_until, now()).map(|words| (words, Tone::Note)))
                .flatten()
        };
        let slowmode_quiet = || {
            (unlocked && self.editing.is_none())
                .then(|| slowmode_words(target.slowmode_seconds, target.slowmode_until, now()).map(|words| (words, Tone::Note)))
                .flatten()
        };
        let archived_thread = || {
            (unlocked && target.kind == ConversationKind::Thread && target.archived)
                .then(|| ("This thread is archived. Send a message to reopen it.".to_owned(), Tone::Note))
        };
        let blocker = attach::blocking_chip(&self.tray);
        let issue = blocker.map(|chip| {
            let name = tray::middle(&chip.name, 22);
            match chip.refused.as_deref() {
                Some(reason) => (format!("{name} · {reason}"), Tone::Refused),
                None => (format!("Preparing {name} as a JPEG…"), Tone::Note),
            }
        });
        // A failed file can be beyond the visible end of a horizontal tray.
        let remove = blocker.filter(|chip| chip.refused.is_some() && self.caption.is_none()).map(|chip| {
            let id = chip.id;
            div()
                .id(("blocked-file-remove", id))
                .role(gpui::Role::Button)
                .aria_label(format!("Remove {}", chip.name))
                .tab_index(0)
                .focus_visible(|style| style.shadow(theme::focus_ring_inset()))
                .h(px(card_control()))
                .flex_none()
                .px(px(6.))
                .rounded(px(theme::R_CONTROL))
                .flex()
                .items_center()
                .cursor_pointer()
                .hover(|style| style.bg(theme::hover()))
                .text_color(theme::text())
                .font_weight(theme::MEDIUM)
                .child("Remove")
                .on_click(cx.listener(move |this, _, _, cx| this.remove_chip(id, cx)))
        });
        let said = self
            .caption
            .clone()
            .or(issue)
            .or(recording)
            .or_else(length_note)
            .or_else(slowmode_active)
            .or_else(note)
            .or_else(paid_note)
            .or_else(|| (unlocked && target.link == Link::Offline).then(offline))
            .or_else(archived_thread)
            .or_else(slowmode_quiet);
        let tiny_previews_off = target.key.network == Network::Tiny && !super::app::prefs::choices().send_link_previews;
        let hosts = if self.controls().link_chip && unlocked && !tiny_previews_off { niceties::link_hosts(&text) } else { Vec::new() };
        let chip = niceties::preview_words(&hosts, self.no_preview).map(|words| {
            let suppressed = self.no_preview;
            div()
                .id("link-chip")
                .flex_none()
                .h(px(20.))
                .px(px(6.))
                .rounded(px(theme::R_CHIP))
                .when(!suppressed, |chip| chip.bg(theme::hover()))
                .flex()
                .items_center()
                .gap(px(4.))
                .text_color(if suppressed { theme::text_faint() } else { theme::text_soft() })
                .when(!suppressed, |chip| chip.child(glyph("icons/link.svg", 12., theme::text_soft())))
                .child(words)
                .child(
                    div()
                        .id("link-chip-toggle")
                        .flex_none()
                        .cursor_pointer()
                        .rounded(px(theme::R_CHIP))
                        .px(px(2.))
                        .hover(|style| style.bg(theme::selected()))
                        .map(|toggle| match suppressed {
                            true => toggle.text_color(theme::accent_text()).child("Undo"),
                            false => toggle.child(glyph("icons/x.svg", 12., theme::text_soft())),
                        })
                        .tooltip(tip(if suppressed { "Let the network show a preview" } else { "Send without a preview" }, None))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.no_preview = !this.no_preview;
                            cx.notify();
                        })),
                )
        });
        if said.is_none() && chip.is_none() {
            return None;
        }
        let wrap = !self.tray.is_empty() && said.is_some();
        let said = said.map(|(words, tone)| {
            let (icon, color): (_, Rgba) = match tone {
                Tone::Offline => ("icons/wifi-off.svg", theme::warning()),
                Tone::Refused => ("icons/circle-alert.svg", theme::danger()),
                Tone::Note => ("icons/info.svg", theme::text_soft()),
                Tone::Warning => ("icons/triangle-alert.svg", theme::warning()),
            };
            let words_color = match tone {
                Tone::Warning | Tone::Offline => theme::text(),
                _ => color,
            };
            div()
                .min_w_0()
                .flex()
                .items_center()
                .gap(px(6.))
                .text_color(words_color)
                .child(glyph(icon, 12., color))
                .child(div().min_w_0().map(|line| if wrap { line.line_clamp(2) } else { line.truncate() }).child(words))
                .children(remove)
        });
        Some(
            div()
                .mt(px(6.))
                .px(px(13.))
                .flex()
                .items_center()
                .gap(px(10.))
                .type_small()
                .when(wrap && chip.is_some(), |row| row.flex_col().items_start().gap(px(4.)))
                .children(chip)
                .children(said),
        )
    }

    /// The completion lists, 6 pt above the card and over the messages, placed via `placed(..., Layer::Menu)`
    /// so they stay inside the window, cap their height on short windows, and paint above window chrome.
    fn popover(&mut self, window: &Window, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let viewport = window.viewport_size();
        let max_w = (f32::from(viewport.width) - 16.).max(180.);
        let card = self.anchors.card.get().or_else(|| self.anchors.dock.get())?;
        let anchor_for = |w: f32| Bounds {
            origin: card.origin,
            size: gpui::size(px(w), card.size.height),
        };
        if self.slash_open(cx) {
            let query = self.slash_query(cx).unwrap_or_default();
            let rows = self.slash_rows(&query);
            let selected = if rows.is_empty() { 0 } else { self.slash_at.min(rows.len() - 1) };
            let this = cx.weak_entity();
            let pop_w = 340.0_f32.min(max_w);
            let mut list = menu().w(px(pop_w)).max_w(px(pop_w));
            for (ix, cmd) in rows.iter().enumerate() {
                let command = cmd.command.clone();
                let description = cmd.description.clone();
                let label = format!("/{command}");
                let pick = this.clone();
                list = list.child(
                    div()
                        .id(("slash", ix))
                        .h(px(40.))
                        .px(px(8.))
                        .rounded(px(theme::R_CONTROL))
                        .flex()
                        .items_center()
                        .gap(px(10.))
                        .cursor_pointer()
                        .when(ix == selected, |row| row.bg(theme::selected()))
                        .when(ix != selected, |row| row.hover(|style| style.bg(theme::hover())))
                        .on_mouse_down(gpui::MouseButton::Left, move |_: &gpui::MouseDownEvent, window, cx| {
                            cx.stop_propagation();
                            window.prevent_default();
                            let command = command.clone();
                            let _ = pick.update(cx, |this, cx| this.accept_slash(command, cx));
                        })
                        .child(div().flex_none().max_w(px(140.)).truncate().type_ui().font_weight(theme::SEMIBOLD).child(label))
                        .child(div().flex_1().min_w_0().truncate().type_small().text_color(theme::text_faint()).child(description)),
                );
            }
            return Some(placed("composer-slash-scroll", Place::Above(anchor_for(pop_w)), Layer::Menu, window, list));
        }
        if let Some(slash) = self.slash.as_ref().filter(|slash| !slash.rows.is_empty()) {
            let selected = slash.selected;
            let pop_w = 360.0_f32.min(max_w);
            let mut panel = menu().w(px(pop_w)).max_w(px(pop_w)).gap(px(1.));
            for (index, cmd) in slash.rows.iter().enumerate() {
                let active = index == selected;
                let hint = if cmd.usage.is_empty() { None } else { Some(cmd.usage.clone()) };
                let desc = if cmd.description.is_empty() { None } else { Some(cmd.description.clone()) };
                let official = !cmd.builtin;
                panel = panel.child(
                    div()
                        .id(("slash-cmd", index))
                        .px(px(8.))
                        .py(px(5.))
                        .rounded(px(theme::R_CONTROL))
                        .when(active, |r| r.bg(theme::selected()))
                        .when(!active, |r| r.hover(|s| s.bg(theme::hover())))
                        .cursor_pointer()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(8.))
                        .on_mouse_down(
                            gpui::MouseButton::Left,
                            cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                window.prevent_default();
                                this.complete_slash(index, cx);
                            }),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .flex()
                                .flex_col()
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(6.))
                                        .type_small()
                                        .child(div().font_weight(theme::SEMIBOLD).text_color(theme::text()).child(cmd.command.clone()))
                                        .when_some(hint, |r, hint| r.child(div().text_color(theme::text_faint()).child(hint))),
                                )
                                .when_some(desc, |r, desc| {
                                    r.child(div().type_small().text_color(theme::text_soft()).truncate().child(desc))
                                }),
                        )
                        .when(official, |r| {
                            r.child(
                                div()
                                    .flex_none()
                                    .px(px(5.))
                                    .py(px(1.))
                                    .rounded(px(theme::R_CHIP))
                                    .bg(theme::hover())
                                    .type_small()
                                    .text_color(theme::text_faint())
                                    .child("official app"),
                            )
                        }),
                );
            }
            return Some(placed("composer-slash-rows-scroll", Place::Above(anchor_for(pop_w)), Layer::Menu, window, panel));
        }
        if self.colon.as_ref().is_some_and(|colon| !colon.cells.is_empty()) {
            let this = cx.weak_entity();
            let pick = move |row: usize, _: &mut Window, cx: &mut App| {
                let _ = this.update(cx, |this, cx| this.complete_colon(row, cx));
            };
            let tone = picker::emoji::tone();
            let (colon, customs, thumbs) = (self.colon.as_ref()?, &self.customs, &mut self.thumbs);
            // Custom emoji are decoded like the chips, off the main thread.
            let image = |custom: &Custom| {
                let path = custom.file.as_ref()?.path.clone()?;
                match thumbs.get(&path, 40, None, cx, Self::thumb_decoded) {
                    picker::images::Picture::Ready(image) => Some(image),
                    _ => None,
                }
            };
            let pop_w = colon::WIDTH.min(max_w);
            let drawn = colon::draw(colon, customs, tone, image, pick).w(px(pop_w)).max_w(px(pop_w));
            return Some(placed("composer-colon-scroll", Place::Above(anchor_for(pop_w)), Layer::Menu, window, drawn));
        }
        if let Some(slash) = self.app_slash.as_ref().filter(|slash| !slash.is_empty()) {
            let this = cx.weak_entity();
            let pick = move |row: usize, _: &mut Window, cx: &mut App| {
                let _ = this.update(cx, |this, cx| this.complete_app_slash(row, cx));
            };
            let pop_w = 360.0_f32.min(max_w);
            let drawn = div().w(px(pop_w)).max_w(px(pop_w)).child(slash::draw(slash, pick));
            return Some(placed("composer-app-slash-scroll", Place::Above(anchor_for(pop_w)), Layer::Menu, window, drawn));
        }
        let list = self.list.as_ref().filter(|list| !list.rows.is_empty())?;
        let this = cx.weak_entity();
        let pick = move |row: usize, _: &mut Window, cx: &mut App| {
            let _ = this.update(cx, |this, cx| this.complete(row, cx));
        };
        let pop_w = 340.0_f32.min(max_w);
        let drawn = complete::draw(list, &self.hub, pick, cx).w(px(pop_w)).max_w(px(pop_w));
        Some(placed("composer-complete-scroll", Place::Above(anchor_for(pop_w)), Layer::Menu, window, drawn))
    }

    /// The picker, above the card, right edge on its trigger's, inside the window.
    fn picker_layer(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let picking = self.picking.as_ref()?;
        if crate::gui::phone::active() {
            // A phone: a bottom sheet the window's width, over a dimmed conversation.
            let size = window.viewport_size();
            let (wide, tall) = (f32::from(size.width), picker::sheet_height(window));
            picking.picker.update(cx, |picker, cx| {
                picker.set_width(wide, cx);
                picker.set_height(tall, cx);
            });
            let panel = picker::sheet_panel().child(picking.picker.clone());
            let scrim = picker::sheet_scrim(window)
                .on_mouse_down(gpui::MouseButton::Left, cx.listener(|this, _, _, cx| this.close_picker(cx)))
                .child(panel);
            return Some(
                gpui::deferred(gpui::anchored().position(gpui::point(px(0.), px(0.))).child(crate::gui::components::fade_in("picker-sheet", 160, scrim)))
                    .priority(Layer::Modal as usize)
                    .into_any_element(),
            );
        }
        let anchor = self.anchors.smile.get()?;
        let place = Place::Above(anchor);
        let viewport = window.viewport_size();
        let wide = f32::from(viewport.width);
        let picker_w = picker::WIDTH.min((wide - 16.).max(200.));
        let room = max_height(place, (wide, f32::from(viewport.height)));
        picking.picker.update(cx, |picker, cx| {
            picker.set_width(picker_w, cx);
            picker.set_height(room.min(picker::HEIGHT), cx);
        });
        let panel = div()
            .w(px(picker_w))
            .rounded(px(theme::R_FLOAT))
            .bg(theme::overlay())
            .border_1()
            .border_color(theme::overlay_edge())
            .overflow_hidden()
            .occlude()
            .child(picking.picker.clone())
            .on_mouse_down_out(cx.listener(|this, _, _, cx| this.close_picker(cx)));
        Some(placed("composer-picker", place, Layer::Popover, window, panel))
    }

    /// A time from the send menu. The field is sent with it, or the menu stays if the send
    /// only asked for a confirm.
    /// Shows the messages of this conversation that wait for their time, in the send menu.
    fn open_scheduled(&mut self, cx: &mut Context<Self>) {
        let Some(key) = self.target.as_ref().map(|target| target.key.clone()) else {
            return;
        };
        self.scheduled = Some(None);
        cx.notify();
        let this = cx.weak_entity();
        ask_later(cx, Request::ScheduledMessages { conversation: key.clone() }, move |answer, cx| {
            let _ = this.update(cx, |this, cx| {
                if this.scheduled.is_none() || this.target.as_ref().is_none_or(|target| target.key != key) {
                    return;
                }
                match answer {
                    Ok(Response::ScheduledMessages { messages }) => this.scheduled = Some(Some(messages)),
                    other => {
                        this.scheduled = None;
                        this.send_menu = false;
                        this.tell(&key, (scheduled_trouble(other), Tone::Refused), cx);
                    }
                }
                cx.notify();
            });
        });
    }

    /// Cancels, sends now or moves one scheduled message, then reads the list again.
    fn change_scheduled(&mut self, request: Request, cx: &mut Context<Self>) {
        let Some(key) = self.target.as_ref().map(|target| target.key.clone()) else {
            return;
        };
        self.scheduled = Some(None);
        cx.notify();
        let this = cx.weak_entity();
        ask_later(cx, request, move |answer, cx| {
            let _ = this.update(cx, |this, cx| match answer {
                Ok(Response::Ok | Response::ScheduledMessage { .. }) => {
                    if this.scheduled.is_some() {
                        this.open_scheduled(cx);
                    }
                }
                other => {
                    this.scheduled = None;
                    this.send_menu = false;
                    this.tell(&key, (scheduled_trouble(other), Tone::Refused), cx);
                    cx.notify();
                }
            });
        });
    }

    fn choose_schedule(&mut self, at: i64, cx: &mut Context<Self>) {
        self.schedule_at = Some(at);
        self.send_menu = false;
        self.actions_menu = false;
        self.mic_menu = false;
        self.schedule_day = None;
        self.send(false, cx);
    }

    /// Unified `+` popover menu for attaching files and network-specific compose actions.
    fn actions_menu_layer(&self, window: &mut Window, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        if !self.actions_menu {
            return None;
        }
        let anchor = self.anchors.actions.get()?;
        let controls = self.controls();
        let actions = self.left_actions(&controls);
        if !actions.uses_menu() {
            return None;
        }
        let mut items = menu_of(220., window);
        if actions.attach {
            items = items.child(
                menu_item("action-attach", Some("icons/paperclip.svg"), "Attach files", Some("⌘U")).on_click(
                    cx.listener(|this, _, _, cx| {
                        this.actions_menu = false;
                        this.attach_files(cx);
                    }),
                ),
            );
        }
        if actions.gif_file {
            items = items.child(
                menu_item("action-gif", Some("icons/image.svg"), "Attach GIF", Some("⇧⌘G")).on_click(
                    cx.listener(|this, _, _, cx| {
                        this.actions_menu = false;
                        this.attach_gif(cx);
                    }),
                ),
            );
        }
        if actions.location {
            items = items.child(
                menu_item("action-location", Some("icons/pin.svg"), "Share location", None).on_click(
                    cx.listener(|this, _, _, cx| {
                        this.actions_menu = false;
                        this.toggle_location_composer(cx);
                    }),
                ),
            );
        }
        if actions.poll {
            items = items.child(
                menu_item("action-poll", Some("icons/list.svg"), "Create poll", None).on_click(
                    cx.listener(|this, _, _, cx| {
                        this.actions_menu = false;
                        this.toggle_poll_composer(cx);
                    }),
                ),
            );
        }
        if actions.thread {
            items = items.child(
                menu_item("action-thread", Some("icons/messages-square.svg"), "Create thread", None).on_click(
                    cx.listener(|this, _, _, cx| {
                        this.actions_menu = false;
                        this.toggle_thread_composer(cx);
                    }),
                ),
            );
        }
        if actions.subject {
            let showing = self.show_subject(cx);
            let label = if showing { "Hide subject" } else { "Add subject" };
            items = items.child(
                menu_item("action-subject", Some("icons/pencil.svg"), label, None).on_click(
                    cx.listener(|this, _, window, cx| {
                        this.actions_menu = false;
                        if this.show_subject(cx) {
                            this.subject.update(cx, |input, cx| input.set_text("", cx));
                            this.subject_open = false;
                            this.focus_next = true;
                        } else {
                            this.subject_open = true;
                            let focus = this.subject.focus_handle(cx);
                            window.focus(&focus, cx);
                        }
                        cx.notify();
                    }),
                ),
            );
        }
        if actions.video_note {
            let hot = self.recording.as_ref().is_some_and(|recording| matches!(recording.state, RecordState::Active));
            let (icon, label) = if self.video_note {
                ("icons/mic.svg", "Switch to voice message")
            } else {
                ("icons/video.svg", "Switch to video message")
            };
            if hot {
                items = items.child(menu_item_disabled("action-video-note", Some(icon), label, None));
            } else {
                items = items.child(
                    menu_item("action-video-note", Some(icon), label, None).on_click(
                        cx.listener(|this, _, _, cx| {
                            this.actions_menu = false;
                            this.video_note = !this.video_note;
                            cx.notify();
                        }),
                    ),
                );
            }
        }
        if actions.format {
            let words = if self.format_open() { "Hide formatting" } else { "Formatting" };
            items = items.child(menu_item("action-format", Some("icons/bold.svg"), words, None).on_click(cx.listener(|this, _, _, cx| {
                this.toggle_format(cx);
                this.focus_next = true;
            })));
        }
        if actions.scheduled {
            items = items.child(menu_item("action-scheduled", Some("icons/clock.svg"), "Scheduled messages", None).on_click(cx.listener(|this, _, _, cx| {
                this.open_send_menu(cx);
                this.open_scheduled(cx);
            })));
        }
        Some(self.menu_layer("composer-actions-menu", Place::Below(anchor), items, window, cx))
    }

    /// Right-click on the mic button: switch between voice message and round video message.
    fn mic_menu_layer(&self, window: &mut Window, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        if !self.mic_menu {
            return None;
        }
        let anchor = self.anchors.mic.get()?;
        let can_video = self.controls().voice && self.target.as_ref().is_some_and(|t| t.can.video_notes);
        if !can_video {
            return None;
        }
        let items = menu_of(200., window)
            .child(
                menu_item_check("mic-mode-voice", !self.video_note, "Voice message", None).on_click(
                    cx.listener(|this, _, _, cx| {
                        this.video_note = false;
                        this.mic_menu = false;
                        cx.notify();
                    }),
                ),
            )
            .child(
                menu_item_check("mic-mode-video", self.video_note, "Video message", None).on_click(
                    cx.listener(|this, _, _, cx| {
                        this.video_note = true;
                        this.mic_menu = false;
                        cx.notify();
                    }),
                ),
            );
        Some(self.menu_layer("composer-mic-menu", Place::Above(anchor), items, window, cx))
    }

    /// Right-click on Send: send quietly, schedule, set importance, or pick a message effect.
    fn send_menu_layer(&self, window: &mut Window, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        if !self.send_menu {
            return None;
        }
        // A phone's Send may not have been drawn yet when the `+` sheet opens Scheduled messages.
        let anchor = self.anchors.send.get().or(self.anchors.actions.get())?;
        let controls = self.controls();
        if !self.has_send_menu(&controls) {
            return None;
        }
        let now = now();
        let mut items = menu_of(260., window);
        if let Some(scheduled) = &self.scheduled {
            items = items.child(menu_item("scheduled-back", Some("icons/calendar.svg"), "Scheduled messages", None).on_click(cx.listener(|this, _, _, cx| {
                this.scheduled = None;
                cx.notify();
            })));
            match scheduled {
                None => items = items.child(menu_item_disabled("scheduled-loading", None, "Loading…", None)),
                Some(list) if list.is_empty() => items = items.child(menu_item_disabled("scheduled-none", None, "Nothing is scheduled here", None)),
                Some(list) => {
                    let tomorrow = schedule::presets(now).into_iter().find(|moment| moment.label.starts_with("Tomorrow"));
                    for (index, message) in list.iter().take(SCHEDULED_SHOWN).enumerate() {
                        let (conversation, id) = (message.conversation.clone(), message.id.clone());
                        items = items.child(menu_separator()).child(menu_label(scheduled_label(message)));
                        let request = Request::SendScheduledNow { conversation: conversation.clone(), scheduled_id: id.clone() };
                        items = items.child(menu_item(("scheduled-now", index), Some("icons/send-horizontal.svg"), "Send now", None).on_click(cx.listener(
                            move |this, _, _, cx| this.change_scheduled(request.clone(), cx),
                        )));
                        if let Some(moment) = &tomorrow {
                            let request = Request::RescheduleMessage { conversation: conversation.clone(), scheduled_id: id.clone(), text: None, post_at: moment.at };
                            items = items.child(menu_item(("scheduled-move", index), Some("icons/calendar.svg"), format!("Move to {}", moment.label.to_lowercase()), None).on_click(
                                cx.listener(move |this, _, _, cx| this.change_scheduled(request.clone(), cx)),
                            ));
                        }
                        let request = Request::CancelScheduled { conversation, scheduled_id: id };
                        items = items.child(menu_item(("scheduled-cancel", index), Some("icons/trash-2.svg"), "Cancel", None).on_click(cx.listener(
                            move |this, _, _, cx| this.change_scheduled(request.clone(), cx),
                        )));
                    }
                }
            }
        } else if let Some(day) = self.schedule_day {
            items = items.child(menu_item("schedule-back", Some("icons/calendar.svg"), "Schedule", None).on_click(cx.listener(|this, _, _, cx| {
                this.schedule_day = None;
                cx.notify();
            })));
            let hours = schedule::hours(now, day);
            if hours.is_empty() {
                items = items.child(menu_item_disabled("schedule-none", None, "No time left that day", None));
            }
            for (index, moment) in hours.into_iter().enumerate() {
                let at = moment.at;
                items = items.child(menu_item(schedule::hour_id(index), Some("icons/calendar.svg"), moment.label, None).on_click(
                    cx.listener(move |this, _, _, cx| this.choose_schedule(at, cx)),
                ));
            }
        } else {
            if controls.silent {
                items = items.child(menu_item("send-silently", Some("icons/bell-off.svg"), "Send without notification", Some("⌥↩")).on_click(
                    cx.listener(|this, _, _, cx| {
                        this.send_menu = false;
                        this.schedule_day = None;
                        this.schedule_at = None;
                        this.send(true, cx);
                    }),
                ));
            }
            if controls.schedule {
                let presets = schedule::presets(now);
                if controls.silent && !presets.is_empty() {
                    items = items.child(menu_separator());
                }
                if self.target.as_ref().is_some_and(|t| t.key.network == Network::Messages) {
                    items = items.child(menu_label("Sends while this computer is on and your phone is reachable."));
                }
                let can_when_online = self.target.as_ref().is_some_and(|t| {
                    schedule::when_online_for(
                        t.key.network,
                        t.kind,
                        t.special != protocol::Special::None || t.bot,
                        t.hidden_last_seen,
                    )
                });
                if can_when_online {
                    items = items.child(
                        menu_item("schedule-when-online", Some("icons/clock.svg"), "Send when online", None).on_click(
                            cx.listener(|this, _, _, cx| this.choose_schedule(protocol::SCHEDULE_WHEN_ONLINE, cx)),
                        ),
                    );
                }
                for (index, moment) in presets.into_iter().enumerate() {
                    let at = moment.at;
                    items = items.child(menu_item(schedule::preset_id(index), Some("icons/calendar.svg"), moment.label, None).on_click(
                        cx.listener(move |this, _, _, cx| this.choose_schedule(at, cx)),
                    ));
                }
                let days = schedule::days(now);
                if !days.is_empty() {
                    items = items.child(menu_label("Pick a day"));
                    for (index, day) in days.into_iter().enumerate() {
                        let label = schedule::day_label(now, day);
                        items = items.child(menu_item(schedule::day_id(index), None, label, None).on_click(cx.listener(
                            move |this, _, _, cx| {
                                this.schedule_day = Some(day);
                                cx.notify();
                            },
                        )));
                    }
                }
                items = items.child(menu_separator()).child(
                    menu_item("scheduled-open", Some("icons/clock.svg"), "Scheduled messages…", None).on_click(cx.listener(|this, _, _, cx| this.open_scheduled(cx))),
                );
            }
            if controls.importance {
                if controls.silent || controls.schedule {
                    items = items.child(menu_separator());
                }
                items = items.child(menu_label("Importance"));
                items = items.child(
                    menu_item_check(
                        "send-importance-normal",
                        self.importance == protocol::Importance::Normal,
                        "Normal",
                        None,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.importance = protocol::Importance::Normal;
                        this.send_menu = false;
                        cx.notify();
                    })),
                );
                items = items.child(
                    menu_item_check(
                        "send-importance-important",
                        self.importance == protocol::Importance::Important,
                        "Important",
                        None,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.importance = protocol::Importance::Important;
                        this.send_menu = false;
                        cx.notify();
                    })),
                );
                items = items.child(
                    menu_item_check(
                        "send-importance-urgent",
                        self.importance == protocol::Importance::Urgent,
                        "Urgent",
                        None,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.importance = protocol::Importance::Urgent;
                        this.send_menu = false;
                        cx.notify();
                    })),
                );
            }
            if controls.effects {
                let offered = self.effects.as_ref().map(|(_, list)| list.as_slice()).unwrap_or_default();
                if !offered.is_empty() {
                    if controls.silent || controls.schedule || controls.importance {
                        items = items.child(menu_separator());
                    }
                    items = items.child(menu_label("Message effect"));
                    if self.effect.is_some() {
                        items = items.child(menu_item("send-effect-none", Some(crate::gui::components::NO_GLYPH), "No effect", None).on_click(cx.listener(
                            |this, _, _, cx| {
                                this.effect = None;
                                this.send_menu = false;
                                cx.notify();
                            },
                        )));
                    }
                    for item in offered.iter().take(12) {
                        let row_id = format!("send-effect-{}", item.id);
                        if item.locked {
                            items = items.child(menu_item_disabled(row_id, Some("icons/star.svg"), item.name.clone(), Some("Premium")));
                        } else {
                            let id = item.id.clone();
                            let picked = self.effect.as_deref() == Some(item.id.as_str());
                            items = items.child(
                                menu_item(
                                    row_id,
                                    Some(if picked { "icons/check.svg" } else { "icons/star.svg" }),
                                    item.name.clone(),
                                    None,
                                )
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.effect = Some(id.clone());
                                    this.send_menu = false;
                                    cx.notify();
                                })),
                            );
                        }
                    }
                }
            }
        }
        Some(self.menu_layer("send-menu", Place::Above(anchor), items, window, cx))
    }

    /// One of the card's menus: at the control that opened it, or a bottom sheet on a phone.
    fn menu_layer(&self, id: &'static str, place: Place, items: Div, window: &mut Window, cx: &mut Context<Self>) -> gpui::AnyElement {
        if !crate::gui::phone::active() {
            return placed(id, place, Layer::Menu, window, items.on_mouse_down_out(cx.listener(|this, _, _, cx| { this.close_menus(cx); })));
        }
        let panel = picker::sheet_panel()
            .max_h(px(picker::sheet_room(window)))
            .child(div().id("composer-menu-rows").flex_1().min_h_0().overflow_y_scroll().px(px(8.)).child(items));
        let scrim = picker::sheet_scrim(window)
            .on_mouse_down(gpui::MouseButton::Left, cx.listener(|this, _, _, cx| { this.close_menus(cx); }))
            .child(panel);
        gpui::deferred(gpui::anchored().position(gpui::point(px(0.), px(0.))).child(crate::gui::components::fade_in(id, 160, scrim)))
            .priority(Layer::Modal as usize)
            .into_any_element()
    }

    /// Closes the card's menus. True when one was open.
    fn close_menus(&mut self, cx: &mut Context<Self>) -> bool {
        let open = self.chip_menu.take().is_some() | self.actions_menu | self.mic_menu | self.send_menu;
        self.actions_menu = false;
        self.mic_menu = false;
        self.send_menu = false;
        self.schedule_day = None;
        self.scheduled = None;
        if open {
            cx.notify();
        }
        open
    }

    /// The frame over the conversation while files are dragged over it.
    fn drop_layer(&self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let drag = self.drag.as_ref().filter(|drag| drag.inside)?;
        let bounds = self.anchors.dock.get()?;
        let target = self.target.as_ref()?;
        let top = self
            .shell
            .upgrade()
            .and_then(|shell| (!self.thread).then(|| shell.read(cx).conversation_body_top()).flatten())
            .unwrap_or(theme::STRIP);
        let height = (f32::from(bounds.bottom()) - top).max(0.);
        let (border, wash, icon, color, title, line) = if drag.folders {
            (theme::danger(), theme::danger_soft(), "icons/circle-alert.svg", theme::danger(), "Folders can't be sent".to_owned(), "Zip it first.".to_owned())
        } else {
            let most = attach::most(&target.can);
            let limit = attach::size(target.can.max_file_bytes);
            (
                theme::accent(),
                theme::accent_wash(),
                "icons/paperclip.svg",
                theme::accent_text(),
                format!("Drop to attach to {}", if target.kind == ConversationKind::Channel && !target.title.starts_with('#') { format!("#{}", target.title) } else { target.title.clone() }),
                format!("Up to {most} files · {limit} each on {}", target.key.network.label()),
            )
        };
        let frame = div()
            .w(bounds.size.width)
            .h(px(height))
            .p(px(8.))
            .on_drop(cx.listener(|this, paths: &ExternalPaths, _, cx| this.dropped(paths, cx)))
            .child(
                div()
                    .size_full()
                    .rounded(px(theme::R_FLOAT))
                    .border_2()
                    .border_color(border)
                    // The messages stay faintly visible under it; the words must read over them.
                    .bg(Rgba { alpha: 0.9, ..theme::over(wash, theme::canvas()) })
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap(px(4.))
                    .child(glyph(icon, 20., color))
                    .child(div().mt(px(4.)).text_size(px(16.)).line_height(px(22.)).font_weight(theme::SEMIBOLD).text_color(theme::text()).child(title))
                    .child(div().type_ui().text_color(theme::text_soft()).child(line)),
            );
        let at = gpui::point(bounds.left(), px(top));
        Some(deferred(gpui::anchored().position(at).child(frame)).priority(Layer::Float as usize).into_any_element())
    }

    #[cfg(feature = "gui-shot")]
    pub fn stage(&mut self, text: Option<String>, typists: Option<Vec<String>>, refused: bool, cx: &mut Context<Self>) {
        if let Some(text) = text {
            self.set_field(&Draft { text, ..Draft::default() }, cx);
        }
        self.typing.update(cx, |typing, _| typing.staged = typists);
        if refused {
            self.caption = Some(("Not sent. You can't post in this channel.".to_owned(), Tone::Refused));
        }
        self.stage_flag(cx);
        cx.notify();
    }

    /// The states `--composer` names. Nothing here asks chatd for anything that changes it.
    #[cfg(feature = "gui-shot")]
    fn stage_flag(&mut self, cx: &mut Context<Self>) {
        let field = |text: &str, tokens: Vec<Token>| Draft {
            text: text.to_owned(),
            subject: String::new(),
            tokens,
            files: Vec::new(),
            note: None,
            reply: None,
        };
        let Some(target) = self.target.clone() else {
            return;
        };
        let key = target.key.clone();
        if staged("reply") || staged("link") {
            self.reply = Some(Reply {
                id: "1".into(),
                name: "Mara Okafor".into(),
                snippet: "Migration finished clean. Resuming consumers now.".into(),
            });
            let text = if staged("link") { "Checked. Route notes: https://trailnotes.example/creek" } else { "Nice, lag looks flat on my side too" };
            self.set_field(&field(text, Vec::new()), cx);
            if staged("link") {
                self.tray = shot_chips(&target, 1);
            }
        } else if staged("edit") {
            let original = "Sounds good. I'll keep the consumers paused until it finishes.";
            self.editing = Some(Editing {
                message: Box::new(Message::plain("1", "me", original, now(), true)),
                pending: None,
                original: original.into(),
                original_tokens: Vec::new(),
                original_attachments: Vec::new(),
                attachments: Vec::new(),
                has_media: false,
                stash: Draft::default(),
                reply: None,
            });
            self.set_field(&field(original, Vec::new()), cx);
        } else if staged("complete") {
            let person = |name: &str, handle: &str, presence| Person {
                key: Key { id: handle.to_owned(), ..key.clone() },
                name: name.to_owned(),
                handle: handle.to_owned(),
                avatar: None,
                bot: false,
                relation: protocol::Relation::None,
                presence,
                status: String::new(),
                link: String::new(),
                emoji: String::new(),
                emoji_file: None,
                activity: None,
                title: String::new(),
                utc_offset: None,
                mark: None,
                nickname: String::new(),
                role_color: None,
                role_icon: None,
                role_emoji: None,
            };
            let found = vec![
                person("Dev Patel", "devp", protocol::Presence::Online),
                person("Devon Reyes", "devon.reyes", protocol::Presence::Idle),
                person("Nadia Devlin", "ndevlin", protocol::Presence::Offline),
                person("Dev Kapoor", "devk", protocol::Presence::Online),
            ];
            let text = "Thanks @Mara Okafor. Can you take a look, @dev";
            let mara = Token { range: 7..19, label: "@Mara Okafor".into(), kind: mention::Kind::Person, id: "mara".into() };
            self.set_field(&field(text, vec![mara]), cx);
            let trigger = mention::Trigger { kind: mention::Kind::Person, start: text.len() - 4, query: "dev".into() };
            let rows = complete::people(Vec::new(), found, &key.account(), "dev");
            self.show_list(List { trigger, rows, selected: 0 }, cx);
        } else if staged("colon") {
            let text = "We found the marten den :tad";
            self.set_field(&field(text, Vec::new()), cx);
            // Answered like a key press: the table now, the account's own once they arrive.
            self.look_up(cx);
        } else if staged("ping") {
            let text = "@everyone the creek route is on for Saturday";
            self.set_field(&field(text, Vec::new()), cx);
            let words = niceties::confirm_words(Some(1_204), &self.place(), &[]).unwrap_or_default();
            self.arm(text.to_owned(), words, cx);
        } else if staged("ping-role") {
            let text = "@trail-crew the creek route is on for Saturday";
            let crew = Token { range: 0..11, label: "@trail-crew".into(), kind: mention::Kind::Role, id: "41".into() };
            self.set_field(&field(text, vec![crew]), cx);
            let words = niceties::confirm_words(None, &self.place(), &["@trail-crew".to_owned()]).unwrap_or_default();
            self.arm(text.to_owned(), words, cx);
        } else if staged("offline") || staged("waiting") {
            self.set_field(&field("Back in ten", Vec::new()), cx);
        } else if staged("files-offline") {
            self.set_field(&field("And the thermos", Vec::new()), cx);
            self.tray = shot_chips(&target, 2);
            self.caption = Some(("Files need a connection. Your text and files are kept.".to_owned(), Tone::Offline));
        } else if staged("video") || staged("mixed-media") {
            self.set_field(&field("Last night on camera 2", Vec::new()), cx);
            let clip = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../chatd/src/demo/photos/camera2-clip.mp4");
            let mut chips = vec![match clip.metadata() {
                Ok(meta) => Staged::new(5, clip, Found::File(meta.len()), &target.can, target.key.network),
                Err(_) => shot_chip(&target, 5, "marten-night.mp4", Found::File(4_600_000)),
            }];
            if staged("mixed-media") {
                chips.extend(shot_chips(&target, 4));
            }
            self.tray = chips;
        } else if staged("chips") || staged("toobig") || staged("chip-menu") {
            self.set_field(&field("Last night on camera 2", Vec::new()), cx);
            self.tray = shot_chips(&target, if staged("chips") { 4 } else { 5 });
            if staged("chip-menu") {
                self.chip_menu = self.tray.get(1).map(|chip| chip.id);
            }
        } else if staged("uploading") && std::env::var_os("TINYCLIENT_DIR").is_some() {
            // Only ever against a scratch daemon: a screenshot must never send on a real account.
            // A real send of two files, silently: with a slow demo upload the pending row shows
            // "Uploading 1 of 2" and the bell-off.
            let dir = std::env::temp_dir().join(format!("tinyclient-shot-upload-{}", std::process::id()));
            let _ = std::fs::create_dir_all(&dir);
            let mut tray = Vec::new();
            for (n, (name, bytes)) in [("trail-notes.pdf", 600_000usize), ("route.gpx", 400_000)].into_iter().enumerate() {
                let path = dir.join(name);
                let _ = std::fs::write(&path, vec![7u8; bytes]);
                tray.push(Staged::new(n as u64 + 1, path, Found::File(bytes as u64), &target.can, target.key.network));
            }
            // Shots never send (`live`); this one does, to the scratch chatd it names only.
            if std::env::var_os("TINYCLIENT_DIR").is_some() {
                let with = protocol::Outgoing { files: tray.iter().filter_map(Staged::outgoing).collect(), silent: true, ..protocol::Outgoing::default() };
                let text = "Notes and the route for Saturday".to_owned();
                let out = Outgoing {
                    key: target.key.clone(),
                    shown: text.clone(),
                    wire: text.clone(),
                    field: text,
                    client_id: client_id(),
                    reply_to: None,
                    tokens: Vec::new(),
                    reply: None,
                    chips: Vec::new(),
                    made: Vec::new(),
                    note: false,
                    voice_chip: None,
                };
                self.dispatch(out, with, cx);
            }
        } else if staged("actions") {
            self.actions_menu = true;
        } else if staged("format") {
            self.phone_format_open = true;
        } else if staged("full") {
            let mut tray = Vec::new();
            let left = attach::admit(&mut tray, (0..12).map(|n| shot_chip(&target, n, &format!("trail-{n}.pdf"), Found::File(1_200_000 + n * 1000))).collect(), &target.can);
            self.tray = tray;
            self.caption = Some((attach::overflow_words(key.network, &target.can, left), Tone::Note));
        } else if staged("drop") || staged("drop-folder") {
            self.drag = Some(DragOver { paths: Vec::new(), folders: staged("drop-folder"), inside: true });
        } else if staged("refused") {
            self.caption = Some(("Sending files isn't built yet. Nothing was attached.".to_owned(), Tone::Note));
        }
    }

    /// `--composer picker-*`: the picker open on a tab, after the card has been drawn once.
    #[cfg(feature = "gui-shot")]
    fn stage_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let tab = if staged("picker-gifs") {
            Tab::Gifs
        } else if staged("picker-stickers") {
            Tab::Stickers
        } else if staged("picker-emoji") || staged("picker-search") || staged("picker-tone") {
            Tab::Emoji
        } else {
            return;
        };
        if self.picking.is_some() || self.anchors.smile.get().is_none() {
            return;
        }
        self.toggle_picker(tab, window, cx);
        if let Some(picking) = &self.picking {
            picking.picker.update(cx, |picker, cx| picker.stage(staged("picker-search"), staged("picker-tone"), cx));
        }
    }
}

/// Chips for pictures: the demo's own pictures on disk stand in for a screenshot and photos.
#[cfg(feature = "gui-shot")]
fn shot_chips(target: &Target, count: usize) -> Vec<Staged> {
    let pictures = shot_pictures();
    let picture = |n: usize| pictures.get(n % pictures.len().max(1)).cloned();
    let mut chips = Vec::new();
    if let Some(path) = picture(0) {
        let mut chip = shot_chip(target, 1, "", Found::File(1_800_000));
        chip.path = path;
        chip.name = "Pasted image 9.41.12.png".into();
        chip.kind = attach::Kind::Image;
        chips.push(chip);
    }
    if let Some(path) = picture(1) {
        let mut chip = shot_chip(target, 2, "IMG_0042.HEIC", Found::File(3_100_000));
        chip.converting = false;
        chip.converted = Some(path);
        chips.push(chip);
    }
    if let Some(path) = picture(2) {
        let mut chip = shot_chip(target, 3, "trail-cam.jpg", Found::File(2_200_000));
        chip.path = path;
        chip.spoiler = target.can.spoiler;
        chips.push(chip);
    }
    chips.push(shot_chip(target, 4, "Trail map for the autumn foray.pdf", Found::File(2_400_000)));
    chips.push(shot_chip(target, 5, "marten-night.mov", Found::File(84_000_000)));
    chips.truncate(count);
    chips
}

#[cfg(feature = "gui-shot")]
fn shot_chip(target: &Target, id: u64, name: &str, found: Found) -> Staged {
    Staged::new(id, PathBuf::from("/tmp").join(name), found, &target.can, target.key.network)
}

/// Pictures the demo wrote under `media/`, for the chips' thumbnails.
#[cfg(feature = "gui-shot")]
fn shot_pictures() -> Vec<PathBuf> {
    fn walk(dir: &std::path::Path, found: &mut Vec<PathBuf>, depth: usize) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        let mut entries: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
        entries.sort();
        for path in entries {
            if path.is_dir() && depth < 4 {
                walk(&path, found, depth + 1);
            } else if std::fs::metadata(&path).is_ok_and(|meta| meta.len() > 20_000) {
                let mut head = [0u8; 4];
                let picture = std::fs::File::open(&path).and_then(|mut file| std::io::Read::read_exact(&mut file, &mut head)).is_ok()
                    && (head == [0x89, b'P', b'N', b'G'] || head[..3] == [0xFF, 0xD8, 0xFF]);
                if picture {
                    found.push(path);
                }
            }
        }
    }
    let mut found = Vec::new();
    walk(&protocol::support_dir().join("media"), &mut found, 0);
    found
}

/// Formats a UTC Unix timestamp as a compact date like `"Mon, Oct 19"` for OOO banners.
fn format_ooo_until(unix_secs: i64) -> String {
    const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    const WEEKDAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
    let raw_days = unix_secs.div_euclid(86_400);
    let weekday = WEEKDAYS[raw_days.rem_euclid(7) as usize];
    let days = raw_days + 719_468;
    let doe = days.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let month = MONTHS[(m - 1).clamp(0, 11) as usize];
    format!("{weekday}, {month} {d}")
}

/// Formats the composer out-of-office banner line for a 1:1 direct chat peer.
fn ooo_banner_text(name: &str, away: &str, until: Option<i64>) -> (String, Option<String>) {
    let who = if name.is_empty() { "This person" } else { name };
    let head = match until.filter(|&ts| ts > 0) {
        Some(ts) => format!("{who} is out of office until {}", format_ooo_until(ts)),
        None => format!("{who} is out of office"),
    };
    let trimmed = away.trim();
    let note = (!trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("Out of office")).then(|| {
        let mut s = trimmed.to_owned();
        protocol::clip(&mut s, 180);
        s
    });
    (head, note)
}

impl Composer {
    /// Compact banner shown above the composer in a 1:1 chat when the peer is out of office.
    fn ooo_banner(&self, target: &Target, cx: &mut Context<Self>) -> Option<Div> {
        if target.kind != ConversationKind::Direct || self.ooo_dismissed.contains(&target.key) {
            return None;
        }
        let peer_id = target.peer.as_deref().filter(|id| !id.is_empty())?;
        let peer_key = Key::new(&target.key.account(), peer_id);
        let (_, away) = self.peer_away.get(&peer_key)?;
        let (away, until) = away.as_ref()?;
        let (head, note) = ooo_banner_text(&target.title, away, *until);
        let dismiss_key = target.key.clone();
        Some(
            div()
                .mb(px(6.))
                .px(px(10.))
                .py(px(6.))
                .rounded(px(theme::R_CONTROL))
                .bg(theme::selected())
                .border_1()
                .border_color(theme::border())
                .flex()
                .items_start()
                .gap(px(8.))
                .child(div().pt(px(2.)).flex_none().child(glyph("icons/calendar.svg", 14., theme::warning())))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .child(div().type_small().font_weight(theme::MEDIUM).text_color(theme::text()).child(head))
                        .children(note.map(|text| div().type_small().text_color(theme::text_soft()).child(text))),
                )
                .child(
                    div()
                        .id("ooo-dismiss")
                        .flex_none()
                        .size(px(20.))
                        .rounded(px(theme::R_CONTROL))
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .hover(|s| s.bg(theme::hover()))
                        .tooltip(tip("Dismiss", None))
                        .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.ooo_dismissed.insert(dismiss_key.clone());
                            cx.notify();
                        }))
                        .child(glyph("icons/x.svg", 12., theme::text_soft())),
                ),
        )
    }
}

impl Focusable for Composer {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.input.focus_handle(cx)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FocusAction {
    Focus,
    Blur,
    Keep,
}

/// Decides what the composer's render pass should do to window focus.
/// The input is in the tree only when `drawn` is true (`can_type()`): the locked bar replaces the
/// card otherwise. Keeping focus on an element outside the tree swallows window shortcuts, so any
/// render where the input is not drawn blurs it — even when `focus_next` is false (for example,
/// when a late `SendRules` response locks a conversation that already held focus).
fn focus_action(blur_next: bool, focus_next: bool, drawn: bool, input_focused: bool) -> FocusAction {
    if blur_next {
        FocusAction::Blur
    } else if focus_next {
        if drawn {
            FocusAction::Focus
        } else if input_focused {
            FocusAction::Blur
        } else {
            FocusAction::Keep
        }
    } else if !drawn && input_focused {
        FocusAction::Blur
    } else {
        FocusAction::Keep
    }
}

impl Render for Composer {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let focus = self.input.focus_handle(cx);
        let blur_next = std::mem::take(&mut self.blur_next);
        let focus_next = std::mem::take(&mut self.focus_next);
        let drawn = self.can_type();
        match focus_action(blur_next, focus_next, drawn, focus.is_focused(window)) {
            FocusAction::Focus => window.focus(&focus, cx),
            FocusAction::Blur => window.blur(cx),
            FocusAction::Keep => {}
        }
        let conversation = self.target.as_ref().filter(|target| self.locked_for(target).is_none()).map(|target| target.key.clone());
        let active = window.is_window_active();
        self.typing.update(cx, |typing, cx| typing.show(conversation.as_ref(), active, cx));
        // A drag that ended outside, or was let go elsewhere, leaves no frame.
        #[cfg(not(feature = "gui-shot"))]
        if self.drag.is_some() && !cx.has_active_drag() {
            self.drag = None;
        }
        if self.tray.is_empty() && self.colon.is_none() && self.thumbs.bytes() > 0 {
            self.thumbs.clear(window, cx);
        }
        self.update_video_posters(window, cx);
        #[cfg(feature = "gui-shot")]
        self.stage_picker(window, cx);
        self.load_effects(cx);

        let phone = crate::gui::phone::active();
        let dock = div()
            .id("composer")
            .role(gpui::Role::Group)
            .aria_label("Composer")
            .flex_none()
            // A phone dock keeps the messages' 16 pt gutters; narrow thread panes tighten to 12 pt.
            .px(px(if self.thread && !phone { 12. } else { 16. }))
            .pt(px(if phone { 4. } else { 0. }))
            .pb(px(if phone {
                use crate::gui::phone::tokens;
                // 8 over the home indicator, 8 over the keyboard's edge while it is up.
                8. + tokens::bottom_padding(tokens::safe_bottom(), tokens::keyboard())
            } else {
                16.
            }))
            // The desktop's dock, on a phone too: no fill and no rule, the card floating on the
            // page the messages are on.
            .flex()
            .flex_col()
            .key_context("Composer")
            .on_action(cx.listener(|this, _: &crate::gui::AttachFile, _, cx| this.attach_files(cx)))
            .on_action(cx.listener(|this, _: &PickEmoji, window, cx| this.toggle_picker(Tab::Emoji, window, cx)))
            .on_action(cx.listener(|this, _: &PickGifs, window, cx| {
                if this.controls().tabs.contains(&Tab::Gifs) {
                    this.toggle_picker(Tab::Gifs, window, cx);
                } else {
                    this.attach_gif(cx);
                }
            }))
            .on_drag_move(cx.listener(|this, event: &gpui::DragMoveEvent<ExternalPaths>, _, cx| {
                let paths = event.drag(cx).paths().to_vec();
                this.drag_moved(event.event.position, event.bounds, &paths, cx);
            }))
            .on_drop(cx.listener(|this, paths: &ExternalPaths, _, cx| this.dropped(paths, cx)));
        let Some(target) = self.target.clone() else {
            return dock;
        };
        let undo = self.undo_join_bar(&target, cx);
        let locked = self.locked_for(&target);
        let show_typing = locked.is_none();
        let body = match locked {
            Some(locked) => self.bar(locked, target.key.network, cx),
            None => self.card(window, cx),
        };
        let anchors = self.anchors.clone();
        let card_anchors = self.anchors.clone();
        // The row sits directly over the card's text, below any banners/panels; hidden when locked.
        dock.children(self.ooo_banner(&target, cx))
            .when(show_typing, |dock| dock.children(self.send_options_bar(cx)))
            .children(self.poll_composer_panel(window, cx))
            .children(self.location_composer_panel(window, cx))
            .children(self.thread_composer_panel(window, cx))
            .children(self.thread_settings_panel(window, cx))
            .when(show_typing, |dock| dock.child(div().pl(px(13.)).child(self.typing.clone())))
            .child(
                div()
                    .relative()
                    .children(undo)
                    .child(body)
                    .child(
                        canvas(move |bounds, window, _| {
                            // A resize can cross a toolbar breakpoint without another input event.
                            let previous = card_anchors.card.replace(Some(bounds));
                            if previous.map(|b| b.size.width) != Some(bounds.size.width) {
                                window.request_animation_frame();
                            }
                        }, |_, _, _, _| {})
                            .absolute()
                            .top_0()
                            .left_0()
                            .size_full(),
                    ),
            )
            .children(self.popover(window, cx))
            .children(self.caption_line(&target, cx))
            .children(self.bot_strip(&target, window, cx))
            .children(self.picker_layer(window, cx))
            .children(self.chip_menu_layer(window, cx))
            .children(self.actions_menu_layer(window, cx))
            .children(self.mic_menu_layer(window, cx))
            .children(self.send_menu_layer(window, cx))
            .children(self.drop_layer(cx))
            .child(canvas(move |bounds, _, _| anchors.dock.set(Some(bounds)), |_, _, _, _| {}).absolute().top_0().left_0().size_full())
    }
}

impl Shell {
    /// Back on a phone closes what the composer has open over the page: its picker or a menu.
    pub(super) fn composer_back(&self, cx: &mut Context<Self>) -> bool {
        self.composers().into_iter().any(|composer| {
            composer.update(cx, |composer, cx| {
                let picking = composer.picking.is_some();
                composer.close_picker(cx);
                composer.close_menus(cx) || picking
            })
        })
    }

    /// The main composer, the thread's, and each conversation window's.
    fn composers(&self) -> Vec<Entity<Composer>> {
        let state = &self.composer_state;
        state.main.get().cloned().into_iter().chain(state.thread.get().cloned()).chain(state.extra.iter().cloned()).collect()
    }

    pub(super) fn composer_playback_redraw(&self, cx: &mut Context<Self>) {
        let ids: Vec<_> = self.composers().iter().map(Entity::entity_id).collect();
        let app: &mut gpui::App = cx;
        for id in ids {
            app.notify(id);
        }
    }

    fn composer_in(&self, thread: bool, cx: &mut Context<Self>) -> Entity<Composer> {
        let slot = if thread { &self.composer_state.thread } else { &self.composer_state.main };
        slot.get_or_init(|| {
            let (shell, hub) = (cx.weak_entity(), self.people_state.hub());
            cx.new(|cx| Composer::new(shell, hub, thread, cx))
        })
        .clone()
    }

    fn can_of(&self, conversation: &Key) -> Capabilities {
        self.snapshot.as_ref().and_then(|snapshot| snapshot.account(&conversation.account())).map(|account| account.can).unwrap_or_default()
    }

    fn send_as_of(&self, conversation: &Key) -> Vec<protocol::SendAs> {
        self.snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.account(&conversation.account()))
            .map(|account| account.send_as.clone())
            .unwrap_or_default()
    }

    /// Whether the account's status says the network ended its session soon after a sign-in (#1121).
    pub(in crate::gui) fn ended_soon_of(&self, conversation: &Key) -> bool {
        self.snapshot.as_ref().and_then(|snapshot| snapshot.account(&conversation.account())).is_some_and(|account| account.ended_soon_after_sign_in)
    }

    /// Where a conversation's composer writes. A screenshot run can lock the link and the kind.
    fn target_of(&self, open: &Conversation, link: Link) -> Target {
        #[cfg(feature = "gui-shot")]
        let (link, kind) = super::people::shot::locked(link, open.kind);
        #[cfg(feature = "gui-shot")]
        let link = if staged("offline") || staged("waiting") { Link::Offline } else { link };
        #[cfg(not(feature = "gui-shot"))]
        let kind = open.kind;
        let mut can = self.can_of(&open.key);
        if open.max_file_bytes > 0 {
            can.max_file_bytes = can.max_file_bytes.max(open.max_file_bytes);
        }
        let blocked_peer = (kind == ConversationKind::Direct)
            .then(|| {
                let peer_id = open.peer.as_deref()?;
                let peer_key = Key::new(&open.key.account(), peer_id);
                let person = self.people_state.hub().person(&peer_key)?;
                (person.relation == protocol::Relation::Blocked).then_some(person)
            })
            .flatten();
        let hidden_last_seen = kind == ConversationKind::Direct
            && open.peer.as_deref().is_some_and(|peer_id| {
                let peer_key = Key::new(&open.key.account(), peer_id);
                let hub = self.people_state.hub();
                let live = hub.status_of(&peer_key);
                let status = if live.is_empty() { hub.person(&peer_key).map(|person| person.status).unwrap_or_default() } else { live };
                rough_last_seen(&status)
            });
        Target {
            topic: open.topic.clone(),
            key: open.key.clone(),
            title: open.title.clone(),
            kind,
            link,
            ended_soon_after_sign_in: self.ended_soon_of(&open.key),
            space: open.space.clone(),
            peer: open.peer.clone(),
            read_only: open.read_only,
            read_only_reason: open.read_only_reason.clone(),
            voice_notes_forbidden: open.voice_notes_forbidden.clone(),
            joined: open.joined,
            blocked_peer,
            special: open.special,
            bot: open.bot,
            hidden_last_seen,
            can,
            send_as: self.send_as_of(&open.key),
            slowmode_seconds: open.slowmode_seconds,
            slowmode_until: (open.slowmode_seconds > 0 && !open.rights.slowmode_exempt).then_some(open.slowmode_until).flatten(),
            rights: open.rights,
            archived: open.archived,
            locked: open.locked,
        }
    }

    /// Imports the handoff into the chosen draft without initiating a send.
    #[cfg(any(target_os = "android", target_os = "ios"))]
    pub(in crate::gui) fn stage_phone_share(
        &self, row: &Conversation, mut items: crate::mobile_share::Items, cx: &mut Context<Self>,
    ) -> Result<(), crate::mobile_share::Items> {
        let link = self.snapshot.as_ref().map_or(Link::SignedOut, |snapshot| snapshot.account_link(&row.key));
        let target = self.target_of(row, link);
        self.composer_in(false, cx).update(cx, |composer, cx| {
            if composer.locked_for(&target).is_some()
                || (!items.files.is_empty() && !controls(&target.can, false).attach)
            {
                return Err(items);
            }
            composer.aim(target.clone(), &row.draft, cx);
            composer.end_edit(cx);
            if !items.text.is_empty() {
                let merged = crate::mobile_share::draft_with_share(composer.input.read(cx).text(), &items.text);
                composer.input.update(cx, |input, cx| input.set_text(&merged, cx));
                composer.follow_text(cx);
                composer.save_draft(cx);
            }
            composer.stage_files_for(target, std::mem::take(&mut items.files), true, cx);
            cx.notify();
            Ok(())
        })
    }

    /// The composer dock of the open conversation.
    pub(super) fn composer(&self, open: &Conversation, link: Link, cx: &mut Context<Self>) -> Div {
        self.people_state.attach(cx);
        // The focused conversation window is the one Watch names. This dock must not replace it.
        self.people_state.hub().watch_conversation(self.watched_conversation_key().as_ref(), cx);
        let target = self.target_of(open, link);
        let composer = self.composer_in(false, cx);
        composer.update(cx, |composer, cx| composer.aim(target, &open.draft, cx));
        #[cfg(feature = "gui-shot")]
        self.stage_composer(&composer, cx);
        let dock = div().flex_none();
        #[cfg(feature = "gui-shot")]
        let dock = dock.children(self.stage_held(&open.key, cx));
        let dock = dock.child(composer);
        #[cfg(feature = "gui-shot")]
        let dock = dock.children(super::people::shot::sheet());
        self.sweep(cx);
        dock
    }

    /// The same dock for the thread pane. A message typed here goes to the thread.
    /// The pane's `Open` has no slowmode or lock, so those come from the held row when one exists.
    #[allow(dead_code)]
    pub(super) fn thread_composer(&self, key: &Key, title: &str, rights: ConversationRights, link: Link, cx: &mut Context<Self>) -> Div {
        let held = self.held_rows().find(|row| row.key == *key).cloned();
        let title = held.as_ref().map(|row| row.title.clone()).unwrap_or_else(|| title.to_owned());
        let rights = held.as_ref().map(|row| row.rights).unwrap_or(rights);
        let slowmode_seconds = held.as_ref().map(|row| row.slowmode_seconds).unwrap_or(0);
        let slowmode_until = held.as_ref().and_then(|row| {
            (row.slowmode_seconds > 0 && !row.rights.slowmode_exempt).then_some(row.slowmode_until).flatten()
        });
        let mut can = self.can_of(key);
        if let Some(bytes) = held.as_ref().map(|row| row.max_file_bytes).filter(|bytes| *bytes > 0) {
            can.max_file_bytes = can.max_file_bytes.max(bytes);
        }
        let target = Target {
            topic: held.as_ref().map(|row| row.topic.clone()).unwrap_or_default(),
            key: key.clone(),
            title,
            kind: ConversationKind::Thread,
            link,
            ended_soon_after_sign_in: self.ended_soon_of(key),
            space: held.as_ref().and_then(|row| row.space.clone()),
            peer: None,
            read_only: held.as_ref().is_some_and(|row| row.read_only),
            read_only_reason: held.as_ref().map(|row| row.read_only_reason.clone()).unwrap_or_default(),
            voice_notes_forbidden: String::new(),
            joined: held.as_ref().map(|row| row.joined).unwrap_or(true),
            blocked_peer: None,
            special: held.as_ref().map(|row| row.special).unwrap_or(protocol::Special::None),
            bot: false,
            hidden_last_seen: false,
            can,
            send_as: self.send_as_of(key),
            slowmode_seconds,
            slowmode_until,
            rights,
            archived: held.as_ref().is_some_and(|row| row.archived),
            locked: held.as_ref().is_some_and(|row| row.locked),
        };
        let draft = held.as_ref().map(|row| row.draft.as_str()).unwrap_or("");
        let composer = self.composer_in(true, cx);
        composer.update(cx, |composer, cx| composer.aim(target, draft, cx));
        div().flex_none().child(composer)
    }

    /// A composer for a conversation window. It opens on the live draft,
    /// including keystrokes the quiet timer has not saved. `thread` is how it
    /// posts. `from_side` reads the right-pane thread slot; otherwise the draft
    /// comes from the main conversation composer. The caller has already
    /// decided that this window owns the draft.
    pub(in crate::gui) fn window_composer(
        &mut self,
        open: &Conversation,
        thread: bool,
        from_side: bool,
        cx: &mut Context<Self>,
    ) -> Entity<Composer> {
        let (shell, hub) = (cx.weak_entity(), self.people_state.hub());
        let composer = cx.new(|cx| Composer::new(shell, hub, thread, cx));
        self.give_live_draft(&composer, &open.key, from_side, cx);
        self.reaim_window_composer(&composer, open, thread, cx);
        self.composer_state.extra.push(composer.clone());
        composer
    }

    /// The main field is on `key`, the side field is, and the main dock
    /// remembers a draft for it without showing that field.
    pub(in crate::gui) fn draft_slot_flags(&self, key: &Key, cx: &App) -> (bool, bool, bool) {
        let look = |slot_thread: bool| {
            let Some(composer) = self.composer_made(slot_thread) else {
                return (false, false);
            };
            let composer = composer.read(cx);
            let aimed = composer.aimed_at(key);
            let remembers = !aimed && composer.held_draft(key, cx).is_some();
            (aimed, remembers)
        };
        let (main_aimed, main_remembers) = look(false);
        let (side_aimed, _) = look(true);
        (main_aimed, side_aimed, main_remembers)
    }

    /// Copies the draft held for `key` onto a window composer before that
    /// window aims, so the row's older text does not win. `from_side` is the
    /// right-pane slot; the main conversation composer is the other one.
    fn give_live_draft(&mut self, composer: &Entity<Composer>, key: &Key, from_side: bool, cx: &mut Context<Self>) {
        let Some(source) = self.composer_made(from_side) else {
            return;
        };
        if source.entity_id() == composer.entity_id() {
            return;
        }
        let Some(handoff) = source.update(cx, |source, cx| source.release_draft(key, cx)) else {
            return;
        };
        composer.update(cx, |composer, cx| composer.accept_draft(key.clone(), handoff, cx));
    }

    fn composer_made(&self, thread: bool) -> Option<Entity<Composer>> {
        let slot = if thread { &self.composer_state.thread } else { &self.composer_state.main };
        slot.get().cloned()
    }

    /// Saves the window composer's draft, gives it to the composer that should
    /// show it, and drops the window composer. The quiet timer is cancelled by
    /// the save. `to_side` is the right-pane thread slot. The main conversation
    /// composer is the other one, including when the conversation is a thread
    /// the main pane opened.
    pub(in crate::gui) fn release_window_composer(
        &mut self,
        composer: Option<Entity<Composer>>,
        to_side: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(composer) = composer else {
            return;
        };
        // The dock's own composer is not a window composer.
        let dock = self.composer_made(false).as_ref().map(Entity::entity_id) == Some(composer.entity_id())
            || self.composer_made(true).as_ref().map(Entity::entity_id) == Some(composer.entity_id());
        if dock {
            self.drop_composers(&[composer]);
            return;
        }
        let released = composer.update(cx, |composer, cx| {
            let key = composer.target.as_ref()?.key.clone();
            composer.release_draft(&key, cx).map(|handoff| (key, handoff))
        });
        if let Some((key, handoff)) = released {
            let dest = self.composer_in(to_side, cx);
            if dest.entity_id() != composer.entity_id() {
                dest.update(cx, |dest, cx| dest.accept_draft(key, handoff, cx));
            }
        }
        self.drop_composers(&[composer]);
    }

    pub(in crate::gui) fn reaim_window_composer(&mut self, composer: &Entity<Composer>, open: &Conversation, thread: bool, cx: &mut Context<Self>) {
        let link = self.snapshot.as_ref().map(|snapshot| snapshot.account_link(&open.key)).unwrap_or(Link::SignedOut);
        let target = if thread {
            Target {
                topic: open.topic.clone(),
                key: open.key.clone(),
                title: open.title.clone(),
                kind: ConversationKind::Thread,
                link,
                ended_soon_after_sign_in: self.ended_soon_of(&open.key),
                space: None,
                read_only: open.read_only,
                read_only_reason: open.read_only_reason.clone(),
                joined: true,
                peer: None,
                blocked_peer: None,
                special: protocol::Special::None,
                bot: false,
                hidden_last_seen: false,
                voice_notes_forbidden: String::new(),
                rights: open.rights,
                slowmode_seconds: open.slowmode_seconds,
                slowmode_until: open.slowmode_until,
                archived: open.archived,
                locked: open.locked,
                can: self.can_of(&open.key),
                send_as: self.send_as_of(&open.key),
            }
        } else {
            self.target_of(open, link)
        };
        let draft = if thread { "" } else { open.draft.as_str() };
        composer.update(cx, |composer, cx| composer.aim(target, draft, cx));
    }

    pub(in crate::gui) fn drop_composers(&mut self, gone: &[Entity<Composer>]) {
        self.composer_state.extra.retain(|composer| !gone.iter().any(|drop| drop == composer));
    }

    // Hooks for the conversation and the window.

    /// Opens or closes the inline thread settings panel on the main composer.
    pub(super) fn composer_toggle_thread_settings(&mut self, cx: &mut Context<Self>) {
        self.composer_in(false, cx).update(cx, |composer, cx| composer.toggle_thread_settings(cx));
    }

    /// The composer that writes to `key`: the main field, the side thread's, or a pop-out
    /// window's. A message belongs to one conversation, so its Edit and Reply go to that one's
    /// field and to no other.
    fn composer_aimed_at(&self, key: &Key, cx: &App) -> Option<Entity<Composer>> {
        let own = [self.composer_state.main.get(), self.composer_state.thread.get()].into_iter().flatten().cloned();
        let all = own.chain(self.conversation_state.windows.composers());
        aimed_at(all.map(|composer| (composer.read(cx).target.as_ref().map(|target| target.key.clone()), composer)), key)
    }

    /// Puts one of my messages of the conversation `key` in that conversation's composer to
    /// be edited, and gives the field the caret.
    pub(super) fn composer_edit(&mut self, key: &Key, message: &Message, window: &mut Window, cx: &mut Context<Self>) {
        let Some(composer) = self.composer_aimed_at(key, cx) else {
            return;
        };
        composer.update(cx, |composer, cx| composer.edit(message, cx));
        if composer.read(cx).can_type() {
            window.focus(&composer.focus_handle(cx), cx);
        }
    }

    /// Makes the next message to the conversation `key` a reply to `message`.
    /// Does nothing on Slack, where a reply is a thread.
    pub(super) fn composer_reply(&mut self, key: &Key, message: &Message, window: &mut Window, cx: &mut Context<Self>) {
        let Some(composer) = self.composer_aimed_at(key, cx) else {
            return;
        };
        composer.update(cx, |composer, cx| composer.reply_to(message, cx));
        if composer.read(cx).can_type() {
            window.focus(&composer.focus_handle(cx), cx);
        }
    }

    /// The id of the message the composer of the conversation `key` is editing.
    pub(super) fn composer_editing_in(&self, key: &Key, cx: &App) -> Option<String> {
        let composer = self.composer_aimed_at(key, cx)?;
        let editing = composer.read(cx).editing.as_ref().map(|editing| editing.message.id.clone());
        editing
    }

    /// The id of the message being edited, so its row can be tinted.
    #[allow(dead_code)]
    /// True while the open conversation's composer is answering a message.
    pub(super) fn composer_replying(&self, cx: &App) -> bool {
        self.composer_state.main.get().is_some_and(|main| main.read(cx).reply.is_some())
    }

    pub(super) fn composer_editing(&self, cx: &App) -> Option<String> {
        let composer = self.composer_state.main.get()?.read(cx);
        composer.editing.as_ref().map(|editing| editing.message.id.clone())
    }

    /// A pointer press can select a chat that is already open. Aim before the
    /// next render so immediate typing always goes to the row that was pressed.
    pub(in crate::gui) fn focus_picked_chat(&self, key: &Key, window: &mut Window, cx: &mut Context<Self>) {
        let Some(snapshot) = &self.snapshot else { return };
        let row = snapshot.open.as_ref();
        let Some(open) = picked_chat(key, self.open.as_ref(), row, super::phone::active(), row.is_some_and(|r| self.age_gated(r))) else {
            return;
        };
        let composer = self.composer_in(false, cx);
        composer.update(cx, |composer, cx| {
            if !composer.aimed_at(key) {
                composer.aim(self.target_of(open, snapshot.account_link(key)), &open.draft, cx);
            }
            // Consume aim's request now. A later click in search or the message
            // pane must win, even if the first frame has not been painted yet.
            composer.focus_next = false;
            if composer.can_type() {
                window.prevent_default();
                window.focus(&composer.focus_handle(cx), cx);
            }
        });
    }

    /// Focuses the open conversation's composer.
    #[allow(dead_code)]
    pub(super) fn composer_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(composer) = self.composer_state.main.get().filter(|composer| composer.read(cx).can_type()) else {
            return;
        };
        window.focus(&composer.focus_handle(cx), cx);
    }

    /// A key pressed with no field focused: the composer takes the focus and the text.
    #[allow(dead_code)]
    pub(super) fn composer_type(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(key) = self.open.as_ref() else { return };
        let Some(composer) = self.composer_state.main.get().filter(|composer| {
            let field = composer.read(cx);
            field.aimed_at(key) && field.can_type()
        }).cloned() else {
            return;
        };
        window.focus(&composer.focus_handle(cx), cx);
        composer.update(cx, |composer, cx| composer.type_text(text, cx));
    }

    /// Pre-fills `/name ` in the open conversation's composer (e.g. when clicking a `</name:id>` mention).
    pub(super) fn composer_fill_command(&mut self, name: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(composer) = self.composer_state.main.get().filter(|composer| composer.read(cx).can_type()).cloned() else {
            return;
        };
        window.focus(&composer.focus_handle(cx), cx);
        composer.update(cx, |composer, cx| composer.fill_command(name, cx));
    }

    /// How far a pending message's files have gone: (bytes sent, bytes in all), from the last
    /// `Change::Upload`. `None` before the first, and once the message has settled.
    #[allow(dead_code)]
    pub(super) fn composer_upload(&self, conversation: &Key, client_id: &str) -> Option<(u64, u64)> {
        let uploads = &self.composer_state.uploads;
        uploads.iter().rev().find(|((key, id), _)| key == conversation && id == client_id).map(|(_, progress)| *progress)
    }

    /// Stops a pending message's upload. It ends `Failed` ("Cancelled"), with Retry.
    #[allow(dead_code)]
    pub(super) fn composer_cancel_upload(&mut self, conversation: &Key, client_id: &str, cx: &mut Context<Self>) {
        if !live() {
            return;
        }
        let request = Request::CancelSend { conversation: conversation.clone(), client_id: client_id.to_owned() };
        self.unsent(request, None, cx);
    }

    // The hold: messages sent while offline.

    fn link_of(&self, conversation: &Key) -> Option<Link> {
        self.snapshot.as_ref().map(|snapshot| snapshot.account_link(conversation))
    }

    /// Starts a message's 60 s wait for its network. False when too much is waiting already.
    fn hold_send(&mut self, held: Held, cx: &mut Context<Self>) -> bool {
        let conversation = held.conversation.clone();
        let taken = self.composer_state.hold.hold(held, Instant::now());
        if taken {
            self.catch_up_sent(&conversation, cx);
        }
        // chatd refused it a moment ago, but the link may have come back since.
        self.composer_links_changed(cx);
        taken
    }

    /// The links changed: what waits for an account that is connected now is sent, and what
    /// waited for one that signed out is gone. The shell calls this from `apply_status`.
    pub(super) fn composer_links_changed(&mut self, cx: &mut Context<Self>) {
        // With chatd away nothing is known; what waits keeps waiting until its time is up.
        if let Some(snapshot) = &self.snapshot {
            let ready = self.composer_state.hold.linked(Instant::now(), |conversation| snapshot.account_link(conversation));
            for held in ready {
                self.send_held(held, cx);
            }
        }
        self.hold_returns(cx);
        self.hold_schedule(cx);
        cx.notify();
    }

    /// What the hold gave up on goes back to the composer it was typed in, so the text is not
    /// lost. Once this update is over: a hold can fail in the middle of that composer's own.
    fn hold_returns(&mut self, cx: &mut Context<Self>) {
        for held in self.composer_state.hold.take_failed() {
            let key = held.conversation.clone();
            let thread = held.typed.thread;
            let found = self.composers().into_iter().find(|composer| {
                let composer = composer.read(cx);
                composer.thread == thread && composer.target.as_ref().is_some_and(|target| target.key == key)
            });
            let slot = if thread { self.composer_state.thread.get().cloned() } else { self.composer_state.main.get().cloned() };
            if let Some(composer) = found.or(slot) {
                cx.defer(move |cx| composer.update(cx, |composer, cx| composer.held_back(held, cx)));
            }
        }
    }

    /// Keeps the one expiry timer in step with the hold: none when nothing waits.
    fn hold_schedule(&mut self, cx: &mut Context<Self>) {
        let wait = self.composer_state.hold.next_expiry(Instant::now());
        self.composer_state.expiry = wait.map(|wait| {
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(wait).await;
                let _ = this.update(cx, |shell, cx| {
                    shell.composer_state.hold.expire(Instant::now());
                    shell.hold_returns(cx);
                    shell.hold_schedule(cx);
                    cx.notify();
                });
            })
        });
    }

    /// Sends a held message under the id it has had since Return, so it cannot go twice.
    fn send_held(&mut self, held: Held, cx: &mut Context<Self>) {
        if !live() {
            return;
        }
        let request = Request::Send {
            conversation: held.conversation.clone(),
            client_id: held.client_id.clone(),
            text: held.wire.clone(),
            reply_to: held.reply_to.clone(),
            with: held.with.clone(),
        };
        let shell = cx.weak_entity();
        ask_later(cx, request, move |answer, cx| {
            let _ = shell.update(cx, |shell, cx| {
                let (key, id) = (&held.conversation, held.client_id.as_str());
                let hold = &mut shell.composer_state.hold;
                match answer {
                    Ok(Response::Sent { message }) => {
                        hold.sent(key, id);
                        shell.send_started(key, id, Some(message), cx);
                    }
                    Ok(Response::Error { code: ErrorCode::Offline, .. }) => hold.refused(key, id, true, "", Instant::now()),
                    Ok(Response::Error { detail, .. }) => hold.refused(key, id, false, &detail, Instant::now()),
                    Ok(_) => hold.refused(key, id, false, "tinyclient's background process answered something it should not have.", Instant::now()),
                    Err(_) => hold.refused(key, id, false, NOT_ANSWERING, Instant::now()),
                }
                shell.hold_returns(cx);
                shell.hold_schedule(cx);
                cx.notify();
            });
        });
    }

    /// The messages of a conversation that wait for its network, or gave up waiting, oldest
    /// first. chatd does not have them: the conversation draws each as a pending row of ours.
    #[allow(dead_code)]
    pub(super) fn held_sends(&self, conversation: &Key) -> Vec<HeldSend> {
        let held = self.composer_state.hold.of(conversation);
        held.map(|held| HeldSend {
            client_id: held.client_id.clone(),
            text: held.text.clone(),
            since: held.since,
            failed: held.failed().is_some(),
        })
        .collect()
    }

    /// What a held row shows under its body: that it waits for the network, or, once it has
    /// given up, why, with Retry and Delete.
    #[allow(dead_code)]
    pub(super) fn held_line(&self, conversation: &Key, held: &HeldSend, cx: &mut Context<Self>) -> Div {
        let reason = self.composer_state.hold.of(conversation).find(|entry| entry.client_id == held.client_id).and_then(Held::failed);
        match reason {
            Some(reason) => self.failed_line(conversation, &held.client_id, reason, cx),
            None => div()
                .mt(px(2.))
                .flex()
                .items_center()
                .gap(px(6.))
                .type_small()
                .text_color(theme::text_faint())
                .child(glyph("icons/wifi-off.svg", 12., theme::warning()))
                .child(format!("Waiting for {}…", conversation.network.label())),
        }
    }

    // What became of a send.

    /// A Tiny file send reached a verdict. The composer that is holding it applies that; otherwise
    /// the verdict waits for the pending-row answer, which can arrive after the upload.
    fn finish_tiny_file(&mut self, client_id: String, outcome: Result<(), String>, cx: &mut Context<Self>) {
        let composers = self.composers();
        let mut consumed = false;
        for composer in composers {
            let (id, outcome) = (client_id.clone(), outcome.clone());
            consumed |= composer.update(cx, |composer, cx| composer.tiny_file_settled(&id, outcome, cx));
        }
        if consumed {
            return;
        }
        crate::tiny_attach::remember_verdict(&mut self.composer_state.tiny_files, client_id, outcome);
    }

    /// Client ids of Tiny file scans still open in this conversation.
    fn scans_open_in(&self, key: &Key, cx: &mut Context<Self>) -> Vec<String> {
        self.composers().iter().flat_map(|composer| composer.read(cx).held_scan_ids(key)).collect()
    }

    /// Tiny file client ids whose send ack has not opened a hold yet.
    fn awaiting_tiny_files(&self, key: &Key, cx: &mut Context<Self>) -> Vec<String> {
        self.composers()
            .iter()
            .filter_map(|composer| composer.read(cx).pending_files.get(key).cloned())
            .collect()
    }

    fn take_tiny_file(&mut self, client_id: &str) -> Option<Result<(), String>> {
        crate::tiny_attach::take_verdict(&mut self.composer_state.tiny_files, client_id)
    }

    /// chatd has stored the message as pending; show it immediately in any open pane and follow
    /// its outcome for the sidebar's mark.
    fn send_started(&mut self, conversation: &Key, client_id: &str, message: Option<protocol::Message>, cx: &mut Context<Self>) {
        self.composer_state.flight.started(conversation, client_id);
        if let Some(message) = message {
            self.conversation_note_sent(conversation, message, cx);
        }
        self.catch_up_sent(conversation, cx);
        cx.notify();
    }

    /// A message sent from this window did not go and nothing has been done about it: one the
    /// hold gave up on, or one the network refused after chatd took it.
    // A send chatd refuses outright is not marked: its text is still in the field with the
    // reason under it, and there is no row to retry or delete that would ever clear the mark.
    #[allow(dead_code)]
    pub(super) fn send_failed_in(&self, conversation: &Key) -> bool {
        self.composer_state.hold.failed_in(conversation) || self.composer_state.flight.failed_in(conversation)
    }

    /// The recording's clock ticks while one runs, as a playing file's players do. One loop:
    /// it exists only while a recording is under way.
    fn recording_ticking(&mut self, cx: &mut Context<Self>) {
        let active = self.composer_state.recording.as_ref().is_some_and(|recording| matches!(recording.state, RecordState::Active));
        if !active || self.composer_state.ticking {
            return;
        }
        self.composer_state.ticking = true;
        cx.spawn(async move |this, cx| loop {
            cx.background_executor().timer(REC_TICK).await;
            let going = this.update(cx, |shell, cx| {
                let active = shell.composer_state.recording.as_ref().is_some_and(|recording| matches!(recording.state, RecordState::Active));
                if !active {
                    shell.composer_state.ticking = false;
                    return false;
                }
                for composer in shell.composers() {
                    composer.update(cx, |_, cx| cx.notify());
                }
                cx.notify();
                true
            });
            if !matches!(going, Ok(true)) {
                return;
            }
        })
        .detach();
    }

    /// Every change chatd reports. Uploads are kept for the pending rows; a file the picker
    /// asked for goes to it; and where a send is on its way, messages changing is one read of
    /// the newest few, to see whether it went.
    pub(super) fn composer_changed(&mut self, change: &Change, cx: &mut Context<Self>) {
        match change {
            Change::Upload { conversation, client_id, sent, total } => {
                let uploads = &mut self.composer_state.uploads;
                uploads.retain(|((key, id), _)| !(key == conversation && id == client_id));
                uploads.push_back(((conversation.clone(), client_id.clone()), (*sent, *total)));
                if uploads.len() > UPLOADS {
                    uploads.pop_front();
                }
                cx.notify();
                return;
            }
            Change::Media { file, .. } => {
                for composer in self.composers() {
                    let (composer, file) = (composer.clone(), file.clone());
                    // Its own update may be running: it hears of the file once that is over.
                    cx.defer(move |cx| composer.update(cx, |composer, cx| composer.media_landed(&file, cx)));
                }
                return;
            }
            Change::Recording { recording } => {
                self.composer_state.recording = recording.clone();
                for composer in self.composers() {
                    let (composer, recording) = (composer.clone(), recording.clone());
                    cx.defer(move |cx| composer.update(cx, |composer, cx| composer.recording_changed(&recording, cx)));
                }
                self.recording_ticking(cx);
            }
            Change::People { account, .. } => {
                for composer in [self.composer_state.main.get(), self.composer_state.thread.get()].into_iter().flatten() {
                    let (composer, account) = (composer.clone(), account.clone());
                    cx.defer(move |cx| composer.update(cx, |composer, cx| composer.forget_peer_away_account(&account, cx)));
                }
            }
            Change::Presence { person, .. } => {
                for composer in [self.composer_state.main.get(), self.composer_state.thread.get()].into_iter().flatten() {
                    let (composer, person) = (composer.clone(), person.clone());
                    cx.defer(move |cx| composer.update(cx, |composer, cx| composer.forget_peer_away_person(&person, cx)));
                }
            }
            _ => {}
        }
        let Change::Messages { conversation } = change else {
            return;
        };
        let awaiting_ack = !self.awaiting_tiny_files(conversation, cx).is_empty();
        if !self.composer_state.flight.in_flight(conversation) && !awaiting_ack {
            return;
        }
        // If an open conversation pane is already refreshing the newest end of this conversation,
        // it feeds the loaded messages directly into `settle_flight`, avoiding a duplicate RPC.
        if self.pane_refreshes_newest(conversation, cx) {
            return;
        }
        let key = conversation.clone();
        let request = Request::Messages { conversation: key.clone(), page: Page::Newest, limit: SETTLE };
        let shell = cx.weak_entity();
        ask_later(cx, request, move |answer, cx| {
            let Ok(Response::Messages { messages, .. }) = answer else {
                return;
            };
            let messages: Vec<Rc<protocol::Message>> = messages.into_iter().map(Rc::new).collect();
            let _ = shell.update(cx, |shell, cx| {
                shell.settle_flight(&key, &messages, cx);
            });
        });
    }

    /// Reconciles in-flight sends, outbox cleanup, voice outcomes, and Tiny file verdicts against
    /// a freshly loaded page covering the newest messages of `key`.
    pub(super) fn settle_flight(&mut self, key: &Key, messages: &[Rc<protocol::Message>], cx: &mut Context<Self>) {
        let awaiting_ack = !self.awaiting_tiny_files(key, cx).is_empty();
        if !self.composer_state.flight.in_flight(key) && !awaiting_ack {
            return;
        }
        let found_state = |client_id: &str| {
            messages
                .iter()
                .find(|message| message.client_id.as_deref() == Some(client_id) || message.id == client_id)
                .map(|message| message.state.clone())
        };
        let outcome_of = |client_id: &str| match found_state(client_id) {
            None => Outcome::Gone,
            Some(SendState::Pending) => Outcome::Pending,
            Some(SendState::Sent) => Outcome::Sent,
            Some(SendState::Failed { .. }) => Outcome::Failed,
        };
        // A send that went no longer needs the files made for it, nor its progress.
        let inflight = self.composer_state.flight.sending_ids(key);
        let watching = self.scans_open_in(key, cx);
        let changed = {
            let state = &mut self.composer_state;
            let settled: Vec<String> = state
                .outbox
                .iter()
                .filter(|(held, id, _)| {
                    held == key
                        && matches!(outcome_of(id), Outcome::Sent | Outcome::Gone)
                        && !crate::tiny_attach::stay_in_flight(watching.iter().any(|open| open == id), found_state(id).as_ref())
                })
                .map(|(_, id, _)| id.clone())
                .collect();
            for id in &settled {
                if let Some(at) = state.outbox.iter().position(|(held, held_id, _)| held == key && held_id == id) {
                    let (_, _, made) = state.outbox.remove(at);
                    delete_later(made);
                }
            }
            state.uploads.retain(|((held, id), _)| held != key || outcome_of(id) == Outcome::Pending);
            // A scan whose row has left the newest page stays in flight. Settling it here
            // would drop the chips before a later Failed can name them.
            let for_flight = |client_id: &str| {
                let state = found_state(client_id);
                if crate::tiny_attach::stay_in_flight(watching.iter().any(|id| id == client_id), state.as_ref()) {
                    Outcome::Pending
                } else {
                    outcome_of(client_id)
                }
            };
            state.flight.settle(key, for_flight) || !settled.is_empty()
        };
        if changed {
            cx.notify();
        }
        for id in &inflight {
            let voice_outcome = match found_state(id) {
                Some(SendState::Sent) => Some(Ok(())),
                Some(SendState::Failed { reason }) => Some(Err(reason)),
                _ => None,
            };
            if let Some(outcome) = voice_outcome {
                for composer in self.composers() {
                    let (key, id, outcome) = (key.clone(), id.clone(), outcome.clone());
                    cx.defer(move |cx| composer.update(cx, |composer, cx| composer.voice_settled(&key, &id, outcome, cx)));
                }
            }
        }
        if key.network != Network::Tiny {
            return;
        }
        let awaiting = self.awaiting_tiny_files(key, cx);
        let finished = crate::tiny_attach::file_verdicts(&inflight, &awaiting, |id| {
            crate::tiny_attach::scan_settled(found_state(id).as_ref())
        });
        for (id, outcome) in finished {
            self.finish_tiny_file(id, outcome, cx);
        }
    }

    /// Remaining slowmode cooldown for `conversation`, in seconds.
    fn slowmode_remaining_for(&self, conversation: &Key, cx: &App) -> u32 {
        let clock = now();
        let check = |slot: &OnceCell<Entity<Composer>>| {
            slot.get()
                .and_then(|composer| {
                    let target = composer.read(cx).target.as_ref().filter(|target| &target.key == conversation)?.clone();
                    if target.rights.slowmode_exempt {
                        return Some(0);
                    }
                    Some(slowmode_remaining(target.slowmode_until, clock))
                })
                .unwrap_or(0)
        };
        check(&self.composer_state.main).max(check(&self.composer_state.thread))
    }

    /// Sends a failed message again. One chatd holds goes back to pending; one the hold gave
    /// up on goes now if its network is there, and otherwise waits another 60 s.
    pub(super) fn retry_send(&mut self, conversation: Key, client_id: String, cx: &mut Context<Self>) {
        if !live() || self.slowmode_remaining_for(&conversation, cx) > 0 {
            return;
        }
        if self.composer_state.hold.has(&conversation, &client_id) {
            let connected = self.link_of(&conversation) == Some(Link::Connected);
            if let Some(held) = self.composer_state.hold.retry(&conversation, &client_id, connected, Instant::now()) {
                self.send_held(held, cx);
            }
            self.hold_schedule(cx);
            cx.notify();
            return;
        }
        self.composer_state.flight.started(&conversation, &client_id);
        self.unsent(Request::Retry { conversation, client_id }, None, cx);
    }

    /// Removes a message that never left. Local: nobody else ever saw it. Files the shell
    /// made for it go too.
    pub(super) fn discard_send(&mut self, conversation: Key, client_id: String, cx: &mut Context<Self>) {
        if self.composer_state.hold.discard(&conversation, &client_id) {
            self.hold_schedule(cx);
            cx.notify();
            return;
        }
        if !live() {
            return;
        }
        if let Some(at) = self.composer_state.outbox.iter().position(|(key, id, _)| *key == conversation && *id == client_id) {
            let (_, _, made) = self.composer_state.outbox.remove(at);
            delete_later(made);
        }
        self.composer_state.flight.discarded(&conversation, &client_id);
        let row = conversation.clone();
        self.unsent(Request::Discard { conversation, client_id }, Some(row), cx);
    }

    /// `refresh` is the conversation whose row to read again when the request went through:
    /// chatd announces a discarded message to nobody, and the sidebar's preview was it.
    fn unsent(&mut self, request: Request, refresh: Option<Key>, cx: &mut Context<Self>) {
        let shell = cx.weak_entity();
        ask_later(cx, request, move |answer, cx| {
            let refused = match answer {
                Ok(Response::Error { detail, .. }) => Some(detail),
                Ok(_) => None,
                Err(err) => Some(crate::client::trouble_words("send", &err)),
            };
            let _ = shell.update(cx, |shell, cx| {
                if let (None, Some(key)) = (&refused, refresh) {
                    shell.refresh_row(key, cx);
                }
                shell.refused = refused;
                cx.notify();
            });
        });
    }

    /// What a message that did not go shows under its body: the network's reason, then Retry
    /// and Delete. A pending message shows nothing here; it is the row that is dimmed.
    #[allow(dead_code)]
    pub(super) fn unsent_line(&self, conversation: &Key, message: &Message, cx: &mut Context<Self>) -> Option<Div> {
        let SendState::Failed { reason } = &message.state else {
            return None;
        };
        let client_id = message.client_id.clone().unwrap_or_else(|| message.id.clone());
        Some(self.failed_line(conversation, &client_id, reason, cx))
    }

    fn failed_line(&self, conversation: &Key, client_id: &str, reason: &str, cx: &mut Context<Self>) -> Div {
        // The id is digits, so it also tells one row's buttons from the next row's.
        let row = client_id.bytes().fold(0u64, |hash, byte| hash.wrapping_mul(31).wrapping_add(byte as u64));
        let small = |id: &'static str, label: &'static str| {
            button((id, row), ButtonKind::Secondary, label)
                .h(px(22.))
                .px(px(8.))
                .type_small()
        };
        let (retry, discard) = (
            (conversation.clone(), client_id.to_owned()),
            (conversation.clone(), client_id.to_owned()),
        );
        let wait = self.slowmode_remaining_for(conversation, cx);
        let retry_btn = if wait > 0 {
            small("retry", "Retry")
                .ml(px(2.))
                .opacity(0.45)
                .cursor_default()
                .tooltip(tip(format!("Slowmode · {} remaining", format_slowmode(wait)), None))
        } else {
            small("retry", "Retry")
                .ml(px(2.))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.retry_send(retry.0.clone(), retry.1.clone(), cx);
                }))
        };
        let actions = div().min_w_0().max_w_full().flex().flex_wrap().gap(px(6.))
            .child(retry_btn)
            .child(small("discard", "Delete").on_click(cx.listener(move |this, _, _, cx| {
                this.discard_send(discard.0.clone(), discard.1.clone(), cx);
            })));
        div().mt(px(2.)).w_full().min_w_0().max_w_full().flex().flex_col().gap(px(4.)).type_small()
            .child(
                div().min_w_0().max_w_full().flex().items_start().gap(px(6.)).text_color(theme::danger())
                    .child(div().pt(px(2.)).child(glyph("icons/circle-alert.svg", 14., theme::danger())))
                    .child(div().flex_1().min_w_0().max_w_full().whitespace_normal().child(format!("Not sent. {reason}"))),
            )
            .child(actions)

    }

    /// `--composer waiting`: the two lines a held row shows, drawn over the dock so they can be
    /// looked at before the conversation draws held rows. Nothing is held and nothing is sent.
    #[cfg(feature = "gui-shot")]
    fn stage_held(&self, conversation: &Key, cx: &mut Context<Self>) -> Option<Div> {
        if !staged("waiting") {
            return None;
        }
        let waiting = HeldSend { client_id: "1".into(), text: "Back in ten".into(), since: now(), failed: false };
        let lines = div().px(px(33.)).pb(px(4.)).flex().flex_col().gap(px(2.)).type_body().text_color(theme::text());
        Some(
            lines
                .child(div().opacity(0.55).child(waiting.text.clone()))
                .child(self.held_line(conversation, &waiting, cx))
                .child(div().mt(px(8.)).text_color(theme::text_soft()).child("On it, give me five minutes."))
                .child(self.failed_line(conversation, "2", &format!("{} did not come back.", conversation.network.label()), cx)),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sidebar_click_targets_only_the_selected_desktop_chat() {
        let mut row = Conversation::new(
            Key { network: Network::Discord, account: "a".into(), id: "selected".into() },
            ConversationKind::Direct, "selected",
        );
        let old = Key { id: "old".into(), ..row.key.clone() };
        assert!(picked_chat(&row.key, Some(&row.key), Some(&row), false, false).is_some());
        assert!(picked_chat(&row.key, Some(&old), Some(&row), false, false).is_none());
        assert!(picked_chat(&old, Some(&old), Some(&row), false, false).is_none());
        assert!(picked_chat(&row.key, Some(&row.key), None, false, false).is_none());
        assert!(picked_chat(&row.key, Some(&row.key), Some(&row), true, false).is_none());
        assert!(picked_chat(&row.key, Some(&row.key), Some(&row), false, true).is_none());
        row.special = protocol::Special::Service;
        assert!(picked_chat(&row.key, Some(&row.key), Some(&row), false, false).is_none());
    }

    #[test]
    fn an_edit_goes_to_the_field_of_its_own_conversation() {
        let key = |id: &str| Key { network: Network::Discord, account: "a".into(), id: id.into() };
        // The main window shows A, a pop-out shows B: a message of B is edited in B's field.
        let fields = || [(Some(key("A")), "main"), (None, "thread"), (Some(key("B")), "popout")].into_iter();
        assert_eq!(aimed_at(fields(), &key("B")), Some("popout"));
        assert_eq!(aimed_at(fields(), &key("A")), Some("main"));
        // No field writes to C, so nothing is put in another conversation's.
        assert_eq!(aimed_at(fields(), &key("C")), None);
    }

    #[test]
    fn composer_rests_clean_without_default_floating_pills_or_extra_leading_icons() {
        // At rest (default importance, no effect, main chat), nothing floats above the composer.
        assert!(!send_options_visible(protocol::Importance::Normal, false, false));
        // Only active choices or Slack thread broadcast surface above the card.
        assert!(send_options_visible(protocol::Importance::Important, false, false));
        assert!(send_options_visible(protocol::Importance::Urgent, false, false));
        assert!(send_options_visible(protocol::Importance::Normal, true, false));
        assert!(send_options_visible(protocol::Importance::Normal, false, true));

        // Left side never renders more than one leading control regardless of network capabilities.
        let telegram = LeftActions { attach: true, location: true, poll: true, video_note: true, ..Default::default() };
        assert_eq!(telegram.leading_button_count(), 1);
        assert!(telegram.uses_menu());

        let discord_channel = LeftActions { attach: true, poll: true, thread: true, ..Default::default() };
        assert_eq!(discord_channel.leading_button_count(), 1);
        assert!(discord_channel.uses_menu());

        let simple = LeftActions { attach: true, ..Default::default() };
        assert_eq!(simple.leading_button_count(), 1);
        assert!(!simple.uses_menu());

        let edit_only = LeftActions::default();
        assert_eq!(edit_only.leading_button_count(), 0);
        assert!(!edit_only.uses_menu());

        // The card has no edge until a send waits for a second Return.
        assert_eq!(card_edge(false).alpha, 0.);
        assert_eq!(card_edge(true), theme::warning());

        // Teams subject row stays hidden at rest until toggled or populated.
        assert!(!subject_visible(true, false, ""));
        assert!(!subject_visible(true, false, "   "));
        assert!(subject_visible(true, true, ""));
        assert!(subject_visible(true, false, "Standup"));
        assert!(!subject_visible(false, true, "Standup"));

        // Send right-click menu opens for Importance and Effects too, not only silent/schedule.
        assert!(has_send_menu_for(false, false, true, false));
        assert!(has_send_menu_for(false, false, false, true));
        assert!(!has_send_menu_for(false, false, false, false));
    }

    #[test]
    fn client_ids_are_digits_and_never_repeat() {
        let ids: Vec<String> = (0..500).map(|_| client_id()).collect();
        assert!(ids.iter().all(|id| !id.is_empty() && id.len() <= 25 && id.bytes().all(|b| b.is_ascii_digit())));
        let unique: std::collections::HashSet<&String> = ids.iter().collect();
        assert_eq!(unique.len(), ids.len());
    }

    #[test]
    fn typing_is_shared_on_slack_and_kept_private_on_discord_until_the_user_says() {
        let account = |network| protocol::AccountKey { network, account: "T1".into() };
        assert!(sends_typing(&account(Network::Slack)));
        assert!(!sends_typing(&account(Network::Discord)));
        assert!(typing_interval(Network::Discord) < Duration::from_secs(10));
    }

    #[test]
    fn the_placeholder_names_where_the_message_goes() {
        assert_eq!(placeholder("#platform", false), "Message #platform");
        assert_eq!(placeholder("#platform", true), "Reply in thread");
    }

    #[test]
    fn a_follow_up_typed_before_the_send_lands_is_kept() {
        assert!(parked_text_is_the_send("hello", "hello"));
        assert!(parked_text_is_the_send("", "   "));
        assert!(!parked_text_is_the_send("hello!", "hello"));
        assert!(!parked_text_is_the_send("hello", ""));
    }

    fn reply(id: &str) -> Option<Reply> {
        Some(Reply { id: id.into(), name: "Mara".into(), snippet: "Migration finished clean.".into() })
    }

    fn mention(range: std::ops::Range<usize>, label: &str) -> Token {
        Token { range, label: label.into(), kind: mention::Kind::Role, id: "41".into() }
    }

    #[test]
    fn ooo_banner_formats_return_date_and_note() {
        let (head, note) = ooo_banner_text("Dee Park", "Back Monday, ask Ben", Some(1_792_396_800));
        assert_eq!(head, "Dee Park is out of office until Mon, Oct 19");
        assert_eq!(note.as_deref(), Some("Back Monday, ask Ben"));

        let (head_no_date, note_default) = ooo_banner_text("Ana Ruiz", "Out of office", None);
        assert_eq!(head_no_date, "Ana Ruiz is out of office");
        assert_eq!(note_default, None);
    }

    #[test]
    fn a_handed_draft_wins_over_what_this_composer_remembered() {
        let handed = Draft { text: "typed in the window".into(), reply: reply("m9"), ..Draft::default() };
        let remembered = Draft { text: "typed before it left".into(), reply: reply("m1"), ..Draft::default() };
        let won = draft_on_open(Some(handed), Some(remembered.clone()), "stored on the row");
        assert_eq!(won.text, "typed in the window");
        assert_eq!(won.reply.as_ref().map(|reply| reply.id.as_str()), Some("m9"));
        // Clearing the window is a draft too: the old memory does not come back.
        let cleared = draft_on_open(Some(Draft::default()), Some(remembered.clone()), "stored on the row");
        assert!(cleared.text.is_empty());
        assert_eq!(draft_on_open(None, Some(remembered), "stored on the row").text, "typed before it left");
        assert_eq!(draft_on_open(None, None, "stored on the row").text, "stored on the row");
    }

    #[test]
    fn a_parked_draft_is_still_a_reply_until_that_reply_goes() {
        let parked = Draft { text: "On it".into(), reply: reply("m1"), ..Draft::default() };
        // Coming back takes a copy of what was parked: the message it answers comes with it.
        let mut back = parked.clone();
        assert_eq!(back.reply.as_ref().map(|reply| reply.id.as_str()), Some("m1"));
        // Another send going, or one that answered nothing, leaves it a reply.
        back.reply_went(Some("m0"));
        back.reply_went(None);
        assert!(back.reply.is_some());
        back.reply_went(Some("m1"));
        assert!(back.reply.is_none());
    }

    #[test]
    fn a_held_message_that_gave_up_comes_back_to_the_empty_field() {
        let typed = Typed { thread: false, field: "@crew back in ten".into(), tokens: vec![mention(0..5, "@crew")], reply: reply("m1") };
        let note = back_words("Slack did not come back.");
        assert_eq!(note, ("Not sent. Slack did not come back. Your text is kept.".to_owned(), Tone::Offline));
        // The field as `went` left it: empty, or only spaces.
        for empty in ["", "  \n"] {
            let mut field = Draft { text: empty.into(), ..Draft::default() };
            put_back(&mut field, typed.clone(), note.clone());
            assert_eq!(field.text, "@crew back in ten");
            assert_eq!(field.tokens, [mention(0..5, "@crew")]);
            assert_eq!(field.reply, reply("m1"));
            assert_eq!(field.note, Some(note.clone()));
        }
    }

    #[test]
    fn a_held_message_that_gave_up_goes_in_front_of_what_was_typed_since() {
        let typed = Typed { thread: false, field: "@crew back in ten".into(), tokens: vec![mention(0..5, "@crew")], reply: reply("m1") };
        let note = back_words("Slack did not come back.");
        // Aimed elsewhere with a draft parked there, or here with new text in the field: the
        // message takes the first line, and nothing typed since is lost.
        let mut since = Draft { text: "and @crew bring rope".into(), tokens: vec![mention(4..9, "@crew")], reply: reply("m2"), ..Draft::default() };
        put_back(&mut since, typed.clone(), note.clone());
        assert_eq!(since.text, "@crew back in ten\nand @crew bring rope");
        assert_eq!(since.tokens, [mention(0..5, "@crew"), mention(22..27, "@crew")]);
        assert!(since.tokens.iter().all(|token| since.text.get(token.range.clone()) == Some("@crew")));
        // A reply chosen since is the newer intent and stays.
        assert_eq!(since.reply, reply("m2"));
        assert_eq!(since.note, Some(note.clone()));
        // Nothing parked there at all: the draft is the message.
        let mut none = Draft::default();
        put_back(&mut none, typed, note);
        assert_eq!((none.text.as_str(), none.reply), ("@crew back in ten", reply("m1")));
    }

    #[test]
    fn a_hold_that_gives_up_hands_the_text_back_and_one_that_sends_does_not() {
        assert_eq!(prove_offline_send_kept(), Ok(()));
    }

    fn target(link: Link, kind: ConversationKind, read_only: bool) -> Target {
        let key = Key { network: Network::Slack, account: "T1".into(), id: "C1".into() };
        Target {
            topic: String::new(),
            key,
            title: "#announcements".into(),
            kind,
            link,
            ended_soon_after_sign_in: false,
            space: None,
            peer: None,
            read_only,
            read_only_reason: String::new(),
            voice_notes_forbidden: String::new(),
            blocked_peer: None,
            special: protocol::Special::None,
            bot: false,
            hidden_last_seen: false,
            joined: true,
            can: Capabilities::default(),
            send_as: Vec::new(),
            slowmode_seconds: 0,
            slowmode_until: None,
            rights: protocol::ConversationRights::default(),
            archived: false,
            locked: false,
        }
    }

    #[test]
    fn slowmode_formats_interval_countdown_and_blocks_return_until_clear() {
        assert_eq!(slowmode_words(0, None, 1000), None);
        assert_eq!(slowmode_words(30, None, 1000).as_deref(), Some("Slowmode · 30 s"));
        assert_eq!(slowmode_words(120, None, 1000).as_deref(), Some("Slowmode · 2 m"));
        assert_eq!(slowmode_words(30, Some(1012), 1000).as_deref(), Some("Slowmode · 12 s remaining"));
        assert_eq!(slowmode_remaining(Some(1012), 1000), 12);
        assert_eq!(slowmode_remaining(Some(1000), 1000), 0);
        assert_eq!(slowmode_words(30, Some(1000), 1000).as_deref(), Some("Slowmode · 30 s"));
        assert_eq!(format_slowmode(3600), "1 h");
        assert_eq!(format_slowmode(3661), "1 h 1 m");
        assert_eq!(format_slowmode(7200), "2 h");
    }

    #[test]
    fn an_expired_account_whose_session_ended_soon_after_a_sign_in_is_said_so_and_can_still_sign_in_again() {
        let (words, action) = expired_card("Discord", true);
        assert_eq!(
            words,
            "Discord ended this session within a minute of the sign-in. Signing in again at once usually ends the same way, and each attempt looks to Discord like a stolen token."
        );
        assert_eq!(action, "Sign in again", "the person can still try again");
        // Expired the ordinary way: today's words, to the letter.
        assert_eq!(expired_card("Discord", false), ("Discord signed you out. Your messages are still here.".to_owned(), "Sign in again"));
        // It is read with `Expired` alone: a link that is up says nothing of a sign-in.
        let mut over = target(Link::Connected, ConversationKind::Channel, false);
        over.ended_soon_after_sign_in = true;
        assert!(over.locked().is_none());
    }

    #[test]
    fn offline_leaves_the_composer_usable_and_read_only_replaces_it() {
        assert!(target(Link::Offline, ConversationKind::Channel, false).locked().is_none());
        assert!(target(Link::Connected, ConversationKind::Direct, false).locked().is_none());
        assert!(matches!(target(Link::SignedOut, ConversationKind::Channel, true).locked(), Some(Locked::SignedOut)));
        assert!(matches!(target(Link::Expired, ConversationKind::Channel, false).locked(), Some(Locked::Expired)));
        let Some(Locked::ReadOnly(sentence)) = target(Link::Connected, ConversationKind::Channel, true).locked() else {
            panic!("a read-only channel takes no message");
        };
        assert_eq!(sentence, "You can read #announcements but not post in it.");
        let Some(Locked::ReadOnly(forum)) = target(Link::Offline, ConversationKind::Forum, false).locked() else {
            panic!("a forum takes no message in the composer");
        };
        assert_eq!(forum, "Start a post with New post.");
        let Some(Locked::ReadOnly(quiet)) = target(Link::Connected, ConversationKind::Forum, true).locked() else {
            panic!("a read-only forum says why");
        };
        assert_eq!(quiet, "You can read #announcements but not post in it.");
    }

    #[test]
    fn conversion_follows_a_parked_revision_without_touching_the_stashed_file() {
        let target = target(Link::Connected, ConversationKind::Direct, false);
        let chip = || Staged::new(next_chip_id(), "photo.heic".into(), Found::File(20), &target.can, target.key.network);
        let mut ordinary = Draft { files: vec![chip()], ..Draft::default() };
        let mut revision = Draft { files: vec![chip()], ..Draft::default() };
        let id = revision.files[0].id;
        let jpeg = Some(PathBuf::from("photo.jpg"));
        assert!(!finish_conversion(&mut ordinary.files, id, &jpeg));
        assert!(finish_conversion(&mut revision.files, id, &jpeg));
        assert_eq!(ordinary.files[0].converted, None);
        assert_eq!(revision.files[0].converted, jpeg);
        assert!(!revision.files[0].converting);
    }

    #[test]
    fn detaching_and_reattaching_keeps_the_unsaved_edit_and_its_reply_destination() {
        let save = Rc::new(EditSave { text: "submitted".into(), tokens: vec![], files: vec![], attachments: vec![] });
        let edit = Editing {
            message: Box::new(Message::plain("1", "me", "old", 1, true)),
            pending: Some(save.clone()),
            original: "old".into(),
            original_tokens: vec![],
            original_attachments: vec![],
            attachments: vec![],
            has_media: false,
            stash: Draft::default(),
            reply: None,
        };
        let key = target(Link::Connected, ConversationKind::Direct, false).key;
        let draft = Draft { text: "normal draft".into(), reply: reply("original"), ..Draft::default() };
        let revision = Draft { text: "submitted and kept typing".into(), ..Draft::default() };
        let mut popout = HashMap::from([(key.clone(), (edit, revision))]);
        let mut dock = HashMap::new();
        let handoff = Handoff::take(&key, draft, &mut popout);
        assert!(popout.is_empty());
        let draft = handoff.install(&key, &mut dock);
        let (edit, revision) = dock.get_mut(&key).unwrap();
        assert!(edit.awaiting(&save));
        assert!(!edit.answer_away(&save, revision, Some(("Not saved.".into(), Tone::Refused))));
        let (visible, edit) = Handoff::take(&key, draft, &mut dock).resume();
        let edit = edit.unwrap();
        assert_eq!(visible.text, "submitted and kept typing");
        assert_eq!(visible.note, Some(("Not saved.".into(), Tone::Refused)));
        assert_eq!(edit.stash.text, "normal draft");
        assert!(edit.reply.is_some());
        assert!(!edit.awaiting(&save));
    }

    /// Return in a window's field, then the field closes before chatd answers.
    #[cfg(feature = "gui-shot")]
    #[gpui::test]
    fn a_send_still_unanswered_goes_with_the_draft_to_the_composer_that_takes_it(cx: &mut gpui::TestAppContext) {
        let here = target(Link::Connected, ConversationKind::Direct, false);
        let key = here.key.clone();
        let sent = || Outgoing {
            key: key.clone(),
            field: "On my way".into(),
            shown: "On my way".into(),
            wire: "On my way".into(),
            client_id: "c1".into(),
            reply_to: None,
            tokens: Vec::new(),
            reply: None,
            chips: Vec::new(),
            made: Vec::new(),
            note: false,
            voice_chip: None,
        };
        for refused in [false, true] {
            let made = |cx: &mut gpui::TestAppContext| cx.new(|cx| Composer::new(WeakEntity::new_invalid(), Hub::default(), false, cx));
            let (window, main) = (made(cx), made(cx));
            let handoff = window.update(cx, |window, cx| {
                window.aim(here.clone(), "", cx);
                window.set_field(&Draft { text: "On my way".into(), ..Draft::default() }, cx);
                window.unanswered.insert(key.clone(), "c1".into());
                window.sending = true;
                window.release_draft(&key, cx).unwrap()
            });
            main.update(cx, |main, cx| {
                main.accept_draft(key.clone(), handoff, cx);
                assert_eq!(main.unanswered.get(&key).map(String::as_str), Some("c1"), "the answer finds this one");
                main.aim(here.clone(), "", cx);
                assert!(main.sending, "the text is on its way, so Return does not send it again");
                let answer = if refused {
                    Response::Error { code: ErrorCode::Refused, detail: "No.".into() }
                } else {
                    Response::Sent { message: Message::plain("c1", "me", "On my way", 1, true) }
                };
                main.sent(sent(), protocol::Outgoing::default(), false, false, Ok(answer), cx);
                assert!(!main.sending && main.unanswered.is_empty());
                assert_eq!(main.input.read(cx).text(), if refused { "On my way" } else { "" });
                assert_eq!(main.caption.is_some(), refused);
            });
        }
    }

    #[test]
    fn a_stale_action_cannot_unlock_a_new_submission_or_send_changed_text() {
        let first = Rc::new(Draft { text: "@everyone hello".into(), ..Draft::default() });
        let second = Rc::new((*first).clone());
        let mut pending = Some(second.clone());
        let mut sending = true;
        assert!(!Draft::finish_action(&mut pending, &mut sending, &first, &first));
        assert!(sending);
        let changed = Draft { text: "a private follow-up".into(), ..Draft::default() };
        assert!(!Draft::finish_action(&mut pending, &mut sending, &second, &changed));
        assert!(!sending && pending.is_none());
        sending = true;
        pending = Some(first.clone());
        assert!(Draft::finish_action(&mut pending, &mut sending, &first, &first));
        assert!(!sending && pending.is_none());
    }

    #[test]
    fn changing_which_alex_is_mentioned_survives_a_late_save() {
        let alex = |id: &str| Token { range: 0..5, label: "@Alex".into(), kind: mention::Kind::Person, id: id.into() };
        let mut edit = Editing {
            message: Box::new(Message::plain("1", "me", "@Alex", 1, true)),
            pending: None,
            original: "@Alex".into(),
            original_tokens: vec![alex("1")],
            original_attachments: vec![],
            attachments: vec![],
            has_media: false,
            stash: Draft::default(),
            reply: None,
        };
        assert!(edit.original_matches("@Alex", &[alex("1")]));
        assert!(!edit.original_matches("@Alex", &[alex("2")]));
        let save = EditSave { text: "@Alex".into(), tokens: vec![alex("2")], files: vec![], attachments: vec![] };
        assert!(!edit.accept(&save, "@Alex", &[alex("3")], &[]));
        assert!(!edit.original_matches("@Alex", &[alex("3")]));
        assert!(edit.original_matches("@Alex", &[alex("2")]));
    }

    #[test]
    fn late_save_acknowledgments_do_not_discard_a_new_revision() {
        let save = Rc::new(EditSave { text: "submitted".into(), tokens: vec![], files: vec![], attachments: vec![] });
        let mut edit = Editing {
            message: Box::new(Message::plain("1", "me", "old", 1, true)),
            pending: Some(save.clone()),
            original: "old".into(),
            original_tokens: vec![],
            original_attachments: vec![],
            attachments: vec![],
            has_media: false,
            stash: Draft::default(),
            reply: None,
        };
        assert!(edit.awaiting(&save));
        assert!(!edit.awaiting(&Rc::new((*save).clone())));
        let mut away = Draft { text: "submitted".into(), ..Draft::default() };
        let refused = Some(("Not saved.".to_owned(), Tone::Refused));
        assert!(!edit.answer_away(&save, &mut away, refused.clone()));
        assert_eq!(away.note, refused);
        assert_eq!(away.text, "submitted");
        assert_eq!(edit.original, "old");
        assert!(!edit.awaiting(&save));
        edit.pending = Some(save.clone());
        assert!(!edit.accept(&save, "submitted plus more", &[], &[]));
        assert_eq!(edit.original, "submitted");
        assert!(!edit.awaiting(&save));
        edit.pending = Some(save.clone());
        assert!(edit.accept(&save, "submitted", &[], &[]));
    }

    #[test]
    fn up_and_save_obey_message_and_account_edit_rules() {
        let mut dest = target(Link::Connected, ConversationKind::Direct, false);
        dest.can.edit = true;
        let mut message = Message::plain("1", "me", "ok", 100, true);
        assert!(dest.can_edit(&message, 200));
        message.id = "scheduled:123".into();
        assert!(!dest.can_edit(&message, 200));
        message.id = "1".into();
        message.can_edit = Some(false);
        assert!(!dest.can_edit(&message, 200));
        message.can_edit = None;
        message.saved_history = true;
        assert!(!dest.can_edit(&message, 200));
        message.saved_history = false;
        dest.key.network = Network::Signal;
        dest.can.edit_window = 120;
        assert!(dest.can_edit(&message, 220));
        assert!(!dest.can_edit(&message, 221));
        dest.key.network = Network::Messages;
        dest.can.edit = false;
        assert!(!dest.can_edit(&message, 200));
    }

    #[test]
    fn only_my_own_delivered_messages_can_be_edited_and_slack_has_no_reply_mode() {
        let mut mine = Message::plain("1", "me", "on it", 0, true);
        assert!(editable(&mine));
        assert!(!editable(&Message::plain("2", "Mara", "on it", 0, false)));
        mine.state = SendState::Pending;
        assert!(!editable(&mine));
        mine.state = SendState::Sent;
        mine.kind = MessageKind::System;
        assert!(!editable(&mine));
        assert!(!replies_inline(Network::Slack));
        assert!(replies_inline(Network::Discord) && replies_inline(Network::Telegram));
    }

    #[test]
    fn the_reply_bar_quotes_one_line_and_a_draft_of_spaces_is_no_draft() {
        let message = Message::plain("1", "Mara", "\n  Migration finished clean.  \nResuming consumers now.", 0, false);
        assert_eq!(snippet(&message), "Migration finished clean.");
        assert_eq!(snippet(&Message::plain("2", "Mara", "", 0, false)), "");
        assert_eq!(draft_text("  \n "), "");
        assert_eq!(draft_text(" kept as typed "), " kept as typed ");
        assert_eq!(draft_text(&"é".repeat(DRAFT_LIMIT + 10)).chars().count(), DRAFT_LIMIT);
    }

    /// Run by hand against a scratch demo daemon (`TINYCLIENT_DIR` set, `chatd --seed-demo`
    /// running): `TC_DRIVE=1 cargo test -p tinyclient --features gui -- --ignored drives`.
    /// Stages a pasted picture and a file the way the composer does, refuses one too big for
    /// the account before any request, sends the rest, and follows the pending row to the end.
    #[test]
    #[ignore]
    fn drives_a_send_with_files_against_a_running_demo() {
        if std::env::var_os("TC_DRIVE").is_none() || std::env::var_os("TINYCLIENT_DIR").is_none() {
            return;
        }
        let Ok(Response::Status { accounts, .. }) = ask(&Request::Status) else { panic!("a demo chatd answers") };
        let discord = accounts.iter().find(|account| account.key.network == Network::Discord).expect("a Discord account");
        let can = discord.can;
        let inbox = Request::Inbox { network: Some(Network::Discord), filter: protocol::InboxFilter::All, offset: 0, limit: 50 };
        let Ok(Response::Conversations { conversations, .. }) = ask(&inbox) else { panic!("an inbox") };
        let open = conversations.iter().find(|c| c.key.network == Network::Discord && !c.read_only).expect("a Discord conversation");

        // A pasted screenshot goes to the outbox; a file from disk stays where it is.
        let outbox = attach::outbox();
        let pasted = attach::write_pasted(&outbox, &vec![7u8; 300_000], "png", SystemTime::now()).expect("written");
        let notes = std::env::temp_dir().join(format!("tc-drive-notes-{}.pdf", std::process::id()));
        std::fs::write(&notes, vec![1u8; 700_000]).unwrap();
        let huge = std::env::temp_dir().join(format!("tc-drive-huge-{}.mov", std::process::id()));
        std::fs::File::create(&huge).unwrap().set_len(can.max_file_bytes + 1).unwrap();

        let mut tray = Vec::new();
        let chips: Vec<Staged> = [&pasted, &notes, &huge]
            .into_iter()
            .enumerate()
            .map(|(id, path)| Staged::new(id as u64, path.clone(), attach::look(path), &can, Network::Discord))
            .collect();
        assert_eq!(attach::admit(&mut tray, chips, &can), 0);
        assert!(tray[2].refused.as_deref().is_some_and(|why| why.starts_with("Too big for Discord")), "{:?}", tray[2].refused);
        assert!(attach::blocker(&tray).is_some(), "Return is held while a chip is refused");
        tray.pop();
        assert!(attach::blocker(&tray).is_none());

        let Ok(Response::Changes { seq, .. }) = ask(&Request::Wait { since: 0 }) else { panic!("changes") };
        let client = client_id();
        let with = protocol::Outgoing { files: tray.iter().filter_map(Staged::outgoing).collect(), ..protocol::Outgoing::default() };
        let send = Request::Send { conversation: open.key.clone(), client_id: client.clone(), text: "Last night on camera 2".into(), reply_to: None, with };
        let Ok(Response::Sent { message }) = ask(&send) else { panic!("stored as pending") };
        assert_eq!(message.state, SendState::Pending);
        assert_eq!(message.attachments.len(), 2, "the pending row lists its files at once");

        let mut since = seq;
        let mut progress = Vec::new();
        let started = Instant::now();
        let mut settled = None;
        while started.elapsed() < Duration::from_secs(20) && settled.is_none() {
            let Ok(Response::Changes { seq, changes, .. }) = ask(&Request::Wait { since }) else { panic!("changes") };
            since = seq;
            for change in changes {
                if let Change::Upload { client_id, sent, total, .. } = change {
                    if client_id == client {
                        progress.push((sent, total));
                    }
                }
            }
            let page = Request::Messages { conversation: open.key.clone(), page: Page::Newest, limit: 10 };
            if let Ok(Response::Messages { messages, .. }) = ask(&page) {
                settled = messages.into_iter().find(|m| m.client_id.as_deref() == Some(client.as_str()) && m.state != SendState::Pending);
            }
        }
        let sent = settled.expect("the send settled");
        assert_eq!(sent.state, SendState::Sent);
        assert_eq!(sent.attachments.len(), 2);
        assert!(progress.len() >= 2, "{progress:?}");
        assert!(progress.windows(2).all(|pair| pair[0].0 <= pair[1].0), "{progress:?}");
        assert_eq!(progress.last().map(|(sent, total)| sent == total), Some(true));
        tracing::warn!("upload progress: {progress:?}");
        // Settled: the files the shell made for it may go.
        attach::delete_made(&outbox, std::slice::from_ref(&pasted));
        assert!(!pasted.exists());
        let _ = std::fs::remove_file(&notes);
        let _ = std::fs::remove_file(&huge);
    }

    #[test]
    fn slowmode_countdown_and_timed_mute_format_cleanly() {
        assert_eq!(format_countdown(5), "0:05");
        assert_eq!(format_countdown(30), "0:30");
        assert_eq!(format_countdown(95), "1:35");
        assert_eq!(format_countdown(3665), "1:01:05");
        let soon = format_ban_until(1_700_003_600, 1_700_000_000);
        assert!(soon.starts_with("You can send messages again at "), "{soon}");
        let later = format_ban_until(1_700_200_000, 1_700_000_000);
        assert!(later.starts_with("You can send messages again on "), "{later}");
        // January (month index 0 internally) must never format as month 00.
        let jan = format_ban_until(1_768_478_400, 1_768_000_000);
        assert!(jan.contains("January") || jan.contains("Jan"), "expected January date, got: {jan}");
        assert!(!jan.contains("-00-"), "month off-by-one: {jan}");
    }

    #[test]
    fn slack_slash_trigger_is_the_command_name_only() {
        assert_eq!(slack_slash_trigger("/", 1), Some("/"));
        assert_eq!(slack_slash_trigger("/to", 3), Some("/to"));
        assert_eq!(slack_slash_trigger("/topic hello", 12), None);
        assert_eq!(slack_slash_trigger("hello /me", 9), None);
    }

    #[test]
    fn same_carrier_senders_keep_their_masked_number_suffix() {
        let mut sender = protocol::SendAs {
            id: "one".into(), label: "Example Wireless".into(), color: None, detail: "RCS · +1 ••• ••• ••13".into(),
        };
        assert_eq!(sender_label(Network::Messages, &sender), "••13");
        assert_eq!(sender_label(Network::Telegram, &sender), "Example Wireless");
        sender.detail = "SMS · +44 •••• ••••21".into();
        assert_eq!(sender_label(Network::Messages, &sender), "••21");
        sender.detail = "SMS".into();
        assert_eq!(sender_label(Network::Messages, &sender), "Example Wireless");
    }

    #[test]
    fn the_controls_share_the_field_row_until_the_field_would_be_too_narrow() {
        // Attach, "Aa", emoji and send in the main pane, in a 360 pt thread, and in a 320 pt one.
        assert!(one_row(900., 4, false));
        assert!(one_row(320., 4, false));
        assert!(!one_row(280., 4, false));
        // The sender's chip takes its room too.
        assert!(!one_row(320., 4, true));
        // Not measured yet: no jump from two rows to one on the first frame.
        assert!(one_row(0., 5, true));
    }

    #[test]
    fn late_custom_emoji_results_from_another_discord_space_or_older_generation_are_discarded() {
        let account = AccountKey { network: Network::Discord, account: "u1".into() };
        let guild_a = Key::new(&account, "guild-a");
        let guild_b = Key::new(&account, "guild-b");
        let scope_a = (account.clone(), Some(guild_a));
        let scope_b = (account, Some(guild_b));

        // Switching to another space on the same account discards the earlier space's late page.
        assert!(!customs_answer_is_current(Some(&scope_b), 2, &scope_a, 1));
        assert!(!customs_answer_is_current(Some(&scope_b), 1, &scope_a, 1));
        // Returning to the original space or refreshing bumps the generation so stale pages drop.
        assert!(!customs_answer_is_current(Some(&scope_a), 3, &scope_a, 1));
        assert!(!customs_answer_is_current(None, 2, &scope_a, 1));
        // Only the active scope and current generation are accepted.
        assert!(customs_answer_is_current(Some(&scope_b), 2, &scope_b, 2));
    }

    #[test]
    fn late_lock_while_focused_blurs_input_so_shortcuts_keep_working() {
        // Explicit blur always blurs.
        assert_eq!(focus_action(true, false, true, true), FocusAction::Blur);
        // Opening a writable conversation focuses the input.
        assert_eq!(focus_action(false, true, true, false), FocusAction::Focus);
        // Opening a locked conversation blurs an already-focused input, and leaves other focus alone.
        assert_eq!(focus_action(false, true, false, true), FocusAction::Blur);
        assert_eq!(focus_action(false, true, false, false), FocusAction::Keep);
        // A late SendRules lock arrives after focus_next was already consumed: the focused input
        // disappears from the tree and must be blurred so window shortcuts are not swallowed.
        assert_eq!(focus_action(false, false, false, true), FocusAction::Blur);
        // When focus is elsewhere (e.g. search or sidebar), locking the composer leaves it alone.
        assert_eq!(focus_action(false, false, false, false), FocusAction::Keep);
        // Normal focused render while writable stays focused.
        assert_eq!(focus_action(false, false, true, true), FocusAction::Keep);
    }
}

/// Whether an in-flight custom emoji catalog answer still matches the active account, space and request.
fn customs_answer_is_current(
    active_scope: Option<&(AccountKey, Option<Key>)>,
    active_generation: u64,
    expected_scope: &(AccountKey, Option<Key>),
    generation: u64,
) -> bool {
    active_generation == generation && active_scope == Some(expected_scope)
}
