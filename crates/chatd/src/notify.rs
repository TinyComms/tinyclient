//! System notifications, from chatd, so they arrive with the window closed
//! (`docs/product/09-settings.md` N1 to N13 and its silence rules, `docs/design/06-live-signals.md`
//! §6). Three parts:
//!
//! - [`decide`] and [`decide_ring`]: whether a live message or a ring notifies, with what sound
//!   and how much it shows. Pure, so every rule is tested on its own.
//! - [`Notes`]: one notification per conversation, replaced in place with its newest three
//!   lines, withdrawn once the conversation is read anywhere; the ring's own notification,
//!   withdrawn when the ring stops. It posts to a `notifier::Sink` and says which sound to play.
//! - [`start`]: the thread that owns them, fed by the hub ([`Event`]), that plays sounds with
//!   `mediad --sound` and carries out what the user did with a notification through the same
//!   requests the window sends.

use crate::hub::{lock, now, Hub};
use crate::server::Chat;
use notifier::{Activation, Kind, Note, Sink};
use protocol::media_host::MediaChild;
use protocol::settings::{self, Values, GLOBAL};
use protocol::{
    Call, CallState, Conversation, ConversationKind, Key, Message, Network, Request, Response,
    Special, Watching,
};
use std::collections::{HashMap, VecDeque};
use std::process::{Command, Stdio};
use std::sync::mpsc::{channel, RecvTimeoutError, Receiver, Sender};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

/// A message older than this when it is heard is catch-up, not news: history at connect.
const STALE: i64 = 120;
/// No second sound for a conversation within this of its last one.
const REPLACED_QUIET: Duration = Duration::from_secs(10);
/// No sound within this of any other.
const ANY_QUIET: Duration = Duration::from_secs(3);
/// Lines kept in a conversation's notification.
const LINES: usize = 3;
/// A shell that asked `Wait` this recently is up; a click older than that starts one.
const SHELL_ALIVE: Duration = Duration::from_secs(45);

/// How much a notification shows (N4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Preview {
    Full,
    Sender,
    Nothing,
}

impl Preview {
    fn of(word: &str) -> Preview {
        match word {
            "full" => Preview::Full,
            "sender" => Preview::Sender,
            "nothing" => Preview::Nothing,
            _ => Preview::Sender,
        }
    }
}

/// What is true when a message arrives, beyond the settings.
#[derive(Debug, Clone, Default)]
pub struct Moment {
    /// Unix seconds now.
    pub now: i64,
    /// Minutes after local midnight now, for quiet hours.
    pub minute: u32,
    /// The account's own status is Do Not Disturb on the network.
    pub dnd: bool,
    /// I am in a call (joined, connecting or reconnecting).
    pub in_call: bool,
    /// I am actively sharing my screen in a joined call.
    pub sharing: bool,
    /// A supported broadcast app (OBS / Streamlabs) is running.
    pub obs_running: bool,
    /// What the window shows, and whether it has focus.
    pub watching: Watching,
    pub locked: bool,
    /// The system's own Do Not Disturb holds notifications, on a system where we play the sound
    /// ourselves: the banner is still posted for the system to hold, and nothing sounds.
    pub os_quiet: bool,
    /// This conversation sounded within [`REPLACED_QUIET`].
    pub sounded_here: bool,
    /// Anything sounded within [`ANY_QUIET`].
    pub sounded_any: bool,
    /// The level chosen for this conversation on the network itself, or else the account's
    /// default there (`Hub::network_levels`), when the network told one.
    pub network_level: Option<protocol::Notify>,
}

/// To post, and how.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verdict {
    /// Post a notification. Off for a ring while the window has focus: its own card shows it.
    pub banner: bool,
    /// The sound's settings word, or `None` for a silent notification.
    pub sound: Option<String>,
    pub preview: Preview,
    pub mention: bool,
}

/// Whether a quiet-hours window holds `minute`; one that crosses midnight holds both ends.
pub fn in_window(from: u32, to: u32, minute: u32) -> bool {
    match from.cmp(&to) {
        std::cmp::Ordering::Equal => false,
        std::cmp::Ordering::Less => (from..to).contains(&minute),
        std::cmp::Ordering::Greater => minute >= from || minute < to,
    }
}

/// N7 and N8: nothing is posted now.
fn hushed(values: &Values, moment: &Moment) -> bool {
    let quiet = values.on(settings::QUIET_HOURS) && in_window(values.minute(settings::QUIET_FROM), values.minute(settings::QUIET_TO), moment.minute);
    quiet || values.paused(moment.now).is_some()
}

/// Streamer mode suppresses notification banners and sounds while leaving unread counts alone.
fn streamer_silenced(values: &Values, moment: &Moment) -> bool {
    values.streamer_active(moment.sharing, moment.obs_running)
}

/// The level that applies to a conversation: its own, else its account's, else the global one.
fn level<'a>(values: &'a Values, conversation: &Key) -> &'a str {
    let own = values.stored(&settings::conversation_scope(conversation), settings::NOTIFY_ABOUT);
    let account = values.stored(&settings::account_scope(&conversation.account()), settings::NOTIFY_ABOUT);
    own.or(account).unwrap_or_else(|| values.word(GLOBAL, settings::NOTIFY_ABOUT))
}

/// The sound for a message: the conversation's (S6), the account's (S5), then S3 or S2.
fn sound_word(values: &Values, conversation: &Key, mention: bool) -> String {
    let own = values.stored(&settings::conversation_scope(conversation), settings::SOUND);
    let account = values.stored(&settings::account_scope(&conversation.account()), settings::SOUND);
    let message = values.word(GLOBAL, settings::MESSAGE_SOUND);
    let chosen = own.or(account).unwrap_or_else(|| match values.word(GLOBAL, settings::MENTION_SOUND) {
        "same" => message,
        mention_sound if mention => mention_sound,
        _ => message,
    });
    chosen.to_owned()
}

/// The preview that applies now: the locked one while the screen is locked.
fn preview(values: &Values, locked: bool) -> Preview {
    Preview::of(values.word(GLOBAL, if locked { settings::PREVIEW_LOCKED } else { settings::PREVIEW }))
}

