//! Fluxer, on its public instance or any other. One account is one instance and the session it
//! gave in the browser (`fluxer/signin.rs`): REST for what is asked and sent, one websocket for
//! what happens.
//!
//! Every instance is found by its discovery document, so nothing here knows a Fluxer address but
//! the old names of the public one. What an instance can do and allows (voice, name tags, sizes)
//! is read from the same document.
//!
//! Fluxer keeps Discord's shapes for channels, permissions, messages and text, so those go
//! through the Discord adapter's converters, with the differences taken out in `fluxer/model.rs`
//! and `fluxer/content.rs`. The payloads sent to the gateway are the Fluxer SDK's types
//! (`neptunium-model`). Its HTTP and gateway crates are not used: they bring an async runtime
//! and a TLS stack of their own.
//!
//! An account hears everything in its small servers. A server of more than 250 people says only
//! that something was written, until it is looked at; the one on screen is asked for in full
//! (`live.rs`, `rewatch`), and its channels are read again when they are opened.
//!
//! Not yet: video, screen shares, stage channels as calls, a forum's list of posts, folders and
//! channels changed from here. See `docs/parity.md` for what each network offers.

mod api;
mod content;
mod gateway;
mod live;
mod model;
mod people;
mod serve;
pub mod signin;
mod voice;

use super::discord::model::{number, Channel, Member, User};
use super::{keep_connected, serve_commands, Command, Context, Failure, Signed};
use crate::hub::lock;
use api::{Api, Fault, Site};
use e2ee::Zeroizing;
use model::{GuildInfo, Quiet};
use neptunium_model::gateway::payload::outgoing::PresenceStatus;
use protocol::{Capabilities, EmojiScope, MentionFormat, Network, Presence, Relation};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

/// Messages in one page.
const PAGE: usize = 50;
/// The most names, and members of one server, held in memory. More are read as they are met.
const KEEP: usize = 5000;
/// The pause after a history fetch, to stay well inside the instance's rate limit.
const PACE: Duration = Duration::from_millis(150);
/// People in a group beside us.
const GROUP: u32 = 9;

/// One instance and the session on it. The token is never in `Debug` or a log line.
#[derive(Clone, Serialize, Deserialize)]
struct Saved {
    url: String,
    token: String,
    user_id: String,
    #[serde(default)]
    username: String,
    #[serde(default)]
    name: String,
}

impl std::fmt::Debug for Saved {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Saved {{ url: {:?}, user_id: {:?}, token: .. }}", self.url, self.user_id)
    }
}

impl Saved {
    fn host(&self) -> &str {
        self.url.split("://").nth(1).unwrap_or(&self.url).split('/').next().unwrap_or_default()
    }

    /// Stable across restarts and safe as a file name. Two instances can hold one user id, so
    /// the host is part of it.
    fn account(&self) -> String {
        let host: String = self.host().chars().map(|c| if c.is_ascii_alphanumeric() || c == '.' || c == '-' { c } else { '_' }).collect();
        format!("{host}-{}", self.user_id)
    }
}

/// Whether an id from an instance is safe in a path, a file name and an account's key. Fluxer's
/// are numbers.
fn safe_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 32 && id.bytes().all(|byte| byte.is_ascii_digit())
}

fn parse(session: &str) -> Result<Saved, String> {
    let mut saved: Saved = serde_json::from_str(session).map_err(|_| "the Fluxer session is unreadable".to_owned())?;
    saved.url = signin::address(&saved.url).ok_or("the Fluxer instance's address is not allowed")?;
    if saved.token.is_empty() || saved.token.chars().any(|c| c.is_control() || c.is_whitespace()) || !safe_id(&saved.user_id) {
        return Err("the Fluxer session is incomplete".to_owned());
    }
    Ok(saved)
}

/// One saved session, or every one in an array.
fn rows(session: &str) -> Result<Vec<Saved>, String> {
    match serde_json::from_str::<Value>(session) {
        Ok(Value::Array(all)) if !all.is_empty() => all.iter().map(|row| parse(&row.to_string())).collect(),
        Ok(Value::Array(_)) => Err("the Fluxer session is incomplete".to_owned()),
        _ => Ok(vec![parse(session)?]),
    }
}

/// The shape sessions are stored in: one object for one, an array for several.
fn stored(kept: &[Saved]) -> Option<String> {
    match kept {
        [] => None,
        [one] => serde_json::to_string(one).ok(),
        many => serde_json::to_string(many).ok(),
    }
}

/// Adds a session to the stored ones. The same person on the same instance is replaced.
pub(crate) fn combine(existing: &str, fresh: &str) -> Result<String, String> {
    let fresh = parse(fresh)?;
    // Stored sessions nobody can read are replaced, not kept unreadable beside a good one.
    let mut kept = rows(existing).unwrap_or_default();
    match kept.iter_mut().find(|row| row.account() == fresh.account()) {
        Some(row) => *row = fresh,
        None => kept.push(fresh),
    }
    stored(&kept).ok_or_else(|| "the Fluxer session could not be kept".to_owned())
}

