use crate::adapters::{self, About, Adapter, Command, ForumPosts, Picture, Refusal, Reply, SearchScope};
use crate::blobs::Blobs;
use crate::hub::{lock, now, Hub, KEYCHAIN_PROMPT};
use crate::media::CallError;
use crate::session;
use crate::store::Store;
use protocol::settings;
use protocol::{
    clip, read_frame_bytes, support_dir, write_frame, CatalogKind, ConversationInfo, MediaFile, MediaKind, Outgoing, SharedKind, SpaceInfo, AccountKey, AccountStatus, CallSupport, Capabilities,
    Change, ChatListener, ChatStream, Conversation, ConversationKind, Encryption, ErrorCode, InboxCounts, Key, TopicSort,
    Link, Media, MediaRequest, Message, MessageKind, Network, NetworkStatus, Page, Person, Presence,
    Profile, Reaction, RelateAction, Relation, Request, Response, SendState, Sender, Watching,
    MUTUAL_SPACES, PAGE_LIMIT, SEARCH_MIN_CHARS, WATCH_LIMIT,
};
use std::collections::{HashMap, HashSet};
use std::io::{self, ErrorKind};
use std::path::PathBuf;
use std::sync::mpsc::{channel, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError, Weak};
use std::time::{Duration, Instant};

/// How long `wait` holds a request open when nothing changes.
const WAIT: Duration = Duration::from_secs(30);
/// How long an adapter has to answer a command the shell is waiting on.
const ANSWER: Duration = Duration::from_secs(30);
/// What an action is answered with when its adapter took longer than [`ANSWER`].
const ANSWER_LATE: &str = "the network did not answer in time. It may still go through: check before you try again";
/// A message still pending after this many seconds did not go.
const SEND_SECONDS: i64 = 60;
/// How many text sends one account may hold while it is offline.
const QUEUE_LIMIT: usize = 32;
/// A queued send older than this is not sent when the link returns.
const QUEUE_AGE: i64 = 24 * 60 * 60;
/// Shown on a queued send that aged out, with Retry under it.
const QUEUE_LATE: &str = "This waited more than a day. Send it if you still want it to go.";
/// Most conversations of a Space's tree in one answer; they are small rows.
const TREE_LIMIT: u32 = 500;
/// A people search reaches a network once the typing has paused this long, so at most one
/// query per account in that time and never one per keystroke.
const SEARCH_PAUSE: Duration = Duration::from_millis(400);
/// The same query is not sent to an account again within this long: the shell reads `People`
/// again after every result, with the query still in the box.
const SEARCH_AGAIN: Duration = Duration::from_secs(60);
/// How long sign-out waits for the adapter to end the session on the network.
const SIGN_OUT: Duration = Duration::from_secs(5);
/// Said when a sign-out stopped waiting for the network: it was asked to end the session and
/// did not answer in time, so it may still list this computer.
const SIGN_OUT_UNANSWERED: &str =
    "This computer signed out before the network answered. It may still be listed as a device there. Remove it there if it is.";
/// The largest pixel size a `Fetch` may ask a picture in.
const LARGEST: u32 = 4_096;

type Adapters = Arc<Mutex<HashMap<AccountKey, Adapter>>>;

/// People searches on their way to the networks: per account, the newest query and when it is
/// due, and the last one sent.
#[derive(Default)]
struct Searches {
    state: Mutex<Searching>,
    wake: Condvar,
}

#[derive(Default)]
struct Searching {
    waiting: HashMap<AccountKey, (String, Instant)>,
    sent: HashMap<AccountKey, (String, Instant)>,
}

impl Searches {
    /// Sends each query when its pause is over. With nothing waiting this sleeps on the condvar
    /// with no timeout, so an idle chatd is not woken for it.
    fn run(&self, adapters: &Adapters) {
        let mut state = lock(&self.state);
        loop {
            let at = Instant::now();
            let due: Vec<AccountKey> = state.waiting.iter().filter(|(_, (_, due))| *due <= at).map(|(account, _)| account.clone()).collect();
            for account in due {
                let Some((query, _)) = state.waiting.remove(&account) else {
                    continue;
                };
                state.sent.retain(|_, (_, sent)| sent.elapsed() < SEARCH_AGAIN);
                state.sent.insert(account.clone(), (query.clone(), at));
                if let Some(adapter) = lock(adapters).get(&account) {
                    adapter.command(Command::SearchPeople(query));
                }
            }
            state = match state.waiting.values().map(|(_, due)| *due).min() {
                Some(next) => self.wake.wait_timeout(state, next.saturating_duration_since(at)).unwrap_or_else(PoisonError::into_inner).0,
                None => self.wake.wait(state).unwrap_or_else(PoisonError::into_inner),
            };
        }
    }

    /// True when this query was already sent. The caller names that account on the `People`
    /// answer. It is not a new search: the shell reads the list again after every result, and
    /// nothing is said on the hub. A query already waiting is left to finish. Anything else is
    /// queued after the pause.
    fn ask(&self, account: AccountKey, query: &str) -> bool {
        let mut state = lock(&self.state);
        let fresh = state.sent.get(&account).filter(|(_, at)| at.elapsed() < SEARCH_AGAIN).map(|(sent, _)| sent.clone());
        let waiting = state.waiting.get(&account).map(|(waiting, _)| waiting.clone());
        match search_fate(fresh.as_deref(), waiting.as_deref(), query) {
            SearchFate::Repeated => {
                state.waiting.remove(&account);
                true
            }
            SearchFate::Waiting => false,
            SearchFate::Queue => {
                state.waiting.insert(account, (query.to_owned(), Instant::now() + SEARCH_PAUSE));
                drop(state);
                self.wake.notify_all();
                false
            }
        }
    }
}

/// What to do with a people search the shell just asked for again.
enum SearchFate {
    /// Sent recently. The shell is reading again, which is not a new search.
    Repeated,
    /// The same letters are already waiting out the pause.
    Waiting,
    /// New letters: send them once the pause is over.
    Queue,
}

fn search_fate(fresh_sent: Option<&str>, waiting: Option<&str>, query: &str) -> SearchFate {
    if fresh_sent == Some(query) {
        SearchFate::Repeated
    } else if waiting == Some(query) {
        SearchFate::Waiting
    } else {
        SearchFate::Queue
    }
}

/// One everywhere page: local offset `o`, and the account cursors `a` that produced this window.
/// A missing cursor or a bare number means every account, each asked with no cursor.
#[derive(serde::Serialize, serde::Deserialize)]
struct EverywhereWindow {
    o: usize,
    a: Vec<EverywhereAccount>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct EverywhereAccount {
    n: Network,
    id: String,
    c: Option<String>,
}

fn decode_everywhere(cursor: Option<&str>) -> (usize, Option<Vec<(AccountKey, Option<String>)>>) {
    let Some(cursor) = cursor else {
        return (0, None);
    };
    if let Some(rest) = cursor.strip_prefix("e1:") {
        if let Ok(parsed) = serde_json::from_str::<EverywhereWindow>(rest) {
            let accounts = parsed
                .a
                .into_iter()
                .map(|row| (AccountKey { network: row.n, account: row.id }, row.c))
                .collect();
            return (parsed.o, Some(accounts));
        }
    }
    (cursor.parse().unwrap_or(0), None)
}

fn encode_everywhere(offset: usize, accounts: &[(AccountKey, Option<String>)]) -> Option<String> {
    let body = EverywhereWindow {
        o: offset,
        a: accounts
            .iter()
            .map(|(key, cursor)| EverywhereAccount {
                n: key.network,
                id: key.account.clone(),
                c: cursor.clone(),
            })
            .collect(),
    };
    serde_json::to_string(&body).ok().map(|json| format!("e1:{json}"))
}

pub struct Chat {
    pub(crate) hub: Arc<Hub>,
    adapters: Adapters,
    /// History catch-ups asked before that account's adapter was in the map.
    held: Mutex<Vec<(AccountKey, Command)>>,
    blobs: Blobs,
    searches: Arc<Searches>,
    /// Itself, for the work a request starts that outlives the request (`ReadSessions`).
    this: OnceLock<Weak<Chat>>,
    /// Running inside an app (`start_in_process`): a `Shutdown` must not end the process.
    in_process: bool,
    /// Moving or adding this whole client to another device (`crate::transfer`).
    transfer: crate::transfer::Manager,
    /// Itself, for the transfer's host (which is made before there is an `Arc<Chat>`).
    transfer_chat: Arc<OnceLock<Weak<Chat>>>,
}

/// A refusal on its way out of a helper. Boxed, because a `Response` is large.
type Refused = Box<Response>;

/// The command a send becomes: plain text as every adapter reads it, anything more with it.
fn send_command(conversation_id: String, client_id: String, text: String, reply_to: Option<String>, with: Outgoing) -> Command {
    match with.is_plain() {
        true => Command::Send { conversation_id, client_id, text, reply_to },
        false => Command::SendWith { conversation_id, client_id, text, reply_to, with: Box::new(with) },
    }
}

/// Text with no file, voice note, picker item, or scheduled time. Those still need a connection.
fn queueable(with: &Outgoing) -> bool {
    with.files.is_empty() && with.voice.is_none() && with.pick.is_none() && with.schedule.is_none()
}

/// A send that carries only text, so a `+:name:` whole-message shortcut in it is a reaction
/// instead of a post. Files, voice or video notes, polls, picks, contacts and scheduled sends
/// stay posts.
fn plain_for_reaction(with: &Outgoing) -> bool {
    with.files.is_empty()
        && with.voice.is_none()
        && with.video.is_none()
        && with.poll.is_none()
        && with.pick.is_none()
        && with.contact.is_none()
        && with.schedule.is_none()
}

/// What a refused offline send says. A file names that it needs a connection. Nothing here
/// promises the send will go by itself.
fn offline_words(account: &AccountKey, with: &Outgoing) -> String {
    let name = account.network.label();
    if with.files.is_empty() && with.voice.is_none() {
        format!("{name} is offline.")
    } else {
        format!("{name} is offline. Files need a connection.")
    }
}

/// A Unicode emoji glyph: no ASCII letters or digits (a keycap's digit counts as emoji), no
/// `:` or `/`, and at least one non-ASCII character. Mirrors the Tiny adapter's check.
fn is_unicode_emoji(emoji: &str) -> bool {
    let mut textual = false;
    if emoji.is_empty() {
        return false;
    }
    for (at, ch) in emoji.char_indices() {
        let after = &emoji[at + ch.len_utf8()..];
        let keycap = ch.is_ascii_digit() && (after.starts_with('\u{20E3}') || after.starts_with("\u{FE0F}\u{20E3}"));
        if !keycap && (ch.is_ascii_alphanumeric() || ch == ':' || ch == '/') {
            return false;
        }
        if !ch.is_ascii() {
            textual = true;
        }
    }
    textual
}

/// A language tag Telegram can be asked for: `en`, `pt-BR`. Empty and anything else is refused.
fn translate_language(raw: &str) -> Option<String> {
    let to = raw.trim();
    let bytes = to.as_bytes();
    if bytes.is_empty()
        || bytes.len() > 16
        || !bytes[0].is_ascii_alphabetic()
        || !bytes.iter().all(|byte| byte.is_ascii_alphanumeric() || *byte == b'-' || *byte == b'_')
    {
        return None;
    }
    Some(to.to_owned())
}

fn error(code: ErrorCode, detail: impl ToString) -> Response {
    Response::Error {
        code,
        detail: detail.to_string(),
    }
}

/// Hard privacy guard: end-to-end encrypted conversations (all Signal chats and any sealed
/// Tiny/E2EE room) must never send plaintext to a network translation service.
pub(crate) fn is_e2ee_for_translation(conversation: &Key, encryption: Encryption) -> bool {
    conversation.network == Network::Signal || encryption.is_sealed()
}

fn internal(err: rusqlite::Error) -> Response {
    error(ErrorCode::Internal, err)
}

fn call_error(err: CallError) -> Response {
    match err {
        CallError::Active => error(ErrorCode::CallActive, "already in a call"),
        CallError::NoCall => error(ErrorCode::NoCall, "not in a call"),
        CallError::Media(err) => error(ErrorCode::Media, err),
    }
}

fn response_detail(response: &Response) -> String {
    match response {
        Response::Error { detail, .. } => detail.clone(),
        _ => "Couldn't place that call. Try again.".to_owned(),
    }
}

/// `TINYCLIENT_LOGIN`, or the `tinyclient-login` next to this binary.
pub(crate) fn login_path() -> io::Result<PathBuf> {
    if let Some(path) = std::env::var_os("TINYCLIENT_LOGIN") {
        return Ok(PathBuf::from(path));
    }
    Ok(std::env::current_exe()?.with_file_name(format!("tinyclient-login{}", std::env::consts::EXE_SUFFIX)))
}

/// How a web sign-in that did not finish ended, in the user's words: the helper's exit code
/// (`crates/login`), or the same code from `login::web` on a phone.
fn sign_in_ended(network: Network, code: Option<i32>) -> Response {
    let name = network.label();
    match code {
        Some(1) => error(ErrorCode::SignIn, "The sign-in window was closed."),
        Some(3) => error(ErrorCode::SignInUnreachable, format!("{name}'s sign-in page could not be loaded. Check the connection and try again.")),
        Some(4) => error(ErrorCode::SignInBlocked, format!("Your organization does not allow signing in to {name} this way.")),
        _ => error(ErrorCode::SignIn, "The sign-in window stopped before it finished."),
    }
}

/// `TINYCLIENT_TEST_KEYCHAIN_MS`: in a scratch directory, a session read takes this long, as one
/// held up by a keychain prompt does. Never read otherwise.
fn test_keychain_delay() -> Option<Duration> {
    if session::enabled() {
        return None;
    }
    std::env::var("TINYCLIENT_TEST_KEYCHAIN_MS").ok()?.parse().ok().map(Duration::from_millis)
}

/// `TINYCLIENT_TEST_PANIC`: in a scratch directory, a `Find` for this query panics while it holds
/// the store, as a bug in one request would. Never read otherwise.
fn test_panic(query: &str) -> bool {
    !session::enabled() && std::env::var("TINYCLIENT_TEST_PANIC").is_ok_and(|panics| panics == query)
}

impl Chat {
    /// Everything but the sessions: those are read by [`serve`] once the socket answers
    /// (`read_sessions`), because a keychain read can wait on the user for as long as they like.
    pub fn new(store: Store) -> Chat {
        Chat::build(store, false)
    }

    /// The same core for a process that is an app (phones): see `shutdown`.
    pub fn in_process(store: Store) -> Chat {
        Chat::build(store, true)
    }

    fn build(store: Store, in_process: bool) -> Chat {
        let hub = Arc::new(Hub::new(store));
        let adapters: Adapters = Arc::default();
        let transfer_chat: Arc<OnceLock<Weak<Chat>>> = Arc::default();
        let host: Arc<dyn crate::transfer::Host> = Arc::new(TransferHost { hub: hub.clone(), adapters: adapters.clone(), chat: transfer_chat.clone() });
        crate::transfer::apply::register_live_host(host.clone());
        let told = hub.clone();
        let transfer = crate::transfer::Manager::new(host, Arc::new(move |state: &protocol::DeviceTransferState| told.transfer_changed(state.clone())));
        let chat = Chat {
            blobs: Blobs::new(hub.clone(), support_dir().join("media")),
            hub,
            adapters,
            held: Mutex::new(Vec::new()),
            searches: Arc::default(),
            this: OnceLock::new(),
            in_process,
            transfer,
            transfer_chat,
        };
        // A call that fails here (mediad died, a deadline passed) is still up on the network
        // until the adapter leaves: the other side would go on ringing, the channel go on
        // showing us.
        let adapters = chat.adapters.clone();
        chat.hub.calls.on_failure(move |conversation| {
            if let Some(adapter) = lock(&adapters).get(&conversation.account()) {
                adapter.command(Command::CallLeave(conversation.id.clone()));
            }
        });
        // What mediad has for a Tiny server's live socket (its end-to-end encryption) goes out
        // through that account's adapter.
        let adapters = chat.adapters.clone();
        chat.hub.calls.on_signal(move |conversation, frame| {
            if let Some(adapter) = lock(&adapters).get(&conversation.account()) {
                adapter.command(Command::Tiny(adapters::tiny::live::Ask::E2ee { frame }));
            }
        });
        let adapters = chat.adapters.clone();
        chat.hub.calls.on_telegram_signal(move |conversation, data| {
            if conversation.network != Network::Telegram {
                return;
            }
            if let Some(adapter) = lock(&adapters).get(&conversation.account()) {
                adapter.command(Command::TelegramCallSignal { conversation_id: conversation.id.clone(), data });
            }
        });
        let adapters = chat.adapters.clone();
        chat.hub.calls.on_speaking(move |conversation, _user_id, speaking| {
            if conversation.network != Network::Telegram {
                return;
            }
            if let Some(adapter) = lock(&adapters).get(&conversation.account()) {
                adapter.command(Command::TelegramCallSpeaking { conversation_id: conversation.id.clone(), speaking });
            }
        });
        let adapters = chat.adapters.clone();
        chat.hub.calls.on_offer(move |conversation, sdp| {
            if let Some(adapter) = lock(&adapters).get(&conversation.account()) {
                adapter.command(Command::Tiny(adapters::tiny::live::Ask::Offer { sdp }));
            }
        });
        let adapters = chat.adapters.clone();
        chat.hub.calls.on_ice(move |conversation, candidate| {
            if let Some(adapter) = lock(&adapters).get(&conversation.account()) {
                adapter.command(Command::CallIce {
                    conversation_id: conversation.id.clone(),
                    candidate,
                });
            }
        });
        // Tiny media dropped, or came back, while the call is still up. The live socket joins
        // again, or notes that the link held. A Discord call does this inside mediad.
        let adapters = chat.adapters.clone();
        chat.hub.calls.on_tiny_down(move |conversation| {
            if conversation.network != Network::Tiny {
                return;
            }
            if let Some(adapter) = lock(&adapters).get(&conversation.account()) {
                adapter.command(Command::Tiny(adapters::tiny::live::Ask::Resume));
            }
        });
        let adapters = chat.adapters.clone();
        chat.hub.calls.on_tiny_up(move |conversation| {
            if conversation.network != Network::Tiny {
                return;
            }
            if let Some(adapter) = lock(&adapters).get(&conversation.account()) {
                adapter.command(Command::Tiny(adapters::tiny::live::Ask::Settled));
            }
        });
        let adapters = chat.adapters.clone();
        let hub_for_rec = chat.hub.clone();
        chat.hub.recorder.on_activity(move |conversation, activity| {
            if conversation.network != Network::Telegram {
                return;
            }
            let account = conversation.account();
            if hub_for_rec.link(&account) == Link::Connected && hub_for_rec.settings().typing(&account) {
                if let Some(adapter) = lock(&adapters).get(&account) {
                    adapter.command(Command::Typing { conversation_id: conversation.id.clone(), activity });
                }
            }
        });
        let (searches, adapters) = (chat.searches.clone(), chat.adapters.clone());
        let spawned = std::thread::Builder::new().name("search".into()).stack_size(256 * 1024).spawn(move || searches.run(&adapters));
        if let Err(err) = spawned {
            tracing::warn!("chatd: people search: {err}");
        }
        // A seeded demo serves its own accounts.
        lock(&chat.adapters).extend(crate::demo::attach(&chat.hub));
        // Whatever was on its way when chatd last stopped did not go. A text send queued while
        // the account was offline stays, unless it has already waited more than a day.
        let _ = chat.hub.store().fail_pending(i64::MAX, "tinyclient was restarted before this was sent.");
        let _ = chat.hub.store().fail_queued(now() - QUEUE_AGE, QUEUE_LATE);
        // Expiry and retention run behind the socket. A message whose own timer ran out goes at
        // its moment, online or not — the thread sleeps until then, at most a minute, and
        // wakes sooner when a message with a timer arrived. Retention runs about a minute after
        // the boot, then once a day, and when its setting changes. Never inside the boot: the
        // sign-in writes months of chats into the store while this would be deleting rows of
        // it (a minute's expiry is one indexed delete, and fine even then). A thread sleeping
        // between the runs costs nothing.
        const AFTER_BOOT: Duration = Duration::from_secs(60);
        const EXPIRY_EVERY: Duration = Duration::from_secs(60);
        const PENDING_EVERY: Duration = Duration::from_secs(10);
        const RETENTION_EVERY: Duration = Duration::from_secs(86_400);
        let hub = chat.hub.clone();
        std::thread::spawn(move || {
            let boot = Instant::now();
            // Retention ran last then; its first run comes at the boot's minute.
            let mut pruned: Option<Instant> = None;
            let mut pending_checked = Instant::now();
            loop {
                // Sleep until the next message's own timer runs out or the next pending-send
                // sweep (every 10 s), whichever comes first — and shorter still when a message
                // with a timer arrived or retention is asked for.
                let cap = if pruned.is_none() { AFTER_BOOT } else { EXPIRY_EVERY }
                    .min(PENDING_EVERY.saturating_sub(pending_checked.elapsed()));
                let wait = match hub.store().until_expiry(now()) {
                    Ok(at) => at.map_or(cap, |at| at.min(cap)),
                    Err(_) => cap,
                };
                let (asked, _) = hub.prune_due(wait);
                // Whatever ran out is gone from the store, online or not; the conversations it
                // was in are read again. Release the store lock before announcing changes.
                let expired = hub.store().expire(now());
                match expired {
                    Ok(gone) => {
                        for conversation in gone {
                            hub.changed(Change::Messages { conversation: conversation.clone() });
                            hub.changed(Change::Conversation { conversation });
                        }
                    }
                    Err(err) => tracing::warn!("chatd: messages past their time: {err}"),
                }
                // Sweep stuck pending/queued sends every 10 s without waiting for a messages read,
                // excluding active file uploads so uploads over 60 s are never falsely failed.
                if pending_checked.elapsed() >= PENDING_EVERY {
                    pending_checked = Instant::now();
                    let swept = {
                        let mut store = hub.store();
                        store
                            .fail_pending_excluding(
                                now() - SEND_SECONDS,
                                "The network did not answer.",
                                crate::blobs::upload::is_active,
                            )
                            .and_then(|failed| {
                                let aged = store.fail_queued(now() - QUEUE_AGE, QUEUE_LATE)?;
                                Ok((failed, aged))
                            })
                    };
                    match swept {
                        Ok((failed, aged)) => {
                            let mut seen = Vec::new();
                            for conversation in failed.into_iter().chain(aged) {
                                if !seen.contains(&conversation) {
                                    seen.push(conversation.clone());
                                    hub.changed(Change::Messages { conversation });
                                }
                            }
                        }
                        Err(err) => tracing::warn!("chatd: pending send sweep: {err}"),
                    }
                }
                // Retention: about a minute after the boot, then once a day, or at once when
                // asked. Its scans are worth skipping while the boot's sign-in writes months
                // of chats; a minute's expiry is one indexed delete and waits its turn.
                if pruned.is_some_and(|at| at.elapsed() >= RETENTION_EVERY)
                    || asked
                    || (pruned.is_none() && boot.elapsed() >= AFTER_BOOT)
                {
                    let days = hub.settings().number(settings::KEEP_DAYS);
                    let pruned_count = hub.store().prune(now(), days);
                    match pruned_count {
                        Ok(0) | Err(_) => {}
                        Ok(gone) => {
                            tracing::warn!("chatd: pruned {gone} old messages");
                            // What is on screen may be gone.
                            hub.reset();
                        }
                    }
                    pruned = Some(Instant::now());
                }
            }
        });
        chat
    }

    /// Reads each network's session from the keychain and connects its accounts, on a thread of
    /// its own, while the socket answers. `Status.keychain` says what it is doing; a read that
    /// sits behind a macOS prompt is `waiting`. After the first read of every network, the
    /// cache of accounts with no session left goes.
    pub fn read_sessions(chat: &Arc<Chat>, networks: Vec<Network>, first: bool) {
        let networks: Vec<Network> = networks.into_iter().filter(|network| adapters::supported(*network)).collect();
        chat.hub.reading(&networks);
        let chat = chat.clone();
        let spawned = std::thread::Builder::new().name("sessions".into()).stack_size(256 * 1024).spawn(move || {
            // The networks whose accounts are known for certain: no session at all, or a session
            // whose every account started. Only their leftovers are forgotten. A start that
            // failed, a refused keychain or a network this build does not speak keeps its cache.
            let mut settled = Vec::new();
            for network in networks {
                match chat.read_session(network) {
                    session::Stored::Found(session) => {
                        // A test's handed-over session may stand for one just signed in (#1121).
                        let follows = if session::signed_in_a_moment_ago(network) { adapters::Follows::SignIn } else { adapters::Follows::Stored };
                        match chat.connect(network, &session, follows) {
                            Ok(()) => settled.push(network),
                            Err(err) => {
                                tracing::warn!("chatd: {}: {err}; keeping its cache", network.label());
                                // accounts() or start can fail before an adapter is inserted.
                                // Without a link, status drops the account as SignedOut, shows()
                                // is false, and the open pane clears even though the cache stays.
                                mark_network_down(&chat.hub, network, &session, &err);
                            }
                        }
                        chat.hub.read_now(network, false, false);
                    }
                    session::Stored::Absent => {
                        settled.push(network);
                        chat.hub.read_now(network, false, false);
                    }
                    // A refused keychain prompt is not a sign-out. What was cached stays, and
                    // `ReadSessions` (or the next start) asks again.
                    session::Stored::Unreadable(why) => {
                        tracing::warn!("chatd: {}: the keychain did not hand over the session ({why}); keeping its cache", network.label());
                        chat.hub.read_now(network, false, true);
                    }
                }
            }
            if first {
                chat.forget_strangers(&settled);
            }
        });
        if let Err(err) = spawned {
            tracing::warn!("chatd: sessions: {err}");
        }
    }

    /// One network's session. The read itself runs on a thread of its own so that one not
    /// answered within [`KEYCHAIN_PROMPT`] can be told as a prompt on screen while it waits.
    fn read_session(&self, network: Network) -> session::Stored {
        self.hub.read_now(network, true, false);
        let (done, read) = channel();
        let spawned = std::thread::Builder::new().name("keychain".into()).stack_size(128 * 1024).spawn(move || {
            if let Some(delay) = test_keychain_delay() {
                std::thread::sleep(delay);
            }
            let _ = done.send(session::read_waiting(network));
        });
        if let Err(err) = spawned {
            return session::Stored::Unreadable(err.to_string());
        }
        match read.recv_timeout(KEYCHAIN_PROMPT) {
            Ok(stored) => stored,
            Err(_) => {
                self.hub.read_waiting();
                read.recv().unwrap_or_else(|_| session::Stored::Unreadable("the keychain read ended without an answer".to_owned()))
            }
        }
    }

    /// Starts an adapter for every account in a network's session.
    fn connect(&self, network: Network, session: &str, follows: adapters::Follows) -> Result<(), String> {
        self.start_accounts(network, session, None, follows)
    }

    /// Starts adapters from a session. `only` starts that account and leaves every other
    /// adapter of the network running. `follows` says whether the person has just signed in.
    /// An account that does not start leaves the others to start; the first error is answered.
    fn start_accounts(&self, network: Network, session: &str, only: Option<&str>, follows: adapters::Follows) -> Result<(), String> {
        let mut started = false;
        let mut failed = Ok(());
        for signed in adapters::accounts(network, session)? {
            if only.is_some_and(|id| signed.account != id) {
                continue;
            }
            started = true;
            let account = AccountKey {
                network,
                account: signed.account,
            };
            let named = self.hub.store().set_account(&account, &signed.name, "");
            named.map_err(|err| err.to_string())?;
            let adapter = match adapters::start(account.clone(), &signed.session, self.hub.clone(), follows) {
                Ok(adapter) => adapter,
                Err(why) => {
                    failed = failed.and(Err(why));
                    continue;
                }
            };
            // Insert and take the catch-ups under one hold, so an ask that arrives in
            // between is either queued here or delivered to the adapter, not dropped.
            let ready = {
                let mut adapters = lock(&self.adapters);
                adapters.insert(account.clone(), adapter);
                self.take_held(&account)
            };
            for command in ready {
                self.command(&account, command);
            }
        }
        if only.is_some() && !started {
            return Err("that workspace is not in the session".to_owned());
        }
        failed
    }

    /// History catch-ups queued for `account` before its adapter existed.
    fn take_held(&self, account: &AccountKey) -> Vec<Command> {
        let mut held = lock(&self.held);
        let mut keep = Vec::new();
        let mut ready = Vec::new();
        for (key, command) in held.drain(..) {
            if key == *account {
                ready.push(command);
            } else {
                keep.push((key, command));
            }
        }
        *held = keep;
        ready
    }

    /// Drops the cache of accounts that no longer have a session: signed out while chatd was
    /// down, or renamed by a newer adapter. A scratch directory has no sessions at all and keeps
    /// what was seeded into it.
    fn forget_strangers(&self, settled: &[Network]) {
        if !session::enabled() {
            return;
        }
        let stored = self.hub.store().accounts().unwrap_or_default();
        for account in stored.into_iter().map(|row| row.key) {
            if !settled.contains(&account.network) {
                continue;
            }
            if !lock(&self.adapters).contains_key(&account) {
                self.forget(&account);
            }
        }
    }

    fn forget(&self, account: &AccountKey) {
        lock(&self.held).retain(|(key, _)| key != account);
        self.hub.player.forget(&self.hub, account);
        self.blobs.forget(account);
        if let Err(err) = self.hub.store().forget(account) {
            tracing::warn!("chatd: {}: {err}", account.network.label());
        }
        self.hub.reload_settings();
        self.hub.forget_all_live(account);
    }

    /// Stores a setting and has whatever reads it take it up now.
    fn set(&self, scope: String, key: String, value: Option<String>) -> Response {
        let allowed = match &value {
            Some(value) => settings::valid(&scope, &key, value),
            None => settings::known(&scope, &key),
        };
        if !allowed {
            return error(ErrorCode::Refused, format!("{key} cannot be {value:?} here"));
        }
        if let Err(err) = self.hub.set_setting(&scope, &key, value.clone()) {
            return internal(err);
        }
        match key.as_str() {
            settings::NOTIFY_ABOUT => {
                if let Some(conversation) = settings::conversation_key_of(&scope) {
                    if conversation.network == Network::Tiny {
                        let muted = value.as_deref() == Some("off");
                        if self.hub.store().set_muted(&conversation, muted).unwrap_or(false) {
                            self.hub.changed(Change::Conversation { conversation });
                            self.hub.changed(Change::Status);
                        }
                    }
                }
            }
            // The people of a Mattermost server are named again, by what the adapter was told.
            settings::MATTERMOST_NAMES => {
                for (account, adapter) in lock(&self.adapters).iter() {
                    if account.network == Network::Mattermost {
                        adapter.command(Command::NamesChanged);
                    }
                }
            }
            settings::KEEP_DAYS => self.hub.prune_soon(),
            settings::CACHE_MB => self.blobs.cap_changed(),
            settings::SOUNDS
            | settings::CUE_JOINS
            | settings::CUE_MINE
            | settings::CUE_CONNECTION
            | settings::CUE_VOLUME
            | settings::VOICE_VOLUME
            | settings::SENSITIVITY
            | settings::PUSH_TO_TALK
            | settings::PTT_RELEASE_MS
            | settings::ECHO_CANCELLATION
            | settings::NOISE_SUPPRESSION
            | settings::AUTO_GAIN
            | settings::INPUT_VOLUME
            | settings::VOICE_QUALITY
            | settings::CAMERA_QUALITY
            | settings::CAMERA_MIRROR
            | settings::CAMERA_BLUR => self.hub.calls.retune(&self.hub),
            settings::INPUT | settings::OUTPUT | settings::CAMERA => self.hub.calls.redevice(&self.hub),
            // `set_setting` has already moved chatd's own ceiling.
            settings::LOG_LEVEL => self.hub.calls.relevel(),
            _ => {}
        }
        Response::Ok
    }

    /// Reset all (B3). The cache cap and retention go back to their defaults with the rest.
    fn reset_settings(&self) -> Response {
        if let Err(err) = self.hub.reset_settings() {
            return internal(err);
        }
        self.blobs.cap_changed();
        self.hub.prune_soon();
        self.hub.calls.retune(&self.hub);
        self.hub.calls.redevice(&self.hub);
        self.hub.calls.relevel();
        Response::Ok
    }

    /// Bytes on this Mac: the database with its journal, and the cached files.
    fn storage(&self) -> Response {
        let dir = support_dir();
        let size = |name: &str| std::fs::metadata(dir.join(name)).map_or(0, |meta| meta.len());
        let messages = size("chat.sqlite") + size("chat.sqlite-wal") + size("chat.sqlite-shm");
        Response::Storage { messages, files: self.blobs.bytes(), chats: self.hub.store().chat_cache(40).unwrap_or_default() }
    }

    /// Clear (D3): the files, then the messages, then every window reads what is left.
    fn clear(&self) -> Response {
        self.blobs.clear();
        if let Err(err) = self.hub.store().clear_cache() {
            return internal(err);
        }
        self.hub.reset();
        Response::Ok
    }

    /// chatd stops: the call is left on the network first, and the answer goes out before the
    /// process does.
    fn shutdown(&self) -> Response {
        // Inside an app the core is the app's: exiting would close the window too. Refused, not
        // answered Ok, so no caller reads a stop that did not happen.
        if self.in_process {
            return error(ErrorCode::Unsupported, "chatd runs inside the app and stops when the app does");
        }
        if let Some(conversation) = self.hub.calls.end(&self.hub) {
            self.command(&conversation.account(), Command::CallLeave(conversation.id));
        }
        let spawned = std::thread::Builder::new().name("shutdown".into()).stack_size(64 * 1024).spawn(|| {
            // Time for this answer to be written and the adapter to say goodbye.
            std::thread::sleep(Duration::from_millis(300));
            tracing::warn!("chatd: asked to stop, exiting");
            std::process::exit(0);
        });
        if spawned.is_err() {
            std::process::exit(0);
        }
        Response::Ok
    }

    fn command(&self, account: &AccountKey, command: Command) {
        let adapters = lock(&self.adapters);
        if let Some(adapter) = adapters.get(account) {
            adapter.command(command);
            return;
        }
        // A catch-up asked while this account's adapter is still starting. Dropping it
        // leaves the stored page on screen: the list refresh that follows is not a
        // message change, so the pane does not ask again.
        if kept_without_adapter(&command) {
            lock(&self.held).push((account.clone(), command));
        }
    }

    /// Asks an account's adapter something and waits for its answer.
    fn ask<T>(&self, account: &AccountKey, command: impl FnOnce(Reply<T>) -> Command) -> Result<T, Refused> {
        let (reply, answer) = channel();
        match lock(&self.adapters).get(account) {
            Some(adapter) => adapter.command(command(reply)),
            None => {
                let why = format!("{} is not signed in", account.network.label());
                return Err(Box::new(error(ErrorCode::Unsupported, why)));
            }
        }
        let refused = match answer.recv_timeout(ANSWER) {
            Ok(Ok(answer)) => return Ok(answer),
            Ok(Err(Refusal::Unsupported)) => error(
                ErrorCode::Unsupported,
                format!("{} cannot do this yet", account.network.label()),
            ),
            Ok(Err(Refusal::Refused(why))) => error(ErrorCode::Refused, why),
            // The command is still in the adapter's inbox and may yet run, so this does not
            // say it failed: a second try could do it twice.
            Err(RecvTimeoutError::Timeout) => error(ErrorCode::Offline, ANSWER_LATE),
            Err(RecvTimeoutError::Disconnected) => error(ErrorCode::Offline, "the network did not answer"),
        };
        Err(Box::new(refused))
    }

    fn status(&self) -> Response {
        self.status_saying("")
    }

    /// The status, with `notice` as the one thing to tell the person about the request it answers.
    fn status_saying(&self, notice: &str) -> Response {
        let (call, running, ring) = if let Some(sim) = crate::demo::sim_call_status() {
            sim
        } else {
            let (call, running) = self.hub.calls.describe();
            (call, running, self.hub.calls.aside())
        };
        let links = self.hub.links();
        let keychain = self.hub.keychain();
        let pending = self.hub.sessions_pending();
        let stored = self.hub.store().accounts().unwrap_or_default();
        let mut accounts: Vec<AccountStatus> = stored
            .into_iter()
            .map(|row| {
                let linked = links.iter().find(|linked| linked.account == row.key);
                let doing = match row.me.as_str() {
                    "" => crate::hub::Doing::default(),
                    me => self.hub.doing(&Key::new(&row.key, me)),
                };
                // An account whose session is still being read, or was refused, is kept on
                // screen as offline with the reason, never dropped as signed out.
                let network = row.key.network;
                let unread_session = match linked {
                    Some(_) => None,
                    None if keychain.denied.contains(&network) => Some(session::STORE_REFUSED),
                    None if keychain.waiting == Some(network) => Some(session::STORE_WAITING),
                    None if pending.contains(&network) => Some(""),
                    None => None,
                };
                AccountStatus {
                    link: match unread_session {
                        Some(_) => Link::Offline,
                        None => linked.map_or(Link::SignedOut, |linked| linked.link),
                    },
                    detail: match unread_session {
                        Some(words) => words.to_owned(),
                        None => linked.map_or_else(String::new, |linked| linked.detail.clone()),
                    },
                    reconnecting: linked.is_some_and(|linked| linked.reconnecting),
                    required: linked.map_or_else(String::new, |linked| linked.required.clone()),
                    ended_soon_after_sign_in: linked.is_some_and(|linked| linked.ended_soon_after_sign_in),
                    key: row.key,
                    name: row.name,
                    me: row.me,
                    attention: row.attention,
                    unread: row.unread,
                    avatar: row.avatar,
                    presence: doing.presence,
                    status: doing.status,
                    status_emoji: doing.emoji,
                    status_until: doing.status_until,
                    can: linked.map_or_else(Capabilities::default, |linked| linked.can),
                    send_as: linked.map_or_else(Vec::new, |linked| linked.send_as.clone()),
                }
            })
            .collect();
        accounts.retain(|account| account.link != Link::SignedOut || !session::enabled());
        Response::Status {
            networks: Network::ALL
                .into_iter()
                .map(|network| NetworkStatus {
                    network,
                    // The rail trusts this link. A session still in the keychain, or waiting on
                    // it, has no live link yet and would otherwise read as signed out.
                    link: published_link(
                        self.hub.network_link(network),
                        accounts.iter().filter(|account| account.key.network == network).map(|account| account.link),
                    ),
                })
                .collect(),
            accounts,
            media: if running { Media::Running } else { Media::Stopped },
            call,
            ring,
            seq: self.hub.seq(),
            keychain,
            started: self.hub.started,
            session: protocol::log_policy::session_id().to_owned(),
            notice: notice.to_owned(),
        }
    }

    /// Whether this account's cached chats and messages may be shown. A signed-out account keeps
    /// them on disk so the next sign-in has them, and the window is shown none of them. A
    /// keychain read still in progress is not a sign-out. Scratch directories have no sessions
    /// and keep showing what was seeded.
    fn shows(&self, account: &AccountKey) -> bool {
        if !session::enabled() {
            return true;
        }
        if self.hub.link(account) != Link::SignedOut {
            return true;
        }
        let network = account.network;
        let keychain = self.hub.keychain();
        keychain.denied.contains(&network)
            || keychain.waiting == Some(network)
            || self.hub.sessions_pending().contains(&network)
    }

    /// Accounts whose stored rows must not be listed.
    fn withheld(&self) -> Vec<AccountKey> {
        if !session::enabled() {
            return Vec::new();
        }
        self.hub
            .store()
            .accounts()
            .unwrap_or_default()
            .into_iter()
            .map(|row| row.key)
            .filter(|key| !self.shows(key))
            .collect()
    }

    /// A row as the shell is told it: what is stored, and who is in it right now.
    fn row(&self, mut conversation: Conversation) -> Conversation {
        // A Slack conversation can hold a huddle, which is handed off rather than native, so
        // the network names it here.
        if conversation.kind == ConversationKind::Voice
            || conversation.call == CallSupport::Native
            || matches!(conversation.key.network, Network::Telegram | Network::Slack)
        {
            conversation.occupants = self.hub.occupants(&conversation.key);
        }
        if conversation.key.network == Network::Discord && conversation.kind == ConversationKind::Voice {
            conversation.topic = self.hub.voice_status(&conversation.key).unwrap_or_default();
        }
        conversation.slowmode_until = if conversation.slowmode_seconds == 0 || conversation.rights.slowmode_exempt {
            None
        } else {
            self.hub.slowmode_until(&conversation.key)
        };
        conversation.pending_requests = self.hub.pending_requests(&conversation.key);
        conversation
    }

    fn rows(&self, conversations: Vec<Conversation>) -> Vec<Conversation> {
        conversations.into_iter().map(|conversation| self.row(conversation)).collect()
    }

    /// People as the shell is told them: what is stored, and what they are doing now.
    fn with_presence(&self, mut people: Vec<Person>) -> Vec<Person> {
        for person in &mut people {
            let doing = self.hub.doing(&person.key);
            person.presence = doing.presence;
            person.emoji = doing.emoji;
            person.activity = doing.activity.map(Box::new);
            if !doing.status.is_empty() {
                person.status = doing.status;
            }
        }
        people
    }

    fn people(
        &self,
        network: Option<Network>,
        relation: Option<Relation>,
        query: Option<String>,
        offset: u32,
        limit: u32,
    ) -> Response {
        let query = query.map(|query| query.trim().to_owned()).filter(|query| !query.is_empty());
        // An explicit Telegram username lookup still searches cached display names/handles.
        let cached_query = query.as_deref().map(|query| query.trim_start_matches('@'));
        let found = self.hub.store().people(network, relation, cached_query, offset, limit.min(PAGE_LIMIT));
        let mut settled = Vec::new();
        if let (Some(query), 0) = (&query, offset) {
            // The cache answers at once; the network's own search lands as a `People` change,
            // once the typing has paused and only for a query long enough to mean something.
            // One already sent is named on this answer instead, so the shell does not wait
            // for a change that will not come.
            let worth = query.chars().count() >= SEARCH_MIN_CHARS;
            for linked in self.hub.links() {
                let account = linked.account;
                if worth && linked.link == Link::Connected && network.is_none_or(|network| network == account.network) {
                    if self.searches.ask(account.clone(), query) {
                        settled.push(account);
                    }
                }
            }
        }
        match found {
            Ok((people, total)) => Response::People {
                people: self.with_presence(people),
                total,
                settled,
            },
            Err(err) => internal(err),
        }
    }

    fn watch(&self, mut watching: Watching) -> Response {
        watching.people.truncate(WATCH_LIMIT);
        watching.rows.truncate(protocol::ROWS_WATCHED);
        self.fill_previews(&watching.rows);
        let people = {
            let store = self.hub.store();
            let known = watching.people.iter().filter_map(|person| store.person(person).ok().flatten());
            known.collect()
        };
        let typists = watching.conversation.as_ref().map_or_else(Vec::new, |open| self.hub.typists(open));
        // Focus alone is chatd's own business (notifications): the networks are not told again.
        // `active` (focus + recent input) IS compared so Teams can send `user.activity` heartbeats.
        let mut before = (*self.hub.watching()).clone();
        before.focused = watching.focused;
        let for_networks = before != watching;
        if self.hub.watch(watching) && for_networks {
            let watching = self.hub.watching();
            for adapter in lock(&self.adapters).values() {
                adapter.command(Command::Watch(watching.clone()));
            }
        }
        Response::Watching {
            people: self.with_presence(people),
            typists,
        }
    }

    /// Rows on screen with no preview line are asked of their network, each once, paced by
    /// the adapter. Never on Discord: a fetch per DM is the burst that flags accounts there.
    fn fill_previews(&self, rows: &[Key]) {
        let wanted: Vec<Key> = rows.iter().filter(|row| row.network != Network::Discord).cloned().collect();
        if wanted.is_empty() {
            return;
        }
        let missing = self.hub.store().previewless(&wanted).unwrap_or_default();
        let mut by_account: HashMap<AccountKey, Vec<String>> = HashMap::new();
        for row in self.hub.ask_previews(missing) {
            by_account.entry(row.account()).or_default().push(row.id);
        }
        for (account, ids) in by_account {
            if self.hub.link(&account) == Link::Connected {
                self.command(&account, Command::Previews(ids));
            }
        }
    }

    /// A Slack or Teams thread id names its parent, so the conversation can exist before the
    /// network has a reply in it. Opening or sending is what records it. Discord's thread is a
    /// new channel (`StartThread`) and is not derived from the id.
    fn ensure_thread(&self, conversation: &Key) -> rusqlite::Result<()> {
        let mut store = self.hub.store();
        if store.conversation(conversation)?.is_some() {
            return Ok(());
        }
        let Some((parent_id, root_id)) = derivable_thread(conversation) else {
            return Ok(());
        };
        let parent_key = Key { id: parent_id.clone(), ..conversation.clone() };
        let Some(parent) = store.conversation(&parent_key)? else {
            return Ok(());
        };
        if parent.kind == ConversationKind::Thread {
            return Ok(());
        }
        // A Teams chat quotes. Only a channel's reply chain is a thread.
        if conversation.network == Network::Teams
            && !matches!(parent.kind, ConversationKind::Channel | ConversationKind::Announcement)
        {
            return Ok(());
        }
        let title = match conversation.network {
            Network::Teams => {
                let text = store.message(&parent_key, &root_id)?.map(|message| message.text).unwrap_or_default();
                let title = first_line(&text, 40);
                if title.is_empty() { "Replies".to_owned() } else { title }
            }
            Network::Slack | Network::Mattermost => {
                if parent.kind.is_direct() {
                    format!("Thread with {}", parent.title)
                } else {
                    format!("Thread in {}", parent.title)
                }
            }
            _ => return Ok(()),
        };
        let mut row = crate::store::ConversationRow::new(&conversation.id, ConversationKind::Thread, title);
        row.parent = Some(parent_id);
        row.root = Some(root_id);
        row.private = parent.private;
        row.read_only = parent.read_only;
        let account = conversation.account();
        store.upsert_conversation(&account, &row)?;
        drop(store);
        self.hub.changed(Change::Conversation { conversation: conversation.clone() });
        Ok(())
    }

    /// Discord creates the thread channel (attached to a message or standalone). The adapter
    /// records the conversation before answering.
    fn start_thread(
        &self,
        conversation: Key,
        message: Option<String>,
        name: String,
        private: bool,
        auto_archive_minutes: Option<u32>,
        first_message: String,
    ) -> Response {
        if conversation.network != Network::Discord {
            return error(ErrorCode::Unsupported, format!("{} cannot do this yet", conversation.network.label()));
        }
        if let Err(refused) = self.online(&conversation.account()) {
            return *refused;
        }
        if let Some(minutes) = auto_archive_minutes {
            if !matches!(minutes, 60 | 1440 | 4320 | 10080) {
                return error(ErrorCode::Refused, "Unsupported auto-archive duration.");
            }
        }
        let parent = match self.hub.store().conversation(&conversation) {
            Ok(Some(parent)) => parent,
            Ok(None) => return error(ErrorCode::NotFound, "no such conversation"),
            Err(err) => return internal(err),
        };
        if !matches!(parent.kind, ConversationKind::Channel | ConversationKind::Announcement) {
            return error(ErrorCode::Refused, "A thread can only be started in a channel.");
        }
        let message = message.filter(|id| !id.trim().is_empty());
        let name = if let Some(ref message_id) = message {
            if private {
                return error(ErrorCode::Refused, "A thread started from a message cannot be private.");
            }
            let stored = match self.hub.store().message(&conversation, message_id) {
                Ok(Some(stored)) => stored,
                Ok(None) => return error(ErrorCode::NotFound, "no such message"),
                Err(err) => return internal(err),
            };
            if stored.deleted || matches!(stored.kind, MessageKind::System) {
                return error(ErrorCode::Refused, "That message cannot start a thread.");
            }
            if !name.trim().is_empty() {
                thread_name(&name)
            } else {
                thread_name(&stored.text)
            }
        } else {
            if name.trim().is_empty() {
                return error(ErrorCode::Refused, "Enter a name for the thread.");
            }
            if private && parent.kind == ConversationKind::Announcement {
                return error(ErrorCode::Refused, "Private threads cannot be created in an announcement channel.");
            }
            thread_name(&name)
        };
        let conversation_id = conversation.id.clone();
        let started = self.ask(&conversation.account(), |reply| Command::StartThread {
            conversation_id,
            message_id: message,
            name,
            private,
            auto_archive_minutes,
            first_message,
            reply,
        });
        let id = match started {
            Ok(id) => id,
            Err(refused) => return *refused,
        };
        match self.hub.store().conversation(&Key::new(&conversation.account(), id)) {
            Ok(Some(thread)) => Response::Conversation { conversation: self.row(thread) },
            Ok(None) => error(ErrorCode::Internal, "the thread started, but was not recorded"),
            Err(err) => internal(err),
        }
    }

    /// The topics of a forum, or, asked as the shell asks when it opens one, the topic that
    /// open lands on. The landing's topics are asked of the network once first, and the
    /// answer waits for them, so it is named on what Telegram says now and not on what an
    /// earlier open left in the cache.
    fn topics(&self, forum: Key, offset: u32, limit: u32, landing: bool, sort: TopicSort, tag: Option<String>, query: Option<String>) -> Response {
        if !self.shows(&forum.account()) {
            // Same refusal as Tree. An empty Conversations page looks like a real empty forum.
            return hidden_list();
        }
        if forum.network == Network::Discord {
            return self.discord_topics(forum, offset, limit, landing, sort, tag, query);
        }
        let limit = limit.min(PAGE_LIMIT);
        let query = query.map(|q| q.trim().to_owned()).filter(|q| !q.is_empty());
        let mut remote_total: Option<u32> = None;
        if landing && offset == 0 {
            let _ = self.ask(&forum.account(), |reply| Command::OpenForum {
                conversation_id: forum.id.clone(),
                sort,
                tag,
                query: query.clone(),
                offset,
                reply,
            });
        } else if !landing {
            if let Ok(total) = self.ask(&forum.account(), |reply| Command::LoadTopics {
                conversation_id: forum.id.clone(),
                query: query.clone(),
                offset,
                limit,
                reply,
            }) {
                remote_total = Some(total);
            }
        }
        let read = if landing {
            self.hub.store().landing(&forum)
        } else if let Some(ref q) = query {
            self.hub.store().topics_matching(&forum, q, offset, limit)
        } else {
            self.hub.store().topics(&forum, offset, limit)
        };
        match read {
            Ok((conversations, total)) => {
                let total = match (query.is_none(), remote_total) {
                    (true, Some(remote)) => total.max(remote),
                    _ => total,
                };
                Response::Conversations { conversations: self.rows(conversations), total, counts: InboxCounts::default() }
            }
            Err(err) => internal(err),
        }
    }

    /// Discord's post list is one search page. A refusal is returned. An unfiltered first page
    /// that Discord did not answer falls back to the cache; a filtered or older page does not.
    fn discord_topics(
        &self,
        forum: Key,
        offset: u32,
        limit: u32,
        landing: bool,
        sort: TopicSort,
        tag: Option<String>,
        query: Option<String>,
    ) -> Response {
        let plain = offset == 0
            && sort == TopicSort::Activity
            && tag.as_deref().unwrap_or("").trim().is_empty()
            && query.as_deref().unwrap_or("").trim().is_empty();
        let asked = self.ask(&forum.account(), |reply| Command::OpenForum {
            conversation_id: forum.id.clone(),
            sort,
            tag: tag.clone(),
            query,
            offset,
            reply,
        });
        match asked {
            Err(refused) => *refused,
            Ok(Some(page)) => self.forum_page(&forum, page, limit, tag.as_deref()),
            Ok(None) if plain => self.cached_topics(&forum, offset, limit, landing),
            Ok(None) => error(ErrorCode::Offline, "Couldn't load posts."),
        }
    }

    /// The posts Discord named, still inside this forum and this tag, pins first, at most one page.
    fn forum_page(&self, forum: &Key, page: ForumPosts, limit: u32, tag: Option<&str>) -> Response {
        let cap = limit.min(25) as usize;
        let wanted = tag.map(str::trim).filter(|tag| !tag.is_empty());
        let mut indexed = Vec::new();
        for (index, id) in page.ids.into_iter().enumerate() {
            let key = Key::new(&forum.account(), id);
            let Ok(Some(row)) = self.hub.store().conversation(&key) else {
                continue;
            };
            if row.parent.as_deref() != Some(forum.id.as_str()) {
                continue;
            }
            if wanted.is_some_and(|tag| !row.tags.iter().any(|have| have == tag)) {
                continue;
            }
            indexed.push((index, row));
        }
        indexed.sort_by_key(|(index, row)| (row.pin.is_none(), row.pin.unwrap_or(0), *index));
        let conversations: Vec<_> = indexed.into_iter().take(cap).map(|(_, row)| row).collect();
        Response::Conversations { conversations: self.rows(conversations), total: page.total, counts: InboxCounts::default() }
    }

    fn cached_topics(&self, forum: &Key, offset: u32, limit: u32, landing: bool) -> Response {
        let read = if landing { self.hub.store().landing(forum) } else { self.hub.store().topics(forum, offset, limit.min(PAGE_LIMIT)) };
        match read {
            Ok((conversations, total)) => Response::Conversations { conversations: self.rows(conversations), total, counts: InboxCounts::default() },
            Err(err) => internal(err),
        }
    }

    /// Earlier wordings already stored for this message. Does not ask the network and does not
    /// keep a wording that was only seen as a live edit.
    fn revisions(&self, conversation: Key, message_id: String) -> Response {
        if !self.shows(&conversation.account()) {
            return hidden_history();
        }
        match self.hub.store().revisions(&conversation, &message_id) {
            Ok(revisions) => Response::Revisions { conversation, message_id, revisions },
            Err(err) => internal(err),
        }
    }

    fn messages(&self, conversation: Key, page: Page, limit: u32) -> Response {
        if !self.shows(&conversation.account()) {
            // Same refusal as Tree and Conversation. An empty Messages page is a successful
            // newest read, and the open pane clears itself with it even when rows stay on disk.
            return hidden_history();
        }
        // A Slack or Teams thread is named by its parent, so the row can exist before any reply.
        if let Err(err) = self.ensure_thread(&conversation) {
            return internal(err);
        }
        let (read, notify) = {
            let mut store = self.hub.store();
            let swept = store
                .fail_pending_excluding(
                    now() - SEND_SECONDS,
                    "The network did not answer.",
                    crate::blobs::upload::is_active,
                )
                .and_then(|failed| {
                    let aged = store.fail_queued(now() - QUEUE_AGE, QUEUE_LATE)?;
                    Ok((failed, aged))
                });
            match swept {
                Ok((failed, aged)) => {
                    let notify: Vec<Key> = failed
                        .into_iter()
                        .chain(aged)
                        .filter(|stuck| *stuck != conversation)
                        .collect();
                    let page = store.messages(&conversation, &page, limit.min(PAGE_LIMIT), now());
                    (page, notify)
                }
                Err(err) => (Err(err), Vec::new()),
            }
        };
        for stuck in notify {
            self.hub.changed(Change::Messages { conversation: stuck });
        }
        match read {
            Ok(Some(found)) => {
                // What is stored is answered at once. The network catches it up behind that.
                let account = conversation.account();
                let conversation_id = conversation.id.clone();
                match &page {
                    Page::Newest => {
                        if adapters::reports_history(account.network) {
                            self.hub.changed(Change::History {
                                conversation: conversation.clone(),
                                check: protocol::HistoryCheck::Checking,
                            });
                        }
                        self.command(&account, Command::Backfill(conversation_id));
                    }
                    Page::Before { id } => {
                        // `before` excludes that id. The oldest row extends the cache. The anchor
                        // is the page on screen, which a window of blank plaintext still needs.
                        let oldest = found.messages.first().map(|oldest| oldest.id.as_str());
                        for before in before_cursors(id, oldest, window_has_blank(&found.messages), !found.older) {
                            self.command(&account, Command::History { conversation_id: conversation_id.clone(), before: before.to_owned() });
                        }
                    }
                    // The cache cannot see a gap in itself, so the adapter is asked each time
                    // and fetches only what it finds missing.
                    Page::After { id } => {
                        let after = id.clone();
                        self.command(&account, Command::HistoryAfter { conversation_id, after });
                    }
                    Page::Around { id }
                        if around_needs_catchup(
                            found.older,
                            found.newer,
                            found.messages.iter().any(|message| message.id == *id),
                            window_has_blank(&found.messages),
                        ) =>
                    {
                        let around = id.clone();
                        // The list cursor is exclusive, so a page before the anchor misses the
                        // anchor and the newer half. The first message after this window is the
                        // cursor that still includes the window's last row.
                        let last = found.messages.last().map(|message| message.id.clone());
                        let successor = last.and_then(|last| {
                            self.hub
                                .store()
                                .messages(&conversation, &Page::After { id: last }, 1, now())
                                .ok()
                                .flatten()
                                .and_then(|page| page.messages.into_iter().next().map(|message| message.id))
                        });
                        self.command(&account, Command::HistoryAround { conversation_id: conversation_id.clone(), around });
                        if let Some(before) = around_followup(successor.as_deref()).map(str::to_owned) {
                            self.command(&account, Command::History { conversation_id, before });
                        }
                    }
                    _ => {}
                }
                let noted = |note: &str| self.hub.store().name(&account, &format!("{note}{}", conversation.id)).ok().flatten();
                let start = !found.older
                    && found.messages.first().is_some_and(|first| noted(crate::store::HISTORY_START).is_some_and(|id| id == first.id));
                // The end of a short cache is not the end of the conversation: without this the
                // shell never asks past a network page smaller than its own. An answer to
                // `Before` says only what is stored: what the network adds arrives as a change.
                let older = found.older
                    || (matches!(page, Page::Newest | Page::Around { .. })
                        && !found.messages.is_empty()
                        && !start
                        && noted(crate::store::HISTORY_MORE).is_some_and(|more| !more.is_empty()));
                Response::Messages {
                    conversation,
                    messages: found.messages,
                    last_read: found.last_read,
                    older,
                    newer: found.newer,
                    start,
                }
            }
            Ok(None) => error(ErrorCode::NotFound, "no such conversation"),
            Err(err) => internal(err),
        }
    }

    fn mark_read(&self, conversation: Key, message_id: String) -> Response {
        // The store is let go before the settings are read: a guard made in a `match` lives
        // to its end, and `Hub::set_setting` takes the two the other way round.
        let marked = self.hub.store().mark_read(&conversation, &message_id);
        match marked {
            Ok(true) => {
                let row = self
                    .hub
                    .store()
                    .conversation(&conversation)
                    .ok()
                    .flatten();
                let is_tiny_channel = conversation.network == Network::Tiny
                    && row.as_ref().is_some_and(|row| row.kind != ConversationKind::Direct);
                let marker = row
                    .and_then(|row| row.last_read)
                    .filter(|id| !id.is_empty())
                    .unwrap_or(message_id);
                let conversation_id = conversation.id.clone();
                // P2: off, the chat is read here and the network is not told, which is what
                // others would see as a receipt. On a Tiny server, a channel read is private
                // (stored for this person's unread count only), so always send it.
                // Signal's adapter is told either way: a read also reaches the user's own
                // devices and starts disappearing timers, and it withholds the receipt itself.
                let account = conversation.account();
                if (is_tiny_channel || account.network == Network::Signal || self.hub.settings().receipts(&account)) && !marker.is_empty() {
                    self.command(&account, Command::MarkRead { conversation_id, message_id: marker });
                }
                if conversation.network == Network::Discord {
                    if let Ok(Some(forum)) = self.hub.store().refresh_forum_badge(&conversation) {
                        self.hub.changed(Change::Conversation { conversation: forum });
                    }
                }
                self.hub.changed(Change::Conversation { conversation });
                self.hub.changed(Change::Status);
                Response::Ok
            }
            Ok(false) => Response::Ok,
            Err(err) => internal(err),
        }
    }

    /// The user moved their own marker back, and the store has `marked` it. The network is told
    /// even when receipts are off: this syncs the user's marker to their other devices, and it is
    /// not a receipt the other person sees.
    fn marked_unread(&self, conversation: Key, marked: rusqlite::Result<Option<(String, u32)>>) -> Response {
        match marked {
            Ok(Some((marker, mentions))) => {
                let account = conversation.account();
                self.command(
                    &account,
                    Command::MarkUnread {
                        conversation_id: conversation.id.clone(),
                        message_id: marker,
                        mentions,
                    },
                );
                self.hub.changed(Change::Conversation { conversation });
                self.hub.changed(Change::Status);
                Response::Ok
            }
            Ok(None) => Response::Ok,
            Err(err) => internal(err),
        }
    }

    /// Every badge goes. Discord hears one bulk ack per account; the other networks hear the
    /// read they already know. A message request is read here and not announced. `network`
    /// limits it to one network; `space` to one Space's conversations.
    fn mark_all_read(&self, network: Option<Network>, space: Option<Key>, folder: Option<Key>) -> Response {
        let marks = match self.hub.store().unread_marks(network, space.as_ref(), folder.as_ref()) {
            Ok(marks) => marks,
            Err(err) => return internal(err),
        };
        let mut told: HashMap<AccountKey, Vec<(String, String)>> = HashMap::new();
        let mut touched = Vec::new();
        {
            let mut store = self.hub.store();
            for (key, message_id, request) in marks {
                match store.mark_read(&key, &message_id) {
                    Ok(true) => {
                        let marker = store
                            .conversation(&key)
                            .ok()
                            .flatten()
                            .and_then(|row| row.last_read)
                            .filter(|id| !id.is_empty())
                            .unwrap_or(message_id);
                        if !request && !marker.is_empty() {
                            told.entry(key.account()).or_default().push((key.id.clone(), marker));
                        }
                        touched.push(key);
                    }
                    Ok(false) => {}
                    Err(err) => return internal(err),
                }
            }
        }
        for (account, reads) in told {
            if account.network != Network::Signal && !self.hub.settings().receipts(&account) {
                continue;
            }
            if account.network == Network::Discord {
                for chunk in reads.chunks(50) {
                    self.command(&account, Command::AckBulk { reads: chunk.to_vec() });
                }
            } else {
                for (conversation_id, message_id) in reads {
                    self.command(&account, Command::MarkRead { conversation_id, message_id });
                }
            }
        }
        {
            let store = self.hub.store();
            let mut forums = Vec::new();
            for conversation in &touched {
                if conversation.network == Network::Discord {
                    if let Ok(Some(forum)) = store.refresh_forum_badge(conversation) {
                        if !forums.contains(&forum) {
                            forums.push(forum);
                        }
                    }
                }
            }
            drop(store);
            for forum in forums {
                if !touched.contains(&forum) {
                    touched.push(forum);
                }
            }
        }
        for conversation in touched {
            self.hub.changed(Change::Conversation { conversation });
        }
        self.hub.changed(Change::Status);
        Response::Ok
    }

    fn mark_played(&self, conversation: Key, message_id: String) {
        if message_id.is_empty() {
            return;
        }
        let Ok(Some(stored)) = self.hub.store().message(&conversation, &message_id) else {
            return;
        };
        if stored.outgoing || !stored.media_unread {
            return;
        }
        if stored.attachments.iter().any(|attachment| attachment.view_once) {
            return;
        }
        let account = conversation.account();
        if self.hub.link(&account) == Link::Connected {
            self.command(&account, Command::MarkPlayed { conversation_id: conversation.id, message_id });
        }
    }

    fn forget_conversation(&self, conversation: Key) -> Response {
        match self.hub.store().forget_conversation(&conversation) {
            Ok(true) => {
                self.hub.changed(Change::Messages { conversation: conversation.clone() });
                self.hub.changed(Change::Conversation { conversation });
                self.hub.changed(Change::Status);
                Response::Ok
            }
            Ok(false) => error(ErrorCode::NotFound, "no such conversation"),
            Err(err) => internal(err),
        }
    }

    /// Stores the message as pending and hands it to the adapter. The answer does not wait for
    /// the network; the outcome arrives as a `Messages` change. A text send while the account
    /// is offline is stored and handed off when the link returns.
    fn send(&self, conversation: Key, mut message: Message, reply_to: Option<String>, with: Outgoing) -> Response {
        let account = conversation.account();
        let link = self.hub.link(&account);
        if link != Link::Connected {
            if link == Link::Offline && queueable(&with) {
                return self.queue_offline(conversation, message, &with);
            }
            return error(ErrorCode::Offline, offline_words(&account, &with));
        }
        message.waiting = false;
        if with.poll.is_some() {
            if self.hub.capabilities(&account).polls.is_none() {
                return error(ErrorCode::Unsupported, "Polls are not built for this network yet.");
            }
            if !with.files.is_empty() {
                return error(ErrorCode::Refused, "A poll can't carry a file.");
            }
        }
        if let Err(refused) = self.allowed(&conversation, &with) {
            return *refused;
        }
        if let Err(err) = self.ensure_thread(&conversation) {
            return internal(err);
        }
        let client_id = message.id.clone();
        message.state = SendState::Pending;
        message.sent = now();
        let stored = {
            let mut store = self.hub.store();
            match store.conversation(&conversation) {
                Ok(Some(row)) if row.read_only => {
                    let why = if row.read_only_reason.is_empty() {
                        format!("You can read {} but not post in it.", row.title)
                    } else {
                        row.read_only_reason
                    };
                    return error(ErrorCode::Refused, why);
                }
                Ok(Some(row)) if with.voice.is_some() && !row.voice_notes_forbidden.is_empty() => {
                    return error(ErrorCode::Refused, row.voice_notes_forbidden);
                }
                Ok(Some(_)) => store.ingest(&conversation, &message, true),
                Ok(None) => return error(ErrorCode::NotFound, "no such conversation"),
                Err(err) => Err(err),
            }
        };
        if let Err(err) = stored.and_then(|_| self.hub.store().keep_options(&conversation, &client_id, &with)) {
            return internal(err);
        }
        self.hub.changed(Change::Messages { conversation: conversation.clone() });
        self.hub.changed(Change::Conversation { conversation: conversation.clone() });
        for file in &with.files {
            self.hub.player.stop_file(&self.hub, std::path::Path::new(&file.path));
        }
        let (conversation_id, text) = (conversation.id.clone(), message.text.clone());
        let scheduled = with.schedule.is_some();
        let command = send_command(conversation_id, client_id, text, reply_to, with);
        if !scheduled {
            if let Some(mut rules) = self.hub.send_rules.get(&conversation) {
                if rules.slowmode_seconds > 0 {
                    rules.slowmode_next_send = Some(now() + i64::from(rules.slowmode_seconds));
                    self.hub.send_rules.keep(conversation.clone(), rules);
                }
            }
        }
        self.command(&account, command);
        Response::Sent { message }
    }

    /// A text send while the account is offline. Stored pending, not handed to the adapter yet.
    /// What it carries besides its text is stored with it, and goes with it when the link returns.
    fn queue_offline(&self, conversation: Key, mut message: Message, with: &Outgoing) -> Response {
        let account = conversation.account();
        let client_id = message.client_id.clone().unwrap_or_else(|| message.id.clone());
        let waiting = self.hub.store().queued_count(&account, &client_id).unwrap_or(QUEUE_LIMIT);
        if waiting >= QUEUE_LIMIT {
            return error(
                ErrorCode::Refused,
                format!("Too many messages are waiting for {}. Cancel one, or wait until it is back.", account.network.label()),
            );
        }
        if let Err(err) = self.ensure_thread(&conversation) {
            return internal(err);
        }
        message.state = SendState::Pending;
        message.waiting = true;
        message.sent = now();
        let stored = {
            let mut store = self.hub.store();
            match store.conversation(&conversation) {
                Ok(Some(row)) if row.read_only => {
                    let why = if row.read_only_reason.is_empty() {
                        format!("You can read {} but not post in it.", row.title)
                    } else {
                        row.read_only_reason
                    };
                    return error(ErrorCode::Refused, why);
                }
                Ok(Some(_)) => store.ingest(&conversation, &message, true),
                Ok(None) => return error(ErrorCode::NotFound, "no such conversation"),
                Err(err) => Err(err),
            }
        };
        if let Err(err) = stored.and_then(|_| self.hub.store().keep_options(&conversation, &message.id, with)) {
            return internal(err);
        }
        self.hub.changed(Change::Messages { conversation: conversation.clone() });
        self.hub.changed(Change::Conversation { conversation });
        Response::Sent { message }
    }

    /// Hands this account's offline queue to its adapter, oldest first. One older than a day
    /// fails instead, and stays for Retry. The 60s pending timer starts at this hand-off.
    fn release_queue(&self, account: &AccountKey) {
        if self.hub.link(account) != Link::Connected {
            return;
        }
        let clock = now();
        let aged = match self.hub.store().fail_queued(clock - QUEUE_AGE, QUEUE_LATE) {
            Ok(aged) => aged,
            Err(err) => {
                tracing::warn!("chatd: offline queue: {err}");
                return;
            }
        };
        let queued = match self.hub.store().queued(account) {
            Ok(queued) => queued,
            Err(err) => {
                tracing::warn!("chatd: offline queue: {err}");
                return;
            }
        };
        let mut ready = Vec::with_capacity(queued.len());
        for (conversation, mut message) in queued {
            message.waiting = false;
            message.sent = clock;
            message.state = SendState::Pending;
            if self.hub.store().ingest(&conversation, &message, true).is_err() {
                continue;
            }
            ready.push((conversation, message));
        }
        for conversation in &aged {
            self.hub.changed(Change::Messages { conversation: conversation.clone() });
            self.hub.changed(Change::Conversation { conversation: conversation.clone() });
        }
        for (conversation, message) in ready {
            self.hub.changed(Change::Messages { conversation: conversation.clone() });
            self.hub.changed(Change::Conversation { conversation: conversation.clone() });
            let conversation_id = conversation.id.clone();
            let reply_to = message.reply_to.as_ref().map(|quoted| quoted.id.clone());
            let client_id = message.client_id.clone().unwrap_or_else(|| message.id.clone());
            let mut with = self.hub.store().options(&conversation, &message.id);
            with.schedule = None;
            self.command(account, send_command(conversation_id, client_id, message.text, reply_to, with));
        }
    }

    /// When this account connects, hand off the text that was written while it was offline.
    /// Also wires the player's auto-play hooks (fetching the next voice file and marking it listened).
    fn arm_queue(self: &Arc<Self>) {
        let weak = Arc::downgrade(self);
        self.hub.on_connected(move |account| {
            let Some(chat) = weak.upgrade() else { return };
            chat.release_queue(account);
        });
        let weak = Arc::downgrade(self);
        self.hub.player.on_started(move |conversation, message_id| {
            let Some(chat) = weak.upgrade() else { return };
            chat.mark_played(conversation.clone(), message_id.to_owned());
        });
        let weak = Arc::downgrade(self);
        self.hub.player.on_fetch(move |account, file_id| {
            let Some(chat) = weak.upgrade() else { return };
            chat.fetch_for_playback(account, file_id);
        });
    }

    fn fetch_for_playback(&self, account: &AccountKey, file_id: &str) {
        let adapter = lock(&self.adapters).get(account).map(Adapter::sender);
        let ids = [file_id.to_owned()];
        if let Ok(files) = self.blobs.request(account, &ids, adapter, false) {
            if let Some(found) = files.iter().find(|file| file.id == file_id) {
                if found.path.is_some() || found.failed.is_some() {
                    self.hub.player.file_landed(account, found);
                }
            }
        }
    }

    /// What the account may send, checked before anything is stored: a file too large or too
    /// many is refused here, naming the limit, and the network hears nothing.
    fn allowed(&self, conversation: &Key, with: &Outgoing) -> Result<(), Refused> {
        let account = conversation.account();
        let refuse = |why: String| Err(Box::new(error(ErrorCode::Refused, why)));
        let name = account.network.label();
        let can = self.hub.capabilities(&account);
        if with.files.is_empty() {
            return Ok(());
        }
        // A voice send is one clip. A document sent that way is refused before the upload, and
        // before the voice-note size exception below. Slack refuses its own, in its own words,
        // on the message (`slack/send.rs`).
        if with.voice.is_some() && with.files.len() == 1 && account.network != Network::Slack {
            let named = file_name(&with.files[0]);
            let mime = crate::blobs::upload::mime_of(&named);
            if !(mime.starts_with("audio/") || mime.starts_with("video/")) {
                return refuse(format!("{named} is not an audio or video clip."));
            }
        }
        let voice_only = with.voice.is_some() && with.files.len() == 1 && can.voice_notes;
        let max_file_bytes = self
            .hub
            .store()
            .conversation(conversation)
            .ok()
            .flatten()
            .map_or(can.max_file_bytes, |row| can.max_file_bytes.max(row.max_file_bytes));
        let max_file_bytes = if voice_only && max_file_bytes == 0 {
            25 * 1024 * 1024
        } else {
            max_file_bytes
        };
        if max_file_bytes == 0 {
            return refuse(format!("Files can't be sent to {name} from tinyclient yet."));
        }
        let most = (can.max_files.max(1) as usize).min(protocol::ATTACHMENTS_LIMIT);
        if with.files.len() > most {
            return refuse(format!("{name} takes at most {most} files in one message."));
        }
        for file in &with.files {
            let named = file_name(file);
            if can.images_only && !crate::blobs::upload::mime_of(&named).starts_with("image/") {
                return refuse(format!("{name} only supports sending images from tinyclient right now."));
            }
            // The same rule the upload reads by: never chatd's own files, a device, a secret, or
            // a link in `outbox/`.
            let real = match crate::blobs::upload::allowed(&file.path) {
                Ok((real, _)) => real,
                Err(why) => return refuse(format!("{named} {why}")),
            };
            match std::fs::metadata(&real) {
                Ok(meta) if meta.is_dir() => return refuse(format!("{named}: folders can't be sent. Zip it first.")),
                Ok(meta) if meta.len() > max_file_bytes => {
                    return refuse(crate::blobs::upload::size_refusal(account.network, &named, max_file_bytes))
                }
                Ok(_) => {}
                Err(_) => return refuse(format!("{named} is no longer there.")),
            }
        }
        Ok(())
    }

    fn new_message(&self, conversation: &Key, client_id: String, text: String, reply_to: Option<&str>, with: &Outgoing) -> Message {
        let store = self.hub.store();
        // Fill who we are from local cache now: the pending row must not wait for the network
        // echo to learn our id, name or avatar. "You" stays only when nothing is cached.
        let mut message = Message::plain(&client_id, "", text, now(), true);
        message.sender = pending_self_sender(&store, conversation);
        // The files are listed at once, from where they are, so the pending row shows them.
        message.attachments = with
            .files
            .iter()
            .take(protocol::ATTACHMENTS_LIMIT)
            .enumerate()
            .map(|(at, file)| {
                let bytes = std::fs::metadata(&file.path).map_or(0, |meta| meta.len());
                let id = format!("upload-{client_id}-{at}");
                let mut attached = protocol::Attachment::new(
                    file_name(file),
                    MediaFile { bytes, path: Some(file.path.clone()), ..MediaFile::new(id, kind_of(&file.path)) },
                );
                attached.spoiler = file.spoiler;
                attached
            })
            .collect();
        message.client_id = Some(client_id);
        message.spans = with.spans.clone();
        message.importance = with.importance;
        let quoted = reply_to.and_then(|id| store.message(conversation, id).ok().flatten());
        message.reply_to = quoted.map(|quoted| protocol::ReplyTo {
            id: quoted.id,
            person: (!quoted.sender.id.is_empty()).then(|| Key::new(&conversation.account(), quoted.sender.id)),
            sender: quoted.sender.name,
            snippet: quoted.text.chars().take(120).collect(),
            deleted: quoted.deleted,
            thumb: None,
            story: false,
        });
        if let Some(draft) = &with.poll {
            let mut question = draft.question.clone();
            clip(&mut question, 100);
            message.text = format!("Poll: {question}");
            message.poll = Some(Box::new(protocol::Poll::open(question, draft.options.iter().take(10).cloned(), draft.multiple)));
        }
        message
    }

    /// On-demand translation. A sealed or secret chat is refused before any command is sent,
    /// so the adapter never sees it and the stored text stays as it was.
    fn translate(&self, conversation: Key, message_ids: Vec<String>, to: String) -> Response {
        match self.sealed_or_secret(&conversation) {
            Ok(true) => return error(ErrorCode::Refused, "A sealed or secret chat is not translated."),
            Ok(false) => {}
            Err(err) => return internal(err),
        }
        let Some(to) = translate_language(&to) else {
            return error(ErrorCode::Refused, "Choose a language to translate into.");
        };
        if message_ids.is_empty() || message_ids.len() > 100 {
            return error(ErrorCode::Refused, "Choose a message to translate.");
        }
        if conversation.network != Network::Telegram {
            return error(ErrorCode::Unsupported, format!("{} cannot do this yet", conversation.network.label()));
        }
        let account = conversation.account();
        if let Err(refused) = self.online(&account) {
            return *refused;
        }
        let conversation_id = conversation.id.clone();
        match self.ask(&account, |reply| Command::TranslateMessages { conversation_id, message_ids, to, reply }) {
            Ok(items) => Response::TranslatedMessages { items },
            Err(refused) => *refused,
        }
    }

    /// A Telegram secret chat (`e` plus digits) or a conversation whose row is end-to-end sealed.
    fn sealed_or_secret(&self, conversation: &Key) -> Result<bool, rusqlite::Error> {
        if conversation.network == Network::Telegram {
            if let Some(rest) = conversation.id.strip_prefix('e') {
                if !rest.is_empty() && rest.bytes().all(|byte| byte.is_ascii_digit()) {
                    return Ok(true);
                }
            }
        }
        Ok(self.hub.store().conversation(conversation)?.is_some_and(|row| row.encryption.is_sealed()))
    }

    /// Refuses what needs the network when the account is not connected to it.
    fn online(&self, account: &AccountKey) -> Result<(), Refused> {
        match self.hub.link(account) {
            Link::Connected => Ok(()),
            _ => Err(Box::new(error(ErrorCode::Offline, format!("{} is offline", account.network.label())))),
        }
    }

    /// What reactions a conversation takes, kept five minutes. `None` when the adapter does not
    /// say, or could not ask: then the network alone judges.
    fn reaction_rules(&self, conversation: &Key) -> Result<protocol::ReactionRules, Refused> {
        if let Some(rules) = self.hub.reactions.get(conversation) {
            return Ok(rules);
        }
        let conversation_id = conversation.id.clone();
        let mut rules = self.ask(&conversation.account(), |reply| Command::ReactionRules { conversation_id, reply })?;
        rules.bound();
        self.hub.reactions.keep(conversation.clone(), rules.clone());
        Ok(rules)
    }

    fn reactions(&self, conversation: Key) -> Response {
        match self.reaction_rules(&conversation) {
            Ok(rules) => Response::Reactions { conversation, rules },
            Err(refused) => *refused,
        }
    }

    fn send_rules(&self, conversation: Key) -> Response {
        if let Some(rules) = self.hub.send_rules.get(&conversation) {
            return Response::SendRules { conversation, rules };
        }
        let conversation_id = conversation.id.clone();
        match self.ask(&conversation.account(), |reply| Command::SendRules { conversation_id, reply }) {
            Ok(rules) => {
                self.hub.send_rules.keep(conversation.clone(), rules.clone());
                Response::SendRules { conversation, rules }
            }
            Err(refused) if matches!(&*refused, Response::Error { code: ErrorCode::Unsupported, .. }) => {
                Response::SendRules { conversation, rules: protocol::SendRules::default() }
            }
            Err(refused) => *refused,
        }
    }

    fn reactors(
        &self,
        conversation: Key,
        message_id: String,
        emoji: String,
        burst: bool,
        after: Option<String>,
        limit: u32,
    ) -> Response {
        let account = conversation.account();
        if let Err(refused) = self.online(&account) {
            return *refused;
        }
        let asked = self.ask(&account, |reply| Command::Reactors {
            conversation_id: conversation.id.clone(),
            message_id: message_id.clone(),
            emoji: emoji.clone(),
            burst,
            after,
            limit,
            reply,
        });
        match asked {
            Ok(page) => Response::Reactors {
                conversation,
                message_id,
                emoji,
                reactors: page.reactors,
                more: page.more,
            },
            Err(refused) => *refused,
        }
    }

    /// Our reaction, shown at once and taken back if the network refuses it. One the
    /// conversation's rules refuse is refused here and never sent; one that replaces mine (a
    /// network with one reaction a person) takes mine off at once too. A custom emoji that is
    /// not on the message yet has no name here to draw, so that one waits for the network's word.
    fn react(&self, conversation: Key, message_id: String, emoji: String, on: bool, burst: bool) -> Response {
        let account = conversation.account();
        if let Err(refused) = self.online(&account) {
            return *refused;
        }
        if on && burst && !self.hub.capabilities(&account).burst_reactions {
            return error(ErrorCode::Unsupported, "Super reactions are not available on this account.");
        }
        // Paid Telegram Star reactions cost real Stars and must never fire from a normal React call.
        if conversation.network == Network::Telegram && protocol::bare_emoji(&emoji) == "⭐" {
            return error(ErrorCode::Refused, "Paid Star reactions must be confirmed before spending Stars.");
        }
        let ours = |emoji: &str, burst: bool| Reaction {
            emoji: emoji.to_owned(),
            file: None,
            count: if burst { 0 } else { 1 },
            mine: !burst,
            // Ours is one person the store cannot name here; the network's word of the
            // reaction carries the id, and a fresh payload corrects the list.
            who: Vec::new(),
            burst: if burst { 1 } else { 0 },
            mine_burst: burst,
            burst_colors: Vec::new(),
        };
        let message = match self.hub.store().message(&conversation, &message_id) {
            Ok(Some(message)) => message,
            Ok(None) => return error(ErrorCode::NotFound, "no such message"),
            Err(err) => return internal(err),
        };
        let known = self.hub.store().media(&account, std::slice::from_ref(&emoji)).is_ok_and(|known| !known.is_empty());
        // Rules the adapter cannot give leave it to the network, as before there were any.
        let (emoji, replacing) = match (on, self.reaction_rules(&conversation)) {
            (true, Ok(rules)) => match rules.check_kind(&message.reactions, &emoji, known || emoji.starts_with(':'), burst) {
                // Sent as the network spells it, so its own word of it is the same reaction.
                Ok(replacing) => (rules.spelled(&emoji).to_owned(), replacing),
                Err(why) => return error(ErrorCode::Refused, why),
            },
            _ => (emoji, Vec::new()),
        };
        let shown = {
            let mut store = self.hub.store();
            for old in &replacing {
                if let Err(err) = store.react(&conversation, &message_id, &ours(old, false), false) {
                    return internal(err);
                }
            }
            let on_it = message.reactions.iter().any(|have| have.emoji == emoji || have.file.as_ref().is_some_and(|file| file.id == emoji));
            if known && !on_it {
                false
            } else {
                match store.react(&conversation, &message_id, &ours(&emoji, burst), on) {
                    Ok(changed) => changed,
                    Err(err) => return internal(err),
                }
            }
        };
        if shown || !replacing.is_empty() {
            self.hub.changed(Change::Messages { conversation: conversation.clone() });
        }
        let (conversation_id, id) = (conversation.id.clone(), message_id.clone());
        let asked = self.ask(&account, |reply| Command::React {
            conversation_id,
            message_id: id,
            emoji: emoji.clone(),
            on,
            burst,
            reply,
        });
        match asked {
            Ok(()) => Response::Ok,
            Err(refused) => {
                // What the network refused may be what the kept rules allowed: ask again next time.
                self.hub.reactions.forget(&conversation);
                let mut store = self.hub.store();
                let mut undone = shown && store.react(&conversation, &message_id, &ours(&emoji, burst), !on).unwrap_or(false);
                for old in &replacing {
                    let had = message.reactions.iter().find(|have| have.emoji == *old).map(|have| Reaction { count: 1, burst: 0, mine_burst: false, ..have.clone() });
                    undone |= store.react(&conversation, &message_id, &had.unwrap_or_else(|| ours(old, false)), true).unwrap_or(false);
                }
                drop(store);
                if undone {
                    self.hub.changed(Change::Messages { conversation });
                }
                *refused
            }
        }
    }

    /// A `+:name:` shortcut: resolve the emoji and add it to the newest message in the
    /// conversation that can take one. Nothing is posted.
    fn react_latest(&self, conversation: Key, emoji: String) -> Response {
        let account = conversation.account();
        if let Err(refused) = self.online(&account) {
            return *refused;
        }
        let message_id = match self.hub.store().newest_reactable(&conversation, now()) {
            Ok(Some(id)) => id,
            Ok(None) => return error(ErrorCode::Refused, "There is no message to react to yet."),
            Err(err) => return internal(err),
        };
        let emoji = self.resolve_reaction_emoji(&conversation, &emoji);
        self.react(conversation, message_id, emoji, true, false)
    }

    /// Turns the name from a `+:name:` shortcut into what `React` carries: a standard
    /// shortcode becomes its Unicode glyph, a custom emoji becomes its catalog id (or `:name:`
    /// when the account has no catalog to ask), and a Unicode emoji stays as it is.
    fn resolve_reaction_emoji(&self, conversation: &Key, name: &str) -> String {
        let name = name.trim();
        if let Some(glyph) = adapters::slack::emoji::standard(name)
            .or_else(|| name.is_ascii().then(|| adapters::slack::emoji::standard(&name.to_ascii_lowercase())).flatten())
        {
            return glyph;
        }
        if is_unicode_emoji(name) {
            return name.to_owned();
        }
        if !name.contains(':') {
            if let Some(id) = self.custom_emoji(conversation, name) {
                return id;
            }
        }
        format!(":{name}:")
    }

    /// The account's own emoji called `name`, as the id its picker would react with. The
    /// catalog answers one query, so a name the adapter does not hold is asked about only once.
    fn custom_emoji(&self, conversation: &Key, name: &str) -> Option<String> {
        if name.is_empty()
            || name.len() > 64
            || !name.chars().all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '+' | '.'))
        {
            return None;
        }
        let account = conversation.account();
        let space = self
            .hub
            .store()
            .conversation(conversation)
            .ok()
            .flatten()
            .and_then(|row| row.space)
            .filter(|id| !id.is_empty())
            .map(|id| Key::new(&account, id));
        let Response::Catalog { items, .. } = self.catalog(account, CatalogKind::Emoji, space, name.to_owned(), None, false)
        else {
            return None;
        };
        let wanted = name.trim_matches(':');
        items.into_iter().find_map(|item| {
            let item_name = item.name.trim_matches(':');
            (item_name.eq_ignore_ascii_case(wanted) || item.id.eq_ignore_ascii_case(wanted)).then(|| {
                if item.id.is_empty() { format!(":{item_name}:") } else { item.id }
            })
        })
    }

    /// Moderator removal of all reactions, all of one emoji, or one person's reaction.
    fn clear_reactions(&self, conversation: Key, message_id: String, emoji: Option<String>, user_id: Option<String>) -> Response {
        let account = conversation.account();
        if let Err(refused) = self.online(&account) {
            return *refused;
        }
        if user_id.is_some() && emoji.is_none() {
            return error(ErrorCode::Refused, "An emoji is required to remove one person's reaction.");
        }
        let message = match self.hub.store().message(&conversation, &message_id) {
            Ok(Some(message)) => message,
            Ok(None) => return error(ErrorCode::NotFound, "no such message"),
            Err(err) => return internal(err),
        };
        if message.state != SendState::Sent {
            return error(ErrorCode::Refused, "This message was never sent.");
        }
        match self.ask(&account, |reply| Command::ClearReactions {
            conversation_id: conversation.id,
            message_id,
            emoji,
            user_id,
            reply,
        }) {
            Ok(()) => Response::Ok,
            Err(refused) => *refused,
        }
    }

    /// Edit and delete change nothing here: the answer is the network's, and the message
    /// changes when the adapter reports it.
    #[allow(clippy::too_many_arguments)]
    fn rewrite(
        &self,
        conversation: Key,
        message_id: String,
        text: Option<String>,
        spans: Vec<protocol::Span>,
        suppress_embeds: bool,
        keep_attachments: Option<Vec<String>>,
        scope: protocol::DeleteScope,
    ) -> Response {
        let account = conversation.account();
        if let Err(refused) = self.online(&account) {
            return *refused;
        }
        let message = match self.hub.store().message(&conversation, &message_id) {
            Ok(Some(message)) => message,
            Ok(None) => return error(ErrorCode::NotFound, "no such message"),
            Err(err) => return internal(err),
        };
        if message.state != SendState::Sent {
            return error(ErrorCode::Refused, "This message was never sent. Discard it instead.");
        }
        let can_moderate = self
            .hub
            .store()
            .conversation(&conversation)
            .ok()
            .flatten()
            .is_some_and(|row| row.moderate || row.rights.delete_others);
        let conversation_id = conversation.id;
        let asked = match text {
            Some(text) => {
                if account.network == Network::Slack && message_id.starts_with("scheduled:") {
                    return error(ErrorCode::Refused, "Change this message in Scheduled messages.");
                }
                let suppress_only = suppress_embeds && text.is_empty() && keep_attachments.is_none();
                if suppress_only {
                    if !message.outgoing && !can_moderate {
                        return error(
                            ErrorCode::Refused,
                            "Only your own messages or a moderator can suppress link previews.",
                        );
                    }
                } else {
                    if !message.outgoing {
                        return error(ErrorCode::Refused, "Only your own messages can be edited.");
                    }
                    if text.trim().is_empty() {
                        let has_attachments = match &keep_attachments {
                            Some(kept) => !kept.is_empty(),
                            None => message.attachments.iter().any(|a| !a.sticker),
                        };
                        if !has_attachments {
                            return error(ErrorCode::Refused, "A message cannot be edited to nothing. Delete it instead.");
                        }
                    }
                }
                self.ask(&account, |reply| Command::Edit {
                    conversation_id,
                    message_id,
                    text,
                    spans,
                    suppress_embeds,
                    keep_attachments,
                    reply,
                })
            }
            None => self.ask(&account, |reply| Command::Delete {
                conversation_id,
                message_id,
                scope,
                reply,
            }),
        };
        match asked {
            Ok(()) => Response::Ok,
            Err(refused) => *refused,
        }
    }

    fn edit_media(
        &self,
        conversation: Key,
        message_id: String,
        file: protocol::OutgoingFile,
        text: String,
        spans: Vec<protocol::Span>,
        invert_media: bool,
    ) -> Response {
        let account = conversation.account();
        if let Err(refused) = self.online(&account) {
            return *refused;
        }
        let message = match self.hub.store().message(&conversation, &message_id) {
            Ok(Some(message)) => message,
            Ok(None) => return error(ErrorCode::NotFound, "no such message"),
            Err(err) => return internal(err),
        };
        if message.state != SendState::Sent {
            return error(ErrorCode::Refused, "This message was never sent. Discard it instead.");
        }
        if !message.outgoing {
            return error(ErrorCode::Refused, "Only your own messages can be edited.");
        }
        if file.path.trim().is_empty() {
            return error(ErrorCode::Refused, "Choose a file to replace the attachment with.");
        }
        let conversation_id = conversation.id;
        match self.ask(&account, |reply| Command::EditMedia {
            conversation_id,
            message_id,
            file,
            text,
            spans,
            invert_media,
            reply,
        }) {
            Ok(()) => Response::Ok,
            Err(refused) => *refused,
        }
    }

    fn relate(&self, person: Key, action: RelateAction) -> Response {
        let account = person.account();
        if let Err(refused) = self.online(&account) {
            return *refused;
        }
        let person_id = person.id;
        match self.ask(&account, |reply| Command::Relate { person_id, action, reply }) {
            Ok(()) => Response::Ok,
            Err(refused) => *refused,
        }
    }

    fn add_friend(&self, account: AccountKey, username: String) -> Response {
        if let Err(refused) = self.online(&account) {
            return *refused;
        }
        let username = username.trim().to_owned();
        if username.is_empty() {
            return error(ErrorCode::Refused, "Enter a username.");
        }
        match self.ask(&account, |reply| Command::AddFriend { username, reply }) {
            Ok(()) => Response::Ok,
            Err(refused) => *refused,
        }
    }

    fn set_note(&self, person: Key, text: String) -> Response {
        let account = person.account();
        if let Err(refused) = self.online(&account) {
            return *refused;
        }
        let person_id = person.id.clone();
        let saved = text.clone();
        match self.ask(&account, |reply| Command::SetNote { person_id, text, reply }) {
            Ok(()) => {
                self.hub.profiles.update_where(|(key, _)| *key == person, |profile| profile.note = saved.clone());
                Response::Ok
            }
            Err(refused) => *refused,
        }
    }

    fn set_friend_nickname(&self, person: Key, nickname: Option<String>) -> Response {
        let account = person.account();
        if let Err(refused) = self.online(&account) {
            return *refused;
        }
        let nickname = nickname.map(|n| n.trim().to_owned()).filter(|n| !n.is_empty());
        match self.ask(&account, |reply| Command::SetFriendNickname {
            person_id: person.id,
            nickname,
            reply,
        }) {
            Ok(()) => Response::Ok,
            Err(refused) => *refused,
        }
    }

    fn invite_preview(&self, account: AccountKey, code: String, event_id: Option<String>) -> Response {
        if let Err(refused) = self.online(&account) {
            return *refused;
        }
        let code = code.trim().to_owned();
        if code.is_empty() {
            return error(ErrorCode::Refused, "Enter an invite link or code.");
        }
        match self.ask(&account, |reply| Command::InvitePreview { code, event_id, reply }) {
            Ok(preview) => Response::InvitePreview { preview },
            Err(refused) => *refused,
        }
    }

    fn event_preview(&self, space: Key, event_id: String) -> Response {
        let account = space.account();
        if let Err(refused) = self.online(&account) {
            return *refused;
        }
        let event_id = event_id.trim().to_owned();
        if event_id.is_empty() {
            return error(ErrorCode::Refused, "Missing event id.");
        }
        match self.ask(&account, |reply| Command::EventPreview { space_id: space.id, event_id, reply }) {
            Ok(event) => Response::EventPreview { event },
            Err(refused) => *refused,
        }
    }

    fn event_link_interest(&self, space: Key, event_id: String, interested: bool) -> Response {
        let account = space.account();
        if let Err(refused) = self.online(&account) {
            return *refused;
        }
        let event_id = event_id.trim().to_owned();
        if event_id.is_empty() {
            return error(ErrorCode::Refused, "Missing event id.");
        }
        match self.ask(&account, |reply| Command::EventLinkInterest { space_id: space.id, event_id, interested, reply }) {
            Ok(()) => Response::Ok,
            Err(refused) => *refused,
        }
    }

    fn invite_join(&self, account: AccountKey, code: String) -> Response {
        if let Err(refused) = self.online(&account) {
            return *refused;
        }
        let code = code.trim().to_owned();
        if code.is_empty() {
            return error(ErrorCode::Refused, "Enter an invite link or code.");
        }
        match self.ask(&account, |reply| Command::InviteJoin { code, reply }) {
            Ok((space_id, channel_id, pending)) => Response::InviteJoined {
                space: space_id.map(|id| Key::new(&account, id)),
                conversation: channel_id.map(|id| Key::new(&account, id)),
                pending,
            },
            Err(refused) => *refused,
        }
    }

    fn create_invite_link(
        &self,
        conversation: Option<Key>,
        space: Option<Key>,
        account: Option<AccountKey>,
        max_age: u32,
        max_uses: u32,
        temporary: bool,
    ) -> Response {
        let Some(account) = conversation
            .as_ref()
            .map(Key::account)
            .or_else(|| space.as_ref().map(Key::account))
            .or(account)
        else {
            return error(ErrorCode::Refused, "Choose a channel, server, or account to create an invite.");
        };
        if let Err(refused) = self.online(&account) {
            return *refused;
        }
        let conversation_id = conversation.map(|k| k.id);
        let space_id = space.map(|k| k.id);
        match self.ask(&account, |reply| Command::CreateInviteLink {
            conversation_id,
            space_id,
            max_age,
            max_uses,
            temporary,
            reply,
        }) {
            Ok(url) => Response::Link { url },
            Err(refused) => *refused,
        }
    }

    fn create_space(&self, account: AccountKey, name: String, icon: Option<String>, template: Option<String>) -> Response {
        if let Err(refused) = self.online(&account) {
            return *refused;
        }
        let name = name.trim().to_owned();
        if name.is_empty() {
            return error(ErrorCode::Refused, "Enter a server name.");
        }
        match self.ask(&account, |reply| Command::CreateSpace { name, icon, template, reply }) {
            Ok((space_id, channel_id)) => Response::SpaceCreated {
                space: Key::new(&account, space_id),
                conversation: channel_id.map(|id| Key::new(&account, id)),
            },
            Err(refused) => *refused,
        }
    }

    fn events(&self, space: Key) -> Response {
        let account = space.account();
        if let Err(refused) = self.online(&account) {
            return *refused;
        }
        let space_id = space.id.clone();
        match self.ask(&account, |reply| Command::Events { space_id, reply }) {
            Ok(events) => Response::Events { space, events },
            Err(refused) => *refused,
        }
    }

    fn event_interest(&self, space: Key, event: Key, on: bool) -> Response {
        let account = space.account();
        if event.account() != account {
            return error(ErrorCode::Refused, "event belongs to another account");
        }
        if let Err(refused) = self.online(&account) {
            return *refused;
        }
        let space_id = space.id.clone();
        let event_id = event.id.clone();
        match self.ask(&account, |reply| Command::EventInterest { space_id, event_id, on, reply }) {
            Ok(()) => Response::Ok,
            Err(refused) => *refused,
        }
    }

    fn edit_space(&self, space: Key, edit: protocol::SpaceEdit) -> Response {
        let account = space.account();
        if let Err(refused) = self.online(&account) {
            return *refused;
        }
        let space_id = space.id.clone();
        match self.ask(&account, |reply| Command::EditSpace { space_id, edit, reply }) {
            Ok(()) => {
                self.hub.space_infos.forget(&space);
                Response::Ok
            }
            Err(refused) => *refused,
        }
    }

    fn delete_space(&self, space: Key, mfa_code: Option<String>) -> Response {
        let account = space.account();
        if let Err(refused) = self.online(&account) {
            return *refused;
        }
        let space_id = space.id.clone();
        match self.ask(&account, |reply| Command::DeleteSpace { space_id, mfa_code, reply }) {
            Ok(()) => {
                self.hub.space_infos.forget(&space);
                Response::Ok
            }
            Err(refused) => *refused,
        }
    }

    fn transfer_space(&self, space: Key, new_owner: Key, mfa_code: Option<String>) -> Response {
        let account = space.account();
        if new_owner.account() != account {
            return error(ErrorCode::Refused, "new owner belongs to another account");
        }
        if let Err(refused) = self.online(&account) {
            return *refused;
        }
        let space_id = space.id.clone();
        let new_owner_id = new_owner.id.clone();
        match self.ask(&account, |reply| Command::TransferSpace { space_id, new_owner_id, mfa_code, reply }) {
            Ok(()) => {
                self.hub.space_infos.forget(&space);
                Response::Ok
            }
            Err(refused) => *refused,
        }
    }

    fn create_event(&self, space: Key, event: protocol::SpaceEventEdit) -> Response {
        let account = space.account();
        if let Err(refused) = self.online(&account) {
            return *refused;
        }
        let space_id = space.id.clone();
        match self.ask(&account, |reply| Command::CreateEvent { space_id, event, reply }) {
            Ok(event) => Response::Event { event },
            Err(refused) => *refused,
        }
    }

    fn edit_event(&self, space: Key, event_id: String, event: protocol::SpaceEventEdit) -> Response {
        let account = space.account();
        if let Err(refused) = self.online(&account) {
            return *refused;
        }
        let space_id = space.id.clone();
        match self.ask(&account, |reply| Command::EditEvent { space_id, event_id, event, reply }) {
            Ok(event) => Response::Event { event },
            Err(refused) => *refused,
        }
    }

    fn delete_event(&self, space: Key, event_id: String) -> Response {
        let account = space.account();
        if let Err(refused) = self.online(&account) {
            return *refused;
        }
        let space_id = space.id.clone();
        match self.ask(&account, |reply| Command::DeleteEvent { space_id, event_id, reply }) {
            Ok(()) => Response::Ok,
            Err(refused) => *refused,
        }
    }

    fn space_invites(&self, space: Key) -> Response {
        let account = space.account();
        if let Err(refused) = self.online(&account) {
            return *refused;
        }
        let space_id = space.id.clone();
        match self.ask(&account, |reply| Command::SpaceInvites { space_id, reply }) {
            Ok((invites, paused)) => Response::SpaceInvites { space, invites, paused },
            Err(refused) => *refused,
        }
    }

    fn revoke_space_invite(&self, space: Key, code: String) -> Response {
        let account = space.account();
        if let Err(refused) = self.online(&account) {
            return *refused;
        }
        let code = code.trim().to_owned();
        if code.is_empty() {
            return error(ErrorCode::Refused, "Missing invite code.");
        }
        let space_id = space.id.clone();
        match self.ask(&account, |reply| Command::RevokeSpaceInvite { space_id, code, reply }) {
            Ok(()) => Response::Ok,
            Err(refused) => *refused,
        }
    }

    fn set_invites_paused(&self, space: Key, paused: bool) -> Response {
        let account = space.account();
        if let Err(refused) = self.online(&account) {
            return *refused;
        }
        let space_id = space.id.clone();
        match self.ask(&account, |reply| Command::SetInvitesPaused { space_id, paused, reply }) {
            Ok(()) => {
                self.hub.space_infos.forget(&space);
                Response::Ok
            }
            Err(refused) => *refused,
        }
    }

    fn roles(&self, space: Key) -> Response {
        let account = space.account();
        if let Err(refused) = self.online(&account) {
            return *refused;
        }
        let space_id = space.id.clone();
        match self.ask(&account, |reply| Command::Roles { space_id, reply }) {
            Ok(roles) => Response::Roles { space, roles },
            Err(refused) => *refused,
        }
    }

    fn create_role(&self, space: Key, edit: protocol::RoleEdit) -> Response {
        let account = space.account();
        if let Err(refused) = self.online(&account) {
            return *refused;
        }
        let space_id = space.id.clone();
        match self.ask(&account, |reply| Command::CreateRole { space_id, edit, reply }) {
            Ok(role) => Response::Role { role },
            Err(refused) => *refused,
        }
    }

    fn edit_role(&self, space: Key, role_id: String, edit: protocol::RoleEdit) -> Response {
        let account = space.account();
        if let Err(refused) = self.online(&account) {
            return *refused;
        }
        let space_id = space.id.clone();
        match self.ask(&account, |reply| Command::EditRole { space_id, role_id, edit, reply }) {
            Ok(role) => Response::Role { role },
            Err(refused) => *refused,
        }
    }

    fn move_roles(&self, space: Key, roles: Vec<protocol::RoleMove>) -> Response {
        let account = space.account();
        if let Err(refused) = self.online(&account) {
            return *refused;
        }
        let space_id = space.id.clone();
        match self.ask(&account, |reply| Command::MoveRoles { space_id, roles, reply }) {
            Ok(()) => Response::Ok,
            Err(refused) => *refused,
        }
    }

    fn delete_role(&self, space: Key, role_id: String) -> Response {
        let account = space.account();
        if let Err(refused) = self.online(&account) {
            return *refused;
        }
        let space_id = space.id.clone();
        match self.ask(&account, |reply| Command::DeleteRole { space_id, role_id, reply }) {
            Ok(()) => Response::Ok,
            Err(refused) => *refused,
        }
    }

    fn set_member_roles(&self, space: Key, person: Key, roles: Vec<String>) -> Response {
        if person.account() != space.account() {
            return error(ErrorCode::Refused, "That member is on another account.");
        }
        let account = space.account();
        if let Err(refused) = self.online(&account) {
            return *refused;
        }
        let space_id = space.id.clone();
        let person_id = person.id.clone();
        match self.ask(&account, |reply| Command::SetMemberRoles { space_id, person_id, roles, reply }) {
            Ok(()) => Response::Ok,
            Err(refused) => *refused,
        }
    }

    fn discover(&self, account: AccountKey, query: String, category: u32, offset: u32, limit: u32) -> Response {
        if account.network != Network::Discord {
            return error(ErrorCode::Refused, "Discovery is a Discord list.");
        }
        if let Err(refused) = self.online(&account) {
            return *refused;
        }
        match self.ask(&account, |reply| Command::Discover { query, category, offset, limit, reply }) {
            Ok((guilds, total)) => Response::Discovered { guilds, total },
            Err(refused) => *refused,
        }
    }

    fn join_discovered(&self, account: AccountKey, guild_id: String) -> Response {
        if account.network != Network::Discord || !discovery_snowflake(&guild_id) {
            return error(ErrorCode::Refused, "That is not a server you can join from Discovery.");
        }
        if let Err(refused) = self.online(&account) {
            return *refused;
        }
        match self.ask(&account, |reply| Command::JoinDiscovered { guild_id, reply }) {
            Ok((space_id, channel_id)) => Response::InviteJoined {
                space: space_id.filter(|id| discovery_snowflake(id)).map(|id| Key::new(&account, id)),
                conversation: channel_id.filter(|id| discovery_snowflake(id)).map(|id| Key::new(&account, id)),
            pending: false,
            },
            Err(refused) => *refused,
        }
    }

    fn space_gate(&self, space: Key) -> Response {
        if space.network != Network::Discord || !discovery_snowflake(&space.id) {
            return error(ErrorCode::Refused, "That is not a server.");
        }
        if let Err(refused) = self.online(&space.account()) {
            return *refused;
        }
        match self.ask(&space.account(), |reply| Command::SpaceGate { space_id: space.id.clone(), reply }) {
            Ok(mut gate) => {
                scrub_gate(&mut gate);
                Response::SpaceGate { space, gate }
            }
            Err(refused) => *refused,
        }
    }

    fn accept_rules(&self, space: Key, mut answers: Vec<String>) -> Response {
        if space.network != Network::Discord || !discovery_snowflake(&space.id) {
            return error(ErrorCode::Refused, "That is not a server.");
        }
        if let Err(refused) = self.online(&space.account()) {
            return *refused;
        }
        answers.truncate(8);
        for answer in &mut answers {
            clip(answer, 1000);
        }
        match self.ask(&space.account(), |reply| Command::AcceptRules { space_id: space.id.clone(), answers, reply }) {
            Ok(mut gate) => {
                scrub_gate(&mut gate);
                Response::SpaceGate { space, gate }
            }
            Err(refused) => *refused,
        }
    }

    fn submit_onboarding(&self, space: Key, mut options: Vec<String>) -> Response {
        if space.network != Network::Discord || !discovery_snowflake(&space.id) {
            return error(ErrorCode::Refused, "That is not a server.");
        }
        if let Err(refused) = self.online(&space.account()) {
            return *refused;
        }
        options.truncate(750);
        options.retain(|id| discovery_snowflake(id));
        match self.ask(&space.account(), |reply| Command::SubmitOnboarding { space_id: space.id.clone(), options, reply }) {
            Ok(()) => Response::Ok,
            Err(refused) => *refused,
        }
    }

    fn chat_invites(&self, conversation: Key, revoked: bool) -> Response {
        let account = conversation.account();
        if let Err(refused) = self.online(&account) {
            return *refused;
        }
        let conversation_id = conversation.id.clone();
        match self.ask(&account, |reply| Command::ChatInvites { conversation_id, revoked, reply }) {
            Ok(mut invites) => {
                invites.iter_mut().for_each(clip_invite);
                Response::ChatInvites { conversation, invites }
            }
            Err(refused) => *refused,
        }
    }

    fn create_invite(
        &self,
        conversation: Key,
        title: Option<String>,
        expire_date: Option<i64>,
        usage_limit: Option<u32>,
        request_needed: bool,
    ) -> Response {
        let account = conversation.account();
        if let Err(refused) = self.online(&account) {
            return *refused;
        }
        let conversation_id = conversation.id.clone();
        match self.ask(&account, |reply| Command::CreateInvite {
            conversation_id,
            title,
            expire_date,
            usage_limit,
            request_needed,
            reply,
        }) {
            Ok(mut invite) => {
                clip_invite(&mut invite);
                self.hub.infos.forget(&conversation);
                Response::ChatInvite { invite }
            }
            Err(refused) => *refused,
        }
    }

    fn revoke_invite(&self, conversation: Key, link: String) -> Response {
        let account = conversation.account();
        if let Err(refused) = self.online(&account) {
            return *refused;
        }
        let link = link.trim().to_owned();
        if link.is_empty() {
            return error(ErrorCode::Refused, "No invite link named to revoke.");
        }
        let conversation_id = conversation.id.clone();
        match self.ask(&account, |reply| Command::RevokeInvite { conversation_id, link, reply }) {
            Ok(mut invite) => {
                clip_invite(&mut invite);
                self.hub.infos.forget(&conversation);
                Response::ChatInvite { invite }
            }
            Err(refused) => *refused,
        }
    }

    fn join_requests(&self, conversation: Key, link: Option<String>, limit: u32) -> Response {
        let account = conversation.account();
        if let Err(refused) = self.online(&account) {
            return *refused;
        }
        let conversation_id = conversation.id.clone();
        let limit = if limit == 0 { 50 } else { limit.min(100) };
        match self.ask(&account, |reply| Command::JoinRequests { conversation_id, link, limit, reply }) {
            Ok(mut requests) => {
                requests.iter_mut().for_each(clip_join_request);
                Response::JoinRequests { conversation, requests }
            }
            Err(refused) => *refused,
        }
    }

    fn handle_join_request(&self, conversation: Key, user_id: Option<String>, approved: bool, link: Option<String>) -> Response {
        let account = conversation.account();
        if let Err(refused) = self.online(&account) {
            return *refused;
        }
        let conversation_id = conversation.id.clone();
        match self.ask(&account, |reply| Command::HandleJoinRequest {
            conversation_id,
            user_id,
            approved,
            link,
            reply,
        }) {
            Ok(()) => {
                self.hub.infos.forget(&conversation);
                Response::Ok
            }
            Err(refused) => *refused,
        }
    }

    fn leave_space(&self, space: Key) -> Response {
        let account = space.account();
        if let Err(refused) = self.online(&account) {
            return *refused;
        }
        match self.ask(&account, |reply| Command::LeaveSpace { space_id: space.id.clone(), reply }) {
            Ok(()) => Response::Ok,
            Err(refused) => *refused,
        }
    }

    fn publish(&self, conversation: Key, message_id: String) -> Response {
        let account = conversation.account();
        if let Err(refused) = self.online(&account) {
            return *refused;
        }
        match self.hub.store().message(&conversation, &message_id) {
            Ok(Some(message)) if message.published => return Response::Ok,
            Ok(_) => {}
            Err(err) => return internal(err),
        }
        match self.ask(&account, |reply| Command::Publish {
            conversation_id: conversation.id,
            message_id,
            reply,
        }) {
            Ok(()) => Response::Ok,
            Err(refused) => *refused,
        }
    }

    fn follow_announcement(&self, conversation: Key, into: Key) -> Response {
        let account = conversation.account();
        if into.account() != account {
            return error(ErrorCode::Refused, "Choose a channel on the same account.");
        }
        if let Err(refused) = self.online(&account) {
            return *refused;
        }
        let allowed = {
            let store = self.hub.store();
            match (store.conversation(&conversation), store.conversation(&into)) {
                (Ok(source), Ok(target)) => {
                    source.is_some_and(|row| row.kind == ConversationKind::Announcement)
                        && target.is_some_and(|row| row.rights.manage_webhooks)
                }
                (Err(err), _) | (_, Err(err)) => return internal(err),
            }
        };
        if !allowed {
            return error(
                ErrorCode::Refused,
                "Follow an announcement channel into a channel where you can manage webhooks.",
            );
        }
        match self.ask(&account, |reply| Command::Follow {
            conversation_id: conversation.id,
            into_channel_id: into.id,
            reply,
        }) {
            Ok(()) => Response::Ok,
            Err(refused) => *refused,
        }
    }

    fn report(
        &self,
        target: protocol::ReportTarget,
        reason: protocol::ReportReason,
        mut note: String,
        block: bool,
    ) -> Response {
        let account = target.account();
        if let Err(refused) = self.online(&account) {
            return *refused;
        }
        clip(&mut note, 1000);
        match self.ask(&account, |reply| Command::Report { target, reason, note, block, reply }) {
            Ok(()) => Response::Ok,
            Err(refused) => *refused,
        }
    }

    fn report_reasons(&self, target: protocol::ReportTarget) -> Response {
        let account = target.account();
        if let Err(refused) = self.online(&account) {
            return *refused;
        }
        match self.ask(&account, |reply| Command::ReportReasons { target, reply }) {
            Ok(reasons) if !reasons.is_empty() => Response::ReportReasons { reasons },
            Ok(_) => Response::ReportReasons { reasons: protocol::ReportReason::ALL.to_vec() },
            Err(refused) if matches!(&*refused, Response::Error { code: ErrorCode::Unsupported, .. }) => {
                Response::ReportReasons { reasons: protocol::ReportReason::ALL.to_vec() }
            }
            Err(refused) => *refused,
        }
    }

    /// Our own presence, shown at once and put back if the network refuses it.
    fn set_presence(&self, account: AccountKey, presence: Presence, status: Option<String>, status_emoji: Option<String>, clear_at: Option<i64>) -> Response {
        if let Err(refused) = self.online(&account) {
            return *refused;
        }
        let stored = self.hub.store().accounts().unwrap_or_default();
        let me = stored.into_iter().find(|row| row.key == account).map(|row| row.me).filter(|me| !me.is_empty());
        let me = me.map(|me| Key::new(&account, me));
        let status = status.map(|mut status| {
            clip(&mut status, 128);
            status
        });
        let status_emoji = status_emoji.map(|mut emoji| {
            clip(&mut emoji, 64);
            emoji
        });
        let before = me.as_ref().map(|me| self.hub.doing(me));
        if let (Some(me), Some(old)) = (&me, &before) {
            let next_status = status.as_deref().unwrap_or(&old.status);
            let next_emoji = status_emoji.as_deref().unwrap_or(&old.emoji);
            let next_until = if status.is_some() || status_emoji.is_some() || clear_at.is_some() {
                if next_status.is_empty() && next_emoji.is_empty() {
                    None
                } else {
                    clear_at.filter(|&at| at > 0)
                }
            } else {
                old.status_until
            };
            self.hub.set_presence(me.clone(), presence, next_status, true);
            if status_emoji.is_some() {
                self.hub.set_activity(me.clone(), next_emoji, old.activity.clone(), true);
            }
            self.hub.set_status_until(me.clone(), next_until, true);
            self.hub.changed(Change::Status);
        }
        match self.ask(&account, |reply| Command::SetPresence { presence, status, status_emoji, clear_at, reply }) {
            Ok(()) => Response::Ok,
            Err(refused) => {
                if let (Some(me), Some(old)) = (me, before) {
                    self.hub.set_presence(me.clone(), old.presence, &old.status, true);
                    self.hub.set_activity(me.clone(), &old.emoji, old.activity, true);
                    self.hub.set_status_until(me, old.status_until, true);
                    self.hub.changed(Change::Status);
                }
                *refused
            }
        }
    }

    /// This session's "Playing" line. Empty clears it. The name is text, never a page to open,
    /// and it is only the account the local user named.
    fn set_activity(&self, account: AccountKey, mut name: String) -> Response {
        if account.network != Network::Discord {
            return error(ErrorCode::Refused, "Sharing an activity is a Discord status.");
        }
        if let Err(refused) = self.online(&account) {
            return *refused;
        }
        clip(&mut name, 128);
        match self.ask(&account, |reply| Command::SetActivity { name, reply }) {
            Ok(()) => Response::Ok,
            Err(refused) => *refused,
        }
    }

    /// Our own profile. `None` leaves that part. Signal uses its encrypted profile-status wire;
    /// other networks dispatch `Command::SetProfile` with unsupported defaults.
    fn set_profile(
        &self,
        account: AccountKey,
        name: Option<String>,
        about: Option<String>,
        pronouns: Option<String>,
        emoji: Option<String>,
        username: Option<String>,
        birthday: Option<String>,
        photo: bool,
        accent: Option<u32>,
        banner: Option<String>,
        space: Option<Key>,
    ) -> Response {
        if account.network == Network::Signal {
            if photo {
                return error(ErrorCode::Refused, adapters::signal::PHOTO_ON_PHONE);
            }
            if username.is_some() {
                return error(ErrorCode::Refused, adapters::signal::USERNAME_ON_PHONE);
            }
            if let Err(refused) = self.online(&account) {
                return *refused;
            }
            let status = adapters::signal::profile_status(name.as_deref(), about.as_deref(), emoji.as_deref());
            return match self.ask(&account, |reply| Command::SetPresence { presence: Presence::Online, status: Some(status), status_emoji: None, clear_at: None, reply }) {
                Ok(()) => {
                    self.forget_own_profile(&account, None);
                    Response::Ok
                }
                Err(refused) => *refused,
            };
        }
        if let Err(refused) = self.online(&account) {
            return *refused;
        }
        let space_id = space.as_ref().filter(|s| s.account() == account).map(|s| s.id.clone());
        match self.ask(&account, |reply| Command::SetProfile {
            name,
            about,
            pronouns,
            username,
            emoji,
            birthday,
            accent,
            banner,
            space_id,
            reply,
        }) {
            Ok(()) => {
                self.forget_own_profile(&account, space);
                Response::Ok
            }
            Err(refused) => *refused,
        }
    }

    /// Sets our own avatar from a local file path. Maps Tiny onto its existing avatar upload.
    fn set_avatar(&self, account: AccountKey, path: String) -> Response {
        if account.network == Network::Tiny {
            let response = adapters::tiny::manage::user_avatar(account.clone(), (!path.is_empty()).then_some(path));
            if matches!(response, Response::Ok) {
                self.forget_own_profile(&account, None);
            }
            return response;
        }
        if let Err(refused) = self.online(&account) {
            return *refused;
        }
        match self.ask(&account, |reply| Command::SetAvatar { path, reply }) {
            Ok(()) => {
                self.forget_own_profile(&account, None);
                Response::Ok
            }
            Err(refused) => *refused,
        }
    }

    /// Sets or clears our per-space nickname.
    fn set_nickname(&self, space: Key, nickname: Option<String>) -> Response {
        let account = space.account();
        if let Err(refused) = self.online(&account) {
            return *refused;
        }
        let space_id = space.id.clone();
        let nickname = nickname.and_then(|n| {
            let trimmed = n.trim().to_owned();
            (!trimmed.is_empty()).then_some(trimmed)
        });
        match self.ask(&account, |reply| Command::SetNickname { space_id, nickname, reply }) {
            Ok(()) => {
                self.hub.space_infos.forget(&space);
                self.forget_own_profile(&account, Some(space));
                Response::Ok
            }
            Err(refused) => *refused,
        }
    }

    fn forget_own_profile(&self, account: &AccountKey, space: Option<Key>) {
        if let Some(me) = self.hub.store().accounts().ok().and_then(|rows| {
            rows.into_iter().find(|row| row.key == *account).map(|row| row.me).filter(|me| !me.is_empty())
        }) {
            self.hub.profiles.forget(&(Key::new(account, me), space));
        }
    }

    /// A vote, a retraction, or ending a poll. Dispatched to the account's adapter via `Command::Vote`.
    fn poll(&self, conversation: Key, message_id: String, votes: Option<Vec<u32>>) -> Response {
        let account = conversation.account();
        if let Err(refused) = self.online(&account) {
            return *refused;
        }
        let votes = votes.map(|votes| votes.into_iter().take(protocol::POLL_OPTIONS).collect::<Vec<_>>());
        let conversation_id = conversation.id;
        match self.ask(&account, |reply| Command::Vote { conversation_id, message_id, votes, reply }) {
            Ok(()) => Response::Ok,
            Err(refused) => *refused,
        }
    }

    /// One person's card: asked of the network once, kept five minutes. Opened from a Space,
    /// the adapter is asked for what is said of them there, and failing that for the card alone.
    fn profile(&self, person: Key, space: Option<Key>) -> Response {
        // Someone not in a chat yet is still asked about: Teams learns them from the short
        // profile while it answers, including a guest whose Graph user call is refused.
        let known = match self.hub.store().person(&person) {
            Ok(known) => known,
            Err(err) => return internal(err),
        };
        let cached = (person.clone(), space.clone());
        if let Some(known) = known.clone() {
            if let Some(mut profile) = self.hub.profiles.get(&cached) {
                let scoped_avatar = profile.person.avatar.clone().filter(|a| a.id.starts_with("mavatar:"));
                profile.person = self.with_presence(vec![known]).remove(0);
                if let Some(avatar) = scoped_avatar {
                    profile.person.avatar = Some(avatar);
                }
                return Response::Profile { profile: Box::new(profile) };
            }
        }
        let account = person.account();
        let space_id = space.filter(|space| space.account() == account).map(|space| space.id);
        let asked = match space_id {
            Some(space_id) => {
                let person_id = person.id.clone();
                match self.ask(&account, |reply| Command::ProfileIn { person_id, space_id, reply }) {
                    Err(refused) if matches!(*refused, Response::Error { code: ErrorCode::Unsupported, .. }) => None,
                    asked => Some(asked),
                }
            }
            None => None,
        };
        let asked = asked.unwrap_or_else(|| {
            let person_id = person.id.clone();
            self.ask(&account, |reply| Command::Profile { person_id, reply })
        });
        let about = match asked {
            Ok(about) => about,
            Err(refused) => return *refused,
        };
        let known = match known {
            Some(known) => known,
            None => match self.hub.store().person(&person) {
                Ok(Some(known)) => known,
                Ok(None) => return error(ErrorCode::NotFound, "no such person"),
                Err(err) => return internal(err),
            },
        };
        let profile = typed_profile(self.with_presence(vec![known]).remove(0), about);
        self.hub.profiles.keep(cached, profile.clone());
        Response::Profile { profile: Box::new(profile) }
    }

    /// Today's meetings, soonest first. A calendar failure is the adapter's to soften.
    fn meetings(&self, account: AccountKey) -> Response {
        if let Err(refused) = self.online(&account) {
            return *refused;
        }
        match self.ask(&account, |reply| Command::Meetings { reply }) {
            Ok(mut events) => {
                for event in &mut events {
                    clip_meeting(event);
                }
                events.retain(|event| event.start > 0 && !event.title.is_empty());
                events.sort_by_key(|event| event.start);
                events.truncate(protocol::MEETINGS_LIMIT);
                Response::Meetings { events }
            }
            Err(refused) => *refused,
        }
    }

    /// Accept, decline, or tentatively accept one meeting. Forgets cached conversation info so
    /// the next Details open reads the new answer.
    fn meeting_rsvp(&self, account: AccountKey, id: String, response: protocol::MeetingResponse, propose: Option<i64>) -> Response {
        if let Err(refused) = self.online(&account) {
            return *refused;
        }
        let mut id = id;
        clip(&mut id, 256);
        if id.is_empty() {
            return error(ErrorCode::NotFound, "no such meeting");
        }
        match self.ask(&account, |reply| Command::MeetingRsvp { id, response, propose, reply }) {
            Ok(()) => {
                self.hub.infos.forget_where(|key| key.account() == account);
                Response::Ok
            }
            Err(refused) => *refused,
        }
    }

    /// A conversation's info: its row, and what the network says beyond it, kept five minutes.
    fn conversation_info(&self, conversation: Key) -> Response {
        let row = match self.hub.store().conversation(&conversation) {
            Ok(Some(row)) => self.row(row),
            Ok(None) => return error(ErrorCode::NotFound, "no such conversation"),
            Err(err) => return internal(err),
        };
        if let Some(mut info) = self.hub.infos.get(&conversation) {
            info.conversation = row;
            return Response::ConversationInfo { info: Box::new(info) };
        }
        let conversation_id = conversation.id.clone();
        let about = match self.ask(&conversation.account(), |reply| Command::ConversationInfo { conversation_id, reply }) {
            Ok(about) => about,
            Err(refused) => return *refused,
        };
        let mut info = ConversationInfo {
            disappearing: about.disappearing.or(row.disappearing),
            conversation: row,
            description: about.description,
            members: about.members,
            online: about.online,
            created: about.created,
            creator: about.creator,
            notify: about.notify,
            pinned: about.pinned,
            external: about.external,
            link: about.link,
            bookmarks: about.bookmarks,
            pending_requests: about.pending_requests,
            tabs: about.tabs,
            meeting: about.meeting,
        };
        // The row was read before the network answered, and the answer may have said how many
        // requests wait: the row in it carries what chatd knows now.
        info.conversation.pending_requests = self.hub.pending_requests(&conversation);
        clip(&mut info.description, 4_000);
        clip(&mut info.creator, 100);
        clip(&mut info.external, 100);
        clip(&mut info.link, 300);
        info.tabs.truncate(protocol::TABS_LIMIT);
        for tab in &mut info.tabs {
            clip(&mut tab.id, 128);
            clip(&mut tab.name, 120);
            clip(&mut tab.app, 80);
            clip(&mut tab.kind, 32);
            clip(&mut tab.web_url, 1_024);
            clip(&mut tab.content_url, 1_024);
            if !tab.web_url.starts_with("https://") && !tab.web_url.starts_with("http://") {
                tab.web_url.clear();
            }
            if !tab.content_url.starts_with("https://") && !tab.content_url.starts_with("http://") {
                tab.content_url.clear();
            }
        }
        if let Some(meeting) = info.meeting.as_mut() {
            clip_meeting(meeting);
            if meeting.start <= 0 {
                info.meeting = None;
            }
        }
        self.hub.infos.keep(conversation, info.clone());
        Response::ConversationInfo { info: Box::new(info) }
    }

    fn space_info(&self, space: Key) -> Response {
        let stored = self.hub.store().spaces(Some(space.network)).map(|spaces| spaces.into_iter().find(|known| known.key == space));
        let known = match stored {
            Ok(Some(known)) => known,
            Ok(None) => return error(ErrorCode::NotFound, "no such space"),
            Err(err) => return internal(err),
        };
        if let Some(mut info) = self.hub.space_infos.get(&space) {
            info.space = known;
            return Response::SpaceInfo { info: Box::new(info) };
        }
        let space_id = space.id.clone();
        let about = match self.ask(&space.account(), |reply| Command::SpaceInfo { space_id, reply }) {
            Ok(about) => about,
            Err(refused) => return *refused,
        };
        let mut link = about.link.trim().to_owned();
        if !link.starts_with("https://") || protocol::link::Destination::parse(&link).is_none() {
            link.clear();
        }
        clip(&mut link, 2_000);
        let mut info = SpaceInfo {
            space: known,
            description: about.description,
            members: about.members,
            online: about.online,
            nickname: about.nickname,
            roles: about.roles,
            notify: about.notify,
            tags: about.tags,
            banner: about.banner,
            boost_level: about.boost_level,
            boosts: about.boosts,
            mark: about.mark,
            system_channel_id: about.system_channel_id,
            afk_channel_id: about.afk_channel_id,
            afk_timeout: about.afk_timeout,
            default_notify: about.default_notify,
            vanity_url: about.vanity_url,
            invites_disabled: about.invites_disabled,
            can_change_nickname: about.can_change_nickname,
            suppress_everyone: about.suppress_everyone,
            suppress_roles: about.suppress_roles,
            highlights: about.highlights,
            events: about.events,
            mobile_push: about.mobile_push,
            channel_overrides: about.channel_overrides,
            privacy: about.privacy,
            link,
            domain: about.domain,
            url: about.url,
        };
        clip(&mut info.description, 4_000);
        clip(&mut info.nickname, 100);
        clip(&mut info.domain, 128);
        clip(&mut info.url, 512);
        info.roles.truncate(protocol::PROFILE_ROLES);
        info.roles.iter_mut().for_each(|role| clip(role, 100));
        info.tags.truncate(200);
        for tag in &mut info.tags {
            clip(&mut tag.name, 100);
            clip(&mut tag.description, 256);
        }
        self.hub.space_infos.keep(space, info.clone());
        Response::SpaceInfo { info: Box::new(info) }
    }

    fn space_tags(&self, space: Key) -> Response {
        let account = space.account();
        if let Err(refused) = self.online(&account) {
            return *refused;
        }
        let space_id = space.id.clone();
        match self.ask(&account, |reply| Command::SpaceTags { space_id, reply }) {
            Ok(mut tags) => {
                tags.truncate(200);
                for tag in &mut tags {
                    clip(&mut tag.name, 100);
                    clip(&mut tag.description, 256);
                }
                Response::SpaceTags { space, tags }
            }
            Err(refused) => *refused,
        }
    }
    #[allow(clippy::too_many_arguments)]
    fn set_space_options(
        &self,
        space: Key,
        notify: Option<protocol::Notify>,
        suppress_everyone: Option<bool>,
        suppress_roles: Option<bool>,
        highlights: Option<bool>,
        events: Option<bool>,
        mobile_push: Option<bool>,
        reset_channel: Option<String>,
    ) -> Response {
        let account = space.account();
        if let Err(refused) = self.online(&account) {
            return *refused;
        }
        let space_id = space.id.clone();
        match self.ask(&account, |reply| Command::SetSpaceOptions {
            space_id,
            notify,
            suppress_everyone,
            suppress_roles,
            highlights,
            events,
            mobile_push,
            reset_channel,
            reply,
        }) {
            Ok(()) => {
                self.hub.space_infos.forget(&space);
                Response::Ok
            }
            Err(refused) => *refused,
        }
    }

    fn get_network_privacy(&self, account: AccountKey) -> Response {
        if let Err(refused) = self.online(&account) {
            return *refused;
        }
        match self.ask(&account, |reply| Command::GetNetworkPrivacy { reply }) {
            Ok(privacy) => Response::NetworkPrivacy { privacy },
            Err(refused) => *refused,
        }
    }

    fn set_network_privacy(&self, account: AccountKey, privacy: protocol::NetworkPrivacy) -> Response {
        if let Err(refused) = self.online(&account) {
            return *refused;
        }
        match self.ask(&account, |reply| Command::SetNetworkPrivacy { privacy, reply }) {
            Ok(privacy) => Response::NetworkPrivacy { privacy },
            Err(refused) => *refused,
        }
    }

    fn set_space_privacy(&self, space: Key, privacy: protocol::SpacePrivacy) -> Response {
        let account = space.account();
        if let Err(refused) = self.online(&account) {
            return *refused;
        }
        let space_id = space.id.clone();
        match self.ask(&account, |reply| Command::SetSpacePrivacy { space_id, privacy, reply }) {
            Ok(()) => {
                self.hub.space_infos.forget(&space);
                Response::Ok
            }
            Err(refused) => *refused,
        }
    }

    /// Something the user did to a conversation on the network: mute, leave, close. The answer
    /// is the network's; the row changes when the adapter reports it.
    fn act(&self, conversation: &Key, command: impl FnOnce(String, Reply<()>) -> Command) -> Response {
        let account = conversation.account();
        if let Err(refused) = self.online(&account) {
            return *refused;
        }
        let conversation_id = conversation.id.clone();
        match self.ask(&account, |reply| command(conversation_id, reply)) {
            Ok(()) => {
                self.hub.infos.forget(conversation);
                Response::Ok
            }
            Err(refused) => *refused,
        }
    }

    fn pinned(&self, conversation: Key) -> Response {
        let account = conversation.account();
        if let Err(refused) = self.online(&account) {
            return *refused;
        }
        let conversation_id = conversation.id.clone();
        match self.ask(&account, |reply| Command::Pinned { conversation_id, reply }) {
            Ok(mut messages) => {
                messages.truncate(protocol::PINNED_PAGED_LIMIT);
                messages.iter_mut().for_each(Message::bound);
                Response::Pinned { conversation, messages }
            }
            Err(refused) => *refused,
        }
    }

    fn export_cache(
        &self,
        scope: protocol::ExportScope,
        destination: String,
        since: Option<i64>,
        until: Option<i64>,
        include_files: bool,
    ) -> Response {
        let dest = destination.trim();
        if dest.is_empty() {
            return error(ErrorCode::Refused, "Choose a destination folder for the export.");
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);
        // Read before the store is held: an export shows no more than the window does.
        let withheld = self.withheld();
        match crate::export::run(|| self.hub.store(), &scope, &withheld, std::path::Path::new(dest), since, until, include_files, now) {
            Ok(summary) => Response::Exported {
                path: summary.path.to_string_lossy().into_owned(),
                conversations: summary.conversations,
                messages: summary.messages,
                files: summary.files,
                earliest: summary.earliest,
                latest: summary.latest,
            },
            Err(why) => error(ErrorCode::Refused, why),
        }
    }

    fn forward(&self, from: Key, message_ids: Vec<String>, to: Vec<Key>, note: String) -> Response {
        if message_ids.is_empty() || to.is_empty() {
            return error(ErrorCode::Refused, "Choose at least one message and one conversation.");
        }
        if to.len() > protocol::FORWARD_LIMIT {
            return error(
                ErrorCode::Refused,
                format!("You can forward to at most {} conversations at once.", protocol::FORWARD_LIMIT),
            );
        }
        let account = from.account();
        if to.iter().any(|target| target.account() != account) {
            return error(
                ErrorCode::Refused,
                "Forwarding only works within the same account. Use Copy to… for another account.",
            );
        }
        if let Err(refused) = self.online(&account) {
            return *refused;
        }
        let to_ids: Vec<String> = to.iter().map(|k| k.id.clone()).collect();
        let from_id = from.id.clone();
        match self.ask(&account, |reply| Command::Forward {
            from_conversation_id: from_id,
            message_ids,
            to_conversation_ids: to_ids,
            note,
            reply,
        }) {
            Ok(outcomes) => {
                let results = outcomes
                    .into_iter()
                    .map(|(id, res)| protocol::ForwardOutcome {
                        conversation: Key { id, ..from.clone() },
                        ok: res.is_ok(),
                        error: res.err(),
                    })
                    .collect();
                Response::Forwarded { results }
            }
            Err(refused) => *refused,
        }
    }

    fn resolve_link(&self, url: &str) -> Response {
        if let Some(parsed) = protocol::link::telegram_app_link(url) {
            // Bound first: the store is free again before an adapter that reads it is asked.
            let stored = self.hub.store().resolve_link(&parsed);
            return match stored {
                Ok(Some(conv)) => Response::Resolved {
                    conversation: Some(conv.key),
                    message_id: parsed.message_id,
                    title: conv.title,
                },
                Ok(None) => self.preview_telegram_link(url),
                Err(err) => internal(err),
            };
        }
        // telegram.dog, tg://, a traversal, or a pack: not an in-app open, and not a command.
        if protocol::link::telegram_family(url) {
            return Response::Resolved { conversation: None, message_id: None, title: String::new() };
        }
        let Some(parsed) = protocol::link::parse_network_link(url) else {
            return Response::Resolved { conversation: None, message_id: None, title: String::new() };
        };
        // Bound first: the store is free again before an adapter that reads it is asked.
        let stored = self.hub.store().resolve_link(&parsed);
        match stored {
            Ok(Some(conv)) => Response::Resolved {
                conversation: Some(conv.key),
                message_id: parsed.message_id,
                title: conv.title,
            },
            Ok(None) => {
                if parsed.network == Network::Telegram && parsed.space.is_none() {
                    let accounts: Vec<AccountKey> = self
                        .hub
                        .links()
                        .into_iter()
                        .filter(|linked| linked.account.network == Network::Telegram && linked.link == Link::Connected)
                        .map(|linked| linked.account)
                        .collect();
                    for account in accounts {
                        if let Ok(Some((id, title))) = self.ask(&account, |reply| Command::ResolveUsername {
                            username: parsed.channel.clone(),
                            reply,
                        }) {
                            return Response::Resolved {
                                conversation: Some(Key::new(&account, id)),
                                message_id: parsed.message_id,
                                title,
                            };
                        }
                    }
                }
                Response::Resolved { conversation: None, message_id: None, title: String::new() }
            }
            Err(err) => internal(err),
        }
    }

    /// A `t.me` link the cache does not have. One connected Telegram account may preview it.
    /// Nothing here joins the chat. No connected account, or no such username, is "not here".
    fn preview_telegram_link(&self, url: &str) -> Response {
        let Some(account) = self
            .hub
            .links()
            .into_iter()
            .find(|linked| linked.account.network == Network::Telegram && linked.link == Link::Connected)
            .map(|linked| linked.account)
        else {
            return Response::Resolved { conversation: None, message_id: None, title: String::new() };
        };
        match self.ask(&account, |reply| Command::OpenLink { url: url.to_owned(), reply }) {
            Ok(Some(opened)) => Response::Resolved {
                conversation: Some(Key::new(&account, opened.conversation_id)),
                message_id: opened.message_id,
                title: opened.title,
            },
            _ => Response::Resolved { conversation: None, message_id: None, title: String::new() },
        }
    }

    fn source(&self, conversation: Key, message_id: String) -> Response {
        let account = conversation.account();
        if let Err(refused) = self.online(&account) {
            return *refused;
        }
        let conversation_id = conversation.id;
        match self.ask(&account, |reply| Command::Source { conversation_id, message_id, reply }) {
            Ok(text) => Response::Source { text },
            Err(refused) => *refused,
        }
    }

    fn catalog(&self, account: AccountKey, kind: CatalogKind, space: Option<Key>, query: String, cursor: Option<String>, refresh: bool) -> Response {
        let mut query = query.trim().to_owned();
        clip(&mut query, 100);
        let asked = (account.clone(), kind, space.clone(), query.clone(), cursor.clone());
        // The first page of Telegram stickers is rebuilt on every open. A pack can be installed
        // on another device between opens, and the adapter refetches that page for that reason.
        // The few-minute catalog cache would keep showing the old list. A `refresh` ask (the
        // picker's button) skips the cache the same way, for any kind.
        let refetch = refresh
            || (account.network == Network::Telegram
                && kind == CatalogKind::Stickers
                && query.is_empty()
                && cursor.is_none());
        if refresh && cursor.is_none() {
            // A first-page refresh invalidates every cached page for this catalog so subsequent
            // pages read the refreshed snapshot instead of stale cached pages.
            self.hub.catalogs.forget_where(|(acct, cached_kind, cached_space, ..)| {
                acct == &account && *cached_kind == kind && cached_space == &space
            });
        }
        if !refetch {
            if let Some((items, cursor)) = self.hub.catalogs.get(&asked) {
                return Response::Catalog { items, cursor };
            }
        }
        if let Err(refused) = self.online(&account) {
            return *refused;
        }
        let space_id = space.filter(|space| space.account() == account).map(|space| space.id);
        let refresh_source = refresh && cursor.is_none();
        match self.ask(&account, |reply| Command::Catalog { kind, space_id, query, cursor, refresh: refresh_source, reply }) {
            Ok(mut page) => {
                page.items.truncate(protocol::CATALOG_LIMIT);
                for item in &mut page.items {
                    clip(&mut item.name, 100);
                    clip(&mut item.pack, 100);
                    clip(&mut item.set, 80);
                }
                self.hub.catalogs.keep(asked, (page.items.clone(), page.cursor.clone()));
                Response::Catalog { items: page.items, cursor: page.cursor }
            }
            Err(refused) => *refused,
        }
    }

    /// Voice channels and calls with a friend in them now, the fullest first.
    fn in_voice(&self, network: Option<Network>) -> Response {
        let mut occupied = self.hub.occupied();
        occupied.retain(|(conversation, _)| network.is_none_or(|network| conversation.network == network));
        occupied.retain(|(conversation, _)| self.shows(&conversation.account()));
        occupied.sort_by_key(|(conversation, occupants)| (std::cmp::Reverse(occupants.total), conversation.id.clone()));
        let mut rows = Vec::new();
        {
            let store = self.hub.store();
            for (conversation, occupants) in occupied {
                let Ok(Some(row)) = store.conversation(&conversation) else {
                    continue;
                };
                let friend = occupants.people.iter().any(|occupant| {
                    store.person(&occupant.person).ok().flatten().is_some_and(|person| person.relation == Relation::Friend)
                });
                if friend || row.kind.is_direct() {
                    rows.push(row);
                }
                if rows.len() >= 50 {
                    break;
                }
            }
        }
        let total = rows.len() as u32;
        Response::Conversations { conversations: self.rows(rows), total, counts: InboxCounts::default() }
    }

    /// Who could I talk to now: in a call, around, talked to lately. Bots never.
    fn around(&self, network: Option<Network>) -> Response {
        let read = {
            let store = self.hub.store();
            let owned = store.owned(network, 2_000);
            let talked = store.talked_to(network, now() - crate::store::RECENT_SECONDS, 500);
            let requests = store.incoming(network);
            owned.and_then(|owned| Ok((owned, talked?, requests?)))
        };
        let (owned, talked, requests) = match read {
            Ok(read) => read,
            Err(err) => return internal(err),
        };
        let (mut in_call, mut online, mut recent) = (Vec::new(), Vec::new(), Vec::new());
        let mut seen = std::collections::HashSet::new();
        let talked_ids: std::collections::HashSet<Key> = talked.iter().map(|person| person.key.clone()).collect();
        for person in self.with_presence(owned.into_iter().chain(talked).collect()) {
            if !self.shows(&person.key.account()) || !seen.insert(person.key.clone()) {
                continue;
            }
            if person.activity.as_ref().is_some_and(|activity| activity.kind.in_call()) {
                in_call.push(person);
            } else if person.presence.is_around() {
                online.push(person);
            } else if talked_ids.contains(&person.key) {
                recent.push(person);
            }
        }
        for section in [&mut in_call, &mut online, &mut recent] {
            section.sort_by_cached_key(|person| person.name.to_lowercase());
            section.truncate(protocol::AROUND_LIMIT);
        }
        Response::Around { requests, in_call, online, recent }
    }

    /// What was shared: from the cache, saying it is only that; or, because the user asked,
    /// from the network's own search.
    fn shared(&self, conversation: Key, kind: SharedKind, before: Option<String>, limit: u32, search: bool) -> Response {
        if !self.shows(&conversation.account()) {
            return error(ErrorCode::NotFound, "signed out");
        }
        let limit = limit.min(PAGE_LIMIT);
        if !search {
            return match self.hub.store().shared(&conversation, kind, before.as_deref(), limit) {
                Ok(Some((items, more))) => Response::Shared { conversation, items, more, complete: false, total: None },
                Ok(None) => error(ErrorCode::NotFound, "no such conversation"),
                Err(err) => internal(err),
            };
        }
        let account = conversation.account();
        if let Err(refused) = self.online(&account) {
            return *refused;
        }
        let conversation_id = conversation.id.clone();
        match self.ask(&account, |reply| Command::SearchShared { conversation_id, kind, before, limit, reply }) {
            Ok(mut page) => {
                page.items.truncate(limit as usize);
                Response::Shared { conversation, items: page.items, more: page.more, complete: true, total: page.total }
            }
            Err(refused) => *refused,
        }
    }

    fn call_history(&self, account: AccountKey, missed: bool, before: Option<String>, limit: u32) -> Response {
        if let Err(refused) = self.online(&account) {
            return *refused;
        }
        let limit = limit.clamp(1, PAGE_LIMIT);
        match self.ask(&account, |reply| Command::CallHistory { missed, before, limit, reply }) {
            Ok(mut page) => {
                page.entries.truncate(limit as usize);
                Response::CallHistory { entries: page.entries, next: page.next, more: page.more }
            }
            Err(refused) => *refused,
        }
    }

    fn delete_call_entries(&self, account: AccountKey, message_ids: Vec<String>, revoke: bool) -> Response {
        if message_ids.is_empty() {
            return Response::Ok;
        }
        if let Err(refused) = self.online(&account) {
            return *refused;
        }
        match self.ask(&account, |reply| Command::DeleteCallEntries { message_ids, revoke, reply }) {
            Ok(()) => Response::Ok,
            Err(refused) => *refused,
        }
    }

    fn get_privacy(&self, account: AccountKey, key: protocol::PrivacyKey) -> Response {
        if let Err(refused) = self.online(&account) {
            return *refused;
        }
        match self.ask(&account, |reply| Command::GetPrivacy { key, reply }) {
            Ok(policy) => Response::Privacy { key, policy },
            Err(refused) => *refused,
        }
    }

    fn set_privacy(&self, account: AccountKey, key: protocol::PrivacyKey, policy: protocol::PrivacyPolicy) -> Response {
        if let Err(refused) = self.online(&account) {
            return *refused;
        }
        match self.ask(&account, |reply| Command::SetPrivacy { key, policy, reply }) {
            Ok(policy) => Response::Privacy { key, policy },
            Err(refused) => *refused,
        }
    }

    fn get_out_of_office(&self, account: AccountKey) -> Response {
        if let Err(refused) = self.online(&account) {
            return *refused;
        }
        match self.ask(&account, |reply| Command::GetOutOfOffice { reply }) {
            Ok(ooo) => Response::OutOfOffice { ooo },
            Err(refused) => *refused,
        }
    }

    fn set_out_of_office(&self, account: AccountKey, ooo: protocol::OutOfOffice) -> Response {
        if let Err(refused) = self.online(&account) {
            return *refused;
        }
        match self.ask(&account, |reply| Command::SetOutOfOffice { ooo, reply }) {
            Ok(ooo) => {
                self.forget_own_profile(&account, None);
                Response::OutOfOffice { ooo }
            }
            Err(refused) => *refused,
        }
    }

    fn get_auto_download(&self, account: AccountKey) -> Response {
        if let Err(refused) = self.online(&account) {
            return *refused;
        }
        match self.ask(&account, |reply| Command::GetAutoDownload { reply }) {
            Ok(settings) => Response::AutoDownload { settings },
            Err(refused) => *refused,
        }
    }

    fn get_boosts(&self, conversation: Key) -> Response {
        if let Err(refused) = self.online(&conversation.account()) {
            return *refused;
        }
        let conversation_id = conversation.id.clone();
        match self.ask(&conversation.account(), |reply| Command::GetBoosts { conversation_id, reply }) {
            Ok(status) => Response::Boosts { conversation, status },
            Err(refused) => *refused,
        }
    }

    fn bot_menu(&self, conversation: Key) -> Response {
        if let Err(refused) = self.online(&conversation.account()) {
            return *refused;
        }
        let conversation_id = conversation.id.clone();
        match self.ask(&conversation.account(), |reply| Command::GetBotMenu { conversation_id, reply }) {
            Ok(menu) => Response::BotMenu { conversation, menu },
            Err(refused) => *refused,
        }
    }

    fn start_bot(&self, conversation: Key, start_param: String) -> Response {
        if let Err(refused) = self.online(&conversation.account()) {
            return *refused;
        }
        let conversation_id = conversation.id.clone();
        match self.ask(&conversation.account(), |reply| Command::StartBot { conversation_id, start_param, reply }) {
            Ok(()) => Response::Ok,
            Err(refused) => *refused,
        }
    }

    fn share_phone(&self, conversation: Key) -> Response {
        if let Err(refused) = self.online(&conversation.account()) {
            return *refused;
        }
        let conversation_id = conversation.id.clone();
        match self.ask(&conversation.account(), |reply| Command::SharePhone { conversation_id, reply }) {
            Ok(()) => Response::Ok,
            Err(refused) => *refused,
        }
    }

    fn apply_boost(&self, conversation: Key) -> Response {
        if let Err(refused) = self.online(&conversation.account()) {
            return *refused;
        }
        let conversation_id = conversation.id.clone();
        match self.ask(&conversation.account(), |reply| Command::ApplyBoost { conversation_id, reply }) {
            Ok(status) => Response::Boosts { conversation, status },
            Err(refused) => *refused,
        }
    }

    fn set_auto_download(&self, account: AccountKey, settings: protocol::AutoDownload) -> Response {
        if let Err(refused) = self.online(&account) {
            return *refused;
        }
        match self.ask(&account, |reply| Command::SetAutoDownload { settings, reply }) {
            Ok(settings) => Response::AutoDownload { settings },
            Err(refused) => *refused,
        }
    }

    /// Drops an unsent row locally. A queued send is cancelled this way: the adapter never had it.
    fn drop_unsent(&self, conversation: Key, client_id: &str, message: &Message) -> Response {
        match self.hub.store().delete_message(&conversation, client_id) {
            Ok(_) => {
                crate::blobs::upload::discard(&outgoing_files(message));
                self.hub.changed(Change::Messages { conversation: conversation.clone() });
                self.hub.changed(Change::Conversation { conversation });
                Response::Ok
            }
            Err(err) => internal(err),
        }
    }

    /// The unsent message with this client id, if it is one the user may retry or discard.
    fn unsent(&self, conversation: &Key, client_id: &str) -> Result<Message, Refused> {
        match self.hub.store().message(conversation, client_id) {
            Ok(Some(message)) if message.state != SendState::Sent => Ok(message),
            Ok(_) => Err(Box::new(error(ErrorCode::NotFound, "no such unsent message"))),
            Err(err) => Err(Box::new(internal(err))),
        }
    }

    /// A browser store that has never signed in, so a second Discord account does not reuse the
    /// first account's cookies.
    fn fresh_discord_store() -> String {
        use std::sync::atomic::{AtomicU32, Ordering};
        static N: AtomicU32 = AtomicU32::new(0);
        format!("discord-fresh-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed))
    }

    /// True when a Discord account is already connected or stored, so the next sign-in must not
    /// reuse that account's browser profile.
    fn discord_open(&self) -> bool {
        if lock(&self.adapters).keys().any(|key| key.network == Network::Discord) {
            return true;
        }
        match session::read(Network::Discord) {
            session::Stored::Found(session) => adapters::accounts(Network::Discord, &session).is_ok(),
            _ => false,
        }
    }

    /// Shows the network's sign-in and waits for the user to finish it.
    fn sign_in(&self, network: Network, at: Option<(i32, i32)>, resume: Option<String>, kind: Option<String>) -> Response {
        if !adapters::supported(network) {
            return error(
                ErrorCode::Unsupported,
                format!("{} is not built yet", network.label()),
            );
        }
        // Signal links this computer from the phone, in the sheet the shell draws itself
        // (`SignInBegin`); it has no sign-in page for a window to show.
        if network == Network::Signal {
            return error(ErrorCode::Unsupported, "Signal signs in by linking from your phone, not in a window.");
        }
        // Tiny signs in through the sheet (`SignInBegin`), never the browser helper.
        if network == Network::Tiny {
            return error(ErrorCode::Unsupported, "A Tiny server signs in in the sheet, not in a window.");
        }
        // A scratch directory signs nobody in. A test may still name a helper of its own, to
        // see what it is run with and how its answer is told; its session is never kept.
        // A phone shows the page in its own web view (`protocol::web_sign_in`) and the same
        // logic as the helper's runs here (`login::web`); a desktop runs the helper.
        let web = protocol::web_sign_in::provider();
        if !session::enabled() && std::env::var_os("TINYCLIENT_LOGIN").is_none() && web.is_none() {
            return error(ErrorCode::SignIn, "sign-in is off while TINYCLIENT_DIR is set");
        }
        if let Some(account) = resume {
            return self.resume_sign_in(network, at, &account);
        }
        let personal = network == Network::Teams && kind.as_deref() == Some("personal");
        let label = if personal { "teams-personal".to_owned() } else { network.label().to_lowercase() };
        let fresh = network == Network::Discord && self.discord_open();
        let store = if fresh { Self::fresh_discord_store() } else { label.clone() };
        let session = match web {
            Some(web) => match login::web::sign_in_in(&*web, &label, None, &store) {
                Ok(session) => session,
                Err(code) => return sign_in_ended(network, Some(code)),
            },
            None => match self.sign_in_helper(network, &label, at, None, fresh) {
                Ok(session) => session,
                Err(answer) => return *answer,
            },
        };
        // Discord and Teams add the account that just signed in and leave the others connected.
        // Slack's helper returns every workspace, so that session still replaces the network.
        let additive = matches!(network, Network::Discord | Network::Teams);
        let fresh_ids = if additive {
            match adapters::accounts(network, &session) {
                Ok(found) => found.into_iter().map(|signed| signed.account).collect(),
                Err(why) => return error(ErrorCode::SignIn, why),
            }
        } else {
            Vec::new()
        };
        let session = match merged(network, &session) {
            Ok(session) => session,
            Err(why) => return error(ErrorCode::SignIn, why),
        };
        let started = session::save(network, &session).and_then(|()| {
            if additive {
                for id in &fresh_ids {
                    let key = AccountKey { network, account: id.clone() };
                    lock(&self.adapters).remove(&key);
                    self.start_accounts(network, &session, Some(id), adapters::Follows::SignIn)?;
                }
                Ok(())
            } else {
                lock(&self.adapters).retain(|account, _| account.network != network);
                self.connect(network, &session, adapters::Follows::SignIn)
            }
        });
        match started {
            Ok(()) => self.status(),
            Err(why) => error(ErrorCode::SignIn, why),
        }
    }

    /// Continues Slack SSO or two-factor for one workspace. The helper opens that workspace's
    /// address. Only that account's token is saved, and only that adapter is restarted.
    fn resume_sign_in(&self, network: Network, at: Option<(i32, i32)>, account: &str) -> Response {
        if network != Network::Slack {
            return error(ErrorCode::Unsupported, "Only a Slack workspace can be continued this way.");
        }
        let stored = match session::read(Network::Slack) {
            session::Stored::Found(session) => session,
            session::Stored::Absent => return error(ErrorCode::SignIn, "That workspace is not signed in."),
            session::Stored::Unreadable(why) => {
                return error(ErrorCode::Internal, format!("The session could not be read from {}: {why}", session::STORE));
            }
        };
        match adapters::slack::accounts(&stored) {
            Ok(found) if found.iter().any(|signed| signed.account == account) => {}
            Ok(_) => return error(ErrorCode::SignIn, "That workspace is not signed in."),
            Err(why) => return error(ErrorCode::SignIn, why),
        }
        let Some(url) = adapters::slack::workspace_url(&stored, account) else {
            return error(ErrorCode::SignIn, "That workspace has no address to continue at.");
        };
        let fresh = match protocol::web_sign_in::provider() {
            Some(web) => match login::web::sign_in(&*web, "slack", Some(&url)) {
                Ok(session) => session,
                Err(code) => return self.resume_ended(account, sign_in_ended(network, Some(code))),
            },
            None => match self.sign_in_helper(network, "slack", at, Some(&url), false) {
                Ok(session) => session,
                Err(answer) => return self.resume_ended(account, *answer),
            },
        };
        let Some(merged) = adapters::slack::resumed(&stored, &fresh, account) else {
            return error(ErrorCode::SignIn, "That workspace did not come back signed in.");
        };
        let key = AccountKey { network: Network::Slack, account: account.to_owned() };
        let started = session::save(Network::Slack, &merged).and_then(|()| {
            lock(&self.adapters).remove(&key);
            self.hub.set_required(&key, "");
            self.start_accounts(Network::Slack, &merged, Some(account), adapters::Follows::SignIn)
        });
        match started {
            Ok(()) => self.status(),
            Err(why) => error(ErrorCode::SignIn, why),
        }
    }

    /// A continue that the page refused because this browser is not allowed is said on the
    /// account row. Closing the window leaves the demand where it was.
    fn resume_ended(&self, account: &str, ended: Response) -> Response {
        if matches!(ended, Response::Error { code: ErrorCode::SignInBlocked, .. }) {
            let key = AccountKey { network: Network::Slack, account: account.to_owned() };
            self.hub.set_required(&key, adapters::slack::BROWSER_BLOCKED);
            return self.status();
        }
        ended
    }

    /// The desktop's sign-in: the helper window (`tinyclient-login`), and the session it prints.
    /// `start` opens that Slack address instead of the usual sign-in page.
    fn sign_in_helper(&self, network: Network, label: &str, at: Option<(i32, i32)>, start: Option<&str>, fresh: bool) -> Result<String, Refused> {
        let helper = login_path().and_then(|path| {
            let mut helper = std::process::Command::new(path);
            protocol::log_policy::share_session(&mut helper);
            protocol::launch::no_console(&mut helper).arg(label);
            if fresh {
                helper.arg("--fresh");
            }
            if let Some(start) = start {
                helper.args(["--start", start]);
            }
            if let Some((x, y)) = at {
                helper.args(["--at", &format!("{x},{y}")]);
            }
            helper.stderr(std::process::Stdio::inherit()).output()
        });
        match helper {
            Ok(output) if output.status.success() => Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned()),
            Ok(output) => Err(Box::new(sign_in_ended(network, output.status.code()))),
            Err(err) => Err(Box::new(error(ErrorCode::SignIn, format!("sign-in could not start: {err}")))),
        }
    }

    /// Resolves a Tiny server target for 1-click re-authentication: prefers the exact saved
    /// session origin (preserving scheme, port, and plain-HTTP confirmation), then falls back to
    /// an explicit `server` hint or the stored account row's host name.
    fn resolve_tiny_target(
        &self,
        account: Option<&AccountKey>,
        server: Option<&str>,
    ) -> Option<adapters::tiny::signin::Target> {
        if let Some(account) = account.filter(|a| a.network == Network::Tiny) {
            if let Some((base, plain_http_ok)) = adapters::tiny::saved_server(account) {
                return Some(adapters::tiny::signin::Target {
                    server: base,
                    plain_http_ok,
                });
            }
            if let Some(hint) = server.map(str::trim).filter(|s| !s.is_empty()) {
                return Some(adapters::tiny::signin::Target {
                    server: hint.to_owned(),
                    plain_http_ok: false,
                });
            }
            if let Ok(accounts) = self.hub.store().accounts() {
                if let Some(row) = accounts
                    .into_iter()
                    .find(|row| row.key == *account && !row.name.trim().is_empty())
                {
                    return Some(adapters::tiny::signin::Target {
                        server: row.name,
                        plain_http_ok: false,
                    });
                }
            }
            return None;
        }
        server
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|hint| adapters::tiny::signin::Target {
                server: hint.to_owned(),
                plain_http_ok: false,
            })
    }

    /// A sign-in the shell draws itself: begins it, or passes on what the user did, and answers
    /// with the step to draw. Whenever it ends signed in, `adopt` keeps the session and starts
    /// the account; that may be long after this answered (a QR code scanned later).
    fn sign_in_step(
        &self,
        network: Network,
        input: Option<protocol::SignInInput>,
        target: Option<adapters::tiny::signin::Target>,
    ) -> Response {
        let (hub, adapters) = (self.hub.clone(), self.adapters.clone());
        let adopt = move |session: &str| adopt(&hub, &adapters, network, session);
        let step = match network {
            Network::Telegram => adapters::telegram::signin::step(&self.hub, input, Box::new(adopt)),
            Network::Signal => adapters::signal::signin::step(&self.hub, input, Box::new(adopt)),
            Network::Messages => adapters::messages::signin::step(&self.hub, input, Box::new(adopt)),
            Network::Tiny => adapters::tiny::signin::step_target(&self.hub, input, target, Box::new(adopt)),
            Network::Mattermost => adapters::mattermost::signin::step(input, Box::new(adopt)),
            _ => Err(format!("{} signs in in its own window.", network.label())),
        };
        match step {
            Ok(step) => Response::SignIn { network, step },
            Err(why) => error(ErrorCode::Unsupported, why),
        }
    }

    fn sign_out(&self, account: AccountKey, erase: bool) -> Response {
        // Taken out of the map first, so nothing else is asked of it; kept until it has had
        // its time to end the session on the network, since dropping it stops its threads.
        let adapter = lock(&self.adapters).remove(&account);
        // What the network would not do, in words for the person. The account is signed out
        // either way, so it rides on the answer instead of failing the request.
        let mut notice = String::new();
        if let Some(adapter) = adapter {
            let (reply, done) = channel();
            adapter.command(Command::SignOut(reply));
            // Answered, or dropped unanswered by an adapter with nothing to end, or too slow.
            notice = sign_out_notice(done.recv_timeout(SIGN_OUT));
        }
        let stored = match session::read(account.network) {
            session::Stored::Found(session) => Some(session),
            session::Stored::Absent => None,
            // Forgetting the item now would sign out every other account it holds.
            session::Stored::Unreadable(why) => return error(ErrorCode::Internal, format!("The session could not be read from {}: {why}", session::STORE)),
        };
        if account.network == Network::Tiny {
            if erase {
                adapters::tiny::erase_history(&account.account);
            } else if let Some(session) = &stored {
                // The key of what this device opened outlives the session that held it. Kept or
                // not, the sign-out goes on: the history then stays sealed and unread.
                if let Err(why) = adapters::tiny::keep_history(session, &account.account) {
                    tracing::warn!("chatd: Tiny: the history key could not be kept: {why}");
                }
            }
        }
        let left = stored.and_then(|session| adapters::without(account.network, &session, &account.account));
        match left {
            Some(session) => {
                if let Err(why) = session::save(account.network, &session) {
                    if session::enabled() {
                        return error(ErrorCode::Internal, why);
                    }
                }
            }
            None => session::forget(account.network),
        }
        self.forget(&account);
        self.hub.set_link(&account, Link::SignedOut, "");
        self.hub.changed(Change::Status);
        self.status_saying(&notice)
    }

    /// A device transfer moved this account to another device: it is forgotten here without
    /// ending its session on the network (that session, or the token itself, now works on the
    /// other device). A Tiny account's encrypted history here is erased with it.
    fn forget_locally(&self, account: &AccountKey) {
        let _ = lock(&self.adapters).remove(account);
        let stored = match session::read(account.network) {
            session::Stored::Found(session) => Some(session),
            session::Stored::Absent => None,
            session::Stored::Unreadable(why) => {
                tracing::warn!("chatd: transfer: a moved account was not forgotten: the session could not be read ({why})");
                return;
            }
        };
        if account.network == Network::Tiny {
            adapters::tiny::erase_history(&account.account);
        }
        match stored.and_then(|session| adapters::without(account.network, &session, &account.account)) {
            Some(session) => {
                if let Err(why) = session::save(account.network, &session) {
                    tracing::warn!("chatd: transfer: {why}");
                }
            }
            None => session::forget(account.network),
        }
        self.forget(account);
        self.hub.set_link(account, Link::SignedOut, "");
        self.hub.changed(Change::Status);
    }

    /// Wipes local session, history, and adapter state after `DELETE /v1/me` succeeded on the
    /// server, without calling `DELETE /v1/session` or keeping history.
    fn forget_deleted_tiny(&self, account: AccountKey) -> Response {
        let _ = lock(&self.adapters).remove(&account);
        let stored = match session::read(account.network) {
            session::Stored::Found(session) => Some(session),
            session::Stored::Absent => None,
            session::Stored::Unreadable(why) => {
                return error(ErrorCode::Internal, format!("The session could not be read from {}: {why}", session::STORE));
            }
        };
        adapters::tiny::erase_history(&account.account);
        let left = stored.and_then(|session| adapters::without(account.network, &session, &account.account));
        match left {
            Some(session) => {
                if let Err(why) = session::save(account.network, &session) {
                    if session::enabled() {
                        return error(ErrorCode::Internal, why);
                    }
                }
            }
            None => session::forget(account.network),
        }
        self.forget(&account);
        self.hub.set_link(&account, Link::SignedOut, "");
        self.hub.changed(Change::Status);
        self.status()
    }

    /// A seat in a Tiny room's call, or someone else's taken away, over that server's live
    /// socket. The answer is the server's.
    fn tiny_call(&self, account: &AccountKey, may: &str, ids: &[String], ask: impl FnOnce(Reply<()>) -> adapters::tiny::live::Ask) -> Response {
        let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
        if let Err(answer) = adapters::tiny::call_allowed(account, may, &ids) {
            return answer;
        }
        self.tiny_ask(account, ask)
    }

    /// Server mute, deafen or move, on a server with voice moderation, over its live socket.
    fn tiny_moderate(&self, account: &AccountKey, needs: &[&str], ids: &[&str], ask: impl FnOnce(Reply<()>) -> adapters::tiny::live::Ask) -> Response {
        let feature = protocol::TINY_FEATURE_VOICE_MODERATION;
        if let Err(answer) = adapters::tiny::manage::call_allowed(account, feature, needs, ids) {
            return answer;
        }
        self.tiny_ask(account, ask)
    }

    fn tiny_ask(&self, account: &AccountKey, ask: impl FnOnce(Reply<()>) -> adapters::tiny::live::Ask) -> Response {
        if let Err(refused) = self.online(account) {
            return *refused;
        }
        match self.ask(account, |reply| Command::Tiny(ask(reply))) {
            Ok(()) => Response::Ok,
            Err(refused) => *refused,
        }
    }

    /// A seat in a Tiny room. With audio, chatd's call holds it, and the server hears of the
    /// mute or deafen the call joined with (V4) once the seat is taken.
    fn tiny_join(&self, account: AccountKey, room_id: String) -> Response {
        let ids = [room_id.clone()];
        let room = Key::new(&account, &room_id);
        self.hub.calls.clicked(&room);
        let answer = self.tiny_call(&account, "community.calls.join", &ids, |reply| adapters::tiny::live::Ask::Join { room_id, reply });
        if answer == Response::Ok {
            if let Some(call) = self.hub.calls.describe().0.filter(|call| call.conversation == room && (call.muted || call.deafened)) {
                self.command(&account, Command::CallAudio { muted: call.muted, deafened: call.deafened });
            }
        }
        answer
    }

    /// Only a conversation tinyclient can carry a call for starts one. Anything else is refused
    /// before mediad is spawned or the network hears a thing.
    fn call_start(&self, conversation: Key) -> Response {
        // A Tiny room is a seat on the live socket. A direct message rings, and media starts
        // only once the other person accepts.
        if conversation.network == Network::Tiny {
            return self.tiny_call_start(conversation);
        }
        match self.hub.store().conversation(&conversation) {
            Ok(Some(row)) if row.call == CallSupport::Native => {}
            Ok(Some(row)) if row.call == CallSupport::Handoff => {
                return error(ErrorCode::Unsupported, format!("{} calls open in its own app.", conversation.network.label()))
            }
            Ok(Some(row)) if row.call == CallSupport::Restricted => {
                return error(ErrorCode::Refused, "This person's privacy settings don't allow calls.")
            }
            Ok(Some(_)) => return error(ErrorCode::Unsupported, "This conversation has no calls tinyclient can join."),
            Ok(None) => return error(ErrorCode::NotFound, "no such conversation"),
            Err(err) => return internal(err),
        }
        if let Err(err) = self.hub.calls.start(&self.hub, conversation.clone()) {
            return call_error(err);
        }
        self.join(conversation);
        self.status()
    }

    /// Places a 1:1 video call (`video: true` on `phone.requestCall`).
    fn call_start_video(&self, conversation: Key) -> Response {
        if conversation.network == Network::Tiny {
            return self.tiny_call_start(conversation);
        }
        match self.hub.store().conversation(&conversation) {
            Ok(Some(row)) if row.call == CallSupport::Native => {}
            Ok(Some(row)) if row.call == CallSupport::Handoff => {
                return error(ErrorCode::Unsupported, format!("{} calls open in its own app.", conversation.network.label()))
            }
            Ok(Some(row)) if row.call == CallSupport::Restricted => {
                return error(ErrorCode::Refused, "This person's privacy settings don't allow calls.")
            }
            Ok(Some(_)) => return error(ErrorCode::Unsupported, "This conversation has no calls tinyclient can join."),
            Ok(None) => return error(ErrorCode::NotFound, "no such conversation"),
            Err(err) => return internal(err),
        }
        if let Err(err) = self.hub.calls.start(&self.hub, conversation.clone()) {
            return call_error(err);
        }
        let account = conversation.account();
        self.command(&account, Command::CallJoinVideo(conversation.id));
        if self.hub.settings().on(settings::JOIN_MUTED) {
            self.command(&account, Command::CallAudio { muted: true, deafened: false });
        }
        self.status()
    }

    /// A Tiny voice room is joined as before. A direct message the server can ring is a ring,
    /// with no mediad until it is accepted. An id this client has never stored is still joined
    /// as a room, which is how a room call is started.
    fn tiny_call_start(&self, conversation: Key) -> Response {
        let row = match self.hub.store().conversation(&conversation) {
            Ok(row) => row,
            Err(err) => return internal(err),
        };
        if row.as_ref().is_some_and(|row| row.kind == ConversationKind::Group) {
            return self.tiny_group_call(conversation, row);
        }
        let direct = row
            .as_ref()
            .is_some_and(|row| row.kind.is_direct() && row.call == CallSupport::Native);
        if !direct {
            if row.as_ref().is_some_and(|row| row.kind.is_direct()) {
                return error(
                    ErrorCode::Unsupported,
                    "This conversation has no calls tinyclient can join.",
                );
            }
            return match self.tiny_join(conversation.account(), conversation.id) {
                Response::Ok => self.status(),
                refused => refused,
            };
        }
        if self.hub.link(&conversation.account()) != Link::Connected {
            self.hub.calls.show_failed(
                &self.hub,
                conversation,
                protocol::CallFailure::Lost,
                adapters::tiny::live::OFFLINE,
            );
            return self.status();
        }
        let attempt = match self.hub.calls.place(&self.hub, conversation.clone()) {
            Ok(attempt) => attempt,
            Err(err) => return call_error(err),
        };
        let direct_id = conversation.id.clone();
        match self.ask(&conversation.account(), |reply| {
            Command::Tiny(adapters::tiny::live::Ask::Ring { direct_id, attempt: Some(attempt), reply })
        }) {
            Ok(()) => self.status(),
            Err(refused) => {
                self.hub.calls.fail_ring_attempt(
                    &self.hub,
                    &conversation,
                    attempt,
                    protocol::CallFailure::Refused,
                    &response_detail(&refused),
                );
                *refused
            }
        }
    }

    /// A group call the server lists `group_calls` for. A call already up is joined. A quiet
    /// group is started. Either way mediad is up before the socket hears it, and a refusal ends it.
    fn tiny_group_call(&self, conversation: Key, row: Option<protocol::Conversation>) -> Response {
        if !row.as_ref().is_some_and(|row| row.call == CallSupport::Native) {
            return error(ErrorCode::Unsupported, "This conversation has no calls tinyclient can join.");
        }
        if self.hub.link(&conversation.account()) != Link::Connected {
            self.hub.calls.show_failed(&self.hub, conversation, protocol::CallFailure::Lost, adapters::tiny::live::OFFLINE);
            return self.status();
        }
        let occupied = self.hub.occupants(&conversation).is_some_and(|inside| inside.total > 0);
        if let Err(err) = self.hub.calls.start(&self.hub, conversation.clone()) {
            return call_error(err);
        }
        let group_id = conversation.id.clone();
        let account = conversation.account();
        let answer = if occupied {
            self.tiny_ask(&account, |reply| adapters::tiny::live::Ask::GroupJoin { group_id, reply })
        } else {
            self.tiny_ask(&account, |reply| adapters::tiny::live::Ask::GroupStart { group_id, from_direct: None, reply })
        };
        if answer != Response::Ok {
            self.hub.calls.end_if(&self.hub, &conversation);
        }
        answer
    }

    /// Accepts the ring that is showing. A Tiny direct call does not start mediad here: the
    /// server says `call.accepted`, and the offer goes out then. A Tiny group call does start
    /// it, then joins. Every other network starts mediad and joins at once.
    fn call_accept(&self) -> Response {
        let Some(conversation) = self.hub.calls.incoming(&self.hub) else {
            return call_error(CallError::NoCall);
        };
        self.hub.notify(crate::notify::Event::CallFeedback("call_accept"));
        if conversation.network == Network::Tiny {
            let group = self.hub.store().conversation(&conversation).ok().flatten().is_some_and(|row| row.kind == ConversationKind::Group);
            self.hub.calls.clicked(&conversation);
            if group {
                return match self.hub.calls.accept(&self.hub) {
                    Ok(conversation) => {
                        let group_id = conversation.id.clone();
                        let answer = self.tiny_ask(&conversation.account(), |reply| adapters::tiny::live::Ask::GroupJoin { group_id, reply });
                        if answer != Response::Ok {
                            self.hub.calls.end_if(&self.hub, &conversation);
                        }
                        answer
                    }
                    Err(err) => call_error(err),
                };
            }
            self.command(&conversation.account(), Command::CallJoin(conversation.id));
            return self.status();
        }
        match self.hub.calls.accept(&self.hub) {
            Ok(conversation) => {
                self.join(conversation);
                self.status()
            }
            Err(err) => call_error(err),
        }
    }

    /// Has the adapter join, muted when the user joins muted (V4).
    fn join(&self, conversation: Key) {
        let account = conversation.account();
        self.command(&account, Command::CallJoin(conversation.id));
        if self.hub.settings().on(settings::JOIN_MUTED) {
            self.command(&account, Command::CallAudio { muted: true, deafened: false });
        }
    }

    pub fn handle(&self, request: Request) -> Response {
        // `--seed-demo=...,calls`: simulated in-process call engine answers call/media requests.
        if let Some(answer) = crate::demo::sim_call_answer(&self.hub, &request, || self.status()) {
            return answer;
        }
        // A seeded demo's Tiny server has no HTTP behind it: the demo answers for it.
        if let Some(answer) = crate::demo::tiny_answer(&self.hub, &request) {
            return answer;
        }
        match request {
            Request::Ping => Response::Pong,
            Request::Reconnect { account } => {
                if let Some(adapter) = lock(&self.adapters).get(&account) {
                    adapter.retry_now();
                }
                Response::Ok
            }
            Request::Status => self.status(),
            Request::Wait { since } => {
                let (seq, reset, changes) = self.hub.wait(since, WAIT);
                Response::Changes { seq, reset, changes }
            }

            Request::Inbox { network, filter, offset, limit } => {
                let hidden = self.withheld();
                let read = {
                    let store = self.hub.store();
                    let page = store.inbox(network, filter, offset, limit.min(PAGE_LIMIT), &hidden);
                    page.and_then(|(conversations, total)| Ok((conversations, total, store.inbox_counts(network, &hidden)?)))
                };
                match read {
                    Ok((conversations, total, counts)) => Response::Conversations {
                        conversations: self.rows(conversations),
                        total,
                        counts,
                    },
                    Err(err) => internal(err),
                }
            }
            Request::Home { network, account, folder, shelf, offset, limit } => {
                let hidden = self.withheld();
                let read = self.hub.store().home(network, account.as_ref(), folder.as_deref(), shelf, offset, limit.min(PAGE_LIMIT), &hidden);
                if offset == 0 {
                    for linked in self.hub.links() {
                        let mine = linked.account.network == network && account.as_ref().is_none_or(|account| *account == linked.account);
                        if mine && linked.link == Link::Connected {
                            self.command(&linked.account, Command::OpenHome);
                        }
                    }
                }
                match read {
                    Ok((conversations, total, counts)) => Response::Conversations { conversations: self.rows(conversations), total, counts },
                    Err(err) => internal(err),
                }
            }
            Request::Folders { network } => match self.hub.store().folders(Some(network)) {
                Ok(folders) => Response::Folders { folders },
                Err(err) => internal(err),
            },
            Request::FolderSave { account, folder } => {
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                match self.ask(&account, |reply| Command::FolderSave { folder, reply }) {
                    Ok(folder) => Response::Folder { folder },
                    Err(refused) => *refused,
                }
            }
            Request::FolderDelete { account, folder_id } => {
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                match self.ask(&account, |reply| Command::FolderDelete { folder_id, reply }) {
                    Ok(()) => Response::Ok,
                    Err(refused) => *refused,
                }
            }
            Request::FoldersReorder { account, order } => {
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                match self.ask(&account, |reply| Command::FoldersReorder { order, reply }) {
                    Ok(()) => Response::Ok,
                    Err(refused) => *refused,
                }
            }
            Request::SuggestedFolders { account } => {
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                match self.ask(&account, |reply| Command::SuggestedFolders { reply }) {
                    Ok(folders) => Response::SuggestedFolders { folders },
                    Err(refused) => *refused,
                }
            }
            Request::Threads { space, offset, limit } => {
                if !self.shows(&space.account()) {
                    // Same refusal as Tree. An empty Conversations page looks like a real empty list.
                    return hidden_list();
                }
                let read = self.hub.store().threads(&space, offset, limit.min(PAGE_LIMIT));
                if offset == 0 {
                    self.command(&space.account(), Command::OpenThreads(space.id.clone()));
                }
                match read {
                    Ok((conversations, total)) => {
                        Response::Conversations { conversations: self.rows(conversations), total, counts: InboxCounts::default() }
                    }
                    Err(err) => internal(err),
                }
            }
            Request::FollowThread { conversation, on } => {
                if !self.shows(&conversation.account()) {
                    return error(ErrorCode::NotFound, "signed out");
                }
                match self.ask(&conversation.account(), |reply| Command::FollowThread {
                    conversation_id: conversation.id.clone(),
                    on,
                    reply,
                }) {
                    Ok(()) => Response::Ok,
                    Err(refused) => *refused,
                }
            }
            Request::ChannelThreads { conversation, archived, query, cursor } => {
                if !self.shows(&conversation.account()) {
                    return error(ErrorCode::NotFound, "signed out");
                }
                if let Err(refused) = self.online(&conversation.account()) {
                    return *refused;
                }
                match self.ask(&conversation.account(), |reply| Command::ChannelThreads {
                    conversation_id: conversation.id.clone(),
                    archived,
                    query,
                    cursor,
                    reply,
                }) {
                    Ok(mut page) => {
                        for item in &mut page.threads {
                            item.conversation = self.row(item.conversation.clone());
                        }
                        Response::ChannelThreads {
                            conversation,
                            threads: page.threads,
                            cursor: page.cursor,
                            more: page.more,
                        }
                    }
                    Err(refused) => *refused,
                }
            }
            Request::ThreadUpdate {
                conversation,
                name,
                archived,
                locked,
                auto_archive_minutes,
                slowmode_seconds,
            } => {
                if let Some(ref title) = name {
                    if title.trim().is_empty() {
                        return error(ErrorCode::Refused, "Enter a name for the thread.");
                    }
                }
                if let Some(minutes) = auto_archive_minutes {
                    if !matches!(minutes, 60 | 1440 | 4320 | 10080) {
                        return error(ErrorCode::Refused, "Unsupported auto-archive duration.");
                    }
                }
                if let Some(secs) = slowmode_seconds {
                    if secs > 21_600 {
                        return error(ErrorCode::Refused, "Slowmode cannot exceed 6 hours.");
                    }
                }
                self.act(&conversation, |conversation_id, reply| Command::ThreadUpdate {
                    conversation_id,
                    name,
                    archived,
                    locked,
                    auto_archive_minutes,
                    slowmode_seconds,
                    reply,
                })
            }
            Request::DeleteThread { conversation } => {
                self.act(&conversation, |conversation_id, reply| Command::DeleteThread { conversation_id, reply })
            }
            Request::Topics { forum, offset, limit, landing, sort, tag, query } => self.topics(forum, offset, limit, landing, sort, tag, query),
            Request::ForumInfo { forum } => {
                if !self.shows(&forum.account()) {
                    return error(ErrorCode::NotFound, "no such conversation");
                }
                match self.ask(&forum.account(), |reply| Command::ForumInfo {
                    conversation_id: forum.id.clone(),
                    reply,
                }) {
                    Ok(info) => Response::ForumInfo { info },
                    Err(refused) => *refused,
                }
            }
            Request::ForumPost { forum, title, text, tags, with } => {
                let account = forum.account();
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                if !self.shows(&account) {
                    return error(ErrorCode::NotFound, "no such conversation");
                }
                match self.ask(&account, |reply| Command::ForumPost {
                    conversation_id: forum.id.clone(),
                    title,
                    text,
                    tags,
                    with: Box::new(with),
                    reply,
                }) {
                    Ok(thread_id) => {
                        let key = Key::new(&account, &thread_id);
                        match self.hub.store().conversation(&key) {
                            Ok(Some(conversation)) => Response::Conversation { conversation: self.row(conversation) },
                            Ok(None) => error(ErrorCode::Internal, "post created, but not recorded"),
                            Err(err) => internal(err),
                        }
                    }
                    Err(refused) => *refused,
                }
            }
            Request::TopicCreate { forum, title, icon_color, icon_emoji_id } => {
                if let Err(refused) = self.online(&forum.account()) {
                    return *refused;
                }
                match self.ask(&forum.account(), |reply| Command::TopicCreate {
                    conversation_id: forum.id.clone(),
                    title,
                    icon_color,
                    icon_emoji_id,
                    reply,
                }) {
                    Ok(topic_id) => {
                        let key = Key::new(&forum.account(), topic_id);
                        match self.hub.store().conversation(&key) {
                            Ok(Some(row)) => Response::Conversation { conversation: self.row(row) },
                            Ok(None) => error(ErrorCode::NotFound, "topic not found after creation"),
                            Err(err) => internal(err),
                        }
                    }
                    Err(refused) => *refused,
                }
            }
            Request::TopicUpdate { topic, title, icon_emoji_id, closed, hidden, pinned } => {
                self.act(&topic, |conversation_id, reply| Command::TopicUpdate {
                    conversation_id,
                    title,
                    icon_emoji_id,
                    closed,
                    hidden,
                    pinned,
                    reply,
                })
            }
            Request::TopicDelete { topic } => {
                self.act(&topic, |conversation_id, reply| Command::TopicDelete { conversation_id, reply })
            }
            Request::MessageEffects { account } => {
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                match self.ask(&account, |reply| Command::MessageEffects { reply }) {
                    Ok(page) => Response::Catalog { items: page.items, cursor: page.cursor },
                    Err(refused) => *refused,
                }
            }
            Request::CallRate { account, call_id, rating, mut reasons, mut comment, user_initiative } => {
                if !(1..=5).contains(&rating) {
                    return error(ErrorCode::Refused, "Choose a rating between one and five stars.");
                }
                if call_id.trim().is_empty() {
                    return error(ErrorCode::Refused, "Missing call id.");
                }
                reasons.truncate(8);
                for reason in &mut reasons {
                    protocol::clip(reason, 64);
                }
                protocol::clip(&mut comment, 512);
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                match self.ask(&account, |reply| Command::CallRate {
                    call_id,
                    rating,
                    reasons,
                    comment,
                    user_initiative,
                    reply,
                }) {
                    Ok(()) => Response::Ok,
                    Err(refused) => *refused,
                }
            }
            Request::TopicIcons { account } => {
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                match self.ask(&account, |reply| Command::TopicIcons { reply }) {
                    Ok(page) => Response::Catalog { items: page.items, cursor: page.cursor },
                    Err(refused) => *refused,
                }
            }
            Request::InVoice { network } => self.in_voice(network),
            Request::Around { network } => self.around(network),
            Request::Catalog { account, kind, space, query, cursor, refresh } => self.catalog(account, kind, space, query, cursor, refresh),
            Request::SaveGif { account, id, unsave } => {
                match self.ask(&account, |reply| Command::SaveGif { id, unsave, reply }) {
                    Ok(()) => {
                        self.hub.catalogs.forget_where(|(acct, kind, ..)| acct == &account && *kind == CatalogKind::Gifs);
                        Response::Ok
                    }
                    Err(refused) => *refused,
                }
            }
            Request::StickerSet { account, set, install, order } => {
                match self.ask(&account, |reply| Command::StickerSet { set, install, order, reply }) {
                    Ok(()) => {
                        self.hub.catalogs.forget_where(|(acct, kind, ..)| acct == &account && *kind == CatalogKind::Stickers);
                        Response::Ok
                    }
                    Err(refused) => *refused,
                }
            }
            Request::FaveSticker { account, id, unfave } => {
                match self.ask(&account, |reply| Command::FaveSticker { id, unfave, reply }) {
                    Ok(()) => {
                        self.hub.catalogs.forget_where(|(acct, kind, ..)| acct == &account && *kind == CatalogKind::Stickers);
                        Response::Ok
                    }
                    Err(refused) => *refused,
                }
            }
            Request::Favourite { account, kind, id, on } => {
                match self.ask(&account, |reply| Command::Favourite { kind, id, on, reply }) {
                    Ok(()) => {
                        self.hub.catalogs.forget_where(|(acct, cached, ..)| acct == &account && *cached == kind);
                        Response::Ok
                    }
                    Err(refused) => *refused,
                }
            }
            Request::Transcribe { conversation, message_id } => {
                let account = conversation.account();
                match self.ask(&account, |reply| Command::Transcribe {
                    conversation_id: conversation.id,
                    message_id,
                    reply,
                }) {
                    Ok(transcription) => Response::Transcription { transcription },
                    Err(refused) => *refused,
                }
            }
            Request::RateTranscript { conversation, message_id, transcription_id, good } => {
                let account = conversation.account();
                match self.ask(&account, |reply| Command::RateTranscript {
                    conversation_id: conversation.id,
                    message_id,
                    transcription_id,
                    good,
                    reply,
                }) {
                    Ok(()) => Response::Ok,
                    Err(refused) => *refused,
                }
            }
            Request::Stories { account, peer_id } => {
                match self.ask(&account, |reply| Command::Stories { peer_id, reply }) {
                    Ok((rings, stories)) => Response::Stories { rings, stories },
                    Err(refused) => *refused,
                }
            }
            Request::ReadStory { account, peer_id, story_id } => {
                match self.ask(&account, |reply| Command::ReadStory { peer_id, story_id, reply }) {
                    Ok(()) => Response::Ok,
                    Err(refused) => *refused,
                }
            }
            Request::ReactStory { account, peer_id, story_id, emoji } => {
                match self.ask(&account, |reply| Command::ReactStory { peer_id, story_id, emoji, reply }) {
                    Ok(()) => Response::Ok,
                    Err(refused) => *refused,
                }
            }
            Request::ReplyStory { account, peer_id, story_id, client_id, text } => {
                if text.trim().is_empty() {
                    return error(ErrorCode::Refused, "Reply text cannot be empty.");
                }
                match self.ask(&account, |reply| Command::ReplyStory {
                    peer_id,
                    story_id,
                    client_id,
                    text,
                    reply,
                }) {
                    Ok((conversation_id, message)) => Response::StoryReplied {
                        conversation: Key::new(&account, conversation_id),
                        message: Box::new(message),
                    },
                    Err(refused) => *refused,
                }
            }
            Request::SendLocation { conversation, client_id, point, reply_to } => {
                if !point.is_valid() {
                    return error(ErrorCode::Refused, "Location coordinates are out of range.");
                }
                let account = conversation.account();
                match self.ask(&account, |reply| Command::SendLocation {
                    conversation_id: conversation.id,
                    client_id,
                    point,
                    reply_to,
                    reply,
                }) {
                    Ok(_) => Response::Ok,
                    Err(refused) => *refused,
                }
            }
            Request::StartLiveLocation { conversation, client_id, point, period_secs, proximity_alert_radius, reply_to } => {
                if !point.is_valid() {
                    return error(ErrorCode::Refused, "Location coordinates are out of range.");
                }
                if !protocol::valid_live_period(period_secs) {
                    return error(ErrorCode::Refused, "Invalid live location duration.");
                }
                let account = conversation.account();
                match self.ask(&account, |reply| Command::StartLiveLocation {
                    conversation_id: conversation.id,
                    client_id,
                    point,
                    period_secs,
                    proximity_alert_radius,
                    reply_to,
                    reply,
                }) {
                    Ok(share) => Response::LiveLocation { share },
                    Err(refused) => *refused,
                }
            }
            Request::UpdateLiveLocation { conversation, message_id, point, proximity_alert_radius } => {
                if !point.is_valid() {
                    return error(ErrorCode::Refused, "Location coordinates are out of range.");
                }
                let account = conversation.account();
                match self.ask(&account, |reply| Command::UpdateLiveLocation {
                    conversation_id: conversation.id,
                    message_id,
                    point,
                    proximity_alert_radius,
                    reply,
                }) {
                    Ok(share) => Response::LiveLocation { share },
                    Err(refused) => *refused,
                }
            }
            Request::StopLiveLocation { conversation, message_id } => {
                let account = conversation.account();
                match self.ask(&account, |reply| Command::StopLiveLocation {
                    conversation_id: conversation.id,
                    message_id,
                    reply,
                }) {
                    Ok(()) => Response::Ok,
                    Err(refused) => *refused,
                }
            }
            Request::StopAllLiveLocations { account } => {
                if let Some(acct) = account {
                    match self.ask(&acct, |reply| Command::StopAllLiveLocations { reply }) {
                        Ok(()) => Response::Ok,
                        Err(refused) => *refused,
                    }
                } else {
                    let accounts = self.hub.store().accounts().unwrap_or_default();
                    for row in accounts {
                        let _ = self.ask(&row.key, |reply| Command::StopAllLiveLocations { reply });
                    }
                    Response::Ok
                }
            }
            Request::ActiveLiveLocations { account } => {
                if let Some(acct) = account {
                    match self.ask(&acct, |reply| Command::ActiveLiveLocations { reply }) {
                        Ok(shares) => Response::LiveLocations { shares },
                        Err(refused) => *refused,
                    }
                } else {
                    let mut all = Vec::new();
                    let accounts = self.hub.store().accounts().unwrap_or_default();
                    for row in accounts {
                        if let Ok(shares) = self.ask(&row.key, |reply| Command::ActiveLiveLocations { reply }) {
                            all.extend(shares);
                        }
                    }
                    Response::LiveLocations { shares: all }
                }
            }
            Request::Translate { conversation, message_id, to } => {
                let encryption = self
                    .hub
                    .store()
                    .conversation(&conversation)
                    .ok()
                    .flatten()
                    .map(|row| row.encryption)
                    .unwrap_or(Encryption::Unknown);
                if is_e2ee_for_translation(&conversation, encryption) {
                    return error(
                        ErrorCode::Refused,
                        "End-to-end encrypted messages are not sent to a translation service.",
                    );
                }
                let target = if to.trim().is_empty()
                    || to.eq_ignore_ascii_case("auto")
                    || to.eq_ignore_ascii_case("system")
                {
                    // `translate_lang` has no settings row; when someone set it, it still wins.
                    let stored = self.hub.settings().translate_lang();
                    if stored != "auto" { stored } else { self.hub.settings().translate_target() }
                } else {
                    protocol::normalize_language_tag(&to)
                };
                match self.ask(&conversation.account(), |reply| Command::Translate {
                    conversation_id: conversation.id.clone(),
                    message_id: message_id.clone(),
                    to: target,
                    reply,
                }) {
                    Ok(mut translation) => {
                        protocol::clip(&mut translation.text, 40_000);
                        Response::Translated { conversation, message_id, translation }
                    }
                    Err(refused) => *refused,
                }
            }
            Request::ReadSessions => {
                let denied = self.hub.keychain().denied;
                if let Some(chat) = self.this.get().and_then(Weak::upgrade) {
                    if !denied.is_empty() {
                        Chat::read_sessions(&chat, denied, false);
                    }
                }
                self.status()
            }
            Request::Find { network, query, limit } => {
                let query = query.trim();
                if test_panic(query) {
                    let _held = self.hub.store();
                    panic!("a test asked this request to panic");
                }
                // No words lists the most recently active conversations: the Forward, Copy to and
                // share pickers ask this way.
                let found = self.hub.store().find(network, query, limit.min(PAGE_LIMIT));
                match found {
                    Ok(conversations) => {
                        let conversations: Vec<_> = conversations.into_iter().filter(|row| self.shows(&row.key.account())).collect();
                        Response::Conversations {
                            total: conversations.len() as u32,
                            conversations: self.rows(conversations),
                            counts: InboxCounts::default(),
                        }
                    }
                    Err(err) => internal(err),
                }
            }
            Request::SearchMessages { home, conversation, network, space, query, limit } => {
                let query = query.trim();
                let found = match query.is_empty() {
                    true => Ok(Vec::new()),
                    false => self.hub.store().search_scoped(conversation.as_ref(), network, space.as_ref(), home.as_ref(), query, limit.min(PAGE_LIMIT)),
                };
                match found {
                    Ok(hits) => {
                        let hits: Vec<_> = hits.into_iter().filter(|hit| self.shows(&hit.conversation.account())).collect();
                        Response::MessageHits { hits, cursor: None, not_searched: Vec::new(), total: None }
                    }
                    Err(err) => internal(err),
                }
            }
            Request::SearchNetwork { conversation, space, account, network, query, filters, cursor, home } => {
                let query = query.trim().to_owned();
                if query.is_empty() && filters.is_empty() {
                    Response::MessageHits { hits: Vec::new(), cursor: None, not_searched: Vec::new(), total: Some(0) }
                } else if conversation.is_some() || space.is_some() {
                    let (target_account, scope) = match (&conversation, &space) {
                        (Some(key), _) => (key.account(), SearchScope::Conversation(key.id.clone())),
                        (None, Some(key)) => (key.account(), SearchScope::Space(key.id.clone())),
                        (None, None) => unreachable!(),
                    };
                    if !self.shows(&target_account) {
                        return Response::MessageHits { hits: Vec::new(), cursor: None, not_searched: Vec::new(), total: Some(0) };
                    }
                    match self.ask(&target_account, |reply| Command::Search {
                        query,
                        scope,
                        filters,
                        cursor,
                        at: std::time::Instant::now(),
                        reply,
                    }) {
                        Ok(page) => Response::MessageHits {
                            hits: page.hits,
                            cursor: page.cursor,
                            not_searched: Vec::new(),
                            total: page.total,
                        },
                        Err(refused) => *refused,
                    }
                } else if home {
                    // One Discord account's direct messages. Not a fan-out across its servers.
                    let Some(target) = account.filter(|key| key.network == Network::Discord && self.shows(key)) else {
                        return Response::MessageHits { hits: Vec::new(), cursor: None, not_searched: Vec::new(), total: None };
                    };
                    match self.ask(&target, |reply| Command::Search {
                        query,
                        scope: SearchScope::Home,
                        filters,
                        cursor,
                        at: std::time::Instant::now(),
                        reply,
                    }) {
                        Ok(page) => Response::MessageHits { hits: page.hits, cursor: page.cursor, not_searched: Vec::new(), total: page.total },
                        Err(refused) => *refused,
                    }
                } else {
                    // Everywhere, or scoped to one account or one network: fan out once to each
                    // connected account whose adapter supports account-wide search, merge by time,
                    // and honestly list connected networks that were not asked.
                    const PAGE: usize = 25;
                    let (offset, window) = decode_everywhere(cursor.as_deref());
                    let accounts: Vec<AccountKey> = match self.hub.store().accounts() {
                        Ok(rows) => rows
                            .into_iter()
                            .map(|row| row.key)
                            .filter(|k| self.shows(k))
                            .filter(|k| account.as_ref().is_none_or(|a| a == k))
                            .filter(|k| network.is_none_or(|n| n == k.network))
                            .collect(),
                        Err(err) => return internal(err),
                    };
                    // Single-account scope (e.g. Discord all-DMs): preserve the adapter's cursor and total.
                    if accounts.len() == 1 {
                        let acct = &accounts[0];
                        let can = self.hub.capabilities(acct);
                        if self.hub.link(acct) == Link::Connected && can.search_global {
                            return match self.ask(acct, |reply| Command::Search {
                                query,
                                scope: SearchScope::Account,
                                filters,
                                cursor,
                                at: std::time::Instant::now(),
                                reply,
                            }) {
                                Ok(page) => Response::MessageHits {
                                    hits: page.hits,
                                    cursor: page.cursor,
                                    not_searched: Vec::new(),
                                    total: page.total,
                                },
                                Err(refused) => *refused,
                            };
                        }
                        return Response::MessageHits {
                            hits: Vec::new(),
                            cursor: None,
                            not_searched: vec![acct.network],
                            total: None,
                        };
                    }
                    let mut merged: Vec<protocol::MessageHit> = Vec::new();
                    let mut not_searched: Vec<Network> = Vec::new();
                    let mut asked_networks: Vec<Network> = Vec::new();
                    // Cursors sent on this ask. A later local slice repeats them instead of
                    // dropping the rest of the page Slack already returned.
                    let mut sent: Vec<(AccountKey, Option<String>)> = Vec::new();
                    let mut next_remote: Vec<(AccountKey, Option<String>)> = Vec::new();
                    for acct in &accounts {
                        let can = self.hub.capabilities(acct);
                        let connected = self.hub.link(acct) == Link::Connected && can.search_global;
                        let planned = match &window {
                            None => Some(None),
                            Some(list) => list.iter().find(|(key, _)| key == acct).map(|(_, cursor)| cursor.clone()),
                        };
                        if connected {
                            if let Some(cur) = planned {
                                if let Ok(page) = self.ask(acct, |reply| Command::Search {
                                    query: query.clone(),
                                    scope: SearchScope::Account,
                                    filters: filters.clone(),
                                    cursor: cur.clone(),
                                    at: std::time::Instant::now(),
                                    reply,
                                }) {
                                    if !asked_networks.contains(&acct.network) {
                                        asked_networks.push(acct.network);
                                    }
                                    sent.push((acct.clone(), cur));
                                    if page.cursor.is_some() {
                                        next_remote.push((acct.clone(), page.cursor));
                                    }
                                    merged.extend(page.hits);
                                    continue;
                                }
                            } else {
                                // This account already finished. It stays searched, and is not asked again.
                                if !asked_networks.contains(&acct.network) {
                                    asked_networks.push(acct.network);
                                }
                                continue;
                            }
                        }
                        if !not_searched.contains(&acct.network) {
                            not_searched.push(acct.network);
                        }
                    }
                    not_searched.retain(|n| !asked_networks.contains(n));
                    merged.sort_by(|a, b| b.sent.cmp(&a.sent).then_with(|| b.message_id.cmp(&a.message_id)));
                    let mut seen = std::collections::HashSet::new();
                    merged.retain(|hit| seen.insert((hit.conversation.clone(), hit.message_id.clone())));
                    let total = Some(merged.len() as u32);
                    let shown = merged.len().saturating_sub(offset).min(PAGE);
                    let more_in_window = offset + shown < merged.len();
                    let next_cursor = if shown > 0 && more_in_window {
                        encode_everywhere(offset + shown, &sent)
                    } else if shown > 0 && !next_remote.is_empty() {
                        encode_everywhere(0, &next_remote)
                    } else {
                        None
                    };
                    let page: Vec<protocol::MessageHit> = merged.into_iter().skip(offset).take(PAGE).collect();
                    Response::MessageHits { hits: page, cursor: next_cursor, not_searched, total }
                }
            }
            Request::JumpToDate { conversation, date } => {
                if let Err(refused) = self.online(&conversation.account()) {
                    return *refused;
                }
                match self.ask(&conversation.account(), |reply| Command::JumpToDate {
                    conversation_id: conversation.id.clone(),
                    date,
                    reply,
                }) {
                    Ok(message_id) => Response::Resolved {
                        conversation: Some(conversation),
                        message_id,
                        title: String::new(),
                    },
                    Err(refused) => *refused,
                }
            }
            Request::SearchCalendar { conversation, kind, offset_date } => {
                if let Err(refused) = self.online(&conversation.account()) {
                    return *refused;
                }
                match self.ask(&conversation.account(), |reply| Command::SearchCalendar {
                    conversation_id: conversation.id.clone(),
                    kind,
                    offset_date,
                    reply,
                }) {
                    Ok(days) => Response::SearchCalendar { days },
                    Err(refused) => *refused,
                }
            }
            Request::SetDraft { conversation, text } => {
                let answer = match self.hub.store().set_draft(&conversation, &text) {
                    Ok(true) => Ok(()),
                    Ok(false) => Err(error(ErrorCode::NotFound, "no such conversation")),
                    Err(err) => Err(internal(err)),
                };
                // The account hears of the settled draft beside the store, so what the
                // networks that keep one are told of it.
                if answer.is_ok() && self.hub.link(&conversation.account()) == Link::Connected {
                    self.command(&conversation.account(), Command::Draft { conversation_id: conversation.id.clone(), text });
                }
                match answer {
                    Ok(()) => Response::Ok,
                    Err(response) => response,
                }
            }
            Request::Spaces { network } => match self.hub.store().spaces(network) {
                Ok(spaces) => {
                    let spaces = spaces.into_iter().filter(|space| self.shows(&space.key.account())).collect();
                    Response::Spaces { spaces }
                }
                Err(err) => internal(err),
            },
            Request::Tree { space, offset, limit, peek } => {
                if !self.shows(&space.account()) {
                    return error(ErrorCode::NotFound, "signed out");
                }
                let tree = self.hub.store().tree(&space, offset, limit.min(TREE_LIMIT));
                match tree {
                    Ok(Some(tree)) => {
                        if offset == 0 && !peek {
                            self.command(&space.account(), Command::OpenSpace(space.id.clone()));
                        }
                        Response::Tree {
                            space,
                            groups: tree.groups,
                            conversations: self.rows(tree.conversations),
                            total: tree.total,
                        }
                    }
                    Ok(None) => error(ErrorCode::NotFound, "no such space"),
                    Err(err) => internal(err),
                }
            }
            Request::Conversation { conversation } => {
                if !self.shows(&conversation.account()) {
                    return error(ErrorCode::NotFound, "signed out");
                }
                match self.hub.store().conversation(&conversation) {
                    Ok(Some(conversation)) => Response::Conversation { conversation: self.row(conversation) },
                    Ok(None) => error(ErrorCode::NotFound, "no such conversation"),
                    Err(err) => internal(err),
                }
            }
            Request::Collapse { space, group, collapsed } => {
                match self.hub.store().set_collapsed(&space, &group, collapsed) {
                    Ok(true) => {
                        if space.network == Network::Discord && self.hub.link(&space.account()) == Link::Connected {
                            self.command(
                                &space.account(),
                                Command::Collapse {
                                    space_id: space.id,
                                    group_id: group,
                                    collapsed,
                                },
                            );
                        }
                        Response::Ok
                    }
                    Ok(false) => error(ErrorCode::NotFound, "no such group"),
                    Err(err) => internal(err),
                }
            }
            Request::Star { conversation, starred } => {
                // On Slack the star is Slack's. Other networks keep the local flag and are not asked.
                if conversation.network == Network::Slack {
                    if let Err(refused) = self.online(&conversation.account()) {
                        return *refused;
                    }
                    let conversation_id = conversation.id.clone();
                    return match self.ask(&conversation.account(), |reply| Command::Star { conversation_id, starred, reply }) {
                        Ok(()) => Response::Ok,
                        Err(refused) => *refused,
                    };
                }
                match self.hub.store().set_starred(&conversation, starred) {
                    Ok(changed) => {
                        if changed {
                            self.hub.changed(Change::Conversation { conversation });
                        }
                        Response::Ok
                    }
                    Err(err) => internal(err),
                }
            }
            Request::File { conversation, pinned, archived, folder_add, folder_remove } => {
                if pinned.is_none() && archived.is_none() && folder_add.is_none() && folder_remove.is_none() {
                    return Response::Ok;
                }
                self.act(&conversation, |conversation_id, reply| Command::File {
                    conversation_id,
                    pinned,
                    archived,
                    folder_add,
                    folder_remove,
                    reply,
                })
            }
            Request::ReorderPinned { account, folder, conversations } => {
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                let conversation_ids: Vec<String> = conversations
                    .into_iter()
                    .filter(|key| key.account() == account)
                    .take(protocol::FOLDER_MEMBERS)
                    .map(|key| key.id)
                    .collect();
                match self.ask(&account, |reply| Command::ReorderPinned { folder, conversation_ids, reply }) {
                    Ok(()) => Response::Ok,
                    Err(refused) => *refused,
                }
            }
            Request::Remind { conversation, message_id, remind_at } => {
                let account = conversation.account();
                if !self.shows(&account) {
                    return error(ErrorCode::NotFound, "signed out");
                }
                if remind_at.is_some_and(|due| due <= now()) {
                    return error(ErrorCode::Refused, "That time has passed.");
                }
                if self.online(&account).is_ok() {
                    if let Err(refused) = self.ask(&account, |reply| Command::Remind {
                        conversation_id: conversation.id.clone(),
                        message_id: message_id.clone(),
                        remind_at,
                        reply,
                    }) {
                        if !matches!(*refused, Response::Error { code: ErrorCode::Unsupported, .. }) {
                            return *refused;
                        }
                    }
                }
                match self.hub.store().remind(&conversation, &message_id, remind_at) {
                    Ok(crate::store::RemindOutcome::Set | crate::store::RemindOutcome::Cleared) => {
                        // The notification thread's next wait is due at a different time now.
                        self.hub.notify(crate::notify::Event::Remind);
                        Response::Ok
                    }
                    Ok(crate::store::RemindOutcome::Missing) => error(ErrorCode::NotFound, "no such message"),
                    Ok(crate::store::RemindOutcome::Full) => {
                        error(ErrorCode::Refused, format!("You have {} reminders already. Cancel one first.", crate::store::REMINDER_CAP))
                    }
                    Err(err) => internal(err),
                }
            }
            Request::Reminders { conversation } => {
                if !self.shows(&conversation.account()) {
                    return error(ErrorCode::NotFound, "signed out");
                }
                match self.hub.store().reminders(&conversation) {
                    Ok(reminders) => Response::Reminders { conversation, reminders },
                    Err(err) => internal(err),
                }
            }
            Request::ScheduledMessages { conversation } => {
                if let Err(refused) = self.online(&conversation.account()) {
                    return *refused;
                }
                match self.ask(&conversation.account(), |reply| Command::ScheduledList {
                    conversation_id: conversation.id.clone(),
                    reply,
                }) {
                    Ok(messages) => Response::ScheduledMessages { messages },
                    Err(refused) => *refused,
                }
            }
            Request::CancelScheduled { conversation, scheduled_id } => {
                if let Err(refused) = self.online(&conversation.account()) {
                    return *refused;
                }
                match self.ask(&conversation.account(), |reply| Command::CancelScheduled {
                    conversation_id: conversation.id.clone(),
                    scheduled_id,
                    reply,
                }) {
                    Ok(()) => Response::Ok,
                    Err(refused) => *refused,
                }
            }
            Request::SendScheduledNow { conversation, scheduled_id } => {
                if let Err(refused) = self.online(&conversation.account()) {
                    return *refused;
                }
                match self.ask(&conversation.account(), |reply| Command::SendScheduledNow {
                    conversation_id: conversation.id.clone(),
                    scheduled_id,
                    reply,
                }) {
                    Ok(()) => Response::Ok,
                    Err(refused) => *refused,
                }
            }
            Request::RescheduleMessage { conversation, scheduled_id, text, post_at } => {
                if let Err(refused) = self.online(&conversation.account()) {
                    return *refused;
                }
                match self.ask(&conversation.account(), |reply| Command::Reschedule {
                    conversation_id: conversation.id.clone(),
                    scheduled_id,
                    text,
                    post_at,
                    reply,
                }) {
                    Ok(message) => Response::ScheduledMessage { message },
                    Err(refused) => *refused,
                }
            }

            Request::People { network, relation, query, offset, limit } => {
                self.people(network, relation, query, offset, limit)
            }
            Request::Members { conversation, offset, limit } => {
                let conversation_id = conversation.id.clone();
                let limit = limit.min(100);
                let asked = self.ask(&conversation.account(), |reply| Command::Members {
                    conversation_id,
                    offset,
                    limit,
                    reply,
                });
                match asked {
                    Ok(found) => Response::Members {
                        pending: found.pending,
                        conversation,
                        sections: found.sections,
                        offset,
                        members: found.members,
                    },
                    Err(refused) => *refused,
                }
            }
            Request::MembersAdd { conversation, people, share_history } => {
                if people.is_empty() {
                    return error(ErrorCode::Refused, "Pick at least one person to add.");
                }
                let res = self.act(&conversation, |conversation_id, reply| Command::MembersAdd { conversation_id, people, share_history, reply });
                if res == Response::Ok {
                    self.hub.infos.forget(&conversation);
                }
                res
            }
            Request::MembersRemove { conversation, person } => {
                if person.trim().is_empty() {
                    return error(ErrorCode::Refused, "No person named to remove.");
                }
                let res = self.act(&conversation, |conversation_id, reply| Command::MembersRemove { conversation_id, person, reply });
                if res == Response::Ok {
                    self.hub.infos.forget(&conversation);
                }
                res
            }
            Request::ConversationUpdate { conversation, title, topic, description } => {
                if title.is_none() && topic.is_none() && description.is_none() {
                    return Response::Ok;
                }
                // A Tiny group's name may be cleared: it is then called by its people again.
                let clears = conversation.network == Network::Tiny
                    && matches!(self.hub.store().conversation(&conversation), Ok(Some(row)) if row.kind == ConversationKind::Group);
                if title.as_deref().is_some_and(|t| t.trim().is_empty()) && !clears {
                    return error(ErrorCode::Refused, "A conversation name cannot be empty.");
                }
                let res = self.act(&conversation, |conversation_id, reply| Command::ConversationUpdate {
                    conversation_id,
                    title,
                    topic,
                    description,
                    reply,
                });
                if res == Response::Ok {
                    self.hub.infos.forget(&conversation);
                }
                res
            }
            Request::ConversationPicture { conversation, path } => {
                let res = self.act(&conversation, |conversation_id, reply| Command::ConversationPicture { conversation_id, path, reply });
                if res == Response::Ok {
                    self.hub.infos.forget(&conversation);
                }
                res
            }
            Request::ModerateMember { conversation, person, action } => {
                if person.trim().is_empty() {
                    return error(ErrorCode::Refused, "No person named to moderate.");
                }
                let res = self.act(&conversation, |conversation_id, reply| Command::ModerateMember {
                    conversation_id,
                    person,
                    action,
                    reply,
                });
                if res == Response::Ok {
                    self.hub.infos.forget(&conversation);
                }
                res
            }
            Request::SetAdmin { conversation, person, rights } => {
                if person.trim().is_empty() {
                    return error(ErrorCode::Refused, "No person named to update.");
                }
                let res = self.act(&conversation, |conversation_id, reply| Command::SetAdmin {
                    conversation_id,
                    person,
                    rights,
                    reply,
                });
                if res == Response::Ok {
                    self.hub.infos.forget(&conversation);
                }
                res
            }
            Request::TransferOwnership { conversation, person, password } => {
                if person.trim().is_empty() {
                    return error(ErrorCode::Refused, "No new owner named.");
                }
                if password.is_empty() {
                    return error(ErrorCode::Refused, "Your two-step verification password is required to transfer ownership.");
                }
                let res = self.act(&conversation, |conversation_id, reply| Command::TransferOwnership {
                    conversation_id,
                    person,
                    password,
                    reply,
                });
                if res == Response::Ok {
                    self.hub.infos.forget(&conversation);
                }
                res
            }
            Request::UpdateChatSettings { conversation, settings } => {
                let res = self.act(&conversation, |conversation_id, reply| Command::UpdateChatSettings {
                    conversation_id,
                    settings,
                    reply,
                });
                if res == Response::Ok {
                    self.hub.infos.forget(&conversation);
                    self.hub.send_rules.forget(&conversation);
                }
                res
            }
            Request::AdminLog { conversation, limit } => {
                let account = conversation.account();
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                let limit = if limit == 0 { 50 } else { limit.min(100) };
                match self.ask(&account, |reply| Command::AdminLog {
                    conversation_id: conversation.id.clone(),
                    limit,
                    reply,
                }) {
                    Ok(entries) => Response::AdminLog { conversation, entries },
                    Err(refused) => *refused,
                }
            }
            Request::SendAsOptions { conversation } => {
                let account = conversation.account();
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                match self.ask(&account, |reply| Command::SendAsOptions {
                    conversation_id: conversation.id.clone(),
                    reply,
                }) {
                    Ok((peers, default)) => Response::SendAsOptions { conversation, peers, default },
                    Err(refused) if matches!(&*refused, Response::Error { code: ErrorCode::Unsupported, .. }) => {
                        Response::SendAsOptions { conversation, peers: Vec::new(), default: None }
                    }
                    Err(refused) => *refused,
                }
            }
            Request::SetDefaultSendAs { conversation, peer } => {
                if peer.trim().is_empty() {
                    return error(ErrorCode::Refused, "Choose who to send as.");
                }
                self.act(&conversation, |conversation_id, reply| Command::SetDefaultSendAs {
                    conversation_id,
                    peer,
                    reply,
                })
            }
            request @ (Request::StartDirect { .. } | Request::StartDirectCall { .. }) => {
                let (person, call) = match request {
                    Request::StartDirect { person } => (person, false),
                    Request::StartDirectCall { person } => (person, true),
                    _ => unreachable!(),
                };
                let person_id = person.id.clone();
                let started = self.ask(&person.account(), |reply| {
                    if call && person.network == Network::Tiny {
                        Command::StartDirectCall { person_id, reply }
                    } else {
                        Command::StartDirect { person_id, reply }
                    }
                });
                let id = match started {
                    Ok(id) => id,
                    Err(refused) => return *refused,
                };
                match self.hub.store().conversation(&Key::new(&person.account(), id)) {
                    Ok(Some(conversation)) => Response::Conversation { conversation: self.row(conversation) },
                    Ok(None) => error(ErrorCode::Internal, "started, but not recorded"),
                    Err(err) => internal(err),
                }
            }
            Request::StartGroup { account, people, title } => {
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                let cap = self.hub.capabilities(&account).groups;
                if cap == 0 {
                    return error(ErrorCode::Unsupported, "Creating group chats is not supported on this account.");
                }
                let mut ids: Vec<String> = Vec::new();
                for p in people {
                    if p.account() != account {
                        return error(ErrorCode::Refused, "Everyone in a group must be on the same account.");
                    }
                    if !ids.contains(&p.id) {
                        ids.push(p.id);
                    }
                }
                if ids.is_empty() {
                    return error(ErrorCode::Refused, "Pick at least one person for the group.");
                }
                if ids.len() > cap as usize {
                    return error(ErrorCode::Refused, format!("This account allows at most {cap} people in a group."));
                }
                let title = title.map(|mut t| {
                    protocol::clip(&mut t, 100);
                    t.trim().to_owned()
                }).filter(|t| !t.is_empty());
                let id = match self.ask(&account, |reply| Command::StartGroup { people: ids, title, reply }) {
                    Ok(id) => id,
                    Err(refused) => return *refused,
                };
                match self.hub.store().conversation(&Key::new(&account, id)) {
                    Ok(Some(conversation)) => Response::Conversation { conversation: self.row(conversation) },
                    Ok(None) => error(ErrorCode::Internal, "group created, but not recorded"),
                    Err(err) => internal(err),
                }
            }
            Request::CreateChannel { space, name, kind, private, group, description, username } => {
                let account = space.account();
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                let mut name = name.trim().to_owned();
                protocol::clip(&mut name, 100);
                if name.is_empty() {
                    return error(ErrorCode::Refused, "Channel name cannot be empty.");
                }
                let description = description.map(|mut d| {
                    protocol::clip(&mut d, 255);
                    d.trim().to_owned()
                }).filter(|d| !d.is_empty());
                let username = username.map(|u| u.trim().to_owned()).filter(|u| !u.is_empty());
                let space_id = space.id.clone();
                let id = match self.ask(&account, |reply| Command::CreateChannel {
                    space_id,
                    name,
                    kind,
                    private,
                    group,
                    description,
                    username,
                    reply,
                }) {
                    Ok(id) => id,
                    Err(refused) => return *refused,
                };
                match self.hub.store().conversation(&Key::new(&account, id)) {
                    Ok(Some(conversation)) => Response::Conversation { conversation: self.row(conversation) },
                    Ok(None) => error(ErrorCode::Internal, "channel created, but not recorded"),
                    Err(err) => internal(err),
                }
            }
            Request::CreateCategory { space, name } => {
                let account = space.account();
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                let mut name = name.trim().to_owned();
                protocol::clip(&mut name, 100);
                if name.is_empty() {
                    return error(ErrorCode::Refused, "Category name cannot be empty.");
                }
                let space_id = space.id.clone();
                match self.ask(&account, |reply| Command::CreateCategory { space_id, name, reply }) {
                    Ok(group) => Response::Group { group },
                    Err(refused) => *refused,
                }
            }
            Request::EditChannel {
                conversation,
                name,
                topic,
                rate_limit_per_user,
                nsfw,
                user_limit,
                parent_id,
            } => {
                let account = conversation.account();
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                let name = match name {
                    Some(raw) => {
                        let mut trimmed = raw.trim().to_owned();
                        protocol::clip(&mut trimmed, 100);
                        if trimmed.is_empty() {
                            return error(ErrorCode::Refused, "Channel name cannot be empty.");
                        }
                        Some(trimmed)
                    }
                    None => None,
                };
                let topic = topic.map(|mut t| {
                    protocol::clip(&mut t, 1024);
                    t
                });
                let conversation_id = conversation.id.clone();
                match self.ask(&account, |reply| Command::EditChannel {
                    conversation_id,
                    name,
                    topic,
                    rate_limit_per_user,
                    nsfw,
                    user_limit,
                    parent_id,
                    reply,
                }) {
                    Ok(()) => {
                        self.hub.infos.forget(&conversation);
                        Response::Ok
                    }
                    Err(refused) => *refused,
                }
            }
            Request::MoveChannels { space, order } => {
                let account = space.account();
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                if order.is_empty() {
                    return Response::Ok;
                }
                let space_id = space.id.clone();
                match self.ask(&account, |reply| Command::MoveChannels { space_id, order, reply }) {
                    Ok(()) => Response::Ok,
                    Err(refused) => *refused,
                }
            }
            Request::DeleteChannel { conversation } => {
                let account = conversation.account();
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                let conversation_id = conversation.id.clone();
                match self.ask(&account, |reply| Command::DeleteChannel { conversation_id, reply }) {
                    Ok(()) => {
                        self.hub.infos.forget(&conversation);
                        Response::Ok
                    }
                    Err(refused) => *refused,
                }
            }
            Request::ChannelPermissions { conversation } => {
                let account = conversation.account();
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                let conversation_id = conversation.id.clone();
                match self.ask(&account, |reply| Command::ChannelPermissions { conversation_id, reply }) {
                    Ok(info) => Response::ChannelPermissions { info: Box::new(info) },
                    Err(refused) => *refused,
                }
            }
            Request::SetOverwrite { conversation, target_id, target_kind, allow, deny } => {
                let account = conversation.account();
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                let conversation_id = conversation.id.clone();
                match self.ask(&account, |reply| Command::SetOverwrite {
                    conversation_id,
                    target_id,
                    target_kind,
                    allow,
                    deny,
                    reply,
                }) {
                    Ok(()) => Response::Ok,
                    Err(refused) => *refused,
                }
            }
            Request::DeleteOverwrite { conversation, target_id } => {
                let account = conversation.account();
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                let conversation_id = conversation.id.clone();
                match self.ask(&account, |reply| Command::DeleteOverwrite { conversation_id, target_id, reply }) {
                    Ok(()) => Response::Ok,
                    Err(refused) => *refused,
                }
            }
            Request::SyncChannelPermissions { conversation } => {
                let account = conversation.account();
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                let conversation_id = conversation.id.clone();
                match self.ask(&account, |reply| Command::SyncChannelPermissions { conversation_id, reply }) {
                    Ok(()) => Response::Ok,
                    Err(refused) => *refused,
                }
            }
            Request::AuditLog { space, person, action, before, limit } => {
                let account = space.account();
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                let space_id = space.id.clone();
                match self.ask(&account, |reply| Command::AuditLog {
                    space_id,
                    person,
                    action,
                    before,
                    limit,
                    reply,
                }) {
                    Ok(page) => Response::AuditLog { entries: page.entries, more: page.more },
                    Err(refused) => *refused,
                }
            }
            Request::AutomodRules { space } => {
                let account = space.account();
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                let space_id = space.id.clone();
                match self.ask(&account, |reply| Command::AutomodRules { space_id, reply }) {
                    Ok(page) => Response::AutomodRules { rules: page.rules, safety: page.safety },
                    Err(refused) => *refused,
                }
            }
            Request::SaveAutomodRule { space, rule } => {
                let account = space.account();
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                let space_id = space.id.clone();
                match self.ask(&account, |reply| Command::SaveAutomodRule { space_id, rule, reply }) {
                    Ok(rule) => Response::AutomodRule { rule },
                    Err(refused) => *refused,
                }
            }
            Request::DeleteAutomodRule { space, id } => {
                let account = space.account();
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                let space_id = space.id.clone();
                match self.ask(&account, |reply| Command::DeleteAutomodRule { space_id, rule_id: id, reply }) {
                    Ok(()) => Response::Ok,
                    Err(refused) => *refused,
                }
            }
            Request::SaveSpaceSafety { space, safety } => {
                let account = space.account();
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                let space_id = space.id.clone();
                match self.ask(&account, |reply| Command::SaveSpaceSafety { space_id, safety, reply }) {
                    Ok(()) => Response::Ok,
                    Err(refused) => *refused,
                }
            }
            Request::CreateGroup { account, members, name } => {
                let started = self.ask(&account, |reply| Command::CreateGroup {
                    members,
                    name,
                    reply,
                });
                let id = match started {
                    Ok(id) => id,
                    Err(refused) => return *refused,
                };
                match self.hub.store().conversation(&Key::new(&account, id)) {
                    Ok(Some(conversation)) => Response::Conversation { conversation: self.row(conversation) },
                    Ok(None) => error(ErrorCode::Internal, "group created, but not recorded"),
                    Err(err) => internal(err),
                }
            }
            Request::GroupTransport { account, members } => {
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                match self.ask(&account, |reply| Command::GroupTransport { members, reply }) {
                    Ok(transport) => Response::GroupTransport { transport },
                    Err(refused) => *refused,
                }
            }
            Request::StartThread {
                conversation,
                message,
                name,
                private,
                auto_archive_minutes,
                first_message,
            } => self.start_thread(conversation, message, name, private, auto_archive_minutes, first_message),
            Request::Profile { person, space } => self.profile(person, space),
            Request::ConversationInfo { conversation } => self.conversation_info(conversation),
            Request::SpaceInfo { space } => self.space_info(space),
            Request::SetSpaceOptions {
                space,
                notify,
                suppress_everyone,
                suppress_roles,
                highlights,
                events,
                mobile_push,
                reset_channel,
            } => self.set_space_options(space, notify, suppress_everyone, suppress_roles, highlights, events, mobile_push, reset_channel),
            Request::SetMute { conversation, notify, until } => {
                self.act(&conversation, |conversation_id, reply| Command::SetMute { conversation_id, notify, until, reply })
            }
            Request::SetSpaceNotify { space, notify, until, category } => {
                let account = space.account();
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                let space_id = space.id.clone();
                match self.ask(&account, |reply| Command::SetSpaceNotify { space_id, notify, until, category, reply }) {
                    Ok(()) => {
                        self.hub.space_infos.forget(&space);
                        Response::Ok
                    }
                    Err(refused) => *refused,
                }
            }
            Request::FollowChannel { conversation, on } => {
                self.act(&conversation, |conversation_id, reply| Command::FollowChannel { conversation_id, on, reply })
            }
            Request::SetSpaceView { space, show_all, hide_muted } => {
                let account = space.account();
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                let space_id = space.id.clone();
                match self.ask(&account, |reply| Command::SetSpaceView { space_id, show_all, hide_muted, reply }) {
                    Ok(()) => Response::Ok,
                    Err(refused) => *refused,
                }
            }
            Request::SetDisappearing { conversation, seconds } => {
                let res = self.act(&conversation, |conversation_id, reply| Command::SetDisappearing { conversation_id, seconds, reply });
                if res == Response::Ok {
                    self.hub.infos.forget(&conversation);
                }
                res
            }
            Request::GetDefaultDisappearing { account } => {
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                match self.ask(&account, |reply| Command::GetDefaultDisappearing { reply }) {
                    Ok(seconds) => Response::DefaultDisappearing { seconds },
                    Err(refused) => *refused,
                }
            }
            Request::SetDefaultDisappearing { account, seconds } => {
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                match self.ask(&account, |reply| Command::SetDefaultDisappearing { seconds, reply }) {
                    Ok(()) => Response::Ok,
                    Err(refused) => *refused,
                }
            }
            Request::Leave { conversation, silent } => {
                self.act(&conversation, |conversation_id, reply| Command::Leave { conversation_id, silent, reply })
            }
            Request::TransferOwner { conversation, person } => {
                if person.trim().is_empty() {
                    return error(ErrorCode::Refused, "Choose a member to transfer ownership to.");
                }
                let res = self.act(&conversation, |conversation_id, reply| Command::TransferOwner {
                    conversation_id,
                    person,
                    reply,
                });
                if res == Response::Ok {
                    self.hub.infos.forget(&conversation);
                }
                res
            }
            Request::LeaveSpace { space } => self.leave_space(space),
            Request::SpaceIntegrations { space } => {
                let account = space.account();
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                match self.ask(&account, |reply| Command::SpaceIntegrations { space_id: space.id.clone(), reply }) {
                    Ok(integrations) => Response::SpaceIntegrations { space, integrations: Box::new(integrations) },
                    Err(refused) => *refused,
                }
            }
            Request::CreateWebhook { conversation, name } => {
                let account = conversation.account();
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                match self.ask(&account, |reply| Command::CreateWebhook {
                    conversation_id: conversation.id.clone(),
                    name,
                    reply,
                }) {
                    Ok(webhook) => Response::SpaceWebhook { webhook: Box::new(webhook) },
                    Err(refused) => *refused,
                }
            }
            Request::EditWebhook { space, webhook_id, name, channel_id } => {
                let account = space.account();
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                match self.ask(&account, |reply| Command::EditWebhook {
                    space_id: space.id.clone(),
                    webhook_id,
                    name,
                    channel_id,
                    reply,
                }) {
                    Ok(webhook) => Response::SpaceWebhook { webhook: Box::new(webhook) },
                    Err(refused) => *refused,
                }
            }
            Request::DeleteWebhook { space, webhook_id } => {
                let account = space.account();
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                match self.ask(&account, |reply| Command::DeleteWebhook {
                    space_id: space.id.clone(),
                    webhook_id,
                    reply,
                }) {
                    Ok(()) => Response::Ok,
                    Err(refused) => *refused,
                }
            }
            Request::RemoveIntegration { space, integration_id } => {
                let account = space.account();
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                match self.ask(&account, |reply| Command::RemoveIntegration {
                    space_id: space.id.clone(),
                    integration_id,
                    reply,
                }) {
                    Ok(()) => Response::Ok,
                    Err(refused) => *refused,
                }
            }
            Request::SpaceExpressions { space } => {
                let account = space.account();
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                match self.ask(&account, |reply| Command::SpaceExpressions { space_id: space.id.clone(), reply }) {
                    Ok(expressions) => Response::SpaceExpressions { space, expressions: Box::new(expressions) },
                    Err(refused) => *refused,
                }
            }
            Request::CreateEmoji { space, name, path } => {
                let account = space.account();
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                match self.ask(&account, |reply| Command::CreateEmoji { space_id: space.id.clone(), name, path, reply }) {
                    Ok(emoji) => Response::SpaceEmoji { emoji: Box::new(emoji) },
                    Err(refused) => *refused,
                }
            }
            Request::EditEmoji { space, emoji_id, name, roles } => {
                let account = space.account();
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                match self.ask(&account, |reply| Command::EditEmoji {
                    space_id: space.id.clone(),
                    emoji_id,
                    name,
                    roles,
                    reply,
                }) {
                    Ok(emoji) => Response::SpaceEmoji { emoji: Box::new(emoji) },
                    Err(refused) => *refused,
                }
            }
            Request::DeleteEmoji { space, emoji_id } => {
                let account = space.account();
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                match self.ask(&account, |reply| Command::DeleteEmoji {
                    space_id: space.id.clone(),
                    emoji_id,
                    reply,
                }) {
                    Ok(()) => Response::Ok,
                    Err(refused) => *refused,
                }
            }
            Request::ChangeSound { space, change } => {
                let account = space.account();
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                match self.ask(&account, |reply| Command::ChangeSound { space_id: space.id.clone(), change, reply }) {
                    Ok(()) => Response::Ok,
                    Err(refused) => *refused,
                }
            }
            Request::CreateSticker { space, name, tags, description, path } => {
                let account = space.account();
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                match self.ask(&account, |reply| Command::CreateSticker {
                    space_id: space.id.clone(),
                    name,
                    tags,
                    description,
                    path,
                    reply,
                }) {
                    Ok(sticker) => Response::SpaceSticker { sticker: Box::new(sticker) },
                    Err(refused) => *refused,
                }
            }
            Request::EditSticker { space, sticker_id, name, tags, description } => {
                let account = space.account();
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                match self.ask(&account, |reply| Command::EditSticker {
                    space_id: space.id.clone(),
                    sticker_id,
                    name,
                    tags,
                    description,
                    reply,
                }) {
                    Ok(sticker) => Response::SpaceSticker { sticker: Box::new(sticker) },
                    Err(refused) => *refused,
                }
            }
            Request::DeleteSticker { space, sticker_id } => {
                let account = space.account();
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                match self.ask(&account, |reply| Command::DeleteSticker {
                    space_id: space.id.clone(),
                    sticker_id,
                    reply,
                }) {
                    Ok(()) => Response::Ok,
                    Err(refused) => *refused,
                }
            }
            Request::CloseDirect { conversation } => {
                self.act(&conversation, |conversation_id, reply| Command::CloseDirect { conversation_id, reply })
            }
            Request::ClearHistory { conversation, delete_chat, revoke } => {
                self.act(&conversation, |conversation_id, reply| Command::ClearHistory { conversation_id, delete_chat, revoke, reply })
            }
            Request::AnswerMessageRequest { conversation, accept } => {
                self.act(&conversation, |conversation_id, reply| Command::AnswerMessageRequest { conversation_id, accept, reply })
            }
            Request::Pinned { conversation } => self.pinned(conversation),
            Request::Pin { conversation, message_id, pinned, notify, me_only } => {
                self.act(&conversation, |conversation_id, reply| Command::Pin {
                    conversation_id,
                    message_id,
                    pinned,
                    notify,
                    me_only,
                    reply,
                })
            }
            Request::UnpinAll { conversation } => self.act(&conversation, |conversation_id, reply| Command::UnpinAll { conversation_id, reply }),
            Request::StarMessage { conversation, message_id, starred } => {
                let account = conversation.account();
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                match self.ask(&account, |reply| Command::StarMessage {
                    conversation_id: conversation.id.clone(),
                    message_id,
                    starred,
                    reply,
                }) {
                    Ok(()) => Response::Ok,
                    Err(refused) => *refused,
                }
            }
            Request::StarredMessages { account, conversation, limit } => {
                let conv_id = conversation.as_ref().map(|c| c.id.clone());
                let key = conversation.unwrap_or_else(|| Key::new(&account, ""));
                if self.online(&account).is_ok() {
                    match self.ask(&account, |reply| Command::StarredMessages {
                        conversation_id: conv_id.clone(),
                        limit,
                        reply,
                    }) {
                        Ok(mut messages) => {
                            messages.iter_mut().for_each(Message::bound);
                            return Response::Pinned { conversation: key, messages };
                        }
                        Err(refused) if !matches!(*refused, Response::Error { code: ErrorCode::Unsupported, .. }) => {
                            return *refused;
                        }
                        Err(_) => {}
                    }
                }
                match self.hub.store().starred_messages(&account, conv_id.as_deref(), limit) {
                    Ok(mut messages) => {
                        messages.iter_mut().for_each(Message::bound);
                        Response::Pinned { conversation: key, messages }
                    }
                    Err(err) => internal(err),
                }
            }
            Request::Shared { conversation, kind, before, limit, search } => self.shared(conversation, kind, before, limit, search),
            Request::CallHistory { account, missed, before, limit } => self.call_history(account, missed, before, limit),
            Request::Voicemails { account, before } => match self.ask(&account, |reply| Command::Voicemails { before, reply }) {
                Ok((entries, next)) => Response::Voicemails { entries, next },
                Err(refused) => *refused,
            },
            Request::VoicemailAudio { account, id, attachment } => match self.ask(&account, |reply| Command::VoicemailAudio { id, attachment, reply }) {
                Ok(file) => Response::Media { files: vec![file] },
                Err(refused) => *refused,
            },
            Request::ChangeVoicemail { account, id, action } => match self.ask(&account, |reply| Command::ChangeVoicemail { id, action, reply }) {
                Ok(()) => Response::Ok,
                Err(refused) => *refused,
            },
            Request::DeleteCallEntries { account, message_ids, revoke } => self.delete_call_entries(account, message_ids, revoke),
            Request::GetPrivacy { account, key } => self.get_privacy(account, key),
            Request::SetPrivacy { account, key, policy } => self.set_privacy(account, key, policy),
            Request::GetOutOfOffice { account } => self.get_out_of_office(account),
            Request::SetOutOfOffice { account, ooo } => self.set_out_of_office(account, ooo),
            Request::SpaceTags { space } => self.space_tags(space),
            Request::GetNetworkPrivacy { account } => self.get_network_privacy(account),
            Request::SetNetworkPrivacy { account, privacy } => self.set_network_privacy(account, privacy),
            Request::SetSpacePrivacy { space, privacy } => self.set_space_privacy(space, privacy),
            Request::GetAutoDownload { account } => self.get_auto_download(account),
            Request::SetAutoDownload { account, settings } => self.set_auto_download(account, settings),
            Request::GetBoosts { conversation } => self.get_boosts(conversation),
            Request::ApplyBoost { conversation } => self.apply_boost(conversation),
            Request::GetBotMenu { conversation } => self.bot_menu(conversation),
            Request::StartBot { conversation, start_param } => self.start_bot(conversation, start_param),
            Request::SharePhone { conversation } => self.share_phone(conversation),
            Request::Relate { person, action } => self.relate(person, action),
            Request::AddFriend { account, username } => self.add_friend(account, username),
            Request::Moderate { space, person, action, reason } => {
                if let Err(refused) = self.online(&space.account()) {
                    return *refused;
                }
                let (space_id, person_id) = (space.id.clone(), person.id.clone());
                match self.ask(&space.account(), |reply| Command::Moderate {
                    space_id,
                    person_id,
                    action,
                    reason,
                    reply,
                }) {
                    Ok(()) => Response::Ok,
                    Err(refused) => *refused,
                }
            }
            Request::Unban { space, person, reason } => {
                if let Err(refused) = self.online(&space.account()) {
                    return *refused;
                }
                let (space_id, person_id) = (space.id.clone(), person.id.clone());
                match self.ask(&space.account(), |reply| Command::Unban {
                    space_id,
                    person_id,
                    reason,
                    reply,
                }) {
                    Ok(()) => Response::Ok,
                    Err(refused) => *refused,
                }
            }
            Request::Report { target, reason, note, block } => self.report(target, reason, note, block),
            Request::ReportReasons { target } => self.report_reasons(target),
            Request::SetPresence { account, presence, status, status_emoji, clear_at } => self.set_presence(account, presence, status, status_emoji, clear_at),
            Request::SetActivity { account, name } => self.set_activity(account, name),
            Request::SetProfile { account, name, about, pronouns, emoji, username, birthday, photo, accent, banner, space } => {
                self.set_profile(account, name, about, pronouns, emoji, username, birthday, photo, accent, banner, space)
            }
            Request::SetAvatar { account, path } => self.set_avatar(account, path),
            Request::SetNickname { space, nickname } => self.set_nickname(space, nickname),
            Request::SetNote { person, text } => self.set_note(person, text),
            Request::SetFriendNickname { person, nickname } => self.set_friend_nickname(person, nickname),
            Request::InvitePreview { account, code, event_id } => self.invite_preview(account, code, event_id),
            Request::InviteJoin { account, code } => self.invite_join(account, code),
            Request::CreateInviteLink { conversation, space, account, max_age, max_uses, temporary } => {
                self.create_invite_link(conversation, space, account, max_age, max_uses, temporary)
            }
            Request::CreateSpace { account, name, icon, template } => self.create_space(account, name, icon, template),
            Request::Events { space } => self.events(space),
            Request::EventInterest { space, event, on } => self.event_interest(space, event, on),
            Request::EditSpace { space, edit } => self.edit_space(space, edit),
            Request::DeleteSpace { space, mfa_code } => self.delete_space(space, mfa_code),
            Request::TransferSpace { space, new_owner, mfa_code } => self.transfer_space(space, new_owner, mfa_code),
            Request::CreateEvent { space, event } => self.create_event(space, event),
            Request::EditEvent { space, event_id, event } => self.edit_event(space, event_id, event),
            Request::DeleteEvent { space, event_id } => self.delete_event(space, event_id),
            Request::SpaceInvites { space } => self.space_invites(space),
            Request::RevokeSpaceInvite { space, code } => self.revoke_space_invite(space, code),
            Request::SetInvitesPaused { space, paused } => self.set_invites_paused(space, paused),
            Request::Roles { space } => self.roles(space),
            Request::CreateRole { space, edit } => self.create_role(space, edit),
            Request::EditRole { space, role_id, edit } => self.edit_role(space, role_id, edit),
            Request::MoveRoles { space, roles } => self.move_roles(space, roles),
            Request::DeleteRole { space, role_id } => self.delete_role(space, role_id),
            Request::SetMemberRoles { space, person, roles } => self.set_member_roles(space, person, roles),
            Request::EventPreview { space, event_id } => self.event_preview(space, event_id),
            Request::EventLinkInterest { space, event_id, interested } => self.event_link_interest(space, event_id, interested),
            Request::Discover { account, query, category, offset, limit } => self.discover(account, query, category, offset, limit),
            Request::JoinDiscovered { account, guild_id } => self.join_discovered(account, guild_id),
            Request::SpaceGate { space } => self.space_gate(space),
            Request::AcceptRules { space, answers } => self.accept_rules(space, answers),
            Request::SubmitOnboarding { space, options } => self.submit_onboarding(space, options),
            Request::ChatInvites { conversation, revoked } => self.chat_invites(conversation, revoked),
            Request::CreateInvite { conversation, title, expire_date, usage_limit, request_needed } => {
                self.create_invite(conversation, title, expire_date, usage_limit, request_needed)
            }
            Request::RevokeInvite { conversation, link } => self.revoke_invite(conversation, link),
            Request::JoinRequests { conversation, link, limit } => self.join_requests(conversation, link, limit),
            Request::HandleJoinRequest { conversation, user_id, approved, link } => {
                self.handle_join_request(conversation, user_id, approved, link)
            }
            Request::Watch(watching) => self.watch(watching),

            Request::Messages { conversation, page, limit } => self.messages(conversation, page, limit),
            Request::Revisions { conversation, message_id } => self.revisions(conversation, message_id),
            Request::Source { conversation, message_id } => self.source(conversation, message_id),
            Request::Resolve { url } => self.resolve_link(&url),
            Request::MarkRead { conversation, message_id } => self.mark_read(conversation, message_id),
            Request::MarkUnread { conversation, message_id } => {
                let marked = self.hub.store().mark_unread(&conversation, &message_id);
                self.marked_unread(conversation, marked)
            }
            Request::RestoreUnread { conversation, last_read, unread, mentions } => {
                let marked = self.hub.store().restore_unread(&conversation, &last_read, unread, mentions);
                self.marked_unread(conversation, marked)
            }
            Request::MarkAllRead { network, space, folder } => self.mark_all_read(network, space, folder),
            Request::Forget { conversation } => self.forget_conversation(conversation),
            Request::Send { conversation, client_id, text, reply_to, with } => {
                let began = std::time::Instant::now();
                crate::sendtime::submitted(&client_id);
                let logged = client_id.clone();
                if reply_to.is_none() && plain_for_reaction(&with) {
                    if let Some(emoji) = protocol::reaction_shortcut(&text) {
                        let answer = self.react_latest(conversation, emoji.to_owned());
                        tracing::info!(client_id = %logged, elapsed_ms = began.elapsed().as_millis() as u64, "chatd: reaction shortcut handled");
                        return answer;
                    }
                }
                let message = self.new_message(&conversation, client_id, text, reply_to.as_deref(), &with);
                let pending = began.elapsed();
                let answer = self.send(conversation, message, reply_to, with);
                let (took, row) = (began.elapsed().as_millis(), pending.as_millis());
                tracing::info!(client_id = %logged, elapsed_ms = took as u64, pending_row_ms = row as u64, "chatd: send submitted");
                answer
            }
            Request::CancelSend { conversation, client_id } => {
                let message = match self.unsent(&conversation, &client_id) {
                    Ok(message) => message,
                    Err(refused) => return *refused,
                };
                let account = conversation.account();
                let conversation_id = conversation.id.clone();
                // An offline-queued message (`waiting` while disconnected) is owned by the store
                // and dropped immediately; a connected `waiting` message (e.g. locally scheduled)
                // is owned by the adapter, which cancels it via `Context::sent`.
                if message.waiting && self.hub.link(&account) != Link::Connected {
                    self.command(&account, Command::CancelSend { conversation_id, client_id: client_id.clone() });
                    return self.drop_unsent(conversation, &client_id, &message);
                }
                self.command(&account, Command::CancelSend { conversation_id, client_id });
                Response::Ok
            }
            Request::Retry { conversation, client_id } => match self.unsent(&conversation, &client_id) {
                Ok(message) => {
                    let reply_to = message.reply_to.as_ref().map(|quoted| quoted.id.clone());
                    // It goes again as the first try sent it: the same files, mentions, poll and
                    // line. A time that has passed is not kept, so the retry goes now.
                    let kept = self.hub.store().options(&conversation, &message.id);
                    let files = if kept.files.is_empty() { outgoing_files(&message) } else { kept.files.clone() };
                    let with = Outgoing { files, schedule: kept.schedule.filter(|at| *at > now()), ..kept };
                    self.send(conversation, message, reply_to, with)
                }
                Err(refused) => *refused,
            },
            Request::Discard { conversation, client_id } => {
                let message = match self.unsent(&conversation, &client_id) {
                    Ok(message) => message,
                    Err(refused) => return *refused,
                };
                if message.waiting {
                    let conversation_id = conversation.id.clone();
                    self.command(&conversation.account(), Command::CancelSend { conversation_id, client_id: client_id.clone() });
                }
                self.drop_unsent(conversation, &client_id, &message)
            }
            Request::Typing { conversation, activity } => {
                if activity == protocol::Compose::Cancel && conversation.network != Network::Telegram {
                    return Response::Ok;
                }
                let account = conversation.account();
                // P1: off, the network never hears it.
                if self.hub.link(&account) == Link::Connected && self.hub.settings().typing(&account) {
                    self.command(&account, Command::Typing { conversation_id: conversation.id, activity });
                }
                Response::Ok
            }
            Request::FollowLink { conversation, message_id } => {
                let account = conversation.account();
                if self.hub.link(&account) == Link::Connected {
                    self.command(&account, Command::FollowLink { conversation_id: conversation.id, message_id });
                }
                Response::Ok
            }
            Request::MarkPlayed { conversation, message_id } => {
                self.mark_played(conversation, message_id);
                Response::Ok
            }

            Request::React { conversation, message_id, emoji, on, burst } => self.react(conversation, message_id, emoji, on, burst),
            Request::ReactLatest { conversation, emoji } => self.react_latest(conversation, emoji),
            Request::Reactions { conversation } => self.reactions(conversation),
            Request::StarsBalance { account } => {
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                match self.ask(&account, |reply| Command::StarsBalance { reply }) {
                    Ok((balance, nanos)) => Response::StarsBalance { balance, nanos },
                    Err(refused) => *refused,
                }
            }
            Request::SendPaidReaction { conversation, message_id, count, anonymous } => {
                let account = conversation.account();
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                if count == 0 || count > 2_500 {
                    return error(ErrorCode::Refused, "Choose between 1 and 2,500 Stars for a paid reaction.");
                }
                match self.ask(&account, |reply| Command::SendPaidReaction {
                    conversation_id: conversation.id,
                    message_id,
                    count,
                    anonymous,
                    reply,
                }) {
                    Ok(()) => Response::Ok,
                    Err(refused) => *refused,
                }
            }
            Request::TogglePaidReactionPrivacy { conversation, message_id, anonymous } => {
                let account = conversation.account();
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                match self.ask(&account, |reply| Command::TogglePaidReactionPrivacy {
                    conversation_id: conversation.id,
                    message_id,
                    anonymous,
                    reply,
                }) {
                    Ok(()) => Response::Ok,
                    Err(refused) => *refused,
                }
            }
            Request::SetDefaultReaction { account, emoji } => {
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                match self.ask(&account, |reply| Command::SetDefaultReaction { emoji, reply }) {
                    Ok(()) => {
                        self.hub.reactions.forget_where(|key| key.account() == account);
                        Response::Ok
                    }
                    Err(refused) => *refused,
                }
            }
            Request::SendRules { conversation } => self.send_rules(conversation),
            Request::Reactors { conversation, message_id, emoji, burst, after, limit } => {
                self.reactors(conversation, message_id, emoji, burst, after, limit)
            }
            Request::ClearReactions { conversation, message_id, emoji, user_id } => {
                self.clear_reactions(conversation, message_id, emoji, user_id)
            }
            Request::Edit {
                conversation,
                message_id,
                text,
                spans,
                suppress_embeds,
                keep_attachments,
            } => self.rewrite(
                conversation,
                message_id,
                Some(text),
                spans,
                suppress_embeds,
                keep_attachments,
                protocol::DeleteScope::Everyone,
            ),
            Request::EditMedia { conversation, message_id, file, text, spans, invert_media } => {
                self.edit_media(conversation, message_id, file, text, spans, invert_media)
            }
            Request::Delete { conversation, message_id, scope } => {
                self.rewrite(conversation, message_id, None, Vec::new(), false, None, scope)
            }
            Request::DeleteMany { conversation, message_ids, scope } => {
                if message_ids.is_empty() {
                    return error(ErrorCode::Refused, "choose at least one message to delete");
                }
                if message_ids.iter().collect::<HashSet<_>>().len() != message_ids.len() {
                    return error(ErrorCode::Refused, "the same message was listed more than once");
                }
                if message_ids.len() > 1_000 {
                    return error(ErrorCode::Refused, "at most 1,000 messages may be deleted in one batch");
                }
                let account = conversation.account();
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                match self.ask(&account, |reply| Command::DeleteMany {
                    conversation_id: conversation.id.clone(),
                    message_ids: message_ids.clone(),
                    scope,
                    reply,
                }) {
                    Ok(()) => Response::Ok,
                    Err(refused) if matches!(*refused, Response::Error { code: ErrorCode::Unsupported, .. }) => {
                        for message_id in message_ids {
                            let res = self.rewrite(conversation.clone(), message_id, None, Vec::new(), false, None, scope);
                            if !matches!(res, Response::Ok) {
                                return res;
                            }
                        }
                        Response::Ok
                    }
                    Err(refused) => *refused,
                }
            }
            Request::DeleteParticipantHistory { conversation, person } => {
                if person.account() != conversation.account() {
                    return error(ErrorCode::Refused, "person and conversation must belong to the same account");
                }
                self.act(&conversation, |conversation_id, reply| Command::DeleteParticipantHistory {
                    conversation_id,
                    person_id: person.id,
                    reply,
                })
            }
            Request::ReportSpamMessages { conversation, person, message_ids } => {
                if person.account() != conversation.account() {
                    return error(ErrorCode::Refused, "person and conversation must belong to the same account");
                }
                if message_ids.len() > 1_000 {
                    return error(ErrorCode::Refused, "at most 1,000 messages may be reported in one batch");
                }
                self.act(&conversation, |conversation_id, reply| Command::ReportSpamMessages {
                    conversation_id,
                    person_id: person.id,
                    message_ids,
                    reply,
                })
            }
            Request::Forward { from, message_ids, to, note } => self.forward(from, message_ids, to, note),
            Request::Publish { conversation, message_id } => self.publish(conversation, message_id),
            Request::Follow { conversation, into } => self.follow_announcement(conversation, into),

            Request::Poll { conversation, message_id, votes } => self.poll(conversation, message_id, votes),
            Request::PollVoters { conversation, message_id, choice, after } => {
                let account = conversation.account();
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                match self.ask(&account, |reply| Command::PollVoters { conversation_id: conversation.id, message_id, choice, after, reply }) {
                    Ok(page) => Response::PollVoters { voters: page.reactors, more: page.more },
                    Err(refused) => *refused,
                }
            }

            Request::Fetch { account, ids, size, retry, span } => {
                let adapter = lock(&self.adapters).get(&account).map(Adapter::sender);
                let ids = &ids[..ids.len().min(PAGE_LIMIT as usize)];
                // What the cache is asked for is decided here: a failure the user wants tried
                // again is forgotten, and a picture wanted larger than the one held is pointed
                // at a larger registered size, which makes it not fetched yet.
                let prepared = {
                    let mut store = self.hub.store();
                    let retried = if retry { store.media_retry(&account, ids).map(drop) } else { Ok(()) };
                    retried.and_then(|()| match size {
                        Some(size) => store.media_sized(&account, ids, size.min(LARGEST)).map(drop),
                        None => Ok(()),
                    })
                };
                if let Err(err) = prepared {
                    return internal(err);
                }
                if retry {
                    self.blobs.retried(&account, ids);
                }
                let asked = match span {
                    Some(span) => self.blobs.request_span(&account, ids, adapter, span),
                    None => self.blobs.request(&account, ids, adapter, retry),
                };
                match asked {
                    Ok(files) => Response::Media { files },
                    Err(err) => internal(err),
                }
            }
            Request::CancelDownload { account, id } => {
                // Only an adapter that fetches files over its own session (Telegram) has a
                // download of its own to stop; the others let the command pass.
                let adapter = lock(&self.adapters).get(&account).map(Adapter::sender);
                if let Some(adapter) = adapter {
                    let _ = adapter.send(Command::CancelDownload { id });
                }
                Response::Ok
            }
            Request::FetchPreview { account, ids, max_bytes } => {
                let adapter = lock(&self.adapters).get(&account).map(Adapter::sender);
                let ids = &ids[..ids.len().min(PAGE_LIMIT as usize)];
                match self.blobs.request_preview(&account, ids, max_bytes, adapter) {
                    Ok(files) => Response::Media { files },
                    Err(err) => internal(err),
                }
            }

            Request::SignIn { network, at, resume, kind } => self.sign_in(network, at, resume, kind),
            Request::SignInBegin { network, account, server } => {
                let target = if network == Network::Tiny {
                    self.resolve_tiny_target(account.as_ref(), server.as_deref())
                } else {
                    None
                };
                self.sign_in_step(network, None, target)
            }
            Request::SignInAnswer { network, input } => self.sign_in_step(network, Some(input), None),
            Request::SignInCancel { network } => {
                match network {
                    Network::Telegram => adapters::telegram::signin::cancel(),
                    Network::Signal => adapters::signal::signin::cancel(),
                    Network::Messages => adapters::messages::signin::cancel(),
                    Network::Tiny => adapters::tiny::signin::cancel(),
                    Network::Mattermost => adapters::mattermost::signin::cancel(),
                    _ => {}
                }
                Response::Ok
            }
            Request::SignOut { account, erase } => self.sign_out(account, erase),
            Request::TinyLocalServers => adapters::tiny::local_servers(),
            Request::TinyCommunity { account, cached: true } => {
                if !self.shows(&account) {
                    return error(ErrorCode::NotFound, "signed out");
                }
                adapters::tiny::cached_community(&self.hub, &account)
            }
            Request::TinyCommunity { account, cached: false } => {
                // Opening the server is the user asking: a socket another device replaced connects again.
                self.command(&account, Command::Tiny(adapters::tiny::live::Ask::Look));
                adapters::tiny::community(&self.hub, account)
            }
            Request::TinyRoomCreate { account, name } => adapters::tiny::create_room(account, name),
            Request::TinyRoomRename { account, room_id, name } => adapters::tiny::rename_room(account, room_id, name),
            Request::TinyRoomDelete { account, room_id } => adapters::tiny::delete_room(account, room_id),
            Request::TinyCallJoin { account, room_id } => self.tiny_join(account, room_id),
            Request::TinyCallLeave { account } => {
                // Leaving is the person's own to do: the call ends here first, and the shell
                // hears at once, before the server is asked or when it cannot be.
                let left = self.hub.calls.end_in(&self.hub, &account);
                match self.tiny_call(&account, "community.calls.join", &[], |reply| adapters::tiny::live::Ask::Leave { reply }) {
                    // Hung up here. A server that was not told lets the seat go itself, or is
                    // told when its socket is back (`seat_kept`).
                    Response::Error { .. } if left => Response::Ok,
                    answer => answer,
                }
            }
            Request::TinyCallKick { account, room_id, user_id } => {
                let ids = [room_id.clone(), user_id.clone()];
                self.tiny_call(&account, "community.calls.kick", &ids, |reply| adapters::tiny::live::Ask::Kick { room_id, user_id, reply })
            }
            Request::TinyVerify { account, user_id, key, verified } => match crate::verified::set(&account, &user_id, &key, verified) {
                Ok(()) => {
                    self.hub.calls.reverify(&self.hub, &account);
                    Response::Ok
                }
                Err(err) => error(ErrorCode::Refused, format!("That key couldn't be remembered: {err}")),
            },
            Request::TinyE2ee { account, ask } => {
                let (hub, changed) = (self.hub.clone(), account.clone());
                adapters::tiny::e2ee_ask(account, ask, Arc::new(move || hub.changed(Change::Tiny { account: changed.clone() })))
            }
            Request::TinyInvite { account, role } => adapters::tiny::invite(account, role),
            Request::TinyRole { account, user_id, role } => adapters::tiny::set_role(account, user_id, role),
            Request::TinyRemove { account, user_id } => adapters::tiny::remove(account, user_id),
            Request::TinyRevoke { account, invite_id } => adapters::tiny::revoke(account, invite_id),
            Request::TinyRename { account, display_name } => adapters::tiny::rename(account, display_name),
            // Ended on the server first, then forgotten here exactly as one sign-out is.
            Request::TinySignOutEverywhere { account } => match adapters::tiny::end_sessions(&account) {
                Ok(()) => self.sign_out(account, false),
                Err(answer) => answer,
            },
            Request::TinyDeleteAccount { account } => match adapters::tiny::manage::delete_account(&account) {
                Ok(()) => self.forget_deleted_tiny(account),
                Err(answer) => answer,
            },
            Request::TinyCallQuality { account, quality } => {
                if !matches!(quality.as_str(), "high" | "low" | "off") {
                    return error(ErrorCode::Refused, "Video quality must be high, low, or off.");
                }
                self.command(&account, Command::Tiny(adapters::tiny::live::Ask::CallQuality { video: quality }));
                Response::Ok
            }
            Request::TinyShareEnd { account, room_id } => {
                let ids = [room_id.as_str()];
                let ask = |reply| adapters::tiny::live::Ask::ShareEnd { room_id: room_id.clone(), reply };
                self.tiny_moderate(&account, &["community.calls.disconnect"], &ids, ask)
            }
            Request::TinyReport { account, kind, target_id, category, note, evidence } => {
                adapters::tiny::manage::report_create(account, kind, target_id, category, note, evidence)
            }
            Request::TinyEmojiList { account } => adapters::tiny::manage::emoji_list(account),
            Request::TinyEmojiCreate { account, name, kind, path } => adapters::tiny::manage::emoji_create(account, name, kind, path),
            Request::TinyEmojiRename { account, emoji_id, name } => adapters::tiny::manage::emoji_rename(account, emoji_id, name),
            Request::TinyEmojiDelete { account, emoji_id } => adapters::tiny::manage::emoji_delete(account, emoji_id),
            Request::TinyServerUpdate { account, edit } => adapters::tiny::manage::server_update(account, edit),
            Request::TinyServerIcon { account, path } => adapters::tiny::manage::server_icon(account, path),
            Request::TinyAvatar { account, path } => adapters::tiny::manage::user_avatar(account, path),
            Request::TinyRoleCreate { account, role } => adapters::tiny::manage::role_create(account, role),
            Request::TinyRoleUpdate { account, role_id, role } => adapters::tiny::manage::role_update(account, role_id, role),
            Request::TinyRoleDelete { account, role_id } => adapters::tiny::manage::role_delete(account, role_id),
            Request::TinyRoleOrder { account, role_ids } => adapters::tiny::manage::role_order(account, role_ids),
            Request::TinyMemberRoles { account, user_id, role_ids } => adapters::tiny::manage::member_roles(account, user_id, role_ids),
            Request::TinyMemberOwner { account, user_id, owner } => adapters::tiny::manage::member_owner(account, user_id, owner),
            Request::TinyTimeout { account, user_id, until, reason } => adapters::tiny::manage::timeout(account, user_id, until, reason),
            Request::TinyKick { account, user_id, reason } => adapters::tiny::manage::kick(account, user_id, reason),
            Request::TinyBan { account, user_id, reason, expires_at } => adapters::tiny::manage::ban(account, user_id, reason, expires_at),
            Request::TinyUnban { account, user_id } => adapters::tiny::manage::unban(account, user_id),
            Request::TinyCategoryCreate { account, name } => adapters::tiny::manage::category_create(account, name),
            Request::TinyCategoryRename { account, category_id, name } => adapters::tiny::manage::category_rename(account, category_id, name),
            Request::TinyCategoryDelete { account, category_id } => adapters::tiny::manage::category_delete(account, category_id),
            Request::TinyLayout { account, groups } => adapters::tiny::manage::layout(account, groups),
            Request::TinyRoomCreateWith { account, room } => adapters::tiny::manage::room_create(account, room),
            Request::TinyChannelCreate { account, channel } => adapters::tiny::manage::channel_create(account, channel),
            Request::TinyChannelUpdate { account, channel_id, channel } => adapters::tiny::manage::channel_update(account, channel_id, channel),
            Request::TinyChannelDelete { account, channel_id } => adapters::tiny::manage::channel_delete(account, channel_id),
            Request::TinyRoomUpdate { account, room_id, room } => adapters::tiny::manage::room_update(account, room_id, room),
            Request::TinyOverrideSet { account, room_id, role_id, allow, deny } => adapters::tiny::manage::override_set(account, room_id, role_id, allow, deny),
            Request::TinyOverrideClear { account, room_id, role_id } => adapters::tiny::manage::override_clear(account, room_id, role_id),
            Request::TinyChannelOverrideSet { account, channel_id, role_id, allow, deny } => adapters::tiny::manage::channel_override_set(account, channel_id, role_id, allow, deny),
            Request::TinyChannelOverrideClear { account, channel_id, role_id } => adapters::tiny::manage::channel_override_clear(account, channel_id, role_id),
            Request::TinyInviteWith { account, options } => adapters::tiny::manage::invite_with(account, options),
            Request::TinyAudit { account, filter } => adapters::tiny::manage::audit(account, filter),
            Request::TinyReportsList { account, filter } => adapters::tiny::manage::reports_list(account, filter),
            Request::TinyReportRead { account, report_id } => adapters::tiny::manage::report_read(account, report_id),
            Request::TinyReportWork { account, report_id, update } => adapters::tiny::manage::report_work(account, report_id, update),
            Request::TinySetupRead { account } => adapters::tiny::manage::setup_read(account),
            Request::TinySetupApply { account, apply } => adapters::tiny::manage::setup_apply(account, apply),
            Request::TinyPasskeyLink { account } => adapters::tiny::manage::passkey_link(account),
            Request::TinySetupClaimLinks { account, user_ids } => adapters::tiny::manage::setup_claim_links(account, user_ids),
            Request::TinyPasskeysRead { account } => adapters::tiny::manage::passkeys_read(account),
            Request::TinyPasskeyRename { account, id, label } => adapters::tiny::manage::passkey_rename(account, id, label),
            Request::TinyPasskeyRemove { account, id } => adapters::tiny::manage::passkey_remove(account, id),
            Request::TinyRecoveryCodes { account } => adapters::tiny::manage::recovery_codes(account),
            Request::TinyBots { account } => adapters::tiny::manage::bots_list(account),
            Request::TinyBotCreate { account, name, scopes } => adapters::tiny::manage::bots_create(account, name, scopes),
            Request::TinyBotRevoke { account, bot_id } => adapters::tiny::manage::bots_revoke(account, bot_id),
            Request::TinyCallModerate { account, room_id, user_id, server_muted, server_deafened } => {
                let mut needs = Vec::new();
                if server_muted.is_some() {
                    needs.push("community.calls.mute");
                }
                if server_deafened.is_some() {
                    needs.push("community.calls.deafen");
                }
                if needs.is_empty() {
                    return Response::Ok;
                }
                let ids = [room_id.as_str(), user_id.as_str()];
                let ask = |reply| adapters::tiny::live::Ask::Moderate { room_id: room_id.clone(), user_id: user_id.clone(), server_muted, server_deafened, reply };
                self.tiny_moderate(&account, &needs, &ids, ask)
            }
            Request::TinyCallMove { account, user_id, room_id } => {
                let ids = [room_id.as_str(), user_id.as_str()];
                let ask = |reply| adapters::tiny::live::Ask::Move { user_id: user_id.clone(), room_id: room_id.clone(), reply };
                self.tiny_moderate(&account, &["community.calls.move"], &ids, ask)
            }
            // The key is the mediad's to act on; a priority key on a Tiny call is also the
            // server's to hear, as `call.state`.
            Request::CallTalk { held, priority } => match self.hub.calls.request(&self.hub, &MediaRequest::Talk { held, priority }) {
                Ok(_) => {
                    if let Some(call) = self.hub.calls.describe().0.filter(|call| call.conversation.network == Network::Tiny) {
                        let on = held && priority;
                        self.command(&call.conversation.account(), Command::Tiny(adapters::tiny::live::Ask::Priority { on }));
                    }
                    Response::Ok
                }
                Err(err) => call_error(err),
            },
            // Kept per account and person, and applied to the call at once if it is on that
            // account. A call that is not up is no reason to refuse: the choice is kept.
            Request::CallGain { account, user_id, percent, muted } => {
                let key = settings::gain_key(&user_id);
                let (scope, value) = (settings::account_scope(&account), settings::gain_value(percent, muted));
                let allowed = value.as_deref().map_or_else(|| settings::known(&scope, &key), |value| settings::valid(&scope, &key, value));
                if !allowed {
                    return error(ErrorCode::Refused, "That volume can't be kept for them.");
                }
                if let Err(err) = self.hub.set_setting(&scope, &key, value) {
                    return internal(err);
                }
                self.hub.calls.gain(&self.hub, &account, user_id.clone(), percent, muted);
                if account.network == Network::Telegram {
                    if let (Some(call), true) = self.hub.calls.describe() {
                        if call.conversation.account() == account {
                            self.command(
                                &account,
                                Command::GroupCallParticipantGain {
                                    conversation_id: call.conversation.id,
                                    participant_id: user_id,
                                    percent,
                                    muted,
                                },
                            );
                        }
                    }
                }
                Response::Ok
            }
            // Only ever from the person's own click: nothing else turns a blocked call to clear.
            Request::CallCarryOnUnencrypted => match self.hub.calls.request(&self.hub, &MediaRequest::TinyTransport) {
                Ok(protocol::MediaResponse::Done) => Response::Ok,
                Ok(protocol::MediaResponse::Refused { detail }) => error(ErrorCode::Refused, detail),
                Ok(_) => error(ErrorCode::Unsupported, "This call can't carry on without encryption."),
                Err(err) => call_error(err),
            },
            Request::CallWarm => {
                self.hub.calls.prewarm(&self.hub);
                Response::Ok
            }
            Request::CallStats => match self.hub.calls.request(&self.hub, &MediaRequest::Stats) {
                Ok(protocol::MediaResponse::Stats(stats)) => Response::CallStats { stats },
                Ok(protocol::MediaResponse::Refused { detail }) => error(ErrorCode::Unsupported, detail),
                Ok(_) => error(ErrorCode::Unsupported, "This call can't report its connection."),
                Err(err) => call_error(err),
            },

            Request::DiscordVoiceSettings { conversation } => {
                let account = conversation.account();
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                match self.ask(&account, |reply| Command::DiscordVoiceSettings { conversation_id: conversation.id, reply }) {
                    Ok(settings) => Response::DiscordVoiceSettings { settings },
                    Err(refused) => *refused,
                }
            }
            Request::EditDiscordVoiceChannel { conversation, edit } => {
                let account = conversation.account();
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                match self.ask(&account, |reply| Command::EditDiscordVoiceChannel { conversation_id: conversation.id, edit, reply }) {
                    Ok(()) => Response::Ok,
                    Err(refused) => *refused,
                }
            }
            Request::SetDiscordCallRegion { conversation, region } => {
                let account = conversation.account();
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                match self.ask(&account, |reply| Command::SetDiscordCallRegion { conversation_id: conversation.id, region, reply }) {
                    Ok(()) => Response::Ok,
                    Err(refused) => *refused,
                }
            }
            Request::SetVoiceChannelStatus { conversation, status } => {
                let account = conversation.account();
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                match self.ask(&account, |reply| Command::SetVoiceChannelStatus { conversation_id: conversation.id, status, reply }) {
                    Ok(()) => Response::Ok,
                    Err(refused) => *refused,
                }
            }
            Request::CallModerate { conversation, person, server_muted, server_deafened } => {
                let account = conversation.account();
                if person.account() != account {
                    return error(ErrorCode::Refused, "That participant belongs to a different account.");
                }
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                match self.ask(&account, |reply| Command::CallModerate {
                    conversation_id: conversation.id, person_id: person.id, server_muted, server_deafened, reply,
                }) {
                    Ok(()) => Response::Ok,
                    Err(refused) => *refused,
                }
            }
            Request::CallMove { conversation, person, to } => {
                let account = conversation.account();
                if person.account() != account || to.as_ref().is_some_and(|channel| channel.account() != account) {
                    return error(ErrorCode::Refused, "The participant and channels must belong to the same account.");
                }
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                match self.ask(&account, |reply| Command::CallMove {
                    conversation_id: conversation.id, person_id: person.id, to: to.map(|channel| channel.id), reply,
                }) {
                    Ok(()) => Response::Ok,
                    Err(refused) => *refused,
                }
            }
            Request::CallStart { conversation } => self.call_start(conversation),
            Request::CallStartVideo { conversation } => self.call_start_video(conversation),
            Request::ConferenceResolve { account, slug } => {
                match self.ask(&account, |reply| Command::ConferenceResolve { slug, reply }) {
                    Ok(info) => Response::ConferenceInfo { info },
                    Err(refused) => *refused,
                }
            }
            Request::ConferenceCreate { account, video, join } => {
                match self.ask(&account, |reply| Command::ConferenceCreate { video, join, reply }) {
                    Ok(info) => Response::ConferenceInfo { info },
                    Err(refused) => *refused,
                }
            }
            Request::ConferenceJoin { account, slug, call_id, msg_id, video } => {
                match self.ask(&account, |reply| Command::ConferenceJoin { slug, call_id, msg_id, video, reply }) {
                    Ok(()) => self.status(),
                    Err(refused) => *refused,
                }
            }
            Request::ConferenceRemove { people, kick } => {
                let Some(call) = self.hub.calls.describe().0 else {
                    return error(ErrorCode::NoCall, "There is no active call.");
                };
                let conversation_id = call.conversation.id.clone();
                match self.ask(&call.conversation.account(), |reply| Command::ConferenceRemove {
                    conversation_id,
                    people,
                    kick,
                    reply,
                }) {
                    Ok(()) => Response::Ok,
                    Err(refused) => *refused,
                }
            }
            Request::CallAccept => self.call_accept(),
            // A ring waiting beside a call is declined on its own. Ending the call does not
            // take that ring into the slot, so the next call the user places is not that ring.
            Request::CallDecline => {
                if let Some(conversation) = self.hub.calls.decline_waiting(&self.hub) {
                    self.hub.notify(crate::notify::Event::CallFeedback("call_decline"));
                    self.command(&conversation.account(), Command::CallLeave(conversation.id));
                } else if let Some(conversation) = self.hub.calls.end(&self.hub) {
                    self.hub.notify(crate::notify::Event::CallFeedback("call_decline"));
                    self.command(&conversation.account(), Command::CallLeave(conversation.id));
                }
                self.status()
            }
            Request::CallEnd => {
                if let Some(conversation) = self.hub.calls.end(&self.hub) {
                    self.command(&conversation.account(), Command::CallLeave(conversation.id));
                }
                self.status()
            }
            Request::CallSet { muted, deafened } => match self.hub.calls.set_audio(&self.hub, muted, deafened) {
                Ok(conversation) => {
                    self.command(&conversation.account(), Command::CallAudio { muted, deafened });
                    self.status()
                }
                Err(err) => call_error(err),
            },
            Request::CallRing { people } => {
                let Some(call) = self.hub.calls.describe().0 else {
                    return error(ErrorCode::NoCall, "There is no active call.");
                };
                let conversation_id = call.conversation.id.clone();
                match self.ask(&call.conversation.account(), |reply| Command::CallRing {
                    conversation_id,
                    people,
                    reply,
                }) {
                    Ok(()) => Response::Ok,
                    Err(refused) => *refused,
                }
            }
            Request::CallStopRinging { people } => {
                let Some(call) = self.hub.calls.describe().0 else {
                    return error(ErrorCode::NoCall, "There is no active call.");
                };
                let conversation_id = call.conversation.id.clone();
                match self.ask(&call.conversation.account(), |reply| Command::CallStopRinging {
                    conversation_id,
                    people,
                    reply,
                }) {
                    Ok(()) => Response::Ok,
                    Err(refused) => *refused,
                }
            }
            Request::CallAddPeople { people } => {
                let Some(call) = self.hub.calls.describe().0 else {
                    return error(ErrorCode::NoCall, "There is no active call.");
                };
                let account = call.conversation.account();
                let conversation_id = call.conversation.id.clone();
                match self.ask(&account, |reply| Command::CallAddPeople {
                    conversation_id,
                    people,
                    reply,
                }) {
                    Ok(id) => match self.hub.store().conversation(&Key::new(&account, id)) {
                        Ok(Some(conversation)) => Response::Conversation { conversation },
                        Ok(None) => Response::Ok,
                        Err(err) => error(ErrorCode::Internal, err.to_string()),
                    },
                    Err(refused) => *refused,
                }
            }
            Request::StageVoice { conversation, action, person } => {
                let account = conversation.account();
                if person.as_ref().is_some_and(|person| person.account() != account) {
                    return error(ErrorCode::Refused, "That participant belongs to a different account.");
                }
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                match self.ask(&account, |reply| Command::StageVoice {
                    conversation_id: conversation.id,
                    action,
                    person_id: person.map(|person| person.id),
                    reply,
                }) {
                    Ok(()) => Response::Ok,
                    Err(refused) => *refused,
                }
            }
            Request::Soundboard { conversation } => {
                let account = conversation.account();
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                match self.ask(&account, |reply| Command::Soundboard { conversation_id: conversation.id, reply }) {
                    Ok(sounds) => Response::Soundboard { sounds },
                    Err(refused) => *refused,
                }
            }
            Request::PlaySoundboard { conversation, sound_id, guild_id } => {
                let account = conversation.account();
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                match self.ask(&account, |reply| Command::PlaySoundboard {
                    conversation_id: conversation.id, sound_id, guild_id, reply,
                }) {
                    Ok(()) => Response::Ok,
                    Err(refused) => *refused,
                }
            }
            Request::CallRaiseHand { raised } => {
                let Some(call) = self.hub.calls.describe().0 else {
                    return error(ErrorCode::NoCall, "There is no active call.");
                };
                let conversation_id = call.conversation.id.clone();
                match self.ask(&call.conversation.account(), |reply| Command::CallRaiseHand {
                    conversation_id,
                    raised,
                    reply,
                }) {
                    Ok(()) => self.status(),
                    Err(refused) => *refused,
                }
            }
            Request::CallReact { emoji } => {
                let Some(call) = self.hub.calls.describe().0 else {
                    return error(ErrorCode::NoCall, "There is no active call.");
                };
                let conversation_id = call.conversation.id.clone();
                match self.ask(&call.conversation.account(), |reply| Command::CallReact {
                    conversation_id,
                    emoji,
                    reply,
                }) {
                    Ok(()) => self.status(),
                    Err(refused) => *refused,
                }
            }
            Request::Handoff { conversation } => {
                let conversation_id = conversation.id.clone();
                match self.ask(&conversation.account(), |reply| Command::Handoff { conversation_id, reply }) {
                    Ok(url) => Response::Link { url },
                    Err(refused) => *refused,
                }
            }
            Request::GroupCallSchedule { conversation, schedule_date, title } => {
                let conversation_id = conversation.id.clone();
                match self.ask(&conversation.account(), |reply| Command::GroupCallSchedule {
                    conversation_id,
                    schedule_date,
                    title,
                    reply,
                }) {
                    Ok(()) => Response::Ok,
                    Err(refused) => *refused,
                }
            }
            Request::GroupCallStart { conversation } => {
                let conversation_id = conversation.id.clone();
                match self.ask(&conversation.account(), |reply| Command::GroupCallStart { conversation_id, reply }) {
                    Ok(()) => Response::Ok,
                    Err(refused) => *refused,
                }
            }
            Request::GroupCallSubscribe { conversation, subscribed } => {
                let conversation_id = conversation.id.clone();
                match self.ask(&conversation.account(), |reply| Command::GroupCallSubscribe {
                    conversation_id,
                    subscribed,
                    reply,
                }) {
                    Ok(()) => Response::Ok,
                    Err(refused) => *refused,
                }
            }
            Request::GroupCallJoinAs { conversation } => {
                let conversation_id = conversation.id.clone();
                match self.ask(&conversation.account(), |reply| Command::GroupCallJoinAs {
                    conversation_id,
                    reply,
                }) {
                    Ok(peers) => Response::GroupCallJoinAs(peers),
                    Err(refused) => *refused,
                }
            }
            Request::GroupCallJoin { conversation, join_as, invite_hash, save_default } => {
                let conversation_id = conversation.id.clone();
                match self.ask(&conversation.account(), |reply| Command::GroupCallJoin {
                    conversation_id,
                    join_as,
                    invite_hash,
                    save_default,
                    reply,
                }) {
                    Ok(()) => Response::Ok,
                    Err(refused) => *refused,
                }
            }
            Request::GroupCallSaveDefaultJoinAs { conversation, peer_id } => {
                let conversation_id = conversation.id.clone();
                match self.ask(&conversation.account(), |reply| Command::GroupCallSaveDefaultJoinAs {
                    conversation_id,
                    peer_id,
                    reply,
                }) {
                    Ok(()) => Response::Ok,
                    Err(refused) => *refused,
                }
            }
            Request::GroupCallCreate { conversation, title, rtmp_stream, join } => {
                let account = conversation.account();
                let conversation_id = conversation.id.clone();
                match self.ask(&account, |reply| Command::GroupCallCreate {
                    conversation_id,
                    title,
                    rtmp_stream,
                    join,
                    reply,
                }) {
                    Ok(target_id) => Response::GroupCallStarted {
                        conversation: Key::new(&account, target_id),
                    },
                    Err(refused) => *refused,
                }
            }
            Request::GroupCallEditTitle { conversation, title } => {
                let conversation_id = conversation.id.clone();
                match self.ask(&conversation.account(), |reply| Command::GroupCallEditTitle {
                    conversation_id,
                    title,
                    reply,
                }) {
                    Ok(()) => Response::Ok,
                    Err(refused) => *refused,
                }
            }
            Request::GroupCallDiscard { conversation } => {
                let conversation_id = conversation.id.clone();
                match self.ask(&conversation.account(), |reply| Command::GroupCallDiscard {
                    conversation_id,
                    reply,
                }) {
                    Ok(()) => Response::Ok,
                    Err(refused) => *refused,
                }
            }
            Request::GroupCallInvite { conversation, users } => {
                let conversation_id = conversation.id.clone();
                match self.ask(&conversation.account(), |reply| Command::GroupCallInvite {
                    conversation_id,
                    users,
                    reply,
                }) {
                    Ok(result) => Response::GroupCallInvited(result),
                    Err(refused) => *refused,
                }
            }
            Request::GroupCallExportInvite { conversation, can_self_unmute } => {
                let conversation_id = conversation.id.clone();
                match self.ask(&conversation.account(), |reply| Command::GroupCallExportInvite {
                    conversation_id,
                    can_self_unmute,
                    reply,
                }) {
                    Ok(link) => Response::GroupCallInviteLink { link, speaker: can_self_unmute },
                    Err(refused) => *refused,
                }
            }
            Request::GroupCallSettings { conversation, join_muted, reset_invite_hash } => {
                let conversation_id = conversation.id.clone();
                match self.ask(&conversation.account(), |reply| Command::GroupCallSettings {
                    conversation_id,
                    join_muted,
                    reset_invite_hash,
                    reply,
                }) {
                    Ok(()) => Response::Ok,
                    Err(refused) => *refused,
                }
            }
            Request::GroupCallRaiseHand { conversation, raised } => {
                let conversation_id = conversation.id.clone();
                match self.ask(&conversation.account(), |reply| Command::GroupCallRaiseHand {
                    conversation_id,
                    raised,
                    reply,
                }) {
                    Ok(()) => Response::Ok,
                    Err(refused) => *refused,
                }
            }
            Request::GroupCallModerate { conversation, participant_id, muted, remove } => {
                let conversation_id = conversation.id.clone();
                match self.ask(&conversation.account(), |reply| Command::GroupCallModerate {
                    conversation_id,
                    participant_id,
                    muted,
                    remove,
                    reply,
                }) {
                    Ok(()) => Response::Ok,
                    Err(refused) => *refused,
                }
            }
            Request::GroupCallRecord { conversation, start, video, video_portrait, title } => {
                let conversation_id = conversation.id.clone();
                match self.ask(&conversation.account(), |reply| Command::GroupCallRecord {
                    conversation_id,
                    start,
                    video,
                    video_portrait,
                    title,
                    reply,
                }) {
                    Ok((recording, notice)) => Response::GroupCallRecord { recording, notice },
                    Err(refused) => *refused,
                }
            }
            Request::GroupCallRtmpUrl { conversation, revoke } => {
                let conversation_id = conversation.id.clone();
                match self.ask(&conversation.account(), |reply| Command::GroupCallRtmpUrl {
                    conversation_id,
                    revoke,
                    reply,
                }) {
                    Ok(rtmp) => Response::GroupCallRtmpUrl(rtmp),
                    Err(refused) => *refused,
                }
            }
            Request::GroupCallRtmpQuality { conversation, quality } => {
                let conversation_id = conversation.id.clone();
                match self.ask(&conversation.account(), |reply| Command::GroupCallRtmpQuality {
                    conversation_id,
                    quality,
                    reply,
                }) {
                    Ok(()) => Response::Ok,
                    Err(refused) => *refused,
                }
            }
            Request::Play(request) => {
                let viewed = match &request {
                    protocol::PlayRequest::Start { conversation, message, .. } if !message.is_empty() => {
                        Some((conversation.clone(), message.clone()))
                    }
                    _ => None,
                };
                // A round note is listened to when it starts, the same receipt a voice message
                // owes. Muted autoplay counts: the picture is playing. Telegram is idempotent.
                let played = match &request {
                    protocol::PlayRequest::Start { account, conversation, message, round, .. } if *round && account.network == Network::Telegram => {
                        Some((account.clone(), conversation.id.clone(), message.clone()))
                    }
                    _ => None,
                };
                match self.hub.player.request(&self.hub, &support_dir().join("media"), request) {
                    Ok(()) => {
                        if let Some((account, conversation_id, message_id)) = played {
                            self.command(&account, Command::Played { conversation_id, message_id });
                        }
                        if let Some((conversation, message_id)) = viewed {
                            self.mark_played(conversation.clone(), message_id.clone());
                            let account = conversation.account();
                            if self.hub.link(&account) == Link::Connected {
                                self.command(&account, Command::Viewed { conversation_id: conversation.id, message_id });
                            }
                        }
                        Response::Ok
                    }
                    Err(detail) => error(ErrorCode::Media, detail),
                }
            }
            // Answered `Ok` whatever became of it: the recording's own word is `Change::Recording`.
            Request::Record(request) => {
                self.hub.recorder.request(&self.hub, request);
                Response::Ok
            }
            Request::Media(mut request) => {
                if let MediaRequest::ShareSend { on: true, quality, resolution, fps, .. } = &mut request {
                    let values = self.hub.settings();
                    if quality.is_none() {
                        *quality = Some(values.share_quality());
                    }
                    if resolution.is_none() {
                        *resolution = Some(values.share_resolution());
                    }
                    if fps.is_none() {
                        *fps = Some(values.share_fps());
                    }
                }
                // Tiny `call.watch` reaches mediad from the live socket, and only when that
                // list is still the newest one accepted. Applying the sources here, after
                // `ask` returns, lets an older connection thread rewind mediad. A single
                // video slot never sends `call.watch`; the socket keeps that list locally
                // and answers ok. ShareWatch is Discord's picture subscription.
                if let MediaRequest::Watch { sources } = &request {
                    if let (Some(call), true) = self.hub.calls.describe() {
                        if call.conversation.network == Network::Tiny {
                            let sources = sources.clone();
                            let account = call.conversation.account();
                            return match self.ask(&account, |reply| {
                                Command::Tiny(adapters::tiny::live::Ask::Watch { sources, reply })
                            }) {
                                Ok(()) => self.status(),
                                Err(refused) => *refused,
                            };
                        }
                    }
                }
                let picture = match &request {
                    MediaRequest::Camera { on } => Some(Picture::Camera(*on)),
                    MediaRequest::ShareSend { on, preview, .. } => Some(Picture::Share { on: *on, preview: *preview == Some(true) }),
                    MediaRequest::ShareWatch { source } => Some(Picture::Watch(source.clone())),
                    MediaRequest::Watch { sources } => Some(Picture::WatchList(sources.clone())),
                    _ => None,
                };
                // Enforce Telegram group video limits (`can_start_video`, `unmuted_video_limit`, RTMP viewer) (#467, #454).
                if let (Some(call), true) = self.hub.calls.describe() {
                    if call.conversation.network == Network::Telegram {
                        match &request {
                            MediaRequest::Camera { on: true } => {
                                let already = call.video.iter().any(|v| {
                                    v.direction == protocol::Direction::Encode && v.content == protocol::Content::Camera
                                });
                                if let Some(reason) = call.video_limit_reason(already) {
                                    return error(ErrorCode::Refused, reason);
                                }
                            }
                            MediaRequest::ShareSend { on: true, .. } => {
                                let already = call.video.iter().any(|v| {
                                    v.direction == protocol::Direction::Encode && v.content == protocol::Content::Share
                                });
                                if let Some(reason) = call.video_limit_reason(already) {
                                    return error(ErrorCode::Refused, reason);
                                }
                            }
                            _ => {}
                        }
                    }
                }
                let asked = match request {
                    // Joining is the adapter's to ask for, with what the network handed out.
                    MediaRequest::Join(_) | MediaRequest::Rejoin(_) => {
                        return error(ErrorCode::Unsupported, "a call is joined with call_start")
                    }
                    MediaRequest::Meter { on } => self.hub.calls.meter(&self.hub, on),
                    request => self.hub.calls.request(&self.hub, &request).map(drop),
                };
                // A refusal never tells the network we are sending. Other networks ignore the command.
                if asked.is_ok() {
                    if let (Some(call), true) = self.hub.calls.describe() {
                        if let Some(picture) = picture {
                            if matches!(call.conversation.network, Network::Discord | Network::Signal | Network::Telegram) {
                                self.command(&call.conversation.account(), Command::CallPicture(picture));
                            }
                        }
                    }
                }
                match asked {
                    Ok(()) => self.status(),
                    Err(err) => call_error(err),
                }
            }

            Request::Settings => match self.hub.store().settings() {
                Ok(values) => Response::Settings { values },
                Err(err) => internal(err),
            },
            Request::Set { scope, key, value } => self.set(scope, key, value),
            Request::ResetSettings => self.reset_settings(),
            Request::Shutdown => self.shutdown(),
            Request::Storage => self.storage(),
            request @ (Request::TransferOffer { .. }
            | Request::TransferRequest
            | Request::TransferLanPeers
            | Request::TransferJoin { .. }
            | Request::TransferApprove { .. }
            | Request::TransferApply { .. }
            | Request::TransferStatus
            | Request::TransferCancel
            | Request::TransferExportFile { .. }
            | Request::TransferImportFile { .. }) => {
                self.transfer.handle(request).unwrap_or_else(|| error(ErrorCode::Unsupported, "That transfer request is not known here."))
            }
            Request::Clear => self.clear(),
            Request::Export { scope, destination, since, until, include_files } => {
                self.export_cache(scope, destination, since, until, include_files)
            }
            Request::Prunable { days } => match self.hub.store().prunable(now(), days) {
                Ok((messages, bytes)) => Response::Prunable { messages, bytes },
                Err(err) => internal(err),
            },
            Request::TestMicrophone { on, loopback } => match self.hub.calls.test_microphone(&self.hub, on, loopback) {
                Ok(()) => Response::Ok,
                Err(err) => call_error(err),
            },
            Request::TestSound => match self.hub.calls.test_sound(&self.hub) {
                Ok(()) => Response::Ok,
                Err(err) => call_error(err),
            },
            Request::NotifyTest => {
                if !crate::notify::enabled() {
                    return Response::NotifyTested { posted: false, detail: crate::notify::DISABLED.to_owned() };
                }
                let (tell, told) = std::sync::mpsc::channel();
                self.hub.notify(crate::notify::Event::Test(tell));
                match told.recv_timeout(Duration::from_secs(5)) {
                    Ok((posted, detail)) => Response::NotifyTested { posted, detail },
                    Err(_) => Response::NotifyTested { posted: false, detail: "Notifications are not running in tinyclient's background service.".to_owned() },
                }
            }
            Request::SaveLogs => {
                let mut paths = Vec::new();
                let Some(guard) = protocol::log_policy::current() else {
                    return Response::LogsSaved { paths };
                };
                let policy = guard.policy();
                if !policy.export_enabled() || !policy.ring_enabled() {
                    return Response::LogsSaved { paths };
                }
                if let Ok(Some(path)) = guard.export_bundle() {
                    paths.push(path.display().to_string());
                }
                if let Ok(protocol::MediaResponse::LogsSaved { path }) = self.hub.calls.request(&self.hub, &protocol::MediaRequest::SaveLogs) {
                    if !path.is_empty() {
                        paths.push(path);
                    }
                }
                Response::LogsSaved { paths }
            }
            Request::ActivityFeed { account, kind, cursor, limit } => {
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                let limit = if limit == 0 { 20 } else { limit.min(50) };
                match self.ask(&account, |reply| Command::ActivityFeed { kind, cursor, limit, reply }) {
                    Ok(mut page) => {
                        for item in &mut page.items {
                            clip(&mut item.actor, 120);
                            clip(&mut item.text, 500);
                            clip(&mut item.emoji, 64);
                        }
                        Response::ActivityFeed { items: page.items, cursor: page.cursor }
                    }
                    Err(refused) => *refused,
                }
            }
            Request::ActivityMarkRead { account, item_id } => {
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                match self.ask(&account, |reply| Command::ActivityMarkRead { item_id, reply }) {
                    Ok(()) => Response::Ok,
                    Err(refused) => *refused,
                }
            }
            Request::Mentions { account, before, everyone, roles, space, limit } => {
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                let limit = if limit == 0 { 25 } else { limit.min(50) };
                let space_id = space.filter(|s| s.account() == account).map(|s| s.id);
                match self.ask(&account, |reply| Command::Mentions { before, everyone, roles, space_id, limit, reply }) {
                    Ok((mut items, more, cursor)) => {
                        for item in &mut items {
                            clip(&mut item.sender, 120);
                            clip(&mut item.text, 500);
                            clip(&mut item.title, 120);
                            clip(&mut item.space_title, 120);
                        }
                        Response::Mentions { items, more, cursor }
                    }
                    Err(refused) => *refused,
                }
            }
            Request::DismissMention { account, message_id } => {
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                match self.ask(&account, |reply| Command::DismissMention { message_id, reply }) {
                    Ok(()) => Response::Ok,
                    Err(refused) => *refused,
                }
            }
            Request::MoveSpace { space, before, folder, into_space } => {
                let account = space.account();
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                let space_id = space.id;
                match self.ask(&account, |reply| Command::MoveSpace { space_id, before, folder, into_space, reply }) {
                    Ok(()) => Response::Ok,
                    Err(refused) => *refused,
                }
            }
            Request::SetFolder { folder, name, color } => {
                let account = folder.account();
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                let folder_id = folder.id;
                match self.ask(&account, |reply| Command::SetFolder { folder_id, name, color, reply }) {
                    Ok(()) => Response::Ok,
                    Err(refused) => *refused,
                }
            }
            Request::BookmarkAdd { conversation, title, link, emoji } => {
                let account = conversation.account();
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                let conversation_id = conversation.id.clone();
                match self.ask(&account, |reply| Command::BookmarkAdd { conversation_id, title, link, emoji, reply }) {
                    Ok(bookmark) => {
                        self.hub.infos.forget(&conversation);
                        Response::Bookmark { bookmark }
                    }
                    Err(refused) => *refused,
                }
            }
            Request::BookmarkEdit { conversation, bookmark_id, title, link, emoji } => {
                let account = conversation.account();
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                let conversation_id = conversation.id.clone();
                match self.ask(&account, |reply| Command::BookmarkEdit { conversation_id, bookmark_id, title, link, emoji, reply }) {
                    Ok(bookmark) => {
                        self.hub.infos.forget(&conversation);
                        Response::Bookmark { bookmark }
                    }
                    Err(refused) => *refused,
                }
            }
            Request::BookmarkRemove { conversation, bookmark_id } => {
                let account = conversation.account();
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                let conversation_id = conversation.id.clone();
                match self.ask(&account, |reply| Command::BookmarkRemove { conversation_id, bookmark_id, reply }) {
                    Ok(()) => {
                        self.hub.infos.forget(&conversation);
                        Response::Ok
                    }
                    Err(refused) => *refused,
                }
            }
            Request::BrowseChannels { space, query, cursor, limit } => {
                let account = space.account();
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                let limit = if limit == 0 { 50 } else { limit.min(100) };
                match self.ask(&account, |reply| Command::BrowseChannels {
                    space_id: space.id,
                    query,
                    cursor,
                    limit,
                    reply,
                }) {
                    Ok(mut page) => {
                        for ch in &mut page.channels {
                            clip(&mut ch.name, 120);
                            clip(&mut ch.topic, 300);
                        }
                        Response::BrowsedChannels { channels: page.channels, cursor: page.cursor }
                    }
                    Err(refused) => *refused,
                }
            }
            Request::PreviewChannel { conversation } => {
                let account = conversation.account();
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                let conversation_id = conversation.id.clone();
                match self.ask(&account, |reply| Command::PreviewChannel { conversation_id, reply }) {
                    Ok(()) => match self.hub.store().conversation(&conversation) {
                        Ok(Some(row)) => Response::Conversation { conversation: self.row(row) },
                        Ok(None) => error(ErrorCode::NotFound, "no such conversation"),
                        Err(err) => internal(err),
                    },
                    Err(refused) => *refused,
                }
            }
            Request::Join { conversation } => {
                let account = conversation.account();
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                let conversation_id = conversation.id.clone();
                match self.ask(&account, |reply| Command::Join { conversation_id, reply }) {
                    Ok(()) => {
                        self.hub.infos.forget(&conversation);
                        match self.hub.store().conversation(&conversation) {
                            Ok(Some(row)) => Response::Conversation { conversation: self.row(row) },
                            Ok(None) => Response::Ok,
                            Err(err) => internal(err),
                        }
                    }
                    Err(refused) => *refused,
                }
            }
            Request::AccountFiles { account, query, kind, cursor, limit } => {
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                let limit = if limit == 0 { 25 } else { limit.min(100) };
                match self.ask(&account, |reply| Command::AccountFiles { query, kind, cursor, limit, reply }) {
                    Ok(mut page) => {
                        for item in &mut page.items {
                            clip(&mut item.title, 256);
                            clip(&mut item.url, 2_000);
                        }
                        Response::AccountFiles { items: page.items, cursor: page.cursor, more: page.more }
                    }
                    Err(refused) => *refused,
                }
            }
            Request::DeleteFile { account, file_id } => {
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                match self.ask(&account, |reply| Command::DeleteFile { file_id, reply }) {
                    Ok(()) => Response::Ok,
                    Err(refused) => *refused,
                }
            }
            Request::MessageAction {
                conversation,
                message_id,
                block_id,
                action_id,
                element_type,
                value,
                values,
            } => {
                let account = conversation.account();
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                let conversation_id = conversation.id.clone();
                match self.ask(&account, |reply| Command::MessageAction {
                    conversation_id,
                    message_id,
                    block_id,
                    action_id,
                    element_type,
                    value,
                    values,
                    reply,
                }) {
                    Ok(Some(mut result)) => {
                        result.bound();
                        Response::ActionResult { result }
                    }
                    Ok(None) => {
                        self.hub.infos.forget(&conversation);
                        Response::Ok
                    }
                    Err(refused) => *refused,
                }
            }
            Request::InviteMember { account, email, channels, real_name } => {
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                match self.ask(&account, |reply| Command::InviteMember { email, channels, real_name, reply }) {
                    Ok(()) => Response::Ok,
                    Err(refused) => *refused,
                }
            }
            Request::AddCustomEmoji { account, name, path } => {
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                match self.ask(&account, |reply| Command::AddCustomEmoji { name, path, reply }) {
                    Ok(()) => {
                        self.hub.catalogs.forget_where(|(acct, kind, ..)| acct == &account && *kind == CatalogKind::Emoji);
                        Response::Ok
                    }
                    Err(refused) => *refused,
                }
            }
            Request::UserGroups { account } => {
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                match self.ask(&account, |reply| Command::UserGroups { reply }) {
                    Ok(groups) => Response::UserGroups { groups },
                    Err(refused) => *refused,
                }
            }
            Request::UserGroupCreate { account, name, handle, description } => {
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                match self.ask(&account, |reply| Command::UserGroupCreate { name, handle, description, reply }) {
                    Ok(group) => Response::UserGroup { group },
                    Err(refused) => *refused,
                }
            }
            Request::UserGroupUpdate { account, group_id, name, handle, description } => {
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                match self.ask(&account, |reply| Command::UserGroupUpdate { group_id, name, handle, description, reply }) {
                    Ok(group) => Response::UserGroup { group },
                    Err(refused) => *refused,
                }
            }
            Request::UserGroupMembers { account, group_id, users } => {
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                match self.ask(&account, |reply| Command::UserGroupMembers { group_id, users, reply }) {
                    Ok(group) => Response::UserGroup { group },
                    Err(refused) => *refused,
                }
            }
            Request::AppView { conversation, include_home } => {
                let account = conversation.account();
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                let conversation_id = conversation.id;
                match self.ask(&account, |reply| Command::AppView { conversation_id, include_home, reply }) {
                    Ok(view) => Response::AppView { view: Box::new(view) },
                    Err(refused) => *refused,
                }
            }
            Request::SearchFiles { conversation, space, account, query, sort, cursor } => {
                let query = query.trim().to_owned();
                if query.is_empty() {
                    return Response::AccountFiles { items: Vec::new(), cursor: None, more: false };
                }
                let (target_account, scope) = match (&conversation, &space, &account) {
                    (Some(key), ..) => (key.account(), SearchScope::Conversation(key.id.clone())),
                    (None, Some(key), _) => (key.account(), SearchScope::Space(key.id.clone())),
                    (None, None, Some(acct)) => (acct.clone(), SearchScope::Account),
                    (None, None, None) => {
                        return Response::AccountFiles { items: Vec::new(), cursor: None, more: false };
                    }
                };
                if let Err(refused) = self.online(&target_account) {
                    return *refused;
                }
                match self.ask(&target_account, |reply| Command::SearchFiles { query, scope, sort, cursor, reply }) {
                    Ok(mut page) => {
                        for item in &mut page.items {
                            clip(&mut item.title, 256);
                            clip(&mut item.url, 2_000);
                        }
                        Response::AccountFiles { items: page.items, cursor: page.cursor, more: page.more }
                    }
                    Err(refused) => *refused,
                }
            }
            Request::SectionCreate { space, name, emoji } => {
                let account = space.account();
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                let space_id = space.id;
                match self.ask(&account, |reply| Command::SectionCreate { space_id, name, emoji, reply }) {
                    Ok(group) => Response::Section { group },
                    Err(refused) => *refused,
                }
            }
            Request::SectionRename { space, section_id, name, emoji } => {
                let account = space.account();
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                let space_id = space.id;
                match self.ask(&account, |reply| Command::SectionRename { space_id, section_id, name, emoji, reply }) {
                    Ok(()) => Response::Ok,
                    Err(refused) => *refused,
                }
            }
            Request::SectionDelete { space, section_id } => {
                let account = space.account();
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                let space_id = space.id;
                match self.ask(&account, |reply| Command::SectionDelete { space_id, section_id, reply }) {
                    Ok(()) => Response::Ok,
                    Err(refused) => *refused,
                }
            }
            Request::SectionReorder { space, section_ids } => {
                let account = space.account();
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                let space_id = space.id;
                match self.ask(&account, |reply| Command::SectionReorder { space_id, section_ids, reply }) {
                    Ok(()) => Response::Ok,
                    Err(refused) => *refused,
                }
            }
            Request::SectionMoveChannel { space, conversation, from_section, to_section } => {
                let account = space.account();
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                let space_id = space.id;
                let conversation_id = conversation.id;
                match self.ask(&account, |reply| Command::SectionMoveChannel {
                    space_id,
                    conversation_id,
                    from_section,
                    to_section,
                    reply,
                }) {
                    Ok(()) => Response::Ok,
                    Err(refused) => *refused,
                }
            }
            Request::SlashCommands { account } => {
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                match self.ask(&account, |reply| Command::SlashCommands { reply }) {
                    Ok(commands) => Response::SlashCommands { commands },
                    Err(refused) => *refused,
                }
            }
            Request::AllUnreads { network, space, limit } => {
                let cap = if limit == 0 { 15 } else { limit.clamp(1, 30) };
                let mut groups: Vec<protocol::UnreadGroup> = Vec::new();
                let mut fetched_accounts: std::collections::HashSet<AccountKey> = std::collections::HashSet::new();
                // Ask connected Slack accounts live (paced and capped inside the Slack adapter).
                let live_slack_accounts: Vec<AccountKey> = if let Some(sp) = &space {
                    let acct = sp.account();
                    if sp.network == Network::Slack && self.shows(&acct) && self.hub.link(&acct) == Link::Connected {
                        vec![acct]
                    } else {
                        Vec::new()
                    }
                } else if network.is_none() || network == Some(Network::Slack) {
                    self.hub
                        .store()
                        .accounts()
                        .unwrap_or_default()
                        .into_iter()
                        .map(|a| a.key)
                        .filter(|k| k.network == Network::Slack && self.shows(k) && self.hub.link(k) == Link::Connected)
                        .collect()
                } else {
                    Vec::new()
                };
                for acct in live_slack_accounts {
                    if let Ok(live_groups) = self.ask(&acct, |reply| Command::AllUnreads { limit: cap, reply }) {
                        fetched_accounts.insert(acct);
                        groups.extend(live_groups);
                    }
                }
                // Fill any remaining networks (or offline Slack accounts) from the local SQLite store.
                let now = crate::hub::now();
                let cached = match self.hub.store().unread_conversations(network, space.as_ref(), None, cap) {
                    Ok(rows) => rows,
                    Err(err) => return internal(err),
                };
                for conv in cached {
                    let acct = conv.key.account();
                    if !self.shows(&acct) || fetched_accounts.contains(&acct) {
                        continue;
                    }
                    let messages = self
                        .hub
                        .store()
                        .unread_messages(&conv.key, conv.last_read.as_deref().unwrap_or(""), conv.unread, 50, now)
                        .unwrap_or_default();
                    let total_unread = conv.unread.max(messages.len() as u32);
                    groups.push(protocol::UnreadGroup {
                        conversation: conv,
                        messages,
                        total_unread,
                    });
                }
                groups.sort_by(|a, b| {
                    let a_m = a.conversation.mentions > 0;
                    let b_m = b.conversation.mentions > 0;
                    let a_ts = a.messages.last().map_or(a.conversation.updated, |m| m.sent);
                    let b_ts = b.messages.last().map_or(b.conversation.updated, |m| m.sent);
                    b_m.cmp(&a_m).then_with(|| b_ts.cmp(&a_ts))
                });
                groups.truncate(cap as usize);
                Response::AllUnreads { groups }
            }
            Request::PressButton { conversation, message_id, data } => {
                let account = conversation.account();
                let conversation_id = conversation.id;
                match self.ask(&account, |reply| Command::PressButton {
                    conversation_id,
                    message_id,
                    data,
                    reply,
                }) {
                    Ok(answer) => Response::ButtonAnswer { answer },
                    Err(refused) => *refused,
                }
            }
            Request::GetNotifyDefaults { account } => {
                match self.ask(&account, |reply| Command::GetNotifyDefaults { reply }) {
                    Ok(defaults) => Response::NotifyDefaults { defaults },
                    Err(refused) => *refused,
                }
            }
            Request::SetNotifyDefault { account, scope, muted } => {
                match self.ask(&account, |reply| Command::SetNotifyDefault { scope, muted, reply }) {
                    Ok(defaults) => Response::NotifyDefaults { defaults },
                    Err(refused) => *refused,
                }
            }
            Request::ResetNotifyDefaults { account } => {
                match self.ask(&account, |reply| Command::ResetNotifyDefaults { reply }) {
                    Ok(defaults) => Response::NotifyDefaults { defaults },
                    Err(refused) => *refused,
                }
            }
            Request::SavedDialogs { account } => {
                match self.ask(&account, |reply| Command::SavedDialogs { reply }) {
                    Ok((dialogs, tags)) => Response::SavedDialogs { dialogs, tags },
                    Err(refused) => *refused,
                }
            }
            Request::SavedHistory { account, peer_id, tag, limit } => {
                let limit = limit.clamp(1, protocol::PAGE_LIMIT);
                match self.ask(&account, |reply| Command::SavedHistory { peer_id, tag, limit, reply }) {
                    Ok(messages) => Response::SavedHistory { messages },
                    Err(refused) => *refused,
                }
            }
            Request::ActiveSessions { account } => {
                match self.ask(&account, |reply| Command::ActiveSessions { reply }) {
                    Ok(sessions) => Response::ActiveSessions { sessions },
                    Err(refused) => *refused,
                }
            }
            Request::EndSession { account, session_id } => {
                match self.ask(&account, |reply| Command::EndSession { session_id, reply }) {
                    Ok(()) => Response::Ok,
                    Err(refused) => *refused,
                }
            }
            Request::EndOtherDiscordSessions { account } => {
                match self.ask(&account, |reply| Command::EndOtherDiscordSessions { reply }) {
                    Ok(()) => Response::Ok,
                    Err(refused) => *refused,
                }
            }
            Request::DiscordAccountEntries { account, list } => {
                match self.ask(&account, |reply| Command::DiscordAccountEntries { list, reply }) {
                    Ok(entries) => Response::DiscordAccountEntries { entries },
                    Err(refused) => *refused,
                }
            }
            Request::RemoveDiscordAccountEntry { account, target } => {
                match self.ask(&account, |reply| Command::RemoveDiscordAccountEntry { target, reply }) {
                    Ok(()) => Response::Ok,
                    Err(refused) => *refused,
                }
            }
            Request::UnreadItems { conversation, kind, limit } => {
                let account = conversation.account();
                let conversation_id = conversation.id;
                let limit = limit.clamp(1, protocol::PAGE_LIMIT);
                match self.ask(&account, |reply| Command::UnreadItems {
                    conversation_id,
                    kind,
                    limit,
                    reply,
                }) {
                    Ok(message_ids) => Response::UnreadItems { message_ids },
                    Err(refused) => *refused,
                }
            }
            Request::MarkUnreadItemsRead { conversation, kind, message_ids } => {
                self.act(&conversation, |conversation_id, reply| Command::MarkUnreadItemsRead {
                    conversation_id,
                    kind,
                    message_ids,
                    reply,
                })
            }
            Request::Commands { conversation, query, kind } => {
                if let Err(refused) = self.online(&conversation.account()) {
                    return *refused;
                }
                match self.ask(&conversation.account(), |reply| Command::Commands {
                    conversation_id: conversation.id.clone(),
                    query,
                    kind,
                    reply,
                }) {
                    Ok(commands) => Response::Commands { commands },
                    Err(refused) => *refused,
                }
            }
            Request::CommandAutocomplete {
                conversation,
                command_id,
                application_id,
                version,
                name,
                options,
                focused,
            } => {
                if let Err(refused) = self.online(&conversation.account()) {
                    return *refused;
                }
                match self.ask(&conversation.account(), |reply| Command::CommandAutocomplete {
                    conversation_id: conversation.id.clone(),
                    command_id,
                    application_id,
                    version,
                    name,
                    options,
                    focused,
                    reply,
                }) {
                    Ok(choices) => Response::CommandChoices { choices },
                    Err(refused) => *refused,
                }
            }
            Request::RunCommand {
                conversation,
                command_id,
                application_id,
                version,
                kind,
                name,
                arguments,
                target_id,
                files,
            } => self.act(&conversation, |conversation_id, reply| Command::RunCommand {
                conversation_id,
                command_id,
                application_id,
                version,
                kind,
                name,
                arguments,
                target_id,
                files,
                reply,
            }),
            Request::ModalSubmit {
                conversation,
                modal_id,
                application_id,
                custom_id,
                values,
            } => self.act(&conversation, |conversation_id, reply| Command::ModalSubmit {
                conversation_id,
                modal_id,
                application_id,
                custom_id,
                values,
                reply,
            }),
            Request::TranslateMessages { conversation, message_ids, to } => self.translate(conversation, message_ids, to),
            Request::Meetings { account } => self.meetings(account),
            Request::MeetingInvitees { conversation } => match self.ask(&conversation.account(), |reply| Command::MeetingInvitees {
                conversation_id: conversation.id, reply,
            }) {
                Ok(emails) => Response::MeetingInvitees { emails },
                Err(refused) => *refused,
            },
            Request::CreateMeeting { conversation, draft } => {
                let account = conversation.account();
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                match self.ask(&account, |reply| Command::CreateMeeting { conversation_id: conversation.id, draft, reply }) {
                    Ok((mut event, posted)) => {
                        clip_meeting(&mut event);
                        Response::MeetingCreated { event, posted }
                    }
                    Err(refused) => *refused,
                }
            },
            Request::MeetingTranscript { conversation, message_id } => match self.ask(&conversation.account(), |reply| Command::MeetingTranscript {
                conversation_id: conversation.id, message_id, reply,
            }) {
                Ok(text) => Response::MeetingTranscript { text },
                Err(refused) => *refused,
            },
            Request::MeetingRsvp { account, id, response, propose } => self.meeting_rsvp(account, id, response, propose),
            Request::PlaySound { sound } => {
                let known = settings::sound_word(&sound) && match sound.strip_prefix("custom:") {
                    Some(id) => self.hub.settings().custom_sound(id).is_some(),
                    None => true,
                };
                if !known {
                    return error(ErrorCode::NotFound, "no such sound");
                }
                self.hub.notify(crate::notify::Event::Play(sound));
                Response::Ok
            }
            Request::ReadBy { conversation, message_id } => {
                let account = conversation.account();
                if let Err(refused) = self.online(&account) {
                    return *refused;
                }
                let conversation_id = conversation.id.clone();
                match self.ask(&account, |reply| Command::ReadBy { conversation_id, message_id, reply }) {
                    Ok(readers) => Response::ReadBy { readers },
                    Err(refused) => *refused,
                }
            }
        }
    }
}

/// A Discord snowflake: digits only, short enough to be an id and not a URL.
/// Phone and email leave Discord only through this address, which we write ourselves.
const DISCORD_APP: &str = "https://discord.com/app";

fn scrub_gate(gate: &mut protocol::SpaceGate) {
    if gate.external != DISCORD_APP {
        gate.external.clear();
    }
    clip(&mut gate.description, 2_000);
    clip(&mut gate.reason, 300);
    gate.fields.truncate(5);
    for field in &mut gate.fields {
        clip(&mut field.label, 200);
        clip(&mut field.kind, 40);
        field.values.truncate(8);
        for value in &mut field.values {
            clip(value, 2_000);
        }
        field.choices.truncate(12);
        for choice in &mut field.choices {
            clip(choice, 200);
        }
    }
    gate.prompts.truncate(12);
    for prompt in &mut gate.prompts {
        clip(&mut prompt.label, 200);
        prompt.options.truncate(25);
        for option in &mut prompt.options {
            if !discovery_snowflake(&option.id) {
                option.id.clear();
            }
            clip(&mut option.label, 200);
        }
        prompt.options.retain(|option| !option.id.is_empty());
    }
}

fn discovery_snowflake(id: &str) -> bool {
    (1..=20).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_digit())
}

/// Keeps a meeting row inside the sizes the shell draws, and drops a join target that is not
/// `https://` or `http://`.
fn clip_meeting(event: &mut protocol::MeetingEvent) {
    clip(&mut event.id, 256);
    clip(&mut event.title, 200);
    clip(&mut event.organizer, 120);
    clip(&mut event.join_url, 1_024);
    clip(&mut event.conversation, 256);
    if event.start < 0 {
        event.start = 0;
    }
    if event.end < event.start {
        event.end = event.start;
    }
    if !event.join_url.starts_with("https://") && !event.join_url.starts_with("http://") {
        event.join_url.clear();
    }
    if event.title.is_empty() {
        event.title = "Meeting".to_owned();
    }
}

/// An invite link as the window may hold it: Telegram's link at the length a link is clipped to
/// elsewhere, a short title, and nothing huge from the network.
fn clip_invite(invite: &mut protocol::ChatInviteLink) {
    clip(&mut invite.link, 300);
    clip(&mut invite.title, 100);
}

/// One who asked to join, as the window may hold them.
fn clip_join_request(request: &mut protocol::JoinRequest) {
    clip(&mut request.user_id, 128);
    clip(&mut request.name, 100);
    clip(&mut request.handle, 64);
    clip(&mut request.about, 200);
}

/// Tiny, Discord, and Teams keep every account in the one item. A second sign-in is folded in
/// before anything is saved, so it does not replace an account already there. Other networks
/// still replace.
fn merged(network: Network, session: &str) -> Result<String, String> {
    let fold = match network {
        Network::Tiny => adapters::tiny::combine as fn(&str, &str) -> Result<String, String>,
        Network::Discord => adapters::discord::combine,
        Network::Teams => adapters::teams::combine,
        Network::Mattermost => adapters::mattermost::combine,
        _ => return Ok(session.to_owned()),
    };
    // A scratch directory has no keychain item to fold into. The session just signed in is the
    // whole session, which is what a test hands over.
    if !session::enabled() {
        return Ok(session.to_owned());
    }
    match session::read(network) {
        session::Stored::Absent => Ok(session.to_owned()),
        session::Stored::Unreadable(why) => {
            Err(format!("The session could not be read from {}: {why}", session::STORE))
        }
        session::Stored::Found(existing) => fold(&existing, session),
    }
}

/// Keeps the session a sign-in drawn by the shell ended with and starts its accounts, as
/// `Chat::sign_in` does with a helper's. Answers the accounts it started.
fn adopt(hub: &Arc<Hub>, adapters: &Adapters, network: Network, session: &str) -> Result<Vec<AccountKey>, String> {
    // Read and fold before stopping the adapters. A failed read leaves the signed-in server up.
    let session = merged(network, session)?;
    // Read before anything is saved or stopped: a session that names no account changes nothing.
    let signed_all = adapters::accounts(network, &session)?;
    // A scratch directory keeps no session. The account still starts there, for a test.
    if session::enabled() {
        session::save(network, &session)?;
    }
    lock(adapters).retain(|account, _| account.network != network);
    let mut started = Vec::new();
    for signed in signed_all {
        let account = AccountKey {
            network,
            account: signed.account,
        };
        hub.store().set_account(&account, &signed.name, "").map_err(|err| err.to_string())?;
        let adapter = adapters::start(account.clone(), &signed.session, hub.clone(), adapters::Follows::SignIn)?;
        lock(adapters).insert(account.clone(), adapter);
        started.push(account);
    }
    hub.changed(Change::Status);
    Ok(started)
}

/// One connection's requests, in turn. A frame that does not parse (a shell of another
/// version) and an answer too large for a frame are answered in words, not by hanging up. A
/// request that panics is answered `Internal` and the connection goes on: the panic is logged
/// by the hook, and the locks it poisoned are taken anyway (`hub::lock`).
fn serve_connection(chat: &Chat, mut stream: ChatStream) -> io::Result<()> {
    loop {
        let bytes = match read_frame_bytes(&mut stream) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == ErrorKind::UnexpectedEof => return Ok(()),
            Err(err) => return Err(err),
        };
        let answer = match serde_json::from_slice::<Request>(&bytes) {
            Ok(request) => {
                let handled = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| chat.handle(request)));
                handled.unwrap_or_else(|_| error(ErrorCode::Internal, "tinyclient hit a problem answering this. It has been noted."))
            }
            Err(err) => error(ErrorCode::Unsupported, format!("chatd does not understand this request; tinyclient and chatd may be different versions ({err})")),
        };
        match write_frame(&mut stream, &answer) {
            Err(err) if err.kind() == ErrorKind::InvalidData => {
                write_frame(&mut stream, &error(ErrorCode::TooLarge, "The answer was too large. Ask for a smaller page."))?
            }
            written => written?,
        }
    }
}

/// Maximum concurrent IPC connection threads served at once so stalled clients cannot
/// exhaust OS threads or stack memory.
const MAX_CONNECTIONS: usize = 64;

struct ConnectionPermits {
    active: Mutex<usize>,
    released: Condvar,
    limit: usize,
}

struct ConnectionPermit {
    permits: Arc<ConnectionPermits>,
}

impl ConnectionPermits {
    fn new(limit: usize) -> Arc<Self> {
        Arc::new(Self {
            active: Mutex::new(0),
            released: Condvar::new(),
            limit: limit.max(1),
        })
    }

    fn acquire(self: &Arc<Self>) -> ConnectionPermit {
        let mut active = lock(&self.active);
        while *active >= self.limit {
            active = self.released.wait(active).unwrap_or_else(PoisonError::into_inner);
        }
        *active += 1;
        ConnectionPermit { permits: Arc::clone(self) }
    }

    
#[cfg(test)]
    fn try_acquire(self: &Arc<Self>) -> Option<ConnectionPermit> {
        let mut active = lock(&self.active);
        if *active >= self.limit {
            return None;
        }
        *active += 1;
        Some(ConnectionPermit { permits: Arc::clone(self) })
    }

    #[cfg(test)]
    fn active_count(&self) -> usize {
        *lock(&self.active)
    }
}

impl Drop for ConnectionPermit {
    fn drop(&mut self) {
        let mut active = lock(&self.permits.active);
        *active = active.saturating_sub(1);
        self.permits.released.notify_one();
    }
}

/// What a sign-out tells the person about the network's answer to ending its session: the
/// adapter's words when it could not, a warning when it did not answer in time, and nothing
/// when the session ended or an adapter with nothing to end dropped the question.
fn sign_out_notice(answer: Result<Result<(), Refusal>, RecvTimeoutError>) -> String {
    match answer {
        Ok(Err(Refusal::Refused(words))) => words,
        Err(RecvTimeoutError::Timeout) => SIGN_OUT_UNANSWERED.to_owned(),
        Ok(Ok(())) | Ok(Err(Refusal::Unsupported)) | Err(RecvTimeoutError::Disconnected) => String::new(),
    }
}

/// Answers requests until the process is killed. A connection may send many requests, and a
/// slow one (a sign-in, a wait) holds up only its own connection. The sessions are read once
/// the socket is answering (`Chat::read_sessions`). Active connection threads are capped at
/// [`MAX_CONNECTIONS`]; a failed accept or thread spawn drops that one connection and goes on.
pub fn serve(listener: ChatListener, chat: Chat) -> io::Result<()> {
    let chat = Arc::new(chat);
    let _ = chat.this.set(Arc::downgrade(&chat));
    let _ = chat.transfer_chat.set(Arc::downgrade(&chat));
    crate::notify::start(chat.hub.clone(), Arc::downgrade(&chat));
    chat.arm_queue();
    Chat::read_sessions(&chat, Network::ALL.to_vec(), true);
    let permits = ConnectionPermits::new(MAX_CONNECTIONS);
    loop {
        let permit = permits.acquire();
        let stream = match listener.accept() {
            Ok(stream) => stream,
            Err(err) => {
                drop(permit);
                tracing::warn!("chatd: accept: {err}");
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }
        };
        let chat = chat.clone();
        // Authentication requests can exceed 1 MiB in debug builds as the request/status
        // contract and scripted wire grow. Leave headroom so sign-in returns a reply instead of aborting chatd.
        let stack = if cfg!(debug_assertions) { 4 * 1024 * 1024 } else { 1024 * 1024 };
        let spawned = std::thread::Builder::new().name("connection".into()).stack_size(stack).spawn(move || {
            let _permit = permit;
            if let Err(err) = serve_connection(&chat, stream) {
                tracing::warn!("chatd: connection: {err}");
            }
        });
        if let Err(err) = spawned {
            tracing::warn!("chatd: connection thread: {err}");
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

/// The name a file is sent under.
fn file_name(file: &protocol::OutgoingFile) -> String {
    if !file.name.is_empty() {
        return file.name.clone();
    }
    std::path::Path::new(&file.path).file_name().map_or_else(|| file.path.clone(), |name| name.to_string_lossy().into_owned())
}

/// What a file to be sent is, from its name: enough for the pending row to draw it.
fn kind_of(path: &str) -> MediaKind {
    let extension = std::path::Path::new(path).extension().map(|extension| extension.to_string_lossy().to_lowercase()).unwrap_or_default();
    match extension.as_str() {
        "png" | "jpg" | "jpeg" | "webp" => MediaKind::Image,
        "gif" => MediaKind::Gif,
        "mp4" | "mov" | "m4v" | "webm" => MediaKind::Video,
        "mp3" | "m4a" | "ogg" | "opus" | "wav" => MediaKind::Audio,
        _ => MediaKind::File,
    }
}

/// The files of an unsent message, to send again from where they were.
fn outgoing_files(message: &Message) -> Vec<protocol::OutgoingFile> {
    let ours = message.attachments.iter().filter(|attachment| attachment.file.id.starts_with("upload-"));
    ours.filter_map(|attachment| {
        Some(protocol::OutgoingFile {
            alt: String::new(),
            path: attachment.file.path.clone()?,
            name: attachment.name.clone(),
            spoiler: attachment.spoiler,
            as_file: false,
            original: false,
            view_once: attachment.view_once,
            media: None,
        })
    })
    .collect()
}

/// The card as the shell gets it: each value in its typed place, cut to its length. A line an
/// adapter still gives as a labelled `field` moves to its place when the label names one.
fn typed_profile(person: Person, mut about: About) -> Profile {
    let mut leftovers = Vec::new();
    for (label, value) in std::mem::take(&mut about.fields) {
        if label.is_empty() || value.is_empty() {
            continue;
        }
        let empty = |held: &String| held.is_empty();
        match label.to_lowercase().as_str() {
            "pronouns" if empty(&about.pronouns) => about.pronouns = value,
            "title" | "job title" if empty(&about.title) => about.title = value,
            "department" if empty(&about.department) => about.department = value,
            "nickname" if empty(&about.nickname) => about.nickname = value,
            "email" | "e-mail" => about.contacts.push(protocol::Contact { kind: protocol::ContactKind::Email, value, masked: false }),
            "phone" | "mobile" => about.contacts.push(protocol::Contact { kind: protocol::ContactKind::Phone, value, masked: true }),
            "roles" if about.roles.is_empty() => about.roles = value.split(", ").map(str::to_owned).collect(),
            // The handle is on the person already.
            "username" | "handle" if value.trim_start_matches('@') == person.handle.trim_start_matches('@') => {}
            _ => leftovers.push((label, value)),
        }
    }
    leftovers.truncate(protocol::PROFILE_FIELDS);
    for (label, value) in &mut leftovers {
        clip(label, 40);
        clip(value, 200);
    }
    for text in [&mut about.nickname, &mut about.pronouns, &mut about.title, &mut about.department, &mut about.office, &mut about.away] {
        clip(text, 200);
    }
    if let Some(manager) = &mut about.manager {
        clip(&mut manager.name, 100);
        clip(&mut manager.title, 120);
    }
    about.reports.truncate(10);
    for report in &mut about.reports {
        clip(&mut report.name, 100);
        clip(&mut report.title, 120);
    }
    clip(&mut about.bio, 1_000);
    clip(&mut about.note, 1_000);
    clip(&mut about.time_zone, 64);
    about.mutual_spaces.truncate(MUTUAL_SPACES);
    about.mutual_spaces.iter_mut().for_each(|title| clip(title, 100));
    about.mutual_space_items.truncate(MUTUAL_SPACES);
    for item in &mut about.mutual_space_items {
        clip(&mut item.name, 100);
        clip(&mut item.nickname, 100);
    }
    about.mutual_people.truncate(25);
    about.roles.retain(|role| !role.is_empty());
    about.roles.truncate(protocol::PROFILE_ROLES);
    about.roles.iter_mut().for_each(|role| clip(role, 100));
    about.role_ids.retain(|role| !role.is_empty());
    about.role_ids.truncate(100);
    about.role_ids.iter_mut().for_each(|role| clip(role, 32));
    about.contacts.truncate(protocol::PROFILE_CONTACTS);
    for contact in &mut about.contacts {
        clip(&mut contact.value, 200);
        // Phone numbers are never drawn in full until clicked, whoever the network is.
        contact.masked |= contact.kind == protocol::ContactKind::Phone;
    }
    about.badges.retain(|badge| !badge.name.trim().is_empty());
    about.badges.truncate(protocol::PROFILE_BADGES);
    for badge in &mut about.badges {
        clip(&mut badge.name, 64);
    }
    about.connections.retain(|c| !c.service.trim().is_empty() && !c.name.trim().is_empty());
    about.connections.truncate(protocol::PROFILE_CONNECTIONS);
    for conn in &mut about.connections {
        clip(&mut conn.service, 32);
        clip(&mut conn.name, 128);
        clip(&mut conn.url, 256);
    }
    clip(&mut about.server_tag, 16);
    let mut profile = Profile::of(person);
    profile.bio = about.bio;
    profile.mutual_spaces = about.mutual_spaces;
    profile.mutual_space_items = about.mutual_space_items;
    profile.mutual_people = about.mutual_people;
    profile.time_zone = about.time_zone;
    profile.utc_offset = about.utc_offset;
    profile.fields = leftovers;
    profile.since = about.since;
    profile.mutual_friends = about.mutual_friends;
    profile.accent = about.accent;
    profile.banner = about.banner;
    profile.nickname = about.nickname;
    profile.pronouns = about.pronouns;
    profile.title = about.title;
    profile.department = about.department;
    profile.office = about.office;
    profile.manager = about.manager;
    profile.reports = about.reports;
    profile.roles = about.roles;
    profile.role_ids = about.role_ids;
    profile.contacts = about.contacts;
    profile.mutual_total = about.mutual_total;
    profile.joined = about.joined;
    profile.friends_since = about.friends_since;
    profile.last_seen = about.last_seen;
    profile.status_until = about.status_until;
    profile.away = about.away;
    profile.away_until = about.away_until;
    profile.note = about.note;
    profile.warning = about.warning;
    profile.badges = about.badges;
    profile.connections = about.connections;
    profile.server_tag = about.server_tag;
    if let Some(avatar) = about.avatar {
        profile.person.avatar = Some(avatar);
    }
    profile.server_profile = about.server_profile;
    profile
}

/// Slack `{channel}:{ts}` and Teams `{channel};messageid={root}`, when neither part is itself
/// a thread id. A Discord id is a channel and is not derived.
fn derivable_thread(conversation: &Key) -> Option<(String, String)> {
    match conversation.network {
        Network::Slack => {
            let (channel, root) = conversation.id.split_once(':')?;
            if channel.is_empty() || root.is_empty() || root.contains(':') {
                return None;
            }
            Some((channel.to_owned(), root.to_owned()))
        }
        Network::Teams => {
            let (channel, root) = conversation.id.split_once(";messageid=")?;
            if channel.is_empty() || root.is_empty() || root.contains(";messageid=") {
                return None;
            }
            Some((channel.to_owned(), root.to_owned()))
        }
        // Mattermost's is the same as Slack's.
        Network::Mattermost => {
            let (channel, root) = conversation.id.split_once(':')?;
            if channel.is_empty() || root.is_empty() || root.contains(':') {
                return None;
            }
            Some((channel.to_owned(), root.to_owned()))
        }
        _ => None,
    }
}

/// The first non-empty line, cut to `most` characters with an ellipsis when it ran over.
fn first_line(text: &str, most: usize) -> String {
    let first = text.lines().map(str::trim).find(|line| !line.is_empty()).unwrap_or("");
    if first.chars().count() > most {
        format!("{}…", first.chars().take(most).collect::<String>().trim_end())
    } else {
        first.to_owned()
    }
}

/// A Discord thread name: whitespace flattened, at most 100 characters, never empty.
fn thread_name(text: &str) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let name: String = flat.chars().take(100).collect();
    let name = name.trim().to_owned();
    if name.is_empty() { "Thread".to_owned() } else { name }
}

/// The link the shell uses to decide a network is on the rail. A live connection wins. When the
/// adapter has not reported one, an account kept on screen (its session is unread, refused, or
/// still in the keychain) stays as offline instead of disappearing.
fn published_link(live: Link, kept: impl IntoIterator<Item = Link>) -> Link {
    if live != Link::SignedOut {
        return live;
    }
    if kept.into_iter().any(|link| link != Link::SignedOut) {
        Link::Offline
    } else {
        Link::SignedOut
    }
}

/// What `messages` answers when the account must not show its cache. Tree and Conversation
/// already refuse with NotFound. An empty Messages page would clear the open pane.
fn hidden_history() -> Response {
    error(ErrorCode::NotFound, "signed out")
}

/// The lab's signed-out-messages driver. A signed-out history read is a refusal, not an empty page.
pub fn prove_signed_out_messages() -> Result<(), String> {
    match hidden_history() {
        Response::Error { code, detail, .. } if code == ErrorCode::NotFound && detail.contains("signed out") => Ok(()),
        other => Err(format!("hidden history was {other:?}, not a signed-out refusal")),
    }
}

/// What Threads and Topics answer when the account must not show its cache. Tree already
/// refuses with NotFound. An empty Conversations page looks like a real empty list.
fn hidden_list() -> Response {
    error(ErrorCode::NotFound, "signed out")
}

/// The lab's signed-out-threads driver. A signed-out Threads/Topics read is a refusal, not an empty list.
pub fn prove_signed_out_threads() -> Result<(), String> {
    match hidden_list() {
        Response::Error { code, detail, .. } if code == ErrorCode::NotFound && detail.contains("signed out") => Ok(()),
        other => Err(format!("hidden list was {other:?}, not a signed-out refusal")),
    }
}

/// Whether a page opened around one message should ask the network. A full window that holds
/// the anchor usually should not. It should when a row is blank plaintext: an encrypted
/// message stored without the flag looks like that, and the cache cannot see it.
fn around_needs_catchup(older: bool, newer: bool, anchor_present: bool, blank: bool) -> bool {
    !older || !newer || !anchor_present || blank
}

/// `before` excludes that row. The cursor that still includes the last row of the open window
/// is the first stored message after it. At the tip there is no such message.
fn around_followup(successor: Option<&str>) -> Option<&str> {
    successor.filter(|id| !id.is_empty())
}

/// Cursors for a page scrolled up. `before` excludes that id, so the anchor is the page on
/// screen and the oldest row is the next older page. A blank window asks for the anchor even
/// when older rows are already cached. The same id is asked once. An empty oldest id is the anchor.
fn before_cursors<'a>(anchor: &'a str, oldest: Option<&'a str>, blank: bool, no_older: bool) -> Vec<&'a str> {
    let mut cursors = Vec::new();
    if blank {
        cursors.push(anchor);
    }
    if no_older {
        let edge = oldest.filter(|id| !id.is_empty()).unwrap_or(anchor);
        if !cursors.contains(&edge) {
            cursors.push(edge);
        }
    }
    cursors
}

/// A stored row with no words and no file. A captionless photo is empty text on purpose.
fn window_has_blank(messages: &[Message]) -> bool {
    messages.iter().any(|message| {
        message.seal == protocol::Seal::Plain && !message.deleted && message.attachments.is_empty() && message.text.trim().is_empty()
    })
}

/// The lab's before-blank driver. A blank scrolled page asks for the rows on screen.
/// A page of real words that already has older rows does not. The next older page still asks.
pub fn prove_before_blank() -> Result<(), &'static str> {
    let on_screen = before_cursors("anchor", Some("oldest"), true, false) == ["anchor"];
    let extend = before_cursors("anchor", Some("oldest"), false, true) == ["oldest"];
    let quiet = before_cursors("anchor", Some("oldest"), false, false).is_empty();
    if on_screen && extend && quiet {
        Ok(())
    } else {
        Err("a blank scrolled page would not be caught up")
    }
}

/// The lab's around-blank driver. A full window of blank rows still asks. A window of words does not.
pub fn prove_around_blank() -> Result<(), &'static str> {
    let asks = around_needs_catchup(true, true, true, true);
    let keeps = !around_needs_catchup(true, true, true, false);
    let photo = {
        let mut photo = Message::plain("m", "Ada", "", 1, false);
        photo.attachments.push(protocol::Attachment::new("pic", protocol::MediaFile::new("f", protocol::MediaKind::Image)));
        !window_has_blank(&[photo])
    };
    let blank = window_has_blank(&[Message::plain("m", "Ada", "", 1, false)]);
    if asks && keeps && photo && blank {
        Ok(())
    } else {
        Err("a full window of blank rows would not be caught up")
    }
}

/// A history catch-up. Anything else asked before the adapter exists is not replayed:
/// a call leave, a send, or a search has no one waiting on the stored page.
fn kept_without_adapter(command: &Command) -> bool {
    matches!(
        command,
        Command::Backfill(_) | Command::History { .. } | Command::HistoryAfter { .. } | Command::HistoryAround { .. }
    )
}

/// The lab's kept-backfill driver. A catch-up asked before the adapter exists is kept.
pub fn prove_kept_backfill() -> Result<(), &'static str> {
    if kept_without_adapter(&Command::Backfill("c".into())) && !kept_without_adapter(&Command::CallLeave("c".into())) {
        Ok(())
    } else {
        Err("a backfill before the adapter exists would be dropped")
    }
}

/// After a network's stored session did not start every account: gives a link to each stored
/// account that has none, so its cached chats still show. `Expired` when the session itself can't
/// be read, which only a new sign-in mends; else `Offline` with `why`.
fn mark_network_down(hub: &crate::hub::Hub, network: Network, session: &str, why: &str) {
    let Ok(rows) = hub.store().accounts() else {
        return;
    };
    let (link, said) = match adapters::accounts(network, session) {
        Ok(_) => (Link::Offline, why),
        Err(_) => (Link::Expired, adapters::UNUSABLE),
    };
    for row in rows.into_iter().filter(|row| row.key.network == network && hub.link(&row.key) == Link::SignedOut) {
        hub.set_link(&row.key, link, said);
    }
}

/// The lab's connect-keeps-offline driver. A session that can't be read keeps the cached accounts
/// and asks for a new sign-in.
pub fn prove_connect_keeps_offline() -> Result<(), String> {
    let hub = std::sync::Arc::new(crate::hub::Hub::new(
        crate::store::Store::open(std::path::Path::new(":memory:")).map_err(|err| err.to_string())?,
    ));
    let account = protocol::AccountKey {
        network: Network::Tiny,
        account: "11111111-1111-1111-1111-111111111111".into(),
    };
    hub.store()
        .set_account(&account, "Ada", "")
        .map_err(|err| err.to_string())?;
    mark_network_down(&hub, Network::Tiny, "not-json", "connect failed");
    match hub.link(&account) {
        Link::Expired => Ok(()),
        other => Err(format!("link was {other:?}, not Expired")),
    }
}

/// The lab's offline-queue driver. Text written while the account is offline is stored and
/// handed off in order when it connects. A file is refused. One older than a day fails instead
/// of going. A restart does not fail a young queued row, and does not send an old one.
pub fn prove_offline_queue() -> Result<(), String> {
    let mut store = Store::open(std::path::Path::new(":memory:")).map_err(|err| err.to_string())?;
    let account = AccountKey { network: Network::Discord, account: "ada".into() };
    store
        .upsert_conversation(&account, &crate::store::ConversationRow::new("general", ConversationKind::Channel, "general"))
        .map_err(|err| err.to_string())?;
    let chat = Arc::new(Chat::new(store));
    chat.arm_queue();
    let conversation = Key::new(&account, "general");
    chat.hub.set_link(&account, Link::Offline, "");
    let send = |id: &str, text: &str, with: Outgoing| {
        chat.handle(Request::Send {
            conversation: conversation.clone(),
            client_id: id.into(),
            text: text.into(),
            reply_to: None,
            with,
        })
    };
    let Response::Sent { message } = send("1", "one", Outgoing::default()) else {
        return Err("offline text was refused".into());
    };
    if !message.waiting || message.state != SendState::Pending {
        return Err("a queued send was marked on its way".into());
    }
    let Response::Sent { message } = send("2", "two", Outgoing::default()) else {
        return Err("the second offline text was refused".into());
    };
    if !message.waiting || message.text != "two" {
        return Err("the second offline text was not queued".into());
    }
    let files = send(
        "3",
        "pic",
        Outgoing {
            files: vec![protocol::OutgoingFile {
                alt: String::new(),
                path: "pic.png".into(),
                name: "pic.png".into(),
                spoiler: false,
                as_file: false,
                original: false,
                view_once: false,
                media: None,
            }],
            ..Outgoing::default()
        },
    );
    let Response::Error { code: ErrorCode::Offline, detail } = files else {
        return Err("a file send while offline was not refused".into());
    };
    if !detail.contains("Files") {
        return Err(detail);
    }
    if chat.hub.store().message(&conversation, "3").map_err(|err| err.to_string())?.is_some() {
        return Err("a file was stored offline".into());
    }
    let scheduled = send("4", "later", Outgoing { schedule: Some(1), ..Outgoing::default() });
    if !matches!(scheduled, Response::Error { code: ErrorCode::Offline, .. }) {
        return Err("a scheduled send while offline was stored".into());
    }
    let edit = chat.handle(Request::Edit {
        conversation: conversation.clone(),
        message_id: "1".into(),
        text: "no".into(),
        spans: Vec::new(),
        suppress_embeds: false,
        keep_attachments: None,
    });
    let react = chat.handle(Request::React {
        conversation: conversation.clone(),
        message_id: "1".into(),
        emoji: "👍".into(),
        on: true,
        burst: false,
    });
    let delete = chat.handle(Request::Delete { conversation: conversation.clone(), message_id: "1".into(), scope: protocol::DeleteScope::Everyone });
    if !matches!(edit, Response::Error { code: ErrorCode::Offline, .. })
        || !matches!(react, Response::Error { code: ErrorCode::Offline, .. })
        || !matches!(delete, Response::Error { code: ErrorCode::Offline, .. })
    {
        return Err("an edit, reaction, or delete was accepted offline".into());
    }
    let Response::Sent { message } = send("hold", "hold", Outgoing::default()) else {
        return Err("the cancellable send was refused".into());
    };
    if !message.waiting {
        return Err("the cancellable send was not queued".into());
    }
    let cancelled = chat.handle(Request::CancelSend { conversation: conversation.clone(), client_id: "hold".into() });
    if !matches!(cancelled, Response::Ok) {
        return Err("cancel of a queued send was refused".into());
    }
    if chat.hub.store().message(&conversation, "hold").map_err(|err| err.to_string())?.is_some() {
        return Err("a cancelled queued send was kept".into());
    }
    chat.hub.set_link(&account, Link::SignedOut, "");
    let signed_out = send("ghost", "ghost", Outgoing::default());
    if !matches!(signed_out, Response::Error { code: ErrorCode::Offline, .. }) {
        return Err("a signed-out send was stored".into());
    }
    chat.hub.set_link(&account, Link::Expired, "");
    let expired = send("expired", "expired", Outgoing::default());
    if !matches!(expired, Response::Error { code: ErrorCode::Offline, .. }) {
        return Err("an expired account stored a send".into());
    }
    chat.hub.set_link(&account, Link::Offline, "");
    let kept = chat.hub.store().message(&conversation, "1").map_err(|err| err.to_string())?.ok_or("queued text was dropped")?;
    let next = chat.hub.store().message(&conversation, "2").map_err(|err| err.to_string())?.ok_or("second queued text was dropped")?;
    if kept.text != "one" || next.text != "two" || kept.sent > next.sent {
        return Err("the queue lost the order they were written".into());
    }
    for n in 3..=32 {
        let Response::Sent { message } = send(&n.to_string(), "more", Outgoing::default()) else {
            return Err(format!("queue slot {n} was refused"));
        };
        if !message.waiting {
            return Err(format!("queue slot {n} was marked on its way"));
        }
    }
    let over = send("33", "more", Outgoing::default());
    if !matches!(over, Response::Error { code: ErrorCode::Refused, .. }) {
        return Err("the queue grew past 32".into());
    }
    if chat.hub.store().message(&conversation, "33").map_err(|err| err.to_string())?.is_some() {
        return Err("the refused extra was stored".into());
    }
    let mut late = chat.hub.store().message(&conversation, "1").map_err(|err| err.to_string())?.ok_or("missing late row")?;
    late.sent = now() - QUEUE_AGE - 120;
    chat.hub.store().ingest(&conversation, &late, false).map_err(|err| err.to_string())?;
    let mut young = chat.hub.store().message(&conversation, "2").map_err(|err| err.to_string())?.ok_or("missing young row")?;
    young.sent = now() - 90;
    chat.hub.store().ingest(&conversation, &young, false).map_err(|err| err.to_string())?;
    chat.hub.store().fail_pending(i64::MAX, "restart").map_err(|err| err.to_string())?;
    let still = chat.hub.store().message(&conversation, "1").map_err(|err| err.to_string())?.ok_or("restart dropped the queue")?;
    if !still.waiting || still.state != SendState::Pending {
        return Err("a restart failed a queued send".into());
    }
    let _ = chat.handle(Request::Messages { conversation: conversation.clone(), page: Page::Newest, limit: 50 });
    let late = chat.hub.store().message(&conversation, "1").map_err(|err| err.to_string())?.ok_or("the late row vanished")?;
    let young = chat.hub.store().message(&conversation, "2").map_err(|err| err.to_string())?.ok_or("the young row vanished")?;
    if late.waiting || !matches!(late.state, SendState::Failed { reason } if reason == QUEUE_LATE) {
        return Err("a day-old queued send was not failed".into());
    }
    if !young.waiting || young.state != SendState::Pending {
        return Err("a queued send younger than a day was failed while still offline".into());
    }
    let queued = chat.hub.store().queued(&account).map_err(|err| err.to_string())?;
    if queued.first().map(|(_, message)| message.id.as_str()) != Some("2") {
        return Err("the oldest queued send was not first".into());
    }
    let mut previous = 0;
    for (_, message) in &queued {
        if message.sent < previous {
            return Err("the queue lost the order they were written".into());
        }
        previous = message.sent;
    }
    let handed = now();
    chat.hub.set_link(&account, Link::Connected, "");
    let late = chat.hub.store().message(&conversation, "1").map_err(|err| err.to_string())?.ok_or("the late row vanished on connect")?;
    let young = chat.hub.store().message(&conversation, "2").map_err(|err| err.to_string())?.ok_or("the young row vanished on connect")?;
    let third = chat.hub.store().message(&conversation, "3").map_err(|err| err.to_string())?.ok_or("a later queued send vanished")?;
    if late.waiting || late.sent >= handed || !matches!(late.state, SendState::Failed { .. }) {
        return Err("a day-old send went when the link returned".into());
    }
    if young.waiting || young.state != SendState::Pending || young.sent < handed || young.text != "two" {
        return Err("a young queued send was not handed off".into());
    }
    if third.waiting || third.state != SendState::Pending || third.sent < handed {
        return Err("a later queued send was not handed off".into());
    }
    Ok(())
}

/// The lab's space-mark-all-read driver. Reading one Space out leaves every other Space's and
/// every direct row's badge alone, and a frame from an older peer without the Space still
/// reads the whole Inbox.
pub fn prove_space_mark_all_read() -> Result<(), String> {
    match serde_json::from_value::<Request>(serde_json::json!({"op": "mark_all_read"})) {
        Ok(Request::MarkAllRead { network: None, space: None, folder: None }) => {}
        _ => return Err("an older frame without a Space did not read".into()),
    }
    let mut store = Store::open(std::path::Path::new(":memory:")).map_err(|err| err.to_string())?;
    let account = AccountKey { network: Network::Discord, account: "ada".into() };
    let mut room = crate::store::ConversationRow::new("general", ConversationKind::Channel, "general");
    room.space = Some("4000".into());
    store.upsert_conversation(&account, &room).map_err(|err| err.to_string())?;
    store
        .upsert_conversation(&account, &crate::store::ConversationRow::new("elsewhere", ConversationKind::Channel, "elsewhere"))
        .map_err(|err| err.to_string())?;
    let general = Key::new(&account, "general");
    let elsewhere = Key::new(&account, "elsewhere");
    store.ingest(&general, &Message::plain("8", "mara", "for this space", 10, false), true).map_err(|err| err.to_string())?;
    store.ingest(&elsewhere, &Message::plain("9", "mara", "for another", 20, false), true).map_err(|err| err.to_string())?;
    let chat = Arc::new(Chat::new(store));
    let read = chat.handle(Request::MarkAllRead { network: Some(Network::Discord), space: Some(Key::new(&account, "4000")), folder: None });
    if !matches!(read, Response::Ok) {
        return Err(format!("the space-scoped read was refused: {read:?}"));
    }
    let row = |chat: &Chat, key: &Key| -> Result<Conversation, String> {
        chat.hub.store().conversation(key).map_err(|err| err.to_string())?.ok_or_else(|| "the row vanished".into())
    };
    if row(&chat, &general)?.unread != 0 {
        return Err("a conversation of the Space kept its badge".into());
    }
    if row(&chat, &elsewhere)?.unread != 1 {
        return Err("another Space's badge was cleared".into());
    }
    Ok(())
}

/// Who we are on this conversation's account for a pending outgoing row: a prior message of
/// ours in this chat when one names us (per-chat nick/avatar), else the cached self person.
/// Never the account or workspace label. "You" only while nothing of us is cached.
fn pending_self_sender(store: &Store, conversation: &Key) -> Sender {
    let account = conversation.account();
    let row = match store.accounts() {
        Ok(rows) => rows.into_iter().find(|row| row.key == account),
        Err(_) => None,
    };
    let Some(row) = row.filter(|row| !row.me.is_empty()) else {
        return Sender { name: "You".into(), ..Sender::default() };
    };
    let me = row.me.clone();
    let contextual = store.recent_own_sender(conversation, &me).ok().flatten();
    let person = store.person(&Key::new(&account, &me)).ok().flatten();
    let name = contextual
        .as_ref()
        .map(|sender| sender.name.as_str())
        .filter(|name| !name.is_empty() && *name != "You")
        .or_else(|| person.as_ref().map(|person| person.name.as_str()).filter(|name| !name.is_empty()))
        .unwrap_or("You")
        .to_owned();
    let avatar = contextual
        .and_then(|sender| sender.avatar)
        .or_else(|| person.and_then(|person| person.avatar))
        .or(row.avatar);
    Sender { id: me, name, avatar, bot: false, ..Sender::default() }
}

/// Seeds one account's self person with a picture already on the media row.
fn seed_self(
    store: &mut Store,
    account: &AccountKey,
    label: &str,
    me: &str,
    name: &str,
    avatar_id: &str,
) -> Result<(), String> {
    store.set_account(account, label, me).map_err(|err| err.to_string())?;
    let avatar = MediaFile::new(avatar_id, MediaKind::Avatar);
    store
        .register_media(account, &[(avatar.clone(), format!("https://cdn.example/{avatar_id}.png"))])
        .map_err(|err| err.to_string())?;
    store
        .upsert_people(
            account,
            &[crate::store::PersonRow {
                id: me.to_owned(),
                name: name.to_owned(),
                handle: String::new(),
                avatar: Some(avatar_id.to_owned()),
                bot: false,
                status: String::new(),
                link: String::new(),
            }],
        )
        .map_err(|err| err.to_string())?;
    Ok(())
}

/// The lab's pending-message-identity driver. A pending Send names the cached self sender for
/// that conversation's account before any network acknowledgement, keeps accounts isolated, and
/// falls back safely when nothing of us is cached.
pub fn prove_pending_message_identity() -> Result<(), String> {
    let mut store = Store::open(std::path::Path::new(":memory:")).map_err(|err| err.to_string())?;
    let first = AccountKey { network: Network::Discord, account: "acct-a".into() };
    let second = AccountKey { network: Network::Discord, account: "acct-b".into() };
    let same_id = AccountKey { network: Network::Slack, account: "TWORKSPACE".into() };
    let other_net = AccountKey { network: Network::Slack, account: "TOTHER".into() };
    seed_self(&mut store, &first, "Moss Server", "user-1", "Ada Vale", "ava-ada")?;
    seed_self(&mut store, &second, "Fern Server", "user-1", "Bea Vale", "ava-bea")?;
    seed_self(&mut store, &same_id, "Harbor Labs", "U04ME", "Ada Harbor", "ava-harbor")?;
    seed_self(&mut store, &other_net, "Fernhill", "U04ME", "Ada Fern", "ava-fern")?;
    store
        .upsert_conversation(&first, &crate::store::ConversationRow::new("c-a", ConversationKind::Channel, "general"))
        .map_err(|err| err.to_string())?;
    store
        .upsert_conversation(&second, &crate::store::ConversationRow::new("c-b", ConversationKind::Channel, "general"))
        .map_err(|err| err.to_string())?;
    store
        .upsert_conversation(&same_id, &crate::store::ConversationRow::new("C0GEN", ConversationKind::Channel, "general"))
        .map_err(|err| err.to_string())?;
    store
        .upsert_conversation(&other_net, &crate::store::ConversationRow::new("C0GEN", ConversationKind::Channel, "general"))
        .map_err(|err| err.to_string())?;

    let nick_chat = Key::new(&first, "c-a");
    let mut prior = Message::plain("prior-1", "Ada Nick", "earlier", 1_700_000_000, true);
    prior.sender.id = "user-1".into();
    prior.sender.avatar = Some(MediaFile::new("ava-nick", MediaKind::Avatar));
    store.ingest(&nick_chat, &prior, false).map_err(|err| err.to_string())?;
    store.register_media(&first, &[(MediaFile::new("ava-nick", MediaKind::Avatar), "https://cdn.example/nick.png".into())])
        .map_err(|err| err.to_string())?;
    let fixture_dir = support_dir().join("pending-message-identity");
    std::fs::create_dir_all(&fixture_dir).map_err(|err| err.to_string())?;
    let nick_path = fixture_dir.join("nick.png");
    std::fs::write(&nick_path, vec![0u8; 321]).map_err(|err| err.to_string())?;
    let nick_path = nick_path.to_string_lossy().into_owned();
    store.media_landed(&first, "ava-nick", &nick_path, 321, now()).map_err(|err| err.to_string())?;

    let from_nick = pending_self_sender(&store, &nick_chat);
    if from_nick.id != "user-1" || from_nick.name != "Ada Nick" {
        return Err(format!("context sender was {from_nick:?}, not Ada Nick"));
    }
    if from_nick.avatar.as_ref().map(|file| file.id.as_str()) != Some("ava-nick") {
        return Err(format!("context avatar was {:?}, not ava-nick", from_nick.avatar));
    }
    if from_nick.avatar.as_ref().and_then(|file| file.path.as_deref()) != Some(nick_path.as_str()) {
        return Err("context avatar lost its already-landed local path".into());
    }

    let from_person = pending_self_sender(&store, &Key::new(&second, "c-b"));
    if from_person.id != "user-1" || from_person.name != "Bea Vale" || from_person.name.contains("Fern") {
        return Err(format!("second account sender was {from_person:?}; used workspace label or first account"));
    }
    if from_person.avatar.as_ref().map(|file| file.id.as_str()) != Some("ava-bea") {
        return Err(format!("second account avatar was {:?}, not ava-bea", from_person.avatar));
    }

    let harbor = pending_self_sender(&store, &Key::new(&same_id, "C0GEN"));
    let fern = pending_self_sender(&store, &Key::new(&other_net, "C0GEN"));
    if harbor.name != "Ada Harbor" || fern.name != "Ada Fern" || harbor.avatar == fern.avatar {
        return Err(format!("same own id across accounts leaked: {harbor:?} / {fern:?}"));
    }
    if harbor.name == "Harbor Labs" || fern.name == "Fernhill" {
        return Err(format!("workspace label used as author: {harbor:?} / {fern:?}"));
    }

    let unknown = AccountKey { network: Network::Teams, account: "lonely".into() };
    store.set_account(&unknown, "Tenant Label", "").map_err(|err| err.to_string())?;
    store
        .upsert_conversation(&unknown, &crate::store::ConversationRow::new("chat", ConversationKind::Direct, "Notes"))
        .map_err(|err| err.to_string())?;
    let fallback = pending_self_sender(&store, &Key::new(&unknown, "chat"));
    if fallback.id != "" || fallback.name != "You" || fallback.avatar.is_some() {
        return Err(format!("unknown profile fallback was {fallback:?}, not You"));
    }

    // The shared Send constructor fills the same sender before any acknowledgement.
    let chat = Chat::new(store);
    let pending = chat.new_message(&nick_chat, "client-pending".into(), "on it".into(), None, &Outgoing::default());
    if pending.client_id.as_deref() != Some("client-pending") {
        return Err(format!("pending client_id was {:?}", pending.client_id));
    }
    if pending.sender != from_nick || pending.shown_sender() != "Ada Nick" {
        return Err(format!(
            "new_message sender was {:?} (shown {}), expected {from_nick:?}",
            pending.sender,
            pending.shown_sender()
        ));
    }
    Ok(())
}

/// The lab's edit-history driver. An edited message keeps the time the network gave it.
/// A live edit does not store the words it replaced. A wording the network itself kept is
/// answered by `Revisions`.
pub fn prove_edit_history() -> Result<(), String> {
    let mut store = Store::open(std::path::Path::new(":memory:")).map_err(|err| err.to_string())?;
    let account = AccountKey { network: Network::Signal, account: "me".into() };
    store
        .upsert_conversation(&account, &crate::store::ConversationRow::new("chat", ConversationKind::Direct, "Ada"))
        .map_err(|err| err.to_string())?;
    let key = Key::new(&account, "chat");
    let mut message = Message::plain("m1", "Ada", "revised", 1_700_000_100, false);
    message.edited = true;
    message.edited_at = Some(1_700_000_200);
    store.ingest(&key, &message, false).map_err(|err| err.to_string())?;
    message.text = "revised again".into();
    message.edited_at = Some(1_700_000_300);
    store.ingest(&key, &message, false).map_err(|err| err.to_string())?;
    if !store.revisions(&key, "m1").map_err(|err| err.to_string())?.is_empty() {
        return Err("a live edit stored text the sender replaced".into());
    }
    store.note_revision(&key, "m1", "original", 1_700_000_000).map_err(|err| err.to_string())?;
    let chat = Chat::new(store);
    // A scratch directory shows seeded rows. A normal test process does not, until the account is connected.
    chat.hub.set_link(&account, Link::Connected, "");
    let shown = chat
        .hub
        .store()
        .message(&key, "m1")
        .map_err(|err| err.to_string())?
        .ok_or("the edited message was not stored")?;
    if shown.text != "revised again" || shown.edited_at != Some(1_700_000_300) || !shown.edited {
        return Err("the edited message lost its time".into());
    }
    match chat.handle(Request::Revisions { conversation: key, message_id: "m1".into() }) {
        Response::Revisions { revisions, .. }
            if revisions.len() == 1 && revisions[0].text == "original" && revisions[0].at == 1_700_000_000 =>
        {
            Ok(())
        }
        Response::Revisions { .. } => Err("revisions did not answer the earlier text".into()),
        _ => Err("revisions was not answered".into()),
    }
}

// ---------------------------------------------------------------------------------------------
// The device transfer's way into the rest of chatd.

/// What `crate::transfer` needs of chatd: the store, the keychain's sessions, the adapters, the
/// Tiny encryption devices, the owner approval. Nothing here hands a secret to the shell.
pub(crate) struct TransferHost {
    hub: Arc<Hub>,
    adapters: Adapters,
    chat: Arc<OnceLock<Weak<Chat>>>,
}

impl TransferHost {
    fn chat(&self) -> Option<Arc<Chat>> {
        self.chat.get().and_then(Weak::upgrade)
    }

    fn tiny_session(&self) -> Option<String> {
        match session::read(Network::Tiny) {
            session::Stored::Found(session) => Some(session),
            _ => None,
        }
    }

    fn saved(&self, account: &crate::transfer::TinyAccount) -> Result<adapters::tiny::Saved, String> {
        self.tiny_session()
            .and_then(|session| adapters::tiny::transfer_saved(&session, &account.origin, &account.user_id))
            .ok_or_else(|| "That Tiny server is no longer signed in here.".to_owned())
    }
}

impl crate::transfer::Host for TransferHost {
    fn support_dir(&self) -> PathBuf {
        support_dir()
    }

    fn device_label(&self) -> String {
        let host = std::env::var("COMPUTERNAME").or_else(|_| std::env::var("HOSTNAME")).unwrap_or_default();
        let host: String = host.chars().filter(|c| !c.is_control()).take(40).collect();
        if host.is_empty() {
            "tinyclient".to_owned()
        } else {
            format!("tinyclient on {host}")
        }
    }

    fn os(&self) -> String {
        match std::env::consts::OS {
            "windows" => "Windows",
            "macos" => "macOS",
            "linux" => "Linux",
            "ios" => "iOS",
            "android" => "Android",
            other => other,
        }
        .to_owned()
    }

    fn mobile(&self) -> bool {
        cfg!(any(target_os = "ios", target_os = "android"))
    }

    fn settings(&self) -> Vec<settings::Setting> {
        self.hub.store().all_stored_settings().unwrap_or_default()
    }

    fn set_setting(&self, scope: &str, key: &str, value: &str) -> Result<(), String> {
        if let Some(chat) = self.chat() {
            // Through `Chat::set`, so whatever reads the setting takes it up now.
            return match chat.set(scope.to_owned(), key.to_owned(), Some(value.to_owned())) {
                Response::Error { detail, .. } => Err(detail),
                _ => Ok(()),
            };
        }
        if !settings::valid(scope, key, value) {
            return Err(format!("{key} cannot be {value:?} here"));
        }
        self.hub.set_setting(scope, key, Some(value.to_owned())).map_err(|err| err.to_string())
    }

    fn starred(&self) -> Vec<Key> {
        self.hub.store().starred_conversations().unwrap_or_default()
    }

    fn collapsed(&self) -> Vec<(Key, String)> {
        self.hub.store().collapsed_groups().unwrap_or_default()
    }

    fn apply_curation(&self, starred: &[Key], collapsed: &[(Key, String)]) -> usize {
        let changed = {
            let mut store = self.hub.store();
            store.set_starred_keys(starred).unwrap_or(0) + store.set_collapsed_groups(collapsed).unwrap_or(0)
        };
        if changed > 0 {
            self.hub.changed(Change::Status);
        }
        changed
    }

    fn tiny_accounts(&self) -> Vec<crate::transfer::TinyAccount> {
        let Some(session) = self.tiny_session() else {
            return Vec::new();
        };
        adapters::tiny::transfer_rows(&session)
            .into_iter()
            .map(|row| crate::transfer::TinyAccount {
                origin: row.origin,
                user_id: row.user_id,
                token: e2ee::transfer::SecretString::new(row.token),
                display_name: row.display_name,
                role: row.role,
                e2ee: row.e2ee,
            })
            .collect()
    }

    fn network_accounts(&self) -> Vec<crate::transfer::NetworkAccount> {
        let mut found = Vec::new();
        for network in Network::ALL {
            if network == Network::Tiny {
                continue;
            }
            let session::Stored::Found(session) = session::read(network) else {
                continue;
            };
            found.extend(crate::transfer::own_sessions(network, &session));
        }
        found
    }

    fn adopt(&self, network: Network, session: &str) -> Result<Vec<AccountKey>, String> {
        adopt(&self.hub, &self.adapters, network, session)
    }

    fn retire(&self, account: &AccountKey, how: crate::transfer::Retire) {
        let Some(chat) = self.chat() else {
            return;
        };
        match how {
            crate::transfer::Retire::SignOut => {
                let _ = chat.sign_out(account.clone(), true);
            }
            crate::transfer::Retire::ForgetLocally => chat.forget_locally(account),
        }
    }

    fn approve(&self, reason: &str, cancelled: &dyn Fn() -> bool) -> Result<(), String> {
        adapters::tiny::e2ee::approve_owner(reason, cancelled)
    }

    fn tiny_new_device(&self, user_id: &str) -> Result<crate::transfer::NewTinyDevice, String> {
        let (secrets, device_id, signature_key, key_packages, last_resort) = adapters::tiny::e2ee::transfer_new_device(user_id)?;
        Ok(crate::transfer::NewTinyDevice { device_id, signature_key, secrets: Some(secrets), key_packages, last_resort })
    }

    fn tiny_cross_sign(&self, account: &crate::transfer::TinyAccount, device_id: &str, signature_key: &[u8]) -> Result<crate::transfer::CrossSigned, String> {
        let saved = self.saved(account)?;
        let (signature, signer) = adapters::tiny::e2ee::transfer_cross_sign(&saved, device_id, signature_key)?;
        Ok(crate::transfer::CrossSigned { signature, signer })
    }

    fn tiny_pack_history(
        &self,
        account: &crate::transfer::TinyAccount,
        scope: e2ee::link::Scope,
        link_id: &[u8],
        out: &std::path::Path,
    ) -> Result<crate::transfer::PackedHistory, String> {
        let saved = self.saved(account)?;
        let (key, summary, public_trust) = adapters::tiny::e2ee::transfer_pack(&saved, scope, link_id, out)?;
        Ok(crate::transfer::PackedHistory {
            key: e2ee::Zeroizing::new(*key.as_bytes()),
            bytes: summary.bytes,
            sha256: summary.sha256,
            chunks: summary.chunks,
            public_trust,
        })
    }

    fn tiny_merge_history(
        &self,
        saved: &str,
        key: &[u8; 32],
        link_id: &[u8],
        archive: &std::path::Path,
        signer: &e2ee::link::ApproveSigner,
    ) -> Result<u64, String> {
        let saved = adapters::tiny::parse(saved)?;
        adapters::tiny::e2ee::transfer_merge(&saved, &e2ee::archive::ArchiveKey::from_bytes(*key), link_id, archive, signer)
    }

    fn tiny_retire_device(&self, account: &crate::transfer::TinyAccount) {
        if let Ok(saved) = self.saved(account) {
            adapters::tiny::e2ee::transfer_revoke_self(&saved);
        }
    }

    fn tiny_new_sibling(&self, account: &crate::transfer::TinyAccount) {
        if let Ok(saved) = self.saved(account) {
            adapters::tiny::e2ee::transfer_sibling(&saved);
        }
    }

    fn tiny_verified(&self, user_id: &str) -> std::collections::BTreeMap<String, String> {
        crate::verified::all(&AccountKey { network: Network::Tiny, account: user_id.to_owned() })
    }

    fn tiny_merge_verified(&self, user_id: &str, verified: &std::collections::BTreeMap<String, String>) -> usize {
        crate::verified::merge(&AccountKey { network: Network::Tiny, account: user_id.to_owned() }, verified).unwrap_or(0)
    }

    fn telegram_export_token(&self) -> Result<Option<Vec<u8>>, String> {
        let Some(chat) = self.chat() else {
            return Ok(None);
        };
        // The QR way of an ordinary sign-in: once the other device accepts its token, that
        // sign-in finishes (or asks for the two-step password) on its own.
        if let Response::Error { detail, .. } = chat.sign_in_step(Network::Telegram, None, None) {
            return Err(detail);
        }
        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline {
            if let Some(token) = adapters::telegram::signin::qr_token() {
                return Ok(Some(token));
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        Ok(None)
    }

    fn telegram_accept_token(&self, account: &AccountKey, token: &[u8]) -> Result<e2ee::transfer::TelegramHandoffOutcome, String> {
        let (reply, answer) = channel();
        let sent = lock(&self.adapters)
            .get(account)
            .map(|adapter| adapter.command(Command::TelegramAcceptLoginToken { token: token.to_vec(), reply }));
        if sent.is_none() {
            tracing::warn!("chatd: transfer: Telegram is not running here, so the new device signs in on its own");
            return Ok(e2ee::transfer::TelegramHandoffOutcome::Fallback);
        }
        Ok(match answer.recv_timeout(Duration::from_secs(30)) {
            Ok(Ok(false)) => e2ee::transfer::TelegramHandoffOutcome::Accepted,
            // Accepted, but the new device's sign-in stops at the two-step password.
            Ok(Ok(true)) => e2ee::transfer::TelegramHandoffOutcome::Needs2fa,
            Ok(Err(why)) => {
                tracing::warn!("chatd: transfer: Telegram refused the new device's login token: {why:?}");
                e2ee::transfer::TelegramHandoffOutcome::Fallback
            }
            Err(_) => {
                tracing::warn!("chatd: transfer: Telegram did not answer about the new device's login token in 30s");
                e2ee::transfer::TelegramHandoffOutcome::Fallback
            }
        })
    }
}


#[cfg(test)]
mod tests {
    use super::published_link;
    use crate::adapters::Command;
    use crate::store::{ConversationRow, PersonRow, Store};
    use protocol::{AccountKey, ConversationKind, Key, Link, MediaFile, MediaKind, Message, Network, Outgoing};

    #[test]
    fn a_missing_error_names_the_call() {
        let words = super::response_detail(&protocol::Response::Ok);
        assert!(words.starts_with("Couldn't place that call"), "{words}");
        assert!(!words.contains("That didn't work"), "{words}");
    }

    #[test]
    fn a_row_carries_the_join_requests_chatd_keeps_live() {
        let chat = super::Chat::new(Store::open(std::path::Path::new(":memory:")).unwrap());
        let account = AccountKey { network: Network::Telegram, account: "7001".into() };
        let crew = Key::new(&account, "g8001");
        let row = || chat.row(protocol::Conversation::new(crew.clone(), ConversationKind::Group, "Trail crew"));
        assert_eq!(row().pending_requests, 0);
        chat.hub.set_pending_requests(crew.clone(), 2);
        let waiting = row();
        assert_eq!((waiting.pending_requests, waiting.badge()), (2, protocol::Badge::Count(2)));
        // The same count again is no change, and none left takes the number off.
        chat.hub.set_pending_requests(crew.clone(), 2);
        chat.hub.set_pending_requests(crew.clone(), 0);
        assert_eq!((row().pending_requests, row().badge()), (0, protocol::Badge::None));
        // What an account's link drops is forgotten with it.
        chat.hub.set_pending_requests(crew.clone(), 1);
        chat.hub.forget_live(&account);
        assert_eq!(row().pending_requests, 0);
    }

    #[test]
    fn an_invite_link_and_a_join_request_are_cut_to_what_the_window_may_hold() {
        let mut invite = protocol::ChatInviteLink { link: "l".repeat(400), title: "t".repeat(150), ..Default::default() };
        super::clip_invite(&mut invite);
        assert_eq!((invite.link.chars().count(), invite.title.chars().count()), (300, 100));
        let mut request = protocol::JoinRequest {
            user_id: "u".repeat(200),
            name: "n".repeat(150),
            handle: "h".repeat(80),
            about: "a".repeat(300),
            date: 0,
        };
        super::clip_join_request(&mut request);
        let lengths = (request.user_id.chars().count(), request.name.chars().count(), request.handle.chars().count(), request.about.chars().count());
        assert_eq!(lengths, (128, 100, 64, 200));
    }

    #[test]
    fn a_sign_out_says_when_the_network_did_not_answer_in_time() {
        use super::{RecvTimeoutError, Refusal, SIGN_OUT_UNANSWERED, sign_out_notice};
        // The adapter had the five seconds and said nothing: it may not have ended the session.
        assert_eq!(sign_out_notice(Err(RecvTimeoutError::Timeout)), SIGN_OUT_UNANSWERED);
        // It could not: its own words, which say where on the phone to look.
        assert_eq!(sign_out_notice(Ok(Err(Refusal::Refused("Remove it there.".into())))), "Remove it there.");
        // It ended the session; it has nothing to end and dropped the question; it does not do this.
        assert_eq!(sign_out_notice(Ok(Ok(()))), "");
        assert_eq!(sign_out_notice(Err(RecvTimeoutError::Disconnected)), "");
        assert_eq!(sign_out_notice(Ok(Err(Refusal::Unsupported))), "");
    }

    #[test]
    fn a_pending_message_names_the_cached_self_sender_before_any_ack() {
        assert_eq!(super::prove_pending_message_identity(), Ok(()));
    }

    #[test]
    fn an_edited_message_answers_its_time_and_only_a_noted_earlier_wording() {
        assert_eq!(super::prove_edit_history(), Ok(()));
    }

    #[test]
    fn a_pending_sender_prefers_this_chat_then_the_person_and_never_the_account_label() {
        let mut store = Store::open(std::path::Path::new(":memory:")).unwrap();
        let account = AccountKey { network: Network::Tiny, account: "night".into() };
        store.set_account(&account, "Night Shift", "me-1").unwrap();
        store
            .register_media(&account, &[(MediaFile::new("face", MediaKind::Avatar), "https://cdn.example/face.png".into())])
            .unwrap();
        store
            .upsert_people(
                &account,
                &[PersonRow {
                    id: "me-1".into(),
                    name: "Robin Vale".into(),
                    handle: String::new(),
                    avatar: Some("face".into()),
                    bot: false,
                    status: String::new(),
                    link: String::new(),
                }],
            )
            .unwrap();
        store
            .upsert_conversation(&account, &ConversationRow::new("room", ConversationKind::Channel, "ops"))
            .unwrap();
        let room = Key::new(&account, "room");
        let person = super::pending_self_sender(&store, &room);
        assert_eq!((person.id.as_str(), person.name.as_str()), ("me-1", "Robin Vale"));
        assert_eq!(person.avatar.as_ref().map(|file| file.id.as_str()), Some("face"));

        let mut prior = Message::plain("p1", "Ops Nick", "hi", 10, true);
        prior.sender.id = "me-1".into();
        store.ingest(&room, &prior, false).unwrap();
        let nick = super::pending_self_sender(&store, &room);
        assert_eq!(nick.name, "Ops Nick");

        let chat = super::Chat::new(store);
        let pending = chat.new_message(&room, "c1".into(), "going".into(), None, &Outgoing::default());
        assert_eq!(pending.sender.name, "Ops Nick");
        assert_eq!(pending.sender.id, "me-1");
        assert_eq!(pending.shown_sender(), "Ops Nick");
        assert_ne!(pending.sender.name, "Night Shift");
    }

    #[test]
    fn a_tiny_pending_sender_is_found_by_the_user_id_and_never_by_the_email() {
        let mut store = Store::open(std::path::Path::new(":memory:")).unwrap();
        // A Tiny account is keyed by the user id, and its own rows name that id as the sender.
        let account = AccountKey { network: Network::Tiny, account: "user-1".into() };
        store.set_account(&account, "tiny.example", "user-1").unwrap();
        store
            .upsert_conversation(&account, &ConversationRow::new("direct", ConversationKind::Direct, "Bea"))
            .unwrap();
        let direct = Key::new(&account, "direct");
        let mut earlier = Message::plain("m1", "Ada Vale", "hi", 10, true);
        earlier.sender.id = "user-1".into();
        store.ingest(&direct, &earlier, false).unwrap();
        let found = super::pending_self_sender(&store, &direct);
        assert_eq!((found.id.as_str(), found.name.as_str()), ("user-1", "Ada Vale"));

        // With the email stored as the account's own id nothing matches: the row read "You".
        store.set_account(&account, "tiny.example", "ada@example.com").unwrap();
        let lost = super::pending_self_sender(&store, &direct);
        assert_eq!(lost.name, "You");
    }

    #[test]
    fn a_pending_context_avatar_has_its_accounts_landed_path_before_ack() {
        let mut store = Store::open(std::path::Path::new(":memory:")).unwrap();
        let first = AccountKey { network: Network::Slack, account: "first".into() };
        let second = AccountKey { network: Network::Slack, account: "second".into() };
        let fixture_dir = protocol::support_dir().join("pending-avatar-paths");
        std::fs::create_dir_all(&fixture_dir).unwrap();
        for (account, file, bytes) in [(&first, "first.png", 123), (&second, "second.png", 456)] {
            super::seed_self(&mut store, account, "Workspace", "me", "Robin", "avatar").unwrap();
            store.upsert_conversation(account, &ConversationRow::new("chat", ConversationKind::Channel, "general")).unwrap();
            let mut previous = Message::plain("previous", "Chat Nick", "earlier", 10, true);
            previous.sender.id = "me".into();
            previous.sender.avatar = Some(MediaFile::new("avatar", MediaKind::Avatar));
            store.ingest(&Key::new(account, "chat"), &previous, false).unwrap();
            // The image landed after the message body was stored with no local path.
            let path = fixture_dir.join(file);
            std::fs::write(&path, vec![0u8; bytes as usize]).unwrap();
            store.media_landed(account, "avatar", &path.to_string_lossy(), bytes, crate::hub::now()).unwrap();
        }
        let chat = super::Chat::new(store);
        for (account, file, bytes) in [(&first, "first.png", 123), (&second, "second.png", 456)] {
            let pending = chat.new_message(&Key::new(account, "chat"), "pending".into(), "going".into(), None, &Outgoing::default());
            assert_eq!(pending.sender.name, "Chat Nick");
            let avatar = pending.sender.avatar.unwrap();
            let path = fixture_dir.join(file).to_string_lossy().into_owned();
            assert_eq!(avatar.path.as_deref(), Some(path.as_str()));
            assert!(std::path::Path::new(&path).is_file());
            assert_eq!(avatar.bytes, bytes);
        }
    }

    #[test]
    fn a_slack_row_carries_its_huddles_people_and_other_handoff_rows_stay_as_they_were() {
        let mut store = Store::open(std::path::Path::new(":memory:")).unwrap();
        let slack = AccountKey { network: Network::Slack, account: "acme".into() };
        let teams = AccountKey { network: Network::Teams, account: "contoso".into() };
        let handoff = protocol::CallSupport::Handoff;
        store.set_account(&slack, "Acme", "U0ME").unwrap();
        store.set_account(&teams, "Contoso", "ada").unwrap();
        store.upsert_conversation(&slack, &ConversationRow { call: handoff, ..ConversationRow::new("C0GEN", ConversationKind::Channel, "#general") }).unwrap();
        store.upsert_conversation(&teams, &ConversationRow { call: handoff, ..ConversationRow::new("19:meeting", ConversationKind::Channel, "Standup") }).unwrap();
        let chat = super::Chat::new(store);
        let inside = protocol::Occupants { total: 2, ..Default::default() };
        let general = Key::new(&slack, "C0GEN");
        let standup = Key::new(&teams, "19:meeting");
        chat.hub.set_occupants(general.clone(), inside.clone());
        chat.hub.set_occupants(standup.clone(), inside.clone());
        let general = chat.hub.store().conversation(&general).unwrap().unwrap();
        let standup = chat.hub.store().conversation(&standup).unwrap().unwrap();
        // A Slack huddle is handed to Slack, and the row is where the shell learns it is running.
        assert_eq!(chat.row(general).occupants.as_ref().map(|inside| inside.total), Some(2));
        // A Teams meeting chat is handed off too, and nothing there lists who is in it.
        assert!(chat.row(standup).occupants.is_none());
    }

    #[test]
    fn a_failed_connect_marks_cached_accounts_offline_so_chats_still_show() {
        let hub = std::sync::Arc::new(crate::hub::Hub::new(
            crate::store::Store::open(std::path::Path::new(":memory:")).unwrap(),
        ));
        let account = AccountKey {
            network: Network::Tiny,
            account: "11111111-1111-1111-1111-111111111111".into(),
        };
        hub.store().set_account(&account, "Ada", "").unwrap();
        let good = r#"{"base_url":"https://chat.example","token":"t","user_id":"11111111-1111-1111-1111-111111111111","display_name":"Ada","role":"member"}"#;
        super::mark_network_down(&hub, Network::Tiny, good, "connect failed");
        assert_eq!(hub.link(&account), Link::Offline);
        // One that started keeps its own link when another of the network did not.
        hub.set_link(&account, Link::Connected, "");
        super::mark_network_down(&hub, Network::Tiny, "not-json", "connect failed");
        assert_eq!(hub.link(&account), Link::Connected);
        assert_eq!(super::prove_connect_keeps_offline(), Ok(()));
    }

    /// Opening the newest page asks for a catch-up. If that ask arrives before the adapter
    /// is in the map, it has to be kept: the later list refresh is not a message change, so
    /// the pane does not ask again. A call leave is not a catch-up and is not kept.
    #[test]
    fn a_backfill_is_kept_until_the_adapter_exists() {
        assert!(super::kept_without_adapter(&Command::Backfill("c".into())));
        assert!(super::kept_without_adapter(&Command::History {
            conversation_id: "c".into(),
            before: "m".into(),
        }));
        assert!(super::kept_without_adapter(&Command::HistoryAfter {
            conversation_id: "c".into(),
            after: "m".into(),
        }));
        assert!(super::kept_without_adapter(&Command::HistoryAround {
            conversation_id: "c".into(),
            around: "m".into(),
        }));
        assert!(!super::kept_without_adapter(&Command::CallLeave("c".into())));
    }

    /// A chat with a full cache around the read marker does not ask again. A window of blank
    /// plaintext does: those rows were an encrypted message stored with no flag, and the cache
    /// cannot see that. A captionless photo is empty text on purpose and is not one of them.
    #[test]
    fn a_full_window_of_blank_rows_still_asks() {
        assert!(super::around_needs_catchup(true, true, true, true));
        assert!(!super::around_needs_catchup(true, true, true, false));
        assert!(super::around_needs_catchup(true, true, false, false));
        let mut photo = protocol::Message::plain("m", "Ada", "", 1, false);
        photo.attachments.push(protocol::Attachment::new("pic", protocol::MediaFile::new("f", protocol::MediaKind::Image)));
        assert!(!super::window_has_blank(&[photo]));
        assert!(super::window_has_blank(&[protocol::Message::plain("m", "Ada", "  ", 1, false)]));
    }

    /// The server's `before` cursor excludes that message. The page that still includes the
    /// last row of the open window is the one before the next stored message. At the tip there
    /// is no next message, and the newest page is what covers the window.
    #[test]
    fn the_page_that_covers_the_window_starts_after_its_last_row() {
        assert_eq!(super::around_followup(Some("next")), Some("next"));
        assert_eq!(super::around_followup(None), None);
        assert_eq!(super::around_followup(Some("")), None);
    }

    /// Scrolling up asks for the next older page only when the cache has none. The server's
    /// `before` cursor excludes that id, so before the oldest row is the page above this one,
    /// and before the anchor is the page on screen. A page of blank plaintext has to ask for
    /// the rows on screen even when older rows are already cached. A page of real words that
    /// already has older rows asks for nothing. The same id is asked once.
    #[test]
    fn a_blank_scrolled_page_asks_for_the_rows_on_screen() {
        assert_eq!(super::before_cursors("anchor", Some("oldest"), true, false), ["anchor"]);
        assert_eq!(super::before_cursors("anchor", Some("oldest"), false, true), ["oldest"]);
        assert_eq!(super::before_cursors("anchor", Some("oldest"), true, true), ["anchor", "oldest"]);
        assert!(super::before_cursors("anchor", Some("oldest"), false, false).is_empty());
        assert_eq!(super::before_cursors("same", Some("same"), true, true), ["same"]);
        assert_eq!(super::before_cursors("anchor", None, false, true), ["anchor"]);
        assert_eq!(super::before_cursors("anchor", Some(""), false, true), ["anchor"]);
    }

    #[test]
    fn a_repeated_people_search_is_already_done_and_one_waiting_is_left_alone() {
        assert!(matches!(
            super::search_fate(Some("zoe"), None, "zoe"),
            super::SearchFate::Repeated
        ));
        assert!(matches!(
            super::search_fate(Some("amy"), Some("zoe"), "zoe"),
            super::SearchFate::Waiting
        ));
        assert!(matches!(
            super::search_fate(None, None, "zoe"),
            super::SearchFate::Queue
        ));
        assert!(matches!(
            super::search_fate(Some("zoe"), Some("zoe"), "amy"),
            super::SearchFate::Queue
        ));
    }

    #[test]
    fn a_stored_account_stays_on_the_rail_while_its_session_is_unread() {
        assert_eq!(published_link(Link::SignedOut, [Link::Offline]), Link::Offline);
        assert_eq!(published_link(Link::SignedOut, std::iter::empty()), Link::SignedOut);
        assert_eq!(published_link(Link::Connected, [Link::Offline]), Link::Connected);
        assert_eq!(published_link(Link::Expired, [Link::Offline]), Link::Expired);
    }

    /// A signed-out history read must refuse. An empty Messages page is a successful newest
    /// answer, and the open pane clears itself with it even though the cache is still on disk.
    #[test]
    fn a_signed_out_history_read_is_a_refusal_not_an_empty_page() {
        assert_eq!(super::prove_signed_out_messages(), Ok(()));
        assert!(
            !matches!(super::hidden_history(), protocol::Response::Messages { .. }),
            "an empty page would clear the open pane"
        );
    }

    /// A signed-out Threads or Topics read must refuse. An empty Conversations page looks like
    /// a real empty list, and the home then draws none of the cached rows.
    #[test]
    fn a_signed_out_threads_read_is_a_refusal_not_an_empty_list() {
        assert_eq!(super::prove_signed_out_threads(), Ok(()));
        assert!(
            !matches!(super::hidden_list(), protocol::Response::Conversations { .. }),
            "an empty list would clear the drilled home"
        );
    }

    #[test]
    fn a_thread_id_names_its_parent_and_a_discord_name_is_one_line() {
        use protocol::{AccountKey, Key, Network};
        let key = |network, id: &str| Key::new(&AccountKey { network, account: "a".into() }, id);
        assert_eq!(
            super::derivable_thread(&key(Network::Slack, "C0:1.2")).as_ref().map(|(parent, root)| (parent.as_str(), root.as_str())),
            Some(("C0", "1.2"))
        );
        assert_eq!(
            super::derivable_thread(&key(Network::Teams, "19:c@thread.tacv2;messageid=9"))
                .as_ref()
                .map(|(parent, root)| (parent.as_str(), root.as_str())),
            Some(("19:c@thread.tacv2", "9"))
        );
        assert_eq!(super::derivable_thread(&key(Network::Slack, "C0:1.2:3")), None);
        assert_eq!(super::derivable_thread(&key(Network::Discord, "4101")), None);
        assert_eq!(super::thread_name("  Hello\nthere"), "Hello there");
        assert_eq!(super::thread_name("   "), "Thread");
        assert_eq!(super::thread_name(&"x".repeat(150)).chars().count(), 100);
        assert_eq!(super::first_line("Release train\nWho drives", 40), "Release train");
        assert!(super::first_line("A post with no subject that goes on for quite a while", 40).ends_with('…'));
    }

    #[test]
    fn a_text_sent_while_offline_waits_and_a_late_one_fails_instead_of_going() {
        assert_eq!(super::prove_offline_queue(), Ok(()));
    }

    #[test]
    fn a_send_queued_offline_goes_with_what_it_carried() {
        use crate::adapters::{self, Command};
        use crate::hub::lock;
        use crate::store::{ConversationRow, Store};
        use protocol::{AccountKey, ConversationKind, Key, Link, Network, Outgoing, Request, Response};
        use std::sync::Arc;

        let store = Store::open(std::path::Path::new(":memory:")).unwrap();
        let chat = Arc::new(super::Chat::new(store));
        chat.arm_queue();
        let account = AccountKey { network: Network::Messages, account: "phone".into() };
        let conversation = Key::new(&account, "mara");
        let (adapter, ctx, rx) = adapters::local(account.clone(), Arc::clone(&chat.hub));
        lock(&chat.adapters).insert(account.clone(), adapter);
        ctx.conversation(&ConversationRow::new("mara", ConversationKind::Direct, "Mara")).unwrap();
        chat.hub.set_link(&account, Link::Offline, "");
        let with = Outgoing { silent: true, send_as: Some("sim2".into()), ..Outgoing::default() };
        let sent = chat.handle(Request::Send { conversation: conversation.clone(), client_id: "c1".into(), text: "hi".into(), reply_to: None, with: with.clone() });
        assert!(matches!(&sent, Response::Sent { message } if message.waiting), "{sent:?}");
        chat.hub.set_link(&account, Link::Connected, "");
        let handed = rx.try_iter().find_map(|command| match command {
            Command::SendWith { client_id, with, .. } if client_id == "c1" => Some(*with),
            _ => None,
        });
        assert_eq!(handed, Some(with.clone()), "the queue dropped what the send carried");
        // A failed message is retried with the same.
        let mut failed = chat.hub.store().message(&conversation, "c1").unwrap().unwrap();
        failed.state = protocol::SendState::Failed { reason: "no".into() };
        chat.hub.store().ingest(&conversation, &failed, false).unwrap();
        let again = chat.handle(Request::Retry { conversation: conversation.clone(), client_id: "c1".into() });
        assert!(matches!(again, Response::Sent { .. }), "{again:?}");
        let retried = rx.try_iter().find_map(|command| match command {
            Command::SendWith { client_id, with, .. } if client_id == "c1" => Some(*with),
            _ => None,
        });
        assert_eq!(retried, Some(with));
    }

    #[test]
    fn filing_a_conversation_moves_it_to_archive_and_back() {
        use crate::adapters::{self, Command};
        use crate::hub::lock;
        use crate::store::{ConversationRow, Filing, Store};
        use protocol::{AccountKey, ConversationKind, Key, Link, Network, Request, Response, Shelf};
        use std::sync::Arc;

        let store = Store::open(std::path::Path::new(":memory:")).unwrap();
        let chat = Arc::new(super::Chat::new(store));
        let account = AccountKey { network: Network::Telegram, account: "tg".into() };
        let conv = Key::new(&account, "u:42");
        let (adapter, ctx, rx) = adapters::local(account.clone(), Arc::clone(&chat.hub));
        lock(&chat.adapters).insert(account.clone(), adapter);
        chat.hub.set_link(&account, Link::Connected, "");
        ctx.conversation(&ConversationRow::new("u:42", ConversationKind::Direct, "Mara"))
        .unwrap();

        let worker_ctx = ctx.clone();
        let worker = std::thread::spawn(move || {
            for cmd in rx {
                match cmd {
                    Command::File { conversation_id, pinned, archived, folder_add, folder_remove, reply } => {
                        let row = worker_ctx.known(&conversation_id).unwrap().unwrap();
                        let mut folders = row.folders;
                        if let Some(f) = folder_add {
                            if !folders.contains(&f) {
                                folders.push(f);
                            }
                        }
                        if let Some(f) = folder_remove {
                            folders.retain(|x| x != &f);
                        }
                        let filing = Filing {
                            folders,
                            archived: archived.unwrap_or(row.archived),
                            pin: match pinned {
                                Some(true) => Some(0),
                                Some(false) => None,
                                None => row.pin,
                            },
                            hidden: row.hidden,
                            followed: row.followed,
                        };
                        worker_ctx.filing(&conversation_id, &filing).unwrap();
                        let _ = reply.send(Ok(()));
                    }
                    Command::Stop => break,
                    other => other.unsupported(&worker_ctx),
                }
            }
        });

        // Archive moves the chat from Main to Archive shelf.
        assert_eq!(
            chat.handle(Request::File {
                conversation: conv.clone(),
                pinned: None,
                archived: Some(true),
                folder_add: None,
                folder_remove: None,
            }),
            Response::Ok
        );
        let Response::Conversations { conversations: main_rows, .. } = chat.handle(Request::Home {
            network: Network::Telegram,
            account: Some(account.clone()),
            folder: None,
            shelf: Shelf::Main,
            offset: 0,
            limit: 50,
        }) else {
            panic!("expected Conversations");
        };
        assert!(main_rows.is_empty(), "archived chat must leave Main shelf");
        let Response::Conversations { conversations: arch_rows, .. } = chat.handle(Request::Home {
            network: Network::Telegram,
            account: Some(account.clone()),
            folder: None,
            shelf: Shelf::Archive,
            offset: 0,
            limit: 50,
        }) else {
            panic!("expected Conversations");
        };
        assert_eq!(arch_rows.len(), 1);
        assert!(arch_rows[0].archived);

        // Unarchive + pin + add to folder brings it back pinned and filed.
        assert_eq!(
            chat.handle(Request::File {
                conversation: conv.clone(),
                pinned: Some(true),
                archived: Some(false),
                folder_add: Some("work".into()),
                folder_remove: None,
            }),
            Response::Ok
        );
        let Response::Conversation { conversation: row } = chat.handle(Request::Conversation { conversation: conv }) else {
            panic!("expected Conversation");
        };
        assert!(!row.archived);
        assert_eq!(row.pin, Some(0));
        assert_eq!(row.folders, vec!["work".to_owned()]);

        lock(&chat.adapters).remove(&account);
        drop(ctx);
        let _ = worker.join();
    }

    #[test]
    fn delete_passes_scope_and_persists_conversation_rights() {
        use crate::adapters::{self, Command};
        use crate::hub::lock;
        use crate::store::{ConversationRow, Store};
        use protocol::{AccountKey, ConversationKind, ConversationRights, DeleteScope, Key, Link, Message, Network, Request, Response};
        use std::sync::{Arc, Mutex};

        let store = Store::open(std::path::Path::new(":memory:")).unwrap();
        let chat = Arc::new(super::Chat::new(store));
        let account = AccountKey { network: Network::Telegram, account: "tg".into() };
        let conv = Key::new(&account, "g:1");
        let (adapter, ctx, rx) = adapters::local(account.clone(), Arc::clone(&chat.hub));
        lock(&chat.adapters).insert(account.clone(), adapter);
        chat.hub.set_link(&account, Link::Connected, "");
        let mut row = ConversationRow::new("g:1", ConversationKind::Group, "Mods");
        row.rights = ConversationRights { delete_others: true, ..ConversationRights::default() };
        ctx.conversation(&row).unwrap();
        let other_msg = Message::plain("m1", "other", "remove me", 1_700_000_000, false);
        let other_msg2 = Message::plain("m2", "other", "remove locally", 1_700_000_001, false);
        ctx.message("g:1", &other_msg).unwrap();
        ctx.message("g:1", &other_msg2).unwrap();

        let seen = Arc::new(Mutex::new(Vec::<(String, DeleteScope)>::new()));
        let seen_worker = Arc::clone(&seen);
        let worker_ctx = ctx.clone();
        let worker = std::thread::spawn(move || {
            for cmd in rx {
                match cmd {
                    Command::Delete { conversation_id, message_id, scope, reply } => {
                        seen_worker.lock().unwrap().push((message_id.clone(), scope));
                        worker_ctx.deleted(&conversation_id, &message_id).unwrap();
                        let _ = reply.send(Ok(()));
                    }
                    Command::Stop => break,
                    other => other.unsupported(&worker_ctx),
                }
            }
        });

        let Response::Conversation { conversation: stored } = chat.handle(Request::Conversation { conversation: conv.clone() }) else {
            panic!("expected Conversation");
        };
        assert!(stored.rights.delete_others);

        assert_eq!(
            chat.handle(Request::Delete { conversation: conv.clone(), message_id: "m1".into(), scope: DeleteScope::Everyone }),
            Response::Ok
        );
        assert_eq!(
            chat.handle(Request::Delete { conversation: conv, message_id: "m2".into(), scope: DeleteScope::Me }),
            Response::Ok
        );
        assert_eq!(
            *seen.lock().unwrap(),
            vec![("m1".to_owned(), DeleteScope::Everyone), ("m2".to_owned(), DeleteScope::Me)]
        );

        lock(&chat.adapters).remove(&account);
        drop(ctx);
        let _ = worker.join();
    }

    #[test]
    fn disappearing_timer_updates_row_and_info() {
        use crate::adapters::{self, Command, ConversationAbout};
        use crate::hub::lock;
        use crate::store::{ConversationRow, Store};
        use protocol::{AccountKey, ConversationKind, Key, Link, Network, Request, Response};
        use std::sync::Arc;

        let store = Store::open(std::path::Path::new(":memory:")).unwrap();
        let chat = Arc::new(super::Chat::new(store));
        let account = AccountKey { network: Network::Signal, account: "sig".into() };
        let conv = Key::new(&account, "u:9");
        let (adapter, ctx, rx) = adapters::local(account.clone(), Arc::clone(&chat.hub));
        lock(&chat.adapters).insert(account.clone(), adapter);
        chat.hub.set_link(&account, Link::Connected, "");
        ctx.conversation(&ConversationRow::new("u:9", ConversationKind::Direct, "Nora")).unwrap();

        let worker_ctx = ctx.clone();
        let worker = std::thread::spawn(move || {
            for cmd in rx {
                match cmd {
                    Command::SetDisappearing { conversation_id, seconds, reply } => {
                        worker_ctx.disappearing(&conversation_id, (seconds > 0).then_some(seconds)).unwrap();
                        let _ = reply.send(Ok(()));
                    }
                    Command::ConversationInfo { reply, .. } => {
                        let _ = reply.send(Ok(ConversationAbout::default()));
                    }
                    Command::Stop => break,
                    other => other.unsupported(&worker_ctx),
                }
            }
        });

        assert_eq!(chat.handle(Request::SetDisappearing { conversation: conv.clone(), seconds: 30 }), Response::Ok);
        let Response::Conversation { conversation: row } = chat.handle(Request::Conversation { conversation: conv.clone() }) else {
            panic!("expected Conversation");
        };
        assert_eq!(row.disappearing, Some(30));

        let Response::ConversationInfo { info } = chat.handle(Request::ConversationInfo { conversation: conv.clone() }) else {
            panic!("expected ConversationInfo");
        };
        assert_eq!(info.disappearing, Some(30));

        assert_eq!(chat.handle(Request::SetDisappearing { conversation: conv.clone(), seconds: 0 }), Response::Ok);
        let Response::Conversation { conversation: cleared } = chat.handle(Request::Conversation { conversation: conv }) else {
            panic!("expected Conversation");
        };
        assert_eq!(cleared.disappearing, None);

        lock(&chat.adapters).remove(&account);
        drop(ctx);
        let _ = worker.join();
    }

    #[test]
    fn conversation_management_requests_update_conversation_and_members() {
        use crate::adapters::{self, Command};
        use crate::hub::lock;
        use crate::store::{ConversationRow, Store};
        use protocol::{AccountKey, ConversationKind, ConversationRights, ErrorCode, Key, Link, Network, Request, Response};
        use std::sync::{Arc, Mutex};

        let store = Store::open(std::path::Path::new(":memory:")).unwrap();
        let chat = Arc::new(super::Chat::new(store));
        let account = AccountKey { network: Network::Slack, account: "w1".into() };
        let conv = Key::new(&account, "C1");
        let (adapter, ctx, rx) = adapters::local(account.clone(), Arc::clone(&chat.hub));
        lock(&chat.adapters).insert(account.clone(), adapter);
        chat.hub.set_link(&account, Link::Connected, "");
        let mut row = ConversationRow::new("C1", ConversationKind::Group, "Old Name");
        row.rights = ConversationRights {
            add_members: true,
            remove_members: true,
            rename: true,
            edit_topic: true,
            edit_picture: true,
            ..ConversationRights::default()
        };
        ctx.conversation(&row).unwrap();

        let members = Arc::new(Mutex::new(vec!["U1".to_owned()]));
        let members_worker = Arc::clone(&members);
        let worker_ctx = ctx.clone();
        let worker = std::thread::spawn(move || {
            for cmd in rx {
                match cmd {
                    Command::MembersAdd { people, reply, .. } => {
                        members_worker.lock().unwrap().extend(people);
                        let _ = reply.send(Ok(()));
                    }
                    Command::MembersRemove { person, reply, .. } => {
                        members_worker.lock().unwrap().retain(|p| p != &person);
                        let _ = reply.send(Ok(()));
                    }
                    Command::ConversationUpdate { conversation_id, title, topic, description, reply } => {
                        let cur = worker_ctx.known(&conversation_id).unwrap().unwrap();
                        let mut next = ConversationRow::new(conversation_id, cur.kind, title.unwrap_or(cur.title));
                        next.topic = topic.or(description).unwrap_or(cur.topic);
                        next.rights = cur.rights;
                        worker_ctx.conversation(&next).unwrap();
                        let _ = reply.send(Ok(()));
                    }
                    Command::ConversationPicture { reply, .. } => {
                        let _ = reply.send(Ok(()));
                    }
                    Command::Stop => break,
                    other => other.unsupported(&worker_ctx),
                }
            }
        });

        // Empty people list and empty title are refused cleanly.
        assert!(matches!(
            chat.handle(Request::MembersAdd { conversation: conv.clone(), people: vec![], share_history: None }),
            Response::Error { code: ErrorCode::Refused, .. }
        ));
        assert!(matches!(
            chat.handle(Request::ConversationUpdate {
                conversation: conv.clone(),
                title: Some("   ".into()),
                topic: None,
                description: None,
            }),
            Response::Error { code: ErrorCode::Refused, .. }
        ));

        // Add, remove, rename + topic, and picture succeed.
        assert_eq!(chat.handle(Request::MembersAdd { conversation: conv.clone(), people: vec!["U2".into()], share_history: None }), Response::Ok);
        assert_eq!(*members.lock().unwrap(), vec!["U1".to_owned(), "U2".to_owned()]);
        assert_eq!(chat.handle(Request::MembersRemove { conversation: conv.clone(), person: "U2".into() }), Response::Ok);
        assert_eq!(*members.lock().unwrap(), vec!["U1".to_owned()]);
        assert_eq!(
            chat.handle(Request::ConversationUpdate {
                conversation: conv.clone(),
                title: Some("New Name".into()),
                topic: Some("Ship week".into()),
                description: None,
            }),
            Response::Ok
        );
        let Response::Conversation { conversation: updated } = chat.handle(Request::Conversation { conversation: conv.clone() }) else {
            panic!("expected Conversation");
        };
        assert_eq!(updated.title, "New Name");
        assert_eq!(updated.topic, "Ship week");
        assert!(updated.rights.add_members && updated.rights.remove_members && updated.rights.rename && updated.rights.edit_topic && updated.rights.edit_picture);
        assert_eq!(chat.handle(Request::ConversationPicture { conversation: conv, path: "/tmp/pic.png".into() }), Response::Ok);

        lock(&chat.adapters).remove(&account);
        drop(ctx);
        let _ = worker.join();
    }

    #[test]
    fn tiny_channel_mark_read_sends_command_with_receipts_off_but_direct_does_not() {
        use super::*;
        let store = Store::open(std::path::Path::new(":memory:")).expect("memory store");
        let chat = Chat::new(store);
        let hub = chat.hub.clone();
        let account = AccountKey { network: Network::Tiny, account: "me".into() };
        hub.set_setting(&protocol::settings::account_scope(&account), protocol::settings::RECEIPTS, Some("off".into())).unwrap();
        assert!(!hub.settings().receipts(&account));

        let (adapter, ctx, inbox) = crate::adapters::local(account.clone(), hub);
        lock(&chat.adapters).insert(account.clone(), adapter);

        let mut ch_row = ConversationRow::new("ch-1", ConversationKind::Channel, "general");
        ch_row.space = Some("server".into());
        ctx.conversation(&ch_row).unwrap();
        ctx.counts("ch-1", 2, 0, None, 10).unwrap();

        let mut dm_row = ConversationRow::new("dm-1", ConversationKind::Direct, "Bea");
        dm_row.space = Some("server".into());
        ctx.conversation(&dm_row).unwrap();
        ctx.counts("dm-1", 1, 0, None, 10).unwrap();

        let seen = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let seen_worker = seen.clone();
        let worker = std::thread::spawn(move || {
            for cmd in inbox {
                match cmd {
                    Command::MarkRead { conversation_id, message_id } => {
                        seen_worker.lock().unwrap().push((conversation_id, message_id));
                    }
                    Command::Stop => break,
                    _ => {}
                }
            }
        });

        assert_eq!(
            chat.handle(Request::MarkRead { conversation: Key::new(&account, "ch-1"), message_id: "m-1".into() }),
            Response::Ok
        );
        assert_eq!(
            chat.handle(Request::MarkRead { conversation: Key::new(&account, "dm-1"), message_id: "m-2".into() }),
            Response::Ok
        );

        lock(&chat.adapters).remove(&account);
        drop(ctx);
        let _ = worker.join();

        let commands = seen.lock().unwrap().clone();
        assert_eq!(commands, vec![("ch-1".to_owned(), "m-1".to_owned())]);
    }

    fn telegram_link_account() -> (std::sync::Arc<super::Chat>, protocol::AccountKey, crate::adapters::Context, std::sync::mpsc::Receiver<crate::adapters::Command>) {
        use crate::hub::lock;
        use crate::store::Store;
        use protocol::{AccountKey, Link, Network};
        use std::sync::Arc;

        let store = Store::open(std::path::Path::new(":memory:")).unwrap();
        let chat = Arc::new(super::Chat::new(store));
        let account = AccountKey { network: Network::Telegram, account: "tg".into() };
        let (adapter, ctx, rx) = crate::adapters::local(account.clone(), Arc::clone(&chat.hub));
        lock(&chat.adapters).insert(account.clone(), adapter);
        chat.hub.set_link(&account, Link::Connected, "");
        (chat, account, ctx, rx)
    }

    #[test]
    fn a_telegram_link_resolves_a_cached_chat_and_asks_once_when_it_is_missing() {
        use crate::adapters::{Command, OpenedLink};
        use crate::hub::lock;
        use crate::store::ConversationRow;
        use protocol::{ConversationKind, Key, Request, Response};
        use std::sync::{Arc, Mutex};

        let (chat, account, ctx, rx) = telegram_link_account();
        ctx.conversation(&ConversationRow::new("rustlang", ConversationKind::Channel, "Rust")).unwrap();
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_worker = Arc::clone(&seen);
        let worker_ctx = ctx.clone();
        let worker = std::thread::spawn(move || {
            for cmd in rx {
                match cmd {
                    Command::OpenLink { url, reply } => {
                        seen_worker.lock().unwrap().push(url);
                        let _ = reply.send(Ok(Some(OpenedLink {
                            conversation_id: "c99".into(),
                            message_id: None,
                            title: "Other".into(),
                        })));
                    }
                    Command::Stop => break,
                    other => other.unsupported(&worker_ctx),
                }
            }
        });

        let Response::Resolved { conversation, message_id, title } = chat.handle(Request::Resolve { url: "https://t.me/rustlang/99".into() }) else {
            panic!("expected Resolved");
        };
        assert_eq!(conversation, Some(Key::new(&account, "rustlang")));
        assert_eq!(message_id.as_deref(), Some("99"));
        assert_eq!(title, "Rust");
        assert!(seen.lock().unwrap().is_empty(), "a cached t.me link does not ask the network");

        let Response::Resolved { conversation, message_id, title } = chat.handle(Request::Resolve { url: "https://telegram.me/othername".into() }) else {
            panic!("expected Resolved");
        };
        assert_eq!(conversation, Some(Key::new(&account, "c99")));
        assert_eq!(message_id, None);
        assert_eq!(title, "Other");
        assert_eq!(seen.lock().unwrap().clone(), vec!["https://telegram.me/othername".to_owned()]);

        lock(&chat.adapters).remove(&account);
        drop(ctx);
        let _ = worker.join();
    }

    #[test]
    fn a_foreign_host_or_a_traversal_does_not_open_a_telegram_link() {
        use crate::adapters::Command;
        use crate::hub::lock;
        use protocol::{Request, Response};
        use std::sync::{Arc, Mutex};

        let (chat, account, ctx, rx) = telegram_link_account();
        let seen = Arc::new(Mutex::new(0u32));
        let seen_worker = Arc::clone(&seen);
        let worker_ctx = ctx.clone();
        let worker = std::thread::spawn(move || {
            for cmd in rx {
                match cmd {
                    Command::OpenLink { reply, .. } => {
                        *seen_worker.lock().unwrap() += 1;
                        let _ = reply.send(Ok(None));
                    }
                    Command::Stop => break,
                    other => other.unsupported(&worker_ctx),
                }
            }
        });

        for url in [
            "https://example.com/rustlang",
            "https://t.me/%2e%2e/rustlang",
            "https://t.me/../rustlang",
            "https://telegram.dog/rustlang",
            "tg://resolve?domain=rustlang",
            "https://t.me/ab",
        ] {
            let Response::Resolved { conversation, .. } = chat.handle(Request::Resolve { url: url.into() }) else {
                panic!("expected Resolved for {url}");
            };
            assert_eq!(conversation, None, "{url}");
        }
        assert_eq!(*seen.lock().unwrap(), 0, "no open command for a foreign host or a bad path");

        lock(&chat.adapters).remove(&account);
        drop(ctx);
        let _ = worker.join();
    }

    #[test]
    fn a_translation_keeps_the_original_and_a_sealed_chat_is_not_asked() {
        use crate::adapters::Command;
        use crate::hub::lock;
        use crate::store::ConversationRow;
        use protocol::{ConversationKind, Encryption, ErrorCode, Key, Message, Request, Response, TranslatedMessage};
        use std::sync::{Arc, Mutex};

        let (chat, account, ctx, rx) = telegram_link_account();
        ctx.conversation(&ConversationRow::new("u7", ConversationKind::Direct, "Ada")).unwrap();
        ctx.message("u7", &Message::plain("42", "Ada", "hola", 1, false)).unwrap();
        let mut sealed = ConversationRow::new("u8", ConversationKind::Direct, "Bea");
        sealed.encryption = Encryption::EndToEnd;
        ctx.conversation(&sealed).unwrap();
        ctx.conversation(&ConversationRow::new("e9", ConversationKind::Direct, "Secret")).unwrap();

        let seen = Arc::new(Mutex::new(Vec::<(String, Vec<String>, String)>::new()));
        let seen_worker = Arc::clone(&seen);
        let worker_ctx = ctx.clone();
        let worker = std::thread::spawn(move || {
            for cmd in rx {
                match cmd {
                    Command::TranslateMessages { conversation_id, message_ids, to, reply } => {
                        seen_worker.lock().unwrap().push((conversation_id, message_ids, to));
                        let _ = reply.send(Ok(vec![TranslatedMessage {
                            message_id: "42".into(),
                            text: "hello".into(),
                            spans: Vec::new(),
                        }]));
                    }
                    Command::Stop => break,
                    other => other.unsupported(&worker_ctx),
                }
            }
        });

        let Response::TranslatedMessages { items } = chat.handle(Request::TranslateMessages {
            conversation: Key::new(&account, "u7"),
            message_ids: vec!["42".into()],
            to: "en".into(),
        }) else {
            panic!("expected Translated");
        };
        assert_eq!(items, vec![TranslatedMessage { message_id: "42".into(), text: "hello".into(), spans: Vec::new() }]);
        assert_eq!(ctx.stored_message("u7", "42").unwrap().unwrap().text, "hola");
        assert_eq!(
            seen.lock().unwrap().clone(),
            vec![("u7".to_owned(), vec!["42".to_owned()], "en".to_owned())]
        );

        for id in ["u8", "e9"] {
            let Response::Error { code, .. } = chat.handle(Request::TranslateMessages {
                conversation: Key::new(&account, id),
                message_ids: vec!["42".into()],
                to: "en".into(),
            }) else {
                panic!("expected a refusal for {id}");
            };
            assert_eq!(code, ErrorCode::Refused, "{id}");
        }
        let Response::Error { code, .. } = chat.handle(Request::TranslateMessages {
            conversation: Key::new(&account, "u7"),
            message_ids: vec!["42".into()],
            to: "  ".into(),
        }) else {
            panic!("expected a refusal for an empty language");
        };
        assert_eq!(code, ErrorCode::Refused);
        assert_eq!(seen.lock().unwrap().len(), 1, "sealed, secret, and an empty language send no command");

        lock(&chat.adapters).remove(&account);
        drop(ctx);
        let _ = worker.join();
    }

    #[test]
    fn translate_never_dispatches_for_e2ee_and_forwards_for_telegram() {
        use super::*;
        let store = Store::open(std::path::Path::new(":memory:")).expect("memory store");
        let chat = Chat::new(store);
        let hub = chat.hub.clone();

        let signal_acct = AccountKey { network: Network::Signal, account: "+15550001".into() };
        let tiny_acct = AccountKey { network: Network::Tiny, account: "me".into() };
        let tg_acct = AccountKey { network: Network::Telegram, account: "42".into() };

        let (sig_adapter, sig_ctx, sig_inbox) = crate::adapters::local(signal_acct.clone(), hub.clone());
        let (tiny_adapter, tiny_ctx, tiny_inbox) = crate::adapters::local(tiny_acct.clone(), hub.clone());
        let (tg_adapter, tg_ctx, tg_inbox) = crate::adapters::local(tg_acct.clone(), hub.clone());
        {
            let mut adapters = lock(&chat.adapters);
            adapters.insert(signal_acct.clone(), sig_adapter);
            adapters.insert(tiny_acct.clone(), tiny_adapter);
            adapters.insert(tg_acct.clone(), tg_adapter);
        }

        let sig_row = ConversationRow::new("c-sig", ConversationKind::Direct, "Ada");
        sig_ctx.conversation(&sig_row).unwrap();

        let mut e2ee_row = ConversationRow::new("dm-e2ee", ConversationKind::Direct, "Bea");
        e2ee_row.space = Some("server".into());
        tiny_ctx.conversation(&e2ee_row).unwrap();
        tiny_ctx.mark_encryption("dm-e2ee", Encryption::EndToEnd).unwrap();

        let mut upgrade_row = ConversationRow::new("dm-up", ConversationKind::Direct, "Cy");
        upgrade_row.space = Some("server".into());
        tiny_ctx.conversation(&upgrade_row).unwrap();
        tiny_ctx.mark_encryption("dm-up", Encryption::EndToEndAfterPlain).unwrap();

        let tg_row = ConversationRow::new("u7", ConversationKind::Direct, "Dora");
        tg_ctx.conversation(&tg_row).unwrap();

        let dispatched = Arc::new(Mutex::new(Vec::<(Network, String, String, String)>::new()));
        let spawn_worker = |network: Network, inbox: std::sync::mpsc::Receiver<Command>, log: Arc<Mutex<Vec<(Network, String, String, String)>>>| {
            std::thread::spawn(move || {
                for cmd in inbox {
                    match cmd {
                        Command::Translate { conversation_id, message_id, to, reply } => {
                            log.lock().unwrap().push((network, conversation_id, message_id, to.clone()));
                            let _ = reply.send(Ok(protocol::Translation {
                                text: format!("[{to}] Hola"),
                                source_lang: Some("es".into()),
                                target_lang: to,
                            }));
                        }
                        Command::Stop => break,
                        _ => {}
                    }
                }
            })
        };
        let w1 = spawn_worker(Network::Signal, sig_inbox, dispatched.clone());
        let w2 = spawn_worker(Network::Tiny, tiny_inbox, dispatched.clone());
        let w3 = spawn_worker(Network::Telegram, tg_inbox, dispatched.clone());

        // Signal must be refused locally without dispatching Command::Translate.
        let sig_resp = chat.handle(Request::Translate {
            conversation: Key::new(&signal_acct, "c-sig"),
            message_id: "1".into(),
            to: "en".into(),
        });
        assert!(matches!(sig_resp, Response::Error { code: ErrorCode::Refused, .. }), "{sig_resp:?}");

        // Tiny E2EE (both EndToEnd and EndToEndAfterPlain) must be refused locally.
        for id in ["dm-e2ee", "dm-up"] {
            let resp = chat.handle(Request::Translate {
                conversation: Key::new(&tiny_acct, id),
                message_id: "2".into(),
                to: "en".into(),
            });
            assert!(matches!(resp, Response::Error { code: ErrorCode::Refused, .. }), "{id}: {resp:?}");
        }

        // Plain Telegram dispatches Command::Translate and returns Response::Translated.
        let tg_key = Key::new(&tg_acct, "u7");
        let tg_resp = chat.handle(Request::Translate {
            conversation: tg_key.clone(),
            message_id: "99".into(),
            to: "fr-FR".into(),
        });
        assert_eq!(
            tg_resp,
            Response::Translated {
                conversation: tg_key,
                message_id: "99".into(),
                translation: protocol::Translation {
                    text: "[fr] Hola".into(),
                    source_lang: Some("es".into()),
                    target_lang: "fr".into(),
                },
            }
        );

        {
            let mut adapters = lock(&chat.adapters);
            adapters.remove(&signal_acct);
            adapters.remove(&tiny_acct);
            adapters.remove(&tg_acct);
        }
        drop((sig_ctx, tiny_ctx, tg_ctx));
        let _ = (w1.join(), w2.join(), w3.join());

        // Only Telegram ever received a Command::Translate.
        let log = dispatched.lock().unwrap().clone();
        assert_eq!(log, vec![(Network::Telegram, "u7".to_owned(), "99".to_owned(), "fr".to_owned())]);
    }

    #[test]
    fn connection_permits_bound_active_slots_and_release_on_drop() {
        let permits = super::ConnectionPermits::new(2);
        let p1 = permits.try_acquire().expect("first permit");
        let p2 = permits.try_acquire().expect("second permit");
        assert!(permits.try_acquire().is_none(), "third permit must be capped");
        assert_eq!(permits.active_count(), 2);

        let waiter_permits = std::sync::Arc::clone(&permits);
        let acquired = std::thread::spawn(move || {
            let p3 = waiter_permits.acquire();
            let count = waiter_permits.active_count();
            drop(p3);
            count
        });

        drop(p1);
        assert_eq!(acquired.join().unwrap(), 2);
        drop(p2);
        assert_eq!(permits.active_count(), 0);
    }

    #[test]
    fn a_reaction_shortcut_reacts_to_the_newest_message_that_can_take_one() {
        use crate::adapters::{self, CatalogPage, Command};
        use crate::hub::{lock, now};
        use crate::store::{ConversationRow, Store};
        use protocol::{CatalogItem, ConversationKind, Key, Link, Message, MessageKind, Network, Outgoing, Page, Request, Response, SendState};

        let store = Store::open(std::path::Path::new(":memory:")).unwrap();
        let chat = std::sync::Arc::new(super::Chat::new(store));
        let account = AccountKey { network: Network::Discord, account: "shortcut".into() };
        let conversation = Key::new(&account, "general");
        let (adapter, ctx, inbox) = adapters::local(account.clone(), std::sync::Arc::clone(&chat.hub));
        lock(&chat.adapters).insert(account.clone(), adapter);
        chat.hub.set_link(&account, Link::Connected, "");
        ctx.conversation(&ConversationRow::new("general", ConversationKind::Channel, "#general")).unwrap();
        {
            let mut store = chat.hub.store();
            let mut old = Message::plain("old", "Mara", "hi", 100, false);
            old.sender.name = "Mara".into();
            store.ingest(&conversation, &old, false).unwrap();
            let mut system = Message::plain("system", "Mara", "joined", 200, false);
            system.kind = MessageKind::System;
            store.ingest(&conversation, &system, false).unwrap();
            let mut deleted = Message::plain("deleted", "Mara", "gone", 300, false);
            deleted.deleted = true;
            store.ingest(&conversation, &deleted, false).unwrap();
            let mut pending = Message::plain("pending", "me", "on its way", 400, true);
            pending.state = SendState::Pending;
            store.ingest(&conversation, &pending, true).unwrap();
            let mut newest = Message::plain("newest", "Mara", "new", 500, false);
            newest.sender.name = "Mara".into();
            store.ingest(&conversation, &newest, false).unwrap();
        }

        let (recorded, seen) = std::sync::mpsc::channel();
        let _worker = std::thread::spawn(move || {
            while let Ok(command) = inbox.recv() {
                match command {
                    Command::ReactionRules { reply, .. } => {
                        let _ = reply.send(Ok(protocol::ReactionRules { custom: protocol::EmojiScope::All, ..protocol::ReactionRules::default() }));
                    }
                    Command::Catalog { reply, .. } => {
                        let _ = reply.send(Ok(CatalogPage {
                            items: vec![CatalogItem {
                                id: "emoji:party_parrot:42".into(),
                                name: ":party_parrot:".into(),
                                file: None,
                                pack: String::new(),
                                animated: false,
                                set: String::new(),
                                locked: false,
                            }],
                            cursor: None,
                        }));
                    }
                    Command::React { conversation_id, message_id, emoji, on, burst, reply } => {
                        let _ = recorded.send((conversation_id, message_id, emoji, on, burst));
                        let _ = reply.send(Ok(()));
                    }
                    _ => {}
                }
            }
        });

        let before = chat.hub.store().messages(&conversation, &Page::Newest, 20, now()).unwrap().unwrap().messages.len();
        let response = chat.handle(Request::ReactLatest { conversation: conversation.clone(), emoji: "tada".into() });
        assert!(matches!(response, Response::Ok), "{response:?}");
        let (conversation_id, target, emoji, on, burst) = seen.recv().unwrap();
        assert_eq!((conversation_id.as_str(), target.as_str(), emoji.as_str(), on, burst), ("general", "newest", "🎉", true, false));
        let after = chat.hub.store().messages(&conversation, &Page::Newest, 20, now()).unwrap().unwrap().messages.len();
        assert_eq!(before, after, "the shortcut did not post a message");
        let stored = chat.hub.store().message(&conversation, "newest").unwrap().unwrap();
        assert!(stored.reactions.iter().any(|reaction| reaction.emoji == "🎉" && reaction.mine));

        let response = chat.handle(Request::ReactLatest { conversation: conversation.clone(), emoji: "party_parrot".into() });
        assert!(matches!(response, Response::Ok), "{response:?}");
        let (_, target, emoji, ..) = seen.recv().unwrap();
        assert_eq!((target.as_str(), emoji.as_str()), ("newest", "emoji:party_parrot:42"));

        // A direct Send with the shortcut text is a reaction too, never a posted message.
        let response = chat.handle(Request::Send {
            conversation: conversation.clone(),
            client_id: "shortcut".into(),
            text: "+:tada:".into(),
            reply_to: None,
            with: Outgoing::default(),
        });
        assert!(matches!(response, Response::Ok), "{response:?}");
        let (_, target, emoji, ..) = seen.recv().unwrap();
        assert_eq!((target.as_str(), emoji.as_str()), ("newest", "🎉"));
        let still = chat.hub.store().messages(&conversation, &Page::Newest, 20, now()).unwrap().unwrap().messages.len();
        assert_eq!(before, still, "a Send shortcut posted no message");

        // In a reply it is the reply's text: the newest message is not the one it is about.
        chat.handle(Request::Send {
            conversation: conversation.clone(),
            client_id: "reply".into(),
            text: "+:tada:".into(),
            reply_to: Some("old".into()),
            with: Outgoing::default(),
        });
        assert!(seen.try_recv().is_err(), "a reply is not a reaction");
    }

    #[test]
    fn a_reaction_shortcut_with_no_message_to_react_to_is_refused() {
        use crate::adapters;
        use crate::hub::lock;
        use crate::store::{ConversationRow, Store};
        use protocol::{ConversationKind, Key, Link, Network, Request, Response};

        let store = Store::open(std::path::Path::new(":memory:")).unwrap();
        let chat = std::sync::Arc::new(super::Chat::new(store));
        let account = AccountKey { network: Network::Discord, account: "empty".into() };
        let conversation = Key::new(&account, "general");
        let (adapter, ctx, _inbox) = adapters::local(account.clone(), std::sync::Arc::clone(&chat.hub));
        lock(&chat.adapters).insert(account.clone(), adapter);
        chat.hub.set_link(&account, Link::Connected, "");
        ctx.conversation(&ConversationRow::new("general", ConversationKind::Channel, "#general")).unwrap();
        let response = chat.handle(Request::ReactLatest { conversation, emoji: "tada".into() });
        assert!(matches!(response, Response::Error { code: protocol::ErrorCode::Refused, .. }), "{response:?}");
    }

    #[test]
    fn messages_sweep_skips_active_upload_past_send_timeout() {
        use crate::adapters;
        use crate::hub::{lock, now};
        use crate::server::{Chat, SEND_SECONDS};
        use crate::store::{ConversationRow, Store};
        use protocol::{AccountKey, ConversationKind, Key, Link, Message, Network, OutgoingFile, Page, Request, Response, SendState};

        let chat = Chat::new(Store::open(std::path::Path::new(":memory:")).unwrap());
        let account = AccountKey { network: Network::Discord, account: "up-acct".into() };
        let (adapter, ctx, _inbox) = adapters::local(account.clone(), chat.hub.clone());
        lock(&chat.adapters).insert(account.clone(), adapter);
        ctx.link(Link::Connected);
        ctx.conversation(&ConversationRow::new("c1", ConversationKind::Direct, "Ada")).unwrap();
        let key = Key::new(&account, "c1");

        // Stage a real temp file so Upload::with_progress marks `cid-active` as under_way.
        let dir = std::env::temp_dir().join(format!("tinyclient-active-upload-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file_path = dir.join("clip.bin");
        std::fs::write(&file_path, b"hello").unwrap();
        let outgoing = OutgoingFile {
            path: file_path.to_string_lossy().into_owned(),
            name: "clip.bin".into(),
            spoiler: false,
            as_file: false,
            original: false,
            alt: String::new(),
            media: None,
            view_once: false,
        };
        let _active_upload = crate::blobs::upload::Upload::with_progress(&account, "cid-active", &[outgoing], |_, _| {}).unwrap();
        assert!(crate::blobs::upload::is_active(&account, "cid-active"));

        let old = now() - SEND_SECONDS - 30;
        let mut active_msg = Message::plain("cid-active", "me", "uploading", old, true);
        active_msg.state = SendState::Pending;
        active_msg.client_id = Some("cid-active".into());
        let mut stuck_msg = Message::plain("cid-stuck", "me", "stuck", old, true);
        stuck_msg.state = SendState::Pending;
        stuck_msg.client_id = Some("cid-stuck".into());
        {
            let mut store = chat.hub.store();
            store.ingest(&key, &active_msg, true).unwrap();
            store.ingest(&key, &stuck_msg, true).unwrap();
        }

        let resp = chat.handle(Request::Messages { conversation: key.clone(), page: Page::Newest, limit: 20 });
        let Response::Messages { messages, .. } = resp else {
            panic!("expected messages, got {resp:?}");
        };
        let active_after = messages.iter().find(|m| m.id == "cid-active").expect("active row present");
        assert_eq!(active_after.state, SendState::Pending, "active upload must not be failed at 60s");
        let stuck_after = messages.iter().find(|m| m.id == "cid-stuck").expect("stuck row present");
        assert!(matches!(stuck_after.state, SendState::Failed { .. }), "inactive row past 60s must fail");

        drop(_active_upload);
        assert!(!crate::blobs::upload::is_active(&account, "cid-active"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The introduction over a conversation's first message needs the network's word: a short
    /// cache alone is not the start.
    #[test]
    fn a_page_is_the_start_of_the_history_only_when_the_network_said_so() {
        use crate::adapters;
        use crate::hub::lock;
        use crate::server::Chat;
        use crate::store::{ConversationRow, Store};
        use protocol::{AccountKey, ConversationKind, Key, Message, Network, Page, Request, Response};

        let chat = Chat::new(Store::open(std::path::Path::new(":memory:")).unwrap());
        let account = AccountKey { network: Network::Discord, account: "start-acct".into() };
        let (adapter, ctx, _inbox) = adapters::local(account.clone(), chat.hub.clone());
        lock(&chat.adapters).insert(account.clone(), adapter);
        ctx.conversation(&ConversationRow::new("c1", ConversationKind::Direct, "Ada")).unwrap();
        let page: Vec<Message> = (1..=3).map(|n| Message::plain(&n.to_string(), "ada", "hello", 100 + n, false)).collect();
        ctx.newest_page("c1", &page, true).unwrap();
        ctx.history("c1", &page).unwrap();
        let start = |limit| match chat.handle(Request::Messages { conversation: Key::new(&account, "c1"), page: Page::Newest, limit }) {
            Response::Messages { start, .. } => start,
            other => panic!("expected messages, got {other:?}"),
        };
        assert!(!start(20), "the network has more than this page");
        let older = |page| match chat.handle(Request::Messages { conversation: Key::new(&account, "c1"), page, limit: 20 }) {
            Response::Messages { older, .. } => older,
            other => panic!("expected messages, got {other:?}"),
        };
        assert!(older(Page::Newest), "all that is stored fits the page, and the network has more: the shell must be able to ask");
        assert!(!older(Page::Before { id: "1".into() }), "nothing older is stored");
        ctx.history_starts("c1", &[], Some("1"));
        assert!(!older(Page::Newest), "the first message there ever was");
        assert!(start(20), "nothing is older than the first message");
        assert!(!start(2), "a page that does not reach the first message");
    }

    #[test]
    fn the_first_of_messages_sent_in_one_second_is_the_start_of_the_history() {
        use crate::adapters;
        use crate::server::Chat;
        use crate::store::{ConversationRow, Store};
        use protocol::{AccountKey, ConversationKind, Message, Network};

        let chat = Chat::new(Store::open(std::path::Path::new(":memory:")).unwrap());
        let account = AccountKey { network: Network::Discord, account: "second-acct".into() };
        let (_adapter, ctx, _inbox) = adapters::local(account, chat.hub.clone());
        ctx.conversation(&ConversationRow::new("c1", ConversationKind::Direct, "Ada")).unwrap();
        // Newest first, as most networks send a page.
        let page: Vec<Message> = (1..=3).rev().map(|n| Message::plain(&n.to_string(), "ada", "hello", 100, false)).collect();
        ctx.newest_page("c1", &page, false).unwrap();
        assert_eq!(ctx.note(&format!("{}c1", crate::store::HISTORY_START)).as_deref(), Some("1"));
    }

    #[test]
    fn a_page_the_cache_already_holds_still_says_there_is_more() {
        use crate::adapters;
        use crate::server::Chat;
        use crate::store::{ConversationRow, Store};
        use protocol::{AccountKey, Change, ConversationKind, Message, Network};
        use std::time::Duration;

        let chat = Chat::new(Store::open(std::path::Path::new(":memory:")).unwrap());
        let account = AccountKey { network: Network::Discord, account: "same-acct".into() };
        let (_adapter, ctx, _inbox) = adapters::local(account, chat.hub.clone());
        ctx.conversation(&ConversationRow::new("c1", ConversationKind::Direct, "Ada")).unwrap();
        let page: Vec<Message> = (1..=3).map(|n| Message::plain(&n.to_string(), "ada", "hello", 100 + n, false)).collect();
        ctx.history("c1", &page).unwrap();
        let told = || {
            let since = chat.hub.seq();
            ctx.newest_page("c1", &page, true).unwrap();
            ctx.history("c1", &page).unwrap();
            let (_, _, changes) = chat.hub.wait(since, Duration::ZERO);
            changes.iter().any(|change| matches!(change, Change::Messages { .. }))
        };
        assert!(told(), "the open conversation is read again, now with more above it");
        assert!(!told(), "the same page twice says nothing new");
    }

    #[test]
    fn opening_a_conversation_reports_history_checking_before_its_outcome() {
        use crate::adapters::{self, serve_commands};
        use crate::hub::lock;
        use crate::store::{ConversationRow, Store};
        use protocol::{AccountKey, Change, ConversationKind, HistoryCheck, Key, Link, Message, Network, Page, Request, Response};
        use std::sync::{Arc, Mutex};
        use std::time::{Duration, Instant};

        let chat = Arc::new(super::Chat::new(Store::open(std::path::Path::new(":memory:")).unwrap()));
        let account = AccountKey { network: Network::Slack, account: "history".into() };
        let conversation = Key::new(&account, "c1");
        let (adapter, ctx, rx) = adapters::local(account.clone(), Arc::clone(&chat.hub));
        lock(&chat.adapters).insert(account.clone(), adapter);
        ctx.link(Link::Connected);
        ctx.conversation(&ConversationRow::new("c1", ConversationKind::Channel, "General")).unwrap();
        {
            let mut store = chat.hub.store();
            store.ingest(&conversation, &Message::plain("m1", "Ada", "hello", 10, false), false).unwrap();
        }

        let seq = chat.hub.seq();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_worker = Arc::clone(&seen);
        let hub_worker = Arc::clone(&chat.hub);
        let thread_ctx = ctx.clone();
        let worker = std::thread::spawn(move || {
            serve_commands(
                &thread_ctx,
                rx,
                Duration::ZERO,
                move |_| {
                    let (_, _, changes) = hub_worker.wait(seq, Duration::ZERO);
                    *lock(&seen_worker) = changes;
                    true
                },
                |_| {},
            );
        });

        let answer = chat.handle(Request::Messages { conversation: conversation.clone(), page: Page::Newest, limit: 10 });
        assert!(matches!(answer, Response::Messages { .. }), "{answer:?}");
        let deadline = Instant::now() + Duration::from_secs(5);
        let outcome = loop {
            let (_, _, changes) = chat.hub.wait(seq, Duration::from_millis(20));
            if let Some(change) = changes.into_iter().find(|change| {
                matches!(
                    change,
                    Change::History { check: HistoryCheck::Current | HistoryCheck::Failed, .. }
                )
            }) {
                break change;
            }
            assert!(Instant::now() < deadline, "no history check outcome arrived");
        };
        assert_eq!(outcome, Change::History { conversation: conversation.clone(), check: HistoryCheck::Current });
        let first = lock(&seen).clone();
        assert!(
            first.iter().any(|change| *change == Change::History { conversation: conversation.clone(), check: HistoryCheck::Checking }),
            "checking was emitted before the outcome: {first:?}"
        );
        drop(lock(&chat.adapters).remove(&account));
        worker.join().unwrap();
    }
}