/// Whether one live message notifies, in the order of the settings doc's silence rules.
pub fn decide(values: &Values, conversation: &Conversation, message: &Message, moment: &Moment) -> Option<Verdict> {
    let key = &conversation.key;
    // Mine, from any device; catch-up after a connect; the conversation being read.
    if message.outgoing || message.deleted || moment.now - message.sent > STALE {
        return None;
    }
    if moment.watching.focused && moment.watching.conversation.as_ref() == Some(key) {
        return None;
    }
    let urgent = message.importance == protocol::Importance::Urgent;
    if !values.on(settings::NOTIFY) || (conversation.muted && !urgent) || conversation.hidden || conversation.special == Special::Request {
        return None;
    }
    let mention = message.mentions_me;
    // "All new messages" or "Nothing" chosen on the network itself stands wherever this device
    // has no choice of its own: for the conversation, for its account, or for everything.
    // "Mentions" is what the levels here already mean by default. A thread follows its own rule
    // (`followed_thread`), not its channel's.
    let scopes = [settings::conversation_scope(key), settings::account_scope(&key.account()), GLOBAL.to_owned()];
    let own = scopes.iter().any(|scope| values.stored(scope, settings::NOTIFY_ABOUT).is_some());
    let level = match moment.network_level.filter(|_| !own && conversation.kind != ConversationKind::Thread) {
        Some(protocol::Notify::All) => "all",
        Some(protocol::Notify::Nothing) => "off",
        _ => level(values, key),
    };
    // Bots and the archive raise nothing but mentions anywhere (`Conversation::badge`).
    let quiet_row = conversation.bot || conversation.archived;
    let followed_thread =
        conversation.kind == ConversationKind::Thread && conversation.followed && values.on(settings::NOTIFY_THREADS);
    let keyword_hit = !quiet_row && settings::keyword_matches(&message.text, &values.keywords());
    let wanted = match level {
        "off" => false,
        "all" => mention || urgent || followed_thread || keyword_hit || !quiet_row,
        // Direct messages and mentions; a conversation set to mentions only means it.
        _ if values.stored(&settings::conversation_scope(key), settings::NOTIFY_ABOUT).is_some() => {
            mention || urgent || followed_thread || keyword_hit
        }
        _ => mention || urgent || followed_thread || keyword_hit || (conversation.kind.is_direct() && !quiet_row),
    };
    let kind_on = if urgent || followed_thread || keyword_hit {
        true
    } else {
        match conversation.kind {
            ConversationKind::Direct => values.on(settings::NOTIFY_DIRECT),
            ConversationKind::Group => values.on(settings::NOTIFY_GROUPS),
            _ if mention => values.on(settings::NOTIFY_MENTIONS),
            _ => true,
        }
    };
    let tiny_on = key.network != Network::Tiny || conversation.kind.is_direct() || values.on(settings::NOTIFY_TINY);
    if !wanted || !kind_on || !tiny_on {
        return None;
    }
    if hushed(values, moment) || moment.dnd || streamer_silenced(values, moment) {
        return None;
    }
    let in_call = values.word(GLOBAL, settings::IN_CALL);
    if moment.in_call && in_call == "nothing" {
        return None;
    }
    let silent = !values.on(settings::SOUNDS)
        || (moment.in_call && in_call != "sounds")
        // The window has focus on another conversation: a banner, no sound (design 06 §6).
        || moment.watching.focused
        || moment.os_quiet
        || moment.sounded_here
        || moment.sounded_any;
    let sound = Some(sound_word(values, key, mention || urgent || keyword_hit)).filter(|word| !silent && word != "none");
    let mut show = preview(values, moment.locked);
    if conversation.age_restricted && show == Preview::Full {
        show = Preview::Sender;
    }
    Some(Verdict { banner: true, sound, preview: show, mention: mention || urgent || keyword_hit })
}

/// Whether a reaction to one of my messages notifies. Respects mutes, focus, quiet hours,
/// Do Not Disturb, and the `notify_reactions` scope (`off` / `direct` / `everywhere`).
pub fn decide_reaction(
    values: &Values,
    conversation: &Conversation,
    outgoing_target: bool,
    moment: &Moment,
) -> Option<Verdict> {
    if !outgoing_target {
        return None;
    }
    let key = &conversation.key;
    if moment.watching.focused && moment.watching.conversation.as_ref() == Some(key) {
        return None;
    }
    if !values.on(settings::NOTIFY)
        || conversation.muted
        || conversation.hidden
        || conversation.special == Special::Request
    {
        return None;
    }
    if level(values, key) == "off" {
        return None;
    }
    let allowed = match values.word(GLOBAL, settings::NOTIFY_REACTIONS) {
        "everywhere" => true,
        "direct" => conversation.kind.is_direct(),
        _ => false,
    };
    if !allowed {
        return None;
    }
    if hushed(values, moment) || moment.dnd || streamer_silenced(values, moment) {
        return None;
    }
    let in_call = values.word(GLOBAL, settings::IN_CALL);
    if moment.in_call && in_call == "nothing" {
        return None;
    }
    let silent = !values.on(settings::SOUNDS)
        || (moment.in_call && in_call != "sounds")
        || moment.watching.focused
        || moment.os_quiet
        || moment.sounded_here
        || moment.sounded_any;
    let sound = Some(sound_word(values, key, false)).filter(|word| !silent && word != "none");
    let mut show = preview(values, moment.locked);
    if conversation.age_restricted && show == Preview::Full {
        show = Preview::Sender;
    }
    Some(Verdict { banner: true, sound, preview: show, mention: false })
}

/// Whether a ring posts (N5, N9, N3) and whether it is heard. `None`: nothing at all.
pub fn decide_ring(values: &Values, conversation: &Key, moment: &Moment) -> Option<Verdict> {
    decide_ring_in(values, conversation, moment, false)
}

/// `direct` is a one-to-one conversation. A Tiny direct rings even when Tiny server
/// notifications are off, the same way a Tiny direct message does. A muted direct message
/// (conversation-scoped `NOTIFY_ABOUT = "off"`) still rings for calls; only silencing the whole
/// account or turning incoming calls off stops it.
pub fn decide_ring_in(
    values: &Values,
    conversation: &Key,
    moment: &Moment,
    direct: bool,
) -> Option<Verdict> {
    let calls = values.word(GLOBAL, settings::CALLS);
    let silenced = if direct {
        values.stored(&settings::account_scope(&conversation.account()), settings::NOTIFY_ABOUT) == Some("off")
    } else {
        level(values, conversation) == "off"
    };
    if calls == "off" || silenced || moment.dnd || streamer_silenced(values, moment) {
        return None;
    }
    if conversation.network == Network::Tiny && !direct && !values.on(settings::NOTIFY_TINY) {
        return None;
    }
    if hushed(values, moment) && !values.on(settings::CALLS_THROUGH) {
        return None;
    }
    let ring = values.word(GLOBAL, settings::RING_SOUND);
    let sound =
        (calls == "ring" && values.on(settings::SOUNDS) && ring != "none" && !moment.os_quiet).then(|| ring.to_owned());
    Some(Verdict {
        banner: !moment.watching.focused,
        sound,
        preview: preview(values, moment.locked),
        mention: false,
    })
}

/// The window writes this file while its screen lock is held. Chatd reads it and
/// does not ask the protocol for a new field.
pub const SHELL_LOCK_FILE: &str = "shell-lock";

/// Whether the window is covering itself. A missing file is unlocked.
pub fn app_locked() -> bool {
    protocol::support_dir().join(SHELL_LOCK_FILE).is_file()
}

/// A notification while the app lock is held: the words "New message",
/// no sender, no text, and no reply. A ring is left alone.
pub fn redact_for_app_lock(title: String, subtitle: String, body: String, can_reply: bool, locked: bool) -> (String, String, String, bool) {
    if locked { ("New message".to_owned(), String::new(), String::new(), false) } else { (title, subtitle, body, can_reply) }
}

/// The notification's id for a conversation, stable across messages.
pub fn note_id(conversation: &Key) -> String {
    format!("m:{}:{}:{}", conversation.network.label(), conversation.account, conversation.id)
}

fn ring_id(conversation: &Key) -> String {
    format!("r:{}:{}:{}", conversation.network.label(), conversation.account, conversation.id)
}

/// A reminder's notification id: one conversation, one message.
fn reminder_id(conversation: &Key, message_id: &str) -> String {
    format!("d:{}:{}:{}:{message_id}", conversation.network.label(), conversation.account, conversation.id)
}

/// Where a message was said, for the subtitle: a group's name, `#channel · Space`.
fn place(conversation: &Conversation) -> String {
    match conversation.kind {
        ConversationKind::Direct => String::new(),
        ConversationKind::Group => conversation.title.clone(),
        ConversationKind::Thread => format!("Thread in {}", conversation.title),
        _ if conversation.space_title.is_empty() => format!("#{}", conversation.title.trim_start_matches('#')),
        _ => format!("#{} · {}", conversation.title.trim_start_matches('#'), conversation.space_title),
    }
}

fn first_name(name: &str) -> &str {
    name.split_whitespace().next().unwrap_or(name)
}

/// One conversation's notification, as last posted.
struct Group {
    /// Newest last: sender and text.
    lines: VecDeque<(String, String)>,
    mention: bool,
    sounded: Option<Instant>,
}