/// The stored sessions without one account, or `None` when it was the last.
pub fn without(session: &str, account: &str) -> Option<String> {
    let mut kept = rows(session).ok()?;
    kept.retain(|row| row.account() != account);
    stored(&kept)
}

pub fn supported() -> bool {
    true
}

/// The accounts in a stored session. Nothing is asked of the network.
pub fn accounts(session: &str) -> Result<Vec<Signed>, String> {
    rows(session)?
        .into_iter()
        .map(|saved| {
            let name = [saved.name.as_str(), saved.username.as_str()].into_iter().find(|name| !name.is_empty()).unwrap_or("Fluxer");
            Ok(Signed {
                account: saved.account(),
                name: format!("{name} · {}", saved.host()),
                session: serde_json::to_string(&saved).map_err(|_| "the Fluxer session could not be kept".to_owned())?,
            })
        })
        .collect()
}

/// What this adapter does. The shell draws a button only for what is said here.
fn capabilities(text_limit: u32, max_file: u64, max_files: u32, everywhere: bool) -> Capabilities {
    Capabilities {
        max_file_bytes: max_file,
        max_files,
        text_limit,
        spoiler: true,
        alt_text: true,
        voice_notes: true,
        presence_status: true,
        search: true,
        search_global: true,
        custom_emoji: if everywhere { EmojiScope::All } else { EmojiScope::Space },
        stickers: true,
        silent: true,
        suppress_embeds: true,
        reply_ping: true,
        timed_mute: true,
        reply: true,
        edit: true,
        delete: true,
        threads: true,
        pins: true,
        forward: true,
        polls: Some(protocol::PollCapabilities { max_options: 10, max_duration_secs: 7 * 24 * 3600, multiple: true, anonymous: true }),
        reactions: true,
        reactors: true,
        mention_format: MentionFormat::Discord,
        blocks: true,
        add_friend_by_username: true,
        friend_nickname: true,
        person_notes: true,
        join_space_by_invite: true,
        leave_space: true,
        close_direct: true,
        groups: GROUP,
        group_calls: true,
        mentions_history: true,
        ..Capabilities::default()
    }
}

pub fn capability_ceiling() -> Capabilities {
    capabilities(4000, 500 * 1024 * 1024, 10, true)
}

pub(crate) fn call_support() -> protocol::CallSupport {
    protocol::CallSupport::Native
}

pub fn reaction_rules() -> protocol::ReactionRules {
    protocol::ReactionRules { custom: EmojiScope::Space, distinct: 30, ..protocol::ReactionRules::default() }
}

/// An instance and the account's way to ask it.
struct Home {
    site: Site,
    api: Api,
}

/// Somebody in a server, as their messages there show them.
#[derive(Debug, Clone, Default)]
struct Seat {
    nick: String,
    roles: Vec<u64>,
}

/// A direct or group conversation.
#[derive(Debug, Clone, Default)]
struct Private {
    group: bool,
    owner: String,
    /// Everyone but us.
    people: Vec<String>,
    /// The group has a name of its own.
    named: bool,
}

#[derive(Default)]
struct State {
    premium: bool,
    status: String,
    users: HashMap<String, String>,
    relations: HashMap<String, Relation>,
    guilds: HashMap<String, GuildInfo>,
    /// Servers of more than 250 people: told in full only while looked at.
    large: HashSet<String>,
    seats: HashMap<String, HashMap<String, Seat>>,
    /// Servers in the order the user keeps them.
    order: Vec<String>,
    privates: HashMap<String, Private>,
    /// Threads that are not in a server's list, and the server each is in.
    threads: HashMap<String, String>,
    quiet_directs: Quiet,
    /// Conversations whose stored messages reach to now, so opening one asks nothing.
    covered: HashSet<String>,
    notes: HashMap<String, String>,
    /// The server and channel on screen, as the gateway was last told.
    watched: Option<(String, Option<String>)>,
    list: Option<live::List>,
    /// When the next mute runs out.
    /// The last search for people: its number, and what was typed.
    finding: (u64, String),
    unmute_at: Option<i64>,
    voice: voice::Voice,
}

struct Fluxer {
    ctx: Context,
    me: String,
    url: String,
    token: Zeroizing<String>,
    home: Mutex<Option<Arc<Home>>>,
    state: Mutex<State>,
    outbox: gateway::Outbox,
    session: Mutex<gateway::Session>,
    /// A session is up: what is queued may go.
    up: AtomicBool,
    /// This account, for a thread that sends a file or places a ring.
    itself: Weak<Fluxer>,
    /// The API refused the session: the gateway's thread ends the account.
    expired: AtomicBool,
}

