//! Android Messages: Google Messages on the phone, with this computer paired to it the way
//! messages.google.com is. The phone stays the account and has to be online; texts (SMS and RCS)
//! go through it. Photos are shown. A video is a video, and a voice note carries its
//! waveform. Other files are named and can be opened. Reactions can be read and sent.
//! Calls stay on the phone. When the phone does not answer, texts wait and the account
//! says so. They go when it answers, unless the user cancelled them. Older messages are
//! read after connecting, one page at a time, so a search of this computer covers the chat and
//! not only the page on screen.

mod bugle;
mod fake;
mod media;
pub mod signin;

use super::{
    keep_connected, serve_commands, Command, Context, ConversationAbout, Failure, Members, Refusal,
    SharedPage, Signed,
};
use crate::blobs;
use crate::blobs::upload;
use crate::session;
use crate::store::{ConversationRow, Filing, PersonRow};
use bugle::Chat;
use protocol::{
    Attachment, CallOffer, Capabilities, Change, ConversationKind, GroupTransport, MediaFile, MediaKind, Message, MessageKind,
    Reaction, ReactionSet, RelateAction, Relation, ReplyTo, SendState, SharedKind, Special,
};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};

/// Others are shown as typing for this long after the phone says they started.
const TYPING_SHOWN: i64 = 15;
/// Most participants whose pictures are asked of the phone in one request.
const PICTURES: usize = 25;
/// A text waits this long for the phone, then it is left unsent.
const HOLD_FOR: i64 = 15 * 60;
/// The account banner while the relay is up and the phone is not answering.
pub const CANT_REACH: &str = "Can't reach your phone";
/// Under a text held until the phone answers. The row stays, so it can be cancelled.
pub const WAITING: &str = "Waiting for your phone";
/// After [`HOLD_FOR`], the text is not sent.
pub const GAVE_UP: &str = "Not sent. Your phone did not answer in time.";
/// Between extra pages of the inbox or of one chat. The command thread already waits this long
/// after a conversation is first opened.
const PACE: std::time::Duration = std::time::Duration::from_millis(200);
/// Most other people one new group names. Google's Messages help community says an RCS
/// conversation holds 100 in all, and an MMS group fewer, by carrier. The phone refuses past its
/// own limit, in its own words; this only keeps one request bounded.
const GROUP_MAX: u32 = 99;

/// True when a request ended because the phone did not answer, not because it refused.
pub fn phone_quiet(why: &str) -> bool {
    why == bugle::PHONE_QUIET
}

/// A held text is still sent at `now` when the phone answers. After fifteen minutes it is not.
pub fn held_text_waits(since: i64, now: i64) -> bool {
    now.saturating_sub(since) < HOLD_FOR
}

fn scripted() -> bool {
    !session::enabled() && std::env::var_os("TINYCLIENT_MESSAGES_FAKE").is_some()
}

pub fn supported() -> bool {
    true
}

#[derive(Clone, Serialize, Deserialize)]
struct Saved {
    #[serde(default)]
    cookies: HashMap<String, String>,
    #[serde(default)]
    session_id: String,
    #[serde(default)]
    dest_reg_id: String,
    #[serde(default)]
    pairing_id: String,
    #[serde(default)]
    dest_phone_id: u64,
    account: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    aes: String,
    #[serde(default)]
    hmac: String,
    #[serde(default)]
    token: String,
    #[serde(default)]
    ttl: i64,
    #[serde(default)]
    mobile_user: i64,
    #[serde(default)]
    mobile: String,
    #[serde(default)]
    browser_user: i64,
    #[serde(default)]
    browser: String,
    #[serde(default)]
    key: String,
}

pub enum Event {
    Ready,
    Chats(Vec<Chat>),
    Settings(Vec<bugle::SimCard>),
    Message(bugle::Note),
    Typing {
        conversation: String,
        by: String,
        name: String,
        started: bool,
    },
    Closed(String),
    Ended(String),
    /// The scripted phone answers again. The live relay has no separate notice for this:
    /// a message, a chat list, or a later request that succeeds is what says the phone is back.
    PhoneBack,
}

trait Drive: Send + Sync {
    fn events(&self) -> Option<std::sync::mpsc::Receiver<Event>>;
    fn me(&self) -> (String, String);
    fn activate(&self) -> Result<(), String>;
    fn refresh(&self) -> Result<(), String>;
    fn refresh_lists(&self) -> Result<(), String>;
    /// `before` is the last message already shown, and its time in milliseconds. `None` is the
    /// newest page. Bugle has no forward cursor: older pages are the only ones it can ask for.
    fn history(&self, conversation: &str, before: Option<(&str, i64)>) -> Result<Vec<bugle::Note>, String>;
    /// The next inbox page. Empty when the phone has no more chats.
    fn older_chats(&self) -> Result<Vec<Chat>, String>;
    /// True when the last inbox page was full and named a later one.
    fn inbox_continues(&self) -> bool;
    fn send(
        &self,
        conversation: &str,
        text: &str,
        reply: Option<&str>,
        sim: Option<&str>,
        noted: &mut dyn FnMut(&str),
    ) -> Result<String, String>;
    fn upload_media(&self, packed: &[u8], mime: &str) -> Result<String, String>;
    fn send_media(
        &self,
        conversation: &str,
        caption: &str,
        parts: &[bugle::MediaPart<'_>],
        reply: Option<&str>,
        sim: Option<&str>,
        noted: &mut dyn FnMut(&str),
    ) -> Result<String, String>;
    /// Asks the phone to send again a copy it already has.
    fn resend(&self, message: &str) -> Result<(), String>;
    fn react(&self, message: &str, emoji: &str, on: bool) -> Result<(), String>;
    fn fetch(
        &self,
        media_id: &str,
        key: &[u8],
        message: &str,
        action: &str,
    ) -> Result<Vec<u8>, String>;
    /// The pictures the phone keeps for these participants, as (participant, bytes).
    fn thumbnails(&self, participants: &[String]) -> Result<Vec<(String, Vec<u8>)>, String>;
    /// The phone's address book contacts.
    fn contacts(&self) -> Result<Vec<bugle::ContactEntry>, String>;
    /// Gets or creates a 1:1 or group conversation by phone number(s).
    fn get_or_create_conversation(
        &self,
        numbers: &[String],
        group_name: Option<&str>,
    ) -> Result<Chat, String>;
    fn mark_read(&self, conversation: &str, message: &str) -> Result<(), String>;
    fn typing(&self, conversation: &str) -> Result<(), String>;
    fn delete_message(&self, message: &str) -> Result<(), String>;
    fn star_message(&self, conversation: &str, message: &str, starred: bool) -> Result<(), String>;
    fn delete_conversation(&self, conversation: &str) -> Result<(), String>;
    fn unpair(&self) -> Result<(), String>;
    fn block(&self, conversation: &str) -> Result<(), String>;
    fn close(&self);
}

struct LiveDrive {
    inner: bugle::Session,
}

impl Drive for LiveDrive {
    fn events(&self) -> Option<std::sync::mpsc::Receiver<Event>> {
        self.inner.events()
    }
    fn me(&self) -> (String, String) {
        self.inner.me()
    }
    fn activate(&self) -> Result<(), String> {
        self.inner.activate()
    }
    fn refresh(&self) -> Result<(), String> {
        self.inner.refresh()
    }
    fn refresh_lists(&self) -> Result<(), String> {
        self.inner.refresh_lists()
    }
    fn history(&self, conversation: &str, before: Option<(&str, i64)>) -> Result<Vec<bugle::Note>, String> {
        let cursor = before.map(|(id, millis)| bugle::Cursor { id: id.to_owned(), millis });
        self.inner.history(conversation, cursor.as_ref())
    }
    fn older_chats(&self) -> Result<Vec<Chat>, String> {
        self.inner.older_chats()
    }
    fn inbox_continues(&self) -> bool {
        self.inner.inbox_continues()
    }
    fn send(
        &self,
        conversation: &str,
        text: &str,
        reply: Option<&str>,
        sim: Option<&str>,
        noted: &mut dyn FnMut(&str),
    ) -> Result<String, String> {
        self.inner.send(conversation, text, reply, sim, noted)
    }
    fn upload_media(&self, packed: &[u8], mime: &str) -> Result<String, String> {
        self.inner.upload_bytes(packed, mime)
    }
    fn send_media(
        &self,
        conversation: &str,
        caption: &str,
        parts: &[bugle::MediaPart<'_>],
        reply: Option<&str>,
        sim: Option<&str>,
        noted: &mut dyn FnMut(&str),
    ) -> Result<String, String> {
        self.inner.send_media(conversation, caption, parts, reply, sim, noted)
    }
    fn resend(&self, message: &str) -> Result<(), String> {
        self.inner.resend(message)
    }
    fn react(&self, message: &str, emoji: &str, on: bool) -> Result<(), String> {
        self.inner.react(message, emoji, on)
    }
    fn fetch(
        &self,
        media_id: &str,
        key: &[u8],
        message: &str,
        action: &str,
    ) -> Result<Vec<u8>, String> {
        self.inner.fetch(media_id, key, message, action)
    }
    fn thumbnails(&self, participants: &[String]) -> Result<Vec<(String, Vec<u8>)>, String> {
        self.inner.thumbnails(participants)
    }
    fn contacts(&self) -> Result<Vec<bugle::ContactEntry>, String> {
        self.inner.contacts()
    }
    fn get_or_create_conversation(
        &self,
        numbers: &[String],
        group_name: Option<&str>,
    ) -> Result<Chat, String> {
        self.inner.get_or_create_conversation(numbers, group_name)
    }
    fn mark_read(&self, conversation: &str, message: &str) -> Result<(), String> {
        self.inner.mark_read(conversation, message)
    }
    fn typing(&self, conversation: &str) -> Result<(), String> {
        self.inner.typing(conversation)
    }
    fn delete_message(&self, message: &str) -> Result<(), String> {
        self.inner.delete_message(message)
    }
    fn star_message(&self, conversation: &str, message: &str, starred: bool) -> Result<(), String> {
        self.inner.star_message(conversation, message, starred)
    }
    fn delete_conversation(&self, conversation: &str) -> Result<(), String> {
        self.inner.delete_conversation(conversation)
    }
    fn unpair(&self) -> Result<(), String> {
        self.inner.unpair()
    }
    fn block(&self, conversation: &str) -> Result<(), String> {
        self.inner.block(conversation)
    }
    fn close(&self) {
        self.inner.close();
    }
}

/// Said when a sign-out could not ask the phone to drop this computer: it cannot reach the
/// phone, or the pairing has nothing to unpair with.
pub const STILL_LISTED: &str =
    "This computer may still be listed under Device pairing on your phone. Remove it there.";

/// The answer to a sign-out that could not ask the phone to drop this computer. Why is for the
/// log: the person is signing out, and the one thing they can do about it is on the phone.
fn still_listed() -> Refusal {
    Refusal::Refused(STILL_LISTED.to_owned())
}

fn parse(session: &str) -> Result<Saved, String> {
    let saved: Saved = serde_json::from_str(session)
        .map_err(|_| "the Messages session is unreadable".to_owned())?;
    if saved.account.is_empty() {
        return Err("the Messages session names no account".to_owned());
    }
    Ok(saved)
}

pub fn accounts(session: &str) -> Result<Vec<Signed>, String> {
    let saved = parse(session)?;
    Ok(vec![Signed {
        account: saved.account.clone(),
        name: if saved.name.is_empty() {
            "Messages".to_owned()
        } else {
            saved.name
        },
        session: session.to_owned(),
    }])
}

pub fn without(_session: &str, _account: &str) -> Option<String> {
    None
}

fn open(saved: &Saved, unfurl_queue: &Arc<crate::unfurl::Queue>) -> Result<Box<dyn Drive>, String> {
    if scripted() {
        if std::env::var_os("TINYCLIENT_MESSAGES_OFFLINE").is_some() {
            fake::record("offline");
            return Err("Messages is offline.".into());
        }
        return Ok(Box::new(fake::Fake::open(saved, unfurl_queue.clone())));
    }
    let real = bugle::Saved {
        cookies: saved.cookies.clone(),
        session_id: saved.session_id.clone(),
        dest_reg_id: saved.dest_reg_id.clone(),
        pairing_id: saved.pairing_id.clone(),
        dest_phone_id: saved.dest_phone_id,
        account: saved.account.clone(),
        name: saved.name.clone(),
        aes: saved.aes.clone(),
        hmac: saved.hmac.clone(),
        token: saved.token.clone(),
        ttl: saved.ttl,
        mobile_user: saved.mobile_user,
        mobile: if saved.mobile.is_empty() {
            saved.account.clone()
        } else {
            saved.mobile.clone()
        },
        browser_user: saved.browser_user,
        browser: saved.browser.clone(),
        key: saved.key.clone(),
    };
    Ok(Box::new(LiveDrive {
        inner: bugle::Session::open(real)?,
    }))
}

/// The lab sets `TINYCLIENT_PROVE=messages-transport`. A build from before this ignores that
/// and keeps serving, so the same driver fails there.
pub fn prove_message_transport() -> Result<(), String> {
    bugle::prove_message_transport()
}

/// The lab sets `TINYCLIENT_PROVE=messages-file-types`. A build from before this ignores that
/// and keeps serving, so the same driver fails there.
pub fn prove_message_file_types() -> Result<(), String> {
    bugle::prove_message_file_types()
}

/// The lab sets `TINYCLIENT_PROVE=messages-history`. A build from before this ignores that
/// and keeps serving, so the same driver fails there.
pub fn prove_message_history() -> Result<(), String> {
    bugle::prove_message_history()
}

/// The lab sets `TINYCLIENT_PROVE=messages-reply`. A build from before this ignores that
/// and keeps serving, so the same driver fails there.
pub fn prove_message_reply() -> Result<(), String> {
    bugle::prove_message_reply()
}

/// The lab sets `TINYCLIENT_PROVE=messages-search`. A build from before this ignores that
/// and keeps serving, so the same driver fails there.
pub fn prove_message_search() -> Result<(), String> {
    if !fill_another(bugle::MESSAGE_PAGE as usize, false) {
        return Err("a full page did not keep reading".into());
    }
    if fill_another(20, false) || fill_another(0, false) || fill_another(bugle::MESSAGE_PAGE as usize, true) {
        return Err("a short page or a finished chat kept reading".into());
    }
    Ok(())
}

/// The lab sets `TINYCLIENT_PROVE=messages-phone-quiet`. A build from before this ignores that
/// and keeps serving, so the same driver fails there.
/// The lab sets `TINYCLIENT_PROVE=messages-folders`. A build from before this ignores that
/// and keeps serving, so the same driver fails there.
pub fn prove_message_folders() -> Result<(), String> {
    bugle::prove_message_folders()
}

pub fn prove_phone_quiet() -> Result<(), String> {
    if !phone_quiet(bugle::PHONE_QUIET) {
        return Err("a quiet phone was not recognised".into());
    }
    if phone_quiet("Messages takes one file at a time.") {
        return Err("a refusal was treated as the phone being quiet".into());
    }
    let now = 1_700_000_000;
    if !held_text_waits(now - (HOLD_FOR - 1), now) {
        return Err("a text inside fifteen minutes was dropped".into());
    }
    if held_text_waits(now - HOLD_FOR, now) {
        return Err("a text at fifteen minutes was still waiting".into());
    }
    if CANT_REACH.is_empty() || WAITING.is_empty() || GAVE_UP.is_empty() {
        return Err("the phone warning has no words".into());
    }
    Ok(())
}

/// The lab sets `TINYCLIENT_PROVE=messages-unpaired`. A build from before this ignores that
/// and keeps serving, so the same driver fails there.
pub fn prove_messages_unpaired() -> Result<(), String> {
    bugle::prove_unpaired()
}

/// The lab sets `TINYCLIENT_PROVE=messages-delete`. A build from before this ignores that
/// and keeps serving, so the same driver fails there.
pub fn prove_messages_delete() -> Result<(), String> {
    bugle::prove_messages_delete()
}

/// The lab checks that a phone failure is not shown as sent. A build without this stays up.
pub fn prove_messages_failed_send() -> Result<(), String> {
    if bugle::progress(13) != bugle::Progress::Failed("That message is too large.") {
        return Err("a too-large text was not failed".into());
    }
    if bugle::progress(5) != bugle::Progress::Pending {
        return Err("a text still sending was marked sent".into());
    }
    if bugle::progress(8) != bugle::Progress::Failed("Not sent. No service.") {
        return Err("a text with no service was marked sent".into());
    }
    if !matches!(bugle::progress(99), bugle::Progress::Failed(_))
        || !matches!(bugle::progress(24), bugle::Progress::Failed(_))
    {
        return Err("an unknown failure was marked sent".into());
    }
    if bugle::progress(2) != bugle::Progress::Sent {
        return Err("a delivered text was not sent".into());
    }
    Ok(())
}

/// The lab sets `TINYCLIENT_PROVE=messages-unread`. A build from before this ignores that
/// and keeps serving, so the same driver fails there.
pub fn prove_messages_unread() -> Result<(), String> {
    bugle::prove_messages_unread()
}

/// The lab sets `TINYCLIENT_PROVE=messages-sign-out`. A build from before this ignores that
/// and keeps serving, so the same driver fails there.
pub fn prove_messages_sign_out() -> Result<(), String> {
    if STILL_LISTED
        != "This computer may still be listed under Device pairing on your phone. Remove it there."
    {
        return Err("the offline sign-out sentence changed".into());
    }
    // Signing out forgets the whole saved session. The generic path deletes it from the keychain.
    if without(r#"{"account":"phone"}"#, "phone").is_some() {
        return Err("signing out would keep the saved session".into());
    }
    bugle::prove_sign_out()
}

/// The lab sets `TINYCLIENT_PROVE=messages-wave12`. A build from before this ignores that
/// and keeps serving, so the same driver fails there.
pub fn prove_messages_wave12() -> Result<(), String> {
    bugle::prove_messages_qr_pairing()?;
    signin::prove_messages_qr_state_machine()
}

/// The lab sets `TINYCLIENT_PROVE=messages-media`. A build from before this ignores that and
/// keeps serving, so the same driver fails there.
pub fn prove_message_media() -> Result<(), String> {
    if kind_of("video/mp4") != MediaKind::Video || kind_of("audio/amr") != MediaKind::Audio {
        return Err("a video or a voice note was filed as a plain file".into());
    }
    if kind_of("image/png") != MediaKind::Image || kind_of("application/pdf") != MediaKind::File {
        return Err("a photo or a file was filed as the wrong kind".into());
    }
    if image_type(b"not a picture").is_some() {
        return Err("a video was treated as its own poster".into());
    }
    if image_type(b"\x89PNG\r\n\x1a\n").is_none() {
        return Err("a still was not recognised".into());
    }
    let clip = mp4_seconds(&clip_bytes()).ok_or("an mp4 duration was not read")?;
    if clip != 2 {
        return Err(format!("an mp4 duration was {clip}, not 2 seconds"));
    }
    let (seconds, bars) = amr_voice(&voice_bytes()).ok_or("an AMR voice note was not read")?;
    if seconds != 1 || bars.is_empty() {
        return Err("an AMR voice note had no length or waveform".into());
    }
    Ok(())
}

pub fn reaction_rules() -> protocol::ReactionRules {
    protocol::ReactionRules {
        set: ReactionSet::Any,
        mine: 1,
        replaces: true,
        ..protocol::ReactionRules::default()
    }
}

/// A file the shell may ask for once it is on screen. The bytes are still on the phone or in
/// Google's content store.
struct Held {
    media_id: String,
    key: Vec<u8>,
    conversation: String,
    message: String,
    action: String,
    mime: String,
    name: String,
}

/// A locally scheduled text held by chatd until `at` (unix seconds). The list is also stored, so
/// a restart neither loses one nor sends it at the wrong time.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct ScheduledSend {
    conversation: String,
    client_id: String,
    text: String,
    reply: Option<String>,
    sim: Option<String>,
    at: i64,
}

/// Grace window past a scheduled time before assuming the computer was asleep / off.
const SCHEDULE_MISSED_GRACE: i64 = 120;

fn clock_now() -> i64 {
    if scripted() {
        if let Some(t) = fake::clock() {
            return t;
        }
    }
    crate::hub::now()
}

/// The time of day on this computer's clock, as the person reads it.
fn format_hhmm(unix_secs: i64) -> String {
    let minute = crate::notify::local_minute(unix_secs);
    format!("{:02}:{:02}", minute / 60, minute % 60)
}

const SCHEDULED_NOTE: &str = "messages-scheduled";

fn save_scheduled(ctx: &Context, list: &[ScheduledSend]) {
    ctx.set_note(SCHEDULED_NOTE, &serde_json::to_string(list).unwrap_or_default());
}

/// True when a scheduled time passed longer ago than the grace: it fails, and is never sent late.
fn missed(at: i64, now: i64) -> bool {
    now - at > SCHEDULE_MISSED_GRACE
}

fn fail_missed(ctx: &Context, item: &ScheduledSend) {
    let hhmm = format_hhmm(item.at);
    ctx.sent(&item.conversation, &item.client_id, Err(format!("Not sent: this computer was off at {hhmm}")));
}

/// The scheduled texts kept from before a restart. One whose time passed while chatd was not
/// running fails here, before the account connects, so nothing hands it to the phone late.
fn load_scheduled(ctx: &Context) -> Vec<ScheduledSend> {
    let stored: Vec<ScheduledSend> =
        ctx.note(SCHEDULED_NOTE).and_then(|text| serde_json::from_str(&text).ok()).unwrap_or_default();
    let now = clock_now();
    let (late, kept): (Vec<_>, Vec<_>) = stored.into_iter().partition(|item| missed(item.at, now));
    if !late.is_empty() {
        late.iter().for_each(|item| fail_missed(ctx, item));
        save_scheduled(ctx, &kept);
    }
    kept
}

/// A text this computer has not asked the phone to send yet. Kept only for this connection.
struct WaitingSend {
    conversation: String,
    client_id: String,
    text: String,
    since: i64,
    /// The message this one answers, when the chat is RCS. Empty otherwise.
    reply: Option<String>,
    /// Explicit SIM id chosen by the user for this send, if any.
    sim: Option<String>,
}

/// How far one conversation has been read this session. `started` means the phone said there
/// is nothing older, so a later scroll does not ask again. `fill_stopped` means the background
/// worker is done with this chat for this connection.
#[derive(Default)]
struct Span {
    oldest_id: String,
    oldest_sent: i64,
    started: bool,
    fill_stopped: bool,
}

/// One history read the phone did not answer. `before` is the cursor. `find` is a message a
/// forward or around read is walking back toward. A retry keeps both, so it does not start over
/// at the newest page.
struct Due {
    conversation: String,
    before: Option<String>,
    find: Option<String>,
}

/// One text this computer asked the phone to send, keyed by the shell's client id.
#[derive(Clone)]
struct Attempt {
    relay_id: String,
    /// The phone's id for that copy. It starts as the temporary id and changes when the phone
    /// names a different one.
    phone_id: String,
    progress: Option<bugle::Progress>,
    detail: String,
}

/// Work the phone did not answer. The relay can still be up: that is [`CANT_REACH`], not offline.
#[derive(Default)]
struct Phone {
    down: bool,
    queue: VecDeque<WaitingSend>,
    /// History reads the phone did not return.
    history: VecDeque<Due>,
    /// (conversation, participant) whose picture the phone did not return.
    pictures: Vec<(String, String)>,
}

enum SendWork {
    Command(Command),
    Drain,
}

enum BgWork {
    Wanted(Vec<String>),
    CatchUp,
}

/// How often `messages-schedule` probes/drains a queued phone outbox on quiet chats.
const PROBE_EVERY: std::time::Duration = std::time::Duration::from_secs(15);

struct Account {
    ctx: Context,
    drive: Box<dyn Drive>,
    me: String,
    name: String,
    held: Mutex<HashMap<String, Held>>,
    /// Each one-to-one chat's other side, by participant id: whose picture its row shows.
    peers: Mutex<HashMap<String, String>>,
    /// Participants whose picture has been asked of the phone on this connection.
    pictured: Mutex<HashSet<String>>,
    /// The last conversation update, so a send knows SMS from RCS.
    chats: Mutex<HashMap<String, Chat>>,
    /// Per conversation, the oldest page read this session.
    span: Mutex<HashMap<String, Span>>,
    phone: Mutex<Phone>,
    /// Texts asked of the phone on this connection, by the shell's client id.
    outbox: Mutex<HashMap<String, Attempt>>,
    /// Newest message seen, so a chat read on the phone can move the marker there.
    newest: Mutex<HashMap<String, (String, i64)>>,
    /// Pre-connect newest stored `(id, sent)` per conversation, captured before any live event on
    /// this connection writes to the store so `catch_up` does not skip offline gaps.
    connect_held: Mutex<HashMap<String, Option<(String, i64)>>>,
    /// Phone contacts cached for this session.
    contacts: Mutex<Vec<bugle::ContactEntry>>,
    contacts_loaded: std::sync::atomic::AtomicBool,
    /// Locally scheduled texts waiting for their send time while chatd runs.
    scheduled: Arc<Mutex<Vec<ScheduledSend>>>,
    /// SIM cards reported by the phone's settings update for this session.
    sims: Mutex<Vec<bugle::SimCard>>,
    /// Dedicated FIFO send worker wakeup channel.
    send_tx: std::sync::mpsc::Sender<SendWork>,
    /// Dedicated low-priority background crawl / media fetch worker channel.
    bg_tx: std::sync::mpsc::Sender<BgWork>,
    /// The links looked up for this account, each with its preview or with none. A page that
    /// said it has no preview is kept in the store, so a restart does not ask for it again; a
    /// lookup that failed is not, so a restart asks again.
    /// One cache and one queue for every connection of the account, made where the adapter
    /// starts: a reconnect makes a new `Account`, and a link that still waited is then looked up
    /// by the same thread, and its note is the one cache's. A cache for each connection would
    /// let the old one's thread write its note over the new one's.
    unfurls: Arc<Mutex<crate::unfurl::Cache>>,
    /// Where links wait for the one thread that looks them up.
    unfurl_queue: Arc<crate::unfurl::Queue>,
}

impl Account {
    fn wake_send(&self) {
        let _ = self.send_tx.send(SendWork::Drain);
    }