/// Every notification on screen, and what they were for.
pub struct Notes {
    sink: Box<dyn Sink>,
    /// Whether the window's lock is held, asked each time a note is made.
    locked: fn() -> bool,
    groups: HashMap<Key, Group>,
    /// Note ids back to their conversations, for what the user does with one.
    ids: HashMap<String, Key>,
    /// Detected one-time code for a currently posted notification, when previews are shown.
    codes: HashMap<String, String>,
    ringing: Option<Key>,
    ringing_busy: bool,
    sounded: Option<Instant>,
}

impl Notes {
    pub fn new(sink: Box<dyn Sink>) -> Notes {
        Notes::asking(sink, app_locked)
    }

    /// As [`Notes::new`], with `locked` asked whether the window's lock is held.
    pub fn asking(sink: Box<dyn Sink>, locked: fn() -> bool) -> Notes {
        Notes { sink, locked, groups: HashMap::new(), ids: HashMap::new(), codes: HashMap::new(), ringing: None, ringing_busy: false, sounded: None }
    }

    /// Whether the window's lock is held, as this `Notes` asks it.
    pub fn locked(&self) -> bool {
        (self.locked)()
    }

    /// The conversation a note is about.
    pub fn conversation(&self, id: &str) -> Option<&Key> {
        self.ids.get(id)
    }

    /// The detected one-time code for a note, if previews were shown.
    pub fn code(&self, id: &str) -> Option<&str> {
        self.codes.get(id).map(String::as_str)
    }

    /// The parts of `Moment` this keeps: whether a sound was heard lately.
    pub fn quiet(&self, conversation: &Key, at: Instant) -> (bool, bool) {
        let here = self.groups.get(conversation).and_then(|group| group.sounded).is_some_and(|then| at.duration_since(then) < REPLACED_QUIET);
        let any = self.sounded.is_some_and(|then| at.duration_since(then) < ANY_QUIET);
        (here, any)
    }

    /// A message that notifies: posts or replaces its conversation's notification. Answers the
    /// sound to play, if any.
    pub fn message(&mut self, conversation: &Conversation, message: &Message, verdict: &Verdict, at: Instant) -> Option<String> {
        // Asked before the group is borrowed: a later ask would borrow this `Notes` twice.
        let locked = self.locked();
        let key = &conversation.key;
        let group = self.groups.entry(key.clone()).or_insert_with(|| Group { lines: VecDeque::new(), mention: false, sounded: None });
        let raw_text = crate::store::preview_text(message);
        let text = match message.importance {
            protocol::Importance::Urgent => format!("URGENT: {raw_text}"),
            protocol::Importance::Important => format!("IMPORTANT: {raw_text}"),
            protocol::Importance::Normal => raw_text,
        };
        group.lines.push_back((message.sender.name.clone(), text));
        while group.lines.len() > LINES {
            group.lines.pop_front();
        }
        group.mention |= verdict.mention;
        let newest = message.sender.name.clone();
        let several = group.lines.iter().any(|(sender, _)| *sender != newest);
        let body = group
            .lines
            .iter()
            .map(|(sender, text)| if several { format!("{sender}: {text}") } else { text.clone() })
            .collect::<Vec<_>>()
            .join("\n");
        let what = match message.importance {
            protocol::Importance::Urgent => "Urgent message",
            protocol::Importance::Important => "Important message",
            protocol::Importance::Normal if group.mention => "New mention",
            protocol::Importance::Normal => "New message",
        };
        let (title, subtitle, body) = match verdict.preview {
            Preview::Full => (newest.clone(), place(conversation), body),
            Preview::Sender => (newest.clone(), place(conversation), what.to_owned()),
            Preview::Nothing => (key.network.label().to_owned(), String::new(), what.to_owned()),
        };
        let (title, subtitle, body, can_reply) = redact_for_app_lock(title, subtitle, body, !conversation.read_only, locked);
        let id = note_id(key);
        let copy_code = if verdict.preview == Preview::Full && !locked && !message.outgoing {
            protocol::otp::extract_code(&message.text)
        } else {
            None
        };
        let note = Note {
            id: id.clone(),
            title,
            subtitle,
            body,
            kind: if can_reply { Kind::Message } else { Kind::ReadOnly },
            reply_hint: if can_reply {
                format!("Reply to {}", if conversation.kind.is_direct() { first_name(&newest) } else { &conversation.title })
            } else {
                String::new()
            },
            sound: verdict.sound.as_deref().filter(|word| system_plays(word)).and_then(sound_file),
            locked_body: if locked { "New message".to_owned() } else { what.to_owned() },
            copy_code: copy_code.clone(),
        };
        if let Err(err) = self.sink.post(&note) {
            tracing::warn!("chatd: notification not shown: {err}");
            return None;
        }
        if let Some(code) = copy_code {
            self.codes.insert(id.clone(), code);
        } else {
            self.codes.remove(&id);
        }
        self.ids.insert(id, key.clone());
        let sound = verdict.sound.clone()?;
        group.sounded = Some(at);
        self.sounded = Some(at);
        (!system_plays(&sound)).then_some(sound)
    }

    /// A reaction to one of my messages: posts `"Ines reacted 👍 to: <snippet>"` under the
    /// conversation's note id so opening the conversation withdraws it.
    pub fn reaction(
        &mut self,
        conversation: &Conversation,
        reactor: Option<&str>,
        emoji: &str,
        snippet: &str,
        verdict: &Verdict,
        at: Instant,
    ) -> Option<String> {
        let key = &conversation.key;
        let who = reactor.filter(|s| !s.trim().is_empty()).unwrap_or("Someone");
        let full_body = if snippet.is_empty() {
            format!("{who} reacted {emoji}")
        } else {
            format!("{who} reacted {emoji} to: {snippet}")
        };
        let (title, subtitle, body) = match verdict.preview {
            Preview::Full => (who.to_owned(), place(conversation), full_body),
            Preview::Sender => (who.to_owned(), place(conversation), format!("Reacted {emoji}")),
            Preview::Nothing => (key.network.label().to_owned(), String::new(), "New reaction".to_owned()),
        };
        let locked = self.locked();
        let (title, subtitle, body, _) = redact_for_app_lock(title, subtitle, body, false, locked);
        let id = note_id(key);
        let note = Note {
            id: id.clone(),
            title,
            subtitle,
            body,
            kind: Kind::Plain,
            reply_hint: String::new(),
            sound: verdict.sound.as_deref().filter(|word| system_plays(word)).and_then(sound_file),
            locked_body: "New reaction".to_owned(),
            copy_code: None,
        };
        if let Err(err) = self.sink.post(&note) {
            tracing::warn!("chatd: reaction notification not shown: {err}");
            return None;
        }
        let group = self
            .groups
            .entry(key.clone())
            .or_insert_with(|| Group { lines: VecDeque::new(), mention: false, sounded: None });
        self.ids.insert(id, key.clone());
        let sound = verdict.sound.clone()?;
        group.sounded = Some(at);
        self.sounded = Some(at);
        (!system_plays(&sound)).then_some(sound)
    }

    /// The conversation was read up to its newest message, here or on another device.
    pub fn read(&mut self, conversation: &Key) {
        if self.groups.remove(conversation).is_some() {
            let id = note_id(conversation);
            self.sink.withdraw(&id);
            self.ids.remove(&id);
            self.codes.remove(&id);
        }
    }

    pub fn has(&self, conversation: &Key) -> bool {
        self.groups.contains_key(conversation)
    }