impl Fluxer {
    /// The instance, read again.
    fn fresh_home(&self) -> Result<Arc<Home>, Fault> {
        let site = api::discover(&self.url)?;
        let home = Arc::new(Home { api: Api::new(&site, &self.token), site });
        *lock(&self.home) = Some(home.clone());
        Ok(home)
    }

    /// The instance, as last read.
    fn home(&self) -> Result<Arc<Home>, Fault> {
        let known = lock(&self.home).clone();
        match known {
            Some(home) => Ok(home),
            None => self.fresh_home(),
        }
    }

    fn call(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Value, Fault> {
        // Ids come from the shell and from the instance. None may lead to another route.
        if path.contains("..") || path.contains("//") || path.bytes().any(|byte| !(byte.is_ascii_graphic()) || matches!(byte, b'#' | b'\\')) {
            return Err(Fault::said("That id is not valid."));
        }
        let answer = self.home()?.api.call(method, path, body);
        if matches!(answer, Err(Fault::SignedOut)) {
            // Asking again with a refused session counts against the address. Nobody does.
            self.expired.store(true, std::sync::atomic::Ordering::Relaxed);
            self.outbox.wake();
        }
        answer
    }

    fn get(&self, path: &str) -> Result<Value, Fault> {
        self.call("GET", path, None)
    }

    /// The most a file may be for this account.
    fn max_file(&self, site: &Site) -> u64 {
        if lock(&self.state).premium { site.premium_max_file } else { site.max_file }
    }

    fn own_presence(&self) -> Option<PresenceStatus> {
        Some(match lock(&self.state).status.as_str() {
            "online" => PresenceStatus::Online,
            "idle" => PresenceStatus::Idle,
            "dnd" => PresenceStatus::DoNotDisturb,
            "invisible" => PresenceStatus::Invisible,
            _ => return None,
        })
    }

    /// Says a thing went wrong where nobody waits for the answer.
    fn report(&self, what: &str, done: Result<(), Fault>) {
        if let Err(fault) = done {
            tracing::warn!("chatd: Fluxer: {what}: {}", super::net::redact(fault.words()));
        }
    }
}

fn presence_of(status: &str) -> Presence {
    match status {
        "online" => Presence::Online,
        "idle" => Presence::Idle,
        "dnd" => Presence::Dnd,
        "offline" | "invisible" => Presence::Offline,
        _ => Presence::Unknown,
    }
}

pub fn start(ctx: Context, session: &str, inbox: Receiver<Command>) -> Result<(), String> {
    let saved = parse(session)?;
    let outbox = gateway::Outbox::new().map_err(|err| format!("Fluxer's connection could not be set up: {err}"))?;
    let fluxer = Arc::new_cyclic(|itself| Fluxer {
        itself: itself.clone(),
        me: saved.user_id.clone(),
        url: saved.url.clone(),
        token: Zeroizing::new(saved.token),
        home: Mutex::new(None),
        state: Mutex::new(State::default()),
        outbox,
        session: Mutex::new(gateway::Session::default()),
        up: AtomicBool::new(false),
        expired: AtomicBool::new(false),
        ctx,
    });
    let commands = fluxer.clone();
    std::thread::Builder::new()
        .name("fluxer".into())
        .spawn(move || keep_connected(&fluxer.ctx, || fluxer.connect()))
        .map_err(|err| err.to_string())?;
    std::thread::Builder::new()
        .name("fluxer-commands".into())
        .spawn(move || serve_commands(&commands.ctx, inbox, PACE, |id| commands.backfill(id), |command| commands.serve(command)))
        .map_err(|err| err.to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(url: &str, id: &str) -> String {
        json!({"url": url, "token": "flx_secret", "user_id": id, "username": "ada", "name": "Ada"}).to_string()
    }

    #[test]
    fn two_instances_are_two_accounts_and_a_new_sign_in_replaces_the_old() {
        let one = session("https://chat.example.com", "1");
        let both = combine(&one, &session("https://fluxer.com", "1")).unwrap();
        let names: Vec<String> = accounts(&both).unwrap().into_iter().map(|signed| signed.account).collect();
        assert_eq!(names, ["chat.example.com-1", "fluxer.com-1"]);
        let again = combine(&both, &session("https://chat.example.com", "1").replace("flx_secret", "flx_newer")).unwrap();
        assert_eq!(accounts(&again).unwrap().len(), 2);
        assert!(again.contains("flx_newer"));
        let left = without(&again, "fluxer.com-1").unwrap();
        assert_eq!(accounts(&left).unwrap()[0].name, "Ada · chat.example.com");
        assert_eq!(without(&left, "chat.example.com-1"), None);
    }

    #[test]
    fn a_session_that_could_leak_is_refused_and_none_is_printed() {
        assert!(parse(&session("http://chat.example.com", "1")).is_err());
        assert!(parse(&session("https://chat.example.com", "../1")).is_err());
        let saved = parse(&session("https://chat.example.com", "1")).unwrap();
        assert!(!format!("{saved:?}").contains("flx_secret"));
    }
}
