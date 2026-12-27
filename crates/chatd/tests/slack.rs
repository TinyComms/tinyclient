//! Runs the real chatd against a local fake of Slack and asks it, over its own socket, what the
//! shell would ask.
//!
//! The fake is an HTTP server and a websocket server on localhost. It answers Slack's methods
//! from the hand-written payloads in `fixtures/slack/`, records what it was sent, and pushes
//! socket events when a test tells it to. Nothing here reaches Slack, the keychain or the real
//! support directory.

use protocol::{
    read_frame, write_frame, AccountKey, Badge, CallSupport, Change, Conversation, ConversationKind,
    ErrorCode, Group, GroupKind, HistoryCheck, InboxFilter, Key, Link, MediaKind, MentionKind, Message,
    MessageKind, Network, Page, Presence, ReactionSet, EmojiScope, Relation, Request, Response, SendState, Style, Watching,
};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use protocol::ChatStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::sleep;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tungstenite::handshake::server::{Request as Upgrade, Response as Upgraded};

fn agent() -> &'static str {
    chatd::adapters::net::browser()
}
const COOKIE: &str = "xoxd-fake%2Bcookie%3D";
const ALPHA: &str = "xoxc-alpha";
const BETA: &str = "xoxc-beta";
/// The thread the fixtures hang off `#general`.
const ROOT: &str = "1760000200.000200";

fn team(token: &str) -> &'static str {
    if token == BETA {
        "T02BETA"
    } else {
        "T01ALPHA"
    }
}

fn me(token: &str) -> &'static str {
    if token == BETA {
        "U0ME2"
    } else {
        "U0ME"
    }
}

/// One request the fake received.
#[derive(Clone, Debug)]
struct Call {
    method: String,
    token: String,
    params: HashMap<String, String>,
    user_agent: String,
    cookie: String,
    /// The body's length: what an upload carried.
    bytes: usize,
    at: Instant,
}

/// One websocket handshake the fake received.
#[derive(Clone, Debug)]
struct Shake {
    token: String,
    user_agent: String,
    cookie: String,
}

struct Reply {
    status: &'static str,
    retry_after: Option<u64>,
    kind: &'static str,
    /// A `d` cookie this answer reissues.
    cookie: Option<String>,
    body: Vec<u8>,
}

fn ok(body: Value) -> Reply {
    Reply {
        status: "200 OK",
        retry_after: None,
        kind: "application/json",
        cookie: None,
        body: body.to_string().into_bytes(),
    }
}

fn limited(seconds: u64) -> Reply {
    Reply {
        status: "429 Too Many Requests",
        retry_after: Some(seconds),
        kind: "application/json",
        cookie: None,
        body: Vec::new(),
    }
}

/// The direct conversations a busy workspace has unread beside the fixtures', oldest first:
/// more than may be warmed.
const BUSY: [&str; 7] = ["D1A", "D1B", "D1C", "D1D", "D1E", "D1F", "D1G"];

fn refused(error: &str) -> Reply {
    ok(json!({"ok": false, "error": error}))
}

/// Holds one API method's answer until the test has observed what came before it.
struct Gate {
    open: Mutex<bool>,
    cv: Condvar,
}

impl Gate {
    fn new() -> Arc<Self> {
        Arc::new(Gate { open: Mutex::new(false), cv: Condvar::new() })
    }

    fn wait(&self) {
        let mut open = self.open.lock().unwrap();
        while !*open {
            open = self.cv.wait(open).unwrap();
        }
    }

    fn release(&self) {
        *self.open.lock().unwrap() = true;
        self.cv.notify_all();
    }
}

struct Fake {
    /// `http://127.0.0.1:port`, which also stands in for `https://files.slack.com`.
    base: String,
    calls: Mutex<Vec<Call>>,
    gate: Mutex<Option<(String, Arc<Gate>)>>,
    shakes: Mutex<Vec<Shake>>,
    sockets: Mutex<HashMap<String, Sender<String>>>,
    /// Frames chatd sent on its sockets, by token.
    heard: Mutex<Vec<(String, Value)>>,
    revoked: Mutex<Vec<String>>,
    posted: AtomicU32,
    /// The first workspace has [`BUSY`] unread as well.
    busy: AtomicBool,
    /// Methods that answer with an error instead, by name.
    refusing: Mutex<HashMap<String, String>>,
    /// A `d` cookie to reissue on the first workspace's next `conversations.mark`.
    reissue: Mutex<Option<String>>,
    /// "limit once" has been limited.
    limited: AtomicBool,
    /// Optional override for `dnd.info` response.
    dnd_info: Mutex<Option<Value>>,
    /// Channel bookmarks keyed by channel_id.
    bookmarks: Mutex<HashMap<String, Vec<Value>>>,
    /// Optional override for `drafts.list` response.
    drafts_list: Mutex<Option<Value>>,
    /// Optional override for C0DEP's `conversations.history` response.
    dep_history: Mutex<Option<Value>>,
    /// Scheduled messages keyed by scheduled_message_id.
    scheduled: Mutex<Vec<Value>>,
    /// Custom emoji uploaded via `emoji.add` (name -> url).
    added_emoji: Mutex<HashMap<String, String>>,
    /// Mutable user groups for `usergroups.list` / `create` / `update` / `users.update`.
    usergroups: Mutex<Option<Vec<Value>>>,
    /// Optional override for `users.channelSections.list`.
    sections_override: Mutex<Option<Value>>,
    /// Optional override for `users.prefs.get`.
    prefs_override: Mutex<Option<Value>>,
    /// Optional extra users for `users.info` / `edge:users/info`.
    extra_users: Mutex<Vec<Value>>,
    /// Fields merged onto the signed-in user (`U0ME` / `U0ME2`) for `users.info`.
    self_user: Mutex<Option<Value>>,
    /// Optional extra channels returned by `users.conversations`.
    extra_conversations: Mutex<Vec<Value>>,
    /// Optional override for `search.messages` (fn of page -> Value).
    search_override: Mutex<Option<Value>>,
    /// Optional paged `search.messages` pages (1-indexed).
    search_pages: Mutex<Vec<Value>>,
    /// Optional response for `search.files`.
    search_files: Mutex<Option<Value>>,
    /// Optional response for `search.modules`.
    search_modules: Mutex<Option<Value>>,
}

fn unescape(text: &str) -> String {
    let bytes = text.as_bytes();
    let (mut out, mut at) = (Vec::with_capacity(bytes.len()), 0);
    while at < bytes.len() {
        let hex = bytes.get(at + 1..at + 3).and_then(|hex| std::str::from_utf8(hex).ok());
        match (bytes[at], hex.and_then(|hex| u8::from_str_radix(hex, 16).ok())) {
            (b'%', Some(byte)) => {
                out.push(byte);
                at += 3;
                continue;
            }
            (b'+', _) => out.push(b' '),
            (byte, _) => out.push(byte),
        }
        at += 1;
    }
    String::from_utf8(out).unwrap()
}

fn form(body: &[u8]) -> HashMap<String, String> {
    let body = std::str::from_utf8(body).unwrap();
    let pairs = body.split('&').filter_map(|pair| pair.split_once('='));
    pairs.map(|(name, value)| (unescape(name), unescape(value))).collect()
}

fn multipart(body: &[u8], boundary: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let delim = format!("--{boundary}");
    let text = String::from_utf8_lossy(body);
    for part in text.split(&delim) {
        let Some((head, rest)) = part.split_once("\r\n\r\n") else {
            continue;
        };
        let value = rest.strip_suffix("\r\n").unwrap_or(rest);
        let Some(name_start) = head.find("name=\"") else {
            continue;
        };
        let after = &head[name_start + 6..];
        let Some(name_end) = after.find('"') else {
            continue;
        };
        let name = &after[..name_end];
        if let Some(fn_start) = head.find("filename=\"") {
            let fn_after = &head[fn_start + 10..];
            if let Some(fn_end) = fn_after.find('"') {
                out.insert(format!("{name}:filename"), fn_after[..fn_end].to_owned());
            }
            out.insert(format!("{name}:len"), value.len().to_string());
        } else {
            out.insert(name.to_owned(), value.to_owned());
        }
    }
    out
}

impl Fake {
    fn start() -> (Arc<Fake>, String) {
        let http = TcpListener::bind("127.0.0.1:0").unwrap();
        let socket = TcpListener::bind("127.0.0.1:0").unwrap();
        let fake = Arc::new(Fake {
            base: format!("http://{}", http.local_addr().unwrap()),
            calls: Mutex::default(),
            gate: Mutex::default(),
            shakes: Mutex::default(),
            sockets: Mutex::default(),
            heard: Mutex::default(),
            revoked: Mutex::default(),
            posted: AtomicU32::new(0),
            busy: AtomicBool::new(false),
            refusing: Mutex::default(),
            reissue: Mutex::default(),
            limited: AtomicBool::new(false),
            dnd_info: Mutex::default(),
            bookmarks: Mutex::new(HashMap::from([(
                "C0GEN".to_owned(),
                vec![
                    json!({"id": "Bk1", "channel_id": "C0GEN", "title": "Runbook", "link": "https://docs.example.com/runbook", "emoji": ":book:", "type": "link"}),
                    json!({"id": "Bk2", "channel_id": "C0GEN", "title": "Team Canvas", "link": "https://alpha.slack.com/docs/T01ALPHA/F0CANVAS", "emoji": "", "type": "canvas"}),
                ],
            )])),
            drafts_list: Mutex::default(),
            dep_history: Mutex::default(),
            scheduled: Mutex::default(),
            added_emoji: Mutex::default(),
            usergroups: Mutex::default(),
            sections_override: Mutex::default(),
            prefs_override: Mutex::default(),
            extra_users: Mutex::default(),
            self_user: Mutex::default(),
            extra_conversations: Mutex::default(),
            search_override: Mutex::default(),
            search_pages: Mutex::default(),
            search_files: Mutex::default(),
            search_modules: Mutex::default(),
        });
        let socket_url = format!("ws://{}/", socket.local_addr().unwrap());
        for (listener, serve) in [(http, Fake::http as fn(Arc<Fake>, TcpStream)), (socket, Fake::socket)] {
            let fake = fake.clone();
            std::thread::spawn(move || {
                for stream in listener.incoming().flatten() {
                    let fake = fake.clone();
                    std::thread::spawn(move || serve(fake, stream));
                }
            });
        }
        (fake, socket_url)
    }

    /// A payload from `fixtures/slack/<team>/<name>.json`.
    fn fixture(&self, token: &str, name: &str) -> Option<Value> {
        let path = format!("{}/tests/fixtures/slack/{}/{name}.json", env!("CARGO_MANIFEST_DIR"), team(token));
        let text = std::fs::read_to_string(path).ok()?;
        let encoded = self.base.replace(':', "%3A").replace('/', "%2F");
        let text = text.replace("https://files.slack.com", &self.base).replace("https%3A%2F%2Ffiles.slack.com", &encoded);
        Some(serde_json::from_str(&text).unwrap())
    }

    fn user(&self, token: &str, id: &str) -> Option<Value> {
        // Not in the fixture: a Slack Connect person, so the documented `users.info` path runs
        // and the people-count fixtures stay as they are.
        if token == ALPHA && id == "U0NIA" {
            return Some(json!({
                "id": "U0NIA", "team_id": "T0NORTH", "name": "nia", "deleted": false,
                "real_name": "Nia North", "is_bot": false, "is_app_user": false, "is_stranger": true,
                "profile": {"title": "Buyer", "real_name": "Nia North", "display_name": "Nia North",
                            "status_text": "", "status_emoji": "", "team": "T0NORTH"},
            }));
        }
        let users = self.fixture(token, "users")?;
        let mut found = if let Some(user) = users.as_array()?.iter().find(|user| user["id"] == id) {
            user.clone()
        } else {
            self.extra_users.lock().unwrap().iter().find(|user| user["id"] == id).cloned()?
        };
        if id == me(token) {
            if let Some(over) = self.self_user.lock().unwrap().clone() {
                if let (Some(base), Some(extra)) = (found.as_object_mut(), over.as_object()) {
                    for (key, value) in extra {
                        base.insert(key.clone(), value.clone());
                    }
                }
            }
        }
        Some(found)
    }

    // HTTP.

    fn http(self: Arc<Fake>, stream: TcpStream) {
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut out = stream;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                return;
            }
            let path = line.split_whitespace().nth(1).unwrap_or("/").to_owned();
            let mut headers = HashMap::new();
            loop {
                let mut header = String::new();
                if reader.read_line(&mut header).unwrap_or(0) == 0 {
                    return;
                }
                match header.trim_end().split_once(':') {
                    Some((name, value)) => headers.insert(name.to_ascii_lowercase(), value.trim().to_owned()),
                    None => break,
                };
            }
            let length = headers.get("content-length").and_then(|length| length.parse().ok()).unwrap_or(0);
            let mut body = vec![0; length];
            if reader.read_exact(&mut body).is_err() {
                return;
            }
            let reply = self.answer(&path, &headers, &body);
            let mut more = reply.retry_after.map_or_else(String::new, |seconds| format!("Retry-After: {seconds}\r\n"));
            if let Some(cookie) = reply.cookie {
                more.push_str(&format!("Set-Cookie: d={cookie}; Path=/; Domain=.slack.com; Secure; HttpOnly\r\n"));
            }
            let head = format!(
                "HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\n{more}\r\n",
                reply.status,
                reply.kind,
                reply.body.len()
            );
            if out.write_all(head.as_bytes()).and_then(|()| out.write_all(&reply.body)).is_err() {
                return;
            }
        }
    }

    fn answer(&self, path: &str, headers: &HashMap<String, String>, body: &[u8]) -> Reply {
        let header = |name: &str| headers.get(name).cloned().unwrap_or_default();
        let mut call = Call {
            method: String::new(),
            token: String::new(),
            params: HashMap::new(),
            user_agent: header("user-agent"),
            cookie: header("cookie"),
            bytes: body.len(),
            at: Instant::now(),
        };
        if let Some(method) = path.strip_prefix("/api/") {
            call.method = method.to_owned();
            let ct = header("content-type");
            if let Some(boundary) = ct.split("boundary=").nth(1) {
                call.params = multipart(body, boundary.trim());
            } else {
                call.params = form(body);
            }
            call.token = call.params.get("token").cloned().unwrap_or_default();
            self.calls.lock().unwrap().push(call.clone());
            return self.api(&call);
        }
        if let Some(rest) = path.strip_prefix("/cache/") {
            let asked: Value = serde_json::from_slice(body).unwrap();
            let (space, method) = rest.split_once('/').unwrap();
            call.method = format!("edge:{method}");
            call.token = asked["token"].as_str().unwrap_or_default().to_owned();
            if let Some(query) = asked["query"].as_str() {
                call.params.insert("query".to_owned(), query.to_owned());
            }
            self.calls.lock().unwrap().push(call.clone());
            assert_eq!(space, team(&call.token), "the edge cache is asked under the workspace's own id");
            return self.edge(&call.token, method, &asked);
        }
        // A file: an upload, a thumbnail, a picture, or a clip WebVTT track.
        call.method = format!("file:{path}");
        call.token = header("authorization").trim_start_matches("Bearer ").to_owned();
        self.calls.lock().unwrap().push(call);
        if path.ends_with(".vtt") {
            let vtt = "WEBVTT\n\n00:00:00.500 --> 00:00:03.200\n<v Ana>Quick deploy update for everyone.</v>\n\n00:00:03.500 --> 00:00:07.000\nCanary is green and traffic is at 50%.\n";
            return Reply {
                status: "200 OK",
                retry_after: None,
                kind: "text/vtt",
                cookie: None,
                body: vtt.as_bytes().to_vec(),
            };
        }
        Reply {
            status: "200 OK",
            retry_after: None,
            kind: "image/png",
            cookie: None,
            body: b"\x89PNG\r\n\x1a\nnot really".to_vec(),
        }
    }

    fn api(&self, call: &Call) -> Reply {
        let gate = self.gate.lock().unwrap().as_ref().filter(|(method, _)| *method == call.method).map(|(_, gate)| gate.clone());
        if let Some(gate) = gate {
            gate.wait();
        }
        let token = call.token.as_str();
        if self.revoked.lock().unwrap().iter().any(|revoked| revoked == token) {
            return refused("invalid_auth");
        }
        if let Some(error) = self.refusing.lock().unwrap().get(&call.method) {
            return refused(error);
        }
        let param = |name: &str| call.params.get(name).map(String::as_str).unwrap_or("");
        let channel = param("channel");
        let busy = token == ALPHA && self.busy.load(Ordering::Relaxed);
        // What Slack tells every client of the workspace once it has done what was asked.
        let echo = |event: Value| {
            let socket = self.sockets.lock().unwrap().get(token).cloned();
            std::thread::spawn(move || {
                sleep(Duration::from_millis(300));
                if let Some(socket) = socket {
                    let _ = socket.send(event.to_string());
                }
            });
        };
        let found = match call.method.as_str() {
            "chat.postMessage" => return self.post(call),
            "chat.command" => {
                if channel.is_empty() || param("command").is_empty() {
                    return refused("invalid_arguments");
                }
                Some(json!({"ok": true, "response": format!("Ran {} {}", param("command"), param("text"))}))
            }
            "chat.meMessage" => {
                let text = param("text");
                if channel.is_empty() || text.is_empty() {
                    return refused("no_text");
                }
                let n = self.posted.fetch_add(1, Ordering::Relaxed) + 1;
                let ts = format!("17600025{n:02}.000100");
                Some(json!({
                    "ok": true,
                    "channel": channel,
                    "ts": ts,
                }))
            }
            "commands.list" => Some(json!({
                "ok": true,
                "commands": [
                    {"command": "/deploy", "description": "Deploy a service", "usage": "[service] [env]"},
                    {"command": "/standup", "description": "Start standup check-in", "usage": ""}
                ]
            })),
            "reactions.get" => Some(json!({
                "ok": true,
                "type": "message",
                "channel": channel,
                "message": {
                    "type": "message",
                    "ts": param("timestamp"),
                    "reactions": [
                        {"name": "tada", "users": ["U0BEN", "U0ME"], "count": 2},
                        {"name": "+1::skin-tone-4", "users": ["U0ANA"], "count": 1},
                        {"name": "partyparrot", "users": ["U0BEN", "U0UNCACHED"], "count": 2},
                    ],
                },
            })),
            method @ ("reactions.add" | "reactions.remove") => {
                if param("name") == "no_entry_sign" {
                    return refused("too_many_reactions");
                }
                echo(json!({
                    "type": if method == "reactions.add" { "reaction_added" } else { "reaction_removed" },
                    "user": me(token), "reaction": param("name"), "item_user": "U0ANA",
                    "item": {"type": "message", "channel": channel, "ts": param("timestamp")}, "event_ts": "1760002000.000000",
                }));
                Some(json!({"ok": true}))
            }
            "chat.update" => {
                let message = json!({
                    "type": "message", "user": me(token), "team": team(token), "text": param("text"),
                    "edited": {"user": me(token), "ts": "1760002001.000000"},
                });
                let mut changed = message.clone();
                changed["ts"] = param("ts").into();
                echo(json!({
                    "type": "message", "subtype": "message_changed", "hidden": true, "channel": channel,
                    "ts": "1760002001.000000", "event_ts": "1760002001.000000", "message": changed,
                }));
                Some(json!({"ok": true, "channel": channel, "ts": param("ts"), "text": param("text"), "message": message}))
            }
            "chat.delete" => {
                echo(json!({
                    "type": "message", "subtype": "message_deleted", "hidden": true, "channel": channel,
                    "deleted_ts": param("ts"), "ts": "1760002002.000000", "event_ts": "1760002002.000000",
                }));
                Some(json!({"ok": true, "channel": channel, "ts": param("ts")}))
            }
            "users.setPresence" | "users.prefs.setNotifications" => Some(json!({"ok": true})),
            "files.getUploadURLExternal" => {
                let id = format!("F0UP{}", param("filename").len());
                Some(json!({"ok": true, "upload_url": format!("{}/upload/v1/{id}", self.base), "file_id": id}))
            }
            "files.completeUploadExternal" => {
                // Slack shares the files, then tells every client of the message holding them.
                let files: Value = serde_json::from_str(param("files")).unwrap();
                let shared: Vec<Value> = files
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|file| {
                        let subtype = file["subtype"].as_str().unwrap_or("");
                        let mime = match subtype {
                            "slack_audio" => "audio/ogg",
                            "slack_video" => "video/mp4",
                            _ => "text/plain",
                        };
                        let mut out = json!({
                            "id": file["id"],
                            "name": file["title"],
                            "title": file["title"],
                            "mimetype": mime,
                            "size": 3,
                            "url_private": format!("https://files.slack.com/files-pri/{}-{}/f", team(token), file["id"].as_str().unwrap()),
                        });
                        if !subtype.is_empty() {
                            out["subtype"] = subtype.into();
                        }
                        if let Some(ms) = file["duration_ms"].as_u64() {
                            out["duration_ms"] = ms.into();
                        }
                        if let Some(wave) = file["audio_wave_samples"].as_array() {
                            out["audio_wave_samples"] = Value::Array(wave.clone());
                        }
                        out
                    })
                    .collect();
                let number = self.posted.fetch_add(1, Ordering::Relaxed) + 1;
                let ts = format!("17600020{number:02}.{number:06}");
                let mut event = json!({"type": "message", "subtype": "file_share", "user": me(token), "channel": param("channel_id"),
                                       "text": param("initial_comment"), "ts": ts, "files": shared, "upload": true});
                if !param("thread_ts").is_empty() {
                    event["thread_ts"] = param("thread_ts").into();
                }
                echo(event);
                Some(json!({"ok": true, "files": files}))
            }
            "chat.scheduleMessage" => {
                let mut list = self.scheduled.lock().unwrap();
                let id = if list.is_empty() {
                    "Q0SCHED".to_owned()
                } else {
                    format!("Q0SCHED{}", list.len() + 1)
                };
                let post_at = param("post_at").parse::<i64>().unwrap();
                let mut entry = json!({
                    "id": id,
                    "channel_id": channel,
                    "post_at": post_at,
                    "date_created": 1760000900,
                    "text": param("text"),
                });
                if !param("thread_ts").is_empty() {
                    entry["thread_ts"] = param("thread_ts").into();
                }
                list.push(entry);
                Some(json!({
                    "ok": true, "channel": channel, "scheduled_message_id": id, "post_at": post_at,
                    "message": {"type": "message", "user": me(token), "text": param("text"), "bot_id": null},
                }))
            }
            "chat.scheduledMessages.list" => {
                let list = self.scheduled.lock().unwrap();
                let filtered: Vec<Value> = list
                    .iter()
                    .filter(|item| channel.is_empty() || item["channel_id"].as_str() == Some(channel))
                    .cloned()
                    .collect();
                Some(json!({"ok": true, "scheduled_messages": filtered}))
            }
            "chat.deleteScheduledMessage" => {
                let target = param("scheduled_message_id");
                let mut list = self.scheduled.lock().unwrap();
                let before = list.len();
                list.retain(|item| item["id"].as_str() != Some(target));
                if list.len() == before {
                    return refused("invalid_scheduled_message_id");
                }
                Some(json!({"ok": true}))
            }
            "users.profile.set" => {
                let asked: Value = serde_json::from_str(param("profile")).unwrap();
                let mut profile = self.user(token, me(token)).unwrap()["profile"].clone();
                profile["status_text"] = asked["status_text"].clone();
                // Slack echoes the requested emoji, or defaults to speech_balloon when words have no emoji.
                let requested_emoji = asked["status_emoji"].as_str().unwrap_or("");
                let emoji = if !requested_emoji.is_empty() {
                    requested_emoji
                } else if asked["status_text"] == "" {
                    ""
                } else {
                    ":speech_balloon:"
                };
                profile["status_emoji"] = emoji.into();
                profile["status_expiration"] = asked["status_expiration"].clone();
                Some(json!({"ok": true, "username": "justin", "profile": profile}))
            }
            "client.counts" if busy => {
                let mut counts = self.fixture(token, "client.counts").unwrap();
                for (at, id) in BUSY.iter().enumerate() {
                    let latest = format!("17600004{at:02}.000000");
                    counts["ims"].as_array_mut().unwrap().push(json!({
                        "id": id, "last_read": "1760000000.000000", "latest": latest, "updated": latest,
                        "history_invalid": "0", "mention_count": 1, "has_unreads": true,
                    }));
                }
                Some(counts)
            }
            "users.conversations" if busy => {
                let mut listed = self.fixture(token, "users.conversations").unwrap();
                for id in BUSY {
                    listed["channels"].as_array_mut().unwrap().push(json!({
                        "id": id, "created": 1700000000, "is_im": true, "is_org_shared": false, "user": "U0ZOE",
                    }));
                }
                Some(listed)
            }
            "users.conversations" => {
                let mut listed = self.fixture(token, "users.conversations").unwrap();
                let extra = self.extra_conversations.lock().unwrap().clone();
                if !extra.is_empty() {
                    if let Some(arr) = listed["channels"].as_array_mut() {
                        arr.extend(extra);
                    }
                }
                Some(listed)
            }
            "conversations.history" if BUSY.contains(&channel) => Some(json!({"ok": true, "has_more": false, "messages": []})),
            "conversations.members" => {
                if channel == "C0RND" {
                    return ok(json!({"ok": true, "members": ["U0ME", "U0ANA"], "response_metadata": {"next_cursor": ""}}));
                }
                // Slack may answer fewer than asked for: two at a time here, so a list of four
                // takes two calls and the cursor is seen at work.
                let listed = self.fixture(token, &format!("conversations.members.{channel}"));
                listed.map(|listed| {
                    let all = listed["members"].as_array().unwrap();
                    let from: usize = param("cursor").parse().unwrap_or(0);
                    let page: Vec<&Value> = all.iter().skip(from).take(2).collect();
                    let next = if from + 2 < all.len() { (from + 2).to_string() } else { String::new() };
                    json!({"ok": true, "members": page, "response_metadata": {"next_cursor": next}})
                })
            }
            "conversations.mark" if token == ALPHA => {
                let mut marked = ok(json!({"ok": true}));
                marked.cookie = self.reissue.lock().unwrap().take();
                return marked;
            }
            "conversations.mark" | "subscriptions.thread.mark" => Some(json!({"ok": true})),
            "conversations.open" => {
                let users = param("users");
                if users.contains(',') {
                    let parts: Vec<&str> = users.split(',').filter(|u| !u.is_empty()).collect();
                    let handles: Vec<String> = parts
                        .iter()
                        .map(|uid| {
                            self.user(token, uid)
                                .and_then(|u| u["name"].as_str().map(str::to_owned))
                                .unwrap_or_else(|| (*uid).to_lowercase())
                        })
                        .collect();
                    let name = format!("mpdm-justin--{}-1", handles.join("--"));
                    Some(json!({
                        "ok": true, "no_op": false, "already_open": false,
                        "channel": {
                            "id": "G0MPIMNEW", "name": name, "created": 1760000000,
                            "is_mpim": true, "is_private": true, "is_open": true,
                        },
                    }))
                } else {
                    Some(json!({
                        "ok": true, "no_op": false, "already_open": false,
                        "channel": {"id": "D0NEW", "created": 1760000000, "is_im": true, "is_org_shared": false,
                                    "user": users, "is_open": true, "priority": 0},
                    }))
                }
            }
            "conversations.create" => {
                let name = param("name");
                if name.is_empty() {
                    return refused("invalid_name_required");
                }
                if name.len() > 80 {
                    return refused("invalid_name_maxlength");
                }
                if name.contains(' ') || name.chars().any(|c| c.is_ascii_uppercase()) {
                    return refused("invalid_name_punctuation");
                }
                let is_private = param("is_private") == "true";
                let id = if is_private { "C0PRIVNEW" } else { "C0PUBNEW" };
                Some(json!({
                    "ok": true,
                    "channel": {
                        "id": id,
                        "name": name,
                        "is_channel": !is_private,
                        "is_group": is_private,
                        "is_private": is_private,
                        "is_member": true,
                        "created": 1760000000,
                        "topic": {"value": ""},
                        "purpose": {"value": ""}
                    }
                }))
            }
            "conversations.close" => {
                if channel.is_empty() {
                    return refused("invalid_arguments");
                }
                Some(json!({"ok": true}))
            }
            "usergroups.list" => {
                let groups = self.usergroups.lock().unwrap().clone().unwrap_or_else(|| {
                    vec![
                        json!({"id": "S0MINE", "handle": "oncall", "name": "On Call", "description": "On-call rotation", "date_delete": 0, "users": [me(token), "U0ANA"]}),
                        json!({"id": "S0OTHER", "handle": "design", "name": "Design", "description": "Design team", "date_delete": 0, "users": ["U0ANA", "U0BEN"]}),
                        json!({"id": "S0OFF", "handle": "legacy", "name": "Legacy", "date_delete": 1700000000, "users": [me(token)]}),
                    ]
                });
                Some(json!({"ok": true, "usergroups": groups}))
            }
            "usergroups.create" => {
                let name = param("name");
                let handle = param("handle");
                if name.is_empty() || handle.is_empty() {
                    return refused("invalid_arguments");
                }
                let mut guard = self.usergroups.lock().unwrap();
                let list = guard.get_or_insert_with(|| {
                    vec![
                        json!({"id": "S0MINE", "handle": "oncall", "name": "On Call", "description": "On-call rotation", "date_delete": 0, "users": [me(token), "U0ANA"]}),
                        json!({"id": "S0OTHER", "handle": "design", "name": "Design", "description": "Design team", "date_delete": 0, "users": ["U0ANA", "U0BEN"]}),
                    ]
                });
                if list.iter().any(|g| g["handle"] == handle) {
                    return refused("handle_already_exists");
                }
                let id = format!("S0NEW{}", list.len() + 1);
                let created = json!({
                    "id": id,
                    "handle": handle,
                    "name": name,
                    "description": param("description"),
                    "date_delete": 0,
                    "users": [],
                    "user_count": 0,
                });
                list.push(created.clone());
                Some(json!({"ok": true, "usergroup": created}))
            }
            "usergroups.update" => {
                let id = param("usergroup");
                let mut guard = self.usergroups.lock().unwrap();
                let list = guard.get_or_insert_with(|| {
                    vec![
                        json!({"id": "S0MINE", "handle": "oncall", "name": "On Call", "description": "On-call rotation", "date_delete": 0, "users": [me(token), "U0ANA"]}),
                        json!({"id": "S0OTHER", "handle": "design", "name": "Design", "description": "Design team", "date_delete": 0, "users": ["U0ANA", "U0BEN"]}),
                    ]
                });
                let Some(found) = list.iter_mut().find(|g| g["id"] == id) else {
                    return refused("no_such_subteam");
                };
                if !param("name").is_empty() {
                    found["name"] = param("name").into();
                }
                if !param("handle").is_empty() {
                    found["handle"] = param("handle").into();
                }
                if call.params.contains_key("description") {
                    found["description"] = param("description").into();
                }
                Some(json!({"ok": true, "usergroup": found.clone()}))
            }
            "usergroups.users.update" => {
                let id = param("usergroup");
                let users: Vec<String> = param("users")
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect();
                let mut guard = self.usergroups.lock().unwrap();
                let list = guard.get_or_insert_with(|| {
                    vec![
                        json!({"id": "S0MINE", "handle": "oncall", "name": "On Call", "description": "On-call rotation", "date_delete": 0, "users": [me(token), "U0ANA"]}),
                        json!({"id": "S0OTHER", "handle": "design", "name": "Design", "description": "Design team", "date_delete": 0, "users": ["U0ANA", "U0BEN"]}),
                    ]
                });
                let Some(found) = list.iter_mut().find(|g| g["id"] == id) else {
                    return refused("no_such_subteam");
                };
                found["user_count"] = (users.len() as u64).into();
                found["users"] = json!(users);
                Some(json!({"ok": true, "usergroup": found.clone()}))
            }
            "users.admin.invite" => {
                let email = param("email");
                if email == "already@acme.example" {
                    return refused("already_in_team");
                }
                if email.is_empty() || !email.contains('@') {
                    return refused("invalid_email");
                }
                Some(json!({"ok": true}))
            }
            "emoji.add" => {
                let name = param("name");
                if name.is_empty() || param("mode") != "data" {
                    return refused("error_no_image");
                }
                let mut added = self.added_emoji.lock().unwrap();
                if added.contains_key(name) {
                    return refused("error_name_taken");
                }
                added.insert(name.to_owned(), format!("{}/emoji/{name}.png", self.base));
                Some(json!({"ok": true}))
            }
            "emoji.list" => {
                let mut base = self.fixture(token, "emoji.list").unwrap();
                let added = self.added_emoji.lock().unwrap().clone();
                if let Some(map) = base["emoji"].as_object_mut() {
                    for (k, v) in added {
                        map.insert(k, v.into());
                    }
                }
                Some(base)
            }
            "users.prefs.get" => {
                if let Some(over) = self.prefs_override.lock().unwrap().clone() {
                    Some(over)
                } else {
                    self.fixture(token, "users.prefs.get")
                }
            }
            "users.channelSections.list" => {
                if let Some(over) = self.sections_override.lock().unwrap().clone() {
                    Some(over)
                } else {
                    self.fixture(token, "users.channelSections.list")
                }
            }
            "users.channelSections.channels.list" => {
                if param("channel_section_id") == "S0BIG" && param("cursor") == "sec_p2" {
                    Some(json!({
                        "ok": true,
                        "channel_ids": ["C0SIDE"],
                        "response_metadata": {"next_cursor": ""}
                    }))
                } else {
                    Some(json!({"ok": true, "channel_ids": [], "response_metadata": {"next_cursor": ""}}))
                }
            }
            "users.channelSections.create" => {
                let name = param("name");
                if name.is_empty() {
                    return refused("invalid_name_required");
                }
                Some(json!({
                    "ok": true,
                    "channel_section_id": "S0CUSTOM1",
                    "channel_section": {"channel_section_id": "S0CUSTOM1", "name": name, "emoji": param("emoji")}
                }))
            }
            "users.channelSections.update" | "users.channelSections.delete" | "users.channelSections.order" => {
                Some(json!({"ok": true}))
            }
            "users.channelSections.channels.bulkUpdate" => {
                if param("insert").is_empty() && param("remove").is_empty() {
                    return refused("invalid_arguments");
                }
                Some(json!({"ok": true}))
            }
            "apps.profile.get" => {
                let app = param("app");
                if app == "A0DEP" || param("bot") == "B0DEP" {
                    Some(json!({
                        "ok": true,
                        "app": {
                            "id": "A0DEP",
                            "name": "Deploy Bot",
                            "long_description": "Deploys services to staging and production right from Slack.",
                            "app_home_enabled": true,
                            "installed_by": "U0ANA",
                            "app_homepage_url": "https://deploybot.example.com",
                            "help_url": "https://deploybot.example.com/help",
                            "slash_commands": [
                                {"command": "/deploy", "description": "Trigger a deploy", "usage_hint": "[service] [env]"},
                                {"command": "/rollback", "description": "Roll back last deploy", "usage_hint": "[service]"}
                            ]
                        }
                    }))
                } else {
                    return refused("app_not_found");
                }
            }
            "bots.info" => {
                let bot = param("bot");
                if bot == "B0DEP" {
                    Some(json!({
                        "ok": true,
                        "bot": {"id": "B0DEP", "app_id": "A0DEP", "name": "Deploy Bot"}
                    }))
                } else {
                    return refused("bot_not_found");
                }
            }
            "views.get" => {
                let app = param("app_id");
                if app == "A0DEP" && param("type") == "home" {
                    Some(json!({
                        "ok": true,
                        "view": {
                            "id": "V0HOME1",
                            "type": "home",
                            "blocks": [
                                {"type": "header", "text": {"type": "plain_text", "text": "Deploy Dashboard"}},
                                {"type": "section", "text": {"type": "mrkdwn", "text": "All *3* services healthy."}},
                                {
                                    "type": "actions",
                                    "block_id": "home_actions",
                                    "elements": [
                                        {
                                            "type": "button",
                                            "action_id": "trigger_deploy",
                                            "text": {"type": "plain_text", "text": "Deploy now"},
                                            "value": "prod",
                                            "style": "primary"
                                        },
                                        {
                                            "type": "button",
                                            "action_id": "open_docs",
                                            "text": {"type": "plain_text", "text": "Docs"},
                                            "url": "https://deploybot.example.com/docs"
                                        }
                                    ]
                                }
                            ]
                        }
                    }))
                } else {
                    return refused("not_found");
                }
            }
            "search.messages" => {
                let page_idx = param("page").parse::<usize>().unwrap_or(1).saturating_sub(1);
                let pages = self.search_pages.lock().unwrap();
                if !pages.is_empty() {
                    pages.get(page_idx).cloned().or_else(|| pages.last().cloned())
                } else if let Some(over) = self.search_override.lock().unwrap().clone() {
                    Some(over)
                } else {
                    self.fixture(token, "search.messages")
                }
            }
            "search.files" => {
                if let Some(over) = self.search_files.lock().unwrap().clone() {
                    Some(over)
                } else {
                    Some(json!({
                        "ok": true,
                        "files": {
                            "paging": {"count": 50, "total": 2, "page": 1, "pages": 1},
                            "matches": [
                                {
                                    "id": "F0SRCH1",
                                    "name": "architecture.pdf",
                                    "title": "Architecture Spec",
                                    "created": 1760000400,
                                    "user": "U0ANA",
                                    "mimetype": "application/pdf",
                                    "size": 4096,
                                    "url_private": format!("{}/files/F0SRCH1/architecture.pdf", self.base),
                                    "permalink": "https://acme.slack.com/files/U0ANA/F0SRCH1/architecture.pdf"
                                },
                                {
                                    "id": "F0SRCH2",
                                    "name": "roadmap.docx",
                                    "title": "Q4 Roadmap",
                                    "created": 1760000390,
                                    "user": "U0BEN",
                                    "mode": "external",
                                    "url_private": "https://docs.google.com/document/d/roadmap",
                                    "permalink": "https://acme.slack.com/files/U0BEN/F0SRCH2/roadmap.docx"
                                }
                            ]
                        }
                    }))
                }
            }
            "search.modules" => {
                if let Some(over) = self.search_modules.lock().unwrap().clone() {
                    Some(over)
                } else {
                    return refused("not_allowed_token_type");
                }
            }
            "dnd.info" => self.dnd_info.lock().unwrap().clone().or_else(|| Some(json!({
                "ok": true,
                "dnd_enabled": false,
                "next_dnd_start_ts": 0,
                "next_dnd_end_ts": 0,
                "snooze_enabled": false,
                "snooze_endtime": 0,
            }))),
            "dnd.teamInfo" => Some(json!({"ok": true, "users": {}})),
            "dnd.setSnooze" => {
                let mins = param("num_minutes").parse::<i64>().unwrap_or(0);
                if mins <= 0 {
                    return refused("missing_duration");
                }
                let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as i64;
                Some(json!({
                    "ok": true,
                    "snooze_enabled": true,
                    "snooze_endtime": now + mins * 60,
                    "snooze_remaining": mins * 60,
                }))
            }
            "dnd.endSnooze" => Some(json!({
                "ok": true,
                "dnd_enabled": false,
                "next_dnd_start_ts": 0,
                "next_dnd_end_ts": 0,
                "snooze_enabled": false,
                "snooze_endtime": 0,
            })),
            "stars.add" | "stars.remove" => {
                if channel.is_empty() {
                    return refused("invalid_arguments");
                }
                Some(json!({"ok": true}))
            }
            "stars.list" => {
                Some(json!({
                    "ok": true,
                    "items": [{
                        "type": "message",
                        "channel": "C0GEN",
                        "message": {"type": "message", "ts": ROOT, "user": "U0ANA", "text": "Saved item"},
                        "date_create": 1760000500
                    }]
                }))
            }
            "reminders.add" => {
                if param("text").is_empty() || param("time").is_empty() {
                    return refused("cannot_parse");
                }
                Some(json!({
                    "ok": true,
                    "reminder": {
                        "id": "Rm01SAVE",
                        "text": param("text"),
                        "time": param("time").parse::<i64>().unwrap_or(0),
                        "complete_ts": 0
                    }
                }))
            }
            "reminders.list" => Some(json!({"ok": true, "reminders": []})),
            "reminders.complete" | "reminders.delete" => {
                if param("reminder").is_empty() {
                    return refused("not_found");
                }
                Some(json!({"ok": true}))
            }
            "subscriptions.thread.add" | "subscriptions.thread.remove" => {
                if channel.is_empty() || param("thread_ts").is_empty() {
                    return refused("thread_not_found");
                }
                Some(json!({"ok": true}))
            }
            "drafts.list" => self.drafts_list.lock().unwrap().clone().or_else(|| Some(json!({
                "ok": true,
                "drafts": []
            }))),
            // The web client's draft calls carry an id of their own and a file list, and Slack
            // takes a draft's time back with seven decimals only.
            "drafts.create" | "drafts.update" if param("client_msg_id").is_empty() || param("file_ids").is_empty() => return refused("invalid_arguments"),
            "drafts.update" | "drafts.delete" if param("client_last_updated_ts").split_once('.').is_none_or(|(_, part)| part.len() != 7) => return refused("invalid_arguments"),
            "drafts.create" | "drafts.update" if param("blocks").contains("refuse this") => return refused("invalid_arguments"),
            "drafts.create" => Some(json!({
                "ok": true,
                "draft": {
                    "id": "Dr01LOCAL",
                    "client_last_updated_ts": "1760000900.000000",
                    "destinations": serde_json::from_str::<Value>(param("destinations")).unwrap_or(json!([])),
                    "blocks": serde_json::from_str::<Value>(param("blocks")).unwrap_or(json!([])),
                }
            })),
            "drafts.update" => {
                if param("draft_id").is_empty() {
                    return refused("draft_not_found");
                }
                Some(json!({
                    "ok": true,
                    "draft": {
                        "id": param("draft_id"),
                        "client_last_updated_ts": "1760000910.000000",
                        "destinations": serde_json::from_str::<Value>(param("destinations")).unwrap_or(json!([])),
                        "blocks": serde_json::from_str::<Value>(param("blocks")).unwrap_or(json!([])),
                    }
                }))
            }
            "drafts.delete" => {
                if param("draft_id").is_empty() {
                    return refused("draft_not_found");
                }
                Some(json!({"ok": true}))
            }
            "users.info" => self.user(token, param("user")).map(|user| json!({"ok": true, "user": user})),
            // A team id asks for that workspace. No id is the current one, from the fixture.
            "team.info" if !param("team").is_empty() => {
                let (id, name, domain) = match param("team") {
                    "T0NORTH" => ("T0NORTH", "Northwind", "northwind"),
                    "T0SOUTH" => ("T0SOUTH", "Contoso", "contoso"),
                    other => (other, "Elsewhere", "elsewhere"),
                };
                Some(json!({"ok": true, "team": {"id": id, "name": name, "domain": domain}}))
            }
            "conversations.info" => {
                if channel == "C0PUB" {
                    return ok(json!({
                        "ok": true,
                        "channel": {
                            "id": "C0PUB",
                            "name": "watercooler",
                            "is_channel": true,
                            "is_private": false,
                            "is_member": false,
                            "num_members": 42,
                            "topic": {"value": "Casual chat"},
                            "purpose": {"value": "Watercooler talk"},
                            "created": 1700000000
                        }
                    }));
                }
                if channel == "C0ARCH" {
                    return ok(json!({
                        "ok": true,
                        "channel": {
                            "id": "C0ARCH",
                            "name": "old-proj",
                            "is_channel": true,
                            "is_private": false,
                            "is_archived": true,
                            "is_member": false,
                            "num_members": 3,
                            "topic": {"value": "Retired"},
                            "purpose": {"value": "Archived project"},
                            "created": 1690000000
                        }
                    }));
                }
                let listed = self.fixture(token, "users.conversations").unwrap();
                let known = listed["channels"].as_array().unwrap().iter().find(|known| known["id"] == channel).cloned();
                known.map(|mut known| {
                    if param("include_num_members") == "true" {
                        known["num_members"] = 4.into();
                    }
                    if token == ALPHA && channel == "C0SIDE" {
                        known["is_ext_shared"] = true.into();
                        known["connected_team_ids"] = json!(["T01ALPHA", "T0NORTH"]);
                    }
                    if token == ALPHA && channel == "C0DEP" {
                        known["is_ext_shared"] = true.into();
                        known["is_pending_ext_shared"] = true.into();
                        known["pending_connected_team_ids"] = json!(["T0NORTH"]);
                        known["connected_team_ids"] = json!([]);
                    }
                    // Our own list of workspaces, which includes us. Not the other organisation.
                    if token == ALPHA && channel == "C0GEN" {
                        known["shared_team_ids"] = json!(["T01ALPHA", "T0SOUTH"]);
                    }
                    if token == ALPHA && channel == "C0RND" {
                        known["properties"] = json!({
                            "canvas": {"file_id": "F0CHANCANVAS", "is_empty": false}
                        });
                    }
                    json!({"ok": true, "channel": known})
                })
            }
            "conversations.history" => {
                if let Some(history) = self.dep_history.lock().unwrap().clone().filter(|_| channel == "C0DEP") {
                    return ok(history);
                }
                if channel == "C0PUB" {
                    return ok(json!({
                        "ok": true,
                        "messages": [
                            {"type": "message", "user": "U0ANA", "text": "welcome to watercooler", "ts": "1760000950.000100"}
                        ],
                        "has_more": false
                    }));
                }
                let oldest = param("oldest");
                if !oldest.is_empty() && oldest >= "1760000000" {
                    if let Some(mut base) = self.fixture(token, &format!("conversations.history.{channel}")) {
                        if let Some(arr) = base["messages"].as_array_mut() {
                            arr.retain(|m| m["ts"].as_str().unwrap_or("") > oldest);
                        }
                        base["has_more"] = json!(false);
                        return ok(base);
                    }
                }
                let page = match (oldest, param("inclusive"), param("latest")) {
                    ("", "true", _) => ".around",
                    ("", _, "") => "",
                    ("", ..) => ".older",
                    _ => ".after",
                };
                self.fixture(token, &format!("conversations.history.{channel}{page}"))
            }
            "conversations.replies" => self.fixture(token, &format!("conversations.replies.{channel}")),
            // Slack's own web client sends `mode`, `types` and the filter flags, and Slack refuses a call
            // without them as `invalid_arguments`. An item names its message by channel and timestamp
            // (a thread or an app bundle keeps them under `bundle_info`) and carries no text: the
            // client asks `messages.list` for that. The shapes are those of a captured feed.
            "activity.feed" => Some(if param("mode") != "chrono_v1" || param("types").is_empty() || param("is_activity_inbox") != "true" {
                json!({"ok": false, "error": "invalid_arguments"})
            } else {
                let wanted: Vec<&str> = param("types").split(',').collect();
                let all = vec![
                    json!({
                        "feed_ts": "1760000900.000100",
                        "is_unread": true,
                        "item": {
                            "type": "at_user",
                            "message": {"author_user_id": "U0ANA", "channel": "C0GEN", "is_broadcast": false, "ts": "1760000900.000100"}
                        }
                    }),
                    json!({
                        "feed_ts": "1760000901.000100",
                        "is_unread": true,
                        "item": {
                            "type": "thread_v2",
                            "bundle_info": {"payload": {"thread_entry": {
                                "channel_id": "C0GEN", "latest_ts": "1760000901.000100", "thread_ts": ROOT, "unread_msg_count": 1
                            }}}
                        }
                    }),
                    json!({
                        "feed_ts": "1760000902.000100",
                        "is_unread": true,
                        "item": {
                            "type": "message_reaction",
                            "message": {"channel": "C0GEN", "ts": ROOT},
                            "reaction": {"name": "+1", "user": "U0ANA"}
                        }
                    }),
                    json!({
                        "feed_ts": "1760000903.000100",
                        "is_unread": true,
                        "is_bot": true,
                        "item": {
                            "type": "bot_dm_bundle",
                            "bundle_info": {"payload": {"message": {"channel": "D0ANA", "ts": "1760000903.000100"}}, "unread_count": 1}
                        }
                    }),
                ];
                let items: Vec<Value> = all.into_iter().filter(|item| wanted.contains(&item["item"]["type"].as_str().unwrap_or(""))).collect();
                json!({"ok": true, "items": items, "response_metadata": {"next_cursor": ""}})
            }),
            // The messages of a page of the feed, in one call: `message_ids` is a JSON list of
            // channels with the timestamps wanted in each.
            "messages.list" => {
                let asked: Vec<Value> = serde_json::from_str(param("message_ids")).unwrap_or_default();
                let mut data = serde_json::Map::new();
                for group in asked {
                    let messages: Vec<Value> = group["timestamps"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|ts| {
                            let ts = ts.as_str()?;
                            let (user, text) = match ts {
                                "1760000900.000100" => ("U0ANA", "hey <@U0ME> check this"),
                                "1760000901.000100" => ("U0BEN", "following up in thread"),
                                ROOT => ("U0ME", "first message"),
                                "1760000903.000100" => ("U0BEN", "Your report is ready"),
                                _ => return None,
                            };
                            Some(json!({"type": "message", "ts": ts, "user": user, "text": text}))
                        })
                        .collect();
                    data.insert(
                        group["channel"].as_str().unwrap_or("").to_owned(),
                        json!({"messages": messages, "latest_updates": {}, "unchanged_messages": []}),
                    );
                }
                Some(json!({"ok": true, "messages": {}, "messages_data": data}))
            }
            "activity.mark" => Some(json!({"ok": true})),
            "bookmarks.list" => {
                let cid = param("channel_id");
                let list = self.bookmarks.lock().unwrap().get(cid).cloned().unwrap_or_default();
                Some(json!({"ok": true, "bookmarks": list}))
            }
            "bookmarks.add" => {
                let cid = param("channel_id").to_owned();
                let mut map = self.bookmarks.lock().unwrap();
                let entry = map.entry(cid.clone()).or_default();
                let id = format!("BkNew{}", entry.len() + 1);
                let bm = json!({
                    "id": id,
                    "channel_id": cid,
                    "title": param("title"),
                    "link": param("link"),
                    "emoji": param("emoji"),
                    "type": "link",
                });
                entry.push(bm.clone());
                Some(json!({"ok": true, "bookmark": bm}))
            }
            "bookmarks.edit" => {
                let cid = param("channel_id");
                let bid = param("bookmark_id");
                let mut map = self.bookmarks.lock().unwrap();
                let found = map.get_mut(cid).and_then(|list| list.iter_mut().find(|b| b["id"] == bid));
                let Some(bm) = found else {
                    return refused("not_found");
                };
                if !param("title").is_empty() {
                    bm["title"] = param("title").into();
                }
                if !param("link").is_empty() {
                    bm["link"] = param("link").into();
                }
                Some(json!({"ok": true, "bookmark": bm.clone()}))
            }
            "bookmarks.remove" => {
                let cid = param("channel_id");
                let bid = param("bookmark_id");
                if let Some(list) = self.bookmarks.lock().unwrap().get_mut(cid) {
                    list.retain(|b| b["id"] != bid);
                }
                Some(json!({"ok": true}))
            }
            "conversations.list" => {
                let cursor = param("cursor");
                let include_archived = param("exclude_archived") == "false";
                if cursor.is_empty() {
                    let mut list = vec![
                        json!({"id": "C0GEN", "name": "general", "is_channel": true, "is_private": false, "is_member": true, "num_members": 12, "purpose": {"value": "Company wide"}}),
                        json!({"id": "C0PUB", "name": "watercooler", "is_channel": true, "is_private": false, "is_member": false, "num_members": 42, "purpose": {"value": "Watercooler talk"}}),
                    ];
                    if include_archived {
                        list.push(json!({"id": "C0ARCH", "name": "old-proj", "is_channel": true, "is_private": false, "is_archived": true, "is_member": false, "num_members": 3, "purpose": {"value": "Archived project"}}));
                    }
                    Some(json!({
                        "ok": true,
                        "channels": list,
                        "response_metadata": {"next_cursor": "page2"}
                    }))
                } else {
                    Some(json!({
                        "ok": true,
                        "channels": [
                            {"id": "C0DESIGN", "name": "design-crit", "is_channel": true, "is_private": false, "is_member": false, "num_members": 19, "purpose": {"value": "Design critiques"}}
                        ],
                        "response_metadata": {"next_cursor": ""}
                    }))
                }
            }
            "conversations.leave" => {
                if channel == "C0GEN" {
                    return refused("cant_leave_general");
                }
                if channel.is_empty() {
                    return refused("channel_not_found");
                }
                Some(json!({"ok": true}))
            }
            "conversations.rename" => {
                let name = param("name");
                if channel.is_empty() {
                    return refused("channel_not_found");
                }
                if name == "taken" {
                    return refused("name_taken");
                }
                if name == "forbidden" {
                    return refused("restricted_action");
                }
                Some(json!({
                    "ok": true,
                    "channel": {
                        "id": channel,
                        "name": name,
                        "is_channel": true,
                        "is_private": false
                    }
                }))
            }
            "conversations.archive" => {
                if channel == "C0GEN" {
                    return refused("cant_archive_general");
                }
                if channel.is_empty() {
                    return refused("channel_not_found");
                }
                Some(json!({"ok": true}))
            }
            "conversations.unarchive" => {
                if channel.is_empty() {
                    return refused("channel_not_found");
                }
                Some(json!({"ok": true}))
            }
            "conversations.invite" => {
                let users = param("users");
                if channel.is_empty() || users.is_empty() {
                    return refused("invalid_arguments");
                }
                if users.split(',').any(|u| u == "U0ALREADY") {
                    return refused("already_in_channel");
                }
                if users.split(',').any(|u| u == "U0RESTRICTED") {
                    return refused("restricted_action");
                }
                Some(json!({"ok": true, "channel": {"id": channel}}))
            }
            "conversations.kick" => {
                let user = param("user");
                if channel.is_empty() || user.is_empty() {
                    return refused("invalid_arguments");
                }
                if user == me(token) {
                    return refused("cant_kick_self");
                }
                if channel == "C0GEN" {
                    return refused("cant_kick_from_general");
                }
                if user == "U0RESTRICTED" {
                    return refused("restricted_action");
                }
                Some(json!({"ok": true}))
            }
            "conversations.setTopic" => {
                let topic = param("topic");
                if channel.is_empty() {
                    return refused("channel_not_found");
                }
                if topic == "FORBIDDEN" {
                    return refused("restricted_action");
                }
                if topic.chars().count() > 250 {
                    return refused("too_long");
                }
                Some(json!({"ok": true, "topic": topic}))
            }
            "conversations.setPurpose" => {
                let purpose = param("purpose");
                if channel.is_empty() {
                    return refused("channel_not_found");
                }
                if purpose == "FORBIDDEN" {
                    return refused("not_authorized");
                }
                if purpose.chars().count() > 250 {
                    return refused("too_long");
                }
                Some(json!({"ok": true, "purpose": purpose}))
            }
            "pins.add" => {
                let ts = param("timestamp");
                if channel.is_empty() || ts.is_empty() {
                    return refused("invalid_arguments");
                }
                if ts == "1760000000.999999" {
                    return refused("permission_denied");
                }
                Some(json!({"ok": true}))
            }
            "pins.remove" => {
                let ts = param("timestamp");
                if channel.is_empty() || ts.is_empty() {
                    return refused("invalid_arguments");
                }
                if ts == "1760000000.999999" {
                    return refused("no_pin");
                }
                Some(json!({"ok": true}))
            }
            "conversations.join" => {
                if channel.is_empty() {
                    return refused("channel_not_found");
                }
                Some(json!({
                    "ok": true,
                    "channel": {
                        "id": channel,
                        "name": "watercooler",
                        "is_channel": true,
                        "is_private": false,
                        "is_member": true,
                        "num_members": 43,
                        "purpose": {"value": "Watercooler talk"}
                    }
                }))
            }
            "files.list" if channel.is_empty() => {
                let page = param("page").parse::<u32>().unwrap_or(1);
                let types = param("types");
                if page == 1 {
                    let mut files = vec![
                        json!({
                            "id": "F0SNIP1",
                            "name": "deploy.rs",
                            "title": "Deploy helper",
                            "mimetype": "text/plain",
                            "filetype": "rust",
                            "mode": "snippet",
                            "size": 128,
                            "created": 1760004000,
                            "user": me(token),
                            "url_private": format!("{}/files-pri/{}-F0SNIP1/deploy.rs", self.base, team(token)),
                            "permalink": "https://acme.slack.com/files/U0ME/F0SNIP1/deploy.rs",
                        }),
                        json!({
                            "id": "F0EXT1",
                            "name": "Q4 Roadmap",
                            "title": "Q4 Roadmap",
                            "filetype": "gdoc",
                            "pretty_type": "GSuite Document",
                            "mode": "external",
                            "is_external": true,
                            "external_type": "gdrive",
                            "created": 1760003900,
                            "user": "U0ANA",
                            "url_private": "https://docs.google.com/document/d/abc123/edit",
                            "permalink": "https://acme.slack.com/files/U0ANA/F0EXT1/q4-roadmap",
                        }),
                    ];
                    if types == "snippets" {
                        files.retain(|f| f["mode"] == "snippet");
                    }
                    Some(json!({
                        "ok": true,
                        "files": files,
                        "paging": {"count": 25, "total": 3, "page": 1, "pages": 2}
                    }))
                } else {
                    Some(json!({
                        "ok": true,
                        "files": [{
                            "id": "F0PAGE2",
                            "name": "spec.pdf",
                            "title": "Spec PDF",
                            "mimetype": "application/pdf",
                            "filetype": "pdf",
                            "mode": "hosted",
                            "size": 4096,
                            "created": 1760003800,
                            "user": me(token),
                            "url_private": format!("{}/files-pri/{}-F0PAGE2/spec.pdf", self.base, team(token)),
                            "permalink": "https://acme.slack.com/files/U0ME/F0PAGE2/spec.pdf",
                        }],
                        "paging": {"count": 25, "total": 3, "page": 2, "pages": 2}
                    }))
                }
            }
            "files.delete" => {
                let fid = param("file");
                if fid.is_empty() {
                    return refused("file_not_found");
                }
                if fid == "F0OTHER" {
                    return refused("cant_delete_file");
                }
                Some(json!({"ok": true}))
            }
            "gifs.trending" => {
                Some(json!({
                    "ok": true,
                    "results": [
                        {
                            "title": "Party Parrot",
                            "url": "https://media.giphy.com/media/partyparrot/giphy.gif",
                            "preview_url": format!("{}/files-tmb/gif-party.png", self.base),
                            "width": 320,
                            "height": 240,
                        },
                        {
                            "title": "Ship It",
                            "url": "https://media.giphy.com/media/shipit/giphy.gif",
                            "preview_url": format!("{}/files-tmb/gif-shipit.png", self.base),
                            "width": 400,
                            "height": 225,
                        }
                    ],
                    "response_metadata": {"next_cursor": "gif-page-2"}
                }))
            }
            "gifs.search" => {
                let q = param("q");
                Some(json!({
                    "ok": true,
                    "results": [
                        {
                            "title": format!("Found {q}"),
                            "url": format!("https://media.giphy.com/media/{q}/giphy.gif"),
                            "preview_url": format!("{}/files-tmb/gif-search-{q}.png", self.base),
                            "width": 300,
                            "height": 200,
                        }
                    ],
                    "response_metadata": {"next_cursor": ""}
                }))
            }
            "blocks.actions" => {
                let actions = param("actions");
                if actions.contains("\"fail_action\"") {
                    return refused("action_not_found");
                }
                if actions.is_empty() || param("container").is_empty() {
                    return refused("invalid_action");
                }
                Some(json!({"ok": true}))
            }
            "views.submit" => match param("view_id") {
                "" => return refused("invalid_arguments"),
                "V0STEPS" => Some(json!({"ok": true, "response_action": "update", "view": {"id": "V0STEPS", "type": "modal"}})),
                "V0WRONG" => Some(json!({"ok": true, "response_action": "errors", "errors": {"b1": "Too short."}})),
                _ => Some(json!({"ok": true})),
            },
            method => self.fixture(token, method),
        };
        found.map_or_else(|| refused("unknown_method"), ok)
    }

    /// `chat.postMessage`: accepts, names the message, and echoes it on the socket the way Slack
    /// tells every client of a new message. A few texts ask for the ways a send goes wrong.
    fn post(&self, call: &Call) -> Reply {
        let param = |name: &str| call.params.get(name).cloned().unwrap_or_default();
        let (token, text) = (call.token.clone(), param("text"));
        match text.as_str() {
            "limit me" => return limited(1),
            "limit once" if !self.limited.swap(true, Ordering::Relaxed) => return limited(2),
            "not here" => return refused("not_in_channel"),
            _ => {}
        }
        let number = self.posted.fetch_add(1, Ordering::Relaxed) + 1;
        let ts = format!("17600010{number:02}.{number:06}");
        let mut message = json!({
            "type": "message", "user": me(&token), "team": team(&token), "text": text, "ts": ts,
            "client_msg_id": param("client_msg_id"),
        });
        if !param("thread_ts").is_empty() {
            message["thread_ts"] = param("thread_ts").into();
        }
        if param("reply_broadcast") == "true" {
            message["subtype"] = "thread_broadcast".into();
        }
        let mut event = message.clone();
        event["channel"] = param("channel").into();
        event["event_ts"] = ts.clone().into();
        if text.starts_with("slow") {
            // The socket is faster than the call's own answer.
            self.push(&token, event);
            sleep(Duration::from_secs(5));
        } else {
            let sockets = self.sockets.lock().unwrap().get(&token).cloned();
            std::thread::spawn(move || {
                sleep(Duration::from_millis(100));
                if let Some(socket) = sockets {
                    let _ = socket.send(event.to_string());
                }
            });
        }
        ok(json!({"ok": true, "channel": param("channel"), "ts": ts, "message": message}))
    }

    /// The web client's cache service. The second workspace refuses it, as a workspace that
    /// does not offer it would, so its people are looked up the documented way.
    fn edge(&self, token: &str, method: &str, asked: &Value) -> Reply {
        if self.revoked.lock().unwrap().iter().any(|revoked| revoked == token) {
            return refused("invalid_auth");
        }
        if token == BETA {
            return refused("not_allowed_token_type");
        }
        let users = self.fixture(token, "users").unwrap();
        let users = users.as_array().unwrap();
        match method {
            "users/info" => {
                let wanted = asked["updated_ids"].as_object().unwrap();
                let results: Vec<&Value> = users.iter().filter(|user| wanted.contains_key(user["id"].as_str().unwrap())).collect();
                ok(json!({"ok": true, "results": results, "failed_ids": [], "pending_ids": [], "can_interact": {}}))
            }
            "users/search" => {
                let query = asked["query"].as_str().unwrap().to_lowercase();
                let matches = |user: &&Value| user["real_name"].as_str().unwrap().to_lowercase().contains(&query);
                let results: Vec<&Value> = users.iter().filter(matches).collect();
                ok(json!({"ok": true, "results": results, "presence_active_ids": []}))
            }
            _ => refused("unknown_method"),
        }
    }

    // The websocket.

    // The handshake callback's error type is tungstenite's to choose.
    #[allow(clippy::result_large_err)]
    fn socket(self: Arc<Fake>, stream: TcpStream) {
        let mut shake = None;
        let heard = |request: &Upgrade, response: Upgraded| {
            let header = |name: &str| request.headers().get(name).and_then(|value| value.to_str().ok()).unwrap_or("").to_owned();
            let query = request.uri().query().unwrap_or("");
            let token = query.split('&').find_map(|pair| pair.strip_prefix("token=")).unwrap_or("");
            shake = Some(Shake {
                token: token.to_owned(),
                user_agent: header("user-agent"),
                cookie: header("cookie"),
            });
            Ok::<_, tungstenite::handshake::server::ErrorResponse>(response)
        };
        let Ok(mut socket) = tungstenite::accept_hdr(stream, heard) else {
            return;
        };
        let shake = shake.unwrap();
        let token = shake.token.clone();
        self.shakes.lock().unwrap().push(shake);
        socket.get_ref().set_read_timeout(Some(Duration::from_millis(25))).unwrap();
        let (frames, queued) = channel();
        self.sockets.lock().unwrap().insert(token.clone(), frames);
        let _ = socket.send(tungstenite::Message::text(r#"{"type":"hello"}"#));
        loop {
            for frame in queued.try_iter() {
                if socket.send(tungstenite::Message::text(frame)).is_err() {
                    return;
                }
            }
            match socket.read() {
                Ok(tungstenite::Message::Text(text)) => {
                    let frame: Value = serde_json::from_str(text.as_str()).unwrap();
                    if frame["type"] == "ping" {
                        let pong = json!({"type": "pong", "reply_to": frame["id"]});
                        let _ = socket.send(tungstenite::Message::text(pong.to_string()));
                    }
                    self.heard.lock().unwrap().push((token.clone(), frame));
                }
                Ok(tungstenite::Message::Close(_)) => return,
                Ok(_) => {}
                Err(tungstenite::Error::Io(err)) if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
                Err(_) => return,
            }
        }
    }

    /// Sends an event to the workspace's socket, as Slack would.
    fn push(&self, token: &str, event: Value) {
        let sockets = self.sockets.lock().unwrap();
        sockets.get(token).expect("chatd has a socket open for the workspace").send(event.to_string()).unwrap();
    }

    /// Every file fetched from the fake, by path.
    fn files(&self) -> Vec<Call> {
        let calls = self.calls.lock().unwrap();
        calls.iter().filter(|call| call.method.starts_with("file:")).cloned().collect()
    }

    fn file(&self, path: &str) -> Option<Call> {
        self.files().into_iter().find(|call| call.method == format!("file:{path}"))
    }

    /// How often each method was asked of a workspace.
    fn counted(&self, token: &str) -> Vec<(String, usize)> {
        let mut counted: Vec<(String, usize)> = Vec::new();
        for call in self.calls.lock().unwrap().iter().filter(|call| call.token == token) {
            match counted.iter_mut().find(|(method, _)| *method == call.method) {
                Some((_, count)) => *count += 1,
                None => counted.push((call.method.clone(), 1)),
            }
        }
        counted.sort();
        counted
    }

    fn calls(&self, token: &str, method: &str) -> Vec<Call> {
        let calls = self.calls.lock().unwrap();
        calls.iter().filter(|call| call.token == token && call.method == method).cloned().collect()
    }

    /// Frames of one type chatd sent on a workspace's socket.
    fn heard(&self, token: &str, kind: &str) -> Vec<Value> {
        let heard = self.heard.lock().unwrap();
        heard.iter().filter(|(from, frame)| from == token && frame["type"] == kind).map(|(_, frame)| frame.clone()).collect()
    }
}

/// A fake Slack and a chatd signed in to its two workspaces, in a scratch directory.
struct World {
    fake: Arc<Fake>,
    socket_url: String,
    child: Child,
    dir: PathBuf,
}

/// Two agents name the same browser when they differ in nothing but its version. The media
/// cache presents the Safari that is installed (`net::browser`), which is the session's own
/// browser on the user's machine and may be a newer one than this file's on the machine the
/// tests run on.
fn same_browser(a: &str, b: &str) -> bool {
    let without_version = |agent: &str| {
        let parts = agent.split(' ').filter(|part| !part.starts_with("Version/"));
        parts.collect::<Vec<_>>().join(" ")
    };
    !a.is_empty() && without_version(a) == without_version(b)
}

fn alpha(id: &str) -> Key {
    Key {
        network: Network::Slack,
        account: "T01ALPHA".to_owned(),
        id: id.to_owned(),
    }
}

fn beta(id: &str) -> Key {
    Key {
        network: Network::Slack,
        account: "T02BETA".to_owned(),
        id: id.to_owned(),
    }
}

fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as i64
}

/// The digits chatd wrapped in a `client_msg_id`: a version 4 UUID in form whose remaining hex
/// digits, after the leading `f`s, are the shell's `client_id`.
fn client_id_in(client_msg_id: &str) -> String {
    let groups: Vec<&str> = client_msg_id.split('-').collect();
    let lengths: Vec<usize> = groups.iter().map(|group| group.len()).collect();
    assert_eq!(lengths, [8, 4, 4, 4, 12], "{client_msg_id} is shaped like a UUID");
    assert!(groups[2].starts_with('4') && groups[3].starts_with('8'), "{client_msg_id} is a version 4 UUID");
    let hex = format!("{}{}{}{}{}", groups[0], groups[1], &groups[2][1..], &groups[3][1..], groups[4]);
    hex.trim_start_matches('f').to_owned()
}

impl World {
    fn start() -> World {
        World::start_with(|_| {})
    }

    /// `setup` arranges the fake before chatd first connects to it.
    fn start_with(setup: impl FnOnce(&Fake)) -> World {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let (fake, socket_url) = Fake::start();
        setup(&fake);
        // Short path: a unix socket address holds about 100 bytes. On Windows "/tmp" has no drive; chatd takes only absolute paths.
        let dir = std::path::absolute(format!(
            "/tmp/tinyclient-slack-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        )).unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        let child = World::spawn(&fake, &socket_url, &dir);
        World { fake, socket_url, child, dir }
    }

    fn spawn(fake: &Fake, socket_url: &str, dir: &PathBuf) -> Child {
        // What the sign-in helper prints for a browser session holding two workspaces.
        let session = json!({
            "cookie": COOKIE, "user_agent": agent(), "active": "T01ALPHA",
            "teams": [
                {"id": "T01ALPHA", "name": "Acme", "url": "https://acme.slack.com/", "token": ALPHA, "enterprise_id": ""},
                {"id": "T02BETA", "name": "Side Project", "url": "https://side.slack.com/", "token": BETA, "enterprise_id": ""},
            ],
        });
        let log = if std::env::var_os("TINYCLIENT_TEST_LOG").is_some() { Stdio::inherit() } else { Stdio::null() };
        let child = Command::new(std::env::var("CHATD_TEST_BIN").unwrap_or_else(|_| env!("CARGO_BIN_EXE_chatd").to_owned()))
            .env("TINYCLIENT_DIR", dir)
            .env("TINYCLIENT_SESSION_SLACK", session.to_string())
            .env("TINYCLIENT_SLACK_API", format!("{}/", fake.base))
            .env("TINYCLIENT_SLACK_SOCKET", socket_url)
            // The fake also stands in for Slack's file hosts.
            .env("TINYCLIENT_MEDIA_HOSTS", "127.0.0.1")
            .env_remove("TINYCLIENT_SESSION_DISCORD")
            .stderr(log)
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while ChatStream::connect(&dir.join("chat.sock")).is_err() {
            assert!(Instant::now() < deadline, "chatd did not open its socket");
            sleep(Duration::from_millis(10));
        }
        child
    }

    /// Quits chatd and runs it again on what it left on disk.
    fn restart(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_file(self.dir.join("chat.sock"));
        self.fake.sockets.lock().unwrap().clear();
        self.child = World::spawn(&self.fake, &self.socket_url, &self.dir);
    }

    /// Asks for files as the shell does for what is on screen, until `id` is on disk.
    fn fetched(&self, account: &Key, id: &str, size: Option<u32>) -> protocol::MediaFile {
        self.until("the file to be on disk", || {
            let asked = Request::Fetch { retry: false, size, account: account.account(), ids: vec![id.to_owned()], span: None };
            match self.ask(asked) {
                Response::Media { mut files } => files.pop().filter(|file| file.path.is_some()),
                other => panic!("{other:?}"),
            }
        })
    }

    fn ask(&self, request: Request) -> Response {
        let mut stream = ChatStream::connect(&self.dir.join("chat.sock")).unwrap();
        write_frame(&mut stream, &request).unwrap();
        read_frame(&mut stream).unwrap()
    }

    /// Asks again until `look` finds what it is waiting for.
    fn until<T>(&self, what: &str, look: impl FnMut() -> Option<T>) -> T {
        self.within(Duration::from_secs(20), what, look)
    }

    fn within<T>(&self, limit: Duration, what: &str, mut look: impl FnMut() -> Option<T>) -> T {
        let deadline = Instant::now() + limit;
        loop {
            if let Some(found) = look() {
                return found;
            }
            if Instant::now() > deadline {
                let calls = self.fake.calls.lock().unwrap();
                let asked: Vec<String> = calls.iter().map(|call| format!("{} {}", team(&call.token), call.method)).collect();
                panic!("waited {limit:?} for {what}; Slack was asked: {asked:#?}");
            }
            sleep(Duration::from_millis(40));
        }
    }

    fn accounts(&self) -> Vec<protocol::AccountStatus> {
        match self.ask(Request::Status) {
            Response::Status { accounts, .. } => accounts,
            other => panic!("{other:?}"),
        }
    }

    fn account(&self, id: &str) -> protocol::AccountStatus {
        self.accounts().into_iter().find(|account| account.key.account == id).expect("the account is listed")
    }

    fn conversation(&self, conversation: &Key) -> Option<Conversation> {
        match self.ask(Request::Conversation { conversation: conversation.clone() }) {
            Response::Conversation { conversation } => Some(conversation),
            _ => None,
        }
    }

    fn tree(&self, space: &Key) -> Option<(Vec<Group>, Vec<Conversation>)> {
        match self.ask(Request::Tree { space: space.clone(), offset: 0, limit: 500, peek: false }) {
            Response::Tree { groups, conversations, .. } => Some((groups, conversations)),
            _ => None,
        }
    }

    /// The newest page of a conversation; empty until chatd knows the conversation.
    fn messages(&self, conversation: &Key) -> Vec<Message> {
        let asked = Request::Messages { conversation: conversation.clone(), page: Page::Newest, limit: 100 };
        match self.ask(asked) {
            Response::Messages { messages, .. } => messages,
            _ => Vec::new(),
        }
    }

    fn message(&self, conversation: &Key, id: &str) -> Option<Message> {
        self.messages(conversation).into_iter().find(|message| message.id == id)
    }

    /// Both workspaces connected, the first one's sidebar and unread state loaded, and the
    /// second one's sidebar too. Connected is not loaded: each workspace writes its tree on its
    /// own, so a test that reads the second one's must wait for it as well.
    fn ready(&self) {
        self.until("both workspaces to connect", || {
            let connected = self.accounts().iter().filter(|account| account.link == Link::Connected).count();
            (connected == 2).then_some(())
        });
        self.until("the sidebar and Slack's unread state", || {
            self.conversation(&alpha("C0DEP")).filter(|row| row.mentions == 2).map(|_| ())
        });
        self.until("the second workspace's sidebar", || {
            self.tree(&beta("T02BETA")).filter(|(groups, rows)| !groups.is_empty() && !rows.is_empty()).map(|_| ())
        });
    }

    /// `#general` with its newest page fetched.
    fn general(&self) -> Vec<Message> {
        self.until("the newest page of #general", || {
            Some(self.messages(&alpha("C0GEN"))).filter(|messages| messages.len() >= 7)
        })
    }

    fn send(&self, conversation: &Key, client_id: &str, text: &str) -> Message {
        let asked = Request::Send {
            conversation: conversation.clone(),
            client_id: client_id.to_owned(),
            text: text.to_owned(),
            reply_to: None, with: Default::default(),
        };
        match self.ask(asked) {
            Response::Sent { message } => message,
            other => panic!("{other:?}"),
        }
    }
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
        let _ = std::fs::remove_dir_all(self.dir.with_extension("files"));
    }
}

fn ranges(message: &Message) -> Vec<(&str, &Style)> {
    let cut = |span: &protocol::Span| &message.text[span.start as usize..span.end as usize];
    message.spans.iter().map(|span| (cut(span), &span.style)).collect()
}

/// The names of who a row lists, in the network's order.
fn who(inside: &protocol::Occupants) -> Vec<&str> {
    inside.people.iter().map(|person| person.name.as_str()).collect()
}

/// What the People list says someone is doing, as the shell asks for them by name.
fn doing(world: &World, name: &str, id: &str) -> Option<protocol::Activity> {
    let asked = Request::People { network: Some(Network::Slack), relation: None, query: Some(name.into()), offset: 0, limit: 10 };
    match world.ask(asked) {
        Response::People { people, .. } => people.into_iter().find(|person| person.key == alpha(id)).and_then(|person| person.activity).map(|activity| *activity),
        other => panic!("{other:?}"),
    }
}

/// A huddle started by Ana in `#general` `started` seconds after the epoch, as the socket says it.
fn huddle_started_in_general(who: &[&str], started: i64) -> Value {
    let huddle = "1760000800.000800";
    json!({
        "type": "message", "subtype": "huddle_thread", "user": "USLACKBOT", "channel": "C0GEN", "team": "T01ALPHA",
        "ts": huddle, "event_ts": huddle,
        "room": {"id": "R0HUD", "call_family": "huddle", "created_by": "U0ANA", "channels": ["C0GEN"], "date_start": started,
                 "participants": who, "has_ended": false, "thread_root_ts": huddle},
    })
}

/// The same huddle, over: Slack changes its message.
fn huddle_ended_in_general() -> Value {
    json!({
        "type": "message", "subtype": "message_changed", "hidden": true, "channel": "C0GEN",
        "ts": "1760001100.000000", "event_ts": "1760001100.000000",
        "message": {
            "type": "message", "subtype": "huddle_thread", "user": "USLACKBOT", "channel": "C0GEN", "ts": "1760000800.000800",
            "room": {"id": "R0HUD", "call_family": "huddle", "created_by": "U0ANA", "channels": ["C0GEN"], "date_start": 1760000800,
                     "date_end": 1760001100, "participants": [], "has_ended": true, "thread_root_ts": "1760000800.000800"},
        },
    })
}

#[test]
fn one_sign_in_is_two_workspaces_each_with_its_sidebar_and_unread_state() {
    let world = World::start();
    world.ready();

    // Two workspaces of one sign-in are two accounts, each named and each knowing who I am.
    let accounts = world.accounts();
    let listed: Vec<(&str, &str, &str, Link)> = accounts
        .iter()
        .map(|account| (account.key.account.as_str(), account.name.as_str(), account.me.as_str(), account.link))
        .collect();
    assert_eq!(
        listed,
        [("T01ALPHA", "Acme", "U0ME", Link::Connected), ("T02BETA", "Side Project", "U0ME2", Link::Connected)]
    );
    let Response::Spaces { spaces } = world.ask(Request::Spaces { network: Some(Network::Slack) }) else {
        panic!("no spaces");
    };
    let named: Vec<(&str, &str)> = spaces.iter().map(|space| (space.key.id.as_str(), space.name.as_str())).collect();
    assert_eq!(named, [("T01ALPHA", "Acme"), ("T02BETA", "Side Project")]);
    assert_eq!(spaces[0].icon.as_ref().map(|icon| icon.kind), Some(MediaKind::Icon));
    assert_eq!(spaces[1].icon, None, "a workspace with no icon of its own has none");

    // The Space's tree is the sidebar: the user's own section first, then Slack's, in the order
    // the sections chain together, not the order they were listed in.
    let (groups, rows) = world.tree(&alpha("T01ALPHA")).unwrap();
    let sections: Vec<(&str, GroupKind, u32)> = groups.iter().map(|group| (group.name.as_str(), group.kind, group.count)).collect();
    assert_eq!(
        sections,
        [("Shipping", GroupKind::Section, 1), ("Channels", GroupKind::Section, 3), ("Direct messages", GroupKind::Directs, 3)],
        "the channel sections, then every direct conversation under the one group that is theirs"
    );
    let shown: Vec<(&str, &str, ConversationKind, &str)> = rows
        .iter()
        .map(|row| (row.key.id.as_str(), row.title.as_str(), row.kind, row.group.as_deref().unwrap()))
        .collect();
    assert_eq!(
        shown,
        [
            ("C0DEP", "#deploys", ConversationKind::Channel, "S0SHIP"),
            ("C0GEN", "#general", ConversationKind::Channel, "S0CHAN"),
            ("C0RND", "#random", ConversationKind::Channel, "S0CHAN"),
            ("C0SIDE", "#sidecar", ConversationKind::Channel, "S0CHAN"),
            ("D0ANA", "Ana", ConversationKind::Direct, "directs"),
            ("G0GRP", "ana, ben", ConversationKind::Group, "directs"),
            ("D0BOT", "Deploy Bot", ConversationKind::Direct, "directs"),
        ],
        "a direct conversation Slack no longer shows (D0OLD) is not in the sidebar"
    );
    let row = |id: &str| rows.iter().find(|row| row.key.id == id).unwrap();
    assert_eq!(row("D0ANA").peer.as_deref(), Some("U0ANA"));
    assert_eq!(row("D0ANA").avatar.as_ref().map(|avatar| (avatar.kind, avatar.width)), Some((MediaKind::Avatar, 72)));
    assert!(rows.iter().all(|row| row.call == CallSupport::Handoff && row.space.as_deref() == Some("T01ALPHA")));
    // What a row says of itself: where it is, what it is for, who may see it and post in it.
    assert_eq!(row("C0GEN").subtitle(), "Acme › Channels · Company-wide");
    assert_eq!(row("C0SIDE").topic, "Announcements only", "the purpose, where no topic is set");
    let flags = |id: &str| (row(id).private, row(id).read_only);
    assert_eq!((flags("C0GEN"), flags("C0DEP"), flags("C0SIDE"), flags("D0ANA")), ((false, false), (true, false), (false, true), (true, false)));
    // The direct conversations are in the Inbox as well, whatever their Space.
    let Response::Conversations { conversations: inbox, .. } =
        world.ask(Request::Inbox { network: Some(Network::Slack), filter: InboxFilter::Directs, offset: 0, limit: 50 })
    else {
        panic!("no inbox");
    };
    let mut direct: Vec<&str> = inbox.iter().map(|row| row.key.id.as_str()).collect();
    direct.sort_unstable();
    // The bot's and the group's conversations are read and quiet for over 30 days, so they are
    // not listed (polish rule I2) while they stay in the workspace's tree.
    assert_eq!(direct, ["D0ANA"]);
    let month_ago = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64 - 30 * 86_400;
    for quiet in ["D0BOT", "G0GRP"] {
        assert!(row(quiet).updated < month_ago && row(quiet).unread == 0 && row(quiet).mentions == 0, "{:?}", row(quiet));
    }

    // Unread, mentions and mute are Slack's own: `client.counts` and the muted-channels pref.
    let state = |id: &str| (row(id).unread, row(id).mentions, row(id).muted, row(id).badge());
    assert_eq!(state("C0GEN"), (1, 0, false, Badge::Dot));
    assert_eq!(state("C0DEP"), (2, 2, false, Badge::Count(2)));
    assert_eq!(state("C0RND"), (1, 0, true, Badge::None));
    assert_eq!(state("D0ANA"), (3, 3, false, Badge::Count(3)));
    assert_eq!(state("G0GRP"), (0, 0, false, Badge::None));
    assert_eq!(row("C0GEN").last_read.as_deref(), Some("1760000100.000100"));
    assert_eq!(world.account("T01ALPHA").attention, 5);
    assert_eq!(world.account("T02BETA").attention, 0);

    // The second workspace has no sections of its own, so it gets Slack's default.
    let (groups, rows) = world.tree(&beta("T02BETA")).unwrap();
    assert_eq!(groups.iter().map(|group| group.name.as_str()).collect::<Vec<_>>(), ["Channels"]);
    assert_eq!(rows.iter().map(|row| row.title.as_str()).collect::<Vec<_>>(), ["#main"]);

    // The list I own on Slack is the people I have direct conversations with.
    let asked = Request::People { network: Some(Network::Slack), relation: Some(Relation::Contact), query: None, offset: 0, limit: 50 };
    let Response::People { people, .. } = world.ask(asked) else {
        panic!("no people");
    };
    let partners: Vec<(&str, bool, &str)> = people.iter().map(|person| (person.name.as_str(), person.bot, person.status.as_str())).collect();
    // A bot is never among people (polish rule P2), though its DM is a contact's.
    assert_eq!(partners, [("Ana", false, "🎧 Heads down")]);

    // Every request and both sockets carried the browser the user signed in with, and the cookie.
    let calls = world.fake.calls.lock().unwrap().clone();
    for token in [ALPHA, BETA] {
        assert!(calls.iter().any(|call| call.token == token && call.method == "client.counts"));
    }
    for call in &calls {
        assert_eq!(call.user_agent, agent(), "{} was asked as another browser", call.method);
        assert_eq!(call.cookie, format!("d={COOKIE}"), "{}", call.method);
    }
    let shakes = world.fake.shakes.lock().unwrap().clone();
    let mut sockets: Vec<&str> = shakes.iter().map(|shake| shake.token.as_str()).collect();
    sockets.sort_unstable();
    assert_eq!(sockets, [ALPHA, BETA], "each workspace has a socket of its own");
    for shake in &shakes {
        assert_eq!((shake.user_agent.as_str(), shake.cookie.as_str()), (agent(), format!("d={COOKIE}").as_str()));
    }
    // Connecting listed the sidebar and nothing heavier, and fetched no history nobody needs.
    // The socket's address is derived, as the web client derives it, not asked for.
    let asked = |method: &str| calls.iter().any(|call| call.method == method);
    assert!(!asked("client.userBoot") && !asked("users.list") && !asked("conversations.list") && !asked("rtm.connect"));
    let fetched = |channel: &str| world.fake.calls(ALPHA, "conversations.history").iter().any(|call| call.params["channel"] == channel);
    assert!(!fetched("C0GEN") && !fetched("C0RND"));

    // Read on another device: the number goes without anyone asking Slack again.
    world.fake.push(ALPHA, json!({
        "type": "channel_marked", "channel": "C0DEP", "ts": "1760000310.000310",
        "unread_count": 0, "unread_count_display": 0, "num_mentions": 0, "num_mentions_display": 0,
        "mention_count": 0, "mention_count_display": 0, "event_ts": "1760000400.000000",
    }));
    let read = world.until("#deploys to be read elsewhere", || {
        world.conversation(&alpha("C0DEP")).filter(|row| row.mentions == 0)
    });
    assert_eq!((read.unread, read.last_read.as_deref()), (0, Some("1760000310.000310")));
    assert_eq!(world.account("T01ALPHA").attention, 3);

    // Muting and unmuting in Slack arrives as a pref change.
    world.fake.push(ALPHA, json!({"type": "pref_change", "name": "muted_channels", "value": "C0GEN", "event_ts": "1760000401.000000"}));
    world.until("#general to be muted", || world.conversation(&alpha("C0GEN")).filter(|row| row.muted));
    assert!(!world.conversation(&alpha("C0RND")).unwrap().muted, "what left the list is unmuted");

    // Reading here tells Slack, at that message.
    let read = Request::MarkRead { conversation: alpha("C0GEN"), message_id: "1760000300.000300".to_owned() };
    assert_eq!(world.ask(read), Response::Ok);
    let marked = world.until("Slack to be told #general was read", || {
        world.fake.calls(ALPHA, "conversations.mark").pop()
    });
    assert_eq!((marked.params["channel"].as_str(), marked.params["ts"].as_str()), ("C0GEN", "1760000300.000300"));
    assert_eq!(world.conversation(&alpha("C0GEN")).unwrap().unread, 0);
}

#[test]
fn a_channel_reads_as_it_does_in_slack_and_stays_current() {
    let world = World::start();
    world.ready();
    let general = alpha("C0GEN");
    let messages = world.general();
    let ids: Vec<&str> = messages.iter().map(|message| message.id.as_str()).collect();
    assert_eq!(
        ids,
        [
            "1760000090.000090", "1760000100.000100", "1760000110.000110", "1760000120.000120",
            "1760000150.000150", ROOT, "1760000300.000300"
        ],
        "oldest first, and the thread's replies are not in the channel"
    );
    let by_id = |id: &str| messages.iter().find(|message| message.id == id).unwrap();

    // Rich text, a mention of me, an image and reactions.
    let shipping = by_id("1760000300.000300");
    assert_eq!(shipping.text, "Shipping today 🚀 @Justin :partyparrot:");
    assert!(ranges(shipping).contains(&("today", &Style::Bold)));
    let me_named = Style::Mention { kind: MentionKind::User, id: "U0ME".to_owned() };
    assert!(ranges(shipping).contains(&("@Justin", &me_named)));
    assert!(shipping.mentions_me && !shipping.outgoing);
    assert_eq!((shipping.sender.id.as_str(), shipping.sender.name.as_str()), ("U0ANA", "Ana"));
    let avatar = shipping.sender.avatar.as_ref().expect("Ana's picture is Slack's own and is kept");
    assert_eq!((avatar.id.as_str(), avatar.kind), ("avatar:U0ANA:a1b2c3", MediaKind::Avatar));
    let [image] = &shipping.attachments[..] else {
        panic!("one attachment");
    };
    assert_eq!((image.name.as_str(), image.mime.as_str()), ("diagram.png", "image/png"));
    assert_eq!((image.file.id.as_str(), image.file.kind), ("F0IMG", MediaKind::Image));
    assert_eq!((image.file.width, image.file.height, image.file.bytes), (1600, 900, 48211));
    let thumb = image.thumb.as_ref().unwrap();
    assert_eq!((thumb.width, thumb.height, thumb.kind), (720, 405, MediaKind::Image), "the size a row shows at 1x");
    let reactions: Vec<(&str, u32, bool, bool)> = shipping
        .reactions
        .iter()
        .map(|reaction| (reaction.emoji.as_str(), reaction.count, reaction.mine, reaction.file.is_some()))
        .collect();
    // A custom emoji is a picture once the workspace list has been read, which a message
    // that names one does. The picker is not required.
    assert_eq!(reactions, [("🎉", 2, true, false), (":partyparrot:", 1, false, true)]);
    assert_eq!(world.fake.calls(ALPHA, "emoji.list").len(), 1);

    // Its files are registered with their sizes before any byte is fetched. Only the upload is
    // asked for here: its address is the fake's, and the avatar's and emoji's are Slack's own.
    let wanted = vec![image.file.id.clone(), thumb.id.clone(), "F0NOPE".to_owned()];
    let Response::Media { files } = world.ask(Request::Fetch { retry: false, size: None, account: general.account(), ids: wanted, span: None }) else {
        panic!("no media");
    };
    let known: Vec<(&str, MediaKind, u32, u32)> = files.iter().map(|file| (file.id.as_str(), file.kind, file.width, file.height)).collect();
    assert_eq!(known, [("F0IMG", MediaKind::Image, 1600, 900), ("F0IMG:thumb", MediaKind::Image, 720, 405)]);

    // The thumbnail is fetched at the size it is drawn: as registered when the shell names no
    // size or a small one, and the smallest of Slack's other sizes that is large enough for a
    // 2x screen (400 points wide is 800 pixels), never one that would be blurry.
    let small = world.fetched(&general, "F0IMG:thumb", Some(400));
    assert!(world.fake.file("/files-tmb/T01ALPHA-F0IMG-0a1b2c/diagram_720.png").is_some());
    let sharp = world.fetched(&general, "F0IMG:thumb", Some(800));
    assert!(world.fake.file("/files-tmb/T01ALPHA-F0IMG-0a1b2c/diagram_960.png").is_some(), "{:?}", world.fake.files());
    assert_eq!((small.id.as_str(), sharp.id.as_str()), ("F0IMG:thumb", "F0IMG:thumb"), "one file, whatever its size");
    assert!(world.fake.file("/files-tmb/T01ALPHA-F0IMG-0a1b2c/diagram_480.png").is_none(), "smaller than the row shows, so never asked for");
    assert!(world.fake.file("/files-tmb/T01ALPHA-F0IMG-0a1b2c/diagram_1024.png").is_none(), "larger than needed");
    // A screen that wants more than Slack made a thumbnail for gets the picture itself.
    world.fetched(&general, "F0IMG:thumb", Some(1500));
    world.until("the picture itself", || world.fake.files().into_iter().filter(|call| call.method == "file:/files-pri/T01ALPHA-F0IMG/diagram.png").nth(1));

    // The first message of a thread says how much hangs off it.
    let thread = by_id(ROOT).thread.as_ref().unwrap();
    assert_eq!((thread.id.as_str(), thread.replies, thread.last), ("C0GEN:1760000200.000200", 2, 1760000260));
    let faces: Vec<&str> = thread.participants.iter().map(|person| person.id.as_str()).collect();
    assert_eq!(faces, ["U0ME", "U0ANA"], "who replied, the latest first");

    // A bot's card is a card, a join is one grey line, an edit is marked.
    let deploy = by_id("1760000150.000150");
    assert!(deploy.sender.bot && deploy.sender.name == "Deploy Bot" && deploy.kind == MessageKind::Normal);
    let card = deploy.card.as_deref().expect("the bot's attachment is drawn as a card");
    assert_eq!((deploy.text.as_str(), card.title.as_str(), card.text.as_str()), ("", "Deploy #42 succeeded", "main → prod in 4 min"));
    assert_eq!((card.fields.as_slice(), card.color), (&[("Commit".to_owned(), "abc123".to_owned())][..], Some(0x2e_b886)));
    let joined = by_id("1760000120.000120");
    assert_eq!((joined.kind.clone(), joined.text.as_str()), (MessageKind::System, "@Ben Ito has joined the channel"));
    let mine = by_id("1760000100.000100");
    assert!(mine.edited && mine.outgoing && mine.text == "morning");

    // A link's card is Slack's; its picture is kept only when Slack serves it.
    let linked = by_id("1760000110.000110");
    assert_eq!(linked.text, "https://example.com/post");
    assert!(ranges(linked).contains(&("https://example.com/post", &Style::Link { url: "https://example.com/post".to_owned() })));
    let [post, other] = &linked.previews[..] else {
        panic!("two previews");
    };
    assert_eq!((post.url.as_str(), post.site.as_str(), post.title.as_str()), ("https://example.com/post", "Example", "A post"));
    assert_eq!(post.description, "What we learned shipping weekly.");
    assert_eq!(post.image.as_ref().map(|image| (image.width, image.height)), Some((800, 418)));
    assert_eq!(other.image, None);

    // Block Kit buttons render as interactive MessageControls instead of Unsupported placeholders.
    let buttons = by_id("1760000090.000090");
    assert_eq!(buttons.kind, MessageKind::Normal);
    assert_eq!(buttons.controls.len(), 1);
    assert_eq!(buttons.controls[0].block_id, "a1");
    assert_eq!(buttons.controls[0].action_id, "approve");
    assert_eq!(buttons.controls[0].label, "Approve");
    assert_eq!(buttons.controls[0].value, "42");

    // Live: a message with a photo arrives on the socket.
    let before = world.conversation(&general).unwrap().unread;
    let photo = json!({
        "id": "F0NEW", "name": "whiteboard.jpg", "title": "whiteboard.jpg", "mimetype": "image/jpeg", "filetype": "jpg",
        "size": 91822, "mode": "hosted", "original_w": 1200, "original_h": 900,
        "url_private": "https://files.slack.com/files-pri/T01ALPHA-F0NEW/whiteboard.jpg",
        "thumb_360": "https://files.slack.com/files-tmb/T01ALPHA-F0NEW-9f/whiteboard_360.jpg", "thumb_360_w": 360, "thumb_360_h": 270,
        "thumb_480": "https://files.slack.com/files-tmb/T01ALPHA-F0NEW-9f/whiteboard_480.jpg", "thumb_480_w": 480, "thumb_480_h": 360,
    });
    let photo: Value = serde_json::from_str(&photo.to_string().replace("https://files.slack.com", &world.fake.base)).unwrap();
    let live = "1760000500.000500";
    world.fake.push(ALPHA, json!({
        "type": "message", "subtype": "file_share", "channel": "C0GEN", "user": "U0BEN", "text": "from the offsite",
        "files": [photo], "upload": true, "ts": live, "event_ts": live, "channel_type": "channel",
    }));
    let arrived = world.until("the photo to arrive", || world.message(&general, live));
    assert_eq!((arrived.text.as_str(), arrived.sender.name.as_str()), ("from the offsite", "Ben Ito"));
    let shown = arrived.attachments[0].thumb.as_ref().unwrap();
    assert_eq!((arrived.attachments[0].file.width, arrived.attachments[0].file.height), (1200, 900));
    assert_eq!((shown.id.as_str(), shown.width, shown.height), ("F0NEW:thumb", 1200, 900)); // No 720 thumb, so the small upload itself is the row's size.
    let row = world.conversation(&general).unwrap();
    assert_eq!((row.unread, row.preview.as_str()), (before + 1, "from the offsite"));


    // Reactions come and go one person at a time.
    let react = |kind: &str, user: &str| {
        world.fake.push(ALPHA, json!({
            "type": kind, "user": user, "reaction": "eyes", "item_user": "U0BEN",
            "item": {"type": "message", "channel": "C0GEN", "ts": live}, "event_ts": "1760000501.000000",
        }))
    };
    let seen = |count: u32, mine: bool| {
        world.until("the reaction to change", || {
            let reactions = world.message(&general, live)?.reactions;
            reactions.iter().any(|reaction| (reaction.emoji.as_str(), reaction.count, reaction.mine) == ("👀", count, mine)).then_some(())
        })
    };
    react("reaction_added", "U0ANA");
    seen(1, false);
    react("reaction_added", "U0ME");
    seen(2, true);
    react("reaction_removed", "U0ANA");
    seen(1, true);

    // An edit replaces the text and says so.
    world.fake.push(ALPHA, json!({
        "type": "message", "subtype": "message_changed", "hidden": true, "channel": "C0GEN",
        "ts": "1760000502.000000", "event_ts": "1760000502.000000",
        "message": {"type": "message", "subtype": "file_share", "user": "U0BEN", "text": "from the *offsite* on Tuesday",
                    "files": [photo], "ts": live, "edited": {"user": "U0BEN", "ts": "1760000502.000000"},
                    "reactions": [{"name": "eyes", "users": ["U0ME"], "count": 1}]},
        "previous_message": {"type": "message", "user": "U0BEN", "text": "from the offsite", "ts": live},
    }));
    let edited = world.until("the edit", || world.message(&general, live).filter(|message| message.edited));
    assert_eq!(edited.text, "from the offsite on Tuesday");
    assert!(ranges(&edited).contains(&("offsite", &Style::Bold)));
    assert_eq!(edited.attachments.len(), 1);
    assert_eq!(world.conversation(&general).unwrap().unread, before + 1, "an edit is not a new message");

    // A GIF's row picture is Slack's moving copy at the size drawn, never the original.
    let gif = json!({
        "id": "F0GIF", "name": "hop.gif", "title": "hop.gif", "mimetype": "image/gif", "filetype": "gif",
        "size": 2310144, "mode": "hosted", "original_w": 498, "original_h": 280,
        "url_private": "https://files.slack.com/files-pri/T01ALPHA-F0GIF/hop.gif",
        "thumb_360": "https://files.slack.com/files-tmb/T01ALPHA-F0GIF-1c/hop_360.png", "thumb_360_w": 360, "thumb_360_h": 202,
        "thumb_360_gif": "https://files.slack.com/files-tmb/T01ALPHA-F0GIF-1c/hop_360.gif",
        "thumb_480": "https://files.slack.com/files-tmb/T01ALPHA-F0GIF-1c/hop_480.png", "thumb_480_w": 480, "thumb_480_h": 270,
        "thumb_480_gif": "https://files.slack.com/files-tmb/T01ALPHA-F0GIF-1c/hop_480.gif",
        "deanimate_gif": "https://files.slack.com/files-tmb/T01ALPHA-F0GIF-1c/hop_deanimate_gif.png",
    });
    let gif: Value = serde_json::from_str(&gif.to_string().replace("https://files.slack.com", &world.fake.base)).unwrap();
    let hop = "1760000500.000600";
    world.fake.push(ALPHA, json!({
        "type": "message", "subtype": "file_share", "channel": "C0GEN", "user": "U0BEN", "text": "",
        "files": [gif], "upload": true, "ts": hop, "event_ts": hop, "channel_type": "channel",
    }));
    let hopped = world.until("the GIF to arrive", || world.message(&general, hop));
    let shown = hopped.attachments[0].thumb.clone().unwrap();
    assert_eq!((hopped.attachments[0].file.kind, shown.width, shown.height), (MediaKind::Gif, 480, 270));
    world.fetched(&general, &shown.id, Some(400));
    assert!(world.fake.file("/files-tmb/T01ALPHA-F0GIF-1c/hop_480.gif").is_some(), "{:?}", world.fake.files());
    assert!(world.fake.file("/files-tmb/T01ALPHA-F0GIF-1c/hop_480.png").is_none() && world.fake.file("/files-pri/T01ALPHA-F0GIF/hop.gif").is_none());
    // Gone again, so what follows counts the channel as it was.
    world.fake.push(ALPHA, json!({
        "type": "message", "subtype": "message_deleted", "hidden": true, "channel": "C0GEN",
        "deleted_ts": hop, "ts": "1760000502.500000", "event_ts": "1760000502.500000",
    }));
    world.until("the GIF to go", || world.message(&general, hop).is_none().then_some(()));

    // A delete removes it.
    world.fake.push(ALPHA, json!({
        "type": "message", "subtype": "message_deleted", "hidden": true, "channel": "C0GEN",
        "deleted_ts": live, "ts": "1760000503.000000", "event_ts": "1760000503.000000",
        "previous_message": {"type": "message", "user": "U0BEN", "text": "from the offsite on Tuesday", "ts": live},
    }));
    world.until("the delete", || world.message(&general, live).is_none().then_some(()));
    assert_eq!(world.messages(&general).len(), 7);
    assert!(world.message(&general, ROOT).is_some(), "only the deleted message went");

    // A huddle's live event and its update share one message id.
    let huddle = "1760000800.000800";
    let room = |ended: bool| json!({
        "id": "R0HUD", "name": "", "media_server": "", "created_by": "U0ANA", "date_start": 1760000800,
        "date_end": if ended { 1760001100 } else { 0 },
        "participants": if ended { json!([]) } else { json!(["U0ANA"]) },
        "participant_history": ["U0ANA", "U0BEN", "U0ANA"],
        "participants_camera_on": [], "participants_camera_off": [], "participants_screenshare_on": [],
        "participants_screenshare_off": [], "canvas_thread_ts": huddle, "thread_root_ts": huddle, "channels": ["C0GEN"],
        "is_dm_call": false, "was_rejected": false, "was_missed": false, "was_accepted": false, "has_ended": ended,
        "background_id": "GRADIENT_03", "is_prewarmed": false, "is_scheduled": false, "call_family": "huddle",
    });
    let started = json!({
        "type": "message", "subtype": "huddle_thread", "user": "USLACKBOT", "channel": "C0GEN", "team": "T01ALPHA",
        "text": "A huddle started", "no_notifications": true, "ts": huddle, "room": room(false),
        "permalink": "https://acme.slack.com/call/R0HUD", "event_ts": huddle, "channel_type": "channel",
    });
    world.fake.push(ALPHA, started.clone());
    let line = world.until("the huddle's line", || world.message(&general, huddle));
    assert_eq!((line.kind, line.text.as_str()), (MessageKind::System, "A huddle started"));
    let call = line.call.expect("structured live huddle");
    assert_eq!(call.outcome, protocol::CallOutcome::Live);
    assert_eq!(call.caller_id, "U0ANA");
    assert_eq!(call.participants, ["U0ANA"]);
    assert_eq!(call.seconds, None);
    let mut ended = started;
    ended["room"] = room(true);
    world.fake.push(ALPHA, json!({
        "type": "message", "subtype": "message_changed", "hidden": true, "channel": "C0GEN",
        "ts": "1760001100.000000", "event_ts": "1760001100.000000", "message": ended,
    }));
    let line = world.until("the huddle to end", || world.message(&general, huddle).filter(|line| line.text != "A huddle started"));
    assert_eq!((line.kind, line.text.as_str()), (MessageKind::System, "A huddle happened · 5 min"));
    let call = line.call.expect("structured ended huddle");
    assert_eq!(call.outcome, protocol::CallOutcome::Ended);
    assert_eq!(call.participants, ["U0ANA", "U0BEN"]);
    assert_eq!(call.seconds, Some(300));

    let dm = alpha("D0ANA");
    let missed = "1760001200.000000";
    world.fake.push(ALPHA, json!({
        "type": "message", "subtype": "huddle_thread", "channel": "D0ANA", "channel_type": "im",
        "user": "USLACKBOT", "ts": missed, "event_ts": missed,
        "room": { "is_dm_call": true, "was_missed": true },
    }));
    let line = world.until("the missed huddle", || world.message(&dm, missed));
    assert_eq!(line.text, "Missed huddle");
    assert_eq!(line.call.unwrap().outcome, protocol::CallOutcome::Missed);

    // Scrolling past the oldest cached message asks Slack for the page before it.
    let oldest = "1760000090.000090";
    let older = || Request::Messages { conversation: general.clone(), page: Page::Before { id: oldest.to_owned() }, limit: 50 };
    let Response::Messages { messages, older: more, .. } = world.ask(older()) else {
        panic!("no page");
    };
    assert!(messages.is_empty() && !more);
    let asked = world.until("Slack to be asked for the older page", || {
        world.fake.calls(ALPHA, "conversations.history").into_iter().find(|call| call.params.contains_key("latest"))
    });
    assert_eq!((asked.params["channel"].as_str(), asked.params["latest"].as_str()), ("C0GEN", oldest));
    let first = world.until("the older page", || match world.ask(older()) {
        Response::Messages { mut messages, .. } => messages.pop(),
        _ => None,
    });
    assert_eq!((first.id.as_str(), first.text.as_str()), ("1760000050.000050", "first one in"));

    // Every file was fetched as the browser the session's other requests name. (The fake's
    // host is one the cache fetches from openly; that only `files.slack.com` is handed the
    // token and cookie is the cache's own test, and which headers the adapter hands over is
    // the adapter's.)
    let files = world.fake.files();
    assert!(files.len() >= 4, "{files:?}");
    for call in &files {
        assert!(same_browser(&call.user_agent, agent()), "{} was fetched as {:?}", call.method, call.user_agent);
    }
}

#[test]
fn a_thread_is_a_conversation_that_can_be_read_and_answered() {
    let world = World::start();
    world.ready();
    let general = alpha("C0GEN");
    world.general();
    let thread = alpha("C0GEN:1760000200.000200");

    // The id on the first message's summary opens the thread: its first message and replies.
    let replies = world.until("the thread's replies", || Some(world.messages(&thread)).filter(|found| found.len() == 3));
    let read: Vec<(&str, &str, &str)> = replies
        .iter()
        .map(|message| (message.id.as_str(), message.sender.name.as_str(), message.text.as_str()))
        .collect();
    assert_eq!(
        read,
        [
            (ROOT, "Ben Ito", "Who is on call?"),
            ("1760000230.000230", "Ana", "Me until Friday."),
            ("1760000260.000260", "Justin", "Then me."),
        ]
    );
    assert!(replies[2].outgoing);
    let row = world.until("the thread's read state", || world.conversation(&thread).filter(|row| row.unread == 1));
    assert_eq!((row.kind, row.title.as_str()), (ConversationKind::Thread, "Thread in #general"));
    assert_eq!((row.parent.as_deref(), row.root.as_deref()), (Some("C0GEN"), Some(ROOT)), "a thread names what it hangs off");
    let hanging = world.until("the unread reply on the first message", || {
        world.message(&general, ROOT)?.thread.filter(|summary| summary.unread == 1)
    });
    assert_eq!(hanging.replies, 2);
    assert_eq!(row.last_read.as_deref(), Some("1760000230.000230"), "Slack's own marker for a thread I follow");
    let in_channel = |id: &str| world.message(&general, id).is_some();
    assert!(!in_channel("1760000230.000230") && !in_channel("1760000260.000260"));

    // A reply arriving live lands in the thread, not the channel, and the count on the first
    // message goes up.
    let live = "1760000600.000600";
    world.fake.push(ALPHA, json!({
        "type": "message", "channel": "C0GEN", "user": "U0ANA", "text": "I can take it", "ts": live,
        "thread_ts": ROOT, "parent_user_id": "U0BEN", "event_ts": live, "channel_type": "channel",
    }));
    let reply = world.until("the live reply", || world.message(&thread, live));
    assert_eq!((reply.text.as_str(), reply.sender.name.as_str()), ("I can take it", "Ana"));
    assert!(!in_channel(live), "a reply is no longer dropped, and no longer in the channel");
    let summary = world.until("the count to rise", || {
        world.message(&general, ROOT)?.thread.filter(|summary| summary.replies == 3)
    });
    assert_eq!(summary.last, 1760000600);
    let faces: Vec<&str> = summary.participants.iter().map(|person| person.id.as_str()).collect();
    assert_eq!(faces, ["U0ANA", "U0ME"], "whoever replied last comes first");

    // Slack's own count, when it comes, is the count.
    world.fake.push(ALPHA, json!({
        "type": "message", "subtype": "message_replied", "hidden": true, "channel": "C0GEN",
        "ts": "1760000601.000000", "event_ts": "1760000601.000000",
        "message": {"type": "message", "user": "U0BEN", "text": "Who is on call?", "ts": ROOT, "thread_ts": ROOT,
                    "reply_count": 5, "reply_users_count": 2, "latest_reply": "1760000650.000650", "reply_users": ["U0ANA", "U0ME"]},
    }));
    world.until("Slack's count", || world.message(&general, ROOT)?.thread.filter(|summary| summary.replies == 5));

    // A reply also sent to the channel shows in both, pointing at what it answers.
    let shared = "1760000700.000700";
    world.fake.push(ALPHA, json!({
        "type": "message", "subtype": "thread_broadcast", "channel": "C0GEN", "user": "U0ANA", "text": "Resolved, for everyone", "ts": shared,
        "thread_ts": ROOT, "root": {"type": "message", "user": "U0BEN", "text": "Who is on call?", "ts": ROOT, "thread_ts": ROOT},
        "event_ts": shared, "channel_type": "channel",
    }));
    let broadcast = world.until("the shared reply in the channel", || world.message(&general, shared));
    let answered = broadcast.reply_to.as_ref().unwrap();
    assert_eq!((answered.id.as_str(), answered.sender.as_str(), answered.snippet.as_str()), (ROOT, "Ben Ito", "Who is on call?"));
    assert_eq!((answered.person.as_ref(), answered.deleted), (Some(&alpha("U0BEN")), false));
    assert!(world.message(&thread, shared).is_some());

    // Someone typing in the thread is typing there, not in the channel.
    world.fake.push(ALPHA, json!({"type": "user_typing", "channel": "C0GEN", "user": "U0BEN", "thread_ts": ROOT}));
    let typing_in = |conversation: &Key| match world.ask(Request::Watch(Watching { conversation: Some(conversation.clone()), ..Watching::default() })) {
        Response::Watching { typists, .. } => typists,
        other => panic!("{other:?}"),
    };
    let typists = world.until("typing in the thread", || Some(typing_in(&thread)).filter(|typists| !typists.is_empty()));
    assert_eq!(typists[0].name, "Ben Ito");
    assert!(typing_in(&general).is_empty());

    // Sending to the thread's conversation is a reply in that thread.
    let client_id = "1760400000123456";
    let pending = world.send(&thread, client_id, "On it.");
    assert_eq!((pending.state, pending.id.as_str()), (SendState::Pending, client_id));
    let posted = world.until("the reply to reach Slack", || world.fake.calls(ALPHA, "chat.postMessage").pop());
    assert_eq!((posted.params["channel"].as_str(), posted.params["thread_ts"].as_str()), ("C0GEN", ROOT));
    assert_eq!(posted.params.get("reply_broadcast"), None);
    assert_eq!(client_id_in(&posted.params["client_msg_id"]), client_id);
    let sent = world.until("the reply to be sent", || {
        let ours = |message: &Message| message.client_id.as_deref() == Some(client_id) && message.state == SendState::Sent;
        world.messages(&thread).into_iter().find(ours)
    });
    assert!(sent.id.starts_with("17600010") && sent.outgoing && sent.text == "On it.");
    assert!(!in_channel(&sent.id));
    let mine = world.messages(&thread).into_iter().filter(|message| message.client_id.as_deref() == Some(client_id)).count();
    assert_eq!(mine, 1, "the pending row became the sent one");

    // Reading the thread tells Slack about the thread, not the channel.
    let read = Request::MarkRead { conversation: thread.clone(), message_id: sent.id.clone() };
    assert_eq!(world.ask(read), Response::Ok);
    let marked = world.until("Slack to be told the thread was read", || {
        world.fake.calls(ALPHA, "subscriptions.thread.mark").pop()
    });
    let said = |name: &str| marked.params[name].as_str();
    assert_eq!((said("channel"), said("thread_ts"), said("ts")), ("C0GEN", ROOT, sent.id.as_str()));
    assert!(world.fake.calls(ALPHA, "conversations.mark").is_empty());
    world.until("the first message to show nothing unread", || {
        world.message(&general, ROOT)?.thread.filter(|summary| summary.unread == 0)
    });

    // Typing in the thread says where.
    assert_eq!(world.ask(Request::Typing { conversation: thread.clone(), activity: protocol::Compose::Typing }), Response::Ok);
    let typing = world.until("typing to reach Slack", || world.fake.heard(ALPHA, "user_typing").pop());
    assert_eq!((typing["channel"].as_str(), typing["thread_ts"].as_str()), (Some("C0GEN"), Some(ROOT)));

    // The huddle of a thread's conversation is its channel's, in the official app.
    let Response::Link { url } = world.ask(Request::Handoff { conversation: thread }) else {
        panic!("no link");
    };
    assert_eq!(url, "https://app.slack.com/huddle/T01ALPHA/C0GEN");
}

#[test]
fn slack_huddle_history_opens_its_thread_and_links_its_notes() {
    let world = World::start_with(|fake| {
        fake.extra_conversations.lock().unwrap().push(json!({
            "id": "C0HUD", "name": "huddle-fixture", "is_channel": true, "is_member": true, "created": 1760000000,
        }));
    });
    world.ready();
    let channel = alpha("C0HUD");
    let history = world.until("the huddle history", || Some(world.messages(&channel)).filter(|page| page.len() == 3));
    let [quiet, ended, live] = history.as_slice() else { unreachable!() };
    assert_eq!(live.call.as_ref().unwrap().outcome, protocol::CallOutcome::Live);
    assert_eq!(ended.call.as_ref().unwrap().participants, ["U0ANA", "U0BEN"]);
    let summary = ended.thread.as_ref().expect("the huddle thread");
    assert_eq!(summary.id, "C0HUD:1760000200.000200");
    assert_eq!(summary.replies, 3);

    let notes: Vec<_> = ended.all_cards().collect();
    let [notes] = notes.as_slice() else { panic!("expected one notes card, got {notes:?}") };
    assert_eq!(notes.author, "Huddle notes");
    assert_eq!(notes.title, "Launch recap");
    assert_eq!(notes.text, "The team agreed to launch Tuesday.");
    assert_eq!(notes.title_link, "https://acme.slack.com/docs/T01ALPHA/F0NOTES");
    assert!(quiet.call.is_some(), "sparse huddles still have a summary");
    assert_eq!(quiet.thread.as_ref().unwrap().replies, 0);
    let notes = quiet.all_cards().next().expect("canvas id alone makes a notes card");
    assert_eq!(notes.title_link, "https://acme.slack.com/docs/T01ALPHA/F0QUIET");

    let thread = alpha(&summary.id);
    let replies = world.until("the huddle's replies", || Some(world.messages(&thread)).filter(|page| page.len() == 4));
    assert_eq!(replies.last().unwrap().text, "The launch checklist is ready");
    let asked = world.fake.calls(ALPHA, "conversations.replies");
    assert!(asked.iter().any(|call| call.params["channel"] == "C0HUD" && call.params["ts"] == "1760000200.000200"));
    assert!(world.message(&channel, &replies.last().unwrap().id).is_none());
}

#[test]
fn a_huddles_channel_lists_who_is_in_it_as_they_join_and_leave() {
    let world = World::start();
    world.ready();
    let general = alpha("C0GEN");
    let in_the_huddle = |world: &World, total: u32| {
        world.until(&format!("the huddle's channel to list {total}"), || {
            world.conversation(&general)?.occupants.filter(|inside| inside.total == total)
        })
    };
    assert!(world.conversation(&general).unwrap().occupants.is_none(), "no huddle has started");

    // Ana starts a huddle: the message that carries the room, as the card reads it.
    let huddle = "1760000800.000800";
    let room = |who: &[&str]| {
        json!({
            "id": "R0HUD", "created_by": "U0ANA", "date_start": 1760000800, "channels": ["C0GEN"],
            "participants": who, "has_ended": false, "call_family": "huddle", "thread_root_ts": huddle,
        })
    };
    world.fake.push(ALPHA, json!({
        "type": "message", "subtype": "huddle_thread", "user": "USLACKBOT", "channel": "C0GEN", "team": "T01ALPHA",
        "ts": huddle, "event_ts": huddle, "room": room(&["U0ANA"]),
    }));
    let one = in_the_huddle(&world, 1);
    assert_eq!(who(&one), ["Ana"]);
    assert_eq!(one.people[0].person, alpha("U0ANA"));
    assert!(one.people[0].avatar.is_some(), "the face on the row is Ana's own");

    // Ben joins: the socket says so, carrying the room as it stands now.
    world.fake.push(ALPHA, json!({
        "type": "sh_room_join", "user": "U0BEN", "channel": "C0GEN", "event_ts": "1760000850.000000",
        "room": room(&["U0ANA", "U0BEN"]),
    }));
    let two = in_the_huddle(&world, 2);
    assert_eq!(who(&two), ["Ana", "Ben Ito"]);

    // He leaves again: this one names him and the channel, and nothing else.
    world.fake.push(ALPHA, json!({"type": "sh_room_leave", "user": "U0BEN", "channel": "C0GEN", "event_ts": "1760000900.000000"}));
    let one = in_the_huddle(&world, 1);
    assert_eq!(who(&one), ["Ana"]);

    // The huddle ends: Slack updates the same message.
    world.fake.push(ALPHA, json!({
        "type": "message", "subtype": "message_changed", "hidden": true, "channel": "C0GEN",
        "ts": "1760001100.000000", "event_ts": "1760001100.000000",
        "message": {
            "type": "message", "subtype": "huddle_thread", "user": "USLACKBOT", "channel": "C0GEN", "ts": huddle,
            "room": {
                "id": "R0HUD", "created_by": "U0ANA", "date_start": 1760000800, "date_end": 1760001100, "channels": ["C0GEN"],
                "participants": [], "has_ended": true, "call_family": "huddle",
            },
        },
    }));
    world.until("the huddle's channel to be empty again", || world.conversation(&general)?.occupants.is_none().then_some(()));
}

#[test]
fn a_huddle_running_before_the_connection_is_listed_once_its_history_is_read_and_a_reconnect_forgets_it() {
    let world = World::start_with(|fake| {
        fake.extra_conversations.lock().unwrap().push(json!({
            "id": "C0HUD", "name": "huddle-fixture", "is_channel": true, "is_member": true, "created": 1760000000,
        }));
    });
    world.ready();
    let channel = alpha("C0HUD");
    let running = |world: &World| world.conversation(&channel).and_then(|row| row.occupants).filter(|inside| inside.total == 1);
    let listed = |world: &World, what: &str| world.until(what, || running(world));
    // Nothing is asked of Slack to find a huddle: the row lists nobody until a page that is
    // read anyway says so.
    assert!(running(&world).is_none());

    // The conversation is opened, which reads its history: the huddle's message there says it
    // is running, with Ana in it.
    world.until("the huddle history", || Some(world.messages(&channel)).filter(|page| page.len() == 3));
    let inside = listed(&world, "the running huddle to be listed");
    assert_eq!(who(&inside), ["Ana"]);
    assert!(world.fake.calls(ALPHA, "conversations.history").iter().all(|call| call.params["limit"] == "50"), "only the page the opening asked for");

    // The socket drops, and nothing heard before it is trusted on the connection that follows:
    // the row is empty again, though the huddle never stopped.
    world.fake.push(ALPHA, json!({"type": "goodbye"}));
    world.until("the socket to be opened again", || {
        (world.fake.shakes.lock().unwrap().iter().filter(|shake| shake.token == ALPHA).count() == 2).then_some(())
    });
    world.until("the huddle to be forgotten", || world.conversation(&channel)?.occupants.is_none().then_some(()));
    assert!(
        world.fake.calls.lock().unwrap().iter().all(|call| !call.method.contains("room") && !call.method.contains("huddle")),
        "nothing is asked of Slack to find a huddle"
    );

    // Slack says again that it is running, and it is listed again.
    let live = "1760000600.000600";
    world.fake.push(ALPHA, json!({
        "type": "message", "subtype": "message_changed", "hidden": true, "channel": "C0HUD",
        "ts": "1760000650.000000", "event_ts": "1760000650.000000",
        "message": {
            "type": "message", "subtype": "huddle_thread", "user": "USLACKBOT", "channel": "C0HUD", "ts": live,
            "room": {"id": "R0LIVE", "call_family": "huddle", "created_by": "U0ANA", "has_ended": false,
                     "date_start": 1760000600, "participants": ["U0ANA"], "thread_root_ts": live},
        },
    }));
    assert_eq!(who(&listed(&world, "the huddle to be listed again after the reconnect")), ["Ana"]);
}

#[test]
fn a_row_on_screen_whose_newest_message_is_a_running_huddle_lists_it_without_being_opened() {
    let world = World::start_with(|fake| {
        fake.extra_conversations.lock().unwrap().push(json!({
            "id": "C0HUD", "name": "huddle-fixture", "is_channel": true, "is_member": true, "created": 1760000000,
        }));
    });
    world.ready();
    let channel = alpha("C0HUD");
    // The row is on screen with no preview of its own. The shell asks for its newest message, as
    // it does for any such row; the conversation is never opened.
    world.ask(Request::Watch(Watching { rows: vec![channel.clone()], ..Watching::default() }));
    world.until("the row's newest message to be asked for", || {
        world.fake.calls(ALPHA, "conversations.history").into_iter().find(|call| call.params["channel"] == "C0HUD" && call.params["limit"] == "1")
    });
    let inside = world.until("the huddle to be listed from the row's newest message", || {
        world.conversation(&channel)?.occupants.filter(|inside| inside.total == 1)
    });
    assert_eq!(who(&inside), ["Ana"]);
    assert!(
        world.fake.calls(ALPHA, "conversations.history").iter().all(|call| call.params["limit"] == "1"),
        "one message for the row, never the page an opening reads"
    );
}

#[test]
fn in_a_huddle_on_a_person_names_the_conversation_it_is_in() {
    let world = World::start();
    world.ready();
    let general = alpha("C0GEN");
    // Ana's profile says she is in a huddle. Which conversation it is in, nothing has said.
    assert_eq!(doing(&world, "Ana", "U0ANA").and_then(|activity| activity.conversation), None);

    // She starts one in #general ten minutes ago: "In a huddle" now opens that channel, and
    // says how long it has run.
    let started = now() - 600;
    world.fake.push(ALPHA, huddle_started_in_general(&["U0ANA"], started));
    let hers = world.until("Ana's huddle to name its conversation", || {
        doing(&world, "Ana", "U0ANA").filter(|activity| activity.conversation.is_some())
    });
    assert_eq!(
        (hers.kind, hers.conversation.clone(), hers.name.as_str(), hers.started),
        (protocol::ActivityKind::Huddle, Some(general.clone()), "#general", Some(started))
    );

    // It ends: she is in no huddle that is known, wherever her profile says she is.
    world.fake.push(ALPHA, huddle_ended_in_general());
    let hers = world.until("Ana's huddle to name no conversation", || {
        doing(&world, "Ana", "U0ANA").filter(|activity| activity.conversation.is_none())
    });
    assert_eq!(hers.kind, protocol::ActivityKind::Huddle, "her profile still says she is in one");
}

#[test]
fn someone_a_huddle_lists_is_in_a_huddle_though_their_profile_says_nothing() {
    let world = World::start();
    world.ready();
    let general = alpha("C0GEN");
    // The shell has Ben on screen, so chatd keeps what he is doing for him.
    world.ask(Request::Watch(Watching { people: vec![alpha("U0BEN")], ..Watching::default() }));
    assert!(doing(&world, "Ben", "U0BEN").is_none(), "his profile says nothing, and no huddle lists him");

    world.fake.push(ALPHA, huddle_started_in_general(&["U0ANA"], now() - 600));
    assert!(doing(&world, "Ben", "U0BEN").is_none(), "a huddle he is not in says nothing of him");
    world.fake.push(ALPHA, json!({"type": "sh_room_join", "user": "U0BEN", "channel": "C0GEN", "event_ts": "1760000850.000000"}));
    let his = world.until("Ben to be in a huddle", || doing(&world, "Ben", "U0BEN"));
    assert_eq!(
        (his.kind, his.conversation.clone(), his.name.as_str()),
        (protocol::ActivityKind::Huddle, Some(general.clone()), "#general")
    );

    world.fake.push(ALPHA, json!({"type": "sh_room_leave", "user": "U0BEN", "channel": "C0GEN", "event_ts": "1760000900.000000"}));
    world.until("Ben to be in no huddle", || doing(&world, "Ben", "U0BEN").is_none().then_some(()));
}

/// An event that names no room names a person and the conversation. What is kept of the person is
/// only what looks like one of Slack's ids: nothing else reaches a row.
#[test]
fn a_room_event_that_names_no_room_keeps_only_what_looks_like_a_person() {
    let world = World::start();
    world.ready();
    let general = alpha("C0GEN");
    world.fake.push(ALPHA, huddle_started_in_general(&["U0ANA"], now() - 600));
    world.until("Ana's huddle to be listed", || world.conversation(&general)?.occupants.filter(|inside| inside.total == 1));

    // Not an id Slack would send: nothing is kept of it. Ben joining after it shows it was read.
    world.fake.push(ALPHA, json!({"type": "sh_room_join", "user": "x".repeat(200), "channel": "C0GEN", "event_ts": "1760000850.000000"}));
    world.fake.push(ALPHA, json!({"type": "sh_room_join", "user": "U0BEN", "channel": "C0GEN", "event_ts": "1760000851.000000"}));
    let two = world.until("the huddle to list the two people it was told of", || {
        world.conversation(&general)?.occupants.filter(|inside| inside.total == 2)
    });
    assert_eq!(who(&two), ["Ana", "Ben Ito"]);
}

/// A conversation left or closed while its huddle runs: the huddle is not shown after it, so
/// nobody stays in a huddle of a conversation that is gone.
#[test]
fn a_huddle_is_forgotten_with_the_conversation_we_have_left() {
    let world = World::start();
    world.ready();
    // The shell has Ben on screen, so chatd keeps what he is doing for him.
    world.ask(Request::Watch(Watching { people: vec![alpha("U0BEN")], ..Watching::default() }));
    world.fake.push(ALPHA, huddle_started_in_general(&["U0ANA", "U0BEN"], now() - 600));
    world.until("Ben to be in the huddle", || doing(&world, "Ben", "U0BEN"));

    // We leave #general: its row goes, though the huddle runs on there.
    world.fake.push(ALPHA, json!({"type": "channel_left", "channel": "C0GEN"}));
    world.until("#general's row to be gone", || world.conversation(&alpha("C0GEN")).is_none().then_some(()));
    world.until("Ben to be in no huddle of a conversation that is gone", || doing(&world, "Ben", "U0BEN").is_none().then_some(()));
}

#[test]
fn a_message_with_no_replies_can_start_its_thread() {
    let world = World::start();
    world.ready();
    world.general();
    let thread = alpha("C0GEN:1760000300.000300");
    // Looking the conversation up does not invent the row. Sending does.
    assert!(matches!(
        world.ask(Request::Conversation { conversation: thread.clone() }),
        Response::Error { code: ErrorCode::NotFound, .. }
    ));
    let pending = world.send(&thread, "1760400000999999", "In the thread.");
    assert_eq!(pending.state, SendState::Pending);
    let row = world.conversation(&thread).expect("the thread row");
    assert_eq!((row.kind, row.title.as_str()), (ConversationKind::Thread, "Thread in #general"));
    assert_eq!((row.parent.as_deref(), row.root.as_deref()), (Some("C0GEN"), Some("1760000300.000300")));
    let posted = world.until("the first reply to reach Slack", || {
        world.fake.calls(ALPHA, "chat.postMessage").into_iter().find(|call| {
            call.params.get("thread_ts").map(String::as_str) == Some("1760000300.000300")
        })
    });
    assert_eq!(posted.params.get("channel").map(String::as_str), Some("C0GEN"));
}

#[test]
fn sending_typing_presence_and_people_go_through_slack() {
    let world = World::start();
    world.ready();
    let general = alpha("C0GEN");
    world.general();

    // The echo on the socket carries our own id, so it replaces the pending row without
    // waiting for the call to answer (the fake holds that answer back for five seconds).
    let client_id = "1760400000000001";
    let asked = Instant::now();
    let pending = world.send(&general, client_id, "slow hello <b> & co");
    assert_eq!((pending.state.clone(), pending.id.as_str(), pending.client_id.as_deref()), (SendState::Pending, client_id, Some(client_id)));
    let ours = |message: &Message| message.client_id.as_deref() == Some(client_id);
    let sent = world.within(Duration::from_secs(4), "the echo to replace the pending row", || {
        world.messages(&general).into_iter().find(|message| ours(message) && message.state == SendState::Sent)
    });
    assert!(asked.elapsed() < Duration::from_secs(5), "the echo, not the call's answer, did this");
    assert_eq!((sent.id.as_str(), sent.text.as_str(), sent.outgoing), ("1760001001.000001", "slow hello <b> & co", true));
    assert_eq!(world.messages(&general).into_iter().filter(ours).count(), 1);
    assert!(world.message(&general, client_id).is_none(), "nothing is left under the shell's own id");
    let posted = world.fake.calls(ALPHA, "chat.postMessage").pop().unwrap();
    assert_eq!(posted.params["text"], "slow hello &lt;b&gt; &amp; co", "Slack's three escapes");
    assert_eq!(client_id_in(&posted.params["client_msg_id"]), client_id);
    assert_eq!(posted.params.get("thread_ts"), None);
    // The call's own answer, when it comes, changes nothing.
    sleep(Duration::from_secs(5).saturating_sub(asked.elapsed()) + Duration::from_millis(600));
    assert_eq!(world.messages(&general).into_iter().filter(ours).count(), 1);

    // A refusal is told in words, and the message waits for the user.
    let failed = |client_id: &str, text: &str| {
        world.send(&general, client_id, text);
        world.until("the send to fail", || match world.message(&general, client_id)?.state {
            SendState::Failed { reason } => Some(reason),
            _ => None,
        })
    };
    assert_eq!(failed("1760400000000002", "not here"), "You are not in this channel.");
    assert_eq!(world.fake.calls(ALPHA, "chat.postMessage").len(), 2, "a refused send is not tried again");

    // Rate limited: the whole of `Retry-After` is waited out, the call is made once more, and
    // then the user is told. Two attempts in all, never a third.
    assert_eq!(failed("1760400000000003", "limit me"), "Slack is rate limiting you. Try again in 1 s.");
    let tries = |text: &str| -> Vec<Instant> {
        let posts = world.fake.calls(ALPHA, "chat.postMessage");
        posts.iter().filter(|call| call.params["text"] == text).map(|call| call.at).collect()
    };
    let limited = tries("limit me");
    assert_eq!(limited.len(), 2);
    assert!(limited[1] - limited[0] >= Duration::from_secs(1), "{:?}", limited[1] - limited[0]);
    // Limited once: the retry goes through, and not a moment before Slack said it may.
    world.send(&general, "1760400000000004", "limit once");
    world.until("the limited send to go through", || {
        let ours = |message: &Message| message.client_id.as_deref() == Some("1760400000000004") && message.state == SendState::Sent;
        world.messages(&general).into_iter().find(ours)
    });
    let once = tries("limit once");
    assert_eq!(once.len(), 2);
    assert!(once[1] - once[0] >= Duration::from_secs(2), "{:?}", once[1] - once[0]);
    sleep(Duration::from_millis(1500));
    assert_eq!((tries("limit me").len(), tries("limit once").len()), (2, 2));

    // Someone typing shows on the change stream with when the line goes away, and goes away.
    let Response::Status { seq, .. } = world.ask(Request::Status) else {
        panic!("no status");
    };
    world.fake.push(ALPHA, json!({"type": "user_typing", "channel": "C0GEN", "user": "U0ANA"}));
    let mut since = seq;
    let typist = world.until("Ana typing", || {
        let Response::Changes { seq, changes, .. } = world.ask(Request::Wait { since }) else {
            panic!("no changes");
        };
        since = seq;
        changes.into_iter().find_map(|change| match change {
            Change::Typing { conversation, mut typists } if conversation == general => typists.pop(),
            _ => None,
        })
    });
    assert_eq!((typist.id.as_str(), typist.name.as_str()), ("U0ANA", "Ana"));
    let left = typist.until - now();
    assert!((1..=6).contains(&left), "the line lasts as long as Slack's own: {left} s");
    let watching = |people: Vec<Key>| match world.ask(Request::Watch(Watching { space: None, conversation: Some(general.clone()), people, members: None, rows: Vec::new(), focused: false, active: false })) {
        Response::Watching { people, typists } => (people, typists),
        other => panic!("{other:?}"),
    };
    assert_eq!(watching(Vec::new()).1.len(), 1);
    world.until("the typing line to expire", || watching(Vec::new()).1.is_empty().then_some(()));
    assert!(now() >= typist.until);

    // My own typing reaches Slack at most once every eight seconds for a conversation, however
    // fast the draft changes, and each conversation is paced on its own.
    let typed = |channel: &str| world.fake.heard(ALPHA, "user_typing").iter().filter(|frame| frame["channel"] == channel).count();
    for _ in 0..3 {
        assert_eq!(world.ask(Request::Typing { conversation: general.clone(), activity: protocol::Compose::Typing }), Response::Ok);
    }
    let typing = world.until("typing to reach Slack", || world.fake.heard(ALPHA, "user_typing").pop());
    let first_typed = Instant::now();
    assert_eq!((typing["channel"].as_str(), typing.get("thread_ts")), (Some("C0GEN"), None));
    assert_eq!(world.ask(Request::Typing { conversation: alpha("D0ANA"), activity: protocol::Compose::Typing }), Response::Ok);
    world.until("typing in another conversation", || (typed("D0ANA") == 1).then_some(()));
    sleep(Duration::from_millis(4000));
    assert_eq!(world.ask(Request::Typing { conversation: general.clone(), activity: protocol::Compose::Typing }), Response::Ok);
    sleep(Duration::from_millis(500));
    assert_eq!((typed("C0GEN"), typed("D0ANA")), (1, 1), "three seconds on is still too soon");
    assert!(world.fake.heard(BETA, "user_typing").is_empty());

    // Presence is asked for exactly who is on screen, and shown when Slack says.
    let (people, _) = watching(vec![alpha("U0ANA")]);
    assert_eq!((people[0].name.as_str(), people[0].presence), ("Ana", Presence::Unknown));
    let subscribed = world.until("the presence subscription", || {
        world.fake.heard(ALPHA, "presence_sub").pop().filter(|frame| frame["ids"].as_array().is_some_and(|ids| ids.len() > 1))
    });
    assert_eq!(subscribed["ids"], json!(["U0ANA", "U0ME"]), "who is on screen, and me for the account's own dot");
    // The screen's people are queried. The account's own presence is asked for on its own
    // clock, so the query naming the screen may not be the last one in the book.
    assert!(
        world.fake.heard(ALPHA, "presence_query").iter().any(|query| query["ids"] == json!(["U0ANA"])),
        "no presence_query named the person on screen: {:?}",
        world.fake.heard(ALPHA, "presence_query")
    );
    world.fake.push(ALPHA, json!({"type": "presence_change", "users": ["U0ANA", "U0BEN"], "presence": "active"}));
    world.until("Ana to be online", || (watching(vec![alpha("U0ANA")]).0[0].presence == Presence::Online).then_some(()));

    // The directory is searched on Slack's side: someone never seen here is found by name.
    let search = || Request::People { network: Some(Network::Slack), relation: None, query: Some("zoe".to_owned()), offset: 0, limit: 25 };
    let Response::People { people, .. } = world.ask(search()) else {
        panic!("no people");
    };
    assert!(people.is_empty(), "nobody downloaded the directory");
    let found = world.until("Zoe in the directory", || match world.ask(search()) {
        Response::People { mut people, .. } => people.pop(),
        _ => None,
    });
    assert_eq!((found.name.as_str(), found.handle.as_str(), found.relation), ("Zoe Park", "zoe", Relation::None));
    assert_eq!(found.avatar.map(|avatar| avatar.id), Some("avatar:U0ZOE:c4c4c4".to_owned()));
    assert_eq!(world.fake.calls(ALPHA, "edge:users/search")[0].params["query"], "zoe");
    assert_eq!(found.link, "slack://user?team=T01ALPHA&id=U0ZOE");
    // The shell is told when the search is over, and the same search is not made twice.
    let over = |account: AccountKey| Change::Searched { account, query: "zoe".to_owned() };
    world.until("both workspaces to say the search is over, found or not", || {
        let Response::Changes { changes, .. } = world.ask(Request::Wait { since: seq }) else {
            panic!("no changes");
        };
        (changes.contains(&over(alpha("").account())) && changes.contains(&over(beta("").account()))).then_some(())
    });
    sleep(Duration::from_millis(700));
    assert_eq!(world.ask(search()), world.ask(search()));
    sleep(Duration::from_millis(700));
    assert_eq!(world.fake.calls(ALPHA, "edge:users/search").len(), 1);

    // Starting a direct conversation opens it on Slack and lists it.
    let Response::Conversation { conversation: direct } = world.ask(Request::StartDirect { person: alpha("U0BEN") }) else {
        panic!("no conversation");
    };
    assert_eq!((direct.key.id.as_str(), direct.kind, direct.title.as_str()), ("D0NEW", ConversationKind::Direct, "Ben Ito"));
    assert_eq!((direct.peer.as_deref(), direct.group.as_deref()), (Some("U0BEN"), Some("directs")));
    assert_eq!(world.fake.calls(ALPHA, "conversations.open")[0].params["users"], "U0BEN");
    assert!(world.fake.calls(ALPHA, "chat.postMessage").len() == 6, "opening says nothing to them");

    // The member list comes by window, each person looked up, never the directory.
    let Response::Members { sections, members, .. } = world.ask(Request::Members { conversation: general.clone(), offset: 1, limit: 2 }) else {
        panic!("no members");
    };
    assert_eq!((sections[0].name.as_str(), sections[0].count), ("Members", 4));
    let listed: Vec<(&str, Relation, Presence)> = members.iter().map(|member| (member.name.as_str(), member.relation, member.presence)).collect();
    assert_eq!(
        listed,
        [("Ana", Relation::Contact, Presence::Online), ("Ben Ito", Relation::Contact, Presence::Unknown)],
        "a member row says what is known of their presence at once"
    );
    // Slack pages the list by cursor. The walk is kept: a second window goes on from where the
    // first stopped, and one already walked asks nothing.
    let walked = || -> Vec<String> {
        let calls = world.fake.calls(ALPHA, "conversations.members");
        calls.iter().map(|call| call.params.get("cursor").cloned().unwrap_or_default()).collect()
    };
    assert_eq!(walked(), ["", "2"], "three rows are two of Slack's pages here");
    let window = |offset: u32, limit: u32| match world.ask(Request::Members { conversation: general.clone(), offset, limit }) {
        Response::Members { members, .. } => members.into_iter().map(|member| member.name).collect::<Vec<_>>(),
        other => panic!("{other:?}"),
    };
    assert_eq!(window(3, 2), ["Deploy Bot"]);
    assert_eq!(window(0, 2), ["Justin", "Ana"]);
    assert_eq!(walked(), ["", "2"], "never from the start again");
    assert_eq!(world.fake.calls(ALPHA, "conversations.info").iter().filter(|call| call.params.contains_key("include_num_members")).count(), 1);
    // Someone leaving is told, so the rows on screen can be read again.
    let Response::Status { seq, .. } = world.ask(Request::Status) else {
        panic!("no status");
    };
    world.fake.push(ALPHA, json!({"type": "member_left_channel", "user": "U0BOT", "channel": "C0GEN", "channel_type": "C", "team": "T01ALPHA"}));
    let mut since = seq;
    world.until("the member list to change", || {
        let Response::Changes { seq, changes, .. } = world.ask(Request::Wait { since }) else {
            panic!("no changes");
        };
        since = seq;
        changes.contains(&Change::Members { conversation: general.clone() }).then_some(())
    });
    assert_eq!(window(2, 5), ["Ben Ito"]);
    assert_eq!(walked(), ["", "2"]);

    // Eight seconds after the first signal the next one goes out.
    sleep(Duration::from_millis(8200).saturating_sub(first_typed.elapsed()));
    assert_eq!(world.ask(Request::Typing { conversation: general.clone(), activity: protocol::Compose::Typing }), Response::Ok);
    world.until("typing again once the eight seconds are over", || (typed("C0GEN") == 2).then_some(()));

    // A huddle opens in the official app.
    let Response::Link { url } = world.ask(Request::Handoff { conversation: general }) else {
        panic!("no link");
    };
    assert_eq!(url, "https://app.slack.com/huddle/T01ALPHA/C0GEN");
}

#[test]
fn a_session_slack_ends_expires_that_workspace_and_not_the_other() {
    let world = World::start();
    world.ready();
    let side = beta("C0SIDE");
    let cached = world.until("the second workspace's channel", || Some(world.messages(&side)).filter(|found| !found.is_empty()));
    // This workspace refuses the batched lookup, so its people are asked for one at a time.
    assert_eq!((cached[0].sender.name.as_str(), cached[0].text.as_str()), ("Pat Kim", "weekend build is up"));
    assert_eq!(world.fake.calls(BETA, "users.info")[0].params["user"], "U0PAT");

    // Slack ends the second workspace's session. The next thing asked of it finds out.
    world.fake.revoked.lock().unwrap().push(BETA.to_owned());
    let members = world.ask(Request::Members { conversation: side.clone(), offset: 0, limit: 10 });
    let Response::Error { code: ErrorCode::Refused, detail } = members else {
        panic!("{members:?}");
    };
    assert_eq!(detail, "Slack signed you out of this workspace. Sign in again.");
    let expired = world.until("the second workspace to expire", || {
        Some(world.account("T02BETA")).filter(|account| account.link == Link::Expired)
    });
    assert!(expired.detail.contains("invalid_auth"), "{}", expired.detail);

    // The first workspace is untouched and still sends.
    assert_eq!(world.account("T01ALPHA").link, Link::Connected);
    let client_id = "1760400000000009";
    world.send(&alpha("C0GEN"), client_id, "still here");
    world.until("the first workspace to send", || {
        let sent = |message: &Message| message.client_id.as_deref() == Some(client_id) && message.state == SendState::Sent;
        world.messages(&alpha("C0GEN")).into_iter().find(sent)
    });

    // What was read on the expired workspace is still readable; sending there is refused.
    assert_eq!(world.messages(&side).len(), 1);
    let refused = world.ask(Request::Send { conversation: side, client_id: "1760400000000010".to_owned(), text: "hello?".to_owned(), reply_to: None, with: Default::default() });
    assert!(matches!(refused, Response::Error { code: ErrorCode::Offline, .. }), "{refused:?}");
}

/// What a shell would see of a person's picture: the file, once it is on disk.
fn pictured(world: &World, file: Option<protocol::MediaFile>) -> protocol::MediaFile {
    let file = file.expect("the person has a picture");
    assert_eq!((file.kind, file.width), (MediaKind::Avatar, 72));
    world.fetched(&alpha(""), &file.id, Some(80))
}

#[test]
fn someone_who_uploaded_no_picture_shows_slacks_default_for_them_and_not_initials() {
    let mut world = World::start();
    world.ready();
    let general = alpha("C0GEN");
    let messages = world.general();

    // Ben never uploaded a picture, so his profile names gravatar with Slack's own default as
    // the fallback. That default is his picture: on his messages,
    let ben = messages.iter().find(|message| message.id == ROOT).unwrap().sender.clone();
    assert_eq!(ben.avatar.as_ref().map(|avatar| avatar.id.as_str()), Some("avatar:U0BEN:g2c8d4"));
    let on_disk = pictured(&world, ben.avatar);
    assert!(on_disk.path.is_some_and(|path| std::fs::metadata(path).is_ok_and(|file| file.len() > 0)));
    // at the size a 2x screen draws a row's picture, from Slack and from nobody else,
    let fetched = world.fake.file("/img/avatars/ava_0002-192.png").expect("the default, at twice list size");
    assert!(same_browser(&fetched.user_agent, agent()), "{:?}", fetched.user_agent);
    assert_eq!((fetched.token.as_str(), fetched.cookie.as_str()), ("", ""), "a public picture is not shown the session");
    assert!(world.fake.files().iter().all(|call| call.method.contains("/img/avatars/ava_0002-")), "{:?}", world.fake.files());

    // on the row of a direct conversation with him, in the sidebar and in the Inbox,
    let Response::Conversation { conversation: direct } = world.ask(Request::StartDirect { person: alpha("U0BEN") }) else {
        panic!("no conversation");
    };
    pictured(&world, direct.avatar);
    // A conversation with nothing said in it yet is not in the Inbox (polish rule I2); its row
    // carries the picture wherever it is read.
    let Response::Conversation { conversation: row } = world.ask(Request::Conversation { conversation: alpha("D0NEW") }) else {
        panic!("no row");
    };
    pictured(&world, row.avatar);

    // and as a person.
    let asked = Request::People { network: Some(Network::Slack), relation: Some(Relation::Contact), query: None, offset: 0, limit: 50 };
    let Response::People { people, .. } = world.ask(asked) else {
        panic!("no people");
    };
    let listed = people.into_iter().find(|person| person.key.id == "U0BEN").unwrap();
    assert_eq!(pictured(&world, listed.avatar).id, "avatar:U0BEN:g2c8d4");

    // After a restart nobody is asked who Ben is, and his picture is still his.
    let lookups = |world: &World| world.fake.calls(ALPHA, "users.info").len() + world.fake.calls(ALPHA, "edge:users/info").len();
    let before = lookups(&world);
    world.restart();
    world.ready();
    world.until("the socket", || world.fake.sockets.lock().unwrap().contains_key(ALPHA).then_some(()));
    world.fake.push(ALPHA, json!({
        "type": "message", "channel": "C0GEN", "user": "U0BEN", "text": "back again", "ts": "1760000900.000900",
        "event_ts": "1760000900.000900", "channel_type": "channel",
    }));
    let again = world.until("a message of his after the restart", || world.message(&general, "1760000900.000900"));
    assert!(again.sender.avatar.as_ref().is_some_and(|avatar| avatar.path.is_some()), "{:?}", again.sender.avatar);
    assert_eq!(lookups(&world), before);
}

#[test]
fn who_reacted_is_named_from_the_people_cache() {
    let world = World::start();
    world.ready();
    let general = alpha("C0GEN");
    world.general();
    let shipping = "1760000300.000300";

    // Slack advertises on-demand reactor lookup in its account capabilities.
    let acme = world.accounts().into_iter().find(|account| account.key.account == "T01ALPHA").unwrap();
    assert!(acme.can.reactors, "Slack accounts support Request::Reactors");

    let lookups = world.fake.calls(ALPHA, "users.info").len() + world.fake.calls(ALPHA, "edge:users/info").len();
    let Response::Reactors { reactors, message_id, emoji, more, .. } = world.ask(Request::Reactors {
        conversation: general.clone(),
        message_id: shipping.to_owned(),
        emoji: "🎉".to_owned(),
        burst: false,
        after: None,
        limit: 100,
    }) else {
        panic!("no reactors");
    };
    assert_eq!((message_id.as_str(), emoji.as_str(), more), (shipping, "🎉", false));
    let listed: Vec<(&str, &str)> = reactors.iter().map(|r| (r.key.id.as_str(), r.name.as_str())).collect();
    assert_eq!(listed, [("U0BEN", "Ben Ito"), ("U0ME", "Justin")]);
    assert_eq!(reactors[0].avatar.as_ref().map(|avatar| avatar.id.as_str()), Some("avatar:U0BEN:g2c8d4"));
    let asked = world.fake.calls(ALPHA, "reactions.get").pop().unwrap();
    assert_eq!(
        (asked.params["channel"].as_str(), asked.params["timestamp"].as_str(), asked.params["full"].as_str()),
        ("C0GEN", shipping, "true"),
    );
    let again = world.fake.calls(ALPHA, "users.info").len() + world.fake.calls(ALPHA, "edge:users/info").len();
    assert_eq!(again, lookups, "the names come from the people cache");

    // Paging with `limit` and `after` slices Slack's list cleanly.
    let Response::Reactors { reactors: page1, more: more1, .. } = world.ask(Request::Reactors {
        conversation: general.clone(),
        message_id: shipping.to_owned(),
        emoji: "🎉".to_owned(),
        burst: false,
        after: None,
        limit: 1,
    }) else {
        panic!("no reactors page 1");
    };
    assert_eq!(page1.iter().map(|r| r.key.id.as_str()).collect::<Vec<_>>(), ["U0BEN"]);
    assert!(more1);
    let Response::Reactors { reactors: page2, more: more2, .. } = world.ask(Request::Reactors {
        conversation: general.clone(),
        message_id: shipping.to_owned(),
        emoji: "🎉".to_owned(),
        burst: false,
        after: Some("U0BEN".to_owned()),
        limit: 1,
    }) else {
        panic!("no reactors page 2");
    };
    assert_eq!(page2.iter().map(|r| r.key.id.as_str()).collect::<Vec<_>>(), ["U0ME"]);
    assert!(!more2);

    // Custom emoji (by `:name:` and by registered file id) and skin-tone reactions resolve too,
    // and someone not in the people cache falls back to their id without looking them up.
    let Response::Reactors { reactors: custom, .. } = world.ask(Request::Reactors {
        conversation: general.clone(),
        message_id: shipping.to_owned(),
        emoji: "emoji:partyparrot:deadbeef".to_owned(),
        burst: false,
        after: None,
        limit: 100,
    }) else {
        panic!("no custom reactors");
    };
    let custom_listed: Vec<(&str, &str, bool)> = custom
        .iter()
        .map(|r| (r.key.id.as_str(), r.name.as_str(), r.avatar.is_some()))
        .collect();
    assert_eq!(custom_listed, [("U0BEN", "Ben Ito", true), ("U0UNCACHED", "U0UNCACHED", false)]);

    let Response::Reactors { reactors: toned, .. } = world.ask(Request::Reactors {
        conversation: alpha(&format!("C0GEN:{ROOT}")),
        message_id: shipping.to_owned(),
        emoji: "👍🏽".to_owned(),
        burst: false,
        after: None,
        limit: 100,
    }) else {
        panic!("no skin-tone reactors");
    };
    assert_eq!(toned.iter().map(|r| (r.key.id.as_str(), r.name.as_str())).collect::<Vec<_>>(), [("U0ANA", "Ana")]);
    assert_eq!(world.fake.calls(ALPHA, "reactions.get").pop().unwrap().params["channel"], "C0GEN");

    // A reaction nobody added answers no names, and still does not look anyone up.
    let Response::Reactors { reactors, more, .. } = world.ask(Request::Reactors {
        conversation: general,
        message_id: shipping.to_owned(),
        emoji: "👀".to_owned(),
        burst: false,
        after: None,
        limit: 100,
    }) else {
        panic!("no reactors");
    };
    assert!(reactors.is_empty() && !more);
    assert_eq!(world.fake.calls(ALPHA, "users.info").len() + world.fake.calls(ALPHA, "edge:users/info").len(), lookups);
}

#[test]
fn reacting_editing_and_deleting_ask_slack_and_show_what_slack_says() {
    let world = World::start();
    world.ready();
    let general = alpha("C0GEN");
    world.general();
    let shipping = "1760000300.000300";
    let reaction = |emoji: &str| world.message(&general, shipping).unwrap().reactions.into_iter().find(|have| have.emoji == emoji);
    let react = |emoji: &str, on: bool| world.ask(Request::React { conversation: general.clone(), message_id: shipping.to_owned(), emoji: emoji.to_owned(), on , burst: false });

    // A reaction is asked of Slack by name, shows at once, and Slack's own word of it on the
    // socket is the same reaction, not a second one.
    assert_eq!(react("👀", true), Response::Ok);
    let added = world.fake.calls(ALPHA, "reactions.add").pop().unwrap();
    let said = |call: &Call, name: &str| call.params.get(name).cloned().unwrap_or_default();
    assert_eq!((said(&added, "channel"), said(&added, "timestamp"), said(&added, "name")), ("C0GEN".to_owned(), shipping.to_owned(), "eyes".to_owned()));
    assert_eq!(reaction("👀").map(|have| (have.count, have.mine)), Some((1, true)));
    sleep(Duration::from_millis(900));
    assert_eq!(reaction("👀").map(|have| (have.count, have.mine)), Some((1, true)), "the echo counted once");
    // Mine on top of someone else's, a custom one by its name, and with a skin tone.
    assert_eq!(react(":partyparrot:", true), Response::Ok);
    assert_eq!(world.fake.calls(ALPHA, "reactions.add").pop().unwrap().params["name"], "partyparrot");
    world.until("my parrot beside Ben's", || reaction(":partyparrot:").filter(|have| have.count == 2 && have.mine));
    assert_eq!(react("👍🏽", true), Response::Ok);
    assert_eq!(world.fake.calls(ALPHA, "reactions.add").pop().unwrap().params["name"], "+1::skin-tone-4");
    // Taking one back.
    assert_eq!(react("👀", false), Response::Ok);
    let removed = world.fake.calls(ALPHA, "reactions.remove").pop().unwrap();
    assert_eq!((said(&removed, "timestamp"), said(&removed, "name")), (shipping.to_owned(), "eyes".to_owned()));
    sleep(Duration::from_millis(900));
    assert_eq!(reaction("👀"), None);
    // Slack refuses: the answer says why, and what was shown is taken back.
    let refused = react("🚫", true);
    assert_eq!(refused, Response::Error { code: ErrorCode::Refused, detail: "You have added as many reactions to this message as Slack allows.".to_owned() });
    assert_eq!(reaction("🚫"), None);
    assert_eq!(world.fake.calls(ALPHA, "reactions.add").len(), 4, "a refused reaction is not tried again");

    // What Slack takes: the emoji chatd can name, in any tone, the workspace's own, 23 of mine
    // and 50 different a message. One it cannot name is refused here and never asked of Slack.
    let Response::Reactions { rules, .. } = world.ask(Request::Reactions { conversation: general.clone() }) else {
        panic!("no rules");
    };
    assert_eq!((rules.set, rules.custom, rules.mine, rules.distinct, rules.tones), (ReactionSet::Only, EmojiScope::All, 23, 50, true));
    assert!(rules.only.contains(&"👀".to_owned()));
    assert!(rules.only.len() > 1_500, "{}", rules.only.len());
    assert!(rules.only.iter().any(|emoji| emoji == "🏴󠁧󠁢󠁷󠁬󠁳󠁿"));
    let unnamed = react("\u{E000}", true);
    assert_eq!(unnamed, Response::Error { code: ErrorCode::Refused, detail: "That reaction isn't allowed here.".to_owned() });
    assert_eq!(world.fake.calls(ALPHA, "reactions.add").len(), 4, "never asked of Slack");
    assert_eq!(reaction("\u{E000}"), None);

    // An edit changes nothing until Slack accepts it, and is there when the answer is.
    let mine = "1760000100.000100";
    let edit = Request::Edit {
        conversation: general.clone(),
        message_id: mine.to_owned(),
        text: "good morning <team> & all".to_owned(),
        spans: Vec::new(),
        suppress_embeds: false,
        keep_attachments: None,
    };
    assert_eq!(world.ask(edit), Response::Ok);
    let edited = world.message(&general, mine).unwrap();
    assert_eq!((edited.text.as_str(), edited.edited, edited.outgoing), ("good morning <team> & all", true, true));
    let updated = world.fake.calls(ALPHA, "chat.update").pop().unwrap();
    assert_eq!((said(&updated, "channel"), said(&updated, "ts")), ("C0GEN".to_owned(), mine.to_owned()));
    assert_eq!(updated.params["text"], "good morning &lt;team&gt; &amp; all");
    // Only my own: chatd refuses the rest before Slack hears of it.
    let theirs = Request::Edit { conversation: general.clone(), message_id: ROOT.to_owned(), text: "mine now".to_owned(), spans: Vec::new(), suppress_embeds: false, keep_attachments: None };
    assert!(matches!(world.ask(theirs), Response::Error { code: ErrorCode::Refused, .. }), "someone else's message is not mine to edit");
    assert_eq!(world.fake.calls(ALPHA, "chat.update").len(), 1);

    // A delete, likewise.
    assert_eq!(world.ask(Request::Delete { conversation: general.clone(), message_id: mine.to_owned(), scope: protocol::DeleteScope::Everyone }), Response::Ok);
    assert!(world.message(&general, mine).is_none());
    let deleted = world.fake.calls(ALPHA, "chat.delete").pop().unwrap();
    assert_eq!((said(&deleted, "channel"), said(&deleted, "ts")), ("C0GEN".to_owned(), mine.to_owned()));
    // Slack's own events for both change nothing more.
    sleep(Duration::from_millis(900));
    assert_eq!(world.messages(&general).len(), 6);

    // Slack says no to an edit: nothing changed, and the answer is its reason.
    world.fake.refusing.lock().unwrap().insert("chat.delete".to_owned(), "cant_delete_message".to_owned());
    let refused = world.ask(Request::Delete { conversation: general.clone(), message_id: shipping.to_owned(), scope: protocol::DeleteScope::Everyone });
    assert_eq!(refused, Response::Error { code: ErrorCode::Refused, detail: "Slack does not let you delete this message.".to_owned() });
    assert!(world.message(&general, shipping).is_some());

    // A message deleted while a thread hangs off it stays as a tombstone, as Slack keeps it.
    world.fake.push(ALPHA, json!({
        "type": "message", "subtype": "message_changed", "hidden": true, "channel": "C0GEN",
        "ts": "1760002100.000000", "event_ts": "1760002100.000000",
        "message": {"type": "message", "subtype": "tombstone", "user": "USLACKBOT", "text": "This message was deleted.", "ts": ROOT,
                    "thread_ts": ROOT, "reply_count": 2, "reply_users_count": 2, "latest_reply": "1760000260.000260", "reply_users": ["U0ANA", "U0ME"]},
    }));
    let tombstone = world.until("the tombstone", || world.message(&general, ROOT).filter(|message| message.deleted));
    assert_eq!((tombstone.text.as_str(), tombstone.thread.map(|summary| summary.replies)), ("", Some(2)));
}

#[test]
fn presence_a_profile_and_signing_out() {
    let world = World::start();
    world.ready();
    let account = AccountKey { network: Network::Slack, account: "T01ALPHA".to_owned() };

    // Away with a status: both reach Slack, and the account shows what Slack now shows others.
    let away = Request::SetPresence { account: account.clone(), presence: Presence::Idle, status: Some("Lunch".to_owned()), status_emoji: None, clear_at: None };
    assert_eq!(world.ask(away), Response::Ok);
    assert_eq!(world.fake.calls(ALPHA, "users.setPresence").pop().unwrap().params["presence"], "away");
    let set = world.fake.calls(ALPHA, "users.profile.set").pop().unwrap();
    let profile: Value = serde_json::from_str(&set.params["profile"]).unwrap();
    assert_eq!((profile["status_text"].as_str(), profile["status_emoji"].as_str()), (Some("Lunch"), Some("")));
    let shown = world.account("T01ALPHA");
    assert_eq!((shown.presence, shown.status.as_str()), (Presence::Idle, "💬 Lunch"));
    // Back, with the status left alone: one call, and the text stays.
    let back = Request::SetPresence { account: account.clone(), presence: Presence::Online, status: None, status_emoji: None, clear_at: None };
    assert_eq!(world.ask(back), Response::Ok);
    assert_eq!(world.fake.calls(ALPHA, "users.setPresence").pop().unwrap().params["presence"], "auto");
    assert_eq!(world.fake.calls(ALPHA, "users.profile.set").len(), 1);
    let shown = world.account("T01ALPHA");
    assert_eq!((shown.presence, shown.status.as_str()), (Presence::Online, "💬 Lunch"));
    // Clearing the status.
    let clear = Request::SetPresence { account: account.clone(), presence: Presence::Online, status: Some(String::new()), status_emoji: None, clear_at: None };
    assert_eq!(world.ask(clear), Response::Ok);
    assert_eq!(world.account("T01ALPHA").status, "");
    // Do Not Disturb is not built: it is refused in words and nothing is shown as set.
    let quiet = world.ask(Request::SetPresence { account: account.clone(), presence: Presence::Dnd, status: None, status_emoji: None, clear_at: None });
    assert!(matches!(&quiet, Response::Error { code: ErrorCode::Refused, detail } if detail.contains("Do Not Disturb")), "{quiet:?}");
    assert_eq!(world.account("T01ALPHA").presence, Presence::Online);
    assert_eq!(world.fake.calls(ALPHA, "users.setPresence").len(), 3);
    // Set away from another device: Slack says so on the socket.
    world.fake.push(ALPHA, json!({"type": "manual_presence_change", "presence": "away"}));
    world.until("my own presence from elsewhere", || (world.account("T01ALPHA").presence == Presence::Idle).then_some(()));

    // A profile card is users.info plus one labelled profile, and only because it was opened.
    let before = world.fake.calls(ALPHA, "users.info").len();
    world.until("Ana to be known", || world.conversation(&alpha("D0ANA")));
    let Response::Profile { profile } = world.ask(Request::Profile { person: alpha("U0ANA"), space: None }) else {
        panic!("no profile");
    };
    // The title is a title, not a bio (06, story 3). The display name stays the row; the full
    // name is the card's other line.
    assert_eq!((profile.title.as_str(), profile.bio.as_str()), ("Design lead", ""));
    assert_eq!((profile.time_zone.as_str(), profile.utc_offset), ("Europe/Lisbon", Some(3600)));
    assert_eq!((profile.person.name.as_str(), profile.person.link.as_str()), ("Ana", "slack://user?team=T01ALPHA&id=U0ANA"));
    assert!(profile.fields.iter().any(|(label, value)| label == "Full name" && value == "Ana Lima"));
    assert_eq!(world.fake.calls(ALPHA, "users.info").len(), before + 1);
    let labelled = world.fake.calls(ALPHA, "users.profile.get");
    assert_eq!(labelled.len(), 1);
    assert_eq!((labelled[0].params.get("user").map(String::as_str), labelled[0].params.get("include_labels").map(String::as_str)), (Some("U0ANA"), Some("true")));
    // Opened again from the Space (an answer chatd itself has not kept), Slack is still not
    // asked again: one `users.info` and one labelled profile per person per hour.
    let Response::Profile { profile } = world.ask(Request::Profile { person: alpha("U0ANA"), space: Some(alpha("T01ALPHA")) }) else {
        panic!("no profile");
    };
    assert_eq!(profile.title.as_str(), "Design lead");
    assert_eq!(world.fake.calls(ALPHA, "users.info").len(), before + 1);
    assert_eq!(world.fake.calls(ALPHA, "users.profile.get").len(), 1);

    // Signing out of one workspace has nothing to end on Slack, so it answers at once, and the
    // browser's session, which the other workspace shares, is left alone.
    let asked = Instant::now();
    let Response::Status { accounts, .. } = world.ask(Request::SignOut { account: beta("").account(), erase: false }) else {
        panic!("no status");
    };
    assert!(asked.elapsed() < Duration::from_secs(2), "{:?}", asked.elapsed());
    assert!(accounts.iter().all(|account| account.key.account != "T02BETA" || account.link == Link::SignedOut));
    assert!(world.fake.calls(BETA, "auth.signout").is_empty() && world.fake.calls(ALPHA, "auth.signout").is_empty());
    assert_eq!(world.account("T01ALPHA").link, Link::Connected);
}

#[test]
fn reading_forward_from_or_around_an_old_message_asks_slack_only_for_what_is_missing() {
    let world = World::start();
    world.ready();
    let general = alpha("C0GEN");
    world.general();
    // Of this channel: the conversations that need me are being warmed meanwhile.
    let history = || -> Vec<Call> {
        let calls = world.fake.calls(ALPHA, "conversations.history");
        calls.into_iter().filter(|call| call.params["channel"] == "C0GEN").collect()
    };
    let page = |page: Page| match world.ask(Request::Messages { conversation: general.clone(), page, limit: 50 }) {
        Response::Messages { messages, .. } => messages.into_iter().map(|message| message.id).collect::<Vec<_>>(),
        other => panic!("{other:?}"),
    };
    let settled = || {
        sleep(Duration::from_millis(600));
        history().len()
    };
    let fetched = settled();

    // Forward from a message inside the page that was just fetched: the cache holds it whole.
    page(Page::After { id: ROOT.to_owned() });
    assert_eq!(settled(), fetched);

    // A message the user jumped to, far back: it and what is before it, then what is after.
    let linked = "1759000500.000500";
    assert!(page(Page::Around { id: linked.to_owned() }).iter().all(|id| id != linked));
    world.until("the linked message", || page(Page::Around { id: linked.to_owned() }).iter().any(|id| id == linked).then_some(()));
    world.until("both halves to be asked for", || (history().len() == fetched + 2).then_some(()));
    let asked: Vec<Call> = history().split_off(fetched);
    let said = |call: &Call, name: &str| call.params.get(name).cloned().unwrap_or_default();
    assert_eq!(asked.len(), 2, "{asked:?}");
    assert_eq!((said(&asked[0], "latest"), said(&asked[0], "inclusive"), said(&asked[0], "oldest")), (linked.to_owned(), "true".to_owned(), String::new()));
    assert_eq!((said(&asked[1], "oldest"), said(&asked[1], "latest")), (linked.to_owned(), String::new()));
    let around = world.until("what came after it", || {
        Some(page(Page::Around { id: linked.to_owned() })).filter(|around| around.iter().any(|id| id == "1759990100.000100"))
    });
    assert!(around.starts_with(&["1759000400.000400".to_owned(), linked.to_owned(), "1759990100.000100".to_owned()]), "{around:?}");
    // Reading on from there stays inside what was fetched, until its end is reached.
    page(Page::After { id: linked.to_owned() });
    page(Page::Around { id: "1759990100.000100".to_owned() });
    assert_eq!(settled(), fetched + 2);
    page(Page::After { id: "1759990200.000200".to_owned() });
    let next = world.until("the page after the end of what is cached", || history().into_iter().nth(fetched + 2));
    assert_eq!(said(&next, "oldest"), "1759990200.000200");
}

#[test]
fn connecting_asks_little_spaces_what_it_warms_and_a_reconnect_asks_less() {
    let mut world = World::start_with(|fake| fake.busy.store(true, Ordering::Relaxed));
    world.ready();
    let history = |world: &World| world.fake.calls(ALPHA, "conversations.history");
    world.within(Duration::from_secs(40), "the conversations that need me to be warmed", || (history(&world).len() >= 5).then_some(()));
    // Long enough for a sixth to have come, had there been one.
    sleep(Duration::from_secs(7));

    // Nine conversations need me. The five newest are warmed, once each, and no more.
    let warmed = history(&world);
    let channels: Vec<&str> = warmed.iter().map(|call| call.params["channel"].as_str()).collect();
    assert_eq!(channels, ["D1G", "D1F", "D1E", "D1D", "D1C"], "the newest first");
    // Never faster than half of what Slack allows the method (50 a minute: one in 2.4 s), and
    // not in step with one another.
    let gaps: Vec<Duration> = warmed.windows(2).map(|pair| pair[1].at - pair[0].at).collect();
    assert!(gaps.iter().all(|gap| *gap >= Duration::from_millis(2400)), "{gaps:?}");
    let (shortest, longest) = (gaps.iter().min().unwrap(), gaps.iter().max().unwrap());
    assert!(*longest - *shortest > Duration::from_millis(5), "the gaps are jittered: {gaps:?}");

    // Everything a first connection to a workspace asked, by method: one call each to learn who
    // I am, the icon, the unread state, the mutes and (the cache being empty) the sidebar and
    // the people in it; then the five warmed. No boot payload, no directory, no `rtm.connect`.
    let first = world.fake.calls(ALPHA, "auth.test")[0].at;
    let all = world.fake.calls.lock().unwrap().clone();
    assert!(all.iter().filter(|call| call.token == ALPHA).all(|call| call.at - first < Duration::from_secs(40)));
    let expected = |history: usize, connections: usize, sidebars: usize| -> Vec<(String, usize)> {
        let mut expected = vec![
            ("auth.test", connections),
            ("client.counts", connections),
            ("conversations.history", history),
            ("dnd.info", connections),
            ("drafts.list", connections),
            ("edge:users/info", 1),
            ("team.info", 1),
            ("usergroups.list", connections),
            ("users.channelSections.list", sidebars),
            ("users.conversations", sidebars),
            ("users.prefs.get", connections),
        ];
        if connections > 1 {
            expected.push(("dnd.teamInfo", connections - 1));
        }
        expected.sort();
        expected.into_iter().map(|(method, count)| (method.to_owned(), count)).collect()
    };
    assert_eq!(world.fake.counted(ALPHA), expected(5, 1, 1));
    // Any two calls are at least a fifth of a second apart, whatever they are. A loaded
    // machine can hold one send back and let the next overtake it, so one close pair is
    // allowed; a missing pacer bunches them all.
    let mut times: Vec<Instant> = all.iter().filter(|call| call.token == ALPHA).map(|call| call.at).collect();
    times.sort();
    let close = times.windows(2).filter(|pair| pair[1] - pair[0] < Duration::from_millis(150)).count();
    assert!(
        close <= 1,
        "the calls bunch up: {:?}",
        times.windows(2).map(|pair| pair[1] - pair[0]).collect::<Vec<_>>()
    );

    // The socket drops. The new connection reads the unread state again and nothing else: no
    // sidebar, no warming, and the socket's address is not asked for.
    world.fake.push(ALPHA, json!({"type": "goodbye"}));
    world.until("the socket to be opened again", || {
        (world.fake.shakes.lock().unwrap().iter().filter(|shake| shake.token == ALPHA).count() == 2).then_some(())
    });
    world.until("the unread state to be read again", || (world.fake.calls(ALPHA, "users.prefs.get").len() == 2).then_some(()));
    sleep(Duration::from_secs(6));
    assert_eq!(world.fake.counted(ALPHA), expected(5, 2, 1));

    // The sidebar was read minutes ago at most, so opening the Space reads nothing either.
    world.tree(&alpha("T01ALPHA")).unwrap();
    sleep(Duration::from_secs(2));
    assert_eq!(world.fake.counted(ALPHA), expected(5, 2, 1));

    // chatd is run again, on its cache: connecting reads the unread state and not the sidebar,
    // and opening the Space reads nothing more. Every DM ever is paged only on a first load.
    world.restart();
    world.ready();
    world.until("the unread state after the restart", || (world.fake.calls(ALPHA, "users.prefs.get").len() == 3).then_some(()));
    sleep(Duration::from_secs(2));
    world.tree(&alpha("T01ALPHA")).unwrap();
    world.tree(&alpha("T01ALPHA")).unwrap();
    sleep(Duration::from_secs(2));
    assert_eq!(world.fake.calls(ALPHA, "users.conversations").len(), 1);
    assert_eq!(world.fake.calls(ALPHA, "client.counts").len(), 3, "one per connection, none for opening");
    // A new run warms again, the same few and no more.
    world.within(Duration::from_secs(40), "the second run's warming", || (history(&world).len() >= 10).then_some(()));
    sleep(Duration::from_secs(7));
    assert_eq!(history(&world).len(), 10);
}

#[test]
fn what_slack_will_not_describe_is_asked_about_once_and_a_workspace_only_stores_its_own() {
    let world = World::start();
    world.ready();
    world.general();
    let said = |token: &str, channel: &str, user: &str, text: &str, ts: &str, team: &str| {
        world.fake.push(token, json!({
            "type": "message", "channel": channel, "user": user, "team": team, "text": text, "ts": ts,
            "event_ts": ts, "channel_type": "channel",
        }));
    };

    // Both workspaces have a channel with the same id. What arrives on a workspace's socket is
    // that workspace's, whatever the event says of itself.
    world.until("the second workspace's channel", || world.conversation(&beta("C0SIDE")));
    said(ALPHA, "C0SIDE", "U0ANA", "said on the first", "1760003000.000100", "T02BETA");
    said(BETA, "C0SIDE", "U0PAT", "said on the second", "1760003001.000100", "T01ALPHA");
    world.until("both to arrive", || world.message(&alpha("C0SIDE"), "1760003000.000100").and(world.message(&beta("C0SIDE"), "1760003001.000100")));
    let texts = |conversation: &Key| world.messages(conversation).into_iter().map(|message| message.text).collect::<Vec<_>>();
    assert_eq!(texts(&alpha("C0SIDE")), ["said on the first"]);
    assert!(texts(&beta("C0SIDE")).iter().all(|text| text != "said on the first") && texts(&beta("C0SIDE")).contains(&"said on the second".to_owned()));
    assert_eq!(world.conversation(&alpha("C0SIDE")).unwrap().title, "#sidecar");
    assert_eq!(world.conversation(&beta("C0SIDE")).unwrap().title, "#main");
    // A channel only the second workspace has, heard on the first one's socket, is nobody's
    // there: not stored, and the second workspace's is untouched.
    for at in 0..3 {
        said(ALPHA, "C0ONLYB", "U0ANA", "not mine", &format!("176000310{at}.000100"), "T02BETA");
    }
    // Someone Slack will not name: their messages still arrive, under their id.
    for at in 0..3 {
        said(ALPHA, "C0GEN", "U0GHOST", &format!("boo {at}"), &format!("176000320{at}.000100"), "T01ALPHA");
    }
    let last = world.until("the last of the stranger's messages", || world.message(&alpha("C0GEN"), "1760003202.000100"));
    assert_eq!((last.sender.id.as_str(), last.sender.name.as_str()), ("U0GHOST", "U0GHOST"));
    assert!(world.conversation(&alpha("C0ONLYB")).is_none() && world.messages(&alpha("C0ONLYB")).is_empty());
    assert!(world.conversation(&beta("C0ONLYB")).is_none());
    // One lookup each, not one per message.
    let asked = |method: &str, name: &str, value: &str| {
        world.fake.calls(ALPHA, method).iter().filter(|call| call.params.get(name).is_some_and(|asked| asked == value)).count()
    };
    assert_eq!(asked("conversations.info", "channel", "C0ONLYB"), 1);
    assert_eq!(asked("users.info", "user", "U0GHOST"), 1);
    assert_eq!(world.fake.calls(BETA, "conversations.info").iter().filter(|call| call.params["channel"] == "C0ONLYB").count(), 0);
}

#[test]
fn a_reissued_cookie_is_used_and_saved_and_a_demand_only_slacks_app_can_meet_stops_everything() {
    let world = World::start();
    world.ready();
    let general = alpha("C0GEN");
    world.general();

    // Slack reissues the session cookie on some answer. Every request after it carries the new
    // one, and it is what the stored session now holds, with everything else as it was.
    let fresh = "xoxd-reissued%2Bcookie%3D";
    *world.fake.reissue.lock().unwrap() = Some(fresh.to_owned());
    let read = |id: &str| world.ask(Request::MarkRead { conversation: general.clone(), message_id: id.to_owned() });
    assert_eq!(read("1760000200.000200"), Response::Ok);
    world.until("the answer that reissues it", || world.fake.calls(ALPHA, "conversations.mark").pop());
    assert_eq!(read("1760000300.000300"), Response::Ok);
    let next = world.until("the next request", || world.fake.calls(ALPHA, "conversations.mark").into_iter().nth(1));
    assert_eq!(next.cookie, format!("d={fresh}"));
    let saved = world.until("the session to be saved", || std::fs::read_to_string(world.dir.join("session.slack")).ok());
    let saved: Value = serde_json::from_str(&saved).unwrap();
    assert_eq!(saved["cookie"], fresh);
    assert_eq!((saved["user_agent"].as_str(), saved["teams"].as_array().map(Vec::len)), (Some(agent()), Some(2)));
    assert_eq!((saved["teams"][0]["token"].as_str(), saved["teams"][1]["token"].as_str()), (Some(ALPHA), Some(BETA)));

    // Slack wants a second factor set up. The account says so, and nothing more is asked of
    // Slack for this workspace until the user continues that sign-in.
    world.fake.refusing.lock().unwrap().insert("conversations.replies".to_owned(), "two_factor_setup_required".to_owned());
    world.messages(&alpha("C0GEN:1760000200.000200"));
    let required = world.until("the account to say what Slack wants", || Some(world.account("T01ALPHA").required).filter(|required| !required.is_empty()));
    assert_eq!(required, "Slack wants two-factor authentication set up. Continue in tinyclient for this workspace.");
    world.fake.refusing.lock().unwrap().clear();
    let asked = world.fake.calls.lock().unwrap().iter().filter(|call| call.token == ALPHA).count();
    let members = world.ask(Request::Members { conversation: general.clone(), offset: 0, limit: 10 });
    assert_eq!(members, Response::Error { code: ErrorCode::Refused, detail: required });
    world.messages(&alpha("D0ANA"));
    sleep(Duration::from_millis(1500));
    assert_eq!(world.fake.calls.lock().unwrap().iter().filter(|call| call.token == ALPHA).count(), asked);
    assert_eq!(world.account("T02BETA").required, "", "the other workspace is not held up");
}

#[test]
fn rows_on_screen_get_their_newest_message_paced_and_people_carry_what_slack_says_of_them() {
    let world = World::start();
    world.ready();
    world.until("the sidebar", || world.tree(&alpha("T01ALPHA")).filter(|(_, rows)| rows.len() >= 7));
    let limited = |world: &World| -> Vec<Call> {
        let calls = world.fake.calls(ALPHA, "conversations.history");
        calls.into_iter().filter(|call| call.params.get("limit").map(String::as_str) == Some("1")).collect()
    };
    // Four rows with no preview are on screen. The first is asked for at once.
    let rows: Vec<Key> = ["C0RND", "C0SIDE", "G0GRP", "D0BOT"].iter().map(|id| alpha(id)).collect();
    assert!(rows.iter().all(|row| world.conversation(row).unwrap().preview.is_empty()));
    world.ask(Request::Watch(Watching { rows: rows.clone(), ..Watching::default() }));
    world.until("the first preview", || (!limited(&world).is_empty()).then_some(()));
    // The screen moves on before the rest come up: only what is still there is asked for.
    world.ask(Request::Watch(Watching { rows: rows[..2].to_vec(), ..Watching::default() }));
    world.until("the second preview", || (limited(&world).len() == 2).then_some(()));
    sleep(Duration::from_secs(3));
    let asked = limited(&world);
    let channels: Vec<&str> = asked.iter().map(|call| call.params["channel"].as_str()).collect();
    assert_eq!(channels, ["C0RND", "C0SIDE"], "rows that left the screen are not asked for");
    assert!(asked[1].at - asked[0].at >= Duration::from_secs(1), "at most one a second: {:?}", asked[1].at - asked[0].at);
    // The store answers with the preview.
    world.until("the row's preview", || world.conversation(&alpha("C0RND")).filter(|row| row.preview.contains("lunch at noon")));
    // Asked again (the shell repaints), nothing more is fetched.
    world.ask(Request::Watch(Watching { rows: rows[..2].to_vec(), ..Watching::default() }));
    sleep(Duration::from_millis(1500));
    assert_eq!(limited(&world).len(), 2);

    // What Slack's user objects say, kept at no extra request: title, local offset, status
    // emoji and a huddle; a guest is tagged; an app's DM is an app's.
    let people = |query: &str| match world.ask(Request::People { network: Some(Network::Slack), relation: None, query: Some(query.into()), offset: 0, limit: 10 }) {
        Response::People { people, .. } => people,
        other => panic!("{other:?}"),
    };
    let ana = people("Ana").into_iter().find(|person| person.key == alpha("U0ANA")).expect("Ana");
    assert_eq!((ana.title.as_str(), ana.utc_offset, ana.emoji.as_str()), ("Design lead", Some(3600), "🎧"));
    assert_eq!(ana.activity.as_deref().map(|activity| activity.kind), Some(protocol::ActivityKind::Huddle));
    let ben = people("Ben").into_iter().find(|person| person.key == alpha("U0BEN")).expect("Ben, who wrote in #random");
    assert_eq!(ben.mark, Some(protocol::Mark::Guest));
    assert!(world.conversation(&alpha("D0BOT")).unwrap().bot && !world.conversation(&alpha("D0ANA")).unwrap().bot);

    // What the account may send, said at connect.
    let can = world.account("T01ALPHA").can;
    assert_eq!((can.max_file_bytes, can.max_files, can.custom_emoji), (1 << 30, 10, protocol::EmojiScope::All));
    assert!(can.schedule && can.suppress_embeds && can.gifs && !can.stickers && !can.silent);
    assert!(can.search, "Enter asks Slack itself for a workspace or channel");
}

#[test]
fn info_mute_pins_files_emoji_threads_and_a_scheduled_send_ask_slack_once_each() {
    let world = World::start();
    world.ready();
    let general = alpha("C0GEN");
    let info = match world.ask(Request::ConversationInfo { conversation: general.clone() }) {
        Response::ConversationInfo { info } => info,
        other => panic!("{other:?}"),
    };
    assert_eq!(info.members, Some(4));
    assert_eq!(world.fake.calls(ALPHA, "conversations.info").last().unwrap().params["include_num_members"], "true");
    // A DM's is two people, and asks nothing.
    let before = world.fake.calls(ALPHA, "conversations.info").len();
    match world.ask(Request::ConversationInfo { conversation: alpha("D0ANA") }) {
        Response::ConversationInfo { info } => assert_eq!(info.members, Some(2)),
        other => panic!("{other:?}"),
    }
    assert_eq!(world.fake.calls(ALPHA, "conversations.info").len(), before);

    // Mute and unmute: the web client's notification call, and the row follows.
    assert_eq!(world.ask(Request::SetMute { conversation: general.clone(), notify: protocol::Notify::Nothing, until: None }), Response::Ok);
    let set = world.fake.calls(ALPHA, "users.prefs.setNotifications");
    assert_eq!((set[0].params["name"].as_str(), set[0].params["value"].as_str(), set[0].params["channel_id"].as_str()), ("muted", "true", "C0GEN"));
    assert!(world.conversation(&general).unwrap().muted);
    assert_eq!(world.ask(Request::SetMute { conversation: general.clone(), notify: protocol::Notify::Mentions, until: None }), Response::Ok);
    let set = world.fake.calls(ALPHA, "users.prefs.setNotifications");
    assert!(set[1].params["prefs"].contains("mentions_dms") && set[1].params["channel_ids"] == "C0GEN");
    assert!(!world.conversation(&general).unwrap().muted);

    // Pins: includes both pinned messages and pinned files, newest first.
    let pinned = match world.ask(Request::Pinned { conversation: general.clone() }) {
        Response::Pinned { messages, .. } => messages,
        other => panic!("{other:?}"),
    };
    assert_eq!(pinned.len(), 2);
    assert!(pinned.iter().any(|m| m.text == "Release checklist lives in the wiki"));
    assert!(pinned.iter().any(|m| m.text == "logo.png"));

    // Files shared here, from Slack's list, because the user asked; links have no such list.
    let shared = |kind, search| world.ask(Request::Shared { conversation: general.clone(), kind, before: None, limit: 25, search });
    match shared(protocol::SharedKind::Media, true) {
        Response::Shared { items, complete, total, .. } => {
            assert!(complete && total == Some(12));
            assert_eq!((items[0].message_id.as_str(), items[0].attachment.as_ref().unwrap().name.as_str()), ("1760000201.000201", "map.png"));
        }
        other => panic!("{other:?}"),
    }
    let listed = world.fake.calls(ALPHA, "files.list");
    assert_eq!((listed[0].params["channel"].as_str(), listed[0].params["types"].as_str()), ("C0GEN", "images"));
    // Links tab is fed from channel bookmarks (bookmarks.list), not files.list.
    match shared(protocol::SharedKind::Links, true) {
        Response::Shared { items, .. } => assert!(!items.is_empty()),
        other => panic!("{other:?}"),
    }
    assert_eq!(world.fake.calls(ALPHA, "files.list").len(), 1);

    // The workspace's emoji, from the list kept a day: asked once, then read from the store.
    let emoji = |query: &str| match world.ask(Request::Catalog { refresh: false, account: alpha("x").account(), kind: protocol::CatalogKind::Emoji, space: None, query: query.into(), cursor: None }) {
        Response::Catalog { items, .. } => items.into_iter().map(|item| item.name).collect::<Vec<_>>(),
        other => panic!("{other:?}"),
    };
    let listed_before = world.fake.calls(ALPHA, "emoji.list").len();
    assert_eq!(emoji("parrot"), [":parrot:", ":partyparrot:"], "an alias of a custom emoji is offered with its picture");
    assert!(!emoji("").contains(&":shipit:".to_owned()), "an alias of a standard emoji is the shell's own list's");
    assert!(emoji("").contains(&":partyparrot:".to_owned()));
    assert!(world.fake.calls(ALPHA, "emoji.list").len() <= listed_before.max(1));

    // The Threads list: the followed threads, asked once, recorded as followed with their
    // newest replies; a thread in a channel not in the sidebar is left alone.
    let threads = |world: &World| match world.ask(Request::Threads { space: alpha("T01ALPHA"), offset: 0, limit: 50 }) {
        Response::Conversations { conversations, .. } => conversations,
        other => panic!("{other:?}"),
    };
    threads(&world);
    let thread = format!("C0GEN:{ROOT}");
    // Filing and unread counts are committed separately; wait for both updates.
    let followed = world.until("the followed thread and its unread count", || world.conversation(&alpha(&thread)).filter(|row| row.followed && row.unread == 1));
    assert_eq!(followed.unread, 1, "one reply after the last read");
    assert!(world.messages(&alpha(&thread)).iter().any(|message| message.text == "moved to 3pm"));
    assert!(world.conversation(&alpha("C0ELSEWHERE:1760000100.000100")).is_none());
    threads(&world);
    sleep(Duration::from_millis(500));
    assert_eq!(world.fake.calls(ALPHA, "subscriptions.thread.getView").len(), 1);

    // Scheduled: Slack sends it later; nothing here runs a timer.
    let at = now() + 3600;
    let with = protocol::Outgoing { schedule: Some(at), suppress_embeds: true, ..Default::default() };
    let asked = Request::Send { conversation: general.clone(), client_id: "61".into(), text: "standup <in> 1h".into(), reply_to: None, with };
    assert!(matches!(world.ask(asked), Response::Sent { .. }));
    let scheduled = world.until("the schedule to be asked", || world.fake.calls(ALPHA, "chat.scheduleMessage").pop());
    assert_eq!(scheduled.params["post_at"], at.to_string());
    assert_eq!(scheduled.params["text"], "standup &lt;in&gt; 1h");
    assert_eq!(scheduled.params["unfurl_links"], "false");
    assert!(world.fake.calls(ALPHA, "chat.postMessage").is_empty());

    // Deleting the row that stands for it calls the schedule off: nothing was posted to delete.
    let row = world.until("the scheduled row", || world.messages(&general).into_iter().find(|message| message.id.starts_with("scheduled:")));
    let edit = Request::Edit {
        conversation: general.clone(),
        message_id: row.id.clone(),
        text: "changed".into(),
        spans: Vec::new(),
        suppress_embeds: false,
        keep_attachments: None,
    };
    assert!(matches!(world.ask(edit), Response::Error { code: ErrorCode::Refused, .. }));
    assert!(world.fake.calls(ALPHA, "chat.update").is_empty());
    let deletes = world.fake.calls(ALPHA, "chat.delete").len();
    assert_eq!(world.ask(Request::Delete { conversation: general.clone(), message_id: row.id.clone(), scope: protocol::DeleteScope::Everyone }), Response::Ok);
    assert_eq!(world.fake.calls(ALPHA, "chat.deleteScheduledMessage").len(), 1);
    assert_eq!(world.fake.calls(ALPHA, "chat.delete").len(), deletes);
    assert!(world.message(&general, &row.id).is_none());
}

#[test]
fn a_search_asks_slacks_own_search_once_and_maps_hits_to_their_conversations() {
    let world = World::start();
    world.ready();
    world.general();

    // One conversation: Slack's own search, narrowed to it, and the hit mapped like the
    // cache's. A channel the sidebar does not know is not a hit we can open.
    let asked = world.ask(Request::SearchNetwork { conversation: Some(alpha("C0GEN")), space: None, query: "deploy".into(), account: None, network: None, filters: protocol::SearchFilters::default(), cursor: None, home: false  });
    let Response::MessageHits { hits, .. } = asked else { panic!("{asked:?}") };
    assert_eq!(hits.len(), 1, "{hits:?}");
    let hit = &hits[0];
    assert_eq!(hit.conversation, alpha("C0GEN"));
    assert_eq!((hit.message_id.as_str(), hit.sent), ("1760000330.000330", 1760000330));
    assert_eq!((hit.sender.as_str(), hit.title.as_str(), hit.space_title.as_str()), ("Ana", "#general", "Acme"));
    assert!(hit.snippet.contains("deploy") && !hit.snippet.contains('`'), "{}", hit.snippet);
    assert!(!hit.outgoing);

    let calls = world.fake.calls(ALPHA, "search.messages");
    assert_eq!(calls.len(), 1, "one press of Enter, one search");
    assert_eq!((calls[0].params["query"].as_str(), calls[0].params["sort"].as_str()), ("deploy in:#general", "timestamp"));
    assert!(world.fake.calls(BETA, "search.messages").is_empty(), "the other workspace is not asked");

    // The workspace's own search: no channel filter, and every hit in a conversation the
    // sidebar knows, newest first.
    let asked = world.ask(Request::SearchNetwork { conversation: None, space: Some(alpha("T01ALPHA")), query: "deploy".into(), account: None, network: None, filters: protocol::SearchFilters::default(), cursor: None, home: false  });
    let Response::MessageHits { hits, .. } = asked else { panic!("{asked:?}") };
    let mapped: Vec<(&str, &str)> = hits.iter().map(|hit| (hit.conversation.id.as_str(), hit.title.as_str())).collect();
    assert_eq!(mapped, [("C0GEN", "#general"), ("C0DEP", "#deploys")]);
    let calls = world.fake.calls(ALPHA, "search.messages");
    assert_eq!((calls.len(), calls[1].params["query"].as_str()), (2, "deploy"));
}

#[test]
fn a_search_slack_will_not_do_is_refused_in_words_rather_than_faked() {
    let world = World::start_with(|fake| {
        fake.refusing.lock().unwrap().insert("search.messages".into(), "not_allowed_token_type".into());
    });
    world.ready();
    // The web session cannot reach Slack's search: the user is told, and no hit is invented.
    let refused = world.ask(Request::SearchNetwork { conversation: Some(alpha("C0GEN")), space: None, query: "deploy".into(), account: None, network: None, filters: protocol::SearchFilters::default(), cursor: None, home: false  });
    assert!(matches!(&refused, Response::Error { detail, .. } if detail == "Slack's own search isn't reachable with this session."), "{refused:?}");
}

#[test]
fn files_go_up_from_their_paths_and_the_socket_names_the_message() {
    let world = World::start();
    world.ready();
    // Beside chatd's directory: it never sends from its own.
    let dir = world.dir.with_extension("files");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("notes.txt");
    std::fs::write(&path, b"abc").unwrap();
    let with = protocol::Outgoing {
        files: vec![protocol::OutgoingFile { alt: String::new(), path: path.to_string_lossy().into_owned(), name: String::new(), spoiler: false, as_file: false, original: false, view_once: false, media: None }],
        ..Default::default()
    };
    let asked = Request::Send { conversation: alpha("C0GEN"), client_id: "71".into(), text: "the notes".into(), reply_to: None, with };
    assert!(matches!(world.ask(asked), Response::Sent { .. }));
    let sent = world.until("the upload to settle", || {
        world.messages(&alpha("C0GEN")).into_iter().find(|message| message.client_id.as_deref() == Some("71")).filter(|message| message.state != SendState::Pending)
    });
    assert_eq!(sent.state, SendState::Sent);
    assert!(sent.id.starts_with("1760002"), "named by the socket: {}", sent.id);
    assert_eq!(sent.attachments.iter().map(|attachment| attachment.name.as_str()).collect::<Vec<_>>(), ["notes.txt"]);
    let address = world.fake.calls(ALPHA, "files.getUploadURLExternal");
    assert_eq!((address[0].params["filename"].as_str(), address[0].params["length"].as_str()), ("notes.txt", "3"));
    let upload = world.fake.file("/upload/v1/F0UP9").expect("the bytes went to the address Slack gave");
    assert_eq!(upload.bytes, 3);
    let completed = world.fake.calls(ALPHA, "files.completeUploadExternal");
    assert_eq!((completed[0].params["channel_id"].as_str(), completed[0].params["initial_comment"].as_str()), ("C0GEN", "the notes"));
    assert_eq!(completed[0].params["files"], r#"[{"id":"F0UP9","title":"notes.txt"}]"#);
    // Listed once: the socket's copy is the send's own.
    assert_eq!(world.messages(&alpha("C0GEN")).iter().filter(|message| message.id == sent.id).count(), 1);

    // A link preview dismissed: Slack is asked not to unfurl.
    let with = protocol::Outgoing { suppress_embeds: true, ..Default::default() };
    let asked = Request::Send { conversation: alpha("C0GEN"), client_id: "72".into(), text: "see https://example.com".into(), reply_to: None, with };
    assert!(matches!(world.ask(asked), Response::Sent { .. }));
    let posted = world.until("the post", || world.fake.calls(ALPHA, "chat.postMessage").pop());
    assert_eq!((posted.params["unfurl_links"].as_str(), posted.params["unfurl_media"].as_str()), ("false", "false"));
}

#[test]
fn a_slack_connect_channel_names_the_other_organisation() {
    let world = World::start();
    world.ready();
    let info = |id: &str| match world.ask(Request::ConversationInfo { conversation: alpha(id) }) {
        Response::ConversationInfo { info } => *info,
        other => panic!("{other:?}"),
    };
    let looked_up = |team: &str| {
        world.fake.calls(ALPHA, "team.info").into_iter().filter(|call| call.params.get("team").map(String::as_str) == Some(team)).count()
    };

    // Joined: the other organisation, not ours, and not a pending invitation.
    let side = info("C0SIDE");
    assert_eq!(side.external, "Northwind");
    assert!(!side.description.contains("Invitation"), "{}", side.description);
    assert_eq!(looked_up("T0NORTH"), 1);

    // Pending: the same name, from the note, and where Slack accepts the invite.
    let deploys = info("C0DEP");
    assert_eq!(deploys.external, "Northwind");
    assert!(deploys.description.contains("Northwind"), "{}", deploys.description);
    assert!(deploys.description.contains("Directories"), "{}", deploys.description);
    assert!(deploys.description.contains("External"), "{}", deploys.description);
    assert_eq!(looked_up("T0NORTH"), 1, "the name was already known");

    // `shared_team_ids` includes us and is not the other organisation.
    let general = info("C0GEN");
    assert_eq!(general.external, "");
    assert_eq!(looked_up("T0SOUTH"), 0);

    // A share from a workspace already named: its domain, with no further lookup.
    let ts = "1760000600.000600";
    world.fake.push(ALPHA, json!({
        "type": "message", "channel": "C0GEN", "user": "U0NIA", "text": "shared from buying",
        "ts": ts, "event_ts": ts,
        "attachments": [{
            "is_share": true, "channel_name": "buying", "text": "the order", "fallback": "the order",
            "from_url": "https://northwind.slack.com/archives/C0BUY/p1760000100000100",
        }],
    }));
    let arrived = world.until("the shared message", || world.message(&alpha("C0GEN"), ts));
    let shared = arrived.forwarded.as_ref().expect("the share");
    assert_eq!((shared.from_space.as_str(), shared.from_title.as_str()), ("Northwind", "#buying"));

    let Response::Profile { profile } = world.ask(Request::Profile { person: alpha("U0NIA"), space: None }) else {
        panic!("no profile");
    };
    assert!(profile.fields.iter().any(|(label, value)| label == "Organisation" && value == "Northwind"), "{:?}", profile.fields);
    assert_eq!(profile.person.mark, Some(protocol::Mark::External));

    let before = world.fake.calls(ALPHA, "conversations.open").len();
    let refused = world.ask(Request::StartDirect { person: alpha("buyer@northwind.example") });
    assert!(matches!(&refused, Response::Error { code: ErrorCode::Refused, detail } if detail.contains("Directories") && detail.contains("External")), "{refused:?}");
    let opened = world.fake.calls(ALPHA, "conversations.open");
    assert_eq!(opened.len(), before);
    assert!(opened.iter().all(|call| !call.params["users"].contains('@')));
}

/// The picture id `emoji.list` gives a custom emoji, without asking the picker.
fn emoji_id(name: &str, url: &str) -> String {
    let hash = url.bytes().fold(0xcbf2_9ce4_8422_2325u64, |hash, byte| (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3));
    format!("emoji:{name}:{hash:x}")
}

fn emoji_span<'a>(message: &'a Message, name: &str) -> Option<&'a protocol::MediaFile> {
    let needle = format!(":{name}:");
    message.spans.iter().find_map(|span| {
        let Style::Emoji { file } = &span.style else {
            return None;
        };
        let text = &message.text[span.start as usize..span.end as usize];
        (text == needle).then_some(file)
    })
}

#[test]
fn a_custom_emoji_is_a_picture_without_opening_the_picker() {
    let world = World::start();
    world.ready();
    let general = alpha("C0GEN");
    let shipping = world.general().into_iter().find(|message| message.id == "1760000300.000300").unwrap();
    let file = emoji_span(&shipping, "partyparrot").expect("the custom emoji is a picture, and the picker was never opened");
    assert!(file.id.starts_with("emoji:partyparrot:") && file.kind == MediaKind::Emoji, "{}", file.id);
    let reaction = shipping.reactions.iter().find(|reaction| reaction.emoji == ":partyparrot:").unwrap();
    assert_eq!(reaction.file.as_ref().map(|file| file.id.as_str()), Some(file.id.as_str()));
    assert_eq!(world.fake.calls(ALPHA, "emoji.list").len(), 1, "one list for the workspace, not a catalog request");

    let wave = "https://emoji.slack-edge.com/T01ALPHA/waveblob/89ab.gif";
    world.fake.push(ALPHA, json!({
        "type": "user_status_changed",
        "user": {
            "id": "U0ANA", "name": "ana",
            "profile": {"display_name": "Ana", "title": "Design lead", "status_text": "shipping", "status_emoji": ":waveblob:"},
        },
    }));
    let ana = world.until("a custom status emoji", || {
        let Response::People { people, .. } = world.ask(Request::People {
            network: Some(Network::Slack), relation: None, query: Some("Ana".into()), offset: 0, limit: 10,
        }) else {
            return None;
        };
        people.into_iter().find(|person| person.key == alpha("U0ANA") && person.emoji == ":waveblob:" && person.status.contains("shipping"))
    });
    assert_eq!(ana.emoji, ":waveblob:");
    let id = emoji_id("waveblob", wave);
    let Response::Media { files } = world.ask(Request::Fetch { retry: false, size: None, account: general.account(), ids: vec![id.clone()], span: None }) else {
        panic!("no media");
    };
    assert!(files.iter().any(|file| file.id == id && file.kind == MediaKind::Emoji), "the status emoji is registered as a file");

    world.ask(Request::Watch(Watching { conversation: Some(general.clone()), ..Watching::default() }));
    world.fake.push(ALPHA, json!({
        "type": "message", "channel": "C0GEN", "user": "U0ANA", "text": "go :party-parrot:",
        "ts": "1760000501.000501", "event_ts": "1760000501.000501", "channel_type": "channel",
    }));
    world.until("the new name before it is renamed", || {
        world.message(&general, "1760000501.000501").filter(|message| emoji_span(message, "party-parrot").is_none())
    });
    world.fake.push(ALPHA, json!({
        "type": "emoji_changed", "subtype": "rename",
        "old_name": "partyparrot", "new_name": "party-parrot",
        "value": "https://emoji.slack-edge.com/T01ALPHA/partyparrot/0123abcd4567.gif",
        "event_ts": "1760000500.000500",
    }));
    let renamed = world.until("a rename is a picture without another list", || {
        world.message(&general, "1760000501.000501").and_then(|message| emoji_span(&message, "party-parrot").map(|file| file.id.clone()))
    });
    assert!(renamed.starts_with("emoji:party-parrot:") && world.fake.calls(ALPHA, "emoji.list").len() == 1, "{renamed}");
}

#[test]
fn a_catalog_refresh_refetches_the_emoji_list_the_daily_cache_would_keep() {
    let world = World::start();
    world.ready();
    let catalog = |refresh: bool| match world.ask(Request::Catalog { account: alpha("x").account(), kind: protocol::CatalogKind::Emoji, space: None, query: String::new(), cursor: None, refresh }) {
        Response::Catalog { items, .. } => items.into_iter().map(|item| item.name).collect::<Vec<_>>(),
        other => panic!("{other:?}"),
    };
    assert!(catalog(false).contains(&":partyparrot:".to_owned()));
    let listed = world.fake.calls(ALPHA, "emoji.list").len();
    // An emoji added on the web while the kept list is a day fresh.
    world
        .fake
        .added_emoji
        .lock()
        .unwrap()
        .insert("freshparrot".into(), "https://emoji.slack-edge.com/T01ALPHA/freshparrot/f00d.gif".into());
    assert!(!catalog(false).contains(&":freshparrot:".to_owned()), "the kept list is still served");
    assert_eq!(world.fake.calls(ALPHA, "emoji.list").len(), listed);
    assert!(catalog(true).contains(&":freshparrot:".to_owned()), "refresh asks Slack again");
    assert_eq!(world.fake.calls(ALPHA, "emoji.list").len(), listed + 1);
    assert!(catalog(false).contains(&":freshparrot:".to_owned()), "the refreshed list is kept now");
}

#[test]
fn a_multipage_catalog_refresh_fetches_emoji_list_once_and_paginates_that_snapshot() {
    let world = World::start();
    world.ready();
    {
        let mut added = world.fake.added_emoji.lock().unwrap();
        for n in 0..(protocol::CATALOG_LIMIT + 25) {
            added.insert(
                format!("e{n:04}"),
                format!("https://emoji.slack-edge.com/T01ALPHA/e{n:04}/1.png"),
            );
        }
    }
    let page = |cursor: Option<String>, refresh: bool| match world.ask(Request::Catalog {
        account: alpha("x").account(),
        kind: protocol::CatalogKind::Emoji,
        space: None,
        query: String::new(),
        cursor,
        refresh,
    }) {
        Response::Catalog { items, cursor } => (items.into_iter().map(|item| item.name).collect::<Vec<_>>(), cursor),
        other => panic!("{other:?}"),
    };

    // Populate both pages in the catalog cache.
    let (first, next) = page(None, true);
    assert_eq!(first.len(), protocol::CATALOG_LIMIT);
    let next = next.expect("more than one page of custom emoji");
    let (second, end) = page(Some(next.clone()), false);
    assert!(end.is_none());
    assert!(!second.is_empty());

    let listed = world.fake.calls(ALPHA, "emoji.list").len();
    // Add an emoji that sorts onto page 2, then refresh page 1 and paginate page 2.
    world
        .fake
        .added_emoji
        .lock()
        .unwrap()
        .insert("zzz_freshparrot".into(), "https://emoji.slack-edge.com/T01ALPHA/zzz_freshparrot/f00d.gif".into());

    let (_p1, cursor2) = page(None, true);
    assert_eq!(world.fake.calls(ALPHA, "emoji.list").len(), listed + 1, "first page refreshes once");
    let cursor2 = cursor2.expect("second page cursor after refresh");
    // Even if a caller passes refresh=false or refresh=true on a later page, emoji.list must not be called again,
    // and page 2 must serve the refreshed snapshot rather than the stale pre-refresh cached page.
    let (p2, _) = page(Some(cursor2.clone()), false);
    assert_eq!(world.fake.calls(ALPHA, "emoji.list").len(), listed + 1, "later page reuses refreshed snapshot");
    assert!(p2.contains(&":zzz_freshparrot:".to_owned()), "page 2 should include refreshed emoji, got {} items", p2.len());
    let (p2_flagged, _) = page(Some(cursor2), true);
    assert_eq!(world.fake.calls(ALPHA, "emoji.list").len(), listed + 1, "cursor page with refresh=true still does not refetch emoji.list");
    assert!(p2_flagged.contains(&":zzz_freshparrot:".to_owned()));
}

#[test]
fn starring_a_channel_tells_slack_and_a_removal_clears_it() {
    let world = World::start();
    world.ready();
    let general = alpha("C0GEN");
    assert!(!world.conversation(&general).unwrap().starred);

    let starred = world.ask(Request::Star { conversation: general.clone(), starred: true });
    assert!(matches!(starred, Response::Ok), "{starred:?}");
    let added = world.fake.calls(ALPHA, "stars.add");
    assert_eq!(added.len(), 1, "one star is one stars.add: {added:?}");
    assert_eq!(added[0].params.get("channel").map(String::as_str), Some("C0GEN"));
    assert!(!added[0].params.contains_key("timestamp"), "a channel star carries no message timestamp");
    world.until("#general to be starred", || world.conversation(&general).filter(|row| row.starred).map(|_| ()));

    world.fake.push(ALPHA, json!({
        "type": "star_removed",
        "user": "U0ME",
        "item": {"type": "channel", "channel": "C0GEN"},
        "event_ts": "1760003000.000000",
    }));
    world.until("Slack removing the star to clear it here", || world.conversation(&general).filter(|row| !row.starred).map(|_| ()));

    // A message star is Later, not the channel's star.
    world.fake.push(ALPHA, json!({
        "type": "star_added",
        "user": "U0ME",
        "item": {"type": "message", "channel": "C0GEN", "message": {"ts": "1760000100.000100"}},
        "event_ts": "1760003001.000000",
    }));
    sleep(Duration::from_millis(400));
    assert!(!world.conversation(&general).unwrap().starred, "starring a message does not star the channel");

    let again = world.ask(Request::Star { conversation: general.clone(), starred: true });
    assert!(matches!(again, Response::Ok), "{again:?}");
    let off = world.ask(Request::Star { conversation: general.clone(), starred: false });
    assert!(matches!(off, Response::Ok), "{off:?}");
    let removed = world.fake.calls(ALPHA, "stars.remove");
    assert_eq!(removed.len(), 1, "{removed:?}");
    assert_eq!(removed[0].params.get("channel").map(String::as_str), Some("C0GEN"));
    assert!(!removed[0].params.contains_key("timestamp"));
    assert!(!world.conversation(&general).unwrap().starred);
}

/// A posted `/zoom` (or Meet, Teams, Webex) call is a `call` block. Slack fills `call.v1` when
/// the message is delivered. An old Slack call is `sh_room_created` with the same room clock a
/// huddle uses.
#[test]
fn a_call_block_is_a_meeting_card_with_a_join_link_and_an_old_call_names_itself() {
    let world = World::start();
    world.ready();
    let general = alpha("C0GEN");
    let push = |ts: &str, event: Value| {
        world.fake.push(ALPHA, event);
        world.until("the call message", || world.message(&general, ts))
    };
    let started = 1_700_000_000_i64;

    let zoom = push("1760000600.000100", json!({
        "type": "message", "channel": "C0GEN", "user": "U0ANA", "text": "", "ts": "1760000600.000100",
        "blocks": [{
            "type": "call", "call_id": "R0ZOOM",
            "call": {
                "media_backend_type": "zoom",
                "v1": {
                    "id": "R0ZOOM", "name": "Standup", "join_url": "https://zoom.us/j/123456789",
                    "date_start": started,
                    "active_participants": [{"slack_id": "U0ANA"}, {"slack_id": "U0BEN"}, {"slack_id": "U0ME"}],
                },
            },
        }],
    }));
    assert_eq!(zoom.kind, MessageKind::Normal, "a call is not an interactive placeholder: {}", zoom.text);
    assert!(!zoom.text.contains("interactive message"));
    let card = zoom.card.as_deref().expect("the call is a card");
    assert_eq!((card.title.as_str(), card.text.as_str()), ("Standup", "Zoom meeting · 3 people"));
    let join = zoom.previews.first().expect("Join opens the meeting");
    assert_eq!((join.title.as_str(), join.url.as_str()), ("Join", "https://zoom.us/j/123456789"));

    let ended = push("1760000600.000200", json!({
        "type": "message", "channel": "C0GEN", "user": "U0ANA", "text": "", "ts": "1760000600.000200",
        "blocks": [{
            "type": "call", "call_id": "R0MEET",
            "call": {
                "media_backend_type": "google_meet",
                "v1": {
                    "name": "Planning", "join_url": "https://meet.google.com/abc-defg-hij",
                    "date_start": started, "date_end": started + 25 * 60,
                    "active_participants": [],
                },
            },
        }],
    }));
    let card = ended.card.as_deref().expect("an ended call is still a card");
    assert_eq!((card.title.as_str(), card.text.as_str()), ("Planning", "Ended · 25 min"));
    assert_eq!(ended.previews.first().map(|preview| preview.url.as_str()), Some("https://meet.google.com/abc-defg-hij"));

    let teams = push("1760000600.000300", json!({
        "type": "message", "channel": "C0GEN", "user": "U0BEN", "text": "", "ts": "1760000600.000300",
        "blocks": [{
            "type": "call", "call_id": "R0TEAMS",
            "call": {
                "v1": {
                    "media_backend_type": "microsoft_teams", "name": "Review",
                    "join_url": "https://teams.microsoft.com/l/meetup-join/19:meeting",
                    "date_start": started, "active_participants": [{"slack_id": "U0BEN"}],
                },
            },
        }],
    }));
    assert_eq!(teams.card.as_deref().map(|card| card.text.as_str()), Some("Microsoft Teams meeting · 1 person"));

    let webex = push("1760000600.000400", json!({
        "type": "message", "channel": "C0GEN", "user": "U0BEN", "text": "", "ts": "1760000600.000400",
        "blocks": [{
            "type": "call", "call_id": "R0WEBEX",
            "call": { "v1": { "media_backend_type": "webex", "name": "Sync", "date_start": started, "join_url": "https://webex.example/meet/sync" } },
        }],
    }));
    assert_eq!(webex.card.as_deref().map(|card| card.text.as_str()), Some("Webex meeting"));

    let old = push("1760000600.000500", json!({
        "type": "message", "subtype": "sh_room_created", "channel": "C0GEN", "user": "U0ANA", "text": "",
        "ts": "1760000600.000500",
        "room": { "date_start": started, "date_end": started + 25 * 60, "has_ended": true },
    }));
    assert_eq!((old.kind.clone(), old.text.as_str()), (MessageKind::System, "A call happened · 25 min"));

    let huddle = push("1760000600.000600", json!({
        "type": "message", "subtype": "huddle_thread", "channel": "C0GEN", "user": "U0ANA", "text": "",
        "ts": "1760000600.000600",
        "room": { "date_start": started, "date_end": started + 25 * 60, "has_ended": true, "call_family": "huddle" },
    }));
    assert_eq!(huddle.text, "A huddle happened · 25 min");
}

#[test]
fn closing_a_direct_or_leaving_a_group_dm_calls_conversations_close_and_drops_the_row() {
    let world = World::start();
    world.ready();
    let dm = alpha("D0ANA");
    let group = alpha("G0GRP");
    assert!(world.conversation(&dm).is_some(), "DM starts in the tree");
    assert!(world.conversation(&group).is_some(), "group DM starts in the tree");

    let closed = world.ask(Request::CloseDirect { conversation: dm.clone() });
    assert!(matches!(closed, Response::Ok), "CloseDirect should succeed, got {closed:?}");
    let left = world.ask(Request::Leave { conversation: group.clone(), silent: false });
    assert!(matches!(left, Response::Ok), "Leave on group DM should succeed, got {left:?}");

    let calls = world.fake.calls(ALPHA, "conversations.close");
    let closed_ids: Vec<&str> = calls.iter().filter_map(|call| call.params.get("channel").map(String::as_str)).collect();
    assert_eq!(closed_ids, ["D0ANA", "G0GRP"]);
    world.until("closed DM to leave the tree", || world.conversation(&dm).is_none().then_some(()));
    world.until("left group DM to leave the tree", || world.conversation(&group).is_none().then_some(()));
}

#[test]
fn usergroup_mention_counts_as_mention_only_for_my_active_groups_and_follows_subteam_events() {
    let world = World::start();
    world.ready();
    let general = alpha("C0GEN");
    let push = |ts: &str, text: &str| {
        world.fake.push(ALPHA, json!({
            "type": "message", "channel": "C0GEN", "user": "U0ANA", "text": text, "ts": ts,
        }));
        world.until("the usergroup message", || world.message(&general, ts))
    };

    let mine = push("1760000700.000100", "<!subteam^S0MINE> check");
    assert!(mine.mentions_me, "a mention of a user group I belong to must set mentions_me");
    assert_eq!(mine.text, "@oncall check");

    let other = push("1760000700.000200", "<!subteam^S0OTHER> check");
    assert!(!other.mentions_me, "a group I do not belong to must not set mentions_me");

    let disabled = push("1760000700.000300", "<!subteam^S0OFF> check");
    assert!(!disabled.mentions_me, "a disabled user group must be ignored");

    // Joining S0OTHER via socket makes it count as a mention.
    world.fake.push(ALPHA, json!({"type": "subteam_self_added", "subteam_id": "S0OTHER"}));
    sleep(Duration::from_millis(200));
    let now_mine = push("1760000700.000400", "<!subteam^S0OTHER> now mine");
    assert!(now_mine.mentions_me, "subteam_self_added should add the group to my groups");

    // Leaving S0MINE via socket stops it counting as a mention.
    world.fake.push(ALPHA, json!({"type": "subteam_self_removed", "subteam_id": "S0MINE"}));
    sleep(Duration::from_millis(200));
    let no_longer = push("1760000700.000500", "<!subteam^S0MINE> no longer mine");
    assert!(!no_longer.mentions_me, "subteam_self_removed should remove the group from my groups");
}

#[test]
fn slack_dnd_snooze_sets_presence_dnd_and_dnd_updated_clears_it() {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as i64;
    let world = World::start_with(|fake| {
        *fake.dnd_info.lock().unwrap() = Some(json!({
            "ok": true,
            "dnd_enabled": true,
            "next_dnd_start_ts": 0,
            "next_dnd_end_ts": 0,
            "snooze_enabled": true,
            "snooze_endtime": now + 3600,
        }));
    });
    world.ready();

    // Connecting reads dnd.info and reports our own presence as Dnd while snoozed.
    world.until("own presence to become Dnd from dnd.info", || {
        (world.account("T01ALPHA").presence == Presence::Dnd).then_some(())
    });
    assert_eq!(world.fake.calls(ALPHA, "dnd.info").len(), 1);

    // A mention while DND is active still raises the badge count on the conversation.
    let general = alpha("C0GEN");
    let before = world.conversation(&general).unwrap().mentions;
    world.fake.push(ALPHA, json!({
        "type": "message", "channel": "C0GEN", "user": "U0ANA", "text": "<@U0ME> ping", "ts": "1760000800.000100",
    }));
    world.until("mention badge to rise under DND", || {
        world.conversation(&general).filter(|row| row.mentions > before).map(|_| ())
    });

    // Another user's DND via dnd_updated_user shows as Presence::Dnd.
    world.fake.push(ALPHA, json!({
        "type": "dnd_updated_user",
        "user": "U0ANA",
        "dnd_status": {
            "dnd_enabled": true,
            "next_dnd_start_ts": now - 60,
            "next_dnd_end_ts": now + 3600,
        },
    }));
    world.until("Ana to show as Dnd", || {
        let Response::People { people, .. } = world.ask(Request::People {
            network: Some(Network::Slack), relation: None, query: Some("Ana".into()), offset: 0, limit: 10,
        }) else {
            return None;
        };
        people.into_iter().find(|p| p.key == alpha("U0ANA") && p.presence == Presence::Dnd).map(|_| ())
    });

    // Ending our snooze via dnd_updated clears Dnd back to Online.
    world.fake.push(ALPHA, json!({
        "type": "dnd_updated",
        "user": "U0ME",
        "dnd_status": {
            "dnd_enabled": false,
            "next_dnd_start_ts": 0,
            "next_dnd_end_ts": 0,
            "snooze_enabled": false,
            "snooze_endtime": 0,
        },
    }));
    world.until("own presence to clear Dnd after dnd_updated", || {
        (world.account("T01ALPHA").presence == Presence::Online).then_some(())
    });
}

#[test]
fn slack_thread_broadcast_posts_to_thread_and_channel() {
    let world = World::start();
    world.ready();

    // Slack advertises thread_broadcast capability.
    assert!(world.account("T01ALPHA").can.thread_broadcast, "Slack should advertise thread_broadcast");

    let general = alpha("C0GEN");
    let thread = alpha(&format!("C0GEN:{ROOT}"));
    // Load general history so the root message is cached for quoting.
    world.messages(&general);
    world.until("root message cached", || world.message(&general, ROOT));

    // Plain reply in thread (broadcast: false) must NOT set reply_broadcast and must NOT appear in #general.
    let plain_cid = "cid-plain-thread";
    let Response::Sent { .. } = world.ask(Request::Send {
        conversation: thread.clone(),
        text: "only in thread".into(),
        client_id: plain_cid.into(),
        reply_to: None,
        with: protocol::Outgoing::default(),
    }) else {
        panic!("expected Sent");
    };
    let plain = world.until("plain thread reply sent", || {
        world.messages(&thread).into_iter().find(|m| m.client_id.as_deref() == Some(plain_cid) && m.state == SendState::Sent)
    });
    let post_plain = world.fake.calls(ALPHA, "chat.postMessage").into_iter().find(|c| c.params.get("text").map(String::as_str) == Some("only in thread")).unwrap();
    assert_eq!(post_plain.params.get("thread_ts").map(String::as_str), Some(ROOT));
    assert!(!post_plain.params.contains_key("reply_broadcast"));
    assert!(world.message(&general, &plain.id).is_none(), "non-broadcast reply should not appear in channel");

    // Broadcast reply in thread (broadcast: true) must set reply_broadcast=true and appear in both thread and #general with a quote.
    let bc_cid = "cid-broadcast-thread";
    let Response::Sent { .. } = world.ask(Request::Send {
        conversation: thread.clone(),
        text: "also in channel".into(),
        client_id: bc_cid.into(),
        reply_to: None,
        with: protocol::Outgoing { broadcast: true, ..protocol::Outgoing::default() },
    }) else {
        panic!("expected Sent");
    };
    let bc = world.until("broadcast thread reply sent", || {
        world.messages(&thread).into_iter().find(|m| m.client_id.as_deref() == Some(bc_cid) && m.state == SendState::Sent)
    });
    let post_bc = world.fake.calls(ALPHA, "chat.postMessage").into_iter().find(|c| c.params.get("text").map(String::as_str) == Some("also in channel")).unwrap();
    assert_eq!(post_bc.params.get("thread_ts").map(String::as_str), Some(ROOT));
    assert_eq!(post_bc.params.get("reply_broadcast").map(String::as_str), Some("true"));

    let in_channel = world.until("broadcast reply recorded in parent channel", || world.message(&general, &bc.id));
    assert_eq!(in_channel.text, "also in channel");
    assert_eq!(in_channel.reply_to.as_ref().map(|q| q.id.as_str()), Some(ROOT));

    // chat.update may return no broadcast flags. Both existing copies still need the edit.
    for (row, text) in [(&bc, "broadcast changed"), (&plain, "thread only changed")] {
        assert_eq!(world.ask(Request::Edit {
            conversation: thread.clone(),
            message_id: row.id.clone(),
            text: text.into(),
            spans: Vec::new(),
            suppress_embeds: false,
            keep_attachments: None,
        }), Response::Ok);
        assert_eq!(world.message(&thread, &row.id).unwrap().text, text);
    }
    assert_eq!(world.message(&general, &bc.id).unwrap().text, "broadcast changed");
    assert!(world.message(&general, &plain.id).is_none());

    // Updating from the channel can also omit thread_ts. The saved quote identifies the root.
    assert_eq!(world.ask(Request::Edit {
        conversation: general.clone(),
        message_id: bc.id.clone(),
        text: "changed from channel".into(),
        spans: Vec::new(),
        suppress_embeds: false,
        keep_attachments: None,
    }), Response::Ok);
    assert_eq!(world.message(&thread, &bc.id).unwrap().text, "changed from channel");
}

#[test]
fn slack_activity_feed_lists_mentions_threads_reactions_and_marks_read() {
    let world = World::start();
    world.ready();

    let account = AccountKey { network: Network::Slack, account: "T01ALPHA".into() };
    assert!(world.account("T01ALPHA").can.activity_feed, "Slack should advertise activity_feed");

    // The unfiltered feed: a mention, a thread reply, a reaction and an app message. Slack's feed
    // carries no text, so the rows have it only if chatd fetched the messages.
    let Response::ActivityFeed { items, cursor } = world.ask(Request::ActivityFeed {
        account: account.clone(),
        kind: None,
        cursor: None,
        limit: 20,
    }) else {
        panic!("expected Response::ActivityFeed, Slack refused the request");
    };
    assert!(cursor.is_none());
    assert_eq!(items.len(), 4);
    assert_eq!(items[0].kind, protocol::ActivityItemKind::Mention);
    assert_eq!(items[0].conversation, alpha("C0GEN"));
    assert_eq!(items[0].message_id, "1760000900.000100");
    assert_eq!(items[0].actor, "Ana");
    assert!(items[0].text.contains("check this"), "{:?}", items[0].text);
    assert!(items[0].unread);

    // A thread row names its message inside `bundle_info`; the author comes with the text.
    assert_eq!(items[1].kind, protocol::ActivityItemKind::ThreadReply);
    assert_eq!(items[1].conversation, alpha("C0GEN"));
    assert_eq!(items[1].thread_id.as_deref(), Some(format!("C0GEN:{ROOT}").as_str()));
    assert_eq!(items[1].actor, "Ben Ito");
    assert_eq!(items[1].text, "following up in thread");

    assert_eq!(items[2].kind, protocol::ActivityItemKind::Reaction);
    assert_eq!(items[2].emoji, "👍");
    assert_eq!(items[2].message_id, ROOT);
    assert_eq!(items[2].actor, "Ana");
    assert_eq!(items[2].text, "first message");

    assert_eq!(items[3].kind, protocol::ActivityItemKind::App);
    assert_eq!(items[3].conversation, alpha("D0ANA"));
    assert_eq!(items[3].text, "Your report is ready");

    // The request is the one Slack's web client sends, and one `messages.list` fetched all four.
    let feeds = world.fake.calls(ALPHA, "activity.feed");
    assert_eq!(feeds.len(), 1);
    assert_eq!(feeds[0].params.get("mode").map(String::as_str), Some("chrono_v1"));
    assert!(feeds[0].params.get("types").is_some_and(|types| types.contains("thread_v2") && types.contains("at_user")));
    let lists = world.fake.calls(ALPHA, "messages.list");
    assert_eq!(lists.len(), 1, "a page of rows costs one call, not one per row");
    let asked: Vec<Value> = serde_json::from_str(&lists[0].params["message_ids"]).unwrap();
    let wanted: usize = asked.iter().map(|group| group["timestamps"].as_array().map_or(0, Vec::len)).sum();
    assert_eq!(wanted, 4);

    // Filter by Reaction: Slack is asked for reactions only, and answers just that row.
    let Response::ActivityFeed { items: reactions, .. } = world.ask(Request::ActivityFeed {
        account: account.clone(),
        kind: Some(protocol::ActivityItemKind::Reaction),
        cursor: None,
        limit: 20,
    }) else {
        panic!("expected Response::ActivityFeed");
    };
    assert_eq!(reactions.len(), 1);
    assert_eq!(reactions[0].id, "1760000902.000100");
    let feeds = world.fake.calls(ALPHA, "activity.feed");
    assert_eq!(feeds[1].params.get("types").map(String::as_str), Some("message_reaction"));

    // Mark one item read calls activity.mark with item_id.
    let Response::Ok = world.ask(Request::ActivityMarkRead {
        account,
        item_id: Some("1760000902.000100".into()),
    }) else {
        panic!("expected Response::Ok");
    };
    let mark = world.fake.calls(ALPHA, "activity.mark");
    assert_eq!(mark.len(), 1);
    assert_eq!(mark[0].params.get("item_id").map(String::as_str), Some("1760000902.000100"));
}

#[test]
fn slack_activity_rows_stay_without_a_preview_when_messages_list_is_refused() {
    let world = World::start();
    world.ready();
    world.fake.refusing.lock().unwrap().insert("messages.list".to_owned(), "ratelimited".to_owned());

    let account = AccountKey { network: Network::Slack, account: "T01ALPHA".into() };
    let Response::ActivityFeed { items, .. } = world.ask(Request::ActivityFeed { account, kind: None, cursor: None, limit: 20 }) else {
        panic!("expected Response::ActivityFeed, a refused messages.list must not fail the feed");
    };
    assert_eq!(items.len(), 4);
    assert_eq!(items[0].kind, protocol::ActivityItemKind::Mention);
    assert_eq!(items[0].message_id, "1760000900.000100");
    assert!(items.iter().all(|item| item.text.is_empty()), "{items:?}");
}

#[test]
fn slack_activity_feed_filters_calls_and_other_kinds() {
    let world = World::start();
    world.ready();

    let account = AccountKey { network: Network::Slack, account: "T01ALPHA".into() };

    // MissedCall has no Slack activity equivalent: returns empty without hitting Slack.
    let Response::ActivityFeed { items: calls, cursor } = world.ask(Request::ActivityFeed {
        account: account.clone(),
        kind: Some(protocol::ActivityItemKind::MissedCall),
        cursor: None,
        limit: 20,
    }) else {
        panic!("expected Response::ActivityFeed for MissedCall");
    };
    assert!(calls.is_empty(), "{calls:?}");
    assert!(cursor.is_none());
    assert!(world.fake.calls(ALPHA, "activity.feed").is_empty());

    // Other asks Slack for the full feed, then drops mentions/threads/reactions/apps post-mapping.
    let Response::ActivityFeed { items: other, .. } = world.ask(Request::ActivityFeed {
        account,
        kind: Some(protocol::ActivityItemKind::Other),
        cursor: None,
        limit: 20,
    }) else {
        panic!("expected Response::ActivityFeed for Other");
    };
    assert!(other.is_empty(), "{other:?}");
    assert_eq!(world.fake.calls(ALPHA, "activity.feed").len(), 1);
}

#[test]
fn slack_bookmarks_list_add_edit_remove_and_socket_invalidation() {
    let world = World::start();
    world.ready();

    assert!(world.account("T01ALPHA").can.bookmarks, "Slack should advertise bookmarks");
    let general = alpha("C0GEN");

    // ConversationInfo reads bookmarks.list: one link bookmark and one canvas bookmark.
    let Response::ConversationInfo { info } = world.ask(Request::ConversationInfo { conversation: general.clone() }) else {
        panic!("expected ConversationInfo");
    };
    assert_eq!(info.bookmarks.len(), 2);
    assert_eq!(info.bookmarks[0].title, "Runbook");
    assert_eq!(info.bookmarks[0].link, "https://docs.example.com/runbook");
    assert_eq!(info.bookmarks[0].kind, protocol::BookmarkKind::Link);
    assert_eq!(info.bookmarks[1].title, "Team Canvas");
    assert_eq!(info.bookmarks[1].kind, protocol::BookmarkKind::Canvas);

    // SharedKind::Links is fed from channel bookmarks.
    let Response::Shared { items, .. } = world.ask(Request::Shared {
        conversation: general.clone(),
        kind: protocol::SharedKind::Links,
        before: None,
        limit: 20,
        search: true,
    }) else {
        panic!("expected Shared");
    };
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].url, "https://docs.example.com/runbook");

    // Add a bookmark via Request::BookmarkAdd.
    let Response::Bookmark { bookmark: added } = world.ask(Request::BookmarkAdd {
        conversation: general.clone(),
        title: "Status Page".into(),
        link: "https://status.example.com".into(),
        emoji: String::new(),
    }) else {
        panic!("expected Response::Bookmark");
    };
    assert_eq!(added.title, "Status Page");

    // Edit it via Request::BookmarkEdit.
    let Response::Bookmark { bookmark: edited } = world.ask(Request::BookmarkEdit {
        conversation: general.clone(),
        bookmark_id: added.id.clone(),
        title: Some("System Status".into()),
        link: None,
        emoji: None,
    }) else {
        panic!("expected Response::Bookmark");
    };
    assert_eq!(edited.title, "System Status");

    // Remove it via Request::BookmarkRemove.
    let Response::Ok = world.ask(Request::BookmarkRemove {
        conversation: general.clone(),
        bookmark_id: added.id,
    }) else {
        panic!("expected Response::Ok");
    };

    // Simulate a remote bookmark_deleted event: removes Bk2 on server and invalidates cached ConversationInfo.
    world.fake.bookmarks.lock().unwrap().get_mut("C0GEN").unwrap().retain(|b| b["id"] != "Bk2");
    world.fake.push(ALPHA, json!({
        "type": "bookmark_deleted",
        "channel_id": "C0GEN",
        "bookmark": {"id": "Bk2", "channel_id": "C0GEN"},
    }));
    sleep(Duration::from_millis(200));

    let Response::ConversationInfo { info: refreshed } = world.ask(Request::ConversationInfo { conversation: general }) else {
        panic!("expected ConversationInfo");
    };
    assert_eq!(refreshed.bookmarks.len(), 1);
    assert_eq!(refreshed.bookmarks[0].id, "Bk1");
}

#[test]
fn slack_browse_preview_and_join_public_channel() {
    let world = World::start();
    world.ready();

    assert!(world.account("T01ALPHA").can.browse_channels, "Slack should advertise browse_channels");
    let space = alpha("T01ALPHA");

    // Page 1 of public channels filtered by query "water".
    let Response::BrowsedChannels { channels, cursor } = world.ask(Request::BrowseChannels {
        space: space.clone(),
        query: "water".into(),
        cursor: None,
        limit: 50,
    }) else {
        panic!("expected BrowsedChannels");
    };
    assert_eq!(cursor.as_deref(), Some("page2"));
    assert_eq!(channels.len(), 1);
    assert_eq!(channels[0].key, alpha("C0PUB"));
    assert_eq!(channels[0].name, "#watercooler");
    assert_eq!(channels[0].members, 42);
    assert!(!channels[0].joined);

    // Page 2 using cursor returns #design-crit.
    let Response::BrowsedChannels { channels: page2, cursor: cursor2 } = world.ask(Request::BrowseChannels {
        space: space.clone(),
        query: String::new(),
        cursor,
        limit: 50,
    }) else {
        panic!("expected BrowsedChannels");
    };
    assert!(cursor2.is_none());
    assert_eq!(page2.len(), 1);
    assert_eq!(page2[0].name, "#design-crit");

    // Preview #watercooler: recorded as joined=false, read_only=true, outside the sidebar, with history loaded.
    let pub_key = alpha("C0PUB");
    let Response::Conversation { conversation: preview } = world.ask(Request::PreviewChannel {
        conversation: pub_key.clone(),
    }) else {
        panic!("expected Conversation");
    };
    assert!(!preview.joined);
    assert!(preview.read_only);
    assert!(preview.space.is_none(), "previewed channel must stay outside the sidebar");
    let msgs = world.messages(&pub_key);
    assert!(msgs.iter().any(|m| m.text == "welcome to watercooler"), "preview must load history");

    // Join #watercooler: calls conversations.join, marks joined=true, and places it in the sidebar tree.
    let Response::Conversation { conversation: joined } = world.ask(Request::Join {
        conversation: pub_key.clone(),
    }) else {
        panic!("expected Conversation after Join");
    };
    assert!(joined.joined);
    assert!(!joined.read_only);
    assert_eq!(joined.space.as_deref(), Some("T01ALPHA"));
    assert_eq!(world.fake.calls(ALPHA, "conversations.join").len(), 1);
}

#[test]
fn slack_block_kit_images_video_stacked_cards_and_layout() {
    let world = World::start();
    world.ready();

    let general = alpha("C0GEN");
    let ts = "1760000990.000100";
    world.fake.push(ALPHA, json!({
        "type": "message",
        "channel": "C0GEN",
        "user": "U0ANA",
        "ts": ts,
        "text": "Deploy summary",
        "blocks": [
            {"type": "header", "text": {"type": "plain_text", "text": "Release v4"}},
            {"type": "divider"},
            {
                "type": "section",
                "text": {"type": "mrkdwn", "text": "All green"},
                "accessory": {
                    "type": "image",
                    "image_url": "https://a.slack-edge.com/thumb.png",
                    "alt_text": "status badge"
                }
            },
            {
                "type": "image",
                "title": {"type": "plain_text", "text": "Hosted chart"},
                "image_url": "https://i0.wp.com/slack-imgs.com/chart.png",
                "alt_text": "chart"
            },
            {
                "type": "image",
                "title": {"type": "plain_text", "text": "External img"},
                "image_url": "https://untrusted.example.org/pic.png",
                "alt_text": "external"
            },
            {
                "type": "video",
                "title": {"type": "plain_text", "text": "Demo clip"},
                "title_url": "https://example.com/demo",
                "video_url": "https://example.com/demo/embed",
                "thumbnail_url": "https://a.slack-edge.com/video-thumb.jpg",
                "provider_name": "Vimeo",
                "description": {"type": "plain_text", "text": "Walkthrough"}
            },
            {
                "type": "markdown",
                "text": "*Bold note*"
            }
        ],
        "attachments": [
            {
                "color": "#36a64f",
                "author_name": "BuildBot",
                "title": "Build #101",
                "title_link": "https://ci.example.com/101",
                "text": "Passed in 2m",
                "fields": [
                    {"title": "Branch", "value": "main", "short": true},
                    {"title": "Commit", "value": "abc1234", "short": true}
                ],
                "image_url": "https://files.slack.com/files-pri/T01ALPHA-F1/build.png",
                "footer": "CI"
            },
            {
                "color": "#ff9900",
                "author_name": "AlertBot",
                "title": "Staging warning",
                "text": "Disk at 80%",
                "fields": [
                    {"title": "Host", "value": "stage-1", "short": true}
                ],
                "footer": "Monitor"
            }
        ]
    }));

    let msg = world.until("block kit message stored", || world.message(&general, ts));
    // Divider and external image fallback preserved in text; markdown rendered; hosted images attached inline.
    assert!(msg.text.contains("───"), "divider should render as separator line: {}", msg.text);
    assert!(msg.text.contains("[image: External img]"), "unhosted external image must stay named, not fetched");
    assert!(!msg.text.contains("Open in Slack"), "supported video/markdown/divider blocks must not trigger undrawn fallback");

    // Hosted section accessory image attached inline (slack-edge.com).
    assert!(msg.attachments.iter().any(|a| a.name == "status badge" && a.file.kind == MediaKind::Image));

    // Video block mapped to Preview with link and hosted thumbnail.
    let vid = msg.previews.iter().find(|p| p.url == "https://example.com/demo").expect("video block preview");
    assert_eq!(vid.title, "Demo clip");
    assert_eq!(vid.site, "Vimeo");
    assert!(vid.image.is_some(), "hosted video thumbnail should be preserved");

    // Two separate stacked cards with author, title_link, fields, and hosted card image.
    let cards: Vec<_> = msg.all_cards().collect();
    assert_eq!(cards.len(), 2, "both attachments should become separate cards");
    assert_eq!(cards[0].author, "BuildBot");
    assert_eq!(cards[0].title, "Build #101");
    assert_eq!(cards[0].title_link, "https://ci.example.com/101");
    assert_eq!(cards[0].fields.len(), 2);
    assert!(cards[0].image.is_some(), "hosted card image_url should be preserved");
    assert_eq!(cards[1].author, "AlertBot");
    assert_eq!(cards[1].title, "Staging warning");
    assert_eq!(cards[1].fields.len(), 1);
}

#[test]
fn slack_leave_rename_archive_and_browse_archived_channels() {
    let world = World::start();
    world.ready();

    let general = alpha("C0GEN");
    let side = alpha("C0SIDE");
    assert!(world.account("T01ALPHA").can.archive, "Slack should advertise archive capability");

    // Leaving #general refuses with a clear human-readable message.
    let err = world.ask(Request::Leave { conversation: general.clone(), silent: false });
    match err {
        Response::Error { code: ErrorCode::Refused, detail } => {
            assert!(detail.to_lowercase().contains("general"), "expected clear cant_leave_general message, got: {detail}");
        }
        other => panic!("expected Refused for leaving #general, got {other:?}"),
    }
    assert!(world.conversation(&general).is_some(), "#general must remain in the tree");

    // Rename a channel: strips leading # and updates stored row.
    let renamed = world.ask(Request::ConversationUpdate {
        conversation: side.clone(),
        title: Some("#side-renamed".into()),
        topic: None,
        description: None,
    });
    assert_eq!(renamed, Response::Ok);
    let rename_calls = world.fake.calls(ALPHA, "conversations.rename");
    assert_eq!(rename_calls.len(), 1);
    assert_eq!(rename_calls[0].params["channel"], "C0SIDE");
    assert_eq!(rename_calls[0].params["name"], "side-renamed");
    assert_eq!(world.conversation(&side).unwrap().title, "#side-renamed");

    // Rename refusal surfaces clear message.
    let taken = world.ask(Request::ConversationUpdate {
        conversation: side.clone(),
        title: Some("taken".into()),
        topic: None,
        description: None,
    });
    match taken {
        Response::Error { code: ErrorCode::Refused, detail } => {
            assert!(detail.to_lowercase().contains("already exists"), "got: {detail}");
        }
        other => panic!("expected Refused for name_taken, got {other:?}"),
    }

    // Archiving #general refuses with cant_archive_general.
    let arch_gen = world.ask(Request::File {
        conversation: general.clone(),
        pinned: None,
        archived: Some(true),
        folder_add: None,
        folder_remove: None,
    });
    match arch_gen {
        Response::Error { code: ErrorCode::Refused, detail } => {
            assert!(detail.to_lowercase().contains("general"), "got: {detail}");
        }
        other => panic!("expected Refused for archiving #general, got {other:?}"),
    }

    // Archive and unarchive a channel.
    let arch = world.ask(Request::File {
        conversation: side.clone(),
        pinned: None,
        archived: Some(true),
        folder_add: None,
        folder_remove: None,
    });
    assert_eq!(arch, Response::Ok);
    assert!(world.fake.calls(ALPHA, "conversations.archive").iter().any(|c| c.params["channel"] == "C0SIDE"));
    let row = world.conversation(&side).unwrap();
    assert!(row.archived && row.read_only, "archived channel must be marked archived and read-only");

    let unarch = world.ask(Request::File {
        conversation: side.clone(),
        pinned: None,
        archived: Some(false),
        folder_add: None,
        folder_remove: None,
    });
    assert_eq!(unarch, Response::Ok);
    assert_eq!(world.fake.calls(ALPHA, "conversations.unarchive").len(), 1);
    let row = world.conversation(&side).unwrap();
    assert!(!row.archived && !row.read_only, "unarchived channel must clear archived and read-only");

    // Leave a regular channel calls conversations.leave and drops it from the tree.
    let left = world.ask(Request::Leave { conversation: side.clone(), silent: false });
    assert_eq!(left, Response::Ok);
    let leave_calls = world.fake.calls(ALPHA, "conversations.leave");
    assert!(leave_calls.iter().any(|c| c.params["channel"] == "C0SIDE"));
    world.until("left channel to leave the tree", || world.conversation(&side).is_none().then_some(()));

    // Channel browsing includes archived channels and previews them as read-only.
    let Response::BrowsedChannels { channels, .. } = world.ask(Request::BrowseChannels {
        space: alpha("T01ALPHA"),
        query: "old-proj".into(),
        cursor: None,
        limit: 50,
    }) else {
        panic!("expected BrowsedChannels");
    };
    assert_eq!(channels.len(), 1);
    assert_eq!(channels[0].name, "#old-proj");
    assert!(channels[0].archived, "browsed archived channel must report archived=true");

    let arch_key = alpha("C0ARCH");
    let Response::Conversation { conversation: preview } = world.ask(Request::PreviewChannel {
        conversation: arch_key,
    }) else {
        panic!("expected Conversation for archived channel preview");
    };
    assert!(preview.read_only && preview.archived, "previewed archived channel must be read-only and archived");
}

#[test]
fn slack_invite_and_kick_channel_members() {
    let world = World::start();
    world.ready();

    let rnd = alpha("C0RND");
    let side = alpha("C0SIDE");
    let general = alpha("C0GEN");
    let row = world.conversation(&rnd).unwrap();
    assert!(row.rights.add_members && row.rights.remove_members, "writable Slack channels must advertise add/remove member rights");
    let ro = world.conversation(&side).unwrap();
    assert!(!ro.rights.add_members && !ro.rights.remove_members, "read-only Slack channels must not advertise add/remove member rights");

    // Load the member list first so roster is active.
    let Response::Members { members, .. } = world.ask(Request::Members {
        conversation: rnd.clone(),
        offset: 0,
        limit: 50,
    }) else {
        panic!("expected Members");
    };
    let initial_count = members.len();

    // Invite people to the channel.
    let added = world.ask(Request::MembersAdd {
        conversation: rnd.clone(),
        people: vec!["U0NEW1".into(), "U0NEW2".into()],
        share_history: None,
    });
    assert_eq!(added, Response::Ok);
    let invites = world.fake.calls(ALPHA, "conversations.invite");
    assert_eq!(invites.len(), 1);
    assert_eq!(invites[0].params["channel"], "C0RND");
    assert_eq!(invites[0].params["users"], "U0NEW1,U0NEW2");

    // Roster reflects invited members immediately.
    let Response::Members { members: after_add, .. } = world.ask(Request::Members {
        conversation: rnd.clone(),
        offset: 0,
        limit: 50,
    }) else {
        panic!("expected Members after invite");
    };
    assert_eq!(after_add.len(), initial_count + 2);
    assert!(after_add.iter().any(|p| p.key.id == "U0NEW1"));
    assert!(after_add.iter().any(|p| p.key.id == "U0NEW2"));

    // Invite refusal: already_in_channel translated clearly.
    match world.ask(Request::MembersAdd {
        conversation: rnd.clone(),
        people: vec!["U0ALREADY".into()],
        share_history: None,
    }) {
        Response::Error { code: ErrorCode::Refused, detail } => {
            assert!(detail.to_lowercase().contains("already"), "got: {detail}");
        }
        other => panic!("expected Refused for already_in_channel, got {other:?}"),
    }

    // Kick a member from the channel.
    let kicked = world.ask(Request::MembersRemove {
        conversation: rnd.clone(),
        person: "U0NEW1".into(),
    });
    assert_eq!(kicked, Response::Ok);
    let kicks = world.fake.calls(ALPHA, "conversations.kick");
    assert_eq!(kicks.len(), 1);
    assert_eq!(kicks[0].params["channel"], "C0RND");
    assert_eq!(kicks[0].params["user"], "U0NEW1");

    // Roster drops the kicked member immediately.
    let Response::Members { members: after_kick, .. } = world.ask(Request::Members {
        conversation: rnd.clone(),
        offset: 0,
        limit: 50,
    }) else {
        panic!("expected Members after kick");
    };
    assert_eq!(after_kick.len(), initial_count + 1);
    assert!(!after_kick.iter().any(|p| p.key.id == "U0NEW1"));

    // Kick refusals: cant_kick_self, cant_kick_from_general, restricted_action.
    match world.ask(Request::MembersRemove {
        conversation: rnd.clone(),
        person: "U0ME".into(),
    }) {
        Response::Error { code: ErrorCode::Refused, detail } => {
            assert!(detail.to_lowercase().contains("yourself") || detail.to_lowercase().contains("leave"), "got: {detail}");
        }
        other => panic!("expected Refused for cant_kick_self, got {other:?}"),
    }
    match world.ask(Request::MembersRemove {
        conversation: general,
        person: "U0ANA".into(),
    }) {
        Response::Error { code: ErrorCode::Refused, detail } => {
            assert!(detail.to_lowercase().contains("general"), "got: {detail}");
        }
        other => panic!("expected Refused for cant_kick_from_general, got {other:?}"),
    }
    match world.ask(Request::MembersRemove {
        conversation: rnd,
        person: "U0RESTRICTED".into(),
    }) {
        Response::Error { code: ErrorCode::Refused, detail } => {
            assert!(detail.to_lowercase().contains("workspace"), "got: {detail}");
        }
        other => panic!("expected Refused for restricted_action, got {other:?}"),
    }
}

#[test]
fn slack_edit_channel_topic_and_description() {
    let world = World::start();
    world.ready();

    let rnd = alpha("C0RND");
    let side = alpha("C0SIDE");
    assert!(world.conversation(&rnd).unwrap().rights.edit_topic, "writable Slack channels must advertise edit_topic");
    assert!(!world.conversation(&side).unwrap().rights.edit_topic, "read-only Slack channels must not advertise edit_topic");

    // Set topic via ConversationUpdate -> conversations.setTopic, updating stored row immediately.
    let set_topic = world.ask(Request::ConversationUpdate {
        conversation: rnd.clone(),
        title: None,
        topic: Some("Ship Wave 4C".into()),
        description: None,
    });
    assert_eq!(set_topic, Response::Ok);
    let topic_calls = world.fake.calls(ALPHA, "conversations.setTopic");
    assert_eq!(topic_calls.len(), 1);
    assert_eq!(topic_calls[0].params["channel"], "C0RND");
    assert_eq!(topic_calls[0].params["topic"], "Ship Wave 4C");
    assert_eq!(world.conversation(&rnd).unwrap().topic, "Ship Wave 4C");

    // Set description via ConversationUpdate -> conversations.setPurpose without overwriting topic.
    let set_desc = world.ask(Request::ConversationUpdate {
        conversation: rnd.clone(),
        title: None,
        topic: None,
        description: Some("Random watercooler channel".into()),
    });
    assert_eq!(set_desc, Response::Ok);
    let purpose_calls = world.fake.calls(ALPHA, "conversations.setPurpose");
    assert_eq!(purpose_calls.len(), 1);
    assert_eq!(purpose_calls[0].params["channel"], "C0RND");
    assert_eq!(purpose_calls[0].params["purpose"], "Random watercooler channel");
    assert_eq!(world.conversation(&rnd).unwrap().topic, "Ship Wave 4C", "setting purpose must not clobber topic");

    // Refusals surface clear human-readable errors.
    match world.ask(Request::ConversationUpdate {
        conversation: rnd.clone(),
        title: None,
        topic: Some("FORBIDDEN".into()),
        description: None,
    }) {
        Response::Error { code: ErrorCode::Refused, detail } => {
            assert!(detail.to_lowercase().contains("workspace"), "got: {detail}");
        }
        other => panic!("expected Refused for restricted setTopic, got {other:?}"),
    }
    match world.ask(Request::ConversationUpdate {
        conversation: rnd.clone(),
        title: None,
        topic: None,
        description: Some("FORBIDDEN".into()),
    }) {
        Response::Error { code: ErrorCode::Refused, detail } => {
            assert!(detail.to_lowercase().contains("permission"), "got: {detail}");
        }
        other => panic!("expected Refused for not_authorized setPurpose, got {other:?}"),
    }
    match world.ask(Request::ConversationUpdate {
        conversation: rnd.clone(),
        title: None,
        topic: Some("x".repeat(251)),
        description: None,
    }) {
        Response::Error { code: ErrorCode::Refused, detail } => {
            assert!(detail.to_lowercase().contains("250") || detail.to_lowercase().contains("long"), "got: {detail}");
        }
        other => panic!("expected Refused for too_long topic, got {other:?}"),
    }

    // Live socket events: channel_topic updates row.topic; channel_purpose invalidates ConversationInfo cache.
    let info_before = world.fake.calls(ALPHA, "conversations.info").len();
    let _ = world.ask(Request::ConversationInfo { conversation: rnd.clone() });
    assert_eq!(world.fake.calls(ALPHA, "conversations.info").len(), info_before + 1);

    world.fake.push(ALPHA, json!({
        "type": "message",
        "subtype": "channel_topic",
        "channel": "C0RND",
        "user": "U0ANA",
        "topic": "Live socket topic",
        "text": "<@U0ANA> set the channel topic: Live socket topic",
        "ts": "1760000991.000100"
    }));
    world.until("channel_topic to update row", || {
        (world.conversation(&rnd)?.topic == "Live socket topic").then_some(())
    });

    world.fake.push(ALPHA, json!({
        "type": "message",
        "subtype": "channel_purpose",
        "channel": "C0RND",
        "user": "U0ANA",
        "purpose": "Live socket purpose",
        "text": "<@U0ANA> set the channel description: Live socket purpose",
        "ts": "1760000992.000100"
    }));
    world.until("channel_purpose message stored", || world.message(&rnd, "1760000992.000100"));
    // Because channel_purpose called info_stale, asking ConversationInfo re-fetches conversations.info!
    let _ = world.ask(Request::ConversationInfo { conversation: rnd.clone() });
    assert!(
        world.fake.calls(ALPHA, "conversations.info").len() >= info_before + 2,
        "channel_purpose should invalidate cached ConversationInfo"
    );
}

#[test]
fn slack_mark_unread_channel_and_thread() {
    let world = World::start();
    world.ready();

    let general = alpha("C0GEN");
    // Load #general history so messages are cached, then mark read to the newest.
    let msgs = world.until("general history loaded", || {
        let m = world.messages(&general);
        (m.len() >= 3).then_some(m)
    });
    let newest = msgs.last().unwrap().id.clone();
    let second_newest = msgs[msgs.len() - 2].id.clone();
    let third_newest = msgs[msgs.len() - 3].id.clone();
    assert_eq!(world.ask(Request::MarkRead { conversation: general.clone(), message_id: newest }), Response::Ok);
    world.until("mark_read conversations.mark sent", || {
        (!world.fake.calls(ALPHA, "conversations.mark").is_empty()).then_some(())
    });
    assert_eq!(world.conversation(&general).unwrap().unread, 0);

    // Mark unread from the second-newest message: Slack receives conversations.mark with the message BEFORE it (third_newest).
    let marks_before = world.fake.calls(ALPHA, "conversations.mark").len();
    assert_eq!(
        world.ask(Request::MarkUnread {
            conversation: general.clone(),
            message_id: second_newest,
        }),
        Response::Ok
    );
    let row = world.conversation(&general).unwrap();
    assert_eq!(row.unread, 2, "marking unread from 2nd-newest should show 2 unread immediately");
    assert_eq!(row.last_read.as_deref(), Some(third_newest.as_str()));

    let mark_call = world.until("conversations.mark for mark_unread", || {
        let calls = world.fake.calls(ALPHA, "conversations.mark");
        (calls.len() > marks_before).then(|| calls.last().unwrap().clone())
    });
    assert_eq!(mark_call.params["channel"], "C0GEN");
    assert_eq!(mark_call.params["ts"], third_newest);

    // Thread mark-unread: load thread replies, mark read, then mark unread from the newest reply.
    let thread = alpha(&format!("C0GEN:{ROOT}"));
    let tmsgs = world.until("thread replies loaded", || {
        let m = world.messages(&thread);
        (m.len() >= 2).then_some(m)
    });
    let t_newest = tmsgs.last().unwrap().id.clone();
    let t_prev = tmsgs[tmsgs.len() - 2].id.clone();
    assert_eq!(world.ask(Request::MarkRead { conversation: thread.clone(), message_id: t_newest.clone() }), Response::Ok);
    world.until("thread mark_read sent", || {
        (!world.fake.calls(ALPHA, "subscriptions.thread.mark").is_empty()).then_some(())
    });

    let tmarks_before = world.fake.calls(ALPHA, "subscriptions.thread.mark").len();
    assert_eq!(
        world.ask(Request::MarkUnread {
            conversation: thread.clone(),
            message_id: t_newest,
        }),
        Response::Ok
    );
    assert_eq!(world.conversation(&thread).unwrap().unread, 1);

    let tmark = world.until("subscriptions.thread.mark with read=0", || {
        let calls = world.fake.calls(ALPHA, "subscriptions.thread.mark");
        (calls.len() > tmarks_before).then(|| calls.last().unwrap().clone())
    });
    assert_eq!(tmark.params["channel"], "C0GEN");
    assert_eq!(tmark.params["thread_ts"], ROOT);
    assert_eq!(tmark.params["ts"], t_prev);
    assert_eq!(tmark.params["read"], "0");
}

#[test]
fn slack_pin_unpin_socket_events_and_pinned_files() {
    let world = World::start();
    world.ready();

    let general = alpha("C0GEN");
    let msgs = world.until("general history loaded", || {
        let m = world.messages(&general);
        (!m.is_empty()).then_some(m)
    });
    let target = msgs[0].id.clone();

    // ConversationInfo includes pinned count from pins.list.
    let Response::ConversationInfo { info } = world.ask(Request::ConversationInfo { conversation: general.clone() }) else {
        panic!("expected ConversationInfo");
    };
    assert_eq!(info.pinned, Some(2), "ConversationAbout.pinned should count pinned messages and files");

    // Pinned list returns both message pins and file pins with created_by and created preserved.
    let Response::Pinned { messages: pins, .. } = world.ask(Request::Pinned { conversation: general.clone() }) else {
        panic!("expected Pinned");
    };
    assert_eq!(pins.len(), 2, "expected message pin + file pin");
    let msg_pin = pins.iter().find(|m| m.text == "Release checklist lives in the wiki").expect("message pin");
    assert!(msg_pin.pinned);
    assert_eq!(msg_pin.pinned_by.as_deref(), Some("Ana"));
    assert_eq!(msg_pin.pinned_at, Some(1760000400));
    let file_pin = pins.iter().find(|m| m.text == "logo.png").expect("file pin");
    assert!(file_pin.pinned);
    assert_eq!(file_pin.pinned_by.as_deref(), Some("Ana"));
    assert_eq!(file_pin.pinned_at, Some(1760000300));

    // Pin and unpin a message via Request::Pin -> pins.add / pins.remove.
    assert_eq!(
        world.ask(Request::Pin {
            conversation: general.clone(),
            message_id: target.clone(),
            pinned: true,
            notify: false,
            me_only: false,
        }),
        Response::Ok
    );
    assert_eq!(world.fake.calls(ALPHA, "pins.add").len(), 1);
    assert!(world.message(&general, &target).unwrap().pinned);

    assert_eq!(
        world.ask(Request::Pin {
            conversation: general.clone(),
            message_id: target.clone(),
            pinned: false,
            notify: false,
            me_only: false,
        }),
        Response::Ok
    );
    assert_eq!(world.fake.calls(ALPHA, "pins.remove").len(), 1);
    assert!(!world.message(&general, &target).unwrap().pinned);

    // Permission refusal translates clearly.
    match world.ask(Request::Pin {
        conversation: general.clone(),
        message_id: "1760000000.999999".into(),
        pinned: true,
        notify: false,
        me_only: false,
    }) {
        Response::Error { code: ErrorCode::Refused, detail } => {
            assert!(detail.to_lowercase().contains("pin"), "got: {detail}");
        }
        other => panic!("expected Refused for permission_denied, got {other:?}"),
    }

    // Live socket events pin_added and pin_removed flip the stored message's pinned flag without reloading history.
    world.fake.push(ALPHA, json!({
        "type": "pin_added",
        "channel_id": "C0GEN",
        "user": "U0ANA",
        "item": {
            "type": "message",
            "channel": "C0GEN",
            "message": {"ts": target}
        }
    }));
    world.until("pin_added sets pinned=true", || {
        world.message(&general, &target)?.pinned.then_some(())
    });

    world.fake.push(ALPHA, json!({
        "type": "pin_removed",
        "channel_id": "C0GEN",
        "user": "U0ANA",
        "item": {
            "type": "message",
            "channel": "C0GEN",
            "message": {"ts": target}
        }
    }));
    world.until("pin_removed clears pinned=false", || {
        (!world.message(&general, &target)?.pinned).then_some(())
    });
}

#[test]
fn slack_share_forward_with_note_and_distinct_received_share() {
    let world = World::start();
    world.ready();
    let general = alpha("C0GEN");
    let dm = alpha("D0ANA");
    let thread = alpha(&format!("C0GEN:{ROOT}"));

    // Ensure history is loaded so the message exists locally.
    let _ = world.ask(Request::Messages { conversation: general.clone(), page: Page::Newest, limit: 20 });

    // Forward a message from #general to a DM and a thread with a note.
    let reply = world.ask(Request::Forward {
        from: general.clone(),
        message_ids: vec![ROOT.to_owned()],
        to: vec![dm.clone(), thread.clone()],
        note: "Please take a look".into(),
    });
    let Response::Forwarded { results } = reply else {
        panic!("expected Forwarded, got {reply:?}");
    };
    assert_eq!(results.len(), 2);
    assert!(results.iter().all(|r| r.ok), "results: {results:?}");

    let posts = world.fake.calls(ALPHA, "chat.postMessage");
    let dm_post = posts.iter().find(|c| c.params.get("channel").map(String::as_str) == Some("D0ANA")).expect("DM post");
    assert!(dm_post.params["text"].starts_with("Please take a look\n"), "got: {}", dm_post.params["text"]);
    assert!(dm_post.params["text"].contains("archives/C0GEN/p1760000200000200"), "got: {}", dm_post.params["text"]);
    assert_eq!(dm_post.params.get("unfurl_links").map(String::as_str), Some("true"));

    let thread_post = posts.iter().find(|c| c.params.get("channel").map(String::as_str) == Some("C0GEN")).expect("thread post");
    assert_eq!(thread_post.params.get("thread_ts").map(String::as_str), Some(ROOT));

    // Received `is_share` with BOTH forwarder note and forwarded text keeps them distinct.
    let ts = "1760000700.000700";
    world.fake.push(ALPHA, json!({
        "type": "message",
        "channel": "C0GEN",
        "user": "U0ANA",
        "text": "Check this out",
        "ts": ts,
        "event_ts": ts,
        "attachments": [{
            "is_share": true,
            "channel_name": "buying",
            "author_name": "Nia",
            "text": "The order shipped",
            "fallback": "The order shipped",
            "from_url": "https://alpha.slack.com/archives/C0BUY/p1760000100000100",
        }],
    }));
    let arrived = world.until("shared message with note", || world.message(&general, ts));
    assert_eq!(arrived.text, "Check this out");
    let shared = arrived.forwarded.as_ref().expect("forwarded metadata");
    assert_eq!(shared.from_title, "#buying");
    assert_eq!(shared.author, "Nia");
    assert_eq!(shared.text, "The order shipped");
    assert_eq!(shared.link, "https://alpha.slack.com/archives/C0BUY/p1760000100000100");
}

#[test]
fn slack_save_for_later_and_reminders() {
    let world = World::start();
    world.ready();

    let general = alpha("C0GEN");
    let msgs = world.until("general history loaded", || {
        let m = world.messages(&general);
        (!m.is_empty()).then_some(m)
    });
    let target = msgs[0].id.clone();

    // Save for later -> stars.add with channel + timestamp, flips message.starred = true.
    assert_eq!(
        world.ask(Request::StarMessage {
            conversation: general.clone(),
            message_id: target.clone(),
            starred: true,
        }),
        Response::Ok
    );
    assert!(
        world.fake.calls(ALPHA, "stars.add").iter().any(|c| {
            c.params.get("channel").map(String::as_str) == Some("C0GEN")
                && c.params.get("timestamp").map(String::as_str) == Some(target.as_str())
        }),
        "expected stars.add with channel and timestamp"
    );
    assert!(world.message(&general, &target).unwrap().starred);

    // Listing Later items fetches stars.list and returns saved messages.
    let Response::Pinned { messages: saved, .. } = world.ask(Request::StarredMessages {
        account: general.account(),
        conversation: None,
        limit: 50,
    }) else {
        panic!("expected Pinned response for StarredMessages");
    };
    assert!(!saved.is_empty(), "expected saved items from stars.list");
    assert!(saved.iter().all(|m| m.starred));

    // Remove from Later -> stars.remove with channel + timestamp, flips message.starred = false.
    assert_eq!(
        world.ask(Request::StarMessage {
            conversation: general.clone(),
            message_id: target.clone(),
            starred: false,
        }),
        Response::Ok
    );
    assert!(
        world.fake.calls(ALPHA, "stars.remove").iter().any(|c| {
            c.params.get("channel").map(String::as_str) == Some("C0GEN")
                && c.params.get("timestamp").map(String::as_str) == Some(target.as_str())
        }),
        "expected stars.remove with channel and timestamp"
    );
    assert!(!world.message(&general, &target).unwrap().starred);

    // A reminder on a message is chatd's own: Slack's retired reminder methods are not called.
    let future = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as i64 + 3600;
    assert_eq!(
        world.ask(Request::Remind {
            conversation: general.clone(),
            message_id: target.clone(),
            remind_at: Some(future),
        }),
        Response::Ok
    );
    let Response::Reminders { reminders, .. } = world.ask(Request::Reminders { conversation: general.clone() }) else {
        panic!("expected Reminders");
    };
    assert_eq!(reminders.len(), 1, "the reminder is kept by chatd: {reminders:?}");

    // Cancelling it forgets it here.
    assert_eq!(
        world.ask(Request::Remind {
            conversation: general.clone(),
            message_id: target.clone(),
            remind_at: None,
        }),
        Response::Ok
    );
    assert!(world.fake.calls(ALPHA, "reminders.add").is_empty() && world.fake.calls(ALPHA, "reminders.delete").is_empty());
}

#[test]
fn slack_permalinks_and_in_app_link_resolution() {
    let world = World::start();
    world.ready();

    let general = alpha("C0GEN");
    let msgs = world.until("general history loaded", || {
        let m = world.messages(&general);
        (!m.is_empty()).then_some(m)
    });
    let root = msgs.iter().find(|m| m.id == ROOT).expect("root message");
    assert!(
        root.permalink.ends_with("/archives/C0GEN/p1760000200000200"),
        "expected HTTPS channel permalink, got: {}",
        root.permalink
    );
    assert!(!root.permalink.starts_with("slack://"));

    // Thread reply carries `?thread_ts=...&cid=...`.
    let thread = alpha(&format!("C0GEN:{ROOT}"));
    let reply_ts = "1760000250.000250";
    world.fake.push(ALPHA, json!({
        "type": "message",
        "channel": "C0GEN",
        "user": "U0ANA",
        "text": "Thread reply",
        "ts": reply_ts,
        "thread_ts": ROOT,
        "event_ts": reply_ts,
    }));
    let reply = world.until("thread reply stored", || world.message(&thread, reply_ts));
    assert!(
        reply.permalink.ends_with(&format!("/archives/C0GEN/p1760000250000250?thread_ts={ROOT}&cid=C0GEN")),
        "expected thread permalink, got: {}",
        reply.permalink
    );

    // Resolving an HTTPS Slack archive link for a matching workspace jumps in-app.
    let Response::Resolved { conversation, message_id, .. } = world.ask(Request::Resolve {
        url: "https://alpha.slack.com/archives/C0GEN/p1760000200000200".into(),
    }) else {
        panic!("expected Resolved");
    };
    assert_eq!(conversation, Some(general.clone()));
    assert_eq!(message_id.as_deref(), Some(ROOT));

    // Resolving a thread reply link prefers the thread conversation when cached.
    let Response::Resolved { conversation: t_conv, message_id: t_mid, .. } = world.ask(Request::Resolve {
        url: format!("https://alpha.slack.com/archives/C0GEN/p1760000250000250?thread_ts={ROOT}&cid=C0GEN"),
    }) else {
        panic!("expected Resolved for thread");
    };
    assert_eq!(t_conv, Some(thread.clone()));
    assert_eq!(t_mid.as_deref(), Some(reply_ts));

    // A huddle address names a conversation by its workspace and channel: the same jump in-app,
    // to the conversation and not to a message.
    let Response::Resolved { conversation: huddle, message_id: huddle_message, .. } = world.ask(Request::Resolve {
        url: "https://app.slack.com/huddle/T01ALPHA/C0GEN".into(),
    }) else {
        panic!("expected Resolved");
    };
    assert_eq!(huddle, Some(general.clone()));
    assert_eq!(huddle_message, None);
    // One of another workspace names none of ours, as an archive address of one does not.
    let Response::Resolved { conversation: other_huddle, .. } = world.ask(Request::Resolve {
        url: "https://app.slack.com/huddle/T02BETA/C0GEN".into(),
    }) else {
        panic!("expected Resolved");
    };
    assert_eq!(other_huddle, None);

    // A link for a different workspace does not hijack our workspace's channel.
    let Response::Resolved { conversation: other_conv, .. } = world.ask(Request::Resolve {
        url: "https://unrelated-workspace.slack.com/archives/C0GEN/p1760000200000200".into(),
    }) else {
        panic!("expected Resolved");
    };
    assert_eq!(other_conv, None);
}

#[test]
fn slack_notification_prefs_keywords_and_live_pref_change() {
    let world = World::start();
    world.ready();

    let general = alpha("C0GEN");
    // Live pref_change for `all_notifications_prefs`: C0GEN -> mentions_dms + suppress_at_channel.
    world.fake.push(ALPHA, json!({
        "type": "pref_change",
        "name": "all_notifications_prefs",
        "value": json!({
            "global": {"desktop": "all"},
            "channels": {
                "C0GEN": {
                    "desktop": "mentions_dms",
                    "muted": false,
                    "suppress_at_channel": true
                }
            }
        }).to_string()
    }));
    // Live pref_change for `highlight_words`.
    world.fake.push(ALPHA, json!({
        "type": "pref_change",
        "name": "highlight_words",
        "value": "deploy, incident"
    }));

    // Details pane surfaces Mentions level for C0GEN.
    world.until("C0GEN notify becomes Mentions", || {
        let Response::ConversationInfo { info } = world.ask(Request::ConversationInfo { conversation: general.clone() }) else {
            return None;
        };
        (info.notify == protocol::Notify::Mentions).then_some(())
    });

    // @channel broadcast is suppressed because suppress_at_channel is true.
    let ts_bc = "1760000801.000801";
    world.fake.push(ALPHA, json!({
        "type": "message",
        "channel": "C0GEN",
        "user": "U0ANA",
        "text": "<!channel> heads up",
        "ts": ts_bc,
        "event_ts": ts_bc,
    }));
    let bc = world.until("broadcast message stored", || world.message(&general, ts_bc));
    assert!(!bc.mentions_me, "suppress_at_channel should suppress @channel mention");

    // Keyword match (case-insensitive word boundary) triggers mentions_me.
    let ts_kw = "1760000802.000802";
    world.fake.push(ALPHA, json!({
        "type": "message",
        "channel": "C0GEN",
        "user": "U0ANA",
        "text": "Ready to DEPLOY now!",
        "ts": ts_kw,
        "event_ts": ts_kw,
    }));
    let kw = world.until("keyword message stored", || world.message(&general, ts_kw));
    assert!(kw.mentions_me, "highlight_words match should set mentions_me");

    // Substring match without word boundary does NOT trigger mentions_me.
    let ts_non = "1760000803.000803";
    world.fake.push(ALPHA, json!({
        "type": "message",
        "channel": "C0GEN",
        "user": "U0ANA",
        "text": "deployment finished cleanly",
        "ts": ts_non,
        "event_ts": ts_non,
    }));
    let non = world.until("non-boundary message stored", || world.message(&general, ts_non));
    assert!(!non.mentions_me, "substring without word boundary should not set mentions_me");
}

#[test]
fn slack_rich_status_emoji_expiration_and_custom_emoji_read() {
    let world = World::start();
    world.ready();

    let account = alpha("C0GEN").account();
    let expiry = 1_900_000_000_i64;

    // Set status with emoji and clear-after expiration -> sent to users.profile.set.
    assert_eq!(
        world.ask(Request::SetPresence {
            account: account.clone(),
            presence: Presence::Online,
            status: Some("Vacation".into()),
            status_emoji: Some("🌴".into()),
            clear_at: Some(expiry),
        }),
        Response::Ok
    );
    let set_call = world.fake.calls(ALPHA, "users.profile.set").pop().expect("users.profile.set call");
    let sent_profile: Value = serde_json::from_str(&set_call.params["profile"]).unwrap();
    assert_eq!(sent_profile["status_text"], "Vacation");
    assert_eq!(sent_profile["status_emoji"], ":palm_tree:");
    assert_eq!(sent_profile["status_expiration"], expiry);

    // Updating only text (status_emoji: None) preserves existing emoji instead of clearing it.
    assert_eq!(
        world.ask(Request::SetPresence {
            account: account.clone(),
            presence: Presence::Online,
            status: Some("Still on vacation".into()),
            status_emoji: None,
            clear_at: Some(expiry),
        }),
        Response::Ok
    );
    let set_call2 = world.fake.calls(ALPHA, "users.profile.set").pop().expect("second users.profile.set");
    let sent_profile2: Value = serde_json::from_str(&set_call2.params["profile"]).unwrap();
    assert_eq!(sent_profile2["status_text"], "Still on vacation");
    assert_eq!(sent_profile2["status_emoji"], ":palm_tree:");
    assert_eq!(sent_profile2["status_expiration"], expiry);

    // Clearing status clears text, emoji, and expiration.
    assert_eq!(
        world.ask(Request::SetPresence {
            account: account.clone(),
            presence: Presence::Online,
            status: Some(String::new()),
            status_emoji: Some(String::new()),
            clear_at: None,
        }),
        Response::Ok
    );
    let clear_call = world.fake.calls(ALPHA, "users.profile.set").pop().expect("clear users.profile.set");
    let cleared: Value = serde_json::from_str(&clear_call.params["profile"]).unwrap();
    assert_eq!(cleared["status_text"], "");
    assert_eq!(cleared["status_emoji"], "");
    assert_eq!(cleared["status_expiration"], 0);

    // Reading another user's custom emoji status preserves `:custom_name:`.
    world.fake.push(ALPHA, json!({
        "type": "user_status_changed",
        "user": {
            "id": "U0ANA",
            "name": "ana",
            "profile": {
                "display_name": "Ana",
                "status_text": "Deploying",
                "status_emoji": ":partyparrot:",
                "status_expiration": expiry
            }
        }
    }));
    world.until("custom emoji status preserved on U0ANA", || {
        let Response::People { people, .. } = world.ask(Request::People {
            network: Some(Network::Slack),
            relation: None,
            query: Some("Ana".into()),
            offset: 0,
            limit: 10,
        }) else {
            return None;
        };
        let ana = people.into_iter().find(|p| p.key.id == "U0ANA")?;
        (ana.emoji == ":partyparrot:" && ana.status.contains("Deploying")).then_some(())
    });
}

#[test]
fn slack_canvases_and_lists_render_structured_cards_without_file_chips() {
    let world = World::start();
    world.ready();

    let general = alpha("C0GEN");

    // 1. Canvas file (`filetype: "quip"`) with HTML preview & sections -> Message::card, no file chip, no raw HTML.
    let ts_canvas = "1760000901.000901";
    world.fake.push(ALPHA, json!({
        "type": "message",
        "channel": "C0GEN",
        "user": "U0ANA",
        "text": "",
        "ts": ts_canvas,
        "event_ts": ts_canvas,
        "files": [{
            "id": "F0CANVAS1",
            "name": "Q4 Launch Plan",
            "title": "Q4 Launch Plan",
            "filetype": "quip",
            "mimetype": "application/vnd.slack-docs",
            "user": "U0ANA",
            "permalink": "https://acme.slack.com/docs/T01ALPHA/F0CANVAS1",
            "url_private": "https://files.slack.com/files-pri/T01ALPHA-F0CANVAS1/canvas",
            "preview": "<h1>Overview</h1><p>Ship &amp; verify all items.</p><ul><li><input type=\"checkbox\" checked>Build</li><li><input type=\"checkbox\">Deploy</li></ul>",
            "sections": [
                {"heading": "Goals", "content": "<p>Zero downtime</p>"}
            ]
        }]
    }));
    let canvas_msg = world.until("canvas message stored", || world.message(&general, ts_canvas));
    assert!(canvas_msg.attachments.is_empty(), "canvas must not render as a bare file chip");
    assert_eq!(canvas_msg.kind, MessageKind::Normal);
    let card = canvas_msg.card.as_deref().expect("canvas card");
    assert_eq!(card.title, "Q4 Launch Plan");
    assert_eq!(card.title_link, "https://acme.slack.com/docs/T01ALPHA/F0CANVAS1");
    assert_eq!(card.footer, "Open in Slack");
    assert!(card.author.starts_with("Slack Canvas"), "author: {}", card.author);
    assert!(card.text.contains("Overview") && card.text.contains("Ship & verify"), "text: {}", card.text);
    assert!(card.text.contains("☑ Build") && card.text.contains("☐ Deploy"), "checklist text: {}", card.text);
    assert!(!card.text.contains("<h1>") && !card.text.contains("<p>"), "must strip raw HTML: {}", card.text);
    assert_eq!(card.fields, vec![("Goals".to_owned(), "Zero downtime".to_owned())]);

    // 2. Canvas with no preview falls back cleanly (never blank, never file chip).
    let ts_empty_canvas = "1760000902.000902";
    world.fake.push(ALPHA, json!({
        "type": "message",
        "channel": "C0GEN",
        "user": "U0ANA",
        "text": "",
        "ts": ts_empty_canvas,
        "event_ts": ts_empty_canvas,
        "files": [{
            "id": "F0CANVAS2",
            "title": "Huddle Notes",
            "filetype": "canvas",
            "permalink": "https://acme.slack.com/docs/T01ALPHA/F0CANVAS2"
        }]
    }));
    let empty_canvas = world.until("minimal canvas stored", || world.message(&general, ts_empty_canvas));
    assert!(empty_canvas.attachments.is_empty());
    let fallback_card = empty_canvas.card.as_deref().expect("fallback canvas card");
    assert_eq!(fallback_card.title, "Huddle Notes");
    assert!(!fallback_card.text.is_empty(), "fallback canvas card must not be blank");
    assert_eq!(fallback_card.footer, "Open in Slack");

    // 3. List file (`filetype: "list"`) with schema and items -> structured Card, no file chip.
    let ts_list = "1760000903.000903";
    world.fake.push(ALPHA, json!({
        "type": "message",
        "channel": "C0GEN",
        "user": "U0BEN",
        "text": "",
        "ts": ts_list,
        "event_ts": ts_list,
        "files": [{
            "id": "F0LIST1",
            "title": "Release Tracker",
            "filetype": "list",
            "mimetype": "application/vnd.slack-list",
            "permalink": "https://acme.slack.com/lists/T01ALPHA/F0LIST1",
            "list_metadata": {
                "description": "<b>Wave 6B</b> tasks",
                "schema": [{"name": "Task"}, {"name": "Status"}, {"name": "Assignee"}],
                "items": [
                    {"title": "Canvas reader", "status": "Done", "assignee": "U0ANA", "due_date": "2026-11-22"},
                    {"title": "GIF picker", "status": "In progress", "assignee": "U0BEN"}
                ]
            }
        }]
    }));
    let list_msg = world.until("list message stored", || world.message(&general, ts_list));
    assert!(list_msg.attachments.is_empty(), "list must not render as a bare file chip");
    let list_card = list_msg.card.as_deref().expect("list card");
    assert_eq!(list_card.title, "Release Tracker");
    assert_eq!(list_card.title_link, "https://acme.slack.com/lists/T01ALPHA/F0LIST1");
    assert!(list_card.author.starts_with("Slack List"), "author: {}", list_card.author);
    assert!(list_card.text.contains("Wave 6B tasks") && !list_card.text.contains("<b>"));
    assert!(list_card.text.contains("Columns: Task, Status, Assignee"));
    assert_eq!(list_card.fields.len(), 2);
    assert_eq!(list_card.fields[0].0, "Canvas reader");
    assert!(list_card.fields[0].1.contains("Done") && list_card.fields[0].1.contains("Due 2026-11-22"));
    assert_eq!(list_card.footer, "Open in Slack");

    // 4. Channel canvas from conversations.info (`properties.canvas`) appears in ConversationInfo::bookmarks.
    let random = alpha("C0RND");
    let Response::ConversationInfo { info } = world.ask(Request::ConversationInfo { conversation: random }) else {
        panic!("expected ConversationInfo for C0RND");
    };
    let canvas_bm = info
        .bookmarks
        .iter()
        .find(|b| b.kind == protocol::BookmarkKind::Canvas && b.id == "F0CHANCANVAS")
        .expect("channel canvas surfaced in bookmarks");
    assert_eq!(canvas_bm.title, "Channel canvas");
    assert!(canvas_bm.link.contains("F0CHANCANVAS"));
}

#[test]
fn slack_create_channel_and_start_group_dm() {
    let world = World::start();
    world.ready();

    // Workspace advertises can_create_channels and groups capability (up to 8).
    let space = Key { network: Network::Slack, account: "T01ALPHA".into(), id: "T01ALPHA".into() };
    let Response::Spaces { spaces } = world.ask(Request::Spaces { network: Some(Network::Slack) }) else {
        panic!("expected Spaces");
    };
    assert!(
        spaces.iter().any(|s| s.key == space && s.can_create_channels),
        "Slack workspace should advertise can_create_channels"
    );
    assert_eq!(world.account("T01ALPHA").can.groups, 8);

    // 1. Create a public channel.
    let Response::Conversation { conversation: pub_chan } = world.ask(Request::CreateChannel {
        space: space.clone(),
        name: "launch-ops".into(),
        kind: ConversationKind::Channel,
        private: false,
        group: None,
        description: None,
        username: None,
    }) else {
        panic!("expected Conversation for public CreateChannel");
    };
    assert_eq!(pub_chan.key.id, "C0PUBNEW");
    assert_eq!(pub_chan.title, "#launch-ops");
    assert!(!pub_chan.private);
    assert!(pub_chan.joined);

    // 2. Create a private channel.
    let Response::Conversation { conversation: priv_chan } = world.ask(Request::CreateChannel {
        space: space.clone(),
        name: "secret-plan".into(),
        kind: ConversationKind::Channel,
        private: true,
        group: None,
        description: None,
        username: None,
    }) else {
        panic!("expected Conversation for private CreateChannel");
    };
    assert_eq!(priv_chan.key.id, "C0PRIVNEW");
    assert_eq!(priv_chan.title, "#secret-plan");
    assert!(priv_chan.private);
    let create_calls = world.fake.calls(ALPHA, "conversations.create");
    assert_eq!(create_calls.len(), 2);
    assert_eq!(create_calls[0].params.get("is_private").map(String::as_str), Some("false"));
    assert_eq!(create_calls[1].params.get("is_private").map(String::as_str), Some("true"));

    // 3. Invalid channel name surfaces clear Slack naming rules in words.
    match world.ask(Request::CreateChannel {
        space: space.clone(),
        name: "Bad Name".into(),
        kind: ConversationKind::Channel,
        private: false,
        group: None,
        description: None,
        username: None,
    }) {
        Response::Error { code: ErrorCode::Refused, detail } => {
            assert!(detail.to_lowercase().contains("lowercase"), "got: {detail}");
        }
        other => panic!("expected Refused for invalid channel name, got {other:?}"),
    }

    // 4. Start a multi-person group DM with two other people (3-person DM including me).
    let Response::Conversation { conversation: mpim } = world.ask(Request::StartGroup {
        account: space.account(),
        people: vec![alpha("U0ANA"), alpha("U0BEN")],
        title: None,
    }) else {
        panic!("expected Conversation for StartGroup");
    };
    assert_eq!(mpim.key.id, "G0MPIMNEW");
    assert_eq!(mpim.kind, ConversationKind::Group);
    assert!(mpim.private);
    assert!(mpim.title.contains("ana") && mpim.title.contains("ben"), "mpim title: {}", mpim.title);
    let open_calls = world.fake.calls(ALPHA, "conversations.open");
    assert!(
        open_calls.iter().any(|c| c.params.get("users").map(String::as_str) == Some("U0ANA,U0BEN")),
        "expected comma-separated users in conversations.open: {open_calls:?}"
    );

    // 5. When workspace restricts channel creation (`restricted_action`), Space hides can_create_channels.
    world.fake.refusing.lock().unwrap().insert("conversations.create".into(), "restricted_action".into());
    match world.ask(Request::CreateChannel {
        space: space.clone(),
        name: "blocked-chan".into(),
        kind: ConversationKind::Channel,
        private: false,
        group: None,
        description: None,
        username: None,
    }) {
        Response::Error { code: ErrorCode::Refused, .. } => {}
        other => panic!("expected Refused for restricted_action, got {other:?}"),
    }
    let Response::Spaces { spaces: updated_spaces } = world.ask(Request::Spaces { network: Some(Network::Slack) }) else {
        panic!("expected Spaces");
    };
    assert!(
        !updated_spaces.iter().find(|s| s.key == space).unwrap().can_create_channels,
        "restricted_action should clear can_create_channels on the Space"
    );
}

#[test]
fn slack_snippets_workspace_files_delete_and_external_files() {
    let world = World::start();
    world.ready();
    let general = alpha("C0GEN");
    let account = general.account();
    assert!(world.account("T01ALPHA").can.manage_files);

    // 1. Incoming Slack snippet renders inline as a `Style::CodeBlock { language: "rust" }` plus hosted file attachment.
    let ts_snip = "1760000951.000951";
    world.fake.push(
        ALPHA,
        json!({
            "type": "message",
            "channel": "C0GEN",
            "user": "U0ANA",
            "text": "",
            "ts": ts_snip,
            "event_ts": ts_snip,
            "files": [{
                "id": "F0SNIPIN",
                "name": "main.rs",
                "title": "Startup snippet",
                "mimetype": "text/plain",
                "filetype": "rust",
                "mode": "snippet",
                "size": 240,
                "lines": 15,
                "lines_more": 12,
                "preview": "fn main() {\n    println!(\"hello\");\n}",
                "url_private": format!("{}/files-pri/T01ALPHA-F0SNIPIN/main.rs", world.fake.base),
                "permalink": "https://acme.slack.com/files/U0ANA/F0SNIPIN/main.rs"
            }]
        }),
    );
    let snip_msg = world.until("snippet message stored", || world.message(&general, ts_snip));
    assert!(snip_msg.text.contains("Startup snippet"));
    assert!(snip_msg.text.contains("fn main()"));
    assert!(snip_msg.text.contains("12 more lines"));
    assert!(
        snip_msg.spans.iter().any(|s| matches!(&s.style, Style::CodeBlock { language } if language == "rust")),
        "snippet should carry Style::CodeBlock with language=rust: {:?}",
        snip_msg.spans
    );
    assert_eq!(snip_msg.attachments.len(), 1, "full snippet file stays downloadable");

    // 2. Externally hosted file (`mode == "external"`, Google Drive) renders a structured Card with open link and NO blob fetch.
    let ts_ext = "1760000952.000952";
    world.fake.push(
        ALPHA,
        json!({
            "type": "message",
            "channel": "C0GEN",
            "user": "U0BEN",
            "text": "",
            "ts": ts_ext,
            "event_ts": ts_ext,
            "files": [{
                "id": "F0DRIVE1",
                "name": "Architecture Doc",
                "title": "Architecture Doc",
                "filetype": "gdoc",
                "pretty_type": "GSuite Document",
                "mode": "external",
                "is_external": true,
                "external_type": "gdrive",
                "url_private": "https://docs.google.com/document/d/xyz/edit",
                "permalink": "https://acme.slack.com/files/U0BEN/F0DRIVE1/arch"
            }]
        }),
    );
    let ext_msg = world.until("external file message stored", || world.message(&general, ts_ext));
    assert!(ext_msg.attachments.is_empty(), "external file must not register a Slack blob attachment");
    let ext_card = ext_msg.card.as_deref().expect("external file card");
    assert_eq!(ext_card.author, "Google Drive");
    assert_eq!(ext_card.title, "Architecture Doc");
    assert_eq!(ext_card.title_link, "https://docs.google.com/document/d/xyz/edit");
    assert_eq!(ext_card.footer, "Open in Google Drive");
    assert!(ext_card.text.contains("GSuite Document"));

    // 3. Creating a snippet passes `snippet_type` to `files.getUploadURLExternal`.
    let files_dir = world.dir.with_extension("files");
    std::fs::create_dir_all(&files_dir).unwrap();
    let tmp_snippet = files_dir.join("hello.py");
    std::fs::write(&tmp_snippet, b"print('hi')\n").unwrap();
    let with = protocol::Outgoing {
        files: vec![protocol::OutgoingFile {
            path: tmp_snippet.to_string_lossy().into_owned(),
            name: "hello.py".into(),
            ..Default::default()
        }],
        snippet_type: Some("python".into()),
        ..Default::default()
    };
    assert!(matches!(
        world.ask(Request::Send {
            conversation: general.clone(),
            client_id: "5671".into(),
            text: "quick script".into(),
            reply_to: None,
            with,
        }),
        Response::Sent { .. }
    ));
    let up_call = world.until("snippet upload requested", || {
        world.fake.calls(ALPHA, "files.getUploadURLExternal").into_iter().last()
    });
    assert_eq!(up_call.params.get("snippet_type").map(String::as_str), Some("python"));

    // 4. Paged workspace-wide `AccountFiles` lists hosted + external files without walking all pages at once.
    let Response::AccountFiles { items: page1, cursor: next1, more: more1 } = world.ask(Request::AccountFiles {
        account: account.clone(),
        query: String::new(),
        kind: None,
        cursor: None,
        limit: 25,
    }) else {
        panic!("expected AccountFiles page 1");
    };
    assert!(more1);
    assert_eq!(next1.as_deref(), Some("2"));
    assert_eq!(page1.len(), 2);
    assert_eq!(page1[0].message_id, "F0SNIP1");
    assert!(page1[0].attachment.is_some());
    assert_eq!(page1[1].message_id, "F0EXT1");
    assert!(page1[1].attachment.is_none());
    assert_eq!(page1[1].url, "https://docs.google.com/document/d/abc123/edit");

    let Response::AccountFiles { items: page2, cursor: next2, more: more2 } = world.ask(Request::AccountFiles {
        account: account.clone(),
        query: String::new(),
        kind: None,
        cursor: next1,
        limit: 25,
    }) else {
        panic!("expected AccountFiles page 2");
    };
    assert!(!more2 && next2.is_none());
    assert_eq!(page2.len(), 1);
    assert_eq!(page2[0].message_id, "F0PAGE2");

    // 5. `DeleteFile` deletes own file via `files.delete` and refuses cleanly on `cant_delete_file`.
    assert_eq!(
        world.ask(Request::DeleteFile { account: account.clone(), file_id: "F0SNIP1".into() }),
        Response::Ok
    );
    assert_eq!(
        world.fake.calls(ALPHA, "files.delete").last().and_then(|c| c.params.get("file")).map(String::as_str),
        Some("F0SNIP1")
    );
    match world.ask(Request::DeleteFile { account, file_id: "F0OTHER".into() }) {
        Response::Error { code: ErrorCode::Refused, detail } => {
            assert!(detail.contains("delete this file"), "unexpected refusal: {detail}");
        }
        other => panic!("expected Refused for cant_delete_file, got {other:?}"),
    }
}

#[test]
fn slack_gif_picker_catalog_and_send() {
    let world = World::start();
    world.ready();
    let general = alpha("C0GEN");
    let account = general.account();
    world.general();

    let can = world.account("T01ALPHA").can;
    assert!(can.gifs && !can.stickers);

    // 1. Trending GIFs catalog (`query: ""`).
    let Response::Catalog { items: trending, cursor } = world.ask(Request::Catalog { refresh: false,
        account: account.clone(),
        kind: protocol::CatalogKind::Gifs,
        space: None,
        query: String::new(),
        cursor: None,
    }) else {
        panic!("expected trending GIF catalog");
    };
    assert_eq!(trending.len(), 2);
    assert_eq!(trending[0].id, "https://media.giphy.com/media/partyparrot/giphy.gif");
    assert_eq!(trending[0].pack, "Trending");
    assert!(trending[0].animated);
    assert_eq!(trending[0].file.as_ref().map(|f| (f.kind, f.width, f.height)), Some((MediaKind::Image, 320, 240)));
    assert_eq!(cursor.as_deref(), Some("gif-page-2"));

    // 2. Search GIFs (`query: "celebrate"`).
    let Response::Catalog { items: hits, cursor: next } = world.ask(Request::Catalog { refresh: false,
        account: account.clone(),
        kind: protocol::CatalogKind::Gifs,
        space: None,
        query: "celebrate".into(),
        cursor: None,
    }) else {
        panic!("expected search GIF catalog");
    };
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].id, "https://media.giphy.com/media/celebrate/giphy.gif");
    assert_eq!(next, None);
    let search_call = world.fake.calls(ALPHA, "gifs.search").pop().expect("gifs.search called");
    assert_eq!(search_call.params.get("q").map(String::as_str), Some("celebrate"));

    // 3. Sending a picked GIF posts its URL with unfurling left enabled (even if suppress_embeds was set).
    let gif_url = hits[0].id.clone();
    let with = protocol::Outgoing {
        pick: Some(protocol::Pick {
            kind: protocol::CatalogKind::Gifs,
            id: gif_url.clone(),
        }),
        suppress_embeds: true,
        ..Default::default()
    };
    assert!(matches!(
        world.ask(Request::Send {
            conversation: general.clone(),
            client_id: "5691".into(),
            text: "woohoo".into(),
            reply_to: None,
            with,
        }),
        Response::Sent { .. }
    ));
    let post = world.until("GIF post sent to Slack", || {
        world
            .fake
            .calls(ALPHA, "chat.postMessage")
            .into_iter()
            .find(|c| c.params.get("text").is_some_and(|t| t.contains(&gif_url)))
    });
    assert_eq!(post.params.get("text").map(String::as_str), Some(format!("woohoo\n{gif_url}").as_str()));
    assert_eq!(post.params.get("unfurl_links"), None, "picked GIFs must not suppress unfurling");

    // 4. Stickers remain cleanly refused.
    let sticker = protocol::Outgoing {
        pick: Some(protocol::Pick {
            kind: protocol::CatalogKind::Stickers,
            id: "sticker-1".into(),
        }),
        ..Default::default()
    };
    assert!(matches!(
        world.ask(Request::Send {
            conversation: general.clone(),
            client_id: "5692".into(),
            text: String::new(),
            reply_to: None,
            with: sticker,
        }),
        Response::Sent { .. }
    ));
    let failed = world.until("sticker send failed", || {
        world.messages(&general).into_iter().find(|m| {
            m.client_id.as_deref() == Some("5692")
                && matches!(&m.state, SendState::Failed { reason } if reason.contains("no stickers"))
        })
    });
    assert!(matches!(failed.state, SendState::Failed { .. }));
}

#[test]
fn slack_block_kit_interactive_controls_and_actions() {
    let world = World::start();
    world.ready();
    let general = alpha("C0GEN");
    world.general();

    let ts = "1760000980.000980";
    world.fake.push(
        ALPHA,
        json!({
            "type": "message",
            "subtype": "bot_message",
            "bot_id": "B0DEP",
            "app_id": "A0DEPLOY",
            "username": "Deploy Bot",
            "channel": "C0GEN",
            "text": "Release v2.1 ready",
            "ts": ts,
            "event_ts": ts,
            "blocks": [
                {
                    "type": "section",
                    "block_id": "sec1",
                    "text": {"type": "mrkdwn", "text": "*Release v2.1* ready for approval"},
                    "accessory": {
                        "type": "overflow",
                        "action_id": "more_opts",
                        "options": [
                            {"text": {"type": "plain_text", "text": "View logs"}, "value": "logs"},
                            {"text": {"type": "plain_text", "text": "Rollback"}, "value": "rollback"}
                        ]
                    }
                },
                {
                    "type": "actions",
                    "block_id": "act1",
                    "elements": [
                        {
                            "type": "button",
                            "action_id": "approve_btn",
                            "text": {"type": "plain_text", "text": "Approve"},
                            "style": "primary",
                            "value": "rel-2.1",
                            "confirm": {
                                "title": {"type": "plain_text", "text": "Ship release?"},
                                "text": {"type": "mrkdwn", "text": "Deploy v2.1 to production."},
                                "confirm": {"type": "plain_text", "text": "Ship it"},
                                "deny": {"type": "plain_text", "text": "Cancel"}
                            }
                        },
                        {
                            "type": "button",
                            "action_id": "open_pr",
                            "text": {"type": "plain_text", "text": "Open PR"},
                            "url": "https://example.com/pr/42"
                        },
                        {
                            "type": "static_select",
                            "action_id": "env_pick",
                            "placeholder": {"type": "plain_text", "text": "Environment"},
                            "initial_option": {"text": {"type": "plain_text", "text": "Staging"}, "value": "staging"},
                            "options": [
                                {"text": {"type": "plain_text", "text": "Staging"}, "value": "staging"},
                                {"text": {"type": "plain_text", "text": "Production"}, "value": "prod"}
                            ]
                        },
                        {
                            "type": "datepicker",
                            "action_id": "ship_date",
                            "initial_date": "2026-12-01",
                            "placeholder": {"type": "plain_text", "text": "Ship date"}
                        },
                        {
                            "type": "timepicker",
                            "action_id": "ship_time",
                            "initial_time": "14:30"
                        },
                        {
                            "type": "checkboxes",
                            "action_id": "checks",
                            "initial_options": [{"text": {"type": "plain_text", "text": "Notify team"}, "value": "notify"}],
                            "options": [
                                {"text": {"type": "plain_text", "text": "Notify team"}, "value": "notify"},
                                {"text": {"type": "plain_text", "text": "Tag release"}, "value": "tag"}
                            ]
                        },
                        {
                            "type": "radio_buttons",
                            "action_id": "strategy",
                            "initial_option": {"text": {"type": "plain_text", "text": "Canary"}, "value": "canary"},
                            "options": [
                                {"text": {"type": "plain_text", "text": "Canary"}, "value": "canary"},
                                {"text": {"type": "plain_text", "text": "Full"}, "value": "full"}
                            ]
                        }
                    ]
                }
            ]
        }),
    );

    let msg = world.until("interactive Block Kit message stored", || world.message(&general, ts));
    assert_eq!(msg.kind, MessageKind::Normal);
    assert!(!msg.text.contains("Open in Slack"), "parsed controls should not append fallback Open in Slack link");
    assert_eq!(msg.controls.len(), 8);
    assert_eq!(msg.controls[0].element_type, "overflow");
    assert_eq!(msg.controls[1].action_id, "approve_btn");
    assert_eq!(msg.controls[1].confirm.as_ref().map(|c| c.title.as_str()), Some("Ship release?"));
    assert_eq!(
        msg.controls[2].kind,
        protocol::ControlKind::Button { url: "https://example.com/pr/42".into(), style: protocol::ControlStyle::Default }
    );
    assert!(matches!(msg.controls[3].kind, protocol::ControlKind::Select { ref selected, .. } if selected.as_deref() == Some("staging")));
    assert!(matches!(msg.controls[4].kind, protocol::ControlKind::DatePicker { ref initial, .. } if initial.as_deref() == Some("2026-12-01")));
    assert!(matches!(msg.controls[5].kind, protocol::ControlKind::TimePicker { ref initial, .. } if initial.as_deref() == Some("14:30")));
    assert!(matches!(msg.controls[6].kind, protocol::ControlKind::Checkboxes { ref selected, .. } if selected == &["notify"]));
    assert!(matches!(msg.controls[7].kind, protocol::ControlKind::RadioButtons { ref selected, .. } if selected.as_deref() == Some("canary")));

    // 1. Button action dispatches `blocks.actions` with container, action payload, and remembered service_id.
    assert_eq!(
        world.ask(Request::MessageAction {
            conversation: general.clone(),
            message_id: ts.into(),
            block_id: "act1".into(),
            action_id: "approve_btn".into(),
            element_type: "button".into(),
            value: "rel-2.1".into(),
            values: Vec::new(),
        }),
        Response::Ok
    );
    let call = world.fake.calls(ALPHA, "blocks.actions").pop().expect("blocks.actions called");
    assert_eq!(call.params.get("channel_id").map(String::as_str), Some("C0GEN"));
    assert_eq!(call.params.get("service_id").map(String::as_str), Some("A0DEPLOY"));
    let actions: Value = serde_json::from_str(&call.params["actions"]).unwrap();
    assert_eq!(actions[0]["action_id"], "approve_btn");
    assert_eq!(actions[0]["value"], "rel-2.1");
    let container: Value = serde_json::from_str(&call.params["container"]).unwrap();
    assert_eq!(container["message_ts"], ts);

    // 2. Select menu & checkboxes format `selected_option` / `selected_options` properly.
    assert_eq!(
        world.ask(Request::MessageAction {
            conversation: general.clone(),
            message_id: ts.into(),
            block_id: "act1".into(),
            action_id: "env_pick".into(),
            element_type: "static_select".into(),
            value: "prod".into(),
            values: Vec::new(),
        }),
        Response::Ok
    );
    let sel_call = world.fake.calls(ALPHA, "blocks.actions").pop().unwrap();
    let sel_actions: Value = serde_json::from_str(&sel_call.params["actions"]).unwrap();
    assert_eq!(sel_actions[0]["selected_option"]["value"], "prod");

    assert_eq!(
        world.ask(Request::MessageAction {
            conversation: general.clone(),
            message_id: ts.into(),
            block_id: "act1".into(),
            action_id: "checks".into(),
            element_type: "checkboxes".into(),
            value: String::new(),
            values: vec!["notify".into(), "tag".into()],
        }),
        Response::Ok
    );
    let chk_call = world.fake.calls(ALPHA, "blocks.actions").pop().unwrap();
    let chk_actions: Value = serde_json::from_str(&chk_call.params["actions"]).unwrap();
    assert_eq!(chk_actions[0]["selected_options"].as_array().map(Vec::len), Some(2));

    // 3. Socket `view_opened` (a form with nothing to fill in) does not disrupt the socket, and `message_changed` updates controls in place.
    world.fake.push(ALPHA, json!({"type": "view_opened", "view": {"id": "V0MODAL1", "type": "modal"}}));
    world.fake.push(
        ALPHA,
        json!({
            "type": "message",
            "subtype": "message_changed",
            "hidden": true,
            "channel": "C0GEN",
            "ts": "1760000981.000000",
            "event_ts": "1760000981.000000",
            "message": {
                "type": "message",
                "subtype": "bot_message",
                "bot_id": "B0DEP",
                "username": "Deploy Bot",
                "text": "Release v2.1 approved!",
                "ts": ts,
                "blocks": [{"type": "section", "text": {"type": "mrkdwn", "text": "✅ Release v2.1 approved!"}}]
            }
        }),
    );
    let updated = world.until("message updated after action", || {
        world.message(&general, ts).filter(|m| m.controls.is_empty() && m.text.contains("approved"))
    });
    assert!(updated.controls.is_empty());

    // 4. Failed action returns a human-readable refusal.
    match world.ask(Request::MessageAction {
        conversation: general,
        message_id: ts.into(),
        block_id: "act1".into(),
        action_id: "fail_action".into(),
        element_type: "button".into(),
        value: String::new(),
        values: Vec::new(),
    }) {
        Response::Error { code: ErrorCode::Refused, detail } => {
            assert!(detail.contains("no longer available"), "unexpected refusal: {detail}");
        }
        other => panic!("expected Refused for action_not_found, got {other:?}"),
    }
}

#[test]
fn slack_form_submit_says_what_the_app_answered() {
    let world = World::start();
    world.ready();
    world.general();
    let submit = |view: &str| {
        world.ask(Request::ModalSubmit {
            conversation: alpha("C0GEN"),
            modal_id: view.into(),
            application_id: String::new(),
            custom_id: String::new(),
            values: vec![("b1
a1".into(), "ok".into())],
        })
    };
    assert_eq!(submit("V0DONE"), Response::Ok);
    let call = world.fake.calls(ALPHA, "views.submit").pop().expect("views.submit called");
    assert_eq!(call.params.get("view_id").map(String::as_str), Some("V0DONE"));
    let state: Value = serde_json::from_str(&call.params["state"]).unwrap();
    assert_eq!(state["values"]["b1"]["a1"]["value"], "ok");
    // The app's own words about a field, and a next step this form cannot show.
    assert!(matches!(submit("V0WRONG"), Response::Error { code: ErrorCode::Refused, detail } if detail == "Too short."));
    assert!(matches!(submit("V0STEPS"), Response::Error { code: ErrorCode::Refused, detail } if detail.contains("Continue in Slack")));
}

#[test]
fn slack_drafts_sync_create_update_delete_and_live_events() {
    let world = World::start_with(|fake| {
        *fake.drafts_list.lock().unwrap() = Some(json!({
            "ok": true,
            "drafts": [{
                "id": "Dr01REMOTE",
                "client_last_updated_ts": "1760000800.000000",
                "destinations": [{"channel_id": "C0DEP"}],
                "blocks": [{
                    "type": "rich_text",
                    "elements": [{
                        "type": "rich_text_section",
                        "elements": [{"type": "text", "text": "Hydrated from Slack"}]
                    }]
                }]
            }]
        }));
    });
    world.ready();

    let dep = alpha("C0DEP");
    let general = alpha("C0GEN");

    // 1. drafts.list on connect hydrates C0DEP's draft.
    world.until("C0DEP draft hydrated from drafts.list", || {
        let row = world.conversation(&dep)?;
        (row.draft == "Hydrated from Slack").then_some(())
    });

    // 2. Writing a draft on C0GEN calls drafts.create, updating calls drafts.update, clearing calls drafts.delete.
    assert_eq!(world.ask(Request::SetDraft { conversation: general.clone(), text: "First draft".into() }), Response::Ok);
    world.until("drafts.create called", || (!world.fake.calls(ALPHA, "drafts.create").is_empty()).then_some(()));
    let created = world.fake.calls(ALPHA, "drafts.create").pop().unwrap();
    assert!(created.params["destinations"].contains("C0GEN"));
    assert!(created.params["blocks"].contains("First draft"));

    assert_eq!(world.ask(Request::SetDraft { conversation: general.clone(), text: "Edited draft".into() }), Response::Ok);
    world.until("drafts.update called", || (!world.fake.calls(ALPHA, "drafts.update").is_empty()).then_some(()));
    let updated = world.fake.calls(ALPHA, "drafts.update").pop().unwrap();
    assert_eq!(updated.params["draft_id"], "Dr01LOCAL");
    assert!(updated.params["blocks"].contains("Edited draft"));

    assert_eq!(world.ask(Request::SetDraft { conversation: general.clone(), text: String::new() }), Response::Ok);
    world.until("drafts.delete called", || (!world.fake.calls(ALPHA, "drafts.delete").is_empty()).then_some(()));
    let deleted = world.fake.calls(ALPHA, "drafts.delete").pop().unwrap();
    assert_eq!(deleted.params["draft_id"], "Dr01LOCAL");

    // 3. Live draft_saved and draft_deleted socket events sync into the store.
    world.fake.push(ALPHA, json!({
        "type": "draft_saved",
        "draft": {
            "id": "Dr02LIVE",
            "client_last_updated_ts": "1999999999.000000",
            "destinations": [{"channel_id": "C0GEN"}],
            "blocks": [{
                "type": "rich_text",
                "elements": [{
                    "type": "rich_text_section",
                    "elements": [{"type": "text", "text": "Typed on phone"}]
                }]
            }]
        }
    }));
    world.until("live draft_saved synced", || {
        let row = world.conversation(&general)?;
        (row.draft == "Typed on phone").then_some(())
    });

    world.fake.push(ALPHA, json!({
        "type": "draft_deleted",
        "draft_id": "Dr02LIVE"
    }));
    world.until("live draft_deleted cleared", || {
        let row = world.conversation(&general)?;
        row.draft.is_empty().then_some(())
    });

    // 4. A draft whose arguments Slack refuses is not sent again as it is typed.
    let calls = world.fake.calls(ALPHA, "drafts.create").len();
    assert_eq!(world.ask(Request::SetDraft { conversation: general.clone(), text: "refuse this".into() }), Response::Ok);
    world.until("refused drafts.create called", || (world.fake.calls(ALPHA, "drafts.create").len() == calls + 1).then_some(()));
    assert_eq!(world.ask(Request::SetDraft { conversation: general.clone(), text: "refuse this too".into() }), Response::Ok);
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(world.fake.calls(ALPHA, "drafts.create").len(), calls + 1, "a refused draft was sent again");

    // 5. Another conversation's draft still goes. One Slack holds and refuses the edit of is
    // deleted there, so its older text never comes back over the newer one.
    let draft = |conversation: &Key, text: &str| {
        assert_eq!(world.ask(Request::SetDraft { conversation: conversation.clone(), text: text.into() }), Response::Ok);
    };
    let deleted = |id: &str| world.fake.calls(ALPHA, "drafts.delete").iter().filter(|call| call.params["draft_id"] == id).count();
    draft(&dep, "Edited here");
    world.until("the other draft's update", || {
        world.fake.calls(ALPHA, "drafts.update").iter().any(|call| call.params["blocks"].contains("Edited here")).then_some(())
    });
    draft(&dep, "refuse this edit");
    world.until("the refused draft deleted on Slack", || (deleted("Dr01REMOTE") == 1).then_some(()));
    // Slack tells every session of a deletion, this one too. The live draft after it is the
    // proof that the event was read.
    world.fake.push(ALPHA, json!({"type": "draft_deleted", "draft": {"id": "Dr01REMOTE", "destinations": [{"channel_id": "C0DEP"}]}}));
    world.fake.push(ALPHA, json!({"type": "draft_saved", "draft": {
        "id": "Dr03LIVE", "client_last_updated_ts": "1999999999.000000", "destinations": [{"channel_id": "C0GEN"}],
        "blocks": [{"type": "rich_text", "elements": [{"type": "rich_text_section", "elements": [{"type": "text", "text": "After it"}]}]}]
    }}));
    world.until("the event after the deletion", || (world.conversation(&general)?.draft == "After it").then_some(()));
    assert_eq!(world.conversation(&dep).unwrap().draft, "refuse this edit", "our own deletion cleared what was typed here");

    // 6. Cleared, the conversation's next draft goes again.
    draft(&general, "");
    draft(&general, "Fine now");
    let created = |text: &str| world.fake.calls(ALPHA, "drafts.create").iter().any(|call| call.params["blocks"].contains(text));
    world.until("the next draft", || created("Fine now").then_some(()));

    // 7. After enough refusals none is offered, and what Slack holds is still deleted.
    let calls = world.fake.calls(ALPHA, "drafts.create").len();
    for n in 1..=3 {
        draft(&dep, "");
        draft(&dep, "refuse this");
        world.until("another refusal", || (world.fake.calls(ALPHA, "drafts.create").len() == calls + n).then_some(()));
    }
    draft(&dep, "");
    draft(&dep, "Nothing wrong here");
    let before = deleted("Dr01LOCAL");
    draft(&general, "");
    world.until("a cleared draft deleted after the last refusal", || (deleted("Dr01LOCAL") == before + 1).then_some(()));
    assert!(!created("Nothing wrong here"), "a draft was offered after Slack refused enough of them");
}

/// A free workspace answers a newest page with `is_limited` and no `has_more`: what is older is
/// hidden for good, so the copy here is the only one left.
#[test]
fn messages_a_free_workspace_hides_stay_in_the_cache() {
    let page = |ts: &str, more: bool| json!({
        "ok": true, "has_more": more, "is_limited": true,
        "messages": [{"type": "message", "user": "U0ANA", "ts": ts, "team": "T01ALPHA", "text": "kept"}]
    });
    let mut world = World::start_with(|fake| *fake.dep_history.lock().unwrap() = Some(page("1760000310.000310", true)));
    world.ready();
    let dep = alpha("C0DEP");
    let read = |world: &World| match world.ask(Request::Messages { conversation: dep.clone(), page: Page::Newest, limit: 50 }) {
        Response::Messages { messages, older, start, .. } => (messages.into_iter().map(|message| message.id).collect::<Vec<_>>(), older, start),
        other => panic!("expected messages, got {other:?}"),
    };
    world.until("the first page, with more above it", || (read(&world) == (vec!["1760000310.000310".into()], true, false)).then_some(()));

    *world.fake.dep_history.lock().unwrap() = Some(page("1760000700.000700", false));
    world.restart();
    world.ready();
    let (ids, older, start) = world.until("the limited page", || Some(read(&world)).filter(|(ids, ..)| ids.iter().any(|id| id == "1760000700.000700")));
    assert_eq!(ids, ["1760000310.000310", "1760000700.000700"], "the older message went, and Slack never gives it again");
    assert!(!older, "there is nothing to ask Slack for");
    assert!(!start, "the first message Slack still shows is not the first there was");
}

#[test]
fn slack_dnd_snooze_resume_and_live_dnd_updated() {
    let world = World::start();
    world.ready();

    let account = alpha("C0GEN").account();
    assert!(world.account("T01ALPHA").can.dnd_snooze, "Slack should advertise dnd_snooze capability");

    // 1. Pausing notifications with a clear_at calls dnd.setSnooze and switches presence to Dnd.
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as i64;
    assert_eq!(
        world.ask(Request::SetPresence {
            account: account.clone(),
            presence: Presence::Dnd,
            status: None,
            status_emoji: None,
            clear_at: Some(now + 1800),
        }),
        Response::Ok
    );
    let snooze = world.fake.calls(ALPHA, "dnd.setSnooze").pop().expect("dnd.setSnooze called");
    let mins: i64 = snooze.params["num_minutes"].parse().unwrap();
    assert!((29..=31).contains(&mins), "expected ~30 minutes, got {mins}");
    world.until("account presence becomes Dnd", || {
        (world.account("T01ALPHA").presence == Presence::Dnd).then_some(())
    });

    // 2. Resuming notifications (setting Online) calls dnd.endSnooze and clears Dnd.
    assert_eq!(
        world.ask(Request::SetPresence {
            account: account.clone(),
            presence: Presence::Online,
            status: None,
            status_emoji: None,
            clear_at: None,
        }),
        Response::Ok
    );
    assert_eq!(world.fake.calls(ALPHA, "dnd.endSnooze").len(), 1);
    world.until("account presence returns to Online", || {
        (world.account("T01ALPHA").presence == Presence::Online).then_some(())
    });

    // 3. Live dnd_updated socket event sets and clears Dnd.
    world.fake.push(ALPHA, json!({
        "type": "dnd_updated",
        "user": "U0ME",
        "dnd_status": {
            "dnd_enabled": false,
            "next_dnd_start_ts": 0,
            "next_dnd_end_ts": 0,
            "snooze_enabled": true,
            "snooze_endtime": now + 3600,
        }
    }));
    world.until("live dnd_updated sets Dnd", || {
        (world.account("T01ALPHA").presence == Presence::Dnd).then_some(())
    });

    world.fake.push(ALPHA, json!({
        "type": "dnd_updated",
        "user": "U0ME",
        "dnd_status": {
            "dnd_enabled": false,
            "next_dnd_start_ts": 0,
            "next_dnd_end_ts": 0,
            "snooze_enabled": false,
            "snooze_endtime": 0,
        }
    }));
    world.until("live dnd_updated clears Dnd", || {
        (world.account("T01ALPHA").presence == Presence::Online).then_some(())
    });
}

#[test]
fn slack_scheduled_messages_list_cancel_and_reschedule() {
    let world = World::start();
    world.ready();

    let general = alpha("C0GEN");
    assert!(world.account("T01ALPHA").can.schedule, "Slack should advertise schedule capability");

    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as i64;
    let first_at = now + 3600;
    let later_at = now + 7200;

    // 1. Schedule a message.
    let mut with = protocol::Outgoing::default();
    with.schedule = Some(first_at);
    let sent = world.ask(Request::Send {
        conversation: general.clone(),
        client_id: "sched1".into(),
        text: "Standup notes".into(),
        reply_to: None,
        with,
    });
    assert!(matches!(sent, Response::Sent { .. }), "{sent:?}");
    world.until("chat.scheduleMessage called", || {
        (!world.fake.calls(ALPHA, "chat.scheduleMessage").is_empty()).then_some(())
    });

    // 2. List scheduled messages via chat.scheduledMessages.list.
    let Response::ScheduledMessages { messages } = world.ask(Request::ScheduledMessages {
        conversation: general.clone(),
    }) else {
        panic!("expected Response::ScheduledMessages");
    };
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].id, "Q0SCHED");
    assert_eq!(messages[0].text, "Standup notes");
    assert_eq!(messages[0].post_at, first_at);

    // 3. Edit & reschedule via delete + chat.scheduleMessage.
    let Response::ScheduledMessage { message: updated } = world.ask(Request::RescheduleMessage {
        conversation: general.clone(),
        scheduled_id: "Q0SCHED".into(),
        text: Some("Updated standup notes".into()),
        post_at: later_at,
    }) else {
        panic!("expected Response::ScheduledMessage");
    };
    assert_eq!(updated.text, "Updated standup notes");
    assert_eq!(updated.post_at, later_at);
    assert_eq!(world.fake.calls(ALPHA, "chat.deleteScheduledMessage").len(), 1);
    assert_eq!(world.fake.calls(ALPHA, "chat.scheduleMessage").len(), 2);

    // 4. Cancel the rescheduled message via chat.deleteScheduledMessage.
    assert_eq!(
        world.ask(Request::CancelScheduled {
            conversation: general.clone(),
            scheduled_id: updated.id.clone(),
        }),
        Response::Ok
    );
    assert_eq!(world.fake.calls(ALPHA, "chat.deleteScheduledMessage").len(), 2);

    // 5. List is now empty.
    let Response::ScheduledMessages { messages } = world.ask(Request::ScheduledMessages {
        conversation: general.clone(),
    }) else {
        panic!("expected Response::ScheduledMessages");
    };
    assert!(messages.is_empty());
}

#[test]
fn slack_search_filters_and_no_duplicate_in_modifier() {
    let world = World::start();
    world.ready();

    let general = alpha("C0GEN");
    let filters = protocol::SearchFilters {
        from: Some(alpha("U0ANA")),
        has: Some(protocol::SearchHas::Links),
        before: Some(1_767_225_600),
        after: Some(1_735_689_600),
        mentions_me: false,
        sort: protocol::SearchSort::Newest,
        ..Default::default()
    };
    let Response::MessageHits { .. } = world.ask(Request::SearchNetwork {
        conversation: Some(general.clone()),
        space: None,
        account: None,
        network: None,
        query: "deploy".into(),
        filters: filters.clone(),
        cursor: None,
        home: false,
    }) else {
        panic!("expected Response::MessageHits");
    };
    let call = world.fake.calls(ALPHA, "search.messages").pop().expect("search.messages call");
    let sent = &call.params["query"];
    assert!(sent.contains("deploy"), "{sent}");
    assert!(sent.contains("in:#general"), "{sent}");
    assert!(sent.contains("from:<@U0ANA>"), "{sent}");
    assert!(sent.contains("has:link"), "{sent}");
    assert!(sent.contains("before:2026-01-01"), "{sent}");
    assert!(sent.contains("after:2025-01-01"), "{sent}");

    // When user already typed `in:#deployments`, do not append a duplicate `in:#general`.
    let Response::MessageHits { .. } = world.ask(Request::SearchNetwork {
        conversation: Some(general.clone()),
        space: None,
        account: None,
        network: None,
        query: "in:#deployments during:2026-11 release".into(),
        filters: protocol::SearchFilters::default(),
        cursor: None,
        home: false,
    }) else {
        panic!("expected Response::MessageHits");
    };
    let call2 = world.fake.calls(ALPHA, "search.messages").pop().expect("second search.messages call");
    let sent2 = &call2.params["query"];
    assert!(sent2.contains("in:#deployments"), "{sent2}");
    assert!(!sent2.contains("in:#general"), "must not duplicate in: modifier: {sent2}");
    assert!(sent2.contains("during:2026-11"), "{sent2}");
}

#[test]
fn slack_follow_unfollow_thread_and_unread_reply_counting() {
    let world = World::start();
    world.ready();

    assert!(world.account("T01ALPHA").can.follow_threads, "Slack should advertise follow_threads");
    let thread = alpha(&format!("C0GEN:{ROOT}"));

    // 1. Follow the thread -> calls subscriptions.thread.add and marks followed=true.
    assert_eq!(
        world.ask(Request::FollowThread { conversation: thread.clone(), on: true }),
        Response::Ok
    );
    let add = world.fake.calls(ALPHA, "subscriptions.thread.add").pop().expect("subscriptions.thread.add called");
    assert_eq!(add.params["channel"], "C0GEN");
    assert_eq!(add.params["thread_ts"], ROOT);
    world.until("thread marked followed", || {
        world.conversation(&thread).filter(|c| c.followed).map(|_| ())
    });

    // 2. A live socket reply from Ana increments unread reply count to 1 without opening the thread.
    let reply1 = "1760000901.000901";
    world.fake.push(ALPHA, json!({
        "type": "message",
        "channel": "C0GEN",
        "user": "U0ANA",
        "text": "Following up on this thread",
        "ts": reply1,
        "thread_ts": ROOT,
        "event_ts": reply1,
    }));
    world.until("followed thread unread becomes 1", || {
        world.conversation(&thread).filter(|c| c.unread == 1).map(|_| ())
    });

    // 3. thread_marked clears unread back to 0.
    world.fake.push(ALPHA, json!({
        "type": "thread_marked",
        "subscription": {
            "channel": "C0GEN",
            "thread_ts": ROOT,
            "unread_count": 0,
            "last_read": reply1,
        }
    }));
    world.until("thread_marked clears unread", || {
        world.conversation(&thread).filter(|c| c.unread == 0).map(|_| ())
    });

    // 4. Unfollow the thread -> calls subscriptions.thread.remove and marks followed=false.
    assert_eq!(
        world.ask(Request::FollowThread { conversation: thread.clone(), on: false }),
        Response::Ok
    );
    let rem = world.fake.calls(ALPHA, "subscriptions.thread.remove").pop().expect("subscriptions.thread.remove called");
    assert_eq!(rem.params["channel"], "C0GEN");
    assert_eq!(rem.params["thread_ts"], ROOT);
    world.until("thread marked unfollowed", || {
        world.conversation(&thread).filter(|c| !c.followed).map(|_| ())
    });

    // 5. A reply in an unfollowed thread does NOT increment unread.
    let reply2 = "1760000902.000902";
    world.fake.push(ALPHA, json!({
        "type": "message",
        "channel": "C0GEN",
        "user": "U0ANA",
        "text": "Noise after unfollow",
        "ts": reply2,
        "thread_ts": ROOT,
        "event_ts": reply2,
    }));
    world.until("reply2 stored in thread", || world.message(&thread, reply2));
    assert_eq!(world.conversation(&thread).unwrap().unread, 0);

    // 6. Live thread_subscribed and thread_unsubscribed socket events flip followed state.
    world.fake.push(ALPHA, json!({
        "type": "thread_subscribed",
        "subscription": {
            "channel": "C0GEN",
            "thread_ts": ROOT,
        }
    }));
    world.until("live thread_subscribed sets followed=true", || {
        world.conversation(&thread).filter(|c| c.followed).map(|_| ())
    });

    world.fake.push(ALPHA, json!({
        "type": "thread_unsubscribed",
        "subscription": {
            "channel": "C0GEN",
            "thread_ts": ROOT,
        }
    }));
    world.until("live thread_unsubscribed sets followed=false", || {
        world.conversation(&thread).filter(|c| !c.followed).map(|_| ())
    });
}

#[test]
fn slack_workspace_info_invites_custom_emoji_and_user_groups() {
    let world = World::start_with(|fake| {
        *fake.self_user.lock().unwrap() = Some(json!({
            "is_primary_owner": false,
            "is_owner": false,
            "is_admin": true,
            "is_restricted": false,
            "is_ultra_restricted": false
        }));
    });
    world.ready();

    // 1. SpaceInfo returns workspace domain, canonical HTTPS URL, and own user role.
    let Response::SpaceInfo { info } = world.ask(Request::SpaceInfo { space: alpha("T01ALPHA") }) else {
        panic!("expected SpaceInfo");
    };
    assert_eq!(info.space.name, "Acme");
    assert_eq!(info.domain, "acme");
    assert_eq!(info.url, "https://acme.slack.com");
    assert!(!info.roles.is_empty(), "should report own workspace role: {:?}", info.roles);

    // 2. InviteMember calls users.admin.invite and surfaces refusals clearly.
    let acct = alpha("T01ALPHA").account();
    assert_eq!(
        world.ask(Request::InviteMember {
            account: acct.clone(),
            email: "newcomer@acme.example".into(),
            channels: vec!["C0GEN".into(), "C0DEP".into()],
            real_name: "New Comer".into(),
        }),
        Response::Ok
    );
    let invite_call = world.fake.calls(ALPHA, "users.admin.invite").pop().expect("users.admin.invite");
    assert_eq!(invite_call.params["email"], "newcomer@acme.example");
    assert_eq!(invite_call.params["channels"], "C0GEN,C0DEP");
    assert_eq!(invite_call.params["real_name"], "New Comer");

    let dup = world.ask(Request::InviteMember {
        account: acct.clone(),
        email: "already@acme.example".into(),
        channels: Vec::new(),
        real_name: String::new(),
    });
    assert!(matches!(dup, Response::Error { code: ErrorCode::Refused, .. }), "{dup:?}");

    // 3. AddCustomEmoji validates file path & type, uploads multipart to emoji.add, and refreshes catalog.
    let dir = world.dir.with_extension("emoji");
    std::fs::create_dir_all(&dir).unwrap();
    let img = dir.join("shipit_tiny.png");
    std::fs::write(&img, b"\x89PNG\r\n\x1a\nfake-png-bytes").unwrap();
    let bad = dir.join("not_an_image.txt");
    std::fs::write(&bad, b"hello").unwrap();

    let bad_resp = world.ask(Request::AddCustomEmoji {
        account: acct.clone(),
        name: "bad_txt".into(),
        path: bad.to_string_lossy().into_owned(),
    });
    assert!(matches!(bad_resp, Response::Error { .. }), "non-image rejected: {bad_resp:?}");

    let junk = dir.join("not_a_picture.png");
    std::fs::write(&junk, b"not a png").unwrap();
    let junk_resp = world.ask(Request::AddCustomEmoji {
        account: acct.clone(),
        name: "not_png".into(),
        path: junk.to_string_lossy().into_owned(),
    });
    assert!(matches!(junk_resp, Response::Error { code: ErrorCode::Refused, .. }), "bytes that are not an image are refused: {junk_resp:?}");
    assert!(world.fake.calls(ALPHA, "emoji.add").is_empty(), "emoji.add must not run for a non-image");

    assert_eq!(
        world.ask(Request::AddCustomEmoji {
            account: acct.clone(),
            name: "shipit_tiny".into(),
            path: img.to_string_lossy().into_owned(),
        }),
        Response::Ok
    );
    let add_call = world.fake.calls(ALPHA, "emoji.add").pop().expect("emoji.add");
    assert_eq!(add_call.params["mode"], "data");
    assert_eq!(add_call.params["name"], "shipit_tiny");
    assert_eq!(add_call.params["image:filename"], "shipit_tiny.png");

    let Response::Catalog { items, .. } = world.ask(Request::Catalog { refresh: false,
        account: acct.clone(),
        kind: protocol::CatalogKind::Emoji,
        space: None,
        query: "shipit_tiny".into(),
        cursor: None,
    }) else {
        panic!("expected emoji catalog");
    };
    assert!(items.iter().any(|item| item.name == ":shipit_tiny:"), "{items:?}");

    // 4. User groups: list, create, update, and update members.
    let Response::UserGroups { groups } = world.ask(Request::UserGroups { account: acct.clone() }) else {
        panic!("expected UserGroups");
    };
    assert_eq!(groups.len(), 2, "disabled S0OFF is excluded: {groups:?}");
    assert_eq!(groups[0].handle, "oncall");
    assert!(groups[0].members.contains(&"U0ME".to_owned()));

    let Response::UserGroup { group: created } = world.ask(Request::UserGroupCreate {
        account: acct.clone(),
        name: "Release".into(),
        handle: "release".into(),
        description: "Release engineers".into(),
    }) else {
        panic!("expected UserGroup");
    };
    assert_eq!((created.name.as_str(), created.handle.as_str()), ("Release", "release"));

    let Response::UserGroup { group: updated } = world.ask(Request::UserGroupUpdate {
        account: acct.clone(),
        group_id: created.id.clone(),
        name: Some("Release Crew".into()),
        handle: None,
        description: Some("Ships weekly".into()),
    }) else {
        panic!("expected updated UserGroup");
    };
    assert_eq!(updated.name, "Release Crew");
    assert_eq!(updated.description, "Ships weekly");

    let Response::UserGroup { group: with_members } = world.ask(Request::UserGroupMembers {
        account: acct.clone(),
        group_id: created.id.clone(),
        users: vec!["U0ME".into(), "U0ANA".into()],
    }) else {
        panic!("expected UserGroup with members");
    };
    assert_eq!(with_members.members, vec!["U0ME".to_owned(), "U0ANA".to_owned()]);
    assert_eq!(with_members.member_count, 2);
}

#[test]
fn slack_guest_role_refuses_invite_emoji_upload_and_user_group_create() {
    let world = World::start_with(|fake| {
        *fake.self_user.lock().unwrap() = Some(json!({
            "is_primary_owner": false,
            "is_owner": false,
            "is_admin": false,
            "is_ultra_restricted": false,
            "is_restricted": true
        }));
    });
    world.ready();
    let acct = alpha("T01ALPHA").account();
    let dir = world.dir.with_extension("emoji-guest");
    std::fs::create_dir_all(&dir).unwrap();
    let img = dir.join("guest.png");
    std::fs::write(&img, b"\x89PNG\r\n\x1a\nguest").unwrap();

    let invite = world.ask(Request::InviteMember {
        account: acct.clone(),
        email: "newcomer@acme.example".into(),
        channels: vec!["C0GEN".into()],
        real_name: "New Comer".into(),
    });
    let emoji = world.ask(Request::AddCustomEmoji {
        account: acct.clone(),
        name: "guest_pic".into(),
        path: img.to_string_lossy().into_owned(),
    });
    let group = world.ask(Request::UserGroupCreate {
        account: acct,
        name: "Guests".into(),
        handle: "guests".into(),
        description: String::new(),
    });
    for (label, response) in [("invite", invite), ("emoji", emoji), ("group", group)] {
        assert!(matches!(response, Response::Error { code: ErrorCode::Refused, .. }), "{label} refused: {response:?}");
    }
    assert!(world.fake.calls(ALPHA, "users.admin.invite").is_empty());
    assert!(world.fake.calls(ALPHA, "emoji.add").is_empty());
    assert!(world.fake.calls(ALPHA, "usergroups.create").is_empty());
}

#[test]
fn slack_member_role_refuses_emoji_upload() {
    let world = World::start_with(|fake| {
        *fake.self_user.lock().unwrap() = Some(json!({
            "is_primary_owner": false,
            "is_owner": false,
            "is_admin": false,
            "is_ultra_restricted": false,
            "is_restricted": false
        }));
    });
    world.ready();
    let acct = alpha("T01ALPHA").account();
    let dir = world.dir.with_extension("emoji-member");
    std::fs::create_dir_all(&dir).unwrap();
    let img = dir.join("member.png");
    std::fs::write(&img, b"\x89PNG\r\n\x1a\nmember").unwrap();
    let emoji = world.ask(Request::AddCustomEmoji {
        account: acct,
        name: "member_pic".into(),
        path: img.to_string_lossy().into_owned(),
    });
    assert!(matches!(emoji, Response::Error { code: ErrorCode::Refused, .. }), "{emoji:?}");
    assert!(world.fake.calls(ALPHA, "emoji.add").is_empty());
}

#[test]
fn slack_app_home_about_and_recent_apps_sidebar_group() {
    let world = World::start_with(|fake| {
        fake.extra_users.lock().unwrap().push(json!({
            "id": "U0CI",
            "name": "cibot",
            "real_name": "CI Bot",
            "is_bot": true,
            "is_app_user": true,
            "profile": {
                "display_name": "CI Bot",
                "real_name": "CI Bot",
                "api_app_id": "A0DEP",
                "bot_id": "B0DEP"
            }
        }));
        fake.extra_conversations.lock().unwrap().push(json!({
            "id": "D0CIAPP",
            "created": 1760000000,
            "is_im": true,
            "is_org_shared": false,
            "user": "U0CI"
        }));
        *fake.sections_override.lock().unwrap() = Some(json!({
            "ok": true,
            "channel_sections": [
                {"channel_section_id": "S0SHIP", "name": "Shipping", "type": "standard", "next_channel_section_id": "S0CHAN", "channel_ids_page": {"channel_ids": ["C0DEP"]}},
                {"channel_section_id": "S0CHAN", "name": "Channels", "type": "channels", "next_channel_section_id": "S0APPS", "channel_ids_page": {"channel_ids": ["C0GEN", "C0RND", "C0SIDE"]}},
                {"channel_section_id": "S0APPS", "name": "Apps", "type": "recent_apps", "channel_ids_page": {"channel_ids": ["D0CIAPP"]}}
            ]
        }));
    });
    world.ready();

    // 1. Neither apps.profile.get nor views.get was called at connect.
    assert!(world.fake.calls(ALPHA, "apps.profile.get").is_empty());
    assert!(world.fake.calls(ALPHA, "views.get").is_empty());

    // 2. Installed app listed in recent_apps appears in the workspace tree even without a prior DM in client.counts.
    let (_, rows) = world.tree(&alpha("T01ALPHA")).unwrap();
    let ci_row = rows.iter().find(|r| r.key.id == "D0CIAPP").expect("recent_apps entry should appear in tree");
    assert!(ci_row.bot, "app row must be flagged bot=true so Apps group lists it");
    assert_eq!(ci_row.title, "CI Bot");

    // 3. Opening the app's Home + About tabs fetches apps.profile.get and views.get on demand.
    let Response::AppView { view } = world.ask(Request::AppView {
        conversation: alpha("D0BOT"),
        include_home: true,
    }) else {
        panic!("expected Response::AppView");
    };
    assert_eq!(view.profile.app_id, "A0DEP");
    assert_eq!(view.profile.name, "Deploy Bot");
    assert!(view.profile.description.contains("Deploys services"));
    assert_eq!(view.profile.installed_by, "Ana");
    assert_eq!(view.profile.commands.len(), 2);
    assert_eq!(view.profile.commands[0].command, "/deploy");
    assert_eq!(view.profile.links.len(), 2);
    assert_eq!(view.profile.open_url, "https://app.slack.com/client/T01ALPHA/D0BOT");
    assert_eq!(view.profile.directory_url, "https://acme.slack.com/apps");
    assert!(view.profile.home_enabled);

    let home = view.home.expect("published Home view");
    assert_eq!(home.view_id, "V0HOME1");
    assert!(home.text.contains("Deploy Dashboard"), "{}", home.text);
    assert!(home.text.contains("3 services healthy"), "{}", home.text);
    assert_eq!(home.controls.len(), 2);
    assert_eq!(home.controls[0].action_id, "trigger_deploy");

    // 4. Clicking an interactive button on the Home tab sends blocks.actions with container.type = "view".
    assert_eq!(
        world.ask(Request::MessageAction {
            conversation: alpha("D0BOT"),
            message_id: format!("view:{}", home.view_id),
            block_id: "home_actions".into(),
            action_id: "trigger_deploy".into(),
            element_type: "button".into(),
            value: "prod".into(),
            values: Vec::new(),
        }),
        Response::Ok
    );
    let act = world.fake.calls(ALPHA, "blocks.actions").pop().expect("blocks.actions");
    let container: Value = serde_json::from_str(&act.params["container"]).unwrap();
    assert_eq!(container["type"], "view");
    assert_eq!(container["view_id"], "V0HOME1");
}

#[test]
fn slack_search_paging_unjoined_channels_sort_files_and_everywhere() {
    let world = World::start_with(|fake| {
        // 150 matching messages across 2 pages (100 on page 1, 50 on page 2), including an
        // unjoined public channel `C0PUB` (#watercooler) with public channel metadata.
        let mut p1: Vec<Value> = (0..99)
            .map(|i| {
                let ts = format!("{}.000100", 1760005000 - i);
                json!({
                    "iid": format!("p1-{i}"),
                    "team_id": "T01ALPHA",
                    "channel_id": "C0GEN",
                    "type": "message",
                    "user": "U0ANA",
                    "ts": ts,
                    "text": format!("release checklist item {i}")
                })
            })
            .collect();
        p1.push(json!({
            "iid": "p1-pub",
            "team_id": "T01ALPHA",
            "channel_id": "C0PUB",
            "channel": {"id": "C0PUB", "name": "watercooler", "is_channel": true, "is_private": false},
            "type": "message",
            "user": "U0ANA",
            "ts": "1760004900.000100",
            "text": "release party in unjoined watercooler"
        }));
        let p2: Vec<Value> = (0..50)
            .map(|i| {
                let ts = format!("{}.000100", 1760004000 - i);
                json!({
                    "iid": format!("p2-{i}"),
                    "team_id": "T01ALPHA",
                    "channel_id": "C0DEP",
                    "type": "message",
                    "user": "U0BEN",
                    "ts": ts,
                    "text": format!("release archive item {i}")
                })
            })
            .collect();
        *fake.search_pages.lock().unwrap() = vec![
            json!({
                "ok": true,
                "messages": {
                    "paging": {"count": 100, "total": 150, "page": 1, "pages": 2},
                    "matches": p1,
                }
            }),
            json!({
                "ok": true,
                "messages": {
                    "paging": {"count": 100, "total": 150, "page": 2, "pages": 2},
                    "matches": p2,
                }
            }),
        ];
    });
    world.ready();

    // 1. Slack advertises search_global so Everywhere asks it too.
    assert!(world.account("T01ALPHA").can.search_global);

    // 2. Page 1 returns 100 hits (including unjoined public #watercooler) + cursor "2".
    let Response::MessageHits { hits: page1, cursor: c1, .. } = world.ask(Request::SearchNetwork {
        conversation: None,
        space: Some(alpha("T01ALPHA")),
        account: None,
        network: None,
        query: "release".into(),
        filters: protocol::SearchFilters { sort: protocol::SearchSort::Relevance, ..Default::default() },
        cursor: None,
        home: false,
    }) else {
        panic!("expected MessageHits page 1");
    };
    assert_eq!(page1.len(), 100);
    assert_eq!(c1.as_deref(), Some("2"));
    let pub_hit = page1.iter().find(|h| h.conversation.id == "C0PUB").expect("unjoined public channel hit");
    assert_eq!(pub_hit.title, "#watercooler");
    assert!(pub_hit.snippet.contains("release party"));
    let first_call = world.fake.calls(ALPHA, "search.messages").pop().unwrap();
    assert_eq!(first_call.params["sort"], "score");
    assert_eq!(first_call.params["page"], "1");

    // Clicking the unjoined channel hit opens via PreviewChannel.
    let Response::Conversation { conversation: previewed } = world.ask(Request::PreviewChannel {
        conversation: alpha("C0PUB"),
    }) else {
        panic!("expected PreviewChannel conversation");
    };
    assert!(!previewed.joined && previewed.read_only);

    // 3. Page 2 returns the remaining 50 hits + cursor None.
    let Response::MessageHits { hits: page2, cursor: c2, .. } = world.ask(Request::SearchNetwork {
        conversation: None,
        space: Some(alpha("T01ALPHA")),
        account: None,
        network: None,
        query: "release".into(),
        filters: protocol::SearchFilters::default(),
        cursor: c1,
        home: false,
    }) else {
        panic!("expected MessageHits page 2");
    };
    assert_eq!(page2.len(), 50);
    assert_eq!(c2, None);
    let second_call = world.fake.calls(ALPHA, "search.messages").pop().unwrap();
    assert_eq!(second_call.params["sort"], "timestamp");
    assert_eq!(second_call.params["page"], "2");

    // 4. Files search returns 2 matching files (hosted + external).
    let Response::AccountFiles { items: files, more, .. } = world.ask(Request::SearchFiles {
        conversation: None,
        space: Some(alpha("T01ALPHA")),
        account: None,
        query: "roadmap".into(),
        sort: protocol::SearchSort::Relevance,
        cursor: None,
    }) else {
        panic!("expected AccountFiles for SearchFiles");
    };
    assert_eq!(files.len(), 2);
    assert!(!more);
    assert_eq!(files[0].title, "Architecture Spec");
    assert_eq!(files[1].title, "Q4 Roadmap");
    let files_call = world.fake.calls(ALPHA, "search.files").pop().unwrap();
    assert_eq!(files_call.params["sort"], "score");

    // 5. Everywhere search (conversation: None, space: None) asks Slack too.
    let Response::MessageHits { hits: everywhere, not_searched, .. } = world.ask(Request::SearchNetwork {
        conversation: None,
        space: None,
        account: None,
        network: None,
        query: "release".into(),
        filters: protocol::SearchFilters::default(),
        cursor: None,
        home: false,
    }) else {
        panic!("expected Everywhere MessageHits");
    };
    assert!(!everywhere.is_empty());
    assert!(!not_searched.contains(&Network::Slack), "Slack should be searched globally: {not_searched:?}");

    // The scoped search above already asked Slack for page 2. Everywhere keeps that page's
    // cursor and asks for it once the local window of page 1 is shown.
    let page2 = |world: &World| {
        world
            .fake
            .calls(ALPHA, "search.messages")
            .iter()
            .filter(|call| call.params.get("page").map(String::as_str) == Some("2"))
            .count()
    };
    let page2_before = page2(&world);
    let mut cursor = None;
    let mut saw_page2 = false;
    for _ in 0..12 {
        let Response::MessageHits { hits, cursor: next, not_searched, .. } = world.ask(Request::SearchNetwork {
            conversation: None,
            space: None,
            account: None,
            network: None,
            query: "release".into(),
            filters: protocol::SearchFilters::default(),
            cursor,
            home: false,
        }) else {
            panic!("expected Everywhere MessageHits");
        };
        assert!(!hits.is_empty(), "each everywhere page has hits");
        assert!(!not_searched.contains(&Network::Slack), "Slack stays searched: {not_searched:?}");
        if page2(&world) > page2_before {
            saw_page2 = true;
            break;
        }
        cursor = next;
        assert!(cursor.is_some(), "page 2 should be requested before the cursor runs out");
    }
    assert!(saw_page2, "everywhere search should ask Slack for page 2");
}

#[test]
fn slack_search_omits_a_named_private_channel() {
    let world = World::start_with(|fake| {
        *fake.search_override.lock().unwrap() = Some(json!({
            "ok": true,
            "messages": {
                "paging": {"count": 20, "total": 3, "page": 1, "pages": 1},
                "matches": [
                    {
                        "channel_id": "C0PRIV",
                        "channel": {"id": "C0PRIV", "name": "secret-plans", "is_channel": true, "is_private": true},
                        "user": "U0ANA",
                        "ts": "1760004800.000100",
                        "text": "hidden plans"
                    },
                    {
                        "channel_id": "C0UNK",
                        "channel": {"id": "C0UNK", "name": "maybe-public", "is_channel": true},
                        "user": "U0ANA",
                        "ts": "1760004801.000100",
                        "text": "missing privacy flag"
                    },
                    {
                        "channel_id": "C0PUB",
                        "channel": {"id": "C0PUB", "name": "watercooler", "is_channel": true, "is_private": false},
                        "user": "U0ANA",
                        "ts": "1760004802.000100",
                        "text": "public watercooler note"
                    }
                ]
            }
        }));
    });
    world.ready();

    let Response::MessageHits { hits, .. } = world.ask(Request::SearchNetwork {
        conversation: None,
        space: Some(alpha("T01ALPHA")),
        account: None,
        network: None,
        query: "zzzz-not-in-the-text".into(),
        filters: protocol::SearchFilters::default(),
        cursor: None,
        home: false,
    }) else {
        panic!("expected MessageHits");
    };
    assert!(hits.iter().all(|hit| hit.conversation.id != "C0PRIV"), "a named private channel is omitted: {hits:?}");
    assert!(hits.iter().all(|hit| hit.conversation.id != "C0UNK"), "a channel with no is_private is omitted: {hits:?}");
    let public = hits.iter().find(|hit| hit.conversation.id == "C0PUB").expect("public unjoined hit");
    assert_eq!(public.title, "#watercooler");
}

#[test]
fn slack_search_falls_back_to_search_modules_when_search_messages_is_refused() {
    let world = World::start_with(|fake| {
        fake.refusing.lock().unwrap().insert("search.messages".into(), "not_allowed_token_type".into());
        *fake.search_modules.lock().unwrap() = Some(json!({
            "ok": true,
            "pagination": {"page": 1, "page_count": 1},
            "items": [{
                "messages": [{
                    "channel_id": "C0GEN",
                    "user": "U0ANA",
                    "ts": "1760000330.000330",
                    "text": "deploy via search.modules"
                }]
            }]
        }));
    });
    world.ready();

    let Response::MessageHits { hits, .. } = world.ask(Request::SearchNetwork {
        conversation: Some(alpha("C0GEN")),
        space: None,
        account: None,
        network: None,
        query: "deploy".into(),
        filters: protocol::SearchFilters::default(),
        cursor: None,
        home: false,
    }) else {
        panic!("expected MessageHits from search.modules fallback");
    };
    assert_eq!(hits.len(), 1);
    assert!(hits[0].snippet.contains("search.modules"));
    assert_eq!(world.fake.calls(ALPHA, "search.modules").len(), 1);
}

#[test]
fn slack_sidebar_sections_mixed_types_paging_crud_live_events_and_paid_gating() {
    let world = World::start_with(|fake| {
        // Custom section S0BIG holds a channel (page 1), a DM (D0ANA), an app (D0BOT),
        // an emoji, recent sort, AND pages to page 2 (`sec_p2` -> C0SIDE).
        *fake.sections_override.lock().unwrap() = Some(json!({
            "ok": true,
            "channel_sections": [
                {
                    "channel_section_id": "S0BIG",
                    "name": "Projects",
                    "type": "standard",
                    "emoji": "rocket",
                    "sort": "recent",
                    "next_channel_section_id": "S0CHAN",
                    "channel_ids_page": {
                        "channel_ids": ["C0DEP", "D0ANA", "D0BOT"],
                        "next_cursor": "sec_p2"
                    }
                },
                {
                    "channel_section_id": "S0CHAN",
                    "name": "Channels",
                    "type": "channels",
                    "channel_ids_page": {
                        "channel_ids": ["C0GEN", "C0RND"]
                    }
                }
            ]
        }));
    });
    world.ready();

    // 1. Custom section paged past first page, kept DM & app inside it, and preserved emoji + sort.
    assert_eq!(world.fake.calls(ALPHA, "users.channelSections.channels.list").len(), 1);
    let (groups, rows) = world.tree(&alpha("T01ALPHA")).unwrap();
    let projects = groups.iter().find(|g| g.id == "S0BIG").expect("Projects section");
    assert_eq!(projects.name, "Projects");
    assert_eq!(projects.emoji, "🚀");
    assert_eq!(projects.sort, "recent");
    for id in ["C0DEP", "D0ANA", "D0BOT", "C0SIDE"] {
        let row = rows.iter().find(|r| r.key.id == id).expect(id);
        assert_eq!(row.group.as_deref(), Some("S0BIG"), "{id} should stay inside custom section S0BIG");
    }

    // 2. Create, rename, reorder, move channel, and delete custom section.
    let space = alpha("T01ALPHA");
    let Response::Section { group: created } = world.ask(Request::SectionCreate {
        space: space.clone(),
        name: "Urgent".into(),
        emoji: "fire".into(),
    }) else {
        panic!("expected Response::Section");
    };
    assert_eq!((created.id.as_str(), created.name.as_str(), created.emoji.as_str()), ("S0CUSTOM1", "Urgent", "🔥"));

    let updates = || world.fake.calls(ALPHA, "users.channelSections.update").len();
    let deletes = || world.fake.calls(ALPHA, "users.channelSections.delete").len();
    let orders = || world.fake.calls(ALPHA, "users.channelSections.order").len();
    let bulks = || world.fake.calls(ALPHA, "users.channelSections.channels.bulkUpdate").len();
    let (updates_before, deletes_before, orders_before, bulks_before) = (updates(), deletes(), orders(), bulks());
    let foreign_rename = world.ask(Request::SectionRename {
        space: space.clone(),
        section_id: "S0FOREIGN".into(),
        name: "Nope".into(),
        emoji: None,
    });
    let foreign_delete = world.ask(Request::SectionDelete {
        space: space.clone(),
        section_id: "S0NOPE".into(),
    });
    let foreign_order = world.ask(Request::SectionReorder {
        space: space.clone(),
        section_ids: vec!["S0BIG".into(), "S0FOREIGN".into()],
    });
    let foreign_move = world.ask(Request::SectionMoveChannel {
        space: space.clone(),
        conversation: alpha("C0GEN"),
        from_section: Some("S0CHAN".into()),
        to_section: "S0NOPE".into(),
    });
    for response in [foreign_rename, foreign_delete, foreign_order, foreign_move] {
        assert!(matches!(response, Response::Error { code: ErrorCode::Refused, .. }), "{response:?}");
    }
    assert_eq!((updates(), deletes(), orders(), bulks()), (updates_before, deletes_before, orders_before, bulks_before));

    assert_eq!(
        world.ask(Request::SectionRename {
            space: space.clone(),
            section_id: "S0CUSTOM1".into(),
            name: "Priority".into(),
            emoji: Some("star".into()),
        }),
        Response::Ok
    );
    let (groups, _) = world.tree(&space).unwrap();
    let renamed = groups.iter().find(|g| g.id == "S0CUSTOM1").expect("renamed section");
    assert_eq!((renamed.name.as_str(), renamed.emoji.as_str()), ("Priority", "⭐"));

    assert_eq!(
        world.ask(Request::SectionMoveChannel {
            space: space.clone(),
            conversation: alpha("C0GEN"),
            from_section: Some("S0CHAN".into()),
            to_section: "S0CUSTOM1".into(),
        }),
        Response::Ok
    );
    let (_, rows) = world.tree(&space).unwrap();
    assert_eq!(rows.iter().find(|r| r.key.id == "C0GEN").unwrap().group.as_deref(), Some("S0CUSTOM1"));
    let bulk = world.fake.calls(ALPHA, "users.channelSections.channels.bulkUpdate").pop().unwrap();
    assert!(bulk.params["insert"].contains("S0CUSTOM1") && bulk.params["insert"].contains("C0GEN"));
    assert!(bulk.params["remove"].contains("S0CHAN"));

    // Starred is a star on Slack, not a section to file in: into it is the move out of the
    // section and `stars.add`, out of it is the move into a section and `stars.remove`.
    // Moving the first channel into Starred also creates the local Starred group so it does not
    // float ungrouped until reload.
    let (groups_before, _) = world.tree(&space).unwrap();
    assert!(groups_before.iter().all(|g| g.id != protocol::STARS_SECTION));
    let stars_before = world.fake.calls(ALPHA, "stars.add").len();
    assert_eq!(
        world.ask(Request::SectionMoveChannel {
            space: space.clone(),
            conversation: alpha("C0GEN"),
            from_section: Some("S0CUSTOM1".into()),
            to_section: protocol::STARS_SECTION.into(),
        }),
        Response::Ok
    );
    let (groups_after, rows_after) = world.tree(&space).unwrap();
    assert!(groups_after.iter().any(|g| g.id == protocol::STARS_SECTION && g.name == "Starred"));
    assert_eq!(rows_after.iter().find(|r| r.key.id == "C0GEN").unwrap().group.as_deref(), Some(protocol::STARS_SECTION));
    let bulk = world.fake.calls(ALPHA, "users.channelSections.channels.bulkUpdate").pop().unwrap();
    assert_eq!(bulk.params["insert"], "[]");
    assert!(bulk.params["remove"].contains("S0CUSTOM1") && bulk.params["remove"].contains("C0GEN"));
    let stars = world.fake.calls(ALPHA, "stars.add");
    assert_eq!(stars.len(), stars_before + 1);
    assert_eq!(stars.last().unwrap().params["channel"], "C0GEN");
    assert_eq!(
        world.ask(Request::SectionMoveChannel {
            space: space.clone(),
            conversation: alpha("C0GEN"),
            from_section: Some(protocol::STARS_SECTION.into()),
            to_section: "S0CUSTOM1".into(),
        }),
        Response::Ok
    );
    let bulk = world.fake.calls(ALPHA, "users.channelSections.channels.bulkUpdate").pop().unwrap();
    assert_eq!(bulk.params["remove"], "[]");
    assert!(bulk.params["insert"].contains("S0CUSTOM1") && bulk.params["insert"].contains("C0GEN"));
    assert_eq!(world.fake.calls(ALPHA, "stars.remove").pop().unwrap().params["channel"], "C0GEN");

    // Once Slack names its Starred section id, reordering translates `STARS_SECTION` back to
    // Slack's id on the wire, and `channel_sections_removed` with Slack's id removes `STARS_SECTION`.
    world.fake.push(ALPHA, json!({
        "type": "channel_sections_upserted",
        "channel_sections": [{
            "channel_section_id": "S0STARS",
            "name": "Starred",
            "type": "stars"
        }]
    }));
    // Wait until the live event has been processed before reordering with `STARS_SECTION`.
    world.fake.push(ALPHA, json!({
        "type": "channel_sections_upserted",
        "channel_sections": [{
            "channel_section_id": "S0SYNC",
            "name": "Sync Marker",
            "type": "standard"
        }]
    }));
    world.until("stars section alias recorded", || {
        let (groups, _) = world.tree(&space)?;
        groups.iter().any(|g| g.id == "S0SYNC").then_some(())
    });
    assert_eq!(
        world.ask(Request::SectionReorder {
            space: space.clone(),
            section_ids: vec![protocol::STARS_SECTION.into(), "S0CUSTOM1".into(), "S0BIG".into(), "S0CHAN".into()],
        }),
        Response::Ok
    );
    let order = world.fake.calls(ALPHA, "users.channelSections.order").pop().unwrap();
    let wire: Vec<String> = serde_json::from_str(&order.params["channel_section_ids"]).unwrap();
    assert_eq!(wire, ["S0STARS", "S0CUSTOM1", "S0BIG", "S0CHAN"]);
    let (groups, _) = world.tree(&space).unwrap();
    let positions: Vec<(&str, i32)> = groups
        .iter()
        .filter(|g| matches!(g.id.as_str(), "stars" | "S0CUSTOM1" | "S0BIG" | "S0CHAN"))
        .map(|g| (g.id.as_str(), g.position))
        .collect();
    assert_eq!(positions, [("stars", 0), ("S0CUSTOM1", 1), ("S0BIG", 2), ("S0CHAN", 3)]);
    world.fake.push(ALPHA, json!({
        "type": "channel_sections_removed",
        "channel_section_ids": ["S0STARS", "S0SYNC"]
    }));
    world.until("aliased stars section removed", || {
        let (groups, _) = world.tree(&space)?;
        groups.iter().all(|g| g.id != protocol::STARS_SECTION && g.id != "S0SYNC").then_some(())
    });

    assert_eq!(
        world.ask(Request::SectionDelete {
            space: space.clone(),
            section_id: "S0CUSTOM1".into(),
        }),
        Response::Ok
    );
    let (groups, _) = world.tree(&space).unwrap();
    assert!(groups.iter().all(|g| g.id != "S0CUSTOM1"));

    // 3. Live socket events update sections and channel memberships without reload.
    world.fake.push(ALPHA, json!({
        "type": "channel_sections_upserted",
        "channel_sections": [{
            "channel_section_id": "S0LIVE",
            "name": "Live Ops",
            "type": "standard",
            "emoji": "zap"
        }]
    }));
    world.until("live section upserted", || {
        let (groups, _) = world.tree(&space)?;
        groups.into_iter().find(|g| g.id == "S0LIVE" && g.name == "Live Ops" && g.emoji == "⚡")
    });
    world.fake.push(ALPHA, json!({
        "type": "channel_sections_channels_upserted",
        "channel_section_id": "S0LIVE",
        "channel_ids": ["C0RND"]
    }));
    world.until("live channel moved into S0LIVE", || {
        let (_, rows) = world.tree(&space)?;
        rows.into_iter().find(|r| r.key.id == "C0RND" && r.group.as_deref() == Some("S0LIVE"))
    });
    world.fake.push(ALPHA, json!({
        "type": "channel_sections_removed",
        "channel_section_ids": ["S0LIVE"]
    }));
    world.until("live section removed", || {
        let (groups, _) = world.tree(&space)?;
        groups.iter().all(|g| g.id != "S0LIVE").then_some(())
    });

    // 4. Paid-plan refusal turns off sidebar_sections capability so the shell hides controls.
    assert!(world.account("T01ALPHA").can.sidebar_sections);
    world.fake.refusing.lock().unwrap().insert("users.channelSections.create".into(), "paid_only".into());
    let refused = world.ask(Request::SectionCreate {
        space,
        name: "Free Workspace".into(),
        emoji: String::new(),
    });
    assert!(matches!(refused, Response::Error { code: ErrorCode::Refused, .. }), "{refused:?}");
    world.until("sidebar_sections capability disabled after paid_only", || {
        (!world.account("T01ALPHA").can.sidebar_sections).then_some(())
    });
}

#[test]
fn slack_slash_commands_builtins_unknown_handoff_completion_and_ephemeral() {
    let world = World::start();
    world.ready();
    let general = alpha("C0GEN");
    world.general();

    // 1. `/me waves` sends `chat.meMessage` (never `chat.postMessage`). The send answers
    // while the row is still pending; Slack's acceptance is the stored row.
    let post_before = world.fake.calls(ALPHA, "chat.postMessage").len();
    world.send(&general, "slash-me-1", "/me waves");
    let me_sent = world.until("the /me action to be sent", || {
        world.messages(&general).into_iter().find(|message| {
            message.client_id.as_deref() == Some("slash-me-1") && message.state == SendState::Sent
        })
    });
    assert_eq!(me_sent.text, "waves");
    assert_eq!(world.fake.calls(ALPHA, "chat.postMessage").len(), post_before);
    let me_call = world.fake.calls(ALPHA, "chat.meMessage").pop().expect("chat.meMessage called");
    assert_eq!((me_call.params["channel"].as_str(), me_call.params["text"].as_str()), ("C0GEN", "waves"));

    // 2. `/unknown x` is handed to Slack to run, never posted as channel text. Its answer is ephemeral.
    let post_before = world.fake.calls(ALPHA, "chat.postMessage").len();
    let (tx, rx) = std::sync::mpsc::channel();
    let sock = world.dir.join("chat.sock");
    let general_wait = general.clone();
    std::thread::spawn(move || {
        let ask_sock = |req: Request| -> Response {
            let mut stream = ChatStream::connect(&sock).unwrap();
            write_frame(&mut stream, &req).unwrap();
            read_frame(&mut stream).unwrap()
        };
        let mut since = match ask_sock(Request::Status) {
            Response::Status { seq, .. } => seq,
            _ => 0,
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Response::Changes { seq, changes, .. } = ask_sock(Request::Wait { since }) {
                since = seq;
                for change in changes {
                    if let Change::Ephemeral { conversation, message } = change {
                        if conversation == general_wait && message.text.contains("Ran /unknown x") {
                            let _ = tx.send(*message);
                            return;
                        }
                    }
                }
            }
        }
    });
    sleep(Duration::from_millis(100));
    let _unknown = world.send(&general, "slash-unk-1", "/unknown x");
    let got = rx.recv_timeout(Duration::from_secs(5)).expect("unknown command handoff is ephemeral");
    assert!(got.ephemeral);
    assert_eq!(got.text, "Ran /unknown x", "what Slack answered is what is shown");
    let ran = world.fake.calls(ALPHA, "chat.command").pop().expect("chat.command called");
    assert_eq!((ran.params["command"].as_str(), ran.params["text"].as_str(), ran.params["channel"].as_str()), ("/unknown", "x", "C0GEN"));
    assert_eq!(got.id, "ephemeral:slash-unk-1");
    assert_eq!(world.fake.calls(ALPHA, "chat.postMessage").len(), post_before, "unknown command must not post as channel text");
    world.until("pending unknown command row is gone", || {
        world.messages(&general).iter().all(|message| message.client_id.as_deref() != Some("slash-unk-1")).then_some(())
    });

    // 3. `/shrug hello` posts `hello ¯\_(ツ)_/¯` via chat.postMessage.
    world.send(&general, "slash-shrug-1", "/shrug hello");
    let shrug = world.until("the shrug to be sent", || {
        world.messages(&general).into_iter().find(|message| {
            message.client_id.as_deref() == Some("slash-shrug-1") && message.state == SendState::Sent
        })
    });
    assert_eq!(shrug.text, "hello ¯\\_(ツ)_/¯");

    // 4. `/topic Ship v2` calls conversations.setTopic, removes temporary pending send, and emits Change::Ephemeral.
    let wait_handle = world.ask(Request::Send {
        conversation: general.clone(),
        client_id: "slash-topic-1".into(),
        text: "/topic Ship v2".into(),
        reply_to: None,
        with: Default::default(),
    });
    assert!(matches!(wait_handle, Response::Sent { .. }));
    world.until("conversations.setTopic called by /topic", || {
        world.fake.calls(ALPHA, "conversations.setTopic").into_iter().find(|c| c.params["topic"] == "Ship v2")
    });
    world.until("pending /topic row cleaned from persistent history", || {
        world.messages(&general).iter().all(|m| m.client_id.as_deref() != Some("slash-topic-1")).then_some(())
    });

    // 5. `/mute` and `/away` map to their documented Slack calls.
    assert!(matches!(
        world.ask(Request::Send {
            conversation: general.clone(),
            client_id: "slash-mute-1".into(),
            text: "/mute".into(),
            reply_to: None,
            with: Default::default(),
        }),
        Response::Sent { .. }
    ));
    world.until("/mute calls setNotifications", || {
        world.fake.calls(ALPHA, "users.prefs.setNotifications").into_iter().find(|c| c.params["name"] == "muted")
    });
    assert!(matches!(
        world.ask(Request::Send {
            conversation: general.clone(),
            client_id: "slash-away-1".into(),
            text: "/away".into(),
            reply_to: None,
            with: Default::default(),
        }),
        Response::Sent { .. }
    ));
    world.until("/away calls users.setPresence", || {
        world.fake.calls(ALPHA, "users.setPresence").into_iter().find(|c| c.params["presence"] == "away")
    });

    // 6. Workspace slash commands: built-ins + cached `commands.list` (fetched once per 24h).
    let acct = alpha("T01ALPHA").account();
    let Response::SlashCommands { commands } = world.ask(Request::SlashCommands { account: acct.clone() }) else {
        panic!("expected SlashCommands");
    };
    assert!(commands.iter().any(|c| c.command == "/me" && c.builtin));
    assert!(commands.iter().any(|c| c.command == "/deploy" && !c.builtin));
    let Response::SlashCommands { commands: cached } = world.ask(Request::SlashCommands { account: acct }) else {
        panic!("expected cached SlashCommands");
    };
    assert_eq!(commands.len(), cached.len());
    assert_eq!(world.fake.calls(ALPHA, "commands.list").len(), 1, "commands.list should be cached 24h");

    // 7. Live ephemeral socket event arrives with ephemeral=true via Change::Ephemeral and is NEVER stored in SQLite.
    let eph_ts = "1760009999.000100";
    let (tx, rx) = std::sync::mpsc::channel();
    let sock = world.dir.join("chat.sock");
    let general_wait = general.clone();
    std::thread::spawn(move || {
        let ask_sock = |req: Request| -> Response {
            let mut stream = ChatStream::connect(&sock).unwrap();
            write_frame(&mut stream, &req).unwrap();
            read_frame(&mut stream).unwrap()
        };
        let mut since = match ask_sock(Request::Status) {
            Response::Status { seq, .. } => seq,
            _ => 0,
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Response::Changes { seq, changes, .. } = ask_sock(Request::Wait { since }) {
                since = seq;
                for ch in changes {
                    if let Change::Ephemeral { conversation, message } = ch {
                        if conversation == general_wait && message.id == eph_ts {
                            let _ = tx.send(*message);
                            return;
                        }
                    }
                }
            }
        }
    });
    sleep(Duration::from_millis(100));
    world.fake.push(ALPHA, json!({
        "type": "message",
        "subtype": "ephemeral",
        "is_ephemeral": true,
        "channel": "C0GEN",
        "user": "U0BOT",
        "ts": eph_ts,
        "text": "Deploy dry-run succeeded (only visible to you)"
    }));
    let got = rx.recv_timeout(Duration::from_secs(5)).expect("ephemeral message delivered via Change::Ephemeral");
    assert!(got.ephemeral);
    assert!(got.text.contains("Deploy dry-run succeeded"));
    assert!(
        world.message(&general, eph_ts).is_none(),
        "ephemeral message must never be persisted in channel history"
    );
}

#[test]
fn slack_all_unreads_fetches_paced_history_on_open_and_marks_read() {
    let world = World::start();
    world.ready();

    // 1. At connect, All Unreads MUST NOT trigger extra `conversations.history` calls with `oldest`.
    let before = world.fake.calls(ALPHA, "conversations.history");
    assert!(
        before.iter().all(|c| c.params.get("oldest").map(String::as_str).unwrap_or("").is_empty()),
        "All Unreads must never run at connect; saw calls: {before:#?}"
    );

    // Confirm #general initially has the coarse `has_unreads` count of 1 from `client.counts`.
    let general = alpha("C0GEN");
    let deploy = alpha("C0DEP");
    let ana = alpha("D0ANA");
    assert_eq!(world.conversation(&general).unwrap().unread, 1);

    // 2. Opening All Unreads for T01ALPHA fetches each unmuted unread conversation once with `oldest`,
    // excluding muted C0RND (0 mentions), and upgrades #general to its real unread count.
    let space = alpha("T01ALPHA");
    let Response::AllUnreads { groups } = world.ask(Request::AllUnreads {
        network: Some(Network::Slack),
        space: Some(space.clone()),
        limit: 15,
    }) else {
        panic!("expected Response::AllUnreads");
    };

    let ids: Vec<&str> = groups.iter().map(|g| g.conversation.key.id.as_str()).collect();
    assert_eq!(ids.len(), 3, "expected 3 unmuted unread conversations (C0GEN, C0DEP, D0ANA), got {ids:?}");
    assert!(ids.contains(&"C0GEN"));
    assert!(ids.contains(&"C0DEP"));
    assert!(ids.contains(&"D0ANA"));
    assert!(!ids.contains(&"C0RND"), "muted channel without mentions must be excluded");

    let gen_group = groups.iter().find(|g| g.conversation.key == general).expect("C0GEN group");
    assert_eq!(gen_group.messages.len(), 5, "C0GEN has 5 messages strictly newer than last_read 1760000100.000100");
    assert_eq!(gen_group.total_unread, 5);
    assert_eq!(world.conversation(&general).unwrap().unread, 5, "real unread count persisted from All Unreads fetch");

    let dep_group = groups.iter().find(|g| g.conversation.key == deploy).expect("C0DEP group");
    assert_eq!(dep_group.messages.len(), 1);
    assert!(dep_group.messages[0].text.contains("approve the rollout"));

    let ana_group = groups.iter().find(|g| g.conversation.key == ana).expect("D0ANA group");
    assert_eq!(ana_group.messages.len(), 1);
    assert!(ana_group.messages[0].text.contains("got a minute?"));

    // Verify exactly 3 new `conversations.history` calls were made with `oldest` (one per unread channel).
    let after = world.fake.calls(ALPHA, "conversations.history");
    let unread_calls: Vec<_> = after
        .iter()
        .filter(|c| !c.params.get("oldest").map(String::as_str).unwrap_or("").is_empty())
        .collect();
    assert_eq!(unread_calls.len(), 3, "expected 3 paced conversations.history calls with oldest, got {unread_calls:#?}");
    for ch in ["C0GEN", "C0DEP", "D0ANA"] {
        assert!(unread_calls.iter().any(|c| c.params.get("channel").map(String::as_str) == Some(ch)));
    }

    // 3. Marking one group read sends exactly one `conversations.mark` and clears it from All Unreads.
    let marks_before = world.fake.calls(ALPHA, "conversations.mark").len();
    let latest_dep = dep_group.messages.last().unwrap().id.clone();
    assert!(matches!(
        world.ask(Request::MarkRead { conversation: deploy.clone(), message_id: latest_dep }),
        Response::Ok
    ));
    world.until("conversations.mark for C0DEP", || {
        let calls = world.fake.calls(ALPHA, "conversations.mark");
        (calls.len() == marks_before + 1 && calls.last().is_some_and(|c| c.params.get("channel").map(String::as_str) == Some("C0DEP")))
            .then_some(())
    });
    assert_eq!(world.conversation(&deploy).unwrap().unread, 0);

    // Re-opening All Unreads now returns only the remaining 2 unread groups.
    let Response::AllUnreads { groups: remaining } = world.ask(Request::AllUnreads {
        network: Some(Network::Slack),
        space: Some(space),
        limit: 15,
    }) else {
        panic!("expected Response::AllUnreads after mark read");
    };
    assert_eq!(remaining.len(), 2);
    assert!(!remaining.iter().any(|g| g.conversation.key == deploy));
}

#[test]
fn slack_records_and_sends_audio_and_video_clips() {
    let world = World::start();
    world.ready();

    assert!(world.account("T01ALPHA").can.voice_notes, "Slack must advertise voice_notes for clip recording");

    let dir = world.dir.with_extension("clips");
    std::fs::create_dir_all(&dir).unwrap();

    // 1. Audio clip recorded as Ogg Opus (.opus) uploads as `slack_audio` (.ogg) with duration & waveform.
    let audio_path = dir.join("voice-42.opus");
    std::fs::write(&audio_path, b"OggS-fake-audio").unwrap();
    let with_audio = protocol::Outgoing {
        files: vec![protocol::OutgoingFile {
            alt: String::new(),
            path: audio_path.to_string_lossy().into_owned(),
            name: String::new(),
            spoiler: false,
            as_file: false,
            original: false,
            view_once: false,
            media: None,
        }],
        voice: Some(protocol::VoiceNote {
            duration: 12_400,
            waveform: vec![0, 128, 255],
        }),
        ..Default::default()
    };
    assert!(matches!(
        world.ask(Request::Send {
            conversation: alpha("C0GEN"),
            client_id: "56101".into(),
            text: "Quick update".into(),
            reply_to: None,
            with: with_audio,
        }),
        Response::Sent { .. }
    ));
    let sent = world.until("audio clip settles", || {
        world
            .messages(&alpha("C0GEN"))
            .into_iter()
            .find(|m| m.client_id.as_deref() == Some("56101") && m.state != SendState::Pending)
    });
    assert_eq!(sent.state, SendState::Sent);
    assert_eq!(sent.attachments.len(), 1);
    assert_eq!(sent.attachments[0].file.kind, MediaKind::Audio);
    assert_eq!(sent.attachments[0].duration, 12);
    assert!(!sent.attachments[0].waveform.is_empty());

    let get_url = world.fake.calls(ALPHA, "files.getUploadURLExternal").pop().unwrap();
    assert_eq!(get_url.params["filename"], "voice-42.ogg");
    assert_eq!(get_url.params.get("subtype").map(String::as_str), Some("slack_audio"));

    let completed = world.fake.calls(ALPHA, "files.completeUploadExternal").pop().unwrap();
    let files: Value = serde_json::from_str(&completed.params["files"]).unwrap();
    assert_eq!(files[0]["subtype"], "slack_audio");
    assert_eq!(files[0]["duration_ms"], 12_400);
    assert_eq!(files[0]["audio_wave_samples"], json!([0, 50, 100]));

    // 2. Voice clip exceeding Slack's 5-minute cap is refused cleanly.
    let too_long = protocol::Outgoing {
        files: vec![protocol::OutgoingFile {
            path: audio_path.to_string_lossy().into_owned(),
            ..Default::default()
        }],
        voice: Some(protocol::VoiceNote {
            duration: 300_001,
            waveform: vec![64],
        }),
        ..Default::default()
    };
    assert!(matches!(
        world.ask(Request::Send {
            conversation: alpha("C0GEN"),
            client_id: "56102".into(),
            text: String::new(),
            reply_to: None,
            with: too_long,
        }),
        Response::Sent { .. }
    ));
    let refused = world.until("overlong clip fails", || {
        world
            .messages(&alpha("C0GEN"))
            .into_iter()
            .find(|m| m.client_id.as_deref() == Some("56102") && m.state != SendState::Pending)
    });
    assert!(
        matches!(&refused.state, SendState::Failed { reason } if reason.contains("5 minutes")),
        "{:?}",
        refused.state
    );

    // 3. Video clip with duration metadata uploads as `slack_video`.
    let video_path = dir.join("demo-clip.mp4");
    std::fs::write(&video_path, b"ftypmp42-fake-video").unwrap();
    let with_video = protocol::Outgoing {
        files: vec![protocol::OutgoingFile {
            path: video_path.to_string_lossy().into_owned(),
            media: Some(protocol::OutgoingMedia {
                duration_ms: Some(45_000),
                width: Some(1280),
                height: Some(720),
                ..Default::default()
            }),
            ..Default::default()
        }],
        ..Default::default()
    };
    assert!(matches!(
        world.ask(Request::Send {
            conversation: alpha("C0GEN"),
            client_id: "56103".into(),
            text: "Walkthrough".into(),
            reply_to: None,
            with: with_video,
        }),
        Response::Sent { .. }
    ));
    let video_sent = world.until("video clip settles", || {
        world
            .messages(&alpha("C0GEN"))
            .into_iter()
            .find(|m| m.client_id.as_deref() == Some("56103") && m.state != SendState::Pending)
    });
    assert_eq!(video_sent.state, SendState::Sent);
    assert_eq!(video_sent.attachments.len(), 1);
    assert_eq!(video_sent.attachments[0].file.kind, MediaKind::Video);
    assert_eq!(video_sent.attachments[0].duration, 45);
    let vid_url = world.fake.calls(ALPHA, "files.getUploadURLExternal").pop().unwrap();
    assert_eq!(vid_url.params.get("subtype").map(String::as_str), Some("slack_video"));
}

#[test]
fn slack_refuses_a_pdf_voice_note_instead_of_uploading_it_as_audio() {
    let world = World::start();
    world.ready();

    let dir = world.dir.with_extension("pdf-clip");
    std::fs::create_dir_all(&dir).unwrap();
    let pdf_path = dir.join("report.pdf");
    std::fs::write(&pdf_path, b"%PDF-1.4 not a clip").unwrap();
    let with_pdf = protocol::Outgoing {
        files: vec![protocol::OutgoingFile {
            path: pdf_path.to_string_lossy().into_owned(),
            name: "report.pdf".into(),
            ..Default::default()
        }],
        voice: Some(protocol::VoiceNote {
            duration: 1_000,
            waveform: vec![10, 20],
        }),
        ..Default::default()
    };
    assert!(matches!(
        world.ask(Request::Send {
            conversation: alpha("C0GEN"),
            client_id: "56104".into(),
            text: String::new(),
            reply_to: None,
            with: with_pdf,
        }),
        Response::Sent { .. }
    ));
    let refused = world.until("pdf voice note fails", || {
        world
            .messages(&alpha("C0GEN"))
            .into_iter()
            .find(|m| m.client_id.as_deref() == Some("56104") && m.state != SendState::Pending)
    });
    assert!(
        matches!(&refused.state, SendState::Failed { reason } if reason == "Slack refused this clip. Only audio and video can be clips."),
        "{:?}",
        refused.state
    );
    let uploads = world.fake.calls(ALPHA, "files.getUploadURLExternal");
    assert!(
        uploads.iter().all(|call| call.params.get("subtype").map(String::as_str) != Some("slack_audio")),
        "files.getUploadURLExternal must not be called with subtype=slack_audio: {uploads:?}"
    );
    assert!(
        uploads.iter().all(|call| call.params.get("filename").map(String::as_str) != Some("report.pdf")),
        "report.pdf must not be uploaded as a file: {uploads:?}"
    );
}

#[test]
fn slack_clip_transcript_vtt_and_transcoded_video() {
    let world = World::start();
    world.ready();
    let general = alpha("C0GEN");
    let _ = world.messages(&general);

    let ts = "1760000950.000950";
    let event = json!({
        "type": "message",
        "channel": "C0GEN",
        "user": "U0ANA",
        "text": "",
        "ts": ts,
        "event_ts": ts,
        "files": [
            {
                "id": "F0CLIP1",
                "name": "standup.ogg",
                "title": "Standup update",
                "mimetype": "audio/ogg",
                "subtype": "slack_audio",
                "size": 42_000,
                "duration_ms": 7_500,
                "audio_wave_samples": [10, 50, 90, 40],
                "url_private": format!("{}/files-pri/T01ALPHA-F0CLIP1/standup.ogg", world.fake.base),
                "vtt": format!("{}/files-pri/T01ALPHA-F0CLIP1/transcript.vtt", world.fake.base),
                "transcription": {
                    "status": "complete",
                    "preview": { "content": "Quick deploy update for everyone." }
                }
            },
            {
                "id": "F0VID1",
                "name": "walkthrough.mov",
                "title": "Walkthrough",
                "mimetype": "video/quicktime",
                "subtype": "slack_video",
                "size": 25_000_000,
                "duration_ms": 30_000,
                "url_private": format!("{}/files-pri/T01ALPHA-F0VID1/original.mov", world.fake.base),
                "mp4": format!("{}/files-pri/T01ALPHA-F0VID1/transcoded.mp4", world.fake.base),
                "thumb_video": format!("{}/files-tmb/T01ALPHA-F0VID1/thumb.jpg", world.fake.base),
                "vtt": format!("{}/files-pri/T01ALPHA-F0VID1/captions.vtt", world.fake.base),
                "transcription": {
                    "status": "complete",
                    "preview": "Demo preview"
                }
            }
        ]
    });
    world.fake.push(ALPHA, event);

    let msg = world.until("clip message stored", || world.message(&general, ts));
    assert_eq!(msg.attachments.len(), 2);

    // 1. Audio clip carries transcript preview/status and lazy VTT MediaFile, never eagerly fetched.
    let audio = &msg.attachments[0];
    assert_eq!(audio.file.kind, MediaKind::Audio);
    assert_eq!(audio.duration, 7);
    let tr = audio.transcript.as_ref().expect("audio clip transcript");
    assert_eq!(tr.status, "complete");
    assert_eq!(tr.preview, "Quick deploy update for everyone.");
    assert!(tr.lines.is_empty(), "full lines must be fetched lazily, not stored eagerly");
    let vtt_file = tr.file.as_ref().expect("vtt MediaFile registered");
    assert_eq!(vtt_file.id, "F0CLIP1:vtt");
    assert!(
        world.fake.file("/files-pri/T01ALPHA-F0CLIP1/transcript.vtt").is_none(),
        "VTT must not be fetched until the user opens the transcript"
    );

    // 2. On-demand Request::Fetch downloads the VTT with session headers and parses into timed cues.
    let landed = world.fetched(&general, &vtt_file.id, None);
    let path = landed.path.as_deref().expect("vtt landed on disk");
    let vtt_call = world
        .fake
        .file("/files-pri/T01ALPHA-F0CLIP1/transcript.vtt")
        .expect("vtt fetched on demand");
    assert_eq!(vtt_call.token, ALPHA);
    assert!(vtt_call.cookie.contains(COOKIE));
    let raw = std::fs::read_to_string(path).unwrap();
    let lines = protocol::parse_webvtt(&raw);
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0].start_ms, 500);
    assert_eq!(lines[0].text, "Ana: Quick deploy update for everyone.");
    assert_eq!(lines[1].start_ms, 3_500);
    assert_eq!(protocol::active_caption(&lines, 4_000).map(|l| l.text.as_str()), Some("Canary is green and traffic is at 50%."));

    // 3. Video clip prefers the smaller transcoded `mp4` copy over the raw `url_private` upload.
    let video = &msg.attachments[1];
    assert_eq!(video.file.kind, MediaKind::Video);
    assert_eq!(video.transcript.as_ref().unwrap().preview, "Demo preview");
    let _landed_vid = world.fetched(&general, &video.file.id, None);
    assert!(
        world.fake.file("/files-pri/T01ALPHA-F0VID1/transcoded.mp4").is_some(),
        "must prefer transcoded mp4 copy over original mov"
    );
    assert!(
        world.fake.file("/files-pri/T01ALPHA-F0VID1/original.mov").is_none(),
        "must not fetch original mov when transcoded mp4 exists"
    );
}

#[test]
fn slack_hide_read_channels_pref_keeps_channel_sections_visible_and_unknown_updated_not_quiet() {
    let world = World::start_with(|fake| {
        *fake.prefs_override.lock().unwrap() = Some(json!({
            "ok": true,
            "prefs": {
                "muted_channels": "C0RND",
                "sidebar_behavior": "hide_read_channels"
            }
        }));
        fake.extra_conversations.lock().unwrap().push(json!({
            "id": "C0NEW",
            "name": "brand-new",
            "is_channel": true,
            "is_private": false,
            "is_member": true
        }));
    });
    world.ready();
    let space = alpha("T01ALPHA");
    let (groups, rows) = world.until("the Slack tree to load with all sections and channels", || {
        let (groups, rows) = world.tree(&space)?;
        rows.iter().any(|row| row.key.id == "C0NEW").then_some((groups, rows))
    });
    assert!(
        groups.iter().all(|group| !group.unread_only),
        "Slack workspace-wide sidebar_behavior must not mark sections unread_only: {groups:?}"
    );
    assert!(rows.iter().any(|row| row.key.id == "C0GEN" && row.title == "#general"));
    assert!(rows.iter().any(|row| row.key.id == "C0DEP" && row.title == "#deploys"));
    let brand_new = rows.iter().find(|row| row.key.id == "C0NEW").expect("#brand-new present in tree");
    assert_eq!(brand_new.updated, 0);
    assert!(!brand_new.quiet, "a channel with unknown updated=0 must not be marked quiet");
}

fn history_seq(world: &World) -> u64 {
    match world.ask(Request::Status) {
        Response::Status { seq, .. } => seq,
        other => panic!("{other:?}"),
    }
}

fn wait_history_check(world: &World, since: &mut u64, conversation: &Key, want: HistoryCheck) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match world.ask(Request::Wait { since: *since }) {
            Response::Changes { seq, changes, .. } => {
                *since = seq;
                if changes.iter().any(|change| *change == Change::History { conversation: conversation.clone(), check: want }) {
                    return;
                }
            }
            other => panic!("{other:?}"),
        }
        assert!(Instant::now() < deadline, "timed out waiting for a history check {want:?}");
    }
}

#[test]
fn opening_a_slack_thread_reports_checking_then_current() {
    let world = World::start();
    world.ready();
    let thread = alpha("C0GEN:[PHONE].000200");
    let gate = Gate::new();
    *world.fake.gate.lock().unwrap() = Some(("conversations.replies".to_owned(), gate.clone()));
    let mut seq = history_seq(&world);
    let answer = world.ask(Request::Messages { conversation: thread.clone(), page: Page::Newest, limit: 10 });
    assert!(matches!(answer, Response::Messages { .. }), "{answer:?}");
    wait_history_check(&world, &mut seq, &thread, HistoryCheck::Checking);
    gate.release();
    wait_history_check(&world, &mut seq, &thread, HistoryCheck::Current);
}

#[test]
fn opening_a_slack_channel_reports_failed_when_slack_refuses_history() {
    let world = World::start();
    world.ready();
    let channel = alpha("C0RND");
    world.until("the channel row", || world.conversation(&channel));
    world.fake.refusing.lock().unwrap().insert("conversations.history".to_owned(), "channel_not_found".to_owned());
    let gate = Gate::new();
    *world.fake.gate.lock().unwrap() = Some(("conversations.history".to_owned(), gate.clone()));
    let mut seq = history_seq(&world);
    let answer = world.ask(Request::Messages { conversation: channel.clone(), page: Page::Newest, limit: 10 });
    assert!(matches!(answer, Response::Messages { .. }), "{answer:?}");
    wait_history_check(&world, &mut seq, &channel, HistoryCheck::Checking);
    gate.release();
    wait_history_check(&world, &mut seq, &channel, HistoryCheck::Failed);
}