    /// A reminder the user asked for: what the message said and where it sits, silent, with no
    /// buttons. Reading the conversation does not withdraw it; the click opens the conversation.
    /// The id is the message's, so a second reminder on it replaces this one. While the app lock
    /// is held it says "New message" and nothing else, as a message's notification does.
    pub fn reminder(&mut self, conversation: &Key, message_id: &str, title: &str, subtitle: &str, text: &str) {
        let id = reminder_id(conversation, message_id);
        let said = if text.trim().is_empty() { "Saved message".to_owned() } else { text.chars().take(120).collect() };
        let locked = self.locked();
        let (title, subtitle, body, _) = redact_for_app_lock(title.to_owned(), subtitle.to_owned(), said, false, locked);
        let note = Note {
            id: id.clone(),
            title,
            subtitle,
            body,
            kind: Kind::Plain,
            reply_hint: String::new(),
            sound: None,
            locked_body: if locked { "New message".to_owned() } else { "Reminder".to_owned() },
            copy_code: None,
        };
        if let Err(err) = self.sink.post(&note) {
            tracing::warn!("chatd: reminder not shown: {err}");
        }
        self.ids.insert(id, conversation.clone());
    }

    /// The call as it is now. A ring posts its notification; anything else withdraws it.
    /// Answers whether the ring sound should start (`Some(word)`) or stop (`Some("")`).
    /// `verdict` is [`decide_ring`]'s for the ringing conversation, and `place` and `network`
    /// name it ("#general · Northwind", "Discord").
    pub fn call(&mut self, call: Option<&Call>, verdict: Option<Verdict>, place: &str, network: &str) -> Option<String> {
        self.call_while_busy(call, verdict, place, network, false)
    }

    /// Waiting calls open the UI so leaving the active call can be confirmed there.
    fn call_while_busy(&mut self, call: Option<&Call>, verdict: Option<Verdict>, place: &str, network: &str, busy: bool) -> Option<String> {
        let ringing = call.and_then(|call| match &call.state {
            CallState::RingingIn { from } => Some((call.conversation.clone(), from.clone(), call.incoming_video)),
            _ => None,
        });
        match (ringing, self.ringing.clone()) {
            (Some((key, _, _)), Some(shown)) if key == shown && self.ringing_busy == busy => None,
            (Some((key, from, video)), _) => {
                self.stop_ring();
                let verdict = verdict?;
                self.ringing = Some(key.clone());
                self.ringing_busy = busy;
                // A ring nobody is told about still has to be heard: the card is all the
                // window shows, so chatd plays every sound the system will not.
                if !verdict.banner {
                    return verdict.sound;
                }
                let kind_label = if video { "Incoming video call" } else { "Incoming call" };
                let caller = if from.is_empty() { place.to_owned() } else { from };
                let (title, subtitle) = match verdict.preview {
                    Preview::Nothing => (network.to_owned(), String::new()),
                    _ => (caller, if place.is_empty() { format!("{network} · {kind_label}") } else { format!("{place} · {kind_label}") }),
                };
                let id = ring_id(&key);
                let note = Note {
                    id: id.clone(),
                    title,
                    subtitle,
                    body: if busy { "Open tinyclient to answer." } else { kind_label }.to_owned(),
                    kind: if busy { Kind::Plain } else { Kind::Call },
                    reply_hint: String::new(),
                    sound: verdict.sound.as_deref().filter(|word| system_plays(word)).and_then(sound_file),
                    locked_body: kind_label.to_owned(),
                    copy_code: None,
                };
                if let Err(err) = self.sink.post(&note) {
                    tracing::warn!("chatd: ring not shown: {err}");
                    // No banner means no system sound; play it here instead.
                    return verdict.sound;
                }
                self.ids.insert(id, key);
                verdict.sound.filter(|word| !system_plays(word))
            }
            (None, Some(_)) => {
                self.stop_ring();
                Some(String::new())
            }
            (None, None) => None,
        }
    }

    /// A ring the desktop cannot answer: one banner with one action, "Answer on your phone".
    /// The same ring note (`ring_id`) and slot as a call's own ring, so ending it reads the
    /// same, and the newest ring takes the slot as a call's does (`stop_ring`, then post):
    /// the note that was showing goes with it. Answers the sound to play (`Some(word)`), or
    /// that nothing is shown.
    pub fn phone_ring(&mut self, conversation: &Key, from: &str, verdict: Option<Verdict>, place: &str, network: &str) -> Option<String> {
        self.stop_ring();
        let verdict = verdict?;
        self.ringing = Some(conversation.clone());
        let caller = if from.is_empty() { place.to_owned() } else { from.to_owned() };
        let (title, subtitle) = match verdict.preview {
            Preview::Nothing => (network.to_owned(), String::new()),
            _ => (caller, if place.is_empty() { format!("{network} · Incoming call") } else { format!("{place} · Incoming call") }),
        };
        let id = ring_id(conversation);
        let note = Note {
            id: id.clone(),
            title,
            subtitle,
            body: "Incoming call".to_owned(),
            kind: Kind::CallOnPhone,
            reply_hint: String::new(),
            sound: verdict.sound.as_deref().filter(|word| system_plays(word)).and_then(sound_file),
            locked_body: "Incoming call".to_owned(),
            copy_code: None,
        };
        if let Err(err) = self.sink.post(&note) {
            tracing::warn!("chatd: ring not shown: {err}");
            // No banner means no system sound; play it here instead.
            return verdict.sound;
        }
        self.ids.insert(id, conversation.clone());
        verdict.sound.filter(|word| !system_plays(word))
    }

    /// That call is over: its note and its sound go. `Some("")` stops a playing ring.
    pub fn phone_ring_stopped(&mut self, conversation: &Key) -> Option<String> {
        if self.ringing.as_ref() != Some(conversation) {
            return None;
        }
        self.stop_ring();
        Some(String::new())
    }

    fn stop_ring(&mut self) {
        self.ringing_busy = false;
        if let Some(key) = self.ringing.take() {
            let id = ring_id(&key);
            self.sink.withdraw(&id);
            self.ids.remove(&id);
        }
    }

    /// N13: one real notification with the chosen preview and sound. Answers whether the system
    /// lists it, and why not.
    pub fn test(&mut self, values: &Values, locked: bool) -> (bool, String, Option<String>) {
        let what = "This is how messages will look and sound.";
        let (title, body) = match preview(values, locked) {
            Preview::Full => ("tinyclient".to_owned(), what.to_owned()),
            Preview::Sender => ("tinyclient".to_owned(), "New message".to_owned()),
            Preview::Nothing => ("tinyclient".to_owned(), "New message".to_owned()),
        };
        let word = values.word(GLOBAL, settings::MESSAGE_SOUND);
        let sound = (values.on(settings::SOUNDS) && word != "none").then(|| word.to_owned());
        let note = Note {
            id: "test".to_owned(),
            title,
            subtitle: String::new(),
            body,
            kind: Kind::Plain,
            reply_hint: String::new(),
            sound: sound.as_deref().filter(|word| system_plays(word)).and_then(sound_file),
            locked_body: "New message".to_owned(),
            copy_code: None,
        };
        match self.sink.post(&note) {
            Ok(()) => {
                let listed = self.sink.listed("test");
                let detail = if listed { String::new() } else { "The system took it but does not list it: check Focus or Do Not Disturb.".to_owned() };
                (listed, detail, sound.filter(|word| !system_plays(word)))
            }
            Err(err) => (false, err, None),
        }
    }