    fn wake_bg(&self) {
        let _ = self.bg_tx.send(BgWork::CatchUp);
    }
}

pub fn start(ctx: Context, session: &str, inbox: Receiver<Command>) -> Result<(), String> {
    let saved = parse(session)?;
    if saved.account != ctx.account.account {
        return Err("the Messages session is for another account".to_owned());
    }
    let current: Arc<Mutex<Option<Arc<Account>>>> = Arc::default();
    let scheduled = Arc::new(Mutex::new(load_scheduled(&ctx)));
    let (send_tx, send_rx) = std::sync::mpsc::channel::<SendWork>();
    let (bg_tx, bg_rx) = std::sync::mpsc::channel::<BgWork>();
    let (cmd_tx, cmd_rx) = std::sync::mpsc::channel::<Command>();

    let (socket_ctx, held, socket_saved, socket_scheduled, link_send_tx, link_bg_tx) = (
        ctx.clone(),
        current.clone(),
        saved.clone(),
        scheduled.clone(),
        send_tx.clone(),
        bg_tx.clone(),
    );
    // Read once, and one thread, for every connection this adapter makes.
    let (unfurls, unfurl_queue) = (Arc::new(Mutex::new(load_unfurls(&ctx))), Arc::new(crate::unfurl::Queue::start()));
    std::thread::Builder::new()
        .name("messages-link".into())
        .spawn(move || {
            let mut gate = bugle::Gate::default();
            keep_connected(&socket_ctx, || {
                connect(
                    &socket_ctx,
                    &socket_saved,
                    &held,
                    &socket_scheduled,
                    &link_send_tx,
                    &link_bg_tx,
                    &unfurls,
                    &unfurl_queue,
                    &mut gate,
                )
            });
            held.lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take();
        })
        .map_err(|err| err.to_string())?;

    let (router_ctx, router_current, router_scheduled, router_send_tx, router_bg_tx) = (
        ctx.clone(),
        current.clone(),
        scheduled.clone(),
        send_tx.clone(),
        bg_tx.clone(),
    );
    std::thread::Builder::new()
        .name("messages-router".into())
        .spawn(move || {
            for command in inbox {
                match command {
                    Command::CancelSend {
                        conversation_id,
                        client_id,
                    } => {
                        upload::cancel(&router_ctx.account, &client_id);
                        let mut queued = {
                            let mut sched = router_scheduled
                                .lock()
                                .unwrap_or_else(|p| p.into_inner());
                            let before = sched.len();
                            sched.retain(|item| {
                                item.conversation != conversation_id || item.client_id != client_id
                            });
                            if sched.len() != before {
                                save_scheduled(&router_ctx, &sched);
                            }
                            sched.len() != before
                        };
                        if let Some(account) = router_current
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .clone()
                        {
                            phone(&account).queue.retain(|held| {
                                let drop = held.conversation == conversation_id
                                    && held.client_id == client_id;
                                queued |= drop;
                                !drop
                            });
                        }
                        if queued {
                            router_ctx.sent(
                                &conversation_id,
                                &client_id,
                                Err("Cancelled".into()),
                            );
                        } else {
                            // Forward to `messages-commands` so a CancelSend racing a queued
                            // scheduled send still cancels it in FIFO order after it registers.
                            let _ = cmd_tx.send(Command::CancelSend {
                                conversation_id,
                                client_id,
                            });
                        }
                    }
                    Command::SendWith {
                        conversation_id,
                        client_id,
                        text,
                        reply_to,
                        with,
                    } => {
                        if with.schedule.is_some() {
                            if cmd_tx
                                .send(Command::SendWith {
                                    conversation_id,
                                    client_id,
                                    text,
                                    reply_to,
                                    with,
                                })
                                .is_err()
                            {
                                break;
                            }
                        } else if !with.files.is_empty() {
                            let account = router_current
                                .lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .clone();
                            match account {
                                Some(account) => {
                                    spawn_file_send(&account, conversation_id, client_id, text, reply_to, *with);
                                }
                                None => offline(
                                    &router_ctx,
                                    Command::SendWith {
                                        conversation_id,
                                        client_id,
                                        text,
                                        reply_to,
                                        with,
                                    },
                                ),
                            }
                        } else if router_send_tx
                            .send(SendWork::Command(Command::SendWith {
                                conversation_id,
                                client_id,
                                text,
                                reply_to,
                                with,
                            }))
                            .is_err()
                        {
                            break;
                        }
                    }
                    cmd @ Command::Send { .. } => {
                        if router_send_tx.send(SendWork::Command(cmd)).is_err() {
                            break;
                        }
                    }
                    Command::Wanted { ids, .. } | Command::WantedSpan { ids, .. } => {
                        let _ = router_bg_tx.send(BgWork::Wanted(ids));
                    }
                    Command::OpenHome => {
                        let _ = router_send_tx.send(SendWork::Drain);
                        let _ = router_bg_tx.send(BgWork::CatchUp);
                    }
                    other => {
                        if cmd_tx.send(other).is_err() {
                            break;
                        }
                    }
                }
            }
        })
        .map_err(|err| err.to_string())?;

    let (send_ctx, send_current) = (ctx.clone(), current.clone());
    std::thread::Builder::new()
        .name("messages-send".into())
        .spawn(move || {
            for work in send_rx {
                let account = send_current
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .clone();
                match (account, work) {
                    (Some(account), SendWork::Command(cmd)) => serve_send(&account, cmd),
                    (Some(account), SendWork::Drain) => drain_sends(&account),
                    (None, SendWork::Command(cmd)) => offline(&send_ctx, cmd),
                    (None, SendWork::Drain) => {}
                }
            }
        })
        .map_err(|err| err.to_string())?;

    let bg_current = current.clone();
    std::thread::Builder::new()
        .name("messages-bg".into())
        .spawn(move || {
            for work in bg_rx {
                let Some(account) = bg_current
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .clone()
                else {
                    continue;
                };
                match work {
                    BgWork::Wanted(ids) => wanted(&account, &ids),
                    BgWork::CatchUp => catch_up_bg(&account),
                }
            }
        })
        .map_err(|err| err.to_string())?;

    std::thread::Builder::new()
        .name("messages-commands".into())
        .spawn(move || {
            let account = || {
                current
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .clone()
            };
            serve_commands(
                &ctx,
                cmd_rx,
                PACE,
                |id| {
                    if let Some(account) = account() {
                        backfill(&account, id);
                    }
                    true
                },
                |command| match (account(), command) {
                    (Some(account), command) => serve(&account, command),
                    (None, Command::CancelSend { client_id, .. }) => {
                        let mut sched = scheduled.lock().unwrap_or_else(|p| p.into_inner());
                        sched.retain(|item| item.client_id != client_id);
                        save_scheduled(&ctx, &sched);
                    }
                    (None, Command::SignOut(reply)) => {
                        if scripted() {
                            fake::record(STILL_LISTED);
                        }
                        tracing::warn!("chatd: Messages: {STILL_LISTED}");
                        let _ = reply.send(Err(still_listed()));
                    }
                    (None, command) => offline(&ctx, command),
                },
            );
            if let Some(account) = account() {
                account.drive.close();
            }
        })
        .map_err(|err| err.to_string())?;
    Ok(())
}

fn connect(
    ctx: &Context,
    saved: &Saved,
    current: &Mutex<Option<Arc<Account>>>,
    scheduled: &Arc<Mutex<Vec<ScheduledSend>>>,
    send_tx: &std::sync::mpsc::Sender<SendWork>,
    bg_tx: &std::sync::mpsc::Sender<BgWork>,
    unfurls: &Arc<Mutex<crate::unfurl::Cache>>,
    unfurl_queue: &Arc<crate::unfurl::Queue>,
    gate: &mut bugle::Gate,
) -> Failure {
    let drive = match open(saved, unfurl_queue) {
        Ok(drive) => drive,
        Err(why) => return gate.fail(&why),
    };
    let Some(events) = drive.events() else {
        return Failure::Dropped("Messages has no events".to_owned());
    };
    let (me, name) = drive.me();
    let account = Arc::new(Account {
        ctx: ctx.clone(),
        drive,
        me,
        name,
        held: Mutex::default(),
        peers: Mutex::default(),
        pictured: Mutex::default(),
        chats: Mutex::default(),
        span: Mutex::default(),
        phone: Mutex::default(),
        outbox: Mutex::default(),
        newest: Mutex::default(),
        connect_held: Mutex::default(),
        contacts: Mutex::default(),
        contacts_loaded: std::sync::atomic::AtomicBool::new(false),
        scheduled: scheduled.clone(),
        sims: Mutex::default(),
        send_tx: send_tx.clone(),
        bg_tx: bg_tx.clone(),
        unfurls: unfurls.clone(),
        unfurl_queue: unfurl_queue.clone(),
    });
    ctx.capabilities(capability_ceiling());
    let _ = ctx.describe(
        if account.name.is_empty() {
            "Messages"
        } else {
            &account.name
        },
        &account.me,
    );
    *current
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(account.clone());
    if ctx.stopped() {
        account.drive.close();
        return Failure::Dropped("stopped".to_owned());
    }
    let sched_account = Arc::downgrade(&account);
    let _ = std::thread::Builder::new()
        .name("messages-schedule".into())
        .spawn(move || {
            let mut last_probe = std::time::Instant::now();
            while let Some(acc) = sched_account.upgrade() {
                if acc.ctx.stopped() {
                    break;
                }
                let due = {
                    let now = clock_now();
                    acc.scheduled
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .iter()
                        .any(|item| now >= item.at)
                };
                let probe_due = if last_probe.elapsed() >= PROBE_EVERY {
                    let p = phone(&acc);
                    p.down || !p.queue.is_empty()
                } else {
                    false
                };
                if due || probe_due {
                    if probe_due {
                        last_probe = std::time::Instant::now();
                    }
                    acc.wake_send();
                }
                drop(acc);
                std::thread::sleep(std::time::Duration::from_secs(1));
            }
        });
    let ended = loop {
        match events.recv() {
            Ok(Event::Ready) => {
                if let Err(why) = account.drive.activate() {
                    break gate.fail(&why);
                }
                ctx.link(protocol::Link::Connected);
                if let Err(why) = account.drive.refresh_lists() {
                    break gate.fail(&why);
                }
                // Further inbox pages run on the low-priority background worker.
                if account.drive.inbox_continues() {
                    account.wake_bg();
                }
            }
            Ok(Event::Closed(why)) => break gate.fail(&why),
            Ok(Event::Ended(why)) => break Failure::SignedOut(why),
            Ok(event) => apply(&account, event),
            Err(_) => break gate.fail("the connection closed"),
        }
        if ctx.stopped() {
            break Failure::Dropped("stopped".to_owned());
        }
    };
    current
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take();
    account.drive.close();
    ended
}

fn peer_number_raw(chat: &Chat) -> Option<&str> {
    if chat.group {
        return None;
    }
    chat.participants
        .iter()
        .find(|p| !p.is_me && !p.number.is_empty())
        .map(|p| p.number.as_str())
}

fn peer_is_emergency(chat: &Chat) -> bool {
    peer_number_raw(chat).is_some_and(bugle::is_emergency_number)
}

fn peer_is_alphanumeric(chat: &Chat) -> bool {
    peer_number_raw(chat).is_some_and(bugle::is_alphanumeric_sender)
}

fn peer_phone(chat: &Chat) -> Option<String> {
    let raw = peer_number_raw(chat)?;
    if bugle::is_alphanumeric_sender(raw) || bugle::is_emergency_number(raw) {
        return None;
    }
    let cleaned: String = raw
        .chars()
        .filter(|c| c.is_ascii_digit() || *c == '+')
        .collect();
    (!cleaned.is_empty()).then_some(cleaned)
}

const NO_REPLY_REASON: &str = "This sender can't receive replies";
const EMERGENCY_REASON: &str = "Emergency numbers must be contacted directly from your phone.";

/// What this account may send. The phone's file cap, not a plan.
pub(crate) fn capability_ceiling() -> Capabilities {
    Capabilities {
        max_file_bytes: bugle::FILE_CAP,
        max_files: file_limit(),
        gif_file: true,
        schedule: true,
        voice_notes: true,
        // Deleting a chat removes it on the phone, so it is the confirmed "Delete chat", not a close.
        clear_history: true,
        // An SMS cannot be unsent: the phone deletes a text on this side only, and `Delete` for
        // everyone is refused. So `delete` stays off. With it on, the window offered "Delete for
        // everyone" on our own texts and said they leave for both sides.
        delete_for_me: true,
        reactions: true,
        // An RCS chat carries the quote. The shell offers Reply there only.
        reply: true,
        // The window draws "New group" and "+ Group" only where this is set.
        groups: GROUP_MAX,
        ..Capabilities::default()
    }
}

/// What the call button of a Messages chat does. A group has no call button. A 1:1 chat with a
/// phone number hands off to the OS `tel:` handler.
pub(crate) fn offered_call(group: bool, emergency: bool, no_reply: bool, phone: bool) -> CallOffer {
    if group {
        CallOffer::Absent
    } else if emergency || no_reply {
        CallOffer::Missing
    } else if phone {
        CallOffer::Handoff
    } else {
        CallOffer::Missing
    }
}

fn row(chat: &Chat) -> ConversationRow {
    let kind = if chat.group {
        ConversationKind::Group
    } else {
        ConversationKind::Direct
    };
    let mut row = ConversationRow::new(chat.id.clone(), kind, chat.title.clone());
    row.listed = true;
    row.private = !chat.group;
    let emergency = peer_is_emergency(chat);
    let no_reply = !emergency && (chat.read_only || (!chat.group && peer_is_alphanumeric(chat)));
    if emergency {
        row.read_only = true;
        row.read_only_reason = EMERGENCY_REASON.to_owned();
    } else if no_reply {
        row.read_only = true;
        row.read_only_reason = NO_REPLY_REASON.to_owned();
    }
    row.call = offered_call(chat.group, emergency, no_reply, peer_phone(chat).is_some()).support();
    if chat.verified {
        row.mark = Some(protocol::Mark::Verified);
    }
    if !chat.group && (!chat.peer.is_empty() || !chat.mine.is_empty()) {
        row.peer = Some(if !chat.peer.is_empty() {
            chat.peer.clone()
        } else {
            chat.id.clone()
        });
    }
    // The shell already draws this line. It is not `Encryption::EndToEnd`: those words would
    // claim this computer checked the keys, and the paired browser is a separate hop.
    row.topic = bugle::composer_label(chat.carrier, chat.phones);
    let mut filing = Filing::default();
    match bugle::place(chat.status) {
        bugle::Place::Archive => filing.archived = true,
        bugle::Place::Request => row.special = Special::Request,
        bugle::Place::Hidden => filing.hidden = true,
        bugle::Place::Main => {}
    }
    row.filing = Some(filing);
    row
}

/// File a chat under a status the phone just confirmed, such as blocked.
fn file_as(account: &Account, id: &str, status: u64) {
    let chat = {
        let held = account
            .chats
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut chat = held.get(id).cloned().unwrap_or_else(|| Chat {
            id: id.to_owned(),
            title: "Messages".into(),
            status,
            ..Chat::default()
        });
        chat.status = status;
        chat
    };
    let chat = remember(account, std::slice::from_ref(&chat));
    if let Some(chat) = chat.first() {
        let _ = account.ctx.conversation(&row(chat));
    }
}

fn carrier_of(account: &Account, id: &str) -> u64 {
    account
        .chats
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(id)
        .map(|chat| chat.carrier)
        .unwrap_or(0)
}

/// A conversation update does not clear encryption: the conversation message has no field for
/// it. A tombstone is what turns it on or off.
fn remember(account: &Account, incoming: &[Chat]) -> Vec<Chat> {
    let mut held = account
        .chats
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut kept = Vec::with_capacity(incoming.len());
    for chat in incoming {
        let mut chat = chat.clone();
        if let Some(had) = held.get(&chat.id) {
            chat.phones = chat.phones || had.phones;
            chat.read_only = chat.read_only || had.read_only;
            chat.verified = chat.verified || had.verified;
            // 0 means this update did not say. An archived chat must not bounce back to the inbox.
            if chat.status == 0 {
                chat.status = had.status;
            }
            if chat.participants.is_empty() {
                chat.participants = had.participants.clone();
            }
        }
        held.insert(chat.id.clone(), chat.clone());
        kept.push(chat);
    }
    kept
}

fn seal(account: &Account, conversation: &str, on: bool) {
    let chat = {
        let mut held = account
            .chats
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let chat = held.entry(conversation.to_owned()).or_insert_with(|| Chat {
            id: conversation.to_owned(),
            title: "Messages".into(),
            ..Chat::default()
        });
        chat.phones = on;
        chat.clone()
    };
    let _ = account.ctx.conversation(&row(&chat));
}

fn apply_settings(account: &Account, sims: Vec<bugle::SimCard>) {
    if sims.is_empty() {
        return;
    }
    if let Some(primary) = sims.first() {
        let mut parts = Vec::new();
        if !primary.carrier.trim().is_empty() {
            parts.push(primary.carrier.trim().to_owned());
        }
        if !primary.number.trim().is_empty() {
            parts.push(mask_phone(primary.number.trim()));
        }
        let label = if parts.is_empty() {
            if account.name.is_empty() {
                "Messages".to_owned()
            } else {
                account.name.clone()
            }
        } else {
            parts.join(" · ")
        };
        let _ = account.ctx.describe(&label, &account.me);
    }
    let options: Vec<protocol::SendAs> = if sims.len() > 1 {
        sims.iter()
            .map(|sim| {
                let mut detail = if sim.rcs { "RCS" } else { "SMS" }.to_owned();
                if !sim.number.trim().is_empty() {
                    detail.push_str(" · ");
                    detail.push_str(&mask_phone(sim.number.trim()));
                }
                protocol::SendAs {
                    id: sim.id.clone(),
                    label: sim.label(),
                    color: sim.color,
                    detail,
                }
            })
            .collect()
    } else {
        Vec::new()
    };
    *account.sims.lock().unwrap_or_else(|p| p.into_inner()) = sims;
    account.ctx.send_as(options);
}

fn sim_label(account: &Account, sim_id: &str) -> String {
    let sims = account.sims.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(sim) = sims.iter().find(|s| s.id == sim_id) {
        return sim.label();
    }
    sim_id.to_owned()
}

fn apply(account: &Account, event: Event) {
    match event {
        Event::Settings(sims) => {
            apply_settings(account, sims);
        }
        Event::Chats(chats) => {
            let chats = remember(account, &chats);
            let mut people = Vec::new();
            {
                let mut peers = account.peers.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                for chat in chats.iter().filter(|chat| !chat.peer.is_empty()) {
                    peers.insert(chat.id.clone(), chat.peer.clone());
                }
            }
            for chat in &chats {
                if chat.status == 3 {
                    let _ = account.ctx.conversation_gone(&chat.id);
                    continue;
                }
                // A picture fetched earlier stays the row's when the row is recorded again.
                let row_avatar = account
                    .ctx
                    .avatar_of(&chat.id)
                    .or_else(|| (!chat.peer.is_empty()).then(|| account.ctx.avatar_of(&chat.peer)).flatten());
                let _ = account.ctx.conversation(&ConversationRow { avatar: row_avatar.clone(), ..row(chat) });
                // The flag is not a count. True leaves what the messages added. False clears.
                if bugle::flag_count(chat.unread) == Some(0) {
                    clear_read(account, &chat.id);
                }
                let mut added_participant = false;
                for participant in &chat.participants {
                    if participant.is_me || participant.id.is_empty() {
                        continue;
                    }
                    added_participant = true;
                    let person_avatar = account
                        .ctx
                        .avatar_of(&participant.id)
                        .or_else(|| (!chat.group && participant.id == chat.peer).then(|| row_avatar.clone()).flatten());
                    let display = if !participant.name.is_empty() {
                        participant.name.clone()
                    } else if !chat.group && !chat.title.is_empty() {
                        chat.title.clone()
                    } else {
                        "Messages".to_owned()
                    };
                    people.push(PersonRow {
                        id: participant.id.clone(),
                        name: display,
                        handle: String::new(),
                        avatar: person_avatar,
                        bot: false,
                        status: String::new(),
                        link: String::new(),
                    });
                }
                if !chat.group && !added_participant {
                    let pid = if !chat.peer.is_empty() { chat.peer.clone() } else { chat.id.clone() };
                    people.push(PersonRow {
                        id: pid,
                        name: chat.title.clone(),
                        handle: String::new(),
                        avatar: row_avatar,
                        bot: false,
                        status: String::new(),
                        link: String::new(),
                    });
                }
            }
            if !people.is_empty() {
                let _ = account.ctx.people(&people);
                let owned: Vec<(String, Relation)> = people
                    .iter()
                    .map(|person| (person.id.clone(), Relation::Contact))
                    .collect();
                let _ = account.ctx.relations(&owned);
            }
            nudge(account);
            ask_fill(account);
        }
        Event::Message(note) => {
            if note.status != 300
                && note.phones.is_none()
                && account
                    .ctx
                    .known(&note.conversation)
                    .ok()
                    .flatten()
                    .is_none()
            {
                let chat = Chat {
                    id: note.conversation.clone(),
                    title: note.name.clone(),
                    ..Chat::default()
                };
                let chat = remember(account, &[chat]);
                let _ = account.ctx.conversation(&row(&chat[0]));
            }
            show(account, &note, &[], true);
            if note.status != 300
                && note.phones.is_none()
                && bugle::tombstone(note.status).is_none()
            {
                saw(account, &note);
            }
            heard_live(account, &note);
            nudge(account);
        }
        Event::Typing {
            conversation,
            by,
            name,
            started,
        } => {
            // The phone also reports our own typing, which is nobody else's.
            let Some((person_id, resolved_name)) = resolve_typist(account, &conversation, &by, &name) else {
                return;
            };
            if started {
                account
                    .ctx
                    .typing(&conversation, &person_id, &resolved_name, TYPING_SHOWN);
            } else {
                account.ctx.typing_stopped(&conversation, &person_id);
            }
            nudge(account);
        }
        Event::PhoneBack => {
            account.wake_send();
            account.wake_bg();
        }
        Event::Ready | Event::Closed(_) | Event::Ended(_) => {}
    }
}

fn digits_only(text: &str) -> String {
    text.chars().filter(char::is_ascii_digit).collect()
}

fn looks_like_number(text: &str) -> bool {
    let trimmed = text.trim();
    !trimmed.is_empty()
        && trimmed.chars().any(|c| c.is_ascii_digit())
        && trimmed
            .chars()
            .all(|c| c.is_ascii_digit() || matches!(c, '+' | '-' | '(' | ')' | ' ' | '.'))
}

fn resolve_typist(account: &Account, conversation: &str, by: &str, name: &str) -> Option<(String, String)> {
    if by == account.me {
        return None;
    }
    let chat = account
        .chats
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(conversation)
        .cloned();
    if let Some(chat) = chat {
        let by_digits = digits_only(by);
        let found = chat.participants.iter().find(|p| {
            (!p.id.is_empty() && p.id == by)
                || (!p.number.is_empty() && p.number == by)
                || (!by_digits.is_empty()
                    && !p.number.is_empty()
                    && digits_only(&p.number) == by_digits)
        });
        if found.is_some_and(|p| p.is_me) {
            return None;
        }
        if !chat.group {
            let display = if !chat.title.is_empty() && !looks_like_number(&chat.title) {
                chat.title.clone()
            } else if let Some(found) = chat
                .participants
                .iter()
                .find(|p| !p.is_me && !p.name.is_empty() && !looks_like_number(&p.name))
            {
                found.name.clone()
            } else if !name.is_empty() && !looks_like_number(name) {
                name.to_owned()
            } else {
                "Someone".to_owned()
            };
            // Under the peer's participant id, as their messages are, so one arriving clears it.
            let id = if chat.peer.is_empty() { chat.id } else { chat.peer };
            return Some((id, display));
        }
        if let Some(participant) = found {
            let pid = if !participant.id.is_empty() {
                participant.id.clone()
            } else {
                by.to_owned()
            };
            let display = if !participant.name.is_empty() && !looks_like_number(&participant.name) {
                participant.name.clone()
            } else {
                "Someone".to_owned()
            };
            return Some((pid, display));
        }
    }
    let display = if !name.is_empty() && !looks_like_number(name) {
        name.to_owned()
    } else {
        "Someone".to_owned()
    };
    Some((by.to_owned(), display))
}

fn saw(account: &Account, note: &bugle::Note) {
    if note.id.is_empty() {
        return;
    }
    let mut newest = account
        .newest
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let keep = newest
        .get(&note.conversation)
        .is_none_or(|(_, sent)| note.sent >= *sent);
    if keep {
        newest.insert(note.conversation.clone(), (note.id.clone(), note.sent));
    }
}

fn clear_read(account: &Account, conversation: &str) {
    let newest = account
        .newest
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(conversation)
        .cloned();
    let Some((id, sent)) = newest.or_else(|| {
        let id = account.ctx.newest(conversation).ok().flatten()?;
        let sent = account
            .ctx
            .known(conversation)
            .ok()
            .flatten()
            .map(|row| row.updated)
            .unwrap_or(0);
        Some((id, sent))
    }) else {
        return;
    };
    let _ = account.ctx.counts(conversation, 0, 0, Some(&id), sent);
}

/// `unfurl` is false for the background read of old chats: that read fetches no links.
fn show(account: &Account, note: &bugle::Note, page: &[bugle::Note], unfurl: bool) {
    // Capture the pre-connect newest stored message before a live event writes to this chat, so
    // background catch-up still fetches anything that arrived while offline.
    snapshot_held(account, &note.conversation);
    if note.status == 300 {
        let _ = account.ctx.deleted(&note.conversation, &note.id);
        return;
    }
    if let Some(on) = note.phones {
        seal(account, &note.conversation, on);
        return;
    }
    if let Some(words) = bugle::tombstone(note.status) {
        let mut line = Message::plain(format!("{}:note", note.id), String::new(), words, note.sent, false);
        line.kind = MessageKind::System;
        let _ = account.ctx.history(&note.conversation, &[line]);
        return;
    }
    let mut shown = message(account, note, page);
    // Match the outbox unconditionally before gating on `note.outgoing || note.author == account.me`
    // so early phone echoes missing those flags still reconcile onto the optimistic row.
    let claimed = claim_with_prev(account, note);
    if claimed.is_some() || note.outgoing || note.author == account.me {
        let (claimed_id, prev_progress) = match claimed {
            Some((id, prev)) => (Some(id), prev),
            None => (None, None),
        };
        if claimed_id.is_some() {
            shown.outgoing = true;
        }
        shown.state = state_of(note);
        if note.scheduled {
            shown.waiting = true;
        }
        let lookup_id = claimed_id.as_deref().unwrap_or(shown.id.as_str());
        if let Ok(Some(had)) = account.ctx.stored_message(&note.conversation, lookup_id) {
            // Never allow an out-of-order UpdateEvents status to regress a phone-confirmed
            // (`SendState::Sent`) outgoing message back to `SendState::Pending`. (An initial
            // status 4/5 before any phone confirmation has `prev_progress == None` and is allowed
            // to show `Pending` while the phone transmits over SMS/RCS.)
            let confirmed_sent =
                prev_progress == Some(bugle::Progress::Sent) || (claimed_id.is_none() && had.state == SendState::Sent);
            if confirmed_sent && shown.state == SendState::Pending {
                shown.state = SendState::Sent;
            }
            if claimed_id.is_some() {
                if shown.attachments.is_empty() {
                    shown.attachments = had.attachments;
                }
                if shown.text.is_empty() {
                    shown.text = had.text;
                }
                if shown.reply_to.is_none() {
                    shown.reply_to = had.reply_to;
                }
            }
        }
        if let Some(client_id) = claimed_id {
            shown.id = client_id.clone();
            shown.client_id = Some(client_id);
        }
    }
    let id = shown.id.clone();
    // The phone sends no link preview, so a message read again keeps the one already fetched
    // for it, and its link is not fetched a second time.
    let had = account.ctx.stored_message(&note.conversation, &id).ok().flatten().filter(|had| had.text == shown.text);
    let bare = had.as_ref().map_or(true, |had| had.previews.is_empty());
    if let Some(had) = had {
        shown.previews = had.previews;
    }
    let _ = account.ctx.message(&note.conversation, &shown);
    if unfurl && bare {
        maybe_unfurl(account, &note.conversation, &id, &shown.text, shown.outgoing);
    }
    let tag = bugle::wire_tag(note.wire, carrier_of(account, &note.conversation));
    if !tag.is_empty() {
        let mut line = Message::plain(format!("{}:kind", note.id), String::new(), tag, note.sent, false);
        line.kind = MessageKind::System;
        let _ = account.ctx.history(&note.conversation, &[line]);
    }
    receipt(account, &note.conversation, note, &id);
}

fn should_unfurl(
    chat: Option<&Chat>,
    known_contact: bool,
    link_previews: bool,
    allow_unknown: bool,
) -> bool {
    if !link_previews {
        return false;
    }
    if chat.is_some_and(|c| bugle::place(c.status) == bugle::Place::Request) {
        return false;
    }
    known_contact || allow_unknown
}

fn is_known_contact(account: &Account, chat: Option<&Chat>, outgoing: bool) -> bool {
    if outgoing {
        return true;
    }
    let Some(chat) = chat else {
        return false;
    };
    if !chat.group {
        // A saved contact has a display name that is not just their raw phone number.
        if !chat.title.is_empty() && !looks_like_number(&chat.title) && !bugle::is_alphanumeric_sender(peer_number_raw(chat).unwrap_or("")) {
            return true;
        }
        let peer_num = peer_number_raw(chat).map(digits_only).unwrap_or_default();
        if !peer_num.is_empty() {
            let contacts = account
                .contacts
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if contacts.iter().any(|c| digits_only(&c.number) == peer_num) {
                return true;
            }
        }
        return false;
    }
    true
}

/// Where the links are kept that an earlier run looked up and whose page said it has no preview.
const UNFURL_NOTE: &str = "messages-unfurls";

/// The cache as an earlier run left it. Only pages without a preview are in it: one with a
/// preview keeps that on its message, and a lookup that failed is not kept, so the next run
/// asks for that page again.
fn load_unfurls(ctx: &Context) -> crate::unfurl::Cache {
    ctx.note(UNFURL_NOTE)
        .map(|kept| crate::unfurl::Cache::read(&kept))
        .unwrap_or_default()
}

fn maybe_unfurl(account: &Account, conversation: &str, message_id: &str, text: &str, outgoing: bool) {
    let Some(url) = crate::unfurl::extract_url(text) else {
        return;
    };
    let chat = account
        .chats
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(conversation)
        .cloned();
    let settings = account.ctx.hub.settings();
    let link_previews = settings.on(protocol::settings::LINK_PREVIEWS);
    let allow_unknown = settings.on(protocol::settings::LINK_PREVIEWS_UNKNOWN);
    let known = is_known_contact(account, chat.as_ref(), outgoing);
    if !should_unfurl(chat.as_ref(), known, link_previews, allow_unknown) {
        return;
    }
    // Looked up before, on this or an earlier run, and there is no preview to show.
    if account
        .unfurls
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(&url)
        .is_some_and(|found| found.has_no_preview())
    {
        return;
    }
    let ctx = account.ctx.clone();
    let unfurls = account.unfurls.clone();
    let conversation = conversation.to_owned();
    let message_id = message_id.to_owned();
    // The link is the job's place in the queue, and the job holds it too.
    let link = url.clone();
    account.unfurl_queue.add(&url, Box::new(move || {
        // A signed-out account has no message left to show a preview on, so its page is not asked for.
        if ctx.stopped() {
            return;
        }
        let (found, changed) = crate::unfurl::fetch_with_cache(&link, &unfurls);
        if changed {
            let kept = unfurls
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .kept();
            // A page takes its time, and the user may sign out meanwhile. The note goes in
            // through the write that looks at the stop flag with the store held, so a thread
            // that wakes after sign-out does not put the account's data back.
            let _ = ctx.write_while_running(|store| store.set_name(&ctx.account, UNFURL_NOTE, &kept));
        }
        let preview = match found {
            crate::unfurl::Looked::Preview(preview) => preview,
            _ => return,
        };
        if let Ok(Some(mut stored)) = ctx.stored_message(&conversation, &message_id) {
            // The message may have been edited while the link waited, to a text without it.
            if stored.previews.is_empty() && stored.text.contains(&link) {
                stored.previews.push(preview);
                let _ = ctx.message(&conversation, &stored);
            }
        }
    }));
}

fn message(account: &Account, note: &bugle::Note, page: &[bugle::Note]) -> Message {
    let outgoing = note.outgoing || note.author == account.me;
    let name = if outgoing {
        account.name.clone()
    } else if note.name.is_empty() {
        "Messages".into()
    } else {
        note.name.clone()
    };
    let author = if outgoing {
        account.me.as_str()
    } else {
        note.author.as_str()
    };
    let mut message = Message::plain(
        note.id.clone(),
        name,
        note.text.clone(),
        note.sent,
        outgoing,
    );
    message.sender.id = author.to_owned();
    message.edited = note.edited;
    message.edited_at = note.edited_at;
    message.starred = note.starred;
    if let Some(sim_id) = note.sim.as_deref() {
        message.sent_via = Some(sim_label(account, sim_id));
    }
    if !note.reply.is_empty() {
        message.reply_to = Some(quoted(account, &note.conversation, &note.reply, page));
    }
    if let Some(loc) = &note.location {
        message.card = Some(Box::new(location_card(loc)));
    }
    let mut shown = Vec::new();
    for (index, piece) in note.pieces.iter().enumerate() {
        if piece.inline.is_empty() && piece.media_id.is_empty() {
            continue;
        }
        let id = format!("messages:{}:{index}", note.id);
        let mut file = MediaFile::new(id.clone(), kind_of(&piece.mime));
        file.width = piece.width;
        file.height = piece.height;
        file.bytes = if piece.size == 0 {
            piece.inline.len() as u64
        } else {
            piece.size
        };
        // Field 7 is the only inline bytes the layout has. On a video they are a poster when
        // they are a still, and the video itself stays on the media id. They are not a poster
        // when they are the video.
        let still = piece.mime.starts_with("video/") && image_type(&piece.inline).is_some();
        let mut thumb = None;
        if still {
            if let Some(poster_mime) = image_type(&piece.inline) {
                let mut poster = MediaFile::new(format!("{id}:thumb"), kind_of(poster_mime));
                poster.bytes = piece.inline.len() as u64;
                if let Some(path) = land(account, &poster, &piece.inline) {
                    poster.path = Some(path);
                    thumb = Some(poster);
                }
            }
            if !piece.media_id.is_empty() {
                remember_held(account, &id, piece, &note.conversation, &note.id);
            }
        } else if !piece.inline.is_empty() {
            if let Some(path) = land(account, &file, &piece.inline) {
                file.path = Some(path);
                file.bytes = piece.inline.len() as u64;
            }
            if message.card.is_none() && is_vcard(&piece.mime, &piece.name) {
                if let Some(vc) = parse_vcard(&piece.inline) {
                    message.card = Some(Box::new(vcard_card(&vc)));
                }
            }
        } else if !piece.media_id.is_empty() {
            remember_held(account, &id, piece, &note.conversation, &note.id);
        }
        let label = if !piece.name.is_empty() {
            piece.name.clone()
        } else if piece.mime.starts_with("video/") {
            "Video".into()
        } else {
            "File".into()
        };
        let described = if still { &[][..] } else { piece.inline.as_slice() };
        let (duration, waveform) = facts(&piece.mime, described);
        shown.push(Attachment {
            alt: String::new(),
            name: label,
            file,
            thumb,
            preview: None,
            mime: piece.mime.clone(),
            duration,
            spoiler: false,
            sticker: false,
            waveform,
            round: false,
            view_once: false,
            sticker_set: String::new(),
            page: String::new(),
            transcription: None,
            transcript: None,
            variants: Vec::new(),
        });
    }
    message.attachments = shown;
    message.reactions = note
        .reactions
        .iter()
        .enumerate()
        .map(|(idx, mark)| {
            let file = mark.media.as_ref().and_then(|piece| {
                if piece.inline.is_empty() && piece.media_id.is_empty() {
                    return None;
                }
                let id = format!("messages:{}:react:{idx}", note.id);
                let mut mf = MediaFile::new(id.clone(), MediaKind::Emoji);
                mf.width = piece.width;
                mf.height = piece.height;
                mf.bytes = if piece.size == 0 {
                    piece.inline.len() as u64
                } else {
                    piece.size
                };
                if !piece.inline.is_empty() {
                    if let Some(path) = land(account, &mf, &piece.inline) {
                        mf.path = Some(path);
                        mf.bytes = piece.inline.len() as u64;
                    }
                } else if !piece.media_id.is_empty() {
                    remember_held(account, &id, piece, &note.conversation, &note.id);
                }
                Some(mf)
            });
            Reaction {
                emoji: mark.emoji.clone(),
                file,
                count: mark.who.len().max(1) as u32,
                mine: mark.who.iter().any(|who| who == &account.me),
                // The phone names the participants who reacted, as the sender ids do.
                who: mark.who.iter().take(protocol::REACTION_REACTORS).cloned().collect(),
                ..Reaction::default()
            }
        })
        .collect();
    if message.attachments.is_empty() && note.file {
        message.kind = MessageKind::Unsupported {
            link: format!(
                "https://messages.google.com/web/conversations/{}",
                note.conversation
            ),
        };
        if message.text.is_empty() {
            message.text = "File".into();
        }
    }
    message
}

/// The one line a reply shows. The store has the sender and the snippet. A message on the same
/// page that is not stored yet is read from that page, so a quote is not blank until a reload.
fn quoted(account: &Account, conversation: &str, id: &str, page: &[bugle::Note]) -> ReplyTo {
    if let Some(stored) = account.ctx.stored_message(conversation, id).ok().flatten() {
        let person = (!stored.sender.id.is_empty()).then(|| account.ctx.key(&stored.sender.id));
        return ReplyTo {
            snippet: if stored.deleted {
                String::new()
            } else {
                stored.text.chars().take(120).collect()
            },
            id: stored.id,
            sender: stored.sender.name,
            person,
            deleted: stored.deleted,
            thumb: None,
            story: false,
        };
    }
    if let Some(note) = page.iter().find(|note| note.id == id && note.phones.is_none()) {
        let outgoing = note.outgoing || note.author == account.me;
        let sender = if outgoing {
            account.name.clone()
        } else {
            note.name.clone()
        };
        let person_id = if outgoing { account.me.as_str() } else { note.author.as_str() };
        return ReplyTo {
            id: id.to_owned(),
            sender,
            snippet: note.text.chars().take(120).collect(),
            person: (!person_id.is_empty()).then(|| account.ctx.key(person_id)),
            deleted: false,
            thumb: None,
            story: false,
        };
    }
    ReplyTo {
        id: id.to_owned(),
        sender: String::new(),
        snippet: String::new(),
        person: None,
        deleted: false,
        thumb: None,
        story: false,
    }
}

fn kind_of(mime: &str) -> MediaKind {
    if mime == "image/gif" {
        MediaKind::Gif
    } else if mime.starts_with("image/") {
        MediaKind::Image
    } else if mime.starts_with("video/") {
        MediaKind::Video
    } else if mime.starts_with("audio/") {
        MediaKind::Audio
    } else {
        MediaKind::File
    }
}

fn remember_held(account: &Account, id: &str, piece: &bugle::Piece, conversation: &str, message: &str) {
    account
        .held
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(
            id.to_owned(),
            Held {
                media_id: piece.media_id.clone(),
                key: piece.key.clone(),
                conversation: conversation.to_owned(),
                message: message.to_owned(),
                action: piece.action_id.clone(),
                mime: piece.mime.clone(),
                name: piece.name.clone(),
            },
        );
}

fn coord(value: f64) -> String {
    let text = format!("{value:.6}");
    let trimmed = text.trim_end_matches('0').trim_end_matches('.');
    if trimmed.is_empty() || trimmed == "-" {
        "0".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn location_card(loc: &bugle::Location) -> protocol::Card {
    let geo = format!("geo:{},{}", coord(loc.lat), coord(loc.lng));
    let title = if loc.label.is_empty() {
        "Location".to_owned()
    } else {
        loc.label.clone()
    };
    let text = if loc.address.is_empty() {
        geo
    } else {
        format!("{}\n{geo}", loc.address)
    };
    protocol::Card {
        title,
        text,
        fields: vec![
            ("Latitude".to_owned(), coord(loc.lat)),
            ("Longitude".to_owned(), coord(loc.lng)),
        ],
        footer: "Open in Maps".to_owned(),
        color: None,
        sponsored: false,
        ..protocol::Card::default()
    }
}

pub(crate) fn mask_phone(phone: &str) -> String {
    let code = if phone.starts_with('+') {
        match phone.find(|ch: char| ch.is_whitespace() || ch == '-') {
            Some(sep) if sep <= 4 && phone[1..sep].chars().all(|c| c.is_ascii_digit()) => sep,
            _ => 0,
        }
    } else {
        0
    };
    let digits = phone
        .char_indices()
        .filter(|(ix, ch)| *ix >= code && ch.is_ascii_digit())
        .count();
    let mut seen = 0;
    phone
        .char_indices()
        .map(|(ix, ch)| {
            if !ch.is_ascii_digit() || ix < code {
                return ch;
            }
            seen += 1;
            if seen + 2 > digits {
                ch
            } else {
                '•'
            }
        })
        .collect()
}

fn is_vcard(mime: &str, name: &str) -> bool {
    let mime = mime.to_ascii_lowercase();
    mime.contains("vcard") || name.to_ascii_lowercase().ends_with(".vcf")
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct VCard {
    name: String,
    org: String,
    phones: Vec<String>,
    emails: Vec<String>,
}

fn parse_vcard(bytes: &[u8]) -> Option<VCard> {
    let raw = std::str::from_utf8(bytes).ok()?;
    let mut unfolded = Vec::<String>::new();
    for line in raw.lines() {
        let line = line.trim_end_matches('\r');
        if let Some(rest) = line.strip_prefix(' ').or_else(|| line.strip_prefix('\t')) {
            if let Some(last) = unfolded.last_mut() {
                last.push_str(rest);
                continue;
            }
        }
        unfolded.push(line.to_owned());
    }
    if !unfolded
        .iter()
        .any(|line| line.trim().eq_ignore_ascii_case("BEGIN:VCARD"))
    {
        return None;
    }
    let mut card = VCard::default();
    let mut fallback_name = String::new();
    for line in unfolded {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let prop = key.split(';').next().unwrap_or("").trim().to_ascii_uppercase();
        let val = value.trim();
        if val.is_empty() {
            continue;
        }
        match prop.as_str() {
            "FN" if card.name.is_empty() => card.name = val.to_owned(),
            "N" if fallback_name.is_empty() => {
                let parts: Vec<&str> = val.split(';').collect();
                let last = parts.first().copied().unwrap_or("").trim();
                let first = parts.get(1).copied().unwrap_or("").trim();
                let joined = format!("{first} {last}").trim().to_owned();
                if !joined.is_empty() {
                    fallback_name = joined;
                }
            }
            "ORG" if card.org.is_empty() => {
                card.org = val.split(';').next().unwrap_or(val).trim().to_owned();
            }
            "TEL" => {
                let clean = val.strip_prefix("tel:").unwrap_or(val).trim().to_owned();
                if !clean.is_empty() && !card.phones.contains(&clean) {
                    card.phones.push(clean);
                }
            }
            "EMAIL" => {
                let clean = val.to_owned();
                if !card.emails.contains(&clean) {
                    card.emails.push(clean);
                }
            }
            _ => {}
        }
    }
    if card.name.is_empty() {
        card.name = fallback_name;
    }
    if card.name.is_empty() && card.phones.is_empty() && card.emails.is_empty() {
        return None;
    }
    Some(card)
}

fn vcard_card(vcard: &VCard) -> protocol::Card {
    let mut fields = Vec::new();
    for phone in &vcard.phones {
        fields.push(("Phone".to_owned(), mask_phone(phone)));
    }
    for email in &vcard.emails {
        fields.push(("Email".to_owned(), email.clone()));
    }
    protocol::Card {
        title: if vcard.name.is_empty() {
            "Contact".to_owned()
        } else {
            vcard.name.clone()
        },
        text: vcard.org.clone(),
        fields,
        footer: "Contact card".to_owned(),
        color: None,
        sponsored: false,
        ..protocol::Card::default()
    }
}

/// A JPEG or PNG, which is the only still a video's inline bytes can be. The layout has no
/// separate poster field.
fn image_type(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        Some("image/jpeg")
    } else {
        None
    }
}

/// Length in seconds, and a voice note's bars. Empty bars mean it is not a voice note.
fn facts(mime: &str, bytes: &[u8]) -> (u32, Vec<u8>) {
    if mime.starts_with("audio/") {
        if let Some(voice) = amr_voice(bytes) {
            return voice;
        }
    }
    if mime.starts_with("video/") || mime == "audio/mp4" {
        if let Some(seconds) = mp4_seconds(bytes) {
            return (seconds, Vec::new());
        }
    }
    (0, Vec::new())
}

/// An ISO mp4 `mvhd` box: timescale and duration. Nothing else in the file is read.
fn mp4_seconds(bytes: &[u8]) -> Option<u32> {
    let at = bytes.windows(4).position(|mark| mark == b"mvhd")?;
    let rest = bytes.get(at + 4..)?;
    let version = *rest.first()?;
    let (scale, ticks) = if version == 1 {
        let scale = u32::from_be_bytes(rest.get(20..24)?.try_into().ok()?);
        let ticks = u64::from_be_bytes(rest.get(24..32)?.try_into().ok()?);
        (scale, ticks)
    } else {
        let scale = u32::from_be_bytes(rest.get(12..16)?.try_into().ok()?);
        let ticks = u64::from(u32::from_be_bytes(rest.get(16..20)?.try_into().ok()?));
        (scale, ticks)
    };
    if scale == 0 {
        return None;
    }
    u32::try_from(ticks / u64::from(scale)).ok()
}

/// AMR-NB (`#!AMR\n`) or AMR-WB (`#!AMR-WB\n`). Each frame is 20 ms. Sizes include the header
/// byte (RFC 4867). The bars are the loudness of each frame, folded to the waveform limit.
fn amr_voice(bytes: &[u8]) -> Option<(u32, Vec<u8>)> {
    const NB: &[u8] = b"#!AMR\n";
    const WB: &[u8] = b"#!AMR-WB\n";
    const NB_SIZES: [usize; 16] = [13, 14, 16, 18, 20, 21, 27, 32, 6, 1, 1, 1, 1, 1, 1, 1];
    const WB_SIZES: [usize; 16] = [18, 24, 33, 37, 41, 47, 51, 59, 61, 6, 1, 1, 1, 1, 1, 1];
    let (payload, sizes) = if let Some(rest) = bytes.strip_prefix(WB) {
        (rest, WB_SIZES)
    } else {
        (bytes.strip_prefix(NB)?, NB_SIZES)
    };
    let mut at = 0;
    let mut frames = 0u32;
    let mut loud = Vec::new();
    while at < payload.len() {
        let toc = *payload.get(at)?;
        let size = sizes[((toc >> 3) & 0x0f) as usize];
        if size == 0 || at + size > payload.len() {
            break;
        }
        let body = &payload[at + 1..at + size];
        let energy = body.iter().fold(0u32, |sum, byte| sum + u32::from(*byte))
            / u32::try_from(body.len().max(1)).unwrap_or(1);
        loud.push(u8::try_from(energy.min(255)).unwrap_or(255));
        at += size;
        frames += 1;
    }
    if frames == 0 {
        return None;
    }
    Some((frames.saturating_mul(20) / 1000, fold_bars(&loud)))
}

fn fold_bars(loud: &[u8]) -> Vec<u8> {
    if loud.len() <= protocol::WAVEFORM_LIMIT {
        return loud.to_vec();
    }
    let bars = protocol::WAVEFORM_LIMIT;
    (0..bars)
        .map(|index| {
            let start = index * loud.len() / bars;
            let end = ((index + 1) * loud.len() / bars).max(start + 1);
            let chunk = &loud[start..end.min(loud.len())];
            let sum = chunk.iter().fold(0u32, |sum, byte| sum + u32::from(*byte));
            u8::try_from(sum / u32::try_from(chunk.len().max(1)).unwrap_or(1)).unwrap_or(255)
        })
        .collect()
}

/// Two seconds, timescale 1000. Enough of an `mvhd` for [`mp4_seconds`].
fn clip_bytes() -> Vec<u8> {
    let mut bytes = b"mvhd".to_vec();
    bytes.extend_from_slice(&[0, 0, 0, 0]);
    bytes.extend_from_slice(&[0; 8]);
    bytes.extend_from_slice(&1000u32.to_be_bytes());
    bytes.extend_from_slice(&2000u32.to_be_bytes());
    bytes
}

/// One second of AMR-NB, fifty frames of 20 ms.
fn voice_bytes() -> Vec<u8> {
    let mut bytes = b"#!AMR\n".to_vec();
    for _ in 0..50 {
        let mut frame = vec![0u8; 13];
        frame[1] = 80;
        bytes.extend_from_slice(&frame);
    }
    bytes
}

fn media_root() -> std::path::PathBuf {
    protocol::support_dir().join("media")
}

/// Writes opened bytes where the cache keeps them. The address is a name; nothing fetches it.
fn land(account: &Account, file: &MediaFile, bytes: &[u8]) -> Option<String> {
    let ctx = &account.ctx;
    let path = blobs::path_of(&media_root(), &ctx.account, &file.id);
    let part = path.with_extension("part");
    std::fs::create_dir_all(blobs::dir_under(&media_root(), &ctx.account)).ok()?;
    std::fs::write(&part, bytes).ok()?;
    std::fs::rename(&part, &path).ok()?;
    let address = format!("messages://file/{}", file.id);
    let mut store = ctx.hub.store();
    store
        .register_media(&ctx.account, &[(file.clone(), address)])
        .ok()?;
    let landed = store
        .media_landed(
            &ctx.account,
            &file.id,
            &path.to_string_lossy(),
            bytes.len() as u64,
            crate::hub::now(),
        )
        .ok()??;
    drop(store);
    ctx.hub.changed(Change::Media {
        account: ctx.account.clone(),
        file: landed,
    });
    Some(path.to_string_lossy().into_owned())
}

/// Copies the file the user picked. The plaintext is not held in one buffer.
fn land_copy(account: &Account, file: &MediaFile, from: &std::path::Path, bytes: u64) -> Option<String> {
    let ctx = &account.ctx;
    let path = blobs::path_of(&media_root(), &ctx.account, &file.id);
    let part = path.with_extension("part");
    std::fs::create_dir_all(blobs::dir_under(&media_root(), &ctx.account)).ok()?;
    std::fs::copy(from, &part).ok()?;
    std::fs::rename(&part, &path).ok()?;
    let address = format!("messages://file/{}", file.id);
    let mut store = ctx.hub.store();
    store
        .register_media(&ctx.account, &[(file.clone(), address)])
        .ok()?;
    let landed = store
        .media_landed(
            &ctx.account,
            &file.id,
            &path.to_string_lossy(),
            bytes,
            crate::hub::now(),
        )
        .ok()??;
    drop(store);
    ctx.hub.changed(Change::Media {
        account: ctx.account.clone(),
        file: landed,
    });
    Some(path.to_string_lossy().into_owned())
}

fn wanted(account: &Account, ids: &[String]) {
    for id in ids {
        let held = account
            .held
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(id)
            .map(|held| Held {
                media_id: held.media_id.clone(),
                key: held.key.clone(),
                conversation: held.conversation.clone(),
                message: held.message.clone(),
                action: held.action.clone(),
                mime: held.mime.clone(),
                name: held.name.clone(),
            });
        let Some(held) = held else {
            continue;
        };
        match account
            .drive
            .fetch(&held.media_id, &held.key, &held.message, &held.action)
        {
            Ok(bytes) => {
                let mut file = MediaFile::new(id.clone(), kind_of(&held.mime));
                file.bytes = bytes.len() as u64;
                let _ = land(account, &file, &bytes);
                if is_vcard(&held.mime, &held.name) {
                    if let Some(vc) = parse_vcard(&bytes) {
                        if let Ok(Some(mut stored)) =
                            account.ctx.stored_message(&held.conversation, &held.message)
                        {
                            if stored.card.is_none() {
                                stored.card = Some(Box::new(vcard_card(&vc)));
                                let _ = account.ctx.message(&held.conversation, &stored);
                            }
                        }
                    }
                }
            }
            Err(why) => {
                let file = MediaFile::new(id.clone(), kind_of(&held.mime));
                let mut store = account.ctx.hub.store();
                let _ = store.register_media(
                    &account.ctx.account,
                    &[(file, format!("messages://file/{id}"))],
                );
                if let Ok(Some(file)) = store.media_failed(&account.ctx.account, id, &why) {
                    drop(store);
                    account.ctx.hub.changed(Change::Media {
                        account: account.ctx.account.clone(),
                        file,
                    });
                }
            }
        }
    }
}

/// The pictures of the people whose chats are on screen (rows, people, the open conversation):
/// each asked of the phone once a connection, together, off the command thread since the phone
/// may be slow to answer. What lands is the person's avatar and, for 1:1 chats, the row's avatar.
/// When a group conversation is open, its participants' thumbnails are requested too.
fn pictures(account: &Arc<Account>, watching: &protocol::Watching) {
    let on_screen = watching.rows.iter().chain(&watching.people).chain(&watching.conversation);
    let ours: Vec<String> = on_screen.filter(|key| key.account() == account.ctx.account).map(|key| key.id.clone()).collect();
    let open_group: Option<String> = watching
        .conversation
        .as_ref()
        .filter(|key| key.account() == account.ctx.account)
        .map(|key| key.id.clone());
    let wanted: Vec<(Option<String>, String)> = {
        let peers = account.peers.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let chats = account.chats.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut pictured = account.pictured.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut wanted = Vec::new();
        for id in ours {
            if let Some(peer) = peers.get(&id) {
                if wanted.len() < PICTURES && pictured.insert(peer.clone()) {
                    wanted.push((Some(id), peer.clone()));
                }
            } else if let Some(conv_id) = peers.iter().find_map(|(c, p)| (p == &id).then(|| c.clone())) {
                if wanted.len() < PICTURES && pictured.insert(id.clone()) {
                    wanted.push((Some(conv_id), id));
                }
            }
        }
        if let Some(group_id) = open_group {
            if let Some(chat) = chats.get(&group_id).filter(|c| c.group) {
                for p in &chat.participants {
                    if !p.is_me && !p.id.is_empty() && wanted.len() < PICTURES && pictured.insert(p.id.clone()) {
                        let direct = peers.iter().find_map(|(c, peer)| (peer == &p.id).then(|| c.clone()));
                        wanted.push((direct, p.id.clone()));
                    }
                }
            }
        }
        wanted
    };
    if wanted.is_empty() {
        return;
    }
    let account = account.clone();
    let spawned = std::thread::Builder::new().name("messages-pictures".into()).spawn(move || {
        let participants: Vec<String> = wanted.iter().map(|(_, peer)| peer.clone()).collect();
        let pictures = match account.drive.thumbnails(&participants) {
            Ok(pictures) => pictures,
            Err(why) => {
                // A quiet phone is asked again when it answers. Anything else waits for the
                // next connection: the participants stay in `pictured`.
                if phone_quiet(&why) {
                    {
                        let mut pictured = account
                            .pictured
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        for (_, peer) in &wanted {
                            pictured.remove(peer);
                        }
                    }
                    let retry_pairs: Vec<(String, String)> = wanted
                        .iter()
                        .filter_map(|(conv, peer)| conv.as_ref().map(|c| (c.clone(), peer.clone())))
                        .collect();
                    remember_pictures(&account, &retry_pairs);
                }
                return tracing::warn!("chatd: Messages: pictures: {why}");
            }
        };
        for (participant, bytes) in pictures {
            // A new picture is a new id, so the shell never draws the old one in its place.
            let id = format!("messages:avatar:{participant}:{:016x}", blobs::fnv_bytes(&bytes));
            let file = MediaFile::new(id.clone(), MediaKind::Avatar);
            if account.ctx.landed(&file, &format!("messages://avatar/{participant}"), &bytes).is_none() {
                continue;
            }
            let _ = account.ctx.avatar(&participant, &id);
            for (conversation, _) in wanted.iter().filter(|(_, peer)| *peer == participant) {
                if let Some(conversation) = conversation {
                    if conversation != &participant {
                        let _ = account.ctx.avatar(conversation, &id);
                    }
                }
            }
        }
    });
    if let Err(err) = spawned {
        tracing::warn!("chatd: Messages: {err}");
    }
}

fn offline(ctx: &Context, command: Command) {
    let why = "Messages is offline. Keep your phone online.".to_owned();
    match command {
        Command::Send {
            conversation_id,
            client_id,
            ..
        }
        | Command::SendWith {
            conversation_id,
            client_id,
            ..
        } => {
            ctx.sent(&conversation_id, &client_id, Err(why));
        }
        Command::React { reply, .. } => drop(reply.send(Err(Refusal::Refused(why)))),
        Command::ReactionRules { reply, .. } => drop(reply.send(Ok(reaction_rules()))),
        other => other.unsupported(ctx),
    }
}

fn spawn_file_send(
    account: &Arc<Account>,
    conversation_id: String,
    client_id: String,
    text: String,
    reply_to: Option<String>,
    with: protocol::Outgoing,
) {
    let ctx = &account.ctx;
    let sim = with.send_as.clone();
    warn_mms(account, &conversation_id, &client_id, &with.files);
    let reply = carried_reply(account, &conversation_id, reply_to);
    let voice = with.voice.clone();
    let account = Arc::clone(account);
    let conversation = conversation_id.clone();
    let cid = client_id.clone();
    let caption = text;
    upload::spawn(
        ctx,
        &conversation_id,
        &client_id,
        &with.files,
        move |upload| {
            crate::sendtime::run(&cid, || {
                deliver_files(
                    &account,
                    upload,
                    &conversation,
                    &cid,
                    &caption,
                    reply.as_deref(),
                    voice.as_ref(),
                    sim.as_deref(),
                )
            })
        },
    );
}

fn serve_send(account: &Arc<Account>, command: Command) {
    let ctx = &account.ctx;
    match command {
        Command::Send {
            conversation_id,
            client_id,
            text,
            reply_to,
        } => {
            // If this client_id was scheduled locally, treat a direct Send as "send now", unless
            // its time passed long ago: that one fails, the same as when the schedule finds it.
            let scheduled = take_scheduled(account, &conversation_id, &client_id);
            if let Some(item) = scheduled.as_ref().filter(|item| missed(item.at, clock_now())) {
                fail_missed(ctx, item);
                return;
            }
            // A waiting row with no client id was not written on this computer: the phone
            // scheduled it and sends it itself. Sending it from here would send it twice, so the
            // phone's own copy of the row is read back instead.
            let phones = scheduled.is_none()
                && ctx.stored_message(&conversation_id, &client_id).ok().flatten().is_some_and(|row| row.client_id.is_none());
            if phones {
                backfill(account, &conversation_id);
                return;
            }
            let sim = scheduled.and_then(|s| s.sim);
            post_text(account, &conversation_id, &client_id, text, reply_to, sim);
        }
        Command::SendWith {
            conversation_id,
            client_id,
            text,
            reply_to,
            with,
        } => {
            let sim = with.send_as.clone();
            if let Some(at) = with.schedule {
                if !with.files.is_empty() {
                    ctx.sent(
                        &conversation_id,
                        &client_id,
                        Err("Messages schedules text only, not files.".into()),
                    );
                } else {
                    schedule_text(account, &conversation_id, &client_id, text, reply_to, sim, at);
                }
            } else if with.files.is_empty() {
                post_text(account, &conversation_id, &client_id, text, reply_to, sim);
            } else {
                spawn_file_send(account, conversation_id, client_id, text, reply_to, *with);
            }
        }
        other => serve(account, other),
    }
}

fn serve(account: &Arc<Account>, command: Command) {
    let ctx = &account.ctx;
    match command {
        Command::Backfill(id) | Command::Warm(id) => backfill(account, &id),
        Command::History { conversation_id, before } => older(account, &conversation_id, &before),
        Command::HistoryAfter { conversation_id, after } => later(account, &conversation_id, &after),
        Command::HistoryAround { conversation_id, around } => surround(account, &conversation_id, &around),
        Command::MarkRead {
            conversation_id,
            message_id,
        } => {
            if let Err(why) = account.drive.mark_read(&conversation_id, &message_id) {
                tracing::warn!("chatd: Messages: {why}");
            }
        }
        Command::Send { .. } | Command::SendWith { .. } => {
            serve_send(account, command);
        }
        Command::OpenHome => {
            account.wake_send();
            account.wake_bg();
        }
        Command::CancelSend {
            conversation_id,
            client_id,
        } => {
            upload::cancel(&ctx.account, &client_id);
            let mut queued = take_scheduled(account, &conversation_id, &client_id).is_some();
            phone(account).queue.retain(|held| {
                let drop = held.conversation == conversation_id && held.client_id == client_id;
                queued |= drop;
                !drop
            });
            if queued {
                ctx.sent(&conversation_id, &client_id, Err("Cancelled".into()));
            }
        }
        Command::React {
            message_id,
            emoji,
            on,
            reply,
            ..
        } => {
            let answer = account
                .drive
                .react(&message_id, &emoji, on)
                .map_err(Refusal::Refused);
            let _ = reply.send(answer);
        }
        Command::Wanted { ids, .. } | Command::WantedSpan { ids, .. } => wanted(account, &ids),
        Command::Watch(watching) => pictures(account, &watching),
        Command::Typing { conversation_id, activity: _ } => {
            if bugle::shows_typing(carrier_of(account, &conversation_id)) {
                let _ = account.drive.typing(&conversation_id);
            }
        }
        // No edit request is sent: this adapter has no layout for one that the phone is known
        // to accept, and an edit must never leave this computer unsealed. Edits made on a phone
        // are still shown.
        Command::Edit { reply, .. } => {
            let _ = reply.send(Err(Refusal::Refused(
                "Google Messages can't edit a message from this computer. Edit it on your phone.".into(),
            )));
        }
        Command::StarMessage {
            conversation_id,
            message_id,
            starred,
            reply,
        } => {
            let answer = star_message(account, &conversation_id, &message_id, starred);
            let _ = reply.send(answer);
        }
        Command::Pinned {
            conversation_id,
            reply,
        } => {
            let answer = account
                .ctx
                .hub
                .store()
                .starred_messages(
                    &account.ctx.account,
                    Some(&conversation_id),
                    protocol::PINNED_LIMIT as u32,
                )
                .map_err(|err| Refusal::Refused(err.to_string()));
            let _ = reply.send(answer);
        }
        Command::Delete {
            conversation_id,
            message_id,
            scope,
            reply,
        } => {
            if take_scheduled(account, &conversation_id, &message_id).is_some() {
                let _ = ctx.deleted(&conversation_id, &message_id);
                let _ = reply.send(Ok(()));
                return;
            }
            let answer = if scope == protocol::DeleteScope::Everyone {
                Err(Refusal::Refused("Google Messages can only delete messages for you.".to_owned()))
            } else {
                let res = account.drive.delete_message(&message_id).map_err(Refusal::Refused);
                if res.is_ok() {
                    let _ = ctx.deleted(&conversation_id, &message_id);
                }
                res
            };
            let _ = reply.send(answer);
        }
        // Leave stays unsupported. Deleting removes the whole chat on the phone, a group as well,
        // so it is only served as the confirmed "Delete chat". The phone has no clear-only request.
        Command::ClearHistory { conversation_id, delete_chat, reply, .. } => {
            let answer = if delete_chat {
                account.drive.delete_conversation(&conversation_id).map_err(Refusal::Refused)
            } else {
                Err(Refusal::Refused("Google Messages can only delete the whole conversation.".into()))
            };
            if answer.is_ok() {
                let _ = ctx.conversation_gone(&conversation_id);
                // The phone may give a later chat this id; that one is read from its start.
                ctx.set_note(&filled_note(&conversation_id), "");
            }
            let _ = reply.send(answer);
        }
        Command::SearchShared {
            conversation_id,
            kind,
            before,
            limit,
            reply,
        } => drop(reply.send(shared(account, &conversation_id, kind, before.as_deref(), limit))),
        Command::ReactionRules { reply, .. } => drop(reply.send(Ok(reaction_rules()))),
        Command::Relate {
            person_id,
            action,
            reply,
        } => {
            let answer = match action {
                // The phone blocks a conversation, and a person is named by their participant id.
                RelateAction::Block => match direct_with(account, &person_id) {
                    Some(chat) => account.drive.block(&chat).map(|_| file_as(account, &chat, 6)),
                    None => Err("Messages blocks a conversation. Open one with them first.".into()),
                },
                _ => Err("Messages cannot do that.".into()),
            };
            let _ = reply.send(answer.map_err(Refusal::Refused));
        }
        Command::Members {
            conversation_id,
            offset,
            limit,
            reply,
        } => {
            let _ = reply.send(members(account, &conversation_id, offset, limit));
        }
        Command::Profile { person_id, reply } => {
            let _ = reply.send(profile(account, &person_id));
        }
        Command::StartDirect { person_id, reply } => {
            let _ = reply.send(start_direct(account, &person_id));
        }
        Command::CreateGroup {
            members,
            name,
            reply,
        } => {
            let _ = reply.send(create_group(account, &members, name.as_deref()));
        }
        // The window's own sheet sends this one, as it does for every other network.
        Command::StartGroup { people, title, reply } => {
            let _ = reply.send(create_group(account, &people, title.as_deref()));
        }
        Command::GroupTransport { members, reply } => {
            let _ = reply.send(group_transport(account, &members));
        }
        Command::SearchPeople(query) => search_people(account, &query),
        Command::ConversationInfo {
            conversation_id,
            reply,
        } => {
            let _ = reply.send(conversation_info(account, &conversation_id));
        }
        Command::Handoff { conversation_id, reply } => {
            let url = account
                .chats
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .get(&conversation_id)
                .and_then(peer_phone)
                .map(|number| format!("tel:{number}"));
            let _ = reply.send(url.ok_or(Refusal::Unsupported));
        }
        Command::SignOut(reply) => {
            // Signed out here whatever the phone said. When it could not be asked to drop this
            // computer, the answer says so for the person: the phone may still list it.
            let unpaired = account.drive.unpair().map_err(|why| {
                tracing::warn!("chatd: Messages: {why}");
                still_listed()
            });
            account.drive.close();
            let _ = reply.send(unpaired);
        }
        Command::SetMute {
            conversation_id,
            notify,
            until: _,
            reply,
        } => {
            let answer = account
                .ctx
                .muted(&conversation_id, quiet(notify))
                .map_err(|err| Refusal::Refused(err.to_string()));
            let _ = reply.send(answer);
        }
        other => other.unsupported(ctx),
    }
}

/// The one-to-one chat with this person, by its own id or the other side's participant id.
fn direct_with(account: &Account, person_id: &str) -> Option<String> {
    account
        .chats
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .values()
        .find(|chat| !chat.group && (chat.id == person_id || chat.peer == person_id))
        .map(|chat| chat.id.clone())
}

fn star_message(
    account: &Account,
    conversation: &str,
    message_id: &str,
    starred: bool,
) -> Result<(), Refusal> {
    let Some(mut stored) = account.ctx.stored_message(conversation, message_id).ok().flatten() else {
        return Err(Refusal::Refused("Messages could not find that message.".into()));
    };
    let remote_id = phone_copy(account, message_id).unwrap_or_else(|| message_id.to_owned());
    account
        .drive
        .star_message(conversation, &remote_id, starred)
        .map_err(Refusal::Refused)?;
    stored.starred = starred;
    let _ = account.ctx.message(conversation, &stored);
    Ok(())
}

const MMS_GIF_WARN_BYTES: u64 = 1024 * 1024;
const MMS_GIF_WARNING: &str = "Large GIFs sent over MMS may be compressed or rejected by your carrier.";

fn warn_mms(account: &Account, conversation: &str, client_id: &str, files: &[protocol::OutgoingFile]) {
    if carrier_of(account, conversation) != 1 {
        return;
    }
    let large_gif = files.iter().any(|f| {
        let is_gif = f.name.to_ascii_lowercase().ends_with(".gif")
            || f.path.to_ascii_lowercase().ends_with(".gif");
        is_gif && std::fs::metadata(&f.path).is_ok_and(|m| m.len() > MMS_GIF_WARN_BYTES)
    });
    let text = if large_gif {
        MMS_GIF_WARNING
    } else {
        bugle::MMS_WARNING
    };
    let mut line = Message::plain(
        format!("mms-warn-{client_id}"),
        String::new(),
        text,
        crate::hub::now(),
        false,
    );
    line.kind = MessageKind::System;
    let _ = account.ctx.history(conversation, &[line]);
}

fn outgoing(account: &Account, id: String, text: String) -> Message {
    let mut message = Message::plain(id, account.name.clone(), text, crate::hub::now(), true);
    message.sender.id = account.me.clone();
    message
}

/// The second tick or the read mark, when the phone says one of my messages has it.
/// `id` is the shell's id when this computer asked for the copy, otherwise the phone's.
/// A delivered or read copy leaves the outbox even when this chat does not draw ticks.
fn receipt(account: &Account, conversation: &str, note: &bugle::Note, id: &str) {
    if !(note.outgoing || note.author == account.me) {
        return;
    }
    let mark = bugle::receipt(note.status);
    if bugle::shows_receipts(carrier_of(account, conversation)) {
        let _ = match mark {
            Some(bugle::Receipt::Delivered) => account.ctx.delivered(conversation, id),
            Some(bugle::Receipt::Read) => account.ctx.seen(conversation, id),
            None => Ok(()),
        };
    }
    if mark.is_some() {
        settle_map(&mut outbox_mut(account), id, note.status);
    }
}

fn file_limit() -> u32 {
    protocol::ATTACHMENTS_LIMIT as u32
}

fn send_failure(name: &str, why: String) -> String {
    if why == upload::CANCELLED {
        why
    } else {
        format!("{name} could not be sent: {why}")
    }
}

/// Maximum length (seconds) and size (bytes) for a voice message sent over SMS/MMS.
const MMS_VOICE_MAX_SECS: u32 = 60;
const MMS_VOICE_MAX_BYTES: u64 = 300 * 1024;
const MMS_VOICE_CAP_ERR: &str =
    "Voice messages in SMS/MMS chats are limited to 60 seconds (300 KB) so your carrier doesn't reject them.";

fn check_mms_voice_limit(carrier: u64, voice: Option<&protocol::VoiceNote>, bytes: u64) -> Result<(), String> {
    if carrier != 1 {
        return Ok(());
    }
    if let Some(note) = voice {
        if note.duration > MMS_VOICE_MAX_SECS * 1000 || bytes > MMS_VOICE_MAX_BYTES {
            return Err(MMS_VOICE_CAP_ERR.to_owned());
        }
    }
    Ok(())
}

/// Best-effort transcode of a recorded Ogg/Opus voice note via `ffmpeg` to AAC-in-M4A (RCS)
/// or AMR-NB (SMS/MMS) so Android Messages and MMS gateways accept and play it reliably.
/// Returns `None` if `ffmpeg` is unavailable or fails, in which case the original file is sent.
fn transcode_voice(src: &std::path::Path, is_sms: bool) -> Option<(std::path::PathBuf, String, &'static str)> {
    let ext = if is_sms { "amr" } else { "m4a" };
    let mime = if is_sms { "audio/amr" } else { "audio/mp4" };
    let stem = src.file_stem().and_then(|s| s.to_str()).unwrap_or("voice");
    let dst = src.with_file_name(format!("{stem}-transcoded.{ext}"));
    let mut cmd = std::process::Command::new("ffmpeg");
    cmd.args(["-y", "-loglevel", "error", "-i"])
        .arg(src);
    if is_sms {
        cmd.args(["-ar", "8000", "-ac", "1", "-c:a", "libopencore_amrnb", "-b:a", "12.2k"]);
    } else {
        cmd.args(["-c:a", "aac", "-b:a", "64k", "-movflags", "+faststart"]);
    }
    cmd.arg(&dst);
    protocol::launch::no_console(&mut cmd);
    let ok = cmd
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if ok && std::fs::metadata(&dst).is_ok_and(|m| m.len() > 0) {
        Some((dst, format!("{stem}.{ext}"), mime))
    } else {
        let _ = std::fs::remove_file(&dst);
        None
    }
}

struct Prepared {
    media_id: String,
    key: Vec<u8>,
    name: String,
    mime: &'static str,
    size: u64,
    path: std::path::PathBuf,
    temp_path: Option<std::path::PathBuf>,
    voice: bool,
    duration_secs: Option<u32>,
}

/// Seals and uploads each file, then asks the phone to send them as one message.
fn deliver_files(
    account: &Account,
    upload: &mut upload::Upload,
    conversation: &str,
    client_id: &str,
    caption: &str,
    reply: Option<&str>,
    voice: Option<&protocol::VoiceNote>,
    sim: Option<&str>,
) -> Result<Message, String> {
    let carrier = carrier_of(account, conversation);
    let staged: Vec<(String, u64, std::path::PathBuf)> = upload
        .files()
        .iter()
        .map(|source| (source.name.clone(), source.bytes, source.path.clone()))
        .collect();
    let voice_index = voice.and_then(|_| staged.len().checked_sub(1));
    let mut prepared = Vec::with_capacity(staged.len());
    for (at, (mut name, mut size, mut path)) in staged.into_iter().enumerate() {
        upload.check()?;
        let is_voice = voice_index == Some(at);
        if is_voice {
            check_mms_voice_limit(carrier, voice, size)?;
        }
        if size > bugle::FILE_CAP {
            return Err(format!(
                "{name} is larger than 100 MB, which tinyclient won't send through Messages."
            ));
        }
        let mut head = [0u8; 64];
        let n = std::fs::File::open(&path)
            .and_then(|mut file| std::io::Read::read(&mut file, &mut head))
            .unwrap_or(0);
        let mut mime = bugle::mime_of(&name, &head[..n]);
        let mut temp_path = None;
        if is_voice && (mime == "audio/ogg" || mime == "audio/opus") {
            if let Some((dst, new_name, new_mime)) = transcode_voice(&path, carrier == 1) {
                if let Ok(meta) = std::fs::metadata(&dst) {
                    size = meta.len();
                    name = new_name;
                    mime = new_mime;
                    path = dst.clone();
                    temp_path = Some(dst);
                }
            }
        }
        if is_voice {
            if let Err(err) = check_mms_voice_limit(carrier, voice, size) {
                if let Some(tmp) = temp_path {
                    let _ = std::fs::remove_file(tmp);
                }
                return Err(err);
            }
        }
        let mut key = [0u8; 32];
        getrandom::fill(&mut key).map_err(|_| "Messages could not make a media key.".to_owned())?;
        let mut packer = media::Packer::open(&key)?;
        if temp_path.is_some() {
            let mut file = std::fs::File::open(&path)
                .map_err(|err| send_failure(&name, err.to_string()))?;
            let mut buf = vec![0u8; media::CHUNK];
            loop {
                upload.check().map_err(|why| send_failure(&name, why))?;
                let read = std::io::Read::read(&mut file, &mut buf)
                    .map_err(|err| send_failure(&name, err.to_string()))?;
                if read == 0 {
                    break;
                }
                packer.push(&buf[..read]).map_err(|why| send_failure(&name, why))?;
            }
        } else {
            upload
                .parts(at, media::CHUNK, 0, |part| packer.push(part.bytes))
                .map_err(|why| send_failure(&name, why))?;
        }
        let packed = packer.finish().map_err(|why| send_failure(&name, why))?;
        upload.check().map_err(|why| send_failure(&name, why))?;
        let media_id = account
            .drive
            .upload_media(&packed, mime)
            .map_err(|why| send_failure(&name, why))?;
        let duration_secs = is_voice
            .then(|| voice.map(|v| ((v.duration + 999) / 1000).max(1)))
            .flatten();
        prepared.push(Prepared {
            media_id,
            key: key.to_vec(),
            name,
            mime,
            size,
            path,
            temp_path,
            voice: is_voice,
            duration_secs,
        });
    }
    upload.check()?;
    let parts: Vec<bugle::MediaPart<'_>> = prepared
        .iter()
        .map(|part| bugle::MediaPart {
            media_id: &part.media_id,
            key: &part.key,
            name: &part.name,
            mime: part.mime,
            size: part.size,
            voice: part.voice,
            duration_secs: part.duration_secs,
        })
        .collect();
    crate::sendtime::stage("upload");
    let sent = account
        .drive
        .send_media(conversation, caption, &parts, reply, sim, &mut |id| {
            keep_copy(account, client_id, id);
        });
    crate::sendtime::stage("wire");
    if let Err(ref why) = sent {
        for part in &prepared {
            if let Some(tmp) = &part.temp_path {
                let _ = std::fs::remove_file(tmp);
            }
        }
        if !phone_quiet(why) {
            forget(account, client_id);
        }
    }
    let id = sent?;
    let mut message = outgoing(account, client_id.to_owned(), caption.to_owned());
    if let Some(sim_id) = sim.filter(|s| !s.is_empty()) {
        message.sent_via = Some(sim_label(account, sim_id));
    }
    if let Some(reply_id) = reply {
        message.reply_to = Some(quoted(account, conversation, reply_id, &[]));
    }
    let mut attachments = Vec::new();
    for (index, part) in prepared.iter().enumerate() {
        if part.size == 0 {
            continue;
        }
        let mut file = MediaFile::new(format!("messages:{id}:{index}"), kind_of(part.mime));
        file.bytes = part.size;
        if let Some(path) = land_copy(account, &file, &part.path, part.size) {
            file.path = Some(path);
        }
        let (duration, waveform) = if part.voice {
            if let Some(v) = voice {
                (((v.duration + 999) / 1000).max(1), v.waveform.clone())
            } else {
                (part.duration_secs.unwrap_or(0), Vec::new())
            }
        } else if part.mime.starts_with("audio/") || part.mime.starts_with("video/") {
            std::fs::read(&part.path)
                .map(|bytes| facts(part.mime, &bytes))
                .unwrap_or_default()
        } else {
            (0, Vec::new())
        };
        if let Some(tmp) = &part.temp_path {
            let _ = std::fs::remove_file(tmp);
        }
        attachments.push(Attachment {
            alt: String::new(),
            name: part.name.clone(),
            file,
            thumb: None,
            preview: None,
            mime: part.mime.to_owned(),
            duration,
            spoiler: false,
            sticker: false,
            waveform,
            round: false,
            view_once: false,
            sticker_set: String::new(),
            page: String::new(),
            transcription: None,
            transcript: None,
            variants: Vec::new(),
        });
    }
    message.attachments = attachments;
    Ok(finish(account, client_id, message))
}

/// Proves one Messages send can carry several files.
/// The lab sets `TINYCLIENT_PROVE=messages-several-files`. A build from before this ignores
/// that and keeps serving, so the same driver fails there.
pub fn prove_messages_several_files() -> Result<(), String> {
    if file_limit() != 10 {
        return Err("Messages still takes one file at a time.".into());
    }
    bugle::prove_several_files()
}

/// Messages has no mention notifications, so only "all" makes a sound on this computer.
fn quiet(notify: protocol::Notify) -> bool {
    notify != protocol::Notify::All
}

/// A live message on the scripted phone. A muted chat stays quiet; an open one is noted.
fn heard_live(account: &Account, note: &bugle::Note) {
    if !scripted() || note.outgoing || note.author == account.me {
        return;
    }
    let key = account.ctx.key(&note.conversation);
    let muted = account
        .ctx
        .hub
        .store()
        .conversation(&key)
        .ok()
        .flatten()
        .is_some_and(|row| row.muted);
    if !muted {
        fake::record(&format!("notify {}", note.conversation));
    }
}

/// Proves a Messages mute is kept on this computer, including mentions-only.
/// The lab sets `TINYCLIENT_PROVE=messages-mute`. A build from before this ignores that and
/// keeps serving, so the same driver fails there.
pub fn prove_messages_mute() -> Result<(), String> {
    if !quiet(protocol::Notify::Nothing) || !quiet(protocol::Notify::Mentions) || quiet(protocol::Notify::All) {
        return Err("Messages mute did not stay on this computer.".into());
    }
    Ok(())
}

fn backfill(account: &Account, conversation: &str) {
    // The newest page is already in this session. Opening the chat again does not ask for it.
    if reached_start(account, conversation) || resume_cursor(account, conversation).is_some() {
        return;
    }
    if phone(account).down {
        remember_due(account, due_of(conversation, None, None), false);
        return;
    }
    fetch_back(account, conversation, None, None, false);
}

/// One older page, when the cache has run out. Nothing, once this session has already read it
/// or the phone has said the conversation starts here.
fn older(account: &Account, conversation: &str, before: &str) {
    if older_held(account, conversation, before) {
        return;
    }
    if phone(account).down {
        remember_due(account, due_of(conversation, Some(before), None), false);
        return;
    }
    fetch_back(account, conversation, Some(before.to_owned()), None, false);
}

/// Messages after `after`. The store already answers when it holds that page. Bugle can only
/// page backward, so a gap at the tip is the newest page, and an older missing message is a
/// walk back to it.
fn later(account: &Account, conversation: &str, after: &str) {
    if forward_held(account, conversation, after) {
        return;
    }
    if phone(account).down {
        remember_due(account, due_of(conversation, None, Some(after)), false);
        return;
    }
    fetch_back(account, conversation, None, Some(after.to_owned()), false);
}

/// The page around one message. A cached window that already has older and newer rows is left
/// alone. Otherwise the phone is paged backward until the message is in a page, or a short page
/// says the conversation starts.
fn surround(account: &Account, conversation: &str, id: &str) {
    let cached = holds(account, conversation, id);
    if cached && forward_held(account, conversation, id) && (older_held(account, conversation, id) || reached_start(account, conversation)) {
        return;
    }
    if reached_start(account, conversation) {
        return;
    }
    if phone(account).down {
        remember_due(account, due_of(conversation, resume_cursor(account, conversation).as_deref(), Some(id)), false);
        return;
    }
    // A cached message with nothing after it needs the newest page. Anything else resumes from
    // the oldest page already read, so the newest page is not asked for again.
    let cursor = if cached && !forward_held(account, conversation, id) {
        None
    } else {
        resume_cursor(account, conversation)
    };
    fetch_back(account, conversation, cursor, Some(id.to_owned()), false);
}

fn due_of(conversation: &str, before: Option<&str>, find: Option<&str>) -> Due {
    Due {
        conversation: conversation.to_owned(),
        before: before.map(str::to_owned),
        find: find.map(str::to_owned),
    }
}

/// Reads pages until `find` is on one of them, or one page when `find` is absent. A quiet phone
/// keeps the cursor it had reached. The next try does not start again at the newest page.
/// When `background` is true (background crawl), a `PHONE_QUIET` does not lock out interactive
/// user sends via `phone.down`.
fn fetch_back(
    account: &Account,
    conversation: &str,
    mut cursor: Option<String>,
    find: Option<String>,
    background: bool,
) -> bool {
    loop {
        if account.ctx.stopped() {
            return false;
        }
        let asked = cursor.clone();
        match ask_history(account, conversation, asked.as_deref()) {
            Ok(notes) => {
                for note in &notes {
                    show(account, note, &notes, !background);
                }
                mark_up(account);
                let moved = note_span(account, conversation, &notes, asked.as_deref());
                let found = match find.as_deref() {
                    None => true,
                    Some(id) => covers(account, conversation, &notes, id),
                };
                if found || !moved || !bugle::more_messages(notes.len()) {
                    nudge(account);
                    return true;
                }
                let Some(oldest) = oldest_note(&notes) else {
                    nudge(account);
                    return true;
                };
                cursor = Some(oldest.id.clone());
                if account.ctx.pause(PACE) {
                    return false;
                }
            }
            Err(why) if phone_quiet(&why) => {
                if !background {
                    remember_due(account, due_of(conversation, asked.as_deref(), find.as_deref()), true);
                    lost_phone(account);
                } else {
                    tracing::debug!("chatd: Messages: background fill quiet for {conversation}");
                }
                return false;
            }
            Err(why) => {
                tracing::warn!("chatd: Messages: {why}");
                return false;
            }
        }
    }
}

fn ask_history(account: &Account, conversation: &str, before: Option<&str>) -> Result<Vec<bugle::Note>, String> {
    let cursor = before.map(|id| (id, cursor_at(account, conversation, id)));
    account.drive.history(conversation, cursor)
}

fn cursor_at(account: &Account, conversation: &str, id: &str) -> i64 {
    account
        .ctx
        .stored_message(conversation, id)
        .ok()
        .flatten()
        .map(|message| bugle::cursor_millis(message.sent))
        .unwrap_or(0)
}

fn spans(account: &Account) -> std::sync::MutexGuard<'_, HashMap<String, Span>> {
    account.span.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn reached_start(account: &Account, conversation: &str) -> bool {
    spans(account).get(conversation).is_some_and(|span| span.started)
}

fn needs_fill(account: &Account, conversation: &str) -> bool {
    !spans(account)
        .get(conversation)
        .is_some_and(|span| span.started || span.fill_stopped)
}

/// The stored note that the background worker read this chat back to its first message, on this
/// connection or an earlier one. Without it every connection would read every chat again.
fn filled_note(conversation: &str) -> String {
    format!("messages-filled:{conversation}")
}

fn filled_before(account: &Account, conversation: &str) -> bool {
    account.ctx.note(&filled_note(conversation)).as_deref() == Some("1")
}

/// True when the chat list shows nothing later than the newest stored message of a chat.
fn caught_up(updated: i64, held: Option<i64>) -> bool {
    held.is_some_and(|held| updated != 0 && updated <= held)
}

/// Records the newest stored message of `conversation` before this connection writes any live
/// messages to it, so `catch_up` does not mistake a live message for having caught up over an
/// offline gap.
fn snapshot_held(account: &Account, conversation: &str) -> Option<(String, i64)> {
    {
        let map = account
            .connect_held
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(existing) = map.get(conversation) {
            return existing.clone();
        }
    }
    let newest = account.ctx.newest(conversation).ok().flatten();
    let entry = newest.and_then(|id| {
        let sent = account
            .ctx
            .stored_message(conversation, &id)
            .ok()
            .flatten()?
            .sent;
        Some((id, sent))
    });
    let mut map = account
        .connect_held
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    map.entry(conversation.to_owned())
        .or_insert_with(|| entry)
        .clone()
}

/// For a chat already read to its start: only the pages newer than the newest stored message,
/// and no request at all when the chat list shows nothing later.
fn catch_up(account: &Account, conversation: &str) -> bool {
    let snapshot = snapshot_held(account, conversation);
    let newest = snapshot.as_ref().map(|(id, _)| id.clone());
    let held = snapshot.as_ref().map(|(_, sent)| *sent);
    let updated = account
        .chats
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(conversation)
        .map_or(0, |chat| chat.updated);
    caught_up(updated, held) || fetch_back(account, conversation, None, newest, true)
}

/// The oldest message id already read, when a later page should start there.
fn resume_cursor(account: &Account, conversation: &str) -> Option<String> {
    let spans = spans(account);
    let span = spans.get(conversation)?;
    if span.started || span.oldest_id.is_empty() {
        None
    } else {
        Some(span.oldest_id.clone())
    }
}

fn holds(account: &Account, conversation: &str, id: &str) -> bool {
    account.ctx.stored_message(conversation, id).ok().flatten().is_some()
}

/// True when this scroll's page is already in the store, or the phone has said there is nothing
/// older than it. The cursor itself is not older: that page still has to be fetched.
fn older_held(account: &Account, conversation: &str, before: &str) -> bool {
    let (started, oldest_id, oldest_sent) = {
        let spans = spans(account);
        let Some(span) = spans.get(conversation) else {
            return false;
        };
        (span.started, span.oldest_id.clone(), span.oldest_sent)
    };
    if started {
        return true;
    }
    if oldest_id.is_empty() || oldest_id == before {
        return false;
    }
    account
        .ctx
        .stored_message(conversation, before)
        .ok()
        .flatten()
        .is_some_and(|message| message.sent > oldest_sent)
}

/// True when the store already has a message newer than `after`. Compared by id, as
/// [`Context::stored_ids`] stores them. The newest message itself is not a held page: something
/// may have arrived after it.
fn forward_held(account: &Account, conversation: &str, after: &str) -> bool {
    let Ok(Some(newest)) = account.ctx.newest(conversation) else {
        return false;
    };
    if newest == after {
        return false;
    }
    account
        .ctx
        .stored_ids(conversation, after, &newest, 2)
        .map(|ids| ids.len() > 1)
        .unwrap_or(false)
}

fn oldest_note(notes: &[bugle::Note]) -> Option<&bugle::Note> {
    notes
        .iter()
        .filter(|note| note.phones.is_none() && !note.id.is_empty())
        .min_by(|left, right| left.sent.cmp(&right.sent).then_with(|| left.id.cmp(&right.id)))
}

/// True when `id` is on this page, or the page reached back to its time.
fn covers(account: &Account, conversation: &str, notes: &[bugle::Note], id: &str) -> bool {
    if notes.iter().any(|note| note.id == id) {
        return true;
    }
    let Some(sent) = account.ctx.stored_message(conversation, id).ok().flatten().map(|message| message.sent) else {
        return false;
    };
    oldest_note(notes).is_some_and(|oldest| oldest.sent <= sent)
}

/// Records the oldest message of a page. A short page, an empty page, or a page that did not
/// move past the cursor means the conversation has been read back to its start.
fn note_span(account: &Account, conversation: &str, notes: &[bugle::Note], asked: Option<&str>) -> bool {
    let mut spans = spans(account);
    let span = spans.entry(conversation.to_owned()).or_default();
    let Some(oldest) = oldest_note(notes) else {
        span.started = true;
        return false;
    };
    let moved = match asked {
        Some(id) => oldest.id != id,
        None => span.oldest_id != oldest.id,
    };
    if span.oldest_id.is_empty() || oldest.sent < span.oldest_sent || (oldest.sent == span.oldest_sent && oldest.id < span.oldest_id) {
        span.oldest_id = oldest.id.clone();
        span.oldest_sent = oldest.sent;
    }
    // A page fetched again from the newest end is not the start of the chat. Only a short page,
    // an empty one, or a cursor that did not move past itself is.
    if page_ends(notes.len(), asked, moved) {
        span.started = true;
    }
    moved
}

/// A full page of a chat that has not reached its start is read onward.
fn fill_another(page: usize, started: bool) -> bool {
    bugle::more_messages(page) && !started
}

/// True when this page is the last one the phone will give for this walk.
fn page_ends(count: usize, asked: Option<&str>, moved: bool) -> bool {
    !fill_another(count, false) || (asked.is_some() && !moved)
}

fn phone(account: &Account) -> std::sync::MutexGuard<'_, Phone> {
    account.phone.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn mark_up(account: &Account) {
    let mut phone = phone(account);
    if !phone.down {
        return;
    }
    phone.down = false;
    drop(phone);
    account.ctx.attention("");
}

fn lost_phone(account: &Account) {
    phone(account).down = true;
    account.ctx.attention(CANT_REACH);
}

/// Ask the send/background workers to drain what is waiting without hijacking `Command::OpenHome`.
fn nudge(account: &Account) {
    let (send_waiting, bg_waiting) = {
        let phone = phone(account);
        (
            phone.down || !phone.queue.is_empty(),
            !phone.history.is_empty() || !phone.pictures.is_empty(),
        )
    };
    if send_waiting {
        account.wake_send();
    }
    if bg_waiting {
        account.wake_bg();
    }
}

fn hold(account: &Account, item: WaitingSend) {
    let conversation = item.conversation.clone();
    let client_id = item.client_id.clone();
    {
        let mut phone = phone(account);
        phone.queue.retain(|held| held.conversation != conversation || held.client_id != client_id);
        phone.queue.push_back(item);
    }
    account.ctx.sent(&conversation, &client_id, Err(WAITING.to_owned()));
}

fn post_text(
    account: &Account,
    conversation: &str,
    client_id: &str,
    text: String,
    reply: Option<String>,
    sim: Option<String>,
) {
    let item = WaitingSend {
        conversation: conversation.to_owned(),
        client_id: client_id.to_owned(),
        text,
        since: crate::hub::now(),
        reply: carried_reply(account, conversation, reply),
        sim,
    };
    post(account, item);
}

/// The reply reference, only when this chat is RCS. Anywhere else it is left off the request.
fn carried_reply(account: &Account, conversation: &str, reply: Option<String>) -> Option<String> {
    reply.filter(|id| !id.is_empty() && bugle::allows_reply(carrier_of(account, conversation)))
}

fn post(account: &Account, item: WaitingSend) {
    // Only queue behind an existing waiting interactive send to keep FIFO order. A stale
    // `phone.down` with an empty queue must never lock out a fresh interactive user send.
    if {
        let p = phone(account);
        p.down && !p.queue.is_empty()
    } {
        hold(account, item);
        return;
    }
    let client_id = item.client_id.clone();
    let _ = crate::sendtime::run(&client_id, || match ask(account, &item) {
        Ok(message) => {
            mark_up(account);
            account.ctx.sent(&item.conversation, &item.client_id, Ok(message));
            crate::sendtime::stage("store");
            nudge(account);
            Ok(())
        }
        Err(why) if phone_quiet(&why) => {
            lost_phone(account);
            hold(account, item);
            crate::sendtime::stage("store");
            Err(())
        }
        Err(why) => {
            account.ctx.sent(&item.conversation, &item.client_id, Err(why));
            crate::sendtime::stage("store");
            Err(())
        }
    });
}

fn ask(account: &Account, item: &WaitingSend) -> Result<Message, String> {
    let reply = item.reply.as_deref();
    if let Some(copy) = phone_copy(account, &item.client_id) {
        mark_pending(account, &item.client_id);
        let res = account.drive.resend(&copy);
        crate::sendtime::stage("wire");
        res?;
        return Ok(finish(account, &item.client_id, carried(account, item)));
    }
    let sent = account.drive.send(&item.conversation, &item.text, reply, item.sim.as_deref(), &mut |id| {
        keep_copy(account, &item.client_id, id);
    });
    crate::sendtime::stage("wire");
    // On PHONE_QUIET, keep the outbox mapping so a late phone echo reconciles cleanly instead of
    // duplicating the row.
    if let Err(ref why) = sent {
        if !phone_quiet(why) {
            forget(account, &item.client_id);
        }
    }
    let message = sent.map(|_| carried(account, item))?;
    Ok(finish(account, &item.client_id, message))
}

/// The shell's id stays the stored row. The phone's id is only for a later retry.
fn carried(account: &Account, item: &WaitingSend) -> Message {
    let id = item.client_id.clone();
    let mut message = outgoing(account, id, item.text.clone());
    if let Some(sim_id) = item.sim.as_deref().filter(|s| !s.is_empty()) {
        message.sent_via = Some(sim_label(account, sim_id));
    }
    with_reply(account, message, item)
}

fn keep_copy(account: &Account, client_id: &str, relay_id: &str) {
    keep_copy_map(&mut outbox_mut(account), client_id, relay_id);
}

/// Sent copies with no receipt yet. A failure stays, so Try again can find the phone's copy.
const OUTBOX_CAP: usize = 64;

fn keep_copy_map(outbox: &mut HashMap<String, Attempt>, client_id: &str, relay_id: &str) {
    if !outbox.contains_key(client_id) && outbox.len() >= OUTBOX_CAP {
        if let Some(drop_id) = outbox
            .iter()
            .find(|(_, attempt)| matches!(attempt.progress, Some(bugle::Progress::Sent)))
            .map(|(id, _)| id.clone())
        {
            outbox.remove(&drop_id);
        }
    }
    outbox.insert(
        client_id.to_owned(),
        Attempt {
            relay_id: relay_id.to_owned(),
            phone_id: relay_id.to_owned(),
            progress: None,
            detail: String::new(),
        },
    );
}

fn mark_pending(account: &Account, client_id: &str) {
    if let Some(attempt) = outbox_mut(account).get_mut(client_id) {
        attempt.progress = Some(bugle::Progress::Pending);
        attempt.detail.clear();
    }
}

fn forget(account: &Account, client_id: &str) {
    outbox_mut(account).remove(client_id);
}

fn phone_copy(account: &Account, client_id: &str) -> Option<String> {
    outbox_mut(account).get(client_id).and_then(|attempt| {
        // Only resend a phone copy when the phone actually confirmed or failed that copy.
        // A prior `PHONE_QUIET` timeout keeps the outbox mapping for echo reconciliation, but
        // has no confirmed phone copy yet and should retry via `send`.
        if attempt.progress.is_none() && attempt.phone_id == attempt.relay_id {
            return None;
        }
        Some(if attempt.phone_id.is_empty() {
            attempt.relay_id.clone()
        } else {
            attempt.phone_id.clone()
        })
    })
}

/// A status that arrived while the send was still on the wire wins over the ack.
fn finish(account: &Account, client_id: &str, mut message: Message) -> Message {
    if let Some(state) = terminal(account, client_id) {
        message.state = state;
    }
    message
}

fn terminal(account: &Account, client_id: &str) -> Option<SendState> {
    let outbox = outbox_mut(account);
    let attempt = outbox.get(client_id)?;
    match attempt.progress? {
        bugle::Progress::Pending => None,
        bugle::Progress::Sent => Some(SendState::Sent),
        bugle::Progress::Failed(words) => Some(SendState::Failed {
            reason: if attempt.detail.is_empty() {
                words.to_owned()
            } else {
                attempt.detail.clone()
            },
        }),
    }
}

fn state_of(note: &bugle::Note) -> SendState {
    match bugle::progress(note.status) {
        bugle::Progress::Sent => SendState::Sent,
        bugle::Progress::Pending => SendState::Pending,
        bugle::Progress::Failed(words) => SendState::Failed {
            reason: if note.detail.is_empty() {
                words.to_owned()
            } else {
                note.detail.clone()
            },
        },
    }
}

fn hits(attempt: &Attempt, value: &str) -> bool {
    !value.is_empty() && (value == attempt.relay_id || value == attempt.phone_id)
}

/// The shell id of a text this computer sent, when the phone's note names that copy, together with
/// the attempt's previous phone-reported progress (if any).
fn claim_with_prev(account: &Account, note: &bugle::Note) -> Option<(String, Option<bugle::Progress>)> {
    claim_map_with_prev(&mut outbox_mut(account), note)
}

#[cfg(test)]
fn claim_map(outbox: &mut HashMap<String, Attempt>, note: &bugle::Note) -> Option<String> {
    claim_map_with_prev(outbox, note).map(|(id, _)| id)
}

fn claim_map_with_prev(
    outbox: &mut HashMap<String, Attempt>,
    note: &bugle::Note,
) -> Option<(String, Option<bugle::Progress>)> {
    let (client_id, attempt) = outbox
        .iter_mut()
        .find(|(_, attempt)| hits(attempt, &note.tmp) || hits(attempt, &note.id))?;
    let prev = attempt.progress;
    if !note.id.is_empty() {
        attempt.phone_id = note.id.clone();
    }
    let next = bugle::progress(note.status);
    if !(prev == Some(bugle::Progress::Sent) && next == bugle::Progress::Pending) {
        attempt.progress = Some(next);
        attempt.detail = note.detail.clone();
    }
    Some((client_id.clone(), prev))
}

fn settle_map(outbox: &mut HashMap<String, Attempt>, client_id: &str, status: u64) {
    if bugle::receipt(status).is_some() {
        outbox.remove(client_id);
    }
}

fn outbox_mut(account: &Account) -> std::sync::MutexGuard<'_, HashMap<String, Attempt>> {
    account.outbox.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn with_reply(account: &Account, mut message: Message, item: &WaitingSend) -> Message {
    if let Some(id) = item.reply.as_deref() {
        message.reply_to = Some(quoted(account, &item.conversation, id, &[]));
    }
    message
}

/// The row is still the one we held. A discard or a retry removed it.
fn still_held(account: &Account, item: &WaitingSend) -> bool {
    let key = account.ctx.key(&item.conversation);
    match account.ctx.hub.store().message(&key, &item.client_id) {
        Ok(Some(message)) => matches!(message.state, SendState::Failed { reason } if reason == WAITING),
        _ => false,
    }
}

/// True when the phone is still quiet and the rest of the queue should wait.
fn release(account: &Account, item: WaitingSend) -> bool {
    if !held_text_waits(item.since, crate::hub::now()) {
        account.ctx.sent(&item.conversation, &item.client_id, Err(GAVE_UP.to_owned()));
        return false;
    }
    if !still_held(account, &item) {
        return false;
    }
    match ask(account, &item) {
        Ok(message) => {
            mark_up(account);
            account.ctx.sent(&item.conversation, &item.client_id, Ok(message));
            false
        }
        Err(why) if phone_quiet(&why) => {
            phone(account).queue.push_front(item);
            lost_phone(account);
            true
        }
        Err(why) => {
            account.ctx.sent(&item.conversation, &item.client_id, Err(why));
            false
        }
    }
}

fn remember_due(account: &Account, due: Due, front: bool) {
    let mut phone = phone(account);
    if phone.history.iter().any(|have| {
        have.conversation == due.conversation && have.before == due.before && have.find == due.find
    }) {
        return;
    }
    if front {
        phone.history.push_front(due);
    } else {
        phone.history.push_back(due);
    }
}

fn remember_pictures(account: &Account, wanted: &[(String, String)]) {
    let mut phone = phone(account);
    for pair in wanted {
        if !phone.pictures.iter().any(|have| have == pair) {
            phone.pictures.push(pair.clone());
        }
    }
}

/// True when this read still has to wait. One try: a phone that is still quiet stops the queue.
fn retry_due(account: &Account, due: Due) -> bool {
    fetch_back(account, &due.conversation, due.before, due.find, false);
    phone(account).down
}

fn schedule_text(
    account: &Account,
    conversation: &str,
    client_id: &str,
    text: String,
    reply: Option<String>,
    sim: Option<String>,
    at: i64,
) {
    let now = clock_now();
    if at <= now {
        account
            .ctx
            .sent(conversation, client_id, Err("That time has passed.".into()));
        return;
    }
    let reply = carried_reply(account, conversation, reply);
    let mut pending = outgoing(account, client_id.to_owned(), text.clone());
    pending.sent = at;
    pending.state = SendState::Pending;
    pending.waiting = true;
    pending.client_id = Some(client_id.to_owned());
    if let Some(sim_id) = sim.as_deref().filter(|s| !s.is_empty()) {
        pending.sent_via = Some(sim_label(account, sim_id));
    }
    if let Some(id) = reply.as_deref() {
        pending.reply_to = Some(quoted(account, conversation, id, &[]));
    }
    // Store the pending row BEFORE publishing into `account.scheduled` so a concurrent
    // `CancelSend` on `messages-router` that sees and removes the entry can never have its
    // `Err("Cancelled")` overwritten by this `ctx.message` call.
    let _ = account.ctx.message(conversation, &pending);
    let mut sched = account
        .scheduled
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    sched.retain(|item| item.conversation != conversation || item.client_id != client_id);
    sched.push(ScheduledSend {
        conversation: conversation.to_owned(),
        client_id: client_id.to_owned(),
        text,
        reply,
        sim,
        at,
    });
    save_scheduled(&account.ctx, &sched);
}

fn take_scheduled(account: &Account, conversation: &str, client_id: &str) -> Option<ScheduledSend> {
    let mut sched = account
        .scheduled
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let pos = sched
        .iter()
        .position(|item| item.conversation == conversation && item.client_id == client_id)?;
    let taken = sched.remove(pos);
    save_scheduled(&account.ctx, &sched);
    Some(taken)
}

fn drain_scheduled(account: &Account) {
    let now = clock_now();
    let due: Vec<ScheduledSend> = {
        let mut sched = account
            .scheduled
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let mut ready = Vec::new();
        let mut i = 0;
        while i < sched.len() {
            if now >= sched[i].at {
                ready.push(sched.remove(i));
            } else {
                i += 1;
            }
        }
        if !ready.is_empty() {
            save_scheduled(&account.ctx, &sched);
        }
        ready
    };
    for item in due {
        if missed(item.at, now) {
            fail_missed(&account.ctx, &item);
            continue;
        }
        post(
            account,
            WaitingSend {
                conversation: item.conversation,
                client_id: item.client_id,
                text: item.text,
                since: now,
                reply: item.reply,
                sim: item.sim,
            },
        );
    }
}

fn drain_sends(account: &Arc<Account>) {
    drain_scheduled(account);
    loop {
        let next = {
            let mut phone = phone(account);
            phone.queue.pop_front()
        };
        let Some(item) = next else {
            break;
        };
        if release(account, item) {
            return;
        }
    }
}

fn catch_up_bg(account: &Arc<Account>) {
    loop {
        let next = {
            let mut phone = phone(account);
            phone.history.pop_front()
        };
        let Some(due) = next else {
            break;
        };
        if retry_due(account, due) {
            return;
        }
    }
    let again = {
        let mut phone = phone(account);
        std::mem::take(&mut phone.pictures)
    };
    if !again.is_empty() {
        {
            let mut pictured = account
                .pictured
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            for (_, peer) in &again {
                pictured.remove(peer);
            }
        }
        let rows = again.into_iter().map(|(id, _)| account.ctx.key(&id)).collect();
        pictures(
            account,
            &protocol::Watching {
                rows,
                ..Default::default()
            },
        );
    }
    continue_inbox(account);
    fill_older(account);
}

/// One older page of one chat, then the next after a pause. Stops when every chat has been read
/// back to a short page, and when the phone is not answering. A chat read to its start on an
/// earlier connection is only asked for what arrived since.
fn fill_older(account: &Arc<Account>) {
    if phone(account).down || account.ctx.stopped() {
        return;
    }
    let ids: Vec<String> = account
        .chats
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .keys()
        .cloned()
        .collect();
    let Some(conversation) = ids.into_iter().find(|id| needs_fill(account, id)) else {
        return;
    };
    let ok = if filled_before(account, &conversation) {
        let ok = catch_up(account, &conversation);
        spans(account).entry(conversation.clone()).or_default().fill_stopped = true;
        ok
    } else {
        let cursor = resume_cursor(account, &conversation);
        let ok = fetch_back(account, &conversation, cursor, None, true);
        if reached_start(account, &conversation) {
            account.ctx.set_note(&filled_note(&conversation), "1");
        }
        ok
    };
    if phone(account).down || account.ctx.stopped() {
        return;
    }
    if !ok {
        spans(account).entry(conversation).or_default().fill_stopped = true;
    }
    let ids: Vec<String> = account
        .chats
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .keys()
        .cloned()
        .collect();
    if ids.iter().any(|id| needs_fill(account, id)) && !account.ctx.pause(PACE) {
        account.wake_bg();
    }
}

/// The background worker reads chats the user has not opened. Nothing, once each has reached its start.
fn ask_fill(account: &Account) {
    let ids: Vec<String> = account
        .chats
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .keys()
        .cloned()
        .collect();
    if ids.iter().any(|id| needs_fill(account, id)) {
        account.wake_bg();
    }
}

/// Media, files and links from the messages already read. Only once this chat has been read back
/// to its start, so the list is the whole chat and not a page that was still loading.
fn members(
    account: &Account,
    conversation: &str,
    offset: u32,
    limit: u32,
) -> Result<Members, Refusal> {
    let chat = account
        .chats
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(conversation)
        .cloned()
        .ok_or_else(|| Refusal::Refused("no such conversation".into()))?;
    let slice = chat
        .participants
        .iter()
        .skip(offset as usize)
        .take(limit as usize);
    let members = slice
        .map(|participant| {
            let id = if !participant.id.is_empty() {
                participant.id.clone()
            } else if !participant.number.is_empty() {
                participant.number.clone()
            } else {
                conversation.to_owned()
            };
            let name = if !participant.name.is_empty() {
                participant.name.clone()
            } else if participant.is_me && !account.name.is_empty() {
                account.name.clone()
            } else if !participant.number.is_empty() {
                participant.number.clone()
            } else {
                "Messages".to_owned()
            };
            let key = account.ctx.key(&id);
            let mut person = protocol::Person::new(key.clone(), name);
            if let Ok(Some(stored)) = account.ctx.hub.store().person(&key) {
                person.avatar = stored.avatar;
            }
            person
        })
        .collect();
    Ok(Members {
        pending: false,
        sections: Vec::new(),
        members,
    })
}

fn ensure_contacts(account: &Account) -> Vec<bugle::ContactEntry> {
    if !account.contacts_loaded.load(std::sync::atomic::Ordering::Acquire) {
        match account.drive.contacts() {
            Ok(list) => {
                let mut rows = Vec::new();
                for c in &list {
                    let pid = if !c.participant_id.is_empty() {
                        c.participant_id.clone()
                    } else if !c.id.is_empty() {
                        c.id.clone()
                    } else {
                        c.number.clone()
                    };
                    if pid.is_empty() {
                        continue;
                    }
                    let name = if !c.name.is_empty() {
                        c.name.clone()
                    } else if !c.formatted_number.is_empty() {
                        c.formatted_number.clone()
                    } else {
                        c.number.clone()
                    };
                    rows.push(PersonRow {
                        id: pid.clone(),
                        name,
                        handle: String::new(),
                        avatar: account.ctx.avatar_of(&pid),
                        bot: false,
                        status: String::new(),
                        link: String::new(),
                    });
                }
                if !rows.is_empty() {
                    let _ = account.ctx.people(&rows);
                    let owned: Vec<(String, Relation)> = rows
                        .iter()
                        .map(|p| (p.id.clone(), Relation::Contact))
                        .collect();
                    let _ = account.ctx.relations(&owned);
                }
                *account
                    .contacts
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = list;
                account
                    .contacts_loaded
                    .store(true, std::sync::atomic::Ordering::Release);
            }
            Err(why) => {
                tracing::warn!("chatd: Messages: contacts: {}", protocol::redact(&why));
            }
        }
    }
    account
        .contacts
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

fn search_people(account: &Account, query: &str) {
    let q = query.trim().to_lowercase();
    let q_digits = digits_only(&q);
    let list = ensure_contacts(account);
    let mut matched = Vec::new();
    for c in list {
        let hit = q.is_empty()
            || c.name.to_lowercase().contains(&q)
            || (!q_digits.is_empty() && digits_only(&c.number).contains(&q_digits));
        if !hit {
            continue;
        }
        let pid = if !c.participant_id.is_empty() {
            c.participant_id.clone()
        } else if !c.id.is_empty() {
            c.id.clone()
        } else {
            c.number.clone()
        };
        if pid.is_empty() {
            continue;
        }
        let name = if !c.name.is_empty() {
            c.name.clone()
        } else if !c.formatted_number.is_empty() {
            c.formatted_number.clone()
        } else {
            c.number.clone()
        };
        matched.push(PersonRow {
            id: pid.clone(),
            name,
            handle: String::new(),
            avatar: account.ctx.avatar_of(&pid),
            bot: false,
            status: String::new(),
            link: String::new(),
        });
        if matched.len() >= 25 {
            break;
        }
    }
    if !matched.is_empty() {
        let _ = account.ctx.people(&matched);
    }
    // The People page and the quick switcher keep "Asking Messages…" up, and do not read what
    // the phone's address book held, until the search says it ended.
    account.ctx.searched(query);
}

fn profile(account: &Account, person_id: &str) -> Result<super::About, Refusal> {
    let mut found_number = String::new();
    let mut found_color = None;
    {
        let chats = account
            .chats
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for chat in chats.values() {
            for p in &chat.participants {
                if p.id == person_id || (!chat.group && !p.is_me && chat.id == person_id) {
                    if !p.number.is_empty() {
                        found_number = p.number.clone();
                    }
                    if p.color.is_some() {
                        found_color = p.color;
                    }
                    break;
                }
            }
            if !found_number.is_empty() {
                break;
            }
        }
    }
    if found_number.is_empty() {
        let contacts = account
            .contacts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(c) = contacts
            .iter()
            .find(|c| c.participant_id == person_id || c.id == person_id || c.number == person_id)
        {
            found_number = if !c.formatted_number.is_empty() {
                c.formatted_number.clone()
            } else {
                c.number.clone()
            };
        }
    }
    if found_number.is_empty() && found_color.is_none() {
        return Err(Refusal::Refused("no such person".into()));
    }
    let mut about = super::About {
        accent: found_color,
        ..super::About::default()
    };
    if !found_number.is_empty() {
        about.contacts.push(protocol::Contact {
            kind: protocol::ContactKind::Phone,
            value: found_number,
            masked: true,
        });
    }
    Ok(about)
}

/// The country calling code of this account's own number, falling back to the most common calling
/// code among peers' `+` numbers when the phone omits its own number.
fn default_country_code(account: &Account) -> String {
    let chats = account
        .chats
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(own) = chats
        .values()
        .flat_map(|chat| &chat.participants)
        .filter(|p| p.is_me && p.number.starts_with('+'))
        .find_map(|p| bugle::calling_code(&digits_only(&p.number)).map(|cc| format!("+{cc}")))
    {
        return own;
    }
    let mut counts: HashMap<String, usize> = HashMap::new();
    for p in chats.values().flat_map(|chat| &chat.participants) {
        if !p.is_me && p.number.starts_with('+') {
            let digits = digits_only(&p.number);
            if let Some(cc) = bugle::calling_code(&digits) {
                *counts.entry(cc.to_owned()).or_insert(0) += 1;
            }
        }
    }
    counts
        .into_iter()
        .max_by(|(cc_a, n_a), (cc_b, n_b)| n_a.cmp(n_b).then_with(|| cc_b.cmp(cc_a)))
        .map(|(cc, _)| format!("+{cc}"))
        .unwrap_or_default()
}

fn resolve_number(account: &Account, person_id: &str) -> Option<String> {
    {
        let chats = account
            .chats
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(number) = number_in_chats(chats.values(), person_id) {
            return Some(number);
        }
    }
    let contacts = ensure_contacts(account);
    if let Some(c) = contacts
        .iter()
        .find(|c| c.participant_id == person_id || c.id == person_id || c.number == person_id)
    {
        if !c.number.is_empty() {
            return Some(c.number.clone());
        }
    }
    Some(person_id.to_owned())
}

/// The number of the person `person_id` names among these chats. A participant id is one person,
/// whichever chat it was read in, so every participant is looked at before any chat is named by
/// its id. Else a chat whose id is another person's participant id would stand in for that person
/// when the map hands it out first, and not when it comes later.
fn number_in_chats<'a>(chats: impl IntoIterator<Item = &'a Chat>, person_id: &str) -> Option<String> {
    let chats: Vec<&Chat> = chats.into_iter().collect();
    for p in chats.iter().flat_map(|chat| &chat.participants) {
        if p.id == person_id && !p.number.is_empty() {
            return Some(p.number.clone());
        }
    }
    for chat in &chats {
        if chat.group || chat.id != person_id {
            continue;
        }
        for p in &chat.participants {
            // A one-to-one chat whose other side has no participant id is named by the chat's
            // own id, as its row's `peer` is. A side that has an id is named by that id.
            if !p.is_me && p.id.is_empty() && !p.number.is_empty() {
                return Some(p.number.clone());
            }
        }
    }
    None
}

fn record_started_chat(account: &Account, chat: Chat) -> String {
    let kept = remember(account, &[chat]);
    let chat = &kept[0];
    if !chat.peer.is_empty() {
        account
            .peers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(chat.id.clone(), chat.peer.clone());
    }
    let _ = account.ctx.conversation(&row(chat));
    let mut people = Vec::new();
    for p in &chat.participants {
        if p.is_me || p.id.is_empty() {
            continue;
        }
        people.push(PersonRow {
            id: p.id.clone(),
            name: if !p.name.is_empty() { p.name.clone() } else { chat.title.clone() },
            handle: String::new(),
            avatar: account.ctx.avatar_of(&p.id),
            bot: false,
            status: String::new(),
            link: String::new(),
        });
    }
    if !people.is_empty() {
        let _ = account.ctx.people(&people);
    }
    chat.id.clone()
}

fn start_direct(account: &Account, person_id: &str) -> Result<String, Refusal> {
    // Check if an existing 1:1 chat already matches this chat id or participant id.
    {
        let chats = account
            .chats
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(chat) = chats
            .values()
            .find(|c| !c.group && (c.id == person_id || c.peer == person_id))
        {
            if peer_is_emergency(chat) {
                return Err(Refusal::Refused(EMERGENCY_REASON.to_owned()));
            }
            return Ok(chat.id.clone());
        }
    }
    let raw = resolve_number(account, person_id)
        .ok_or_else(|| Refusal::Refused("Enter a valid phone number.".into()))?;
    if bugle::is_emergency_number(&raw) {
        return Err(Refusal::Refused(EMERGENCY_REASON.to_owned()));
    }
    let cc = default_country_code(account);
    let e164 = bugle::normalize_e164(&raw, &cc)
        .ok_or_else(|| Refusal::Refused("Enter a valid phone number. Start with + and the country code.".into()))?;
    let chat = account
        .drive
        .get_or_create_conversation(&[e164], None)
        .map_err(Refusal::Refused)?;
    Ok(record_started_chat(account, chat))
}

/// The phone numbers of a new group's members, each once, as E.164. A member is named by a
/// participant id, a contact id or a number, the way the window knows them.
fn group_numbers(account: &Account, members: &[String]) -> Result<Vec<String>, Refusal> {
    let cc = default_country_code(account);
    let mut numbers = Vec::new();
    for member in members {
        let trimmed = member.trim();
        if trimmed.is_empty() {
            continue;
        }
        let raw = resolve_number(account, trimmed)
            .ok_or_else(|| Refusal::Refused("Enter valid phone numbers for each group member.".into()))?;
        if bugle::is_emergency_number(&raw) {
            return Err(Refusal::Refused(EMERGENCY_REASON.to_owned()));
        }
        let e164 = bugle::normalize_e164(&raw, &cc).ok_or_else(|| {
            Refusal::Refused("Enter valid phone numbers for each group member. Start with + and the country code.".into())
        })?;
        if !numbers.contains(&e164) {
            numbers.push(e164);
        }
    }
    if numbers.len() < 2 {
        return Err(Refusal::Refused(
            "A group conversation needs at least two people.".into(),
        ));
    }
    if numbers.len() > GROUP_MAX as usize {
        return Err(Refusal::Refused(format!(
            "A group conversation can have at most {GROUP_MAX} other people."
        )));
    }
    Ok(numbers)
}

fn create_group(
    account: &Account,
    members: &[String],
    name: Option<&str>,
) -> Result<String, Refusal> {
    let numbers = group_numbers(account, members)?;
    let chat = account
        .drive
        .get_or_create_conversation(&numbers, name)
        .map_err(Refusal::Refused)?;
    Ok(record_started_chat(account, chat))
}

/// What a new group will be sent over, from the chats this computer has read with its members.
/// The phone makes a group RCS only when everyone in it has RCS (Google's Messages help: a
/// contact without the RCS tag makes it an MMS chat), so one chat seen as SMS says MMS. A member
/// whose chat was not read, or whose chat the phone has not typed, leaves it unsaid.
fn group_transport(account: &Account, members: &[String]) -> Result<GroupTransport, Refusal> {
    let numbers = group_numbers(account, members)?;
    let chats = account
        .chats
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    Ok(transport_of(numbers.iter().map(|number| chat_carrier(&chats, number))))
}

/// `Conversation.type` of the one-to-one chat this number is in, as the phone last said it
/// ([`bugle::Chat::carrier`]): 0 when there is none. A group chat says nothing of one person.
fn chat_carrier(chats: &HashMap<String, Chat>, number: &str) -> u64 {
    let digits = digits_only(number);
    chats
        .values()
        .filter(|chat| !chat.group)
        .find(|chat| chat.participants.iter().any(|p| !p.is_me && digits_only(&p.number) == digits))
        .map_or(0, |chat| chat.carrier)
}

/// One answer from what was seen of each member's chat: 2 RCS, 1 SMS, anything else unsaid.
fn transport_of(carriers: impl IntoIterator<Item = u64>) -> GroupTransport {
    let (mut texted, mut unsaid, mut rcs) = (false, false, false);
    for carrier in carriers {
        match carrier {
            2 => rcs = true,
            1 => texted = true,
            _ => unsaid = true,
        }
    }
    if texted {
        GroupTransport::Mms
    } else if unsaid || !rcs {
        GroupTransport::Unknown
    } else {
        GroupTransport::Rcs
    }
}

fn conversation_info(
    account: &Account,
    conversation: &str,
) -> Result<ConversationAbout, Refusal> {
    let chat = account
        .chats
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(conversation)
        .cloned()
        .ok_or_else(|| Refusal::Refused("no such conversation".into()))?;
    let members = (!chat.participants.is_empty()).then_some(chat.participants.len() as u32);
    Ok(ConversationAbout {
        members,
        ..ConversationAbout::default()
    })
}

fn shared(
    account: &Account,
    conversation: &str,
    kind: SharedKind,
    before: Option<&str>,
    limit: u32,
) -> Result<SharedPage, Refusal> {
    if !reached_start(account, conversation) && !filled_before(account, conversation) {
        return Err(Refusal::Refused("Messages is still reading this chat.".into()));
    }
    let key = account.ctx.key(conversation);
    match account.ctx.hub.store().shared(&key, kind, before, limit) {
        Ok(Some((items, more))) => Ok(SharedPage {
            items,
            more,
            total: None,
        }),
        Ok(None) => Err(Refusal::Refused("no such conversation".into())),
        Err(err) => Err(Refusal::Refused(err.to_string())),
    }
}

/// One more inbox page, on the low-priority background worker. A quiet phone does not lock out
/// interactive user sends (`phone.down`).
fn continue_inbox(account: &Arc<Account>) {
    if phone(account).down || !account.drive.inbox_continues() {
        return;
    }
    match account.drive.older_chats() {
        Ok(_) => {
            if account.drive.inbox_continues() && !account.ctx.pause(PACE) {
                account.wake_bg();
            }
        }
        Err(why) if phone_quiet(&why) => {
            tracing::debug!("chatd: Messages: background inbox pagination quiet");
        }
        Err(why) => tracing::warn!("chatd: Messages: {why}"),
    }
}

#[cfg(test)]
mod outbox_tests {
    use super::{claim_map, keep_copy_map, settle_map, Attempt};

    fn note(id: &str, tmp: &str, status: u64) -> crate::adapters::messages::bugle::Note {
        crate::adapters::messages::bugle::Note {
            id: id.into(),
            tmp: tmp.into(),
            status,
            ..crate::adapters::messages::bugle::Note::default()
        }
    }

    #[test]
    fn a_delivered_or_read_copy_leaves_and_a_failure_stays() {
        let mut outbox = std::collections::HashMap::new();
        keep_copy_map(&mut outbox, "c-ok", "relay-ok");
        let id = claim_map(&mut outbox, &note("phone-ok", "relay-ok", 2)).unwrap();
        settle_map(&mut outbox, &id, 2);
        assert!(outbox.get("c-ok").is_none(), "a delivered copy stayed in the outbox");

        keep_copy_map(&mut outbox, "c-read", "relay-read");
        let id = claim_map(&mut outbox, &note("phone-read", "relay-read", 11)).unwrap();
        settle_map(&mut outbox, &id, 11);
        assert!(outbox.get("c-read").is_none(), "a read copy stayed in the outbox");

        keep_copy_map(&mut outbox, "c-fail", "relay-fail");
        let id = claim_map(&mut outbox, &note("phone-fail", "relay-fail", 13)).unwrap();
        settle_map(&mut outbox, &id, 13);
        let kept = outbox.get("c-fail").expect("Try again lost the phone's failed copy");
        assert_eq!(kept.phone_id, "phone-fail");
        assert!(matches!(kept.progress, Some(super::bugle::Progress::Failed(_))));
        assert_eq!(id, "c-fail");
    }

    #[test]
    fn a_full_outbox_drops_a_sent_copy_and_keeps_a_failure() {
        let mut sent = std::collections::HashMap::<String, Attempt>::new();
        for n in 0..64 {
            let client = format!("c-{n}");
            let relay = format!("relay-{n}");
            keep_copy_map(&mut sent, &client, &relay);
            claim_map(&mut sent, &note(&format!("phone-{n}"), &relay, 1));
        }
        keep_copy_map(&mut sent, "c-new", "relay-new");
        assert_eq!(sent.len(), 64);
        assert!(sent.contains_key("c-new"));
        let still_sent = sent.values().filter(|attempt| matches!(attempt.progress, Some(super::bugle::Progress::Sent))).count();
        assert_eq!(still_sent, 63);

        let mut failed = std::collections::HashMap::new();
        for n in 0..64 {
            let client = format!("f-{n}");
            let relay = format!("relay-f-{n}");
            keep_copy_map(&mut failed, &client, &relay);
            claim_map(&mut failed, &note(&format!("phone-f-{n}"), &relay, 13));
        }
        keep_copy_map(&mut failed, "f-new", "relay-f-new");
        assert_eq!(failed.len(), 65, "a failed copy was dropped to make room");
        assert!(failed.contains_key("f-new"));
        assert_eq!(failed.keys().filter(|id| *id != "f-new").count(), 64);
    }

    #[test]
    fn several_files_are_one_payload() {
        super::prove_messages_several_files().unwrap();
    }

    #[test]
    fn mentions_are_quiet_and_all_is_not() {
        super::prove_messages_mute().unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_chat_with_nothing_newer_than_the_store_is_not_asked_again() {
        assert!(caught_up(100, Some(100)));
        assert!(caught_up(90, Some(100)));
        assert!(!caught_up(101, Some(100)), "something arrived since");
        assert!(!caught_up(100, None), "nothing stored yet");
        assert!(!caught_up(0, Some(100)), "the chat list gave no time");
        assert_eq!(filled_note("42"), "messages-filled:42");
    }

    #[test]
    fn the_links_without_a_preview_from_an_earlier_run_are_found_again() {
        let hub = Arc::new(crate::hub::Hub::new(
            crate::store::Store::open(std::path::Path::new(":memory:")).expect("memory store"),
        ));
        let key = protocol::AccountKey { network: protocol::Network::Messages, account: "phone-unfurls".into() };
        let (_adapter, ctx, _inbox) = crate::adapters::local(key, hub);
        assert_eq!(load_unfurls(&ctx).get("https://example.com/gone"), None, "nothing was kept yet");

        let mut lookups = crate::unfurl::Cache::default();
        lookups.insert("https://example.com/gone", crate::unfurl::Looked::NoPreview);
        lookups.insert(
            "https://example.com/page",
            crate::unfurl::Looked::Preview(crate::unfurl::parse_html("https://example.com/page", "<title>Page</title>").expect("a preview")),
        );
        // A page that could not be got is not kept for a later run.
        lookups.insert("https://example.com/down", crate::unfurl::Looked::Failed);
        ctx.set_note(UNFURL_NOTE, &lookups.kept());

        let again = load_unfurls(&ctx);
        assert_eq!(again.get("https://example.com/gone"), Some(crate::unfurl::Looked::NoPreview), "a page that said it has no preview is not asked for again");
        assert_eq!(again.get("https://example.com/page"), None, "a link with a preview keeps it on its message");
        assert_eq!(again.get("https://example.com/down"), None, "a page that could not be got is asked for again on the next run");
    }

    #[test]
    fn a_scheduled_text_survives_a_restart_and_one_missed_while_off_fails() {
        let hub = Arc::new(crate::hub::Hub::new(
            crate::store::Store::open(std::path::Path::new(":memory:")).expect("memory store"),
        ));
        let key = protocol::AccountKey { network: protocol::Network::Messages, account: "phone-sched".into() };
        let (_adapter, ctx, _inbox) = crate::adapters::local(key, hub);
        let _ = ctx.conversation(&ConversationRow::new("c1", ConversationKind::Direct, "Grace"));
        let now = clock_now();
        let item = |id: &str, at: i64| ScheduledSend {
            conversation: "c1".into(),
            client_id: id.into(),
            text: "later".into(),
            reply: None,
            sim: Some("sim-2".into()),
            at,
        };
        for id in ["late", "soon"] {
            let mut row = Message::plain(id, "Ada", "later", now, true);
            row.state = SendState::Pending;
            row.waiting = true;
            row.client_id = Some(id.into());
            ctx.message("c1", &row).unwrap();
        }
        save_scheduled(&ctx, &[item("late", now - 3_600), item("soon", now + 3_600)]);

        let kept = load_scheduled(&ctx);
        assert_eq!(kept.len(), 1);
        assert_eq!((kept[0].client_id.as_str(), kept[0].sim.as_deref()), ("soon", Some("sim-2")));
        let late = ctx.stored_message("c1", "late").unwrap().expect("the late row");
        assert!(matches!(late.state, SendState::Failed { .. }));
        assert_eq!(load_scheduled(&ctx).len(), 1, "the missed one is gone from the stored list");
        assert!(!missed(now - SCHEDULE_MISSED_GRACE, now) && missed(now - SCHEDULE_MISSED_GRACE - 1, now));
    }

    #[test]
    fn a_message_read_again_keeps_its_link_preview() {
        let hub = Arc::new(crate::hub::Hub::new(
            crate::store::Store::open(std::path::Path::new(":memory:")).expect("memory store"),
        ));
        let key = protocol::AccountKey { network: protocol::Network::Messages, account: "phone-preview".into() };
        let (_adapter, ctx, _inbox) = crate::adapters::local(key, hub);
        let _ = ctx.conversation(&ConversationRow::new("c1", ConversationKind::Direct, "Grace"));
        let account = stub_account(&ctx);
        let note = bugle::Note {
            id: "m1".into(),
            conversation: "c1".into(),
            author: "grace".into(),
            sent: 1_700_000_000,
            text: "see https://example.com/a".into(),
            status: 100,
            ..bugle::Note::default()
        };
        show(&account, &note, &[], false);
        let mut stored = ctx.stored_message("c1", "m1").unwrap().expect("the message");
        let preview = crate::unfurl::parse_html("https://example.com/a", "<html><head><title>A page</title></head></html>")
            .expect("a preview");
        stored.previews.push(preview.clone());
        ctx.message("c1", &stored).unwrap();

        show(&account, &note, &[], false);
        assert_eq!(ctx.stored_message("c1", "m1").unwrap().expect("the message").previews, [preview]);
    }

    #[test]
    fn a_full_page_keeps_reading_and_a_short_one_stops() {
        super::prove_message_search().unwrap();
    }

    #[test]
    fn location_card_omits_coordinates_from_notification_preview() {
        let loc = bugle::Location {
            lat: 37.7749,
            lng: -122.4194,
            label: "Ferry Building".into(),
            address: "1 Ferry Building, SF".into(),
        };
        let mut msg = Message::plain("m-loc", "Grace", "", 1_700_000_000, false);
        msg.card = Some(Box::new(location_card(&loc)));
        let preview = crate::store::preview_text(&msg);
        assert_eq!(preview, "Ferry Building");
        assert!(!preview.contains("37.7749"), "coordinates must not leak into notification previews");
        assert!(!preview.contains("-122.4194"), "coordinates must not leak into notification previews");
    }

    #[test]
    fn vcard_parses_folded_lines_and_masks_phone_numbers() {
        let raw = b"BEGIN:VCARD\r\nVERSION:3.0\r\nFN:Linnea\r\n  Sol\r\nORG:Harbor Co\r\nTEL;TYPE=CELL:+1 555 010 0042\r\nEMAIL:linnea@harbor.example\r\nEND:VCARD\r\n";
        let vc = parse_vcard(raw).expect("vcard parsed");
        assert_eq!(vc.name, "Linnea Sol");
        assert_eq!(vc.org, "Harbor Co");
        assert_eq!(vc.phones, ["+1 555 010 0042"]);
        assert_eq!(vc.emails, ["linnea@harbor.example"]);

        let card = vcard_card(&vc);
        assert_eq!(card.title, "Linnea Sol");
        assert_eq!(card.text, "Harbor Co");
        assert_eq!(card.footer, "Contact card");
        assert_eq!(card.fields[0].0, "Phone");
        assert!(card.fields[0].1.contains("42"));
        assert!(!card.fields[0].1.contains("555"), "phone number must be masked");
        assert_eq!(card.fields[1], ("Email".to_owned(), "linnea@harbor.example".to_owned()));
    }

    struct StubDrive;
    impl Drive for StubDrive {
        fn events(&self) -> Option<std::sync::mpsc::Receiver<Event>> { None }
        fn me(&self) -> (String, String) { ("me-1".into(), "Ada".into()) }
        fn activate(&self) -> Result<(), String> { Ok(()) }
        fn refresh(&self) -> Result<(), String> { Ok(()) }
        fn refresh_lists(&self) -> Result<(), String> { Ok(()) }
        fn history(&self, _: &str, _: Option<(&str, i64)>) -> Result<Vec<bugle::Note>, String> { Ok(Vec::new()) }
        fn older_chats(&self) -> Result<Vec<Chat>, String> { Ok(Vec::new()) }
        fn inbox_continues(&self) -> bool { false }
        fn send(&self, _: &str, _: &str, _: Option<&str>, _: Option<&str>, _: &mut dyn FnMut(&str)) -> Result<String, String> { Ok(String::new()) }
        fn upload_media(&self, _: &[u8], _: &str) -> Result<String, String> { Ok(String::new()) }
        fn send_media(&self, _: &str, _: &str, _: &[bugle::MediaPart<'_>], _: Option<&str>, _: Option<&str>, _: &mut dyn FnMut(&str)) -> Result<String, String> { Ok(String::new()) }
        fn resend(&self, _: &str) -> Result<(), String> { Ok(()) }
        fn react(&self, _: &str, _: &str, _: bool) -> Result<(), String> { Ok(()) }
        fn fetch(&self, _: &str, _: &[u8], _: &str, _: &str) -> Result<Vec<u8>, String> { Ok(Vec::new()) }
        fn thumbnails(&self, _: &[String]) -> Result<Vec<(String, Vec<u8>)>, String> { Ok(Vec::new()) }
        fn contacts(&self) -> Result<Vec<bugle::ContactEntry>, String> { Ok(Vec::new()) }
        fn get_or_create_conversation(&self, _: &[String], _: Option<&str>) -> Result<Chat, String> { Err("stub".into()) }
        fn mark_read(&self, _: &str, _: &str) -> Result<(), String> { Ok(()) }
        fn typing(&self, _: &str) -> Result<(), String> { Ok(()) }
        fn delete_message(&self, _: &str) -> Result<(), String> { Ok(()) }
        fn star_message(&self, _: &str, _: &str, _: bool) -> Result<(), String> { Ok(()) }
        fn delete_conversation(&self, _: &str) -> Result<(), String> { Ok(()) }
        fn unpair(&self) -> Result<(), String> { Ok(()) }
        fn block(&self, _: &str) -> Result<(), String> { Ok(()) }
        fn close(&self) {}
    }

    fn stub_account(ctx: &Context) -> Account {
        Account {
            ctx: ctx.clone(),
            drive: Box::new(StubDrive),
            me: "me-1".into(),
            name: "Ada".into(),
            held: Mutex::default(),
            peers: Mutex::default(),
            pictured: Mutex::default(),
            chats: Mutex::default(),
            span: Mutex::default(),
            phone: Mutex::default(),
            outbox: Mutex::default(),
            newest: Mutex::default(),
            connect_held: Mutex::default(),
            contacts: Mutex::default(),
            contacts_loaded: std::sync::atomic::AtomicBool::new(false),
            scheduled: Arc::default(),
            sims: Mutex::default(),
            send_tx: std::sync::mpsc::channel().0,
            bg_tx: std::sync::mpsc::channel().0,
            unfurls: Arc::default(),
            unfurl_queue: Arc::new(crate::unfurl::Queue::start()),
        }
    }

    #[test]
    fn a_typist_is_filed_under_the_id_their_messages_carry_and_our_own_typing_is_nobodys() {
        let hub = Arc::new(crate::hub::Hub::new(
            crate::store::Store::open(std::path::Path::new(":memory:")).expect("memory store"),
        ));
        let account_key = protocol::AccountKey { network: protocol::Network::Messages, account: "phone-test".into() };
        let (_adapter, ctx, _inbox) = crate::adapters::local(account_key, hub);
        let account = stub_account(&ctx);
        let person = |id: &str, number: &str, name: &str, is_me: bool| bugle::Participant {
            id: id.into(),
            name: name.into(),
            number: number.into(),
            is_me,
            ..bugle::Participant::default()
        };
        let me = person("me-1", "+1 555 0100", "Ada", true);
        let direct = Chat {
            id: "conv-1".into(),
            title: "Grace".into(),
            peer: "p-grace".into(),
            participants: vec![me.clone(), person("p-grace", "+1 555 0101", "Grace", false)],
            ..Chat::default()
        };
        let group = Chat {
            id: "conv-2".into(),
            title: "Crew".into(),
            group: true,
            participants: vec![me, person("p-lin", "+1 555 0102", "Lin", false)],
            ..Chat::default()
        };
        account.chats.lock().unwrap().insert("conv-1".into(), direct);
        account.chats.lock().unwrap().insert("conv-2".into(), group);
        let typist = |conversation: &str, by: &str| resolve_typist(&account, conversation, by, by);
        assert_eq!(typist("conv-1", "+15550101"), Some(("p-grace".into(), "Grace".into())));
        assert_eq!(typist("conv-2", "+1 555 0102"), Some(("p-lin".into(), "Lin".into())));
        assert_eq!(typist("conv-1", "+15550100"), None);
        assert_eq!(typist("conv-2", "+1 555 0100"), None);
        assert_eq!(typist("conv-2", "me-1"), None);
    }

    #[test]
    fn show_does_not_regress_sent_message_to_pending_and_claims_without_outgoing_flag() {
        let hub = Arc::new(crate::hub::Hub::new(
            crate::store::Store::open(std::path::Path::new(":memory:")).expect("memory store"),
        ));
        let account_key = protocol::AccountKey {
            network: protocol::Network::Messages,
            account: "phone-test".into(),
        };
        let (_adapter, ctx, _inbox) = crate::adapters::local(account_key, hub);
        let conv = "conv-1";
        let _ = ctx.conversation(&ConversationRow::new(conv, ConversationKind::Direct, "Grace"));
        let account = stub_account(&ctx);

        // 1. Store an outgoing message tracked in outbox and confirm it with status 1 (OUTGOING_COMPLETE).
        keep_copy(&account, "c-1", "relay-1");
        let mut confirmed = Message::plain("c-1", "Ada", "Hello there", 1_700_000_000, true);
        confirmed.state = SendState::Sent;
        ctx.message(conv, &confirmed).unwrap();
        let sent_ack = bugle::Note {
            id: "phone-msg-1".into(),
            conversation: conv.into(),
            author: String::new(),
            name: String::new(),
            sent: 1_700_000_000,
            text: "Hello there".into(),
            outgoing: false,
            status: 1, // OUTGOING_COMPLETE -> Progress::Sent
            tmp: "relay-1".into(),
            ..bugle::Note::default()
        };
        show(&account, &sent_ack, &[], true);

        // 2. An out-of-order UpdateEvents echo arrives with status 4 (Pending) AND outgoing=false, author="".
        //    It must still claim "c-1" from the outbox AND must NOT regress SendState::Sent back to Pending.
        let echo = bugle::Note {
            id: "phone-msg-1".into(),
            conversation: conv.into(),
            author: String::new(),
            name: String::new(),
            sent: 1_700_000_001,
            text: "Hello there".into(),
            outgoing: false,
            status: 4, // OUTGOING_SENDING -> Progress::Pending
            tmp: "relay-1".into(),
            ..bugle::Note::default()
        };
        show(&account, &echo, &[], true);

        let stored = ctx.stored_message(conv, "c-1").unwrap().expect("claimed message stored under client_id");
        assert!(stored.outgoing, "claimed outbox message must remain outgoing");
        assert_eq!(stored.state, SendState::Sent, "must not regress confirmed Sent state back to Pending");
        assert!(
            ctx.stored_message(conv, "phone-msg-1").unwrap().is_none(),
            "echo must reconcile onto optimistic client_id instead of creating a duplicate row"
        );
    }

    #[test]
    fn a_groups_transport_is_read_from_each_members_own_chat() {
        assert_eq!(transport_of([2, 2]), GroupTransport::Rcs);
        assert_eq!(transport_of([2, 1]), GroupTransport::Mms);
        assert_eq!(transport_of([1, 0]), GroupTransport::Mms, "one chat seen as SMS is enough");
        // A chat the phone has not typed, a business chat, or nobody's at all: nothing is said.
        assert_eq!(transport_of([2, 0]), GroupTransport::Unknown);
        assert_eq!(transport_of([2, 3]), GroupTransport::Unknown);
        assert_eq!(transport_of([0, 0]), GroupTransport::Unknown);
        assert_eq!(transport_of(std::iter::empty()), GroupTransport::Unknown);

        let hub = Arc::new(crate::hub::Hub::new(
            crate::store::Store::open(std::path::Path::new(":memory:")).expect("memory store"),
        ));
        let account_key = protocol::AccountKey { network: protocol::Network::Messages, account: "phone-group".into() };
        let (_adapter, ctx, _inbox) = crate::adapters::local(account_key, hub);
        let account = stub_account(&ctx);
        let person = |id: &str, number: &str, is_me: bool| bugle::Participant {
            id: id.into(),
            number: number.into(),
            is_me,
            ..bugle::Participant::default()
        };
        let me = person("me-1", "+15550100001", true);
        let direct = |id: &str, other: &str, number: &str, carrier: u64| Chat {
            id: id.into(),
            peer: other.to_owned(),
            carrier,
            participants: vec![me.clone(), person(other, number, false)],
            ..Chat::default()
        };
        let crew = Chat {
            id: "crew".into(),
            group: true,
            participants: vec![me.clone(), person("p-lin", "+15550100004", false)],
            ..Chat::default()
        };
        {
            let mut chats = account.chats.lock().unwrap();
            chats.insert("grace".into(), direct("grace", "p-grace", "+1 555 010 0002", 2));
            chats.insert("crew".into(), crew);
            chats.insert("alan".into(), direct("alan", "p-alan", "+15550100003", 1));
        }
        let chats = account.chats.lock().unwrap();
        // Numbers are compared as digits, however the phone wrote them.
        assert_eq!(chat_carrier(&chats, "+15550100002"), 2);
        assert_eq!(chat_carrier(&chats, "+1 (555) 010-0002"), 2);
        assert_eq!(chat_carrier(&chats, "+15550100003"), 1);
        assert_eq!(chat_carrier(&chats, "+15550100004"), 0, "a group chat says nothing of one person");
        assert_eq!(chat_carrier(&chats, "+15550109999"), 0, "no chat was read with this number");
        drop(chats);

        let transport = |members: &[&str]| group_transport(&account, &members.iter().map(|member| (*member).to_owned()).collect::<Vec<_>>());
        assert_eq!(transport(&["p-grace", "p-lin"]), Ok(GroupTransport::Unknown), "nothing was read with Lin");
        assert_eq!(transport(&["p-grace", "p-alan"]), Ok(GroupTransport::Mms), "Alan's chat is SMS");
        assert_eq!(transport(&["p-grace", "+1 (555) 010-0003"]), Ok(GroupTransport::Mms), "a typed number is a member too");
        assert!(matches!(transport(&["p-grace", "no-such-person"]), Err(Refusal::Refused(why)) if why.starts_with("Enter valid phone numbers")));
    }

    #[test]
    fn a_group_is_bounded_by_the_other_people_it_may_name() {
        let hub = Arc::new(crate::hub::Hub::new(
            crate::store::Store::open(std::path::Path::new(":memory:")).expect("memory store"),
        ));
        let account_key = protocol::AccountKey { network: protocol::Network::Messages, account: "phone-many".into() };
        let (_adapter, ctx, _inbox) = crate::adapters::local(account_key, hub);
        let account = stub_account(&ctx);
        let members = |count: usize| (0..count).map(|n| format!("+1555010{n:04}")).collect::<Vec<_>>();
        assert_eq!(group_numbers(&account, &members(2)).unwrap().len(), 2);
        let refused = group_numbers(&account, &members(GROUP_MAX as usize + 1)).unwrap_err();
        assert!(matches!(&refused, Refusal::Refused(why) if why.contains("at most 99 other people")), "{refused:?}");
    }

    #[test]
    fn a_one_to_one_chat_whose_other_side_has_no_id_is_resolved_by_its_own_id() {
        let hub = Arc::new(crate::hub::Hub::new(
            crate::store::Store::open(std::path::Path::new(":memory:")).expect("memory store"),
        ));
        let account_key = protocol::AccountKey { network: protocol::Network::Messages, account: "phone-plain".into() };
        let (_adapter, ctx, _inbox) = crate::adapters::local(account_key, hub);
        let account = stub_account(&ctx);
        let chat = Chat {
            id: "phone-new-15550100005".into(),
            participants: vec![
                bugle::Participant { id: "me-1".into(), number: "+15550100001".into(), is_me: true, ..bugle::Participant::default() },
                bugle::Participant { number: "+15550100005".into(), ..bugle::Participant::default() },
            ],
            ..Chat::default()
        };
        account.chats.lock().unwrap().insert(chat.id.clone(), chat);
        // Its row's `peer` is the chat's id, so that is what the window names when it picks them.
        assert_eq!(resolve_number(&account, "phone-new-15550100005").as_deref(), Some("+15550100005"));
        // A chat nobody read still comes back as typed, for the refusal that follows.
        assert_eq!(resolve_number(&account, "phone-new-15550100006").as_deref(), Some("phone-new-15550100006"));
    }

    #[test]
    fn a_participant_id_is_one_person_whatever_chat_carries_it_as_an_id_in_either_order() {
        let hub = Arc::new(crate::hub::Hub::new(
            crate::store::Store::open(std::path::Path::new(":memory:")).expect("memory store"),
        ));
        let account_key = protocol::AccountKey { network: protocol::Network::Messages, account: "phone-twin".into() };
        let (_adapter, ctx, _inbox) = crate::adapters::local(account_key, hub);
        let account = stub_account(&ctx);
        let person = |id: &str, number: &str, is_me: bool| bugle::Participant {
            id: id.into(),
            number: number.into(),
            is_me,
            ..bugle::Participant::default()
        };
        let me = person("me-1", "+15550100001", true);
        let direct = |id: &str, other: &str, number: &str, carrier: u64| Chat {
            id: id.into(),
            peer: other.to_owned(),
            carrier,
            participants: vec![me.clone(), person(other, number, false)],
            ..Chat::default()
        };
        // Grace's chat has the id `twin`, and she has a participant id of her own. Lin's
        // participant id is `twin` too: the phone does not keep the two kinds of id apart.
        let grace = direct("twin", "p-grace", "+15550100002", 2);
        let lin = direct("lin", "twin", "+15550100004", 1);
        // Whichever chat is read first, `twin` is Lin. A participant id is one person, and a chat
        // is named by its id only for a side that has no id of its own.
        for (first, second) in [(&grace, &lin), (&lin, &grace)] {
            let order = format!("{} read before {}", first.id, second.id);
            assert_eq!(number_in_chats([first, second], "twin").as_deref(), Some("+15550100004"), "{order}");
            assert_eq!(number_in_chats([first, second], "p-grace").as_deref(), Some("+15550100002"), "{order}");
        }
        let alan = direct("alan", "p-alan", "+15550100003", 2);
        {
            let mut chats = account.chats.lock().unwrap();
            chats.insert("twin".into(), grace);
            chats.insert("lin".into(), lin);
            chats.insert("alan".into(), alan);
        }
        // The same through the account's own map, whose order is not ours to choose.
        assert_eq!(resolve_number(&account, "twin").as_deref(), Some("+15550100004"));
        assert_eq!(resolve_number(&account, "p-grace").as_deref(), Some("+15550100002"), "Grace is still reached by her own id");
        assert_eq!(
            group_numbers(&account, &["twin".to_owned(), "p-grace".to_owned()]),
            Ok(vec!["+15550100004".to_owned(), "+15550100002".to_owned()]),
            "the group is asked for with Lin and Grace"
        );
        // Lin gets texts, so the group is MMS. Had `twin` been taken for Grace's chat, her RCS
        // chat and Alan's would have called the same group RCS.
        let transport = |members: &[&str]| group_transport(&account, &members.iter().map(|member| (*member).to_owned()).collect::<Vec<_>>());
        assert_eq!(transport(&["twin", "p-alan"]), Ok(GroupTransport::Mms));
    }
}