    /// A scheduled event the user marked interested in has started. Respects global notification,
    /// quiet-hours, pause, and Do Not Disturb settings. While the app lock is held it says "New
    /// message" and nothing else, as a message's notification does.
    pub fn scheduled_event(
        &mut self,
        values: &Values,
        moment: &Moment,
        space: &Key,
        space_name: &str,
        event_id: &str,
        name: &str,
        place: &str,
    ) -> Option<String> {
        if !values.on(settings::NOTIFY) || hushed(values, moment) || moment.dnd {
            return None;
        }
        let word = values.word(GLOBAL, settings::MESSAGE_SOUND);
        let sound = (values.on(settings::SOUNDS) && word != "none").then(|| word.to_owned());
        let subtitle = if space_name.is_empty() {
            "Event started".to_owned()
        } else {
            format!("{space_name} · Event started")
        };
        let body = if place.is_empty() {
            "This event is live now.".to_owned()
        } else {
            format!("Live in {place}")
        };
        let locked = self.locked();
        let (title, subtitle, body, _) = redact_for_app_lock(name.to_owned(), subtitle, body, false, locked);
        let note = Note {
            id: format!("event:{}:{}:{}", space.network.label(), space.id, event_id),
            title,
            subtitle,
            body,
            kind: Kind::Plain,
            reply_hint: String::new(),
            sound: sound.as_deref().filter(|word| system_plays(word)).and_then(sound_file),
            locked_body: if locked { "New message".to_owned() } else { "Event started".to_owned() },
            copy_code: None,
        };
        if let Err(err) = self.sink.post(&note) {
            tracing::warn!("chatd: event notification not shown: {err}");
            return sound;
        }
        sound.filter(|word| !system_plays(word))
    }
}

/// The bundled file for a sound word, for systems that play it themselves.
fn sound_file(word: &str) -> Option<String> {
    let stem = match word {
        "pebble" | "drop" | "tap" | "chime" | "glass" => word.to_owned(),
        "soft_ring" => "soft-ring".to_owned(),
        "classic_ring" => "classic-ring".to_owned(),
        _ => return None,
    };
    Some(format!("tinyclient-{stem}"))
}

/// Whether the notification itself makes this sound. False means chatd must: a custom file,
/// a sound added after the bundled seven, or a platform whose notifications are silent.
fn system_plays(word: &str) -> bool {
    notifier::SYSTEM_PLAYS_SOUND && sound_file(word).is_some()
}

/// Minutes after local midnight at `unix`.
pub fn local_minute(unix: i64) -> u32 {
    // SAFETY: the platform's localtime fills the struct handed to it.
    unsafe {
        let mut local: libc::tm = std::mem::zeroed();
        let unix = unix as libc::time_t;
        #[cfg(unix)]
        libc::localtime_r(&unix, &mut local);
        #[cfg(windows)]
        if libc::localtime_s(&mut local, &unix) != 0 {
            return 0;
        }
        (local.tm_hour.clamp(0, 23) * 60 + local.tm_min.clamp(0, 59)) as u32
    }
}

/// What the hub tells the notification thread.
pub enum Event {
    /// A new live message from someone else, stored.
    Message {
        conversation: Key,
        message: Box<Message>,
    },
    /// Someone else reacted to one of my messages.
    Reaction {
        conversation: Key,
        emoji: String,
        reactor: Option<String>,
        snippet: String,
        outgoing_target: bool,
    },
    /// A conversation's row changed: it may have been read.
    Row(Key),
    Call(Option<Call>),
    /// A ring answered on the phone (a Signal call): one banner, one action, no call on this
    /// machine. `from` is the caller's name as shown.
    PhoneRing { conversation: Key, from: String },
    /// That ring is over.
    PhoneRingStopped(Key),
    Activated(Activation),
    Test(Sender<(bool, String)>),
    /// S11: a sound, played once whatever S1 says. "none" stops any current preview.
    Play(String),
    /// Tactile call lifecycle feedback (e.g., accept / decline), played when sounds are on.
    CallFeedback(&'static str),
    /// A reminder was set or taken back: the next one due is at another time, and one may be
    /// due already.
    Remind,
    /// A Space's scheduled event the user is interested in just went live.
    ScheduledEvent {
        space: Key,
        space_name: String,
        event_id: String,
        name: String,
        place: String,
    },
}

/// Who the notification thread is, to the hub.
pub type Line = Mutex<Sender<Event>>;

/// The ID Windows shows notifications under. Debug builds use their own, so running one never
/// changes how an installed tinyclient's notifications look.
pub fn app() -> notifier::App {
    let release = !cfg!(debug_assertions);
    let id = if release { "dev.tinyclient.app" } else { "dev.tinyclient.app.debug" };
    let name = if release { "tinyclient" } else { "tinyclient (dev)" };
    let exe = std::env::current_exe().ok();
    let icon = exe.as_ref().and_then(|exe| exe.parent()).map(|dir| dir.join("tinyclient.ico")).filter(|icon| icon.is_file()).or_else(|| {
        // Under cargo the icon is in the repository, three levels over `target/<profile>`.
        exe.as_ref()?.ancestors().nth(3).map(|root| root.join("packaging/windows/tinyclient.ico")).filter(|icon| icon.is_file())
    });
    notifier::App { id: id.to_owned(), name: name.to_owned(), icon }
}

/// `TINYCLIENT_NOTIFY=on` turns notifications on in a scratch directory (`TINYCLIENT_DIR`),
/// where they are otherwise off: the tests run real chatds there and must post and play nothing.
pub const NOTIFY_ENV: &str = "TINYCLIENT_NOTIFY";

/// Whether this chatd posts notifications at all.
pub fn enabled() -> bool {
    crate::session::enabled() || std::env::var(NOTIFY_ENV).is_ok_and(|on| on == "on")
}

/// Why the test notification could not be sent when [`enabled`] is false.
pub const DISABLED: &str =
    "Notifications are off for a scratch directory. TINYCLIENT_NOTIFY=on turns them on.";

/// Starts the notification thread; the hub sends it [`Event`]s from then on.
pub fn start(hub: Arc<Hub>, chat: Weak<Chat>) {
    if !enabled() {
        return;
    }
    let (tell, told) = channel::<Event>();
    let app = app();
    // A build that was never installed makes its ID known; an installed one is the installer's.
    if let Err(err) = app.register(cfg!(debug_assertions)) {
        tracing::warn!("chatd: {err}");
    }
    let back = Mutex::new(tell.clone());
    let activated: notifier::Tell = Arc::new(move |done| {
        let _ = lock(&back).send(Event::Activated(done));
    });
    hub.set_notifier(tell);
    let spawned = std::thread::Builder::new().name("notify".into()).spawn(move || {
        let sink = notifier::system(&app, activated);
        run(&hub, &chat, Notes::new(sink), &told);
    });
    if let Err(err) = spawned {
        tracing::warn!("chatd: notifications: {err}");
    }
}

/// The account's own status is Do Not Disturb.
fn dnd(hub: &Hub, conversation: &Key) -> bool {
    let me = hub.store().accounts().ok().and_then(|rows| rows.into_iter().find(|row| row.key == conversation.account()).map(|row| row.me));
    me.filter(|me| !me.is_empty()).is_some_and(|me| hub.presence(&Key::new(&conversation.account(), &me)) == protocol::Presence::Dnd)
}

/// What is true now. Do Not Disturb is left out: it reads every account, so it is asked only of a
/// message that would otherwise notify.
fn moment(hub: &Hub, conversation: &Key, notes: &Notes, values: &Values, at: Instant) -> Moment {
    let now = now();
    let (sounded_here, sounded_any) = notes.quiet(conversation, at);
    let call = hub.calls.describe().0;
    let in_call = call
        .as_ref()
        .is_some_and(|call| matches!(call.state, CallState::Joined | CallState::Connecting | CallState::Reconnecting));
    let sharing = call.as_ref().is_some_and(|call| {
        call.state == CallState::Joined
            && call
                .video
                .iter()
                .any(|v| v.direction == protocol::Direction::Encode && v.content == protocol::Content::Share)
    });
    let obs_running = values.on(settings::STREAMER_DETECT_OBS) && protocol::streamer::obs_running();
    Moment {
        now,
        minute: local_minute(now),
        dnd: false,
        in_call,
        sharing,
        obs_running,
        watching: (*hub.watching()).clone(),
        locked: notifier::screen_locked(),
        os_quiet: !notifier::SYSTEM_PLAYS_SOUND && notifier::system_quiet(),
        sounded_here,
        sounded_any,
        network_level: hub.network_level(conversation),
    }
}

/// One sound through mediad. A ring is kept so it can be stopped.
fn play(word: &str, volume: u32, repeat: Option<u64>, limit: u64) -> Option<MediaChild> {
    if volume == 0 {
        return None;
    }
    let mediad = crate::media::mediad_path().ok()?;
    let mut command = Command::new(mediad);
    command.arg("--sound").arg(word).arg(volume.min(100).to_string()).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    if let Some(gap) = repeat {
        command.arg("--repeat").arg(gap.to_string()).arg("--for").arg(limit.to_string());
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW: no console flashes up for it.
        command.creation_flags(0x0800_0000);
    }
    // In process (phones) there is no stdio to discard: its pipes are dropped at once, and a
    // sound says nothing on them.
    if protocol::media_host::in_process() {
        return protocol::media_host::spawn(&mut command).map(|spawned| spawned.child).map_err(|err| tracing::warn!("chatd: sound: {err}")).ok();
    }
    command.spawn().map(MediaChild::from).map_err(|err| tracing::warn!("chatd: sound: {err}")).ok()
}

/// How long an incoming ring sounds before it gives up by itself: past the network's own
/// 60 s no-answer deadline, so the two never disagree.
const RING_FOR: u64 = 65;
/// The silence between one custom ring and the next.
const RING_GAP: u64 = 1_500;
/// A ring back runs under the same deadline, with a longer breath between custom rings.
const RINGBACK_FOR: u64 = 62;
const RINGBACK_GAP: u64 = 2_000;

/// Built-in ring sounds are complete bar-aligned phrases that carry their own natural decay
/// and breathing room before the loop boundary, so they repeat seamlessly with zero extra gap.
/// Custom user files keep the explicit `custom_gap`.
fn repeat_gap(word: &str, custom_gap: u64) -> u64 {
    match word {
        "soft_ring" | "classic_ring" | "ripple" | "ringback" => 0,
        _ => custom_gap,
    }
}

/// The word a ring back plays, if it should play at all (S14, S1 and S4).
/// Uses the dedicated outgoing calling sound (`ringback`) unless the user chose a custom file
/// or turned rings off.
fn ringback_word(values: &Values) -> Option<String> {
    let word = values.word(GLOBAL, settings::RING_SOUND);
    if !values.on(settings::SOUNDS) || !values.ringback() || word == "none" {
        return None;
    }
    if word.starts_with("custom:") {
        Some(word.to_owned())
    } else {
        Some("ringback".to_owned())
    }
}

fn stop(child: &mut Option<MediaChild>) {
    if let Some(mut child) = child.take() {
        let _ = child.kill();
        let _ = child.wait();
    }
}

/// S11 has its own player. Stop it before starting another sample and leave real alerts alone.
fn replace_preview(preview: &mut Option<MediaChild>, word: &str, start: impl FnOnce() -> Option<MediaChild>) {
    stop(preview);
    if word != "none" {
        *preview = start();
    }
}

/// Stops the ring back, if one is playing.
fn stop_back(back: &mut Option<(String, MediaChild)>) {
    if let Some((_, mut child)) = back.take() {
        let _ = child.kill();
        let _ = child.wait();
    }
}

fn run(hub: &Arc<Hub>, chat: &Weak<Chat>, mut notes: Notes, told: &Receiver<Event>) {
    let mut ring: Option<MediaChild> = None;
    // The word a running ring back plays, so a change to S4 replaces it rather than layering
    // a second tone over the first.
    let mut back: Option<(String, MediaChild)> = None;
    let mut was_ringing_out = false;
    let mut playing: Vec<MediaChild> = Vec::new();
    let mut preview: Option<MediaChild> = None;
    loop {
        let event = match reminder_wait(hub) {
            Some(wait) => match told.recv_timeout(wait) {
                Ok(event) => event,
                // Reminders are looked at, not answered; the wait says when.
                Err(RecvTimeoutError::Timeout) => Event::Remind,
                Err(RecvTimeoutError::Disconnected) => break,
            },
            None => match told.recv() {
                Ok(event) => event,
                Err(_) => break,
            },
        };
        playing.retain_mut(|child| matches!(child.try_wait(), Ok(None)));
        if preview.as_mut().is_some_and(|child| !matches!(child.try_wait(), Ok(None))) {
            preview = None;
        }
        // Rows change many times a second; most need no settings at all.
        let busy = match &event {
            Event::Row(conversation) => !notes.has(conversation),
            _ => false,
        };
        if busy {
            continue;
        }
        let values = hub.settings().clone();
        let volume = values.number(settings::ALERT_VOLUME);
        match event {
            Event::Message {
                conversation,
                message,
            } => {
                let Ok(Some(row)) = hub.store().conversation(&conversation) else {
                    continue;
                };
                // Never notify for messages from a blocked person (channels or directs, including mentions).
                let sender_id = if !message.sender.id.is_empty() {
                    Some(message.sender.id.as_str())
                } else {
                    row.peer.as_deref()
                };
                if let Some(id) = sender_id {
                    let person_key = Key::new(&conversation.account(), id);
                    if hub.store().person(&person_key).ok().flatten().is_some_and(|p| p.relation == protocol::Relation::Blocked) {
                        continue;
                    }
                }
                let at = Instant::now();
                let mut moment = moment(hub, &conversation, &notes, &values, at);
                if decide(&values, &row, &message, &moment).is_none() {
                    continue;
                }
                moment.dnd = dnd(hub, &conversation);
                let Some(verdict) = decide(&values, &row, &message, &moment) else {
                    continue;
                };
                if let Some(word) = notes.message(&row, &message, &verdict, at) {
                    playing.extend(play(&word, volume, None, 0));
                }
            }
            Event::Reaction {
                conversation,
                emoji,
                reactor,
                snippet,
                outgoing_target,
            } => {
                let Ok(Some(row)) = hub.store().conversation(&conversation) else {
                    continue;
                };
                let at = Instant::now();
                let mut moment = moment(hub, &conversation, &notes, &values, at);
                if decide_reaction(&values, &row, outgoing_target, &moment).is_none() {
                    continue;
                }
                moment.dnd = dnd(hub, &conversation);
                let Some(verdict) = decide_reaction(&values, &row, outgoing_target, &moment) else {
                    continue;
                };
                if let Some(word) = notes.reaction(&row, reactor.as_deref(), &emoji, &snippet, &verdict, at) {
                    playing.extend(play(&word, volume, None, 0));
                }
            }
            Event::Row(conversation) => {
                if !notes.has(&conversation) {
                    continue;
                }
                let read = hub
                    .store()
                    .conversation(&conversation)
                    .ok()
                    .flatten()
                    .is_none_or(|row| row.unread == 0 && row.mentions == 0);
                if read {
                    notes.read(&conversation);
                }
            }
            Event::Call(call) => {
                // A call that is up must not withdraw a ring that is waiting beside it. The
                // banner is that ring, or the call itself when the call is the ring.
                let aside = hub.calls.aside();
                let waiting = call.is_some() && aside.as_ref().is_some_and(|ring| matches!(ring.state, CallState::RingingIn { .. }));
                let banner = aside
                    .filter(|ring| matches!(ring.state, CallState::RingingIn { .. }))
                    .or_else(|| {
                        call.clone()
                            .filter(|call| matches!(call.state, CallState::RingingIn { .. }))
                    });
                let ringing = banner.as_ref().map(|call| call.conversation.clone());
                let (verdict, place) = match &ringing {
                    Some(key) => {
                        let row = hub.store().conversation(key).ok().flatten();
                        let blocked_peer = row
                            .as_ref()
                            .and_then(|row| row.peer.as_deref())
                            .is_some_and(|peer| {
                                let person_key = Key::new(&key.account(), peer);
                                hub.store()
                                    .person(&person_key)
                                    .ok()
                                    .flatten()
                                    .is_some_and(|p| p.relation == protocol::Relation::Blocked)
                            });
                        let direct = row.as_ref().is_some_and(|row| row.kind.is_direct());
                        let place = row
                            .filter(|row| row.kind != ConversationKind::Direct)
                            .map(|row| place(&row))
                            .unwrap_or_default();
                        let moment = Moment {
                            dnd: dnd(hub, key),
                            ..moment(hub, key, &notes, &values, Instant::now())
                        };
                        let verdict = if blocked_peer {
                            None
                        } else {
                            decide_ring_in(&values, key, &moment, direct)
                        };
                        (verdict, place)
                    }
                    None => (None, String::new()),
                };
                // A ring back is mine, not a notification: it plays while I am calling
                // someone, on every network, and stops the instant they answer or I cancel.
                let calling = call
                    .as_ref()
                    .is_some_and(|call| call.state == CallState::RingingOut);
                let outgoing_ended_unanswered = was_ringing_out
                    && !calling
                    && call.as_ref().is_none_or(|c| matches!(c.state, CallState::Failed { .. }));
                was_ringing_out = calling;
                match (calling, ringback_word(&values)) {
                    (true, Some(word)) => {
                        let already = back.as_ref().is_some_and(|(playing, _)| *playing == word);
                        if !already {
                            stop_back(&mut back);
                            if let Some(child) =
                                play(&word, volume, Some(repeat_gap(&word, RINGBACK_GAP)), RINGBACK_FOR)
                            {
                                tracing::info!("chatd: ringing back with {word}");
                                back = Some((word, child));
                            }
                        }
                    }
                    _ => stop_back(&mut back),
                }
                if outgoing_ended_unanswered && values.on(settings::SOUNDS) {
                    playing.extend(play("call_decline", volume, None, 0));
                }
                let network = ringing.as_ref().map_or("", |key| key.network.label());
                match notes
                    .call_while_busy(banner.as_ref(), verdict, &place, network, waiting)
                    .as_deref()
                {
                    Some("") => stop(&mut ring),
                    Some(word) => {
                        stop(&mut ring);
                        ring = play(word, volume, Some(repeat_gap(word, RING_GAP)), RING_FOR);
                        if ring.is_some() {
                            tracing::info!("chatd: ringing with {word}");
                        }
                    }
                    None => {}
                }
            }
            Event::PhoneRing { conversation, from } => {
                let row = hub.store().conversation(&conversation).ok().flatten();
                let direct = row.as_ref().is_some_and(|row| row.kind.is_direct());
                let place = row
                    .filter(|row| row.kind != ConversationKind::Direct)
                    .map(|row| place(&row))
                    .unwrap_or_default();
                let moment = Moment {
                    dnd: dnd(hub, &conversation),
                    ..moment(hub, &conversation, &notes, &values, Instant::now())
                };
                let verdict = decide_ring_in(&values, &conversation, &moment, direct);
                let network = conversation.network.label();
                if let Some(word) = notes.phone_ring(&conversation, &from, verdict, &place, network) {
                    stop(&mut ring);
                    ring = play(&word, volume, Some(repeat_gap(&word, RING_GAP)), RING_FOR);
                    if ring.is_some() {
                        tracing::info!("chatd: ringing with {word}");
                    }
                }
            }
            Event::PhoneRingStopped(conversation) => {
                if notes.phone_ring_stopped(&conversation).as_deref() == Some("") {
                    stop(&mut ring);
                }
            }
            Event::Activated(done) => act(hub, chat, &notes, done),
            Event::Test(answer) => {
                let (posted, detail, sound) = notes.test(&values, notifier::screen_locked());
                if let Some(word) = sound {
                    playing.extend(play(&word, volume, None, 0));
                }
                let _ = answer.send((posted, detail));
            }
            Event::Play(word) => replace_preview(&mut preview, &word, || play(&word, volume, None, 0)),
            Event::CallFeedback(word) => {
                if values.on(settings::SOUNDS) {
                    playing.extend(play(word, volume, None, 0));
                }
            }
            Event::Remind => due(hub, &mut notes, &values),
            Event::ScheduledEvent {
                space,
                space_name,
                event_id,
                name,
                place,
            } => {
                let mut m = moment(hub, &space, &notes, &values, Instant::now());
                m.dnd = dnd(hub, &space);
                if let Some(word) = notes.scheduled_event(&values, &m, &space, &space_name, &event_id, &name, &place) {
                    playing.extend(play(&word, volume, None, 0));
                }
            }
        }
    }
    stop(&mut preview);
}

/// How long the notification thread sleeps before a reminder needs it: until the earliest one
/// waiting is due, or [`HUSH_POLL`] once one is due and held back by a pause or quiet hours.
/// `None`: no reminder waits, and the thread sleeps for events alone.
fn reminder_wait(hub: &Hub) -> Option<Duration> {
    let next = hub.store().next_reminder_due().ok().flatten()?;
    let ahead = u64::try_from(next - now()).unwrap_or(0);
    Some(if ahead == 0 { HUSH_POLL } else { Duration::from_secs(ahead.min(REMINDER_WAIT_CAP_SECS)) })
}

/// A due reminder under a hush is checked again about once a minute, until the hush lifts.
const HUSH_POLL: Duration = Duration::from_secs(60);
/// The longest single wait. An event wakes the thread sooner, and this keeps the wait inside
/// what `recv_timeout` accepts on every platform.
const REMINDER_WAIT_CAP_SECS: u64 = 3_600;

/// Posts the reminders whose time came and takes them out of the store, so a restart does not
/// post them again. A pause or quiet hours holds one back (N7, N8): it stays stored, and the
/// wait above wakes for it again. A message the cache let go of is still reminded about.
fn due(hub: &Arc<Hub>, notes: &mut Notes, values: &Values) {
    let Ok(waiting) = hub.store().due_reminders(now()) else {
        return;
    };
    for (conversation, message_id, text) in waiting {
        let moment = moment(hub, &conversation, notes, values, Instant::now());
        // A pause, quiet hours, or Streamer mode holds the reminder: it stays stored.
        if hushed(values, &moment) || streamer_silenced(values, &moment) {
            return;
        }
        let (title, subtitle) = match hub.store().conversation(&conversation) {
            Ok(Some(row)) => (row.title.clone(), place(&row)),
            _ => (String::new(), String::new()),
        };
        notes.reminder(&conversation, &message_id, &title, &subtitle, &text);
        if let Err(err) = hub.store().remind(&conversation, &message_id, None) {
            tracing::warn!("chatd: reminder could not be taken out of the store: {err}");
        }
    }
}

/// Brings the window forward on `conversation`: tells a shell that is up, or starts one.
fn open(hub: &Hub, conversation: &Key) {
    notifier::allow_foreground();
    hub.changed(protocol::Change::Open { conversation: conversation.clone() });
    if hub.shell_asked().elapsed() < SHELL_ALIVE {
        return;
    }
    let Ok(exe) = std::env::current_exe() else { return };
    let shell = exe.with_file_name(format!("tinyclient{}", std::env::consts::EXE_SUFFIX));
    let Ok(key) = serde_json::to_string(conversation) else { return };
    if let Err(err) = Command::new(&shell).arg(format!("--open={key}")).spawn() {
        tracing::warn!("chatd: could not start {}: {err}", shell.display());
    }
}

/// Carries out what the user did with a notification, as the window would ask it.
fn act(hub: &Hub, chat: &Weak<Chat>, notes: &Notes, done: Activation) {
    let Some(chat) = chat.upgrade() else { return };
    let id = match &done {
        Activation::Open(id)
        | Activation::MarkRead(id)
        | Activation::CopyCode(id)
        | Activation::Accept(id)
        | Activation::Decline(id) => id,
        Activation::Reply { id, .. } => id,
    };
    // The test notification is about nothing.
    let Some(conversation) = notes.conversation(id).cloned() else { return };
    let read = |chat: &Chat| {
        let newest = chat.handle(Request::Messages { conversation: conversation.clone(), page: protocol::Page::Newest, limit: 1 });
        if let Response::Messages { messages, .. } = newest {
            if let Some(last) = messages.iter().rev().find(|message| message.state == protocol::SendState::Sent) {
                let _ = chat.handle(Request::MarkRead { conversation: conversation.clone(), message_id: last.id.clone() });
            }
        }
    };
    match done {
        Activation::Open(_) => open(hub, &conversation),
        Activation::MarkRead(_) => read(&chat),
        Activation::CopyCode(id) => {
            if notes.locked() {
                return;
            }
            if let Some(code) = notes.code(&id) {
                if let Err(err) = notifier::copy_text(code) {
                    tracing::warn!("chatd: could not copy code from notification: {err}");
                }
            }
        }
        Activation::Reply { text, .. } => {
            if notes.locked() {
                tracing::warn!("chatd: reply from a notification not sent: tinyclient is locked");
                return;
            }
            if let Response::Conversation { conversation: row } = chat.handle(Request::Conversation { conversation: conversation.clone() }) {
                if row.read_only {
                    tracing::warn!("chatd: reply from a notification not sent: you can read {} but not post in it", row.title);
                    open(hub, &conversation);
                    return;
                }
            }
            let client_id = format!("notify-{}-{}", now(), std::process::id());
            let sent = chat.handle(Request::Send { conversation: conversation.clone(), client_id, text, reply_to: None, with: Default::default() });
            if let Response::Error { detail, .. } = sent {
                tracing::warn!("chatd: reply from a notification not sent: {detail}");
                open(hub, &conversation);
            } else {
                read(&chat);
            }
        }
        Activation::Accept(_) => {
            // An older banner can be clicked after another call started. Leave that call
            // alone and open the waiting-call UI, whose answer action asks for confirmation.
            let waiting = hub.calls.aside().is_some_and(|ring| matches!(ring.state, CallState::RingingIn { .. }));
            if !(waiting && hub.calls.describe().0.is_some()) {
                let _ = chat.handle(Request::CallAccept);
            }
            open(hub, &conversation);
        }
        Activation::Decline(_) => {
            let _ = chat.handle(Request::CallDecline);
        }
    }
}

/// The lab's message-remind driver. A reminder set through the protocol is refused in the past,
/// answers on the wire, survives a restart, posts one silent notification when it is due, is
/// taken out of the store so no restart posts it twice, and can be cancelled.
pub fn prove_message_remind() -> Result<(), String> {
    use notifier::Fake;
    let path = std::env::temp_dir().join(format!("tc-prove-message-remind-{}-chat.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let mut store = crate::store::Store::open(&path).map_err(|err| err.to_string())?;
    let account = protocol::AccountKey { network: Network::Slack, account: "T1".into() };
    let row = crate::store::ConversationRow::new("later", ConversationKind::Channel, "#later");
    store.upsert_conversation(&account, &row).map_err(|err| err.to_string())?;
    let conversation = Key::new(&account, "later");
    let message: Message = serde_json::from_value(serde_json::json!({
        "id": "m1", "sender": { "id": "u1", "name": "Mara" }, "sent": now(), "text": "read the document"
    }))
    .map_err(|err| err.to_string())?;
    store.ingest(&conversation, &message, false).map_err(|err| err.to_string())?;
    // Quiet hours off: this driver runs whenever the lab does, and the hold-under-a-hush rule
    // has its own test.
    store.set_setting("", settings::QUIET_HOURS, Some("off")).map_err(|err| err.to_string())?;
    let chat = Arc::new(Chat::new(store));
    // The account is signed in as far as the server is concerned, whoever runs this.
    chat.hub.set_link(&account, protocol::Link::Connected, "");
    let set = |at: Option<i64>| chat.handle(Request::Remind { conversation: conversation.clone(), message_id: "m1".into(), remind_at: at });
    if matches!(set(Some(now() - 1)), Response::Ok) {
        return Err("a time already past was taken".into());
    }
    if set(Some(now() + 2)) != Response::Ok {
        return Err("a reminder ahead of now was refused".into());
    }
    let Response::Reminders { reminders, .. } = chat.handle(Request::Reminders { conversation: conversation.clone() }) else {
        return Err("reminders were not answered".into());
    };
    if reminders.len() != 1 || reminders[0].due <= now() {
        return Err("the wire did not answer the one reminder waiting".into());
    }

    // The restart: the reminder is in the file, not in the process.
    drop(chat);
    let chat = Arc::new(Chat::new(crate::store::Store::open(&path).map_err(|err| err.to_string())?));
    chat.hub.set_link(&account, protocol::Link::Connected, "");
    if chat.hub.store().reminders(&conversation).map_err(|err| err.to_string())?.len() != 1 {
        return Err("a reminder did not survive the restart".into());
    }

    // When it is due the notification thread posts one silent note and takes the row out.
    let set = |at: Option<i64>| chat.handle(Request::Remind { conversation: conversation.clone(), message_id: "m1".into(), remind_at: at });
    let fake = Fake::default();
    let mut notes = Notes::new(Box::new(fake.clone()));
    let values = chat.hub.settings().clone();
    due(&chat.hub, &mut notes, &values);
    {
        let log = fake.log();
        let posted = log.posted.as_slice();
        if posted.len() != 1 || posted[0].id != reminder_id(&conversation, "m1") {
            return Err("the due reminder did not post as itself".into());
        }
        if posted[0].kind != Kind::Plain || posted[0].sound.is_some() {
            return Err("a reminder posted loud or with buttons".into());
        }
        if posted[0].body != "read the document" || posted[0].subtitle != "#later" {
            return Err("a reminder did not say what it is about".into());
        }
    }
    if !chat.hub.store().reminders(&conversation).map_err(|err| err.to_string())?.is_empty() {
        return Err("a fired reminder stayed stored".into());
    }
    drop(chat);
    let store = crate::store::Store::open(&path).map_err(|err| err.to_string())?;
    if !store.due_reminders(now()).map_err(|err| err.to_string())?.is_empty() {
        return Err("a fired reminder came back with the restart".into());
    }

    // Taking it back is answered and empties the conversation again.
    let chat = Arc::new(Chat::new(store));
    chat.hub.set_link(&account, protocol::Link::Connected, "");
    let set = |at: Option<i64>| chat.handle(Request::Remind { conversation: conversation.clone(), message_id: "m1".into(), remind_at: at });
    if set(Some(now() + 60)) != Response::Ok || set(None) != Response::Ok {
        return Err("cancelling a reminder was refused".into());
    }
    if !chat.hub.store().reminders(&conversation).map_err(|err| err.to_string())?.is_empty() {
        return Err("a cancelled reminder stayed stored".into());
    }
    drop(chat);
    let _ = std::fs::remove_file(&path);
    Ok(())
}

#[cfg(test)]
mod tests;
