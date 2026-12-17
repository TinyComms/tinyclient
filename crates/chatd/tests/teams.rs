//! Runs the real chatd against a local fake of Teams and asks it, over its own socket, what the
//! shell would ask.
//!
//! The fake is one HTTP server on localhost that is also the push socket. It stands in for
//! Microsoft's sign-in service, Teams' front door, the chat service, the middle tier, presence,
//! the media store, trouter and the registrar, answers from the hand-written payloads in
//! `fixtures/teams/`, records what it was sent, and pushes events when a test tells it to.
//! Nothing here reaches Microsoft, the keychain or the real support directory.
//!
//! What this proves is that the adapter does what its notes say against payloads shaped the way
//! working clients document them. It proves nothing about Teams itself: see `teams.rs`.

use base64::Engine;
use protocol::{
    read_frame, write_frame, Badge, CallSupport, Change, Conversation, ConversationKind, Group,
    Key, Link, MediaKind, MeetingResponse, MentionKind, Message, MessageKind, Network, Page, Presence, Relation,
    Request, Response, SendState, Style, Watching,
};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use protocol::ChatStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Mutex};
use std::thread::sleep;
use std::time::{Duration, Instant};
use tungstenite::handshake::server::{Request as Upgrade, Response as Upgraded};

fn agent() -> &'static str {
    chatd::adapters::net::browser()
}
const HOME: &str = "11111111-1111-4111-8111-111111111111";
const GUEST: &str = "22222222-2222-4222-8222-222222222222";
const ME: &str = "8:orgid:00000000-0000-4000-8000-0000000000aa";
const ANA: &str = "8:orgid:00000000-0000-4000-8000-0000000000a1";
const BEN: &str = "8:orgid:00000000-0000-4000-8000-0000000000b2";
const DEE: &str = "8:orgid:00000000-0000-4000-8000-0000000000d4";
/// The Platform team, whose General channel has the team's own id, as on Teams.
const GENERAL: &str = "19:platform0general@thread.tacv2";
const DEPLOYS: &str = "19:platform0deploys@thread.tacv2";
const CHAT_ANA: &str = "19:00000000-0000-4000-8000-0000000000a1_00000000-0000-4000-8000-0000000000aa@unq.gbl.spaces";
const CHAT_DEE: &str = "19:00000000-0000-4000-8000-0000000000aa_00000000-0000-4000-8000-0000000000d4@unq.gbl.spaces";
/// The post in General the fixtures hang a reply chain off.
const ROOT: &str = "1760000200200";
/// A chain of 450 replies, paged 200 at a time, and a second chain opened at an old reply.
const LONG: &str = "1760000400400";
const JUMP: &str = "1760000410410";
const LONG_REPLIES: u64 = 450;

/// Reply `n` in the long-chain fake. 1 is the oldest reply and 450 the newest.
fn reply_at(n: u64) -> u64 {
    1_760_001_000_000 + n * 1000
}
const PNG: &[u8] = b"\x89PNG\r\n\x1a\nnot really";
/// What the fake returns for a shared spreadsheet, so a fetch can be told from a sign-in page.
const SHEET: &[u8] = b"PK\x03\x04shared-file";

/// One request the fake received.
#[derive(Clone, Debug)]
struct Call {
    method: String,
    /// The path as sent, and with its escapes read.
    raw: String,
    path: String,
    query: String,
    headers: HashMap<String, String>,
    body: String,
}

impl Call {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or(Value::Null)
    }
}

struct Reply {
    status: &'static str,
    headers: Vec<(&'static str, String)>,
    kind: &'static str,
    body: Vec<u8>,
}

fn ok(body: Value) -> Reply {
    answer("200 OK", body)
}

fn answer(status: &'static str, body: Value) -> Reply {
    Reply {
        status,
        headers: Vec::new(),
        kind: "application/json",
        body: body.to_string().into_bytes(),
    }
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

fn form(body: &str) -> HashMap<String, String> {
    let pairs = body.split('&').filter_map(|pair| pair.split_once('='));
    pairs.map(|(name, value)| (unescape(name), unescape(value))).collect()
}

fn iso(ms: u64) -> String {
    // Only the id is read for the time; this is here because Teams always sends one.
    format!("2026-10-09T09:00:{:02}.{:03}0000Z", (ms / 1000) % 60, ms % 1000)
}

/// One of the chat service's message objects.
fn message(conversation: &str, root: Option<&str>, id: u64, from: &str, name: &str, content: &str) -> Value {
    let chain = root.map_or_else(String::new, |root| format!(";messageid={root}"));
    json!({
        "id": id.to_string(), "sequenceId": id % 1000, "clientmessageid": (id * 7919).to_string(), "version": id.to_string(),
        "conversationid": conversation,
        "conversationLink": format!("https://emea.ng.msg.teams.microsoft.com/v1/users/ME/conversations/{conversation}{chain}"),
        "type": "Message", "messagetype": "RichText/Html", "contenttype": "text", "content": content, "amsreferences": [],
        "from": format!("https://emea.ng.msg.teams.microsoft.com/v1/users/ME/contacts/{from}"), "imdisplayname": name,
        "composetime": iso(id), "originalarrivaltime": iso(id), "properties": {},
    })
}

/// One page of a 450-reply chain, newest first. The first page's cursor is `chaincursor1`,
/// the second's is `chaincursor2`, and the page that reaches reply 1 has no cursor.
fn long_chain(root: &str, query: &str) -> Value {
    let end = query.split('&').find_map(|pair| pair.strip_prefix("endTime=")).and_then(|text| text.parse::<u64>().ok());
    let cursor = query.split('&').find_map(|pair| pair.strip_prefix("syncState="));
    let mut hi = match cursor {
        Some("chaincursor1") => 250,
        Some("chaincursor2") => 50,
        Some(_) => 0,
        None => LONG_REPLIES,
    };
    if let Some(end) = end {
        while hi > 0 && reply_at(hi) >= end {
            hi -= 1;
        }
    }
    if hi == 0 {
        return json!({"messages": [], "_metadata": {}});
    }
    let lo = hi.saturating_sub(199).max(1);
    let mut messages = Vec::new();
    for n in (lo..=hi).rev() {
        messages.push(message(GENERAL, Some(root), reply_at(n), BEN, "Ben Okafor", &format!("<p>reply {n}</p>")));
    }
    if lo == 1 {
        let post = root.parse().unwrap_or(0);
        messages.push(message(GENERAL, Some(root), post, BEN, "Ben Okafor", "<p>long thread</p>"));
    }
    let mut body = json!({"messages": messages, "_metadata": {}});
    if lo > 1 {
        let next = if lo > 51 { "chaincursor1" } else { "chaincursor2" };
        body["_metadata"]["backwardLink"] = json!(format!("https://example.invalid/messages?syncState={next}"));
    }
    body
}

struct Fake {
    /// `http://127.0.0.1:port`, standing in for every Microsoft host.
    base: String,
    calls: Mutex<Vec<Call>>,
    minted: AtomicU32,
    /// Every token minted: tenant, audience, the refresh token presented, the one issued.
    tokens: Mutex<Vec<(String, String, String, String)>>,
    /// Paths answered 401 once, as a service does to a token it no longer takes.
    stale: Mutex<Vec<&'static str>>,
    socket: Mutex<Option<Sender<String>>>,
    /// The push socket's handshakes, and the frames chatd sent on it.
    shakes: Mutex<Vec<(String, HashMap<String, String>)>>,
    heard: Mutex<Vec<String>>,
    pushed: AtomicU32,
    posted: AtomicU32,
    mailbox_ooo: Mutex<Value>,
    /// Dynamic thread pinnedMessages JSON per thread id (for #655).
    pinned: Mutex<HashMap<String, Value>>,
    /// Saved messages in 48:saved (for #655).
    saved: Mutex<Vec<Value>>,
    /// Dynamically created group threads (for #619).
    threads: Mutex<HashMap<String, Value>>,
    /// Blocked user MRIs (for #621).
    blocked: Mutex<Vec<String>>,
    /// Teams joined via public browse or join code (for #629).
    extra_teams: Mutex<Vec<Value>>,
    /// Channels created inside teams (for #629).
    extra_channels: Mutex<HashMap<String, Vec<Value>>>,
    /// Channels whose delete Teams refuses with a 403 (for #629).
    refused_deletes: Mutex<Vec<String>>,
    /// Team ids left by the user (for #629).
    left_teams: Mutex<Vec<String>>,
    /// Thread ids for which `GET /v1/threads/{id}` returns 500 (for transient-failure tests).
    fail_describe: Mutex<Vec<String>>,
    /// Optional replacement payload for `/api/csa/api/v1/teams/users/me`.
    teams_override: Mutex<Option<Value>>,
}

impl Fake {
    fn start() -> Arc<Fake> {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let fake = Arc::new(Fake {
            base: format!("http://{}", listener.local_addr().unwrap()),
            calls: Mutex::default(),
            minted: AtomicU32::new(0),
            tokens: Mutex::default(),
            stale: Mutex::new(vec!["/api/csa/api/v1/teams/users/me"]),
            socket: Mutex::default(),
            shakes: Mutex::default(),
            heard: Mutex::default(),
            pushed: AtomicU32::new(0),
            posted: AtomicU32::new(0),
            mailbox_ooo: Mutex::new(json!({
                "status": "disabled",
                "externalAudience": "none",
                "internalReplyMessage": "",
                "externalReplyMessage": "",
            })),
            pinned: Mutex::new(HashMap::from([(
                CHAT_ANA.to_owned(),
                json!([{"messageId": "1760000500100", "pinnedBy": ANA, "pinnedTime": 1_760_000_500_200u64}]),
            )])),
            saved: Mutex::new(vec![json!({
                "id": "1760000500100",
                "type": "Message",
                "messagetype": "RichText/Html",
                "contenttype": "text",
                "content": "<p>Saved deploy checklist</p>",
                "conversationid": "48:saved",
                "from": format!("https://emea.ng.msg.teams.microsoft.com/v1/users/ME/contacts/{ANA}"),
                "imdisplayname": "Ana Ruiz",
                "composetime": iso(1_760_000_500_100),
                "properties": {
                    "sourceConversationId": CHAT_ANA,
                    "sourceMessageId": "1760000500100"
                }
            })]),
            threads: Mutex::default(),
            blocked: Mutex::new(vec![
                "8:orgid:00000000-0000-4000-8000-0000000000bb".to_owned(),
                "8:live:bare_blocked_user".to_owned(),
            ]),
            extra_teams: Mutex::default(),
            extra_channels: Mutex::default(),
            refused_deletes: Mutex::default(),
            left_teams: Mutex::default(),
            fail_describe: Mutex::default(),
            teams_override: Mutex::default(),
        });
        let serving = fake.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let fake = serving.clone();
                std::thread::spawn(move || {
                    // The push socket arrives on the same port: told apart by its first line.
                    let mut first = [0u8; 64];
                    let seen = stream.peek(&mut first).unwrap_or(0);
                    if first[..seen].starts_with(b"GET /socket.io/1/websocket/") {
                        fake.socket(stream)
                    } else {
                        fake.http(stream)
                    }
                });
            }
        });
        fake
    }

    /// A payload from `fixtures/teams/`, with Microsoft's hosts replaced by the fake's.
    fn fixture(&self, name: &str) -> Option<Value> {
        let path = format!("{}/tests/fixtures/teams/{name}.json", env!("CARGO_MANIFEST_DIR"));
        let mut text = std::fs::read_to_string(path).ok()?;
        for (host, at) in [
            ("https://emea.ng.msg.teams.microsoft.com", "/chat"),
            ("https://teams.microsoft.com/api/mt/emea", "/api/mt/emea"),
            ("https://presence.teams.microsoft.com", "/presence"),
            ("https://eu-api.asm.skype.com", "/ams"),
            ("https://eu-prod.asyncgw.teams.microsoft.com/msgsearch", "/msgsearch"),
        ] {
            text = text.replace(host, &format!("{}{at}", self.base));
        }
        Some(serde_json::from_str(&text).unwrap())
    }

    /// What authz hands out: shaped like a token, with our own id as its `skypeid`.
    fn skype_token() -> String {
        let claims = json!({"skypeid": ME.trim_start_matches("8:"), "exp": 1_900_000_000});
        format!("e30.{}.c2ln", base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims.to_string()))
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
            let mut parts = line.split_whitespace();
            let (method, target) = (parts.next().unwrap_or("").to_owned(), parts.next().unwrap_or("/").to_owned());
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
            let (raw, query) = target.split_once('?').map_or((target.as_str(), ""), |(raw, query)| (raw, query));
            let call = Call {
                method,
                raw: raw.to_owned(),
                path: unescape(raw),
                query: query.to_owned(),
                headers,
                body: String::from_utf8_lossy(&body).into_owned(),
            };
            self.calls.lock().unwrap().push(call.clone());
            let reply = self.answer(&call);
            let mut head = format!("HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\n", reply.status, reply.kind, reply.body.len());
            for (name, value) in &reply.headers {
                head.push_str(&format!("{name}: {value}\r\n"));
            }
            head.push_str("\r\n");
            if out.write_all(head.as_bytes()).and_then(|()| out.write_all(&reply.body)).is_err() {
                return;
            }
        }
    }

    fn answer(&self, call: &Call) -> Reply {
        let header = |name: &str| call.headers.get(name).map_or("", String::as_str);
        let path = call.path.as_str();
        let unauthorized = || answer("401 Unauthorized", json!({"message": "Authentication failed."}));
        {
            let mut stale = self.stale.lock().unwrap();
            if let Some(at) = stale.iter().position(|known| *known == path) {
                stale.remove(at);
                return unauthorized();
            }
        }
        let skype = Fake::skype_token();
        let bearer = |audience: &str| header("authorization").starts_with(&format!("Bearer at.{audience}."));
        if let Some(tenant) = path.strip_suffix("/oauth2/v2.0/token") {
            return self.token(tenant.trim_matches('/'), &form(&call.body));
        }
        match path {
            "/api/authsvc/v1.0/authz" | "/api/auth/v1.0/authz/consumer" if bearer("spaces") => {
                let mut authz = self.fixture("authz").unwrap();
                authz["tokens"]["skypeToken"] = skype.into();
                ok(authz)
            }
            "/api/csa/api/v1/teams/users/me" if bearer("csa") && header("x-skypetoken") == skype => {
                let overridden = self.teams_override.lock().unwrap().clone();
                let mut body = overridden.clone().unwrap_or_else(|| self.fixture("teams.users.me").unwrap());
                if overridden.is_none() {
                    let left = self.left_teams.lock().unwrap().clone();
                    let extra_teams = self.extra_teams.lock().unwrap().clone();
                    let extra_channels = self.extra_channels.lock().unwrap().clone();
                    if let Some(teams) = body["teams"].as_array_mut() {
                        teams.retain(|t| t["id"].as_str().is_none_or(|id| !left.iter().any(|l| l == id)));
                        for t in teams.iter_mut() {
                            if let Some(tid) = t["id"].as_str().map(str::to_owned) {
                                if let Some(added) = extra_channels.get(&tid) {
                                    if let Some(chans) = t["channels"].as_array_mut() {
                                        chans.extend(added.iter().cloned());
                                    }
                                }
                            }
                        }
                        teams.extend(extra_teams);
                    }
                }
                ok(body)
            }
            _ if path.starts_with("/api/csa/api/v1/teams/") && path.ends_with("/channels") && bearer("csa") && header("x-skypetoken") == skype => {
                let tid = path
                    .trim_start_matches("/api/csa/api/v1/teams/")
                    .trim_end_matches("/channels");
                let body = self.fixture("teams.users.me").unwrap();
                let mut chans: Vec<Value> = body["teams"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .find(|t| t["id"].as_str() == Some(tid))
                    .and_then(|t| t["channels"].as_array())
                    .cloned()
                    .unwrap_or_default();
                if let Some(added) = self.extra_channels.lock().unwrap().get(tid) {
                    chans.extend(added.iter().cloned());
                }
                ok(json!({"channels": chans}))
            }
            "/v4/a" if header("x-skypetoken") == skype => ok(json!({
                "socketio": format!("{}/", self.base), "surl": format!("{}/v4/f/abc123/", self.base),
                "url": format!("{}/v4/f/abc123/", self.base), "ttl": 587_000, "ccid": "cc-1",
                "connectparams": {"sr": "abc123", "issuer": "prod-2", "sp": "connect", "se": "1760600000000", "st": "1760000000000", "sig": "c2VjcmV0K3NpZw=="},
            })),
            "/socket.io/1/" if header("x-skypetoken") == skype => Reply {
                status: "200 OK",
                headers: Vec::new(),
                kind: "text/plain",
                body: b"sid-42:180:180:websocket,xhr-polling".to_vec(),
            },
            "/registrar/prod/V2/registrations" if bearer("spaces") && header("x-skypetoken") == skype => answer("202 Accepted", json!({})),
            _ if call.method == "DELETE"
                && path.starts_with("/registrar/prod/V2/registrations/")
                && bearer("spaces")
                && header("x-skypetoken") == skype =>
            {
                answer("202 Accepted", json!({}))
            }
            _ if path.starts_with("/chat/") => {
                if header("authentication") != format!("skypetoken={skype}") {
                    return unauthorized();
                }
                self.chat(call, &path["/chat".len()..])
            }
            _ if path.starts_with("/api/mt/emea/") && bearer("spaces") && header("x-skypetoken") == skype => self.middle(call),
            // Someone whose presence Teams will not give out just now: a 429, a second after.
            "/presence/v1/presence/getpresence/" if bearer("presence") && call.body.contains("limit-me") => {
                let mut limited = answer("429 Too Many Requests", json!({"errorCode": 429, "message": "API calls quota exceeded!"}));
                limited.headers.push(("Retry-After", "1".to_owned()));
                limited
            }
            "/presence/v1/presence/getpresence/" if bearer("presence") => ok(self.fixture("presence").unwrap()),
            "/presence/v1/me/forceavailability/" if bearer("presence") => ok(json!({})),
            "/presence/v1/me/publishnote" if bearer("presence") => ok(json!({})),
            _ if path.starts_with("/msgsearch") && bearer("substrate") => self.search_endpoint(call),
            _ if path.starts_with("/graph/v1.0/shares/") && path.contains(&format!("u!{}", base64::engine::general_purpose::URL_SAFE_NO_PAD.encode("https://example.sharepoint.com/:t:/s/Ops/fixture"))) && bearer("graph") => {
                self.graph(call, &path["/graph".len()..])
            }
            // A shared file's bytes. The cache asks Graph's shares route; this stands in for it.
            _ if call.method == "GET" && path.contains("/shares/u!") && path.ends_with("/driveItem/content") => Reply {
                status: "200 OK",
                headers: Vec::new(),
                kind: "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
                body: SHEET.to_vec(),
            },
            _ if path.starts_with("/graph/") && bearer("graph") => self.graph(call, &path["/graph".len()..]),
            _ if path.starts_with("/upload/") => self.upload(call),
            _ if path == "/ams/v1/objects" && call.method == "POST" && call.json()["type"] == "pish/audio" => {
                if header("authorization") != format!("skype_token {skype}") {
                    return unauthorized();
                }
                answer("201 Created", json!({"id": "0-weu-d1-sentvoice"}))
            }
            _ if path.starts_with("/ams/v1/objects/") && path.ends_with("/content/audio") && call.method == "PUT" => {
                if header("authorization") != format!("skype_token {skype}") {
                    return unauthorized();
                }
                answer("201 Created", json!({}))
            }
            _ if path.starts_with("/ams/v1/objects/") && path.ends_with("/views/audio") => Reply {
                status: "200 OK",
                headers: Vec::new(),
                kind: "audio/ogg",
                body: b"OggSfake-voice-bytes".to_vec(),
            },
            _ if path.starts_with("/ams/v1/objects/") && path.ends_with("/views/video") => Reply {
                status: "200 OK",
                headers: Vec::new(),
                kind: "video/mp4",
                body: b"\x00\x00\x00\x18ftypmp42video".to_vec(),
            },
            _ if path.starts_with("/ams/v1/objects") && (call.method == "POST" || call.method == "PUT") => {
                if header("authorization") != format!("skype_token {skype}") {
                    return unauthorized();
                }
                if call.method == "POST" && path == "/ams/v1/objects" {
                    let n = self.posted.fetch_add(1, Ordering::Relaxed) + 1;
                    return answer("201 Created", json!({"id": format!("0-neu-d1-img{n}")}));
                }
                if call.method == "PUT" && path.ends_with("/content/imgpsh") {
                    return answer("201 Created", json!({}));
                }
                answer("404 Not Found", json!({"errorCode": 404, "message": "not here"}))
            }
            _ if path.starts_with("/ams/") || path.contains("/profilepicturev2") => Reply {
                status: "200 OK",
                headers: Vec::new(),
                kind: "image/png",
                body: PNG.to_vec(),
            },
            "/api/authsvc/v1.0/authz" | "/api/csa/api/v1/teams/users/me" | "/v4/a" | "/socket.io/1/" | "/registrar/prod/V2/registrations" => unauthorized(),
            _ => answer("404 Not Found", json!({"errorCode": 404, "message": "not here"})),
        }
    }

    /// Microsoft's token service: an access token for the audience asked for and the next
    /// refresh token, or the refusal a tenant gives a grant it has ended.
    fn token(&self, tenant: &str, asked: &HashMap<String, String>) -> Reply {
        let presented = asked.get("refresh_token").cloned().unwrap_or_default();
        let scope = asked.get("scope").cloned().unwrap_or_default();
        let audience = match scope.as_str() {
            scope if scope.starts_with("https://mtsvc.fl.teams.microsoft.com/teams.mt.readwrite") => "spaces",
            scope if scope.starts_with("https://api.spaces.skype.com/.default ")
                || scope.starts_with("https://gov.teams.microsoft.us/.default ")
                || scope.starts_with("https://dod.teams.microsoft.us/.default ")
                || scope.starts_with("https://teams.microsoftonline.cn/.default ") => "spaces",
            scope if scope.starts_with("https://chatsvcagg.teams.microsoft.com/.default ")
                || scope.starts_with("https://chatsvcagg.gov.teams.microsoft.us/.default ")
                || scope.starts_with("https://chatsvcagg.dod.teams.microsoft.us/.default ")
                || scope.starts_with("https://chatsvcagg.teams.microsoftonline.cn/.default ") => "csa",
            scope if scope.starts_with("https://presence.teams.microsoft.com/.default ")
                || scope.starts_with("https://presence.gov.teams.microsoft.us/.default ")
                || scope.starts_with("https://presence.dod.teams.microsoft.us/.default ")
                || scope.starts_with("https://presence.teams.microsoftonline.cn/.default ") => "presence",
            scope if scope.starts_with("https://graph.microsoft.com/.default ")
                || scope.starts_with("https://graph.microsoft.us/.default ")
                || scope.starts_with("https://dod-graph.microsoft.us/.default ")
                || scope.starts_with("https://microsoftgraph.chinacloudapi.cn/.default ") => "graph",
            scope if scope.starts_with("https://substrate.office.com/.default ") => "substrate",
            _ => return answer("400 Bad Request", json!({"error": "invalid_scope", "error_description": "AADSTS70011: The provided value for the input parameter 'scope' is not valid."})),
        };
        let personal = scope.starts_with("https://mtsvc.fl.teams.microsoft.com/teams.mt.readwrite");
        let client_ok = if personal {
            asked.get("client_id").map(String::as_str) == Some("8ec6bc83-69c8-4392-8f08-b3c986009232")
        } else {
            asked.get("client_id").map(String::as_str) == Some("1fec8e78-bce4-4aaf-ab1b-5451cc387264")
        };
        let shaped = asked.get("grant_type").map(String::as_str) == Some("refresh_token")
            && client_ok
            && scope.ends_with(" openid profile offline_access");
        if tenant == GUEST || !shaped || !presented.starts_with("rt-") {
            return answer("400 Bad Request", json!({
                "error": "invalid_grant",
                "error_description": "AADSTS700082: The refresh token has expired due to inactivity. Trace ID: 0a1b Correlation ID: 2c3d",
                "error_codes": [700082],
            }));
        }
        let number = self.minted.fetch_add(1, Ordering::Relaxed) + 1;
        let issued = format!("rt-{number}");
        self.tokens.lock().unwrap().push((tenant.to_owned(), audience.to_owned(), presented, issued.clone()));
        ok(json!({
            "token_type": "Bearer", "scope": scope, "expires_in": 3599, "ext_expires_in": 3599,
            "access_token": format!("at.{audience}.{number}"), "refresh_token": issued, "id_token": "e30.e30.c2ln",
        }))
    }

    /// The chat service. `path` is what follows its address.
    fn chat(&self, call: &Call, path: &str) -> Reply {
        if path == "/v1/threads" && call.method == "POST" {
            let body = call.json();
            let unique = body["properties"]["uniquerosterthread"] == true;
            let thread_id = if unique {
                CHAT_DEE.to_owned()
            } else if body["properties"]["topic"] == "On-Call" {
                // The tag-chat fixture has a fixed id.
                "19:tagchat@thread.v2".to_owned()
            } else {
                let mut threads = self.threads.lock().unwrap();
                let id = format!("19:newgrp{}@thread.v2", threads.len() + 1);
                let members = body["members"].clone();
                let properties = body["properties"].clone();
                threads.insert(
                    id.clone(),
                    json!({
                        "id": id,
                        "properties": properties,
                        "members": members,
                    }),
                );
                id
            };
            let mut created = answer("201 Created", json!({}));
            created.headers.push(("Location", format!("{}/chat/v1/threads/{thread_id}", self.base)));
            return created;
        }
        if let Some(thread) = path.strip_prefix("/v1/threads/").and_then(|rest| rest.strip_suffix("/consumptionhorizons")) {
            // Everyone else in the launch chat has read past my last message there.
            let horizons = match thread {
                "19:grp2@thread.v2" => json!([
                    {"id": ME, "consumptionhorizon": "1759000000000;1759000001000;1"},
                    {"id": BEN, "consumptionhorizon": "1759000000000;1759000002000;1"},
                    {"id": "8:orgid:00000000-0000-4000-8000-0000000000c3", "consumptionhorizon": "1759000000500;1759000003000;1"},
                ]),
                _ => json!([]),
            };
            return ok(json!({"id": thread, "consumptionhorizons": horizons}));
        }
        if let Some(thread) = path.strip_prefix("/v1/threads/") {
            if call.method == "DELETE" && thread.contains("/members/") {
                if let Some((tid, mri)) = thread.split_once("/members/") {
                    if tid == "19:lastowner@thread.tacv2" {
                        return answer("403 Forbidden", json!({"errorCode": 403, "message": "last owner cannot leave"}));
                    }
                    if mri == ME && (tid.contains("@thread.tacv2") || tid.contains("@thread.skype")) {
                        let mut left = self.left_teams.lock().unwrap();
                        if !left.iter().any(|l| l == tid) {
                            left.push(tid.to_owned());
                        }
                    }
                    if let Some(existing) = self.threads.lock().unwrap().get_mut(tid) {
                        if let Some(arr) = existing["members"].as_array_mut() {
                            arr.retain(|m| m["id"].as_str() != Some(mri));
                        }
                    }
                }
                return ok(json!({}));
            }
            if call.method == "PUT" {
                if let Some((tid, mri)) = thread.split_once("/members/") {
                    let body = call.json();
                    if tid == "19:eng0general@thread.tacv2" && mri == ME {
                        let mut extra = self.extra_teams.lock().unwrap();
                        if !extra.iter().any(|t| t["id"].as_str() == Some(tid)) {
                            extra.push(json!({
                                "id": tid,
                                "displayName": "Engineering",
                                "isFavorite": true,
                                "isDeleted": false,
                                "isArchived": false,
                                "tenantId": HOME,
                                "teamSiteInformation": {"groupId": "e0873025-0000-4000-8000-00000000e199"},
                                "channels": [{
                                    "id": tid,
                                    "displayName": "General",
                                    "parentTeamId": tid,
                                    "isGeneral": true,
                                    "isFavorite": true,
                                    "isMember": true,
                                    "isDeleted": false,
                                    "isArchived": false,
                                    "channelType": 0
                                }]
                            }));
                        }
                    }
                    if let Some(existing) = self.threads.lock().unwrap().get_mut(tid) {
                        if let Some(arr) = existing["members"].as_array_mut() {
                            if !arr.iter().any(|m| m["id"].as_str() == Some(mri)) {
                                arr.push(json!({"id": mri, "role": body["role"].as_str().unwrap_or("Admin")}));
                            }
                        }
                    }
                    return ok(json!({}));
                }
                if let Some(tid) = thread.strip_suffix("/properties") {
                    if call.query.contains("name=pinnedMessages") {
                        let raw = call.json()["pinnedMessages"].as_str().unwrap_or("[]").to_owned();
                        let parsed: Value = serde_json::from_str(&raw).unwrap_or_else(|_| json!([]));
                        self.pinned.lock().unwrap().insert(tid.to_owned(), parsed);
                        return ok(json!({}));
                    }
                    if call.query.contains("name=topic") {
                        let new_topic = call.json()["topic"].as_str().unwrap_or("").to_owned();
                        if let Some(existing) = self.threads.lock().unwrap().get_mut(tid) {
                            existing["properties"]["topic"] = json!(new_topic);
                        }
                        return ok(json!({}));
                    }
                    if call.query.contains("name=description") {
                        let new_desc = call.json()["description"].as_str().unwrap_or("").to_owned();
                        if let Some(existing) = self.threads.lock().unwrap().get_mut(tid) {
                            existing["properties"]["description"] = json!(new_desc);
                        }
                        return ok(json!({}));
                    }
                }
            }
            if call.method == "GET" && self.fail_describe.lock().unwrap().iter().any(|t| t == thread) {
                return answer("500 Internal Server Error", json!({"errorCode": 500, "message": "transient error"}));
            }
            let mut described = self
                .threads
                .lock()
                .unwrap()
                .get(thread)
                .cloned()
                .or_else(|| match thread {
                    CHAT_DEE => self.fixture("thread.dee"),
                    GENERAL => self.fixture("thread.general"),
                    CHAT_ANA => Some(json!({
                        "id": thread,
                        "properties": {"threadType": "chat", "uniquerosterthread": "true"},
                        "members": [{"id": ME, "role": "Admin"}, {"id": ANA, "role": "Admin"}]
                    })),
                    "19:archive0chat@thread.v2" => Some(json!({
                        "id": thread,
                        "properties": {"threadType": "chat", "topic": "Budget Archive"},
                        "members": [{"id": ME, "role": "Admin"}, {"id": ANA, "role": "Admin"}, {"id": BEN, "role": "Admin"}]
                    })),
                    "19:extreq1@unq.gbl.spaces" => Some(json!({
                        "id": thread,
                        "properties": {
                            "threadType": "chat",
                            "uniquerosterthread": "true",
                            "isExternal": "true",
                            "externalChatState": "pending"
                        },
                        "members": [
                            {"id": ME, "role": "Admin"},
                            {"id": "8:orgid:00000000-0000-4000-8000-0000000000e1", "role": "Admin", "tenantId": "99999999-9999-4999-8999-999999999999"}
                        ]
                    })),
                    "19:extreq2@unq.gbl.spaces" => Some(json!({
                        "id": thread,
                        "properties": {
                            "threadType": "chat",
                            "uniquerosterthread": "true",
                            "isExternal": "true",
                            "externalChatState": "pending"
                        },
                        "members": [
                            {"id": ME, "role": "Admin"},
                            {"id": "8:live:personal_spammer", "role": "Admin"}
                        ]
                    })),
                    "19:tagchat@thread.v2" => Some(json!({
                        "id": thread,
                        "properties": {"threadType": "chat", "topic": "On-Call"},
                        "members": [{"id": ME, "role": "Admin"}, {"id": ANA, "role": "Admin"}, {"id": BEN, "role": "Admin"}]
                    })),
                    "19:grp1@thread.v2" => Some(json!({"id": thread, "properties": {"threadType": "chat"}, "members": [{}, {}, {}]})),
                    "19:meeting_NzQ2YjE@thread.v2" => Some(json!({
                        "id": thread,
                        "properties": {"threadType": "meeting", "meetingInformation": {"subject": "Weekly sync"}},
                        "members": [{}, {}]
                    })),
                    "19:platform0hidden@thread.tacv2" => Some(json!({
                        "id": thread,
                        "properties": {"threadType": "topic", "topic": "Hidden one"},
                        "members": [{"id": ME, "role": "User"}]
                    })),
                    _ => None,
                });
            if let Some(desc) = described.as_mut() {
                if let Some(pins) = self.pinned.lock().unwrap().get(thread) {
                    desc["properties"]["pinnedMessages"] = json!(pins.to_string());
                }
            }
            return described.map_or_else(|| answer("404 Not Found", json!({"errorCode": 404, "message": "no such thread"})), ok);
        }
        let Some(rest) = path.strip_prefix("/v1/users/ME/conversations/") else {
            return answer("404 Not Found", json!({"errorCode": 404, "message": "not here"}));
        };
        let (conversation, tail) = rest.split_once('/').unwrap_or((rest, ""));
        match (call.method.as_str(), tail) {
            ("GET", "messages") => {
                if conversation == "48:calllogs" {
                    if call.query.contains("syncState=calls2") {
                        return ok(json!({"messages": [{
                            "id": "1760000100000",
                            "properties": {"call-log": json!({
                                "threadId": null, "originator": ME, "target": ANA, "callDirection": "outgoing", "callState": "accepted",
                                "connectTime": "2025-10-09T09:01:00Z", "endTime": "2025-10-09T09:01:43Z"
                            }).to_string()}
                        }]}));
                    }
                    return ok(json!({
                        "messages": [{
                            "id": "1760000200000", "isRead": false,
                            "properties": {"call-log": json!({"threadId": CHAT_ANA, "originator": ANA, "target": ME, "callState": "missed"}).to_string()}
                        }, {
                            "id": "1760000190000",
                            "properties": {"call-log": json!({
                                "threadId": CHAT_ANA, "originator": ANA, "target": ME, "callState": "accepted",
                                "forwardingInfo": {"acceptedBy": {"type": "voicemail"}}
                            }).to_string()}
                        }],
                        "_metadata": {"backwardLink": "/messages?syncState=calls2"}
                    }));
                }
                if let Some(root) = [LONG, JUMP].into_iter().find(|root| conversation == format!("{GENERAL};messageid={root}")) {
                    return ok(long_chain(root, &call.query));
                }
                let older = call.query.contains("syncState=3e30cursor1") || call.query.contains("endTime=");
                let name = match conversation {
                    GENERAL if older => "messages.general.older",
                    GENERAL => "messages.general",
                    DEPLOYS => "messages.deploys",
                    CHAT_ANA => "messages.ana",
                    "19:grp1@thread.v2" => {
                        let msgs: Vec<Value> = (1..=8u64)
                            .rev()
                            .map(|i| message("19:grp1@thread.v2", None, 1_759_500_000_000 + i * 100, BEN, "Ben Okafor", &format!("<p>update {i}</p>")))
                            .collect();
                        return ok(json!({"messages": msgs, "_metadata": {}}));
                    }
                    chain if chain == format!("{GENERAL};messageid={ROOT}") => "messages.chain",
                    "48:notifications" => {
                        if call.query.contains("syncState=actpage2") {
                            return ok(json!({
                                "messages": [
                                    {
                                        "id": "1760000800001",
                                        "type": "Message",
                                        "messagetype": "Text",
                                        "contenttype": "text",
                                        "content": "Missed call from Ana Ruiz",
                                        "conversationid": "48:notifications",
                                        "from": format!("https://emea.ng.msg.teams.microsoft.com/v1/users/ME/contacts/{ANA}"),
                                        "imdisplayname": "Ana Ruiz",
                                        "composetime": "2025-10-09T09:01:00.0000000Z",
                                        "properties": {
                                            "activity": json!({
                                                "activityType": "missedCall",
                                                "sourceThreadId": CHAT_ANA,
                                                "sourceMessageId": "1760000500100",
                                                "sourceUserId": ANA,
                                                "sourceUserImDisplayName": "Ana Ruiz",
                                                "messagePreview": "Missed call"
                                            }).to_string()
                                        }
                                    },
                                    {
                                        "id": "1760000800002",
                                        "type": "Message",
                                        "messagetype": "Text",
                                        "contenttype": "text",
                                        "content": "You were added to Platform",
                                        "conversationid": "48:notifications",
                                        "from": format!("https://emea.ng.msg.teams.microsoft.com/v1/users/ME/contacts/{BEN}"),
                                        "imdisplayname": "Ben Okafor",
                                        "composetime": "2025-10-09T09:00:00.0000000Z",
                                        "properties": {
                                            "activity": json!({
                                                "activityType": "reply",
                                                "sourceThreadId": GENERAL,
                                                "sourceMessageId": "1760000210210",
                                                "sourceReplyChainId": ROOT,
                                                "sourceUserId": BEN,
                                                "sourceUserImDisplayName": "Ben Okafor",
                                                "messagePreview": "On it"
                                            }).to_string()
                                        }
                                    }
                                ],
                                "_metadata": {}
                            }));
                        }
                        let mut first = self.fixture("messages.activity").unwrap();
                        first["_metadata"]["backwardLink"] = json!("https://example.invalid/messages?syncState=actpage2");
                        return ok(first);
                    }
                    "19:archive0chat@thread.v2" => {
                        let msgs = vec![
                            message("19:archive0chat@thread.v2", None, 1_758_000_000_200, ANA, "Ana Ruiz", "<p>Quarterly budget spreadsheet attached</p>"),
                            message("19:archive0chat@thread.v2", None, 1_758_000_000_100, BEN, "Ben Okafor", "<p>Before budget</p>"),
                        ];
                        return ok(json!({"messages": msgs, "_metadata": {}}));
                    }
                    "48:saved" => {
                        let msgs = self.saved.lock().unwrap().clone();
                        return ok(json!({"messages": msgs, "_metadata": {}}));
                    }
                    _ => return ok(json!({"messages": [], "_metadata": {}})),
                };
                ok(self.fixture(name).unwrap())
            }
            ("GET", rest_msg) if rest_msg.starts_with("messages/") => {
                let mid = rest_msg.trim_start_matches("messages/");
                let id_num = mid.parse::<u64>().unwrap_or(1_760_000_500_100);
                ok(message(conversation, None, id_num, ANA, "Ana Ruiz", &format!("<p>Fetched message {mid}</p>")))
            }
            ("POST", "messages") => self.post(call, conversation),
            ("POST", _) if tail.starts_with("messages/") && tail.ends_with("/invoke") => {
                ok(json!({"statusCode": 200, "type": "application/vnd.microsoft.activity.message", "value": "OK"}))
            }
            ("PUT", "properties") => ok(json!({})),
            ("DELETE", "") => ok(json!({})),
            ("PUT", rest_msg) if conversation == "48:saved" && rest_msg.starts_with("messages/") => {
                let mid = rest_msg.trim_start_matches("messages/").to_owned();
                let body = call.json();
                let src_conv = body["sourceConversationId"].as_str().unwrap_or(CHAT_ANA).to_owned();
                let mut saved = self.saved.lock().unwrap();
                saved.retain(|m| m["id"].as_str() != Some(mid.as_str()));
                let id_num = mid.parse::<u64>().unwrap_or(1_760_000_500_900);
                saved.push(json!({
                    "id": mid,
                    "type": "Message",
                    "messagetype": "RichText/Html",
                    "contenttype": "text",
                    "content": format!("<p>Saved item {mid}</p>"),
                    "conversationid": "48:saved",
                    "from": format!("https://emea.ng.msg.teams.microsoft.com/v1/users/ME/contacts/{ANA}"),
                    "imdisplayname": "Ana Ruiz",
                    "composetime": iso(id_num),
                    "properties": {
                        "sourceConversationId": src_conv,
                        "sourceMessageId": mid
                    }
                }));
                ok(json!({}))
            }
            ("DELETE", rest_msg) if conversation == "48:saved" && rest_msg.starts_with("messages/") => {
                let mid = rest_msg.trim_start_matches("messages/");
                self.saved.lock().unwrap().retain(|m| m["id"].as_str() != Some(mid));
                ok(json!({}))
            }
            ("PUT" | "DELETE", _) if tail.starts_with("messages/") => ok(json!({})),
            _ => answer("404 Not Found", json!({"errorCode": 404, "message": "not here"})),
        }
    }

    /// A message posted: accepted, named by the time it arrived, and delivered back on push
    /// the way Teams tells every one of the user's clients. One text asks for a rate limit.
    fn post(&self, call: &Call, conversation: &str) -> Reply {
        let sent = call.json();
        if sent["messagetype"] == "Control/Typing" {
            return answer("201 Created", json!({}));
        }
        if sent["content"].as_str().unwrap_or("").contains("limit me") {
            let mut limited = answer("429 Too Many Requests", json!({"errorCode": 429, "message": "API calls quota exceeded!"}));
            limited.headers.push(("Retry-After", "7".to_owned()));
            return limited;
        }
        if sent["content"].as_str().unwrap_or("").contains("moderated post") {
            return answer("403 Forbidden", json!({"errorCode": 403, "message": "User is not allowed to post in this channel."}));
        }
        let arrived = 1_760_001_000_000 + u64::from(self.posted.fetch_add(1, Ordering::Relaxed)) * 1000;
        let (thread, root) = conversation.split_once(";messageid=").map_or((conversation, None), |(thread, root)| (thread, Some(root.to_owned())));
        let root = root.or_else(|| thread.contains("@thread.tacv2").then(|| arrived.to_string()));
        let mut echo = message(thread, root.as_deref(), arrived, ME, sent["imdisplayname"].as_str().unwrap_or(""), sent["content"].as_str().unwrap_or(""));
        if let Some(mt) = sent["messagetype"].as_str().filter(|s| !s.is_empty()) {
            echo["messagetype"] = json!(mt);
        }
        echo["clientmessageid"] = sent["clientmessageid"].clone();
        if sent["properties"].is_object() {
            echo["properties"] = sent["properties"].clone();
        }
        let socket = self.socket.lock().unwrap().clone();
        let frame = self.frame(&json!({"time": iso(arrived), "type": "EventMessage", "resourceType": "NewMessage", "resource": echo}), false);
        std::thread::spawn(move || {
            sleep(Duration::from_millis(100));
            if let Some(socket) = socket {
                let _ = socket.send(frame);
            }
        });
        answer("201 Created", json!({"OriginalArrivalTime": arrived}))
    }

    /// Microsoft Graph: OneDrive chat uploads + per-member `/invite`, channel SharePoint `filesFolder`, mailbox OOO, and user org/profile.
    fn graph(&self, call: &Call, path: &str) -> Reply {
        if call.method == "POST" && path == "/v1.0/me/onlineMeetings/createOrGet" {
            let request = call.json();
            assert_eq!(request["subject"], "Design huddle");
            assert_eq!(request["externalId"], "wave15-instant");
            return ok(json!({
                "id": "instant", "subject": request["subject"], "startDateTime": request["startDateTime"],
                "endDateTime": request["endDateTime"], "joinWebUrl": "https://teams.microsoft.com/l/meetup-join/19%3Ameeting_instant%40thread.v2/0"
            }));
        }
        if call.method == "POST" && path == "/v1.0/me/events" {
            let request = call.json();
            assert_eq!(request["isOnlineMeeting"], true);
            assert_eq!(request["onlineMeetingProvider"], "teamsForBusiness");
            assert_eq!(request["transactionId"], "wave15-scheduled");
            assert_eq!(request["attendees"][0]["emailAddress"]["address"], "ana@contoso.com");
            return ok(json!({
                "id": "scheduled", "subject": request["subject"], "start": request["start"], "end": request["end"],
                "onlineMeeting": {"joinUrl": "https://teams.microsoft.com/l/meetup-join/19%3Ameeting_scheduled%40thread.v2/0"}
            }));
        }
        if call.method == "GET" && path.starts_with("/v1.0/shares/") && path.ends_with("/driveItem/content")
            && path.contains(&format!("u!{}", base64::engine::general_purpose::URL_SAFE_NO_PAD.encode("https://example.sharepoint.com/:t:/s/Ops/fixture")))
        {
            return Reply {
                status: "200 OK", headers: Vec::new(), kind: "application/json",
                body: json!({"entries": [{"speakerDisplayName": "Ana Ruiz", "text": "Ready for launch."}]}).to_string().into_bytes(),
            };
        }
        if call.method == "GET" && path == "/v1.0/me/mailFolders/inbox/messages" {
            assert!(call.query.contains("singleValueExtendedProperties"));
            return ok(json!({"value": [{
                "id": "vm-1", "subject": "Voicemail from Ana", "isRead": false,
                "from": {"emailAddress": {"name": "Ana Ruiz"}},
                "receivedDateTime": "2025-10-09T09:01:00Z", "bodyPreview": "I'll call back at noon.",
                "attachments": [{"@odata.type": "#microsoft.graph.fileAttachment", "id": "clip", "contentType": "audio/mpeg"}]
            }]}));
        }
        if path == "/v1.0/me/messages/vm-1" {
            return match call.method.as_str() {
                "GET" => ok(json!({"singleValueExtendedProperties": [{"id": "String 0x001A", "value": "IPM.Note.Microsoft.Voicemail.UM"}]})),
                "PATCH" if call.json() == json!({"isRead": true}) => ok(json!({})),
                "DELETE" => answer("204 No Content", Value::Null),
                _ => answer("400 Bad Request", json!({})),
            };
        }
        if call.method == "GET" && path == "/v1.0/me/messages/vm-1/attachments/clip" {
            return ok(json!({"@odata.type": "#microsoft.graph.fileAttachment", "contentType": "audio/mpeg", "contentBytes": "SUQz"}));
        }
        if call.method == "GET" && path == "/v1.0/users/00000000-0000-4000-8000-0000000000a1" {
            return ok(json!({
                "id": "00000000-0000-4000-8000-0000000000a1",
                "displayName": "Ana Ruiz",
                "mail": "ana@contoso.com",
                "userPrincipalName": "ana@contoso.com",
                "jobTitle": "Staff Engineer",
                "department": "Platform",
                "officeLocation": "Lisbon — Floor 4",
                "pronouns": "she/her",
                "businessPhones": ["+351 21 555 0100"],
                "mobilePhone": "+351 91 555 0199",
                "mailboxSettings": {"timeZone": "GMT Standard Time"},
                "userType": "Member",
            }));
        }
        if call.method == "GET" && path == "/v1.0/users/00000000-0000-4000-8000-0000000000a1/manager" {
            return ok(json!({
                "id": "00000000-0000-4000-8000-0000000000b2",
                "displayName": "Ben Okafor",
                "jobTitle": "SRE",
                "mail": "ben@contoso.com",
                "department": "Platform",
            }));
        }
        if call.method == "GET" && path == "/v1.0/users/00000000-0000-4000-8000-0000000000a1/directReports" {
            return ok(json!({
                "value": [{
                    "id": "00000000-0000-4000-8000-0000000000c3",
                    "displayName": "Cy Tran",
                    "jobTitle": "Designer",
                    "mail": "cy@contoso.com",
                    "department": "Design",
                }]
            }));
        }
        if call.method == "GET" && path.starts_with("/v1.0/users/00000000-0000-4000-8000-0000000000d4") {
            return answer("403 Forbidden", json!({"error": {"code": "Authorization_RequestDenied"}}));
        }
        if call.method == "GET" && path == "/v1.0/me/mailboxSettings/automaticRepliesSetting" {
            return ok(self.mailbox_ooo.lock().unwrap().clone());
        }
        if call.method == "PATCH" && path == "/v1.0/me/mailboxSettings" {
            let body = call.json();
            if body["automaticRepliesSetting"].is_object() {
                *self.mailbox_ooo.lock().unwrap() = body["automaticRepliesSetting"].clone();
            }
            return ok(json!({"automaticRepliesSetting": self.mailbox_ooo.lock().unwrap().clone()}));
        }
        if call.method == "GET" && path.contains("/v1.0/me/calendarView") {
            return ok(calendar_view(&call.query));
        }
        if call.method == "POST" && path.contains("/v1.0/me/events/") {
            return ok(json!({}));
        }
        if call.method == "POST" && path.starts_with("/v1.0/me/drive/root:/Microsoft Teams Chat Files/") && path.ends_with(":/createUploadSession") {
            return ok(json!({"uploadUrl": format!("{}/upload/session-1?sig=x", self.base), "expirationDateTime": "2026-10-15T00:00:00Z"}));
        }
        if call.method == "POST" && path.starts_with("/v1.0/me/drive/items/") && path.ends_with("/invite") {
            let body = call.json();
            let has_guest = body["recipients"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|r| r["email"].as_str() == Some("dee@contoso.com"));
            if has_guest {
                return answer("403 Forbidden", json!({"error": {"code": "accessDenied", "message": "External sharing is disabled by tenant policy."}}));
            }
            return ok(json!({"value": [{"id": "perm-1", "roles": ["read"]}]}));
        }
        if call.method == "GET" && path.starts_with("/v1.0/teams/") && path.ends_with("/filesFolder") {
            return ok(json!({
                "id": "FOLDER_CH1",
                "name": "General",
                "parentReference": {"driveId": "DRIVE_TEAM1"},
                "webUrl": "https://contoso.sharepoint.com/sites/Platform/Shared Documents/General",
            }));
        }
        if call.method == "POST" && path.starts_with("/v1.0/drives/DRIVE_TEAM1/items/FOLDER_CH1:/") && path.ends_with(":/createUploadSession") {
            return ok(json!({"uploadUrl": format!("{}/upload/channel-session-1?sig=x", self.base), "expirationDateTime": "2026-10-15T00:00:00Z"}));
        }
        if call.method == "POST" && path.starts_with("/v1.0/me/drive/items/") && path.ends_with("/createLink") {
            return ok(json!({"link": {"type": "view", "scope": "organization", "webUrl": "https://contoso-my.sharepoint.com/:t:/g/personal/me/share-1"}}));
        }
        answer("404 Not Found", json!({"error": {"code": "itemNotFound"}}))
    }

    /// An upload session: each range is taken, and the last answers with the item made.
    fn upload(&self, call: &Call) -> Reply {
        let range = call.headers.get("content-range").cloned().unwrap_or_default();
        let (span, total) = range.trim_start_matches("bytes ").split_once('/').unwrap_or(("", "0"));
        let end: u64 = span.split_once('-').and_then(|(_, end)| end.parse().ok()).unwrap_or(0);
        if end + 1 < total.parse::<u64>().unwrap_or(0) {
            return answer("202 Accepted", json!({"nextExpectedRanges": [format!("{}-", end + 1)]}));
        }
        if call.path.contains("channel-session") {
            return answer("201 Created", json!({
                "id": "01CHANITEM", "name": "report.txt", "size": total.parse::<u64>().unwrap_or(0),
                "webUrl": "https://contoso.sharepoint.com/sites/Platform/Shared Documents/General/report.txt",
            }));
        }
        answer("201 Created", json!({
            "id": "01ITEM", "name": "notes.txt", "size": total.parse::<u64>().unwrap_or(0),
            "webUrl": "https://contoso-my.sharepoint.com/personal/me_contoso_com/Documents/Microsoft Teams Chat Files/notes.txt",
        }))
    }

    /// The middle tier: people by id, people by name, federated lookup, blocklist, and previews.
    fn middle(&self, call: &Call) -> Reply {
        let mut users = self.fixture("users").unwrap().as_array().cloned().unwrap_or_default();
        users.push(json!({
            "mri": "8:orgid:00000000-0000-4000-8000-0000000000e1",
            "displayName": "Eva Vance",
            "email": "eva@fabrikam.com",
            "userPrincipalName": "eva@fabrikam.com",
            "tenantId": "99999999-9999-4999-8999-999999999999",
            "tenantName": "Fabrikam",
            "userType": "Federated",
            "type": "ADUser"
        }));
        users.push(json!({
            "mri": "8:live:personal_spammer",
            "displayName": "Sam Consumer",
            "email": "sam@outlook.com",
            "type": "Consumer"
        }));
        users.push(json!({
            "mri": "8:orgid:00000000-0000-4000-8000-0000000000bb",
            "displayName": "Blocked Bob",
            "email": "bob@other.org",
            "tenantId": "88888888-8888-4888-8888-888888888888",
            "tenantName": "OtherCorp"
        }));
        if call.path.ends_with("/beta/users/fetchShortProfile") {
            let wanted = call.json();
            let wanted: Vec<&str> = wanted.as_array().unwrap().iter().filter_map(Value::as_str).collect();
            let found: Vec<&Value> = users.iter().filter(|user| wanted.contains(&user["mri"].as_str().unwrap())).collect();
            return ok(json!({"type": "Microsoft.SkypeSpaces.MiddleTier.Models.IUserIdentity", "value": found}));
        }
        if call.path.ends_with("/beta/users/searchV2") {
            let query = call.body.to_lowercase();
            let found: Vec<&Value> = users
                .iter()
                .filter(|user| {
                    user["tenantName"].as_str() == Some("Contoso")
                        && user["displayName"].as_str().unwrap().to_lowercase().contains(&query)
                })
                .collect();
            return ok(json!({"type": "Microsoft.SkypeSpaces.MiddleTier.Models.IUserIdentity", "value": found}));
        }
        if call.path.ends_with("/tags") && call.path.contains("/beta/teams/") {
            return ok(json!({
                "tags": [
                    {
                        "id": "tag-oncall",
                        "displayName": "On-Call",
                        "description": "Incident responders",
                        "memberCount": 2,
                        "members": [
                            {"mri": ME, "displayName": "Me Myself"},
                            {"mri": ANA, "displayName": "Ana Ruiz"}
                        ]
                    },
                    {
                        "id": "tag-design",
                        "displayName": "Design",
                        "description": "Product design",
                        "memberCount": 1,
                        "members": [
                            {"mri": "8:orgid:00000000-0000-4000-8000-0000000000c3", "displayName": "Cy Tran"}
                        ]
                    }
                ]
            }));
        }
        if call.path.ends_with("/externalsearchv3") {
            let email = call
                .path
                .trim_end_matches("/externalsearchv3")
                .rsplit('/')
                .next()
                .unwrap_or("")
                .to_lowercase();
            let found: Vec<&Value> = users
                .iter()
                .filter(|u| u["email"].as_str().is_some_and(|e| e.to_lowercase() == email))
                .collect();
            return ok(json!({"value": found}));
        }
        if call.path.ends_with("/beta/users/blocklist") && call.method == "GET" {
            let list: Vec<Value> = self
                .blocked
                .lock()
                .unwrap()
                .iter()
                .map(|mri| {
                    users
                        .iter()
                        .find(|u| u["mri"].as_str() == Some(mri.as_str()))
                        .cloned()
                        .unwrap_or_else(|| json!(mri))
                })
                .collect();
            return ok(json!({"blockedUsers": list}));
        }
        if let Some(mri) = call.path.split("/beta/users/blocklist/").nth(1) {
            if call.method == "PUT" {
                let mut blocked = self.blocked.lock().unwrap();
                if !blocked.iter().any(|b| b == mri) {
                    blocked.push(mri.to_owned());
                }
                return ok(json!({}));
            }
            if call.method == "DELETE" {
                self.blocked.lock().unwrap().retain(|b| b != mri);
                return ok(json!({}));
            }
        }
        if call.path.ends_with("/beta/teams/public") && call.method == "GET" {
            return ok(json!({
                "teams": [
                    {
                        "id": "19:eng0general@thread.tacv2",
                        "displayName": "Engineering",
                        "description": "Public engineering hub",
                        "memberCount": 18,
                        "isArchived": false,
                        "isDeleted": false
                    },
                    {
                        "id": GENERAL,
                        "displayName": "Platform",
                        "description": "Platform team",
                        "memberCount": 4,
                        "isArchived": false,
                        "isDeleted": false
                    }
                ]
            }));
        }
        if let Some(code) = call.path.split("/beta/teams/joinCode/").nth(1) {
            if call.method == "GET" {
                if code == "TEAM42" {
                    return ok(json!({
                        "id": "19:code0general@thread.tacv2",
                        "displayName": "Release Guild",
                        "description": "Coordinating weekly releases",
                        "memberCount": 12
                    }));
                }
                return answer("404 Not Found", json!({"errorCode": 404, "message": "not found"}));
            }
        }
        if call.path.ends_with("/beta/teams/joinByCode") && call.method == "POST" {
            let code = call.json()["joinCode"].as_str().unwrap_or("").to_owned();
            if code == "BLOCKED42" {
                return answer("403 Forbidden", json!({"errorCode": 403, "message": "policy forbids join"}));
            }
            if code == "TEAM42" {
                let tid = "19:code0general@thread.tacv2";
                let mut extra = self.extra_teams.lock().unwrap();
                if !extra.iter().any(|t| t["id"].as_str() == Some(tid)) {
                    extra.push(json!({
                        "id": tid,
                        "displayName": "Release Guild",
                        "isFavorite": true,
                        "isDeleted": false,
                        "isArchived": false,
                        "tenantId": HOME,
                        "teamSiteInformation": {"groupId": "e0873025-0000-4000-8000-00000000c0de"},
                        "channels": [{
                            "id": tid,
                            "displayName": "General",
                            "parentTeamId": tid,
                            "isGeneral": true,
                            "isFavorite": true,
                            "isMember": true,
                            "isDeleted": false,
                            "isArchived": false,
                            "channelType": 0
                        }]
                    }));
                }
                return ok(json!({
                    "id": tid,
                    "displayName": "Release Guild",
                    "generalChannelId": tid
                }));
            }
            return answer("404 Not Found", json!({"errorCode": 404, "message": "invalid code"}));
        }
        if let Some(rest) = call.path.split("/beta/teams/").nth(1) {
            if call.method == "POST" && rest.ends_with("/channels") {
                let tid = rest.trim_end_matches("/channels").to_owned();
                let body = call.json();
                let name = body["displayName"].as_str().unwrap_or("").to_owned();
                if name.to_ascii_lowercase().contains("forbidden") {
                    return answer("403 Forbidden", json!({"errorCode": 403, "message": "policy blocks channel creation"}));
                }
                let private = body["membershipType"].as_str() == Some("private");
                let mut map = self.extra_channels.lock().unwrap();
                let list = map.entry(tid.clone()).or_default();
                let cid = format!("19:newchan{}@thread.tacv2", list.len() + 1);
                list.push(json!({
                    "id": cid,
                    "displayName": name,
                    "parentTeamId": tid,
                    "isGeneral": false,
                    "isFavorite": true,
                    "isMember": true,
                    "isDeleted": false,
                    "isArchived": false,
                    "channelType": if private { 1 } else { 0 }
                }));
                return answer("201 Created", json!({"id": cid, "displayName": name}));
            }
            if call.method == "DELETE" && rest.contains("/channels/") {
                if let Some((tid, cid)) = rest.split_once("/channels/") {
                    if self.refused_deletes.lock().unwrap().iter().any(|id| id == cid) {
                        return answer("403 Forbidden", json!({"errorCode": 403, "message": "policy forbids deleting this channel"}));
                    }
                    if let Some(list) = self.extra_channels.lock().unwrap().get_mut(tid) {
                        list.retain(|c| c["id"].as_str() != Some(cid));
                    }
                    return ok(json!({}));
                }
            }
        }
        if call.path.ends_with("/beta/giphy/trending") || call.path.ends_with("/beta/giphy/search") {
            let query = call
                .query
                .split('&')
                .find_map(|pair| pair.strip_prefix("q="))
                .map(unescape)
                .unwrap_or_default()
                .to_ascii_lowercase();
            let all = vec![
                json!({
                    "id": "gif-cat",
                    "title": "Happy Cat",
                    "images": {
                        "original": {"url": "https://media4.giphy.com/media/cat123/giphy.gif", "width": "320", "height": "200"},
                        "fixed_height_small": {"url": format!("{}/ams/v1/objects/gif-cat/views/imgo", self.base), "width": "160", "height": "100"}
                    }
                }),
                json!({
                    "id": "gif-ship",
                    "title": "Ship It Rocket",
                    "images": {
                        "original": {"url": "https://media2.giphy.com/media/ship456/giphy.gif", "width": "400", "height": "225"},
                        "fixed_height_small": {"url": format!("{}/ams/v1/objects/gif-ship/views/imgo", self.base), "width": "178", "height": "100"}
                    }
                }),
            ];
            let data: Vec<Value> = if query.is_empty() {
                all
            } else {
                all.into_iter()
                    .filter(|item| item["title"].as_str().unwrap_or("").to_ascii_lowercase().contains(&query))
                    .collect()
            };
            let count = data.len();
            return ok(json!({
                "data": data,
                "pagination": {"offset": 0, "count": count, "total_count": count + 10}
            }));
        }
        if call.path.ends_with("/beta/stickers") {
            return ok(json!({
                "packs": [
                    {
                        "name": "Office drama",
                        "stickers": [
                            {
                                "id": "stk-coffee",
                                "name": "Need Coffee",
                                "imageUrl": format!("{}/ams/v1/objects/stk-coffee/views/imgo", self.base),
                                "width": 180,
                                "height": 180
                            }
                        ]
                    },
                    {
                        "name": "Memes",
                        "stickers": [
                            {
                                "id": "stk-ship",
                                "name": "LGTM Ship It",
                                "imageUrl": format!("{}/ams/v1/objects/stk-ship/views/imgo", self.base),
                                "width": 200,
                                "height": 200
                            }
                        ]
                    }
                ]
            }));
        }
        if call.path.ends_with("/tabs") && (call.path.contains("/beta/channels/") || call.path.contains("/beta/chats/")) {
            if call.path.contains(GENERAL) {
                return ok(self.fixture("tabs").unwrap());
            }
            return ok(json!({"value": []}));
        }
        if call.path.ends_with("/v1/messages/translate") {
            let asked = call.json();
            let to = asked["targetLanguage"].as_str().unwrap_or("en");
            let text = asked["text"].as_str().unwrap_or("");
            let translated = match to {
                "fr" => format!("Bonjour l'équipe ({text})"),
                _ => "Good morning team!".to_owned(),
            };
            return ok(json!({
                "translatedText": translated,
                "detectedLanguage": "es"
            }));
        }
        if call.path.ends_with("/v1/urlpreview") {
            let asked = call.json();
            let url = asked["url"].as_str().unwrap_or("");
            if url == "https://example.com/release" {
                return ok(json!({
                    "url": url,
                    "title": "TinyClient Release",
                    "description": "Wave 4D Teams improvements",
                    "siteName": "Example",
                    "previewImage": format!("{}/ams/v1/objects/preview-1/views/imgo", self.base),
                }));
            }
        }
        answer("404 Not Found", json!({"errorCode": 404, "message": "not here"}))
    }

    /// Microsoft Search / Substrate endpoint for server-side Teams search (#642).
    fn search_endpoint(&self, call: &Call) -> Reply {
        let req = call.json();
        let entity = &req["EntityRequests"][0];
        let query = entity["Query"]["QueryString"].as_str().unwrap_or("").to_lowercase();
        let thread_filter = entity["Filter"]["ThreadId"].as_str().unwrap_or("");
        let team_filter = entity["Filter"]["TeamId"].as_str().unwrap_or("");
        let group_filter = entity["Filter"]["GroupId"].as_str().unwrap_or("");

        let corpus = vec![
            json!({
                "HitHighlightedSummary": "Quarterly <c0>budget</c0> spreadsheet attached",
                "Source": {
                    "ThreadId": "19:archive0chat@thread.v2",
                    "MessageId": "1758000000200",
                    "ThreadTopic": "Budget Archive",
                    "From": {"Mri": ANA, "Name": "Ana Ruiz"},
                    "HasAttachments": true,
                    "HasLinks": false,
                    "MentionsMe": false
                }
            }),
            json!({
                "HitHighlightedSummary": "Reply in chain about <c0>budget</c0> rollout",
                "Source": {
                    "ThreadId": GENERAL,
                    "MessageId": "1760000210210",
                    "ParentMessageId": ROOT,
                    "TeamId": GENERAL,
                    "TeamName": "Platform",
                    "ChannelName": "General",
                    "From": {"Mri": BEN, "Name": "Ben Okafor"},
                    "HasAttachments": false,
                    "HasLinks": true,
                    "MentionsMe": true
                }
            }),
            json!({
                "HitHighlightedSummary": "Check <c0>deploy</c0> logs in Deploys",
                "Source": {
                    "ThreadId": DEPLOYS,
                    "MessageId": "1760000400400",
                    "TeamId": GENERAL,
                    "TeamName": "Platform",
                    "ChannelName": "Deploys",
                    "From": {"Mri": BEN, "Name": "Ben Okafor"},
                    "HasAttachments": false,
                    "HasLinks": false,
                    "MentionsMe": false
                }
            }),
            json!({
                "HitHighlightedSummary": "Quarterly <c0>roadmap</c0> milestone",
                "Source": {
                    "ThreadId": "19:platform0unseen@thread.tacv2",
                    "MessageId": "1760000450450",
                    "GroupId": "e0873025-0000-4000-8000-00000000beef",
                    "TeamName": "Platform",
                    "ChannelName": "Roadmap",
                    "From": {"Mri": ANA, "Name": "Ana Ruiz"}
                }
            }),
        ];

        let mut matched = Vec::new();
        for item in corpus {
            let src = &item["Source"];
            let summary = item["HitHighlightedSummary"].as_str().unwrap_or("").to_lowercase();
            let word = query.split_whitespace().next().unwrap_or("");
            if !word.is_empty() && !word.contains(':') && !summary.contains(word) {
                continue;
            }
            if !thread_filter.is_empty() && src["ThreadId"].as_str() != Some(thread_filter) {
                continue;
            }
            if !team_filter.is_empty() {
                let by_team = src["TeamId"].as_str() == Some(team_filter);
                let by_group = !group_filter.is_empty() && src["GroupId"].as_str() == Some(group_filter);
                if !by_team && !by_group {
                    continue;
                }
            }
            matched.push(item);
        }
        ok(json!({
            "EntitySets": [{
                "ResultSets": [{
                    "Results": matched
                }]
            }]
        }))
    }

    // Push.

    // The handshake callback's error type is tungstenite's to choose.
    #[allow(clippy::result_large_err)]
    fn socket(self: Arc<Fake>, stream: TcpStream) {
        let mut shake = None;
        let heard = |request: &Upgrade, response: Upgraded| {
            let headers = request.headers().iter().map(|(name, value)| (name.as_str().to_owned(), value.to_str().unwrap_or("").to_owned())).collect();
            shake = Some((request.uri().to_string(), headers));
            Ok::<_, tungstenite::handshake::server::ErrorResponse>(response)
        };
        let Ok(mut socket) = tungstenite::accept_hdr(stream, heard) else {
            return;
        };
        self.shakes.lock().unwrap().push(shake.unwrap());
        socket.get_ref().set_read_timeout(Some(Duration::from_millis(25))).unwrap();
        let (frames, queued) = channel();
        *self.socket.lock().unwrap() = Some(frames);
        let _ = socket.send(tungstenite::Message::text("1::"));
        loop {
            for frame in queued.try_iter() {
                if socket.send(tungstenite::Message::text(frame)).is_err() {
                    return;
                }
            }
            match socket.read() {
                Ok(tungstenite::Message::Text(text)) => self.heard.lock().unwrap().push(text.as_str().to_owned()),
                Ok(tungstenite::Message::Close(_)) => return,
                Ok(_) => {}
                Err(tungstenite::Error::Io(err)) if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
                Err(_) => return,
            }
        }
    }

    /// An event as trouter delivers it: a request to the path the registration named, its body
    /// JSON held as text, or gzipped and base64ed with a header that says so.
    fn frame(&self, event: &Value, packed: bool) -> String {
        let id = self.pushed.fetch_add(1, Ordering::Relaxed) + 1;
        let mut headers = json!({"MS-CV": "x1y2z3.1.0", "trouter-request": "{\"id\":\"r1\"}", "Content-Type": "application/json"});
        let mut body = event.to_string();
        if packed {
            let mut member = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 3];
            member.extend(miniz_oxide::deflate::compress_to_vec(body.as_bytes(), 6));
            member.extend([0u8; 8]);
            body = base64::engine::general_purpose::STANDARD.encode(member);
            headers["X-Microsoft-Skype-Content-Encoding"] = "gzip".into();
        }
        let request = json!({"id": id, "method": "POST", "url": "/v4/f/abc123/messaging", "headers": headers, "body": body});
        format!("3:::{request}")
    }

    fn push(&self, kind: &str, resource: Value, packed: bool) {
        let event = json!({
            "time": iso(1_760_000_900_000), "type": "EventMessage", "resourceType": kind, "resource": resource,
            "resourceLink": "https://emea.ng.msg.teams.microsoft.com/v1/users/ME/conversations/x/messages/1",
        });
        let frame = self.frame(&event, packed);
        let socket = self.socket.lock().unwrap();
        socket.as_ref().expect("chatd has the push socket open").send(frame).unwrap();
    }

    fn calls(&self, method: &str, ending: &str) -> Vec<Call> {
        let calls = self.calls.lock().unwrap();
        calls.iter().filter(|call| call.method == method && call.path.ends_with(ending)).cloned().collect()
    }
}

/// A fake Teams and a chatd signed in to two of its tenants, in a scratch directory.
struct World {
    fake: Arc<Fake>,
    child: Child,
    dir: PathBuf,
}

fn key(id: &str) -> Key {
    Key {
        network: Network::Teams,
        account: HOME.to_owned(),
        id: id.to_owned(),
    }
}

fn chain() -> Key {
    key(&format!("{GENERAL};messageid={ROOT}"))
}

#[test]
fn call_history_pages_the_account_stream() {
    use protocol::CallOutcome;
    let world = World::start();
    world.ready();
    let history = |before, missed| world.ask(Request::CallHistory { account: key("").account(), missed, before, limit: 30 });
    let Response::CallHistory { entries, next, more } = history(None, false) else {
        panic!("expected a Teams call log");
    };
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].conversation, key(CHAT_ANA));
    assert_eq!(entries[0].person_id, ANA);
    assert_eq!(entries[0].note.outcome, CallOutcome::Missed);
    assert_eq!(entries[1].note.outcome, CallOutcome::Voicemail);
    assert_eq!(world.conversation(&key(CHAT_ANA)).unwrap().unread, 2);
    assert!(more);
    let Response::CallHistory { entries, more, .. } = history(next, false) else { panic!("expected the older calls") };
    assert_eq!(entries.len(), 1);
    assert!(entries[0].outgoing);
    assert_eq!(entries[0].note.seconds, Some(43));
    assert!(!more);
    assert!(matches!(history(None, true), Response::CallHistory { entries, .. } if entries.len() == 1));
}

#[test]
fn exchange_voicemail_returns_transcript_and_accepts_read_and_delete() {
    let world = World::start();
    world.ready();
    let account = key("").account();
    let Response::Voicemails { entries, next } = world.ask(Request::Voicemails { account: account.clone(), before: None }) else {
        panic!("expected mailbox voicemail");
    };
    assert!(next.is_none());
    assert_eq!(entries.len(), 1);
    let entry = &entries[0];
    assert_eq!(entry.caller, "Ana Ruiz");
    assert_eq!(entry.transcript, "I'll call back at noon.");
    assert!(!entry.read);
    assert!(entry.audio.is_some());
    let Response::Media { files } = world.ask(Request::VoicemailAudio {
        account: account.clone(), id: entry.id.clone(), attachment: entry.audio.clone().unwrap(),
    }) else { panic!("expected landed audio") };
    assert_eq!(std::fs::read(files[0].path.as_ref().unwrap()).unwrap(), b"ID3");
    for action in [protocol::VoicemailAction::MarkRead, protocol::VoicemailAction::Delete] {
        assert_eq!(world.ask(Request::ChangeVoicemail { account: account.clone(), id: entry.id.clone(), action }), Response::Ok);
    }
}

#[test]
fn recording_card_and_transcript_file_are_readable() {
    let world = World::start();
    world.ready();
    let conversation = key(CHAT_ANA);
    let recording = r#"<URIObject type="Video.2/CallRecording.1">
        <Title>Launch &amp; review</Title><RecordingStatus status="Success"/>
        <Identifiers><Id type="callId" value="call-fixture"/></Identifiers>
        <RecordingContent timestamp="2025-10-09T09:00:00Z" duration="0.00:42:05">
            <item type="onedriveForBusinessVideo" uri="https://example.sharepoint.com/:v:/s/Ops/fixture"/>
            <item type="onedriveForBusinessTranscript" uri="https://example.sharepoint.com/:t:/s/Ops/fixture"/>
        </RecordingContent></URIObject>"#;
    let transcript = r#"{"callId":"call-fixture"}"#;
    let push = |id, label: &str, content: &str| {
        let mut raw = message(CHAT_ANA, None, id, ANA, "Ana Ruiz", content);
        raw["messagetype"] = json!(label);
        world.fake.push("NewMessage", raw, false);
        world.until(label, || world.message(&conversation, &id.to_string()))
    };
    let row = push(1_760_000_930_001, "RichText/Media_CallRecording", recording);
    let card = row.card.expect("a recording card");
    assert_eq!(card.title, "Launch & review");
    assert!(card.fields.contains(&("Duration".into(), "42:05".into())));
    assert_eq!(card.actions[0].label, "Open recording");
    let row = push(1_760_000_930_002, "RichText/Media_CallTranscript", transcript);
    assert_eq!(row.text, "Meeting transcript");
    assert_eq!(row.card.unwrap().title, "Meeting transcript");
    let Response::MeetingTranscript { text } = world.ask(Request::MeetingTranscript { conversation, message_id: row.id }) else {
        panic!("expected the transcript text");
    };
    assert_eq!(text, "Ana Ruiz: Ready for launch.");
}

#[test]
fn meet_now_and_scheduling_create_and_post_join_cards() {
    use protocol::{MeetingDraft, MeetingSchedule};
    let world = World::start();
    world.ready();
    let Response::MeetingCreated { event, posted } = world.ask(Request::CreateMeeting {
        conversation: key(CHAT_ANA),
        draft: MeetingDraft { title: "Design huddle".into(), request_id: "wave15-instant".into(), schedule: None },
    }) else { panic!("Meet now did not return a join link") };
    assert!(posted);
    assert!(event.join_url.contains("meeting_instant"));
    let post = world.fake.calls("POST", &format!("/{CHAT_ANA}/messages")).pop().unwrap();
    assert!(post.json()["content"].as_str().unwrap().contains(&event.join_url));
    let start = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64 + 3600;
    let Response::MeetingCreated { event, posted } = world.ask(Request::CreateMeeting {
        conversation: key(GENERAL),
        draft: MeetingDraft {
            title: "Design review".into(), request_id: "wave15-scheduled".into(),
            schedule: Some(MeetingSchedule { start, end: start + 1800, attendees: vec!["ana@contoso.com".into()], weekly: false }),
        },
    }) else { panic!("Schedule did not return a join link") };
    assert!(posted);
    assert_eq!((event.start, event.end), (start, start + 1800));
    let post = world.fake.calls("POST", &format!("/{GENERAL}/messages")).pop().unwrap();
    assert!(post.json()["content"].as_str().unwrap().contains(&event.join_url));
}

impl World {
    fn start() -> World {
        World::start_with_cloud(None)
    }

    fn start_with_cloud(cloud: Option<&str>) -> World {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let fake = Fake::start();
        // Short path: a unix socket address holds about 100 bytes. On Windows "/tmp" has no drive; chatd takes only absolute paths.
        let dir = std::path::absolute(format!("/tmp/tinyclient-teams-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed))).unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        // What the sign-in helper prints for someone who is also a guest in a second tenant.
        // A personal account is one consumer tenant, on the consumer client and scope.
        let mut session = if cloud == Some("personal") {
            json!({
                "client_id": "8ec6bc83-69c8-4392-8f08-b3c986009232", "personal": true, "cloud": "personal",
                "user_agent": agent(), "oid": "msa-oid", "name": "Pat Live", "upn": "pat@live.com",
                "tenants": [{
                    "id": "9188040d-6c67-4c5b-b112-36a304b66dad", "name": "Personal",
                    "refresh_token": "rt-personal", "client_id": "8ec6bc83-69c8-4392-8f08-b3c986009232",
                    "personal": true, "cloud": "personal",
                }],
            })
        } else {
            json!({
                "client_id": "1fec8e78-bce4-4aaf-ab1b-5451cc387264", "user_agent": agent(),
                "oid": "00000000-0000-4000-8000-0000000000aa", "name": "Me Myself", "upn": "me@contoso.com",
                "tenants": [
                    {"id": HOME, "name": "Contoso", "refresh_token": "rt-0"},
                    {"id": GUEST, "name": "Fabrikam", "refresh_token": "rt-guest"},
                ],
            })
        };
        if let Some(cloud) = cloud.filter(|cloud| *cloud != "personal") {
            session["cloud"] = json!(cloud);
        }
        let log = if std::env::var_os("TINYCLIENT_TEST_LOG").is_some() { Stdio::inherit() } else { Stdio::null() };
        let child = Command::new(std::env::var("CHATD_TEST_BIN").unwrap_or_else(|_| env!("CARGO_BIN_EXE_chatd").to_owned()))
            .env("TINYCLIENT_DIR", &dir)
            .env("TINYCLIENT_SESSION_TEAMS", session.to_string())
            .env("TINYCLIENT_TEAMS_LOGIN", &fake.base)
            .env("TINYCLIENT_TEAMS_API", &fake.base)
            .env("TINYCLIENT_TEAMS_TROUTER", &fake.base)
            .env("TINYCLIENT_TEAMS_GRAPH", format!("{}/graph", fake.base))
            .env("TINYCLIENT_MEDIA_HOSTS", "127.0.0.1")
            .env_remove("TINYCLIENT_SESSION_DISCORD")
            .env_remove("TINYCLIENT_SESSION_SLACK")
            .env_remove("TINYCLIENT_SESSION_TELEGRAM")
            .stderr(log)
            .spawn()
            .unwrap();
        let world = World { fake, child, dir };
        let deadline = Instant::now() + Duration::from_secs(10);
        while ChatStream::connect(&world.dir.join("chat.sock")).is_err() {
            assert!(Instant::now() < deadline, "chatd did not open its socket");
            sleep(Duration::from_millis(10));
        }
        world
    }

    fn ask(&self, request: Request) -> Response {
        let mut stream = ChatStream::connect(&self.dir.join("chat.sock")).unwrap();
        write_frame(&mut stream, &request).unwrap();
        read_frame(&mut stream).unwrap()
    }

    /// Asks again until `look` finds what it is waiting for.
    fn until<T>(&self, what: &str, mut look: impl FnMut() -> Option<T>) -> T {
        let limit = Duration::from_secs(20);
        let deadline = Instant::now() + limit;
        loop {
            if let Some(found) = look() {
                return found;
            }
            if Instant::now() > deadline {
                let calls = self.fake.calls.lock().unwrap();
                let asked: Vec<String> = calls.iter().map(|call| format!("{} {}", call.method, call.path)).collect();
                panic!("waited {limit:?} for {what}; Teams was asked: {asked:#?}");
            }
            sleep(Duration::from_millis(40));
        }
    }

    fn account(&self, id: &str) -> protocol::AccountStatus {
        match self.ask(Request::Status) {
            Response::Status { accounts, .. } => accounts.into_iter().find(|account| account.key.account == id).expect("the account is listed"),
            other => panic!("{other:?}"),
        }
    }

    fn conversation(&self, conversation: &Key) -> Option<Conversation> {
        match self.ask(Request::Conversation { conversation: conversation.clone() }) {
            Response::Conversation { conversation } => Some(conversation),
            _ => None,
        }
    }

    fn tree(&self, space: &str) -> Option<(Vec<Group>, Vec<Conversation>)> {
        match self.ask(Request::Tree { space: key(space), offset: 0, limit: 500, peek: false }) {
            Response::Tree { groups, conversations, .. } => Some((groups, conversations)),
            _ => None,
        }
    }

    /// The newest page of a conversation; empty until chatd knows the conversation.
    fn messages(&self, conversation: &Key) -> Vec<Message> {
        match self.ask(Request::Messages { conversation: conversation.clone(), page: Page::Newest, limit: 100 }) {
            Response::Messages { messages, .. } => messages,
            _ => Vec::new(),
        }
    }

    fn message(&self, conversation: &Key, id: &str) -> Option<Message> {
        self.messages(conversation).into_iter().find(|message| message.id == id)
    }

    /// Connected, with the teams, channels, chats and their unread state listed.
    fn ready(&self) {
        // The accounts are listed once chatd has read the sessions, a moment after it answers.
        let listed = || match self.ask(Request::Status) {
            Response::Status { accounts, .. } => accounts.into_iter().find(|account| account.key.account == HOME),
            _ => None,
        };
        self.until("the home tenant to connect", || listed().filter(|account| account.link == Link::Connected));
        self.until("the chat list and Teams' unread state", || self.conversation(&key(CHAT_ANA)).filter(|row| row.unread == 1));
        // The teams and their channels are written after the chats, and the activity feed is
        // asked once all of it is.
        self.until("the teams and their channels", || self.fake.calls("GET", "/48:notifications/messages").first().map(drop));
    }

    /// A conversation with its newest page fetched.
    fn open(&self, conversation: &Key, at_least: usize) -> Vec<Message> {
        self.until("the newest page", || Some(self.messages(conversation)).filter(|messages| messages.len() >= at_least))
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
    }
}

fn ranges(message: &Message) -> Vec<(&str, &Style)> {
    let cut = |span: &protocol::Span| &message.text[span.start as usize..span.end as usize];
    message.spans.iter().map(|span| (cut(span), &span.style)).collect()
}

#[test]
fn a_personal_account_asks_the_consumer_authz_and_scope() {
    let world = World::start_with_cloud(Some("personal"));
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let authz = world.fake.calls("POST", "/api/auth/v1.0/authz/consumer");
        let tokens = world.fake.tokens.lock().unwrap().clone();
        let spaces = tokens.iter().any(|(_, audience, _, _)| audience == "spaces");
        if !authz.is_empty() && spaces {
            let token_calls = world.fake.calls("POST", "/oauth2/v2.0/token");
            let spaces_token = token_calls.iter().find(|call| call.body.contains("teams.mt.readwrite"));
            let Some(spaces_token) = spaces_token else {
                panic!("no consumer spaces token among {token_calls:?}");
            };
            assert!(spaces_token.body.contains("8ec6bc83-69c8-4392-8f08-b3c986009232"), "{}", spaces_token.body);
            assert!(!spaces_token.body.contains("api.spaces.skype.com"), "{}", spaces_token.body);
            assert!(authz.iter().all(|call| call.path.ends_with("/api/auth/v1.0/authz/consumer")));
            assert!(world.fake.calls("POST", "/api/authsvc/v1.0/authz").is_empty());
            return;
        }
        assert!(Instant::now() < deadline, "personal sign-in never asked the consumer authz");
        sleep(Duration::from_millis(50));
    }
}

#[test]
fn one_sign_in_is_a_tenant_each_with_teams_channels_chats_and_their_unread_state() {
    let world = World::start();
    world.ready();

    // The home tenant is up and knows who I am. The tenant that refused to renew the sign-in
    // is expired, in Microsoft's own code, and took nothing else down with it.
    let home = world.account(HOME);
    assert_eq!((home.name.as_str(), home.me.as_str(), home.link), ("Contoso", ME, Link::Connected));
    let guest = world.until("the guest tenant to be refused", || Some(world.account(GUEST)).filter(|account| account.link == Link::Expired));
    assert_eq!(guest.detail, "Microsoft ended this sign-in (AADSTS700082). Sign in again.");
    assert_eq!(world.account(HOME).link, Link::Connected);

    // Spaces are the teams alone: chats belong to none. A deleted team is not one.
    let Response::Spaces { spaces } = world.ask(Request::Spaces { network: Some(Network::Teams) }) else {
        panic!("no spaces");
    };
    let named: Vec<(&str, &str)> = spaces.iter().map(|space| (space.key.id.as_str(), space.name.as_str())).collect();
    assert_eq!(named, [(GENERAL, "Platform"), ("19:design0general@thread.tacv2", "Design")]);

    // A team's tree is its channels: General first, the rest as Teams lists them, without the
    // deleted one. The one the user hid is there but opted out, for "Show hidden".
    let (groups, rows) = world.tree(GENERAL).unwrap();
    assert!(groups.is_empty());
    let shown: Vec<(&str, ConversationKind, bool, bool)> = rows.iter().map(|row| (row.title.as_str(), row.kind, row.private, row.opted_out)).collect();
    assert_eq!(
        shown,
        [
            ("General", ConversationKind::Channel, false, false),
            ("Deploys", ConversationKind::Channel, false, false),
            ("Hidden one", ConversationKind::Channel, false, true),
            ("Leads", ConversationKind::Channel, true, false),
        ]
    );
    assert!(rows.iter().all(|row| row.call == CallSupport::Handoff && row.space.as_deref() == Some(GENERAL)));
    let row = |id: &str| rows.iter().find(|row| row.key.id == id).unwrap();
    // General's newest post is past the read marker; Deploys is read to its end; Leads is muted.
    assert_eq!((row(GENERAL).unread, row(GENERAL).badge(), row(GENERAL).last_read.as_deref()), (1, Badge::Dot, Some("1760000260260")));
    assert_eq!((row(DEPLOYS).unread, row(DEPLOYS).badge()), (0, Badge::None));
    assert!(row("19:platform0leads@thread.tacv2").muted && !row(GENERAL).muted);

    // The chats are the Teams home: no Space, newest first, each with its line from the chat
    // list. The hidden chat is not listed; my Notes are, as Saved.
    let home = || match world.ask(Request::Home { network: Network::Teams, account: Some(key("").account()), folder: None, shelf: Default::default(), offset: 0, limit: 50 }) {
        Response::Conversations { conversations, .. } => conversations,
        other => panic!("{other:?}"),
    };
    let rows = home();
    let shown: Vec<(&str, ConversationKind, &str)> = rows.iter().map(|row| (row.title.as_str(), row.kind, row.key.id.as_str())).collect();
    assert_eq!(
        shown,
        [
            ("Ana Ruiz", ConversationKind::Direct, CHAT_ANA),
            ("Ben Okafor, Cy Tran", ConversationKind::Group, "19:grp1@thread.v2"),
            ("Launch crew", ConversationKind::Group, "19:grp2@thread.v2"),
            ("Workflows", ConversationKind::Direct, "19:00000000-0000-4000-8000-0000000000aa_workflows@unq.gbl.spaces"),
            ("Weekly sync", ConversationKind::Group, "19:meeting_NzQ2YjE@thread.v2"),
            ("Notes", ConversationKind::Direct, "48:notes"),
        ]
    );
    assert!(rows.iter().all(|row| row.space.is_none()), "a chat is in no Space");
    // Direct chats show their actual unread count; channels show a dot unless mentioned.
    assert_eq!((rows[0].peer.as_deref(), rows[0].unread, rows[0].badge()), (Some(ANA), 1, Badge::Count(1)));
    assert_eq!(rows[0].avatar.as_ref().map(|avatar| (avatar.kind, avatar.width)), Some((MediaKind::Avatar, 64)));
    assert_eq!((rows[0].preview.as_str(), rows[0].preview_from.as_str(), rows[0].preview_mine), ("Can you look at the deploy?", "Ana Ruiz", false));
    assert!(rows[2].muted && rows[2].unread == 0, "muted by me, and what I said last is not unread");
    assert!(rows[2].preview_mine && rows[2].preview == "Launch moved to Thursday");
    // An app's chat is titled with the app's name, never with mine (its last message is mine),
    // is a bot row with no presence and no call.
    assert!(rows[3].bot && rows[3].peer.is_none() && rows[3].call == CallSupport::None);
    assert!(rows[4].meeting && !rows[3].meeting);
    assert_eq!((rows[5].special, rows[5].call), (protocol::Special::Saved, CallSupport::None));
    let hidden = world.conversation(&key("19:gone@thread.v2")).expect("a hidden chat is kept");
    assert!(hidden.hidden);

    // The list I own on Teams is the people I have a chat with.
    let asked = Request::People { network: Some(Network::Teams), relation: Some(Relation::Contact), query: None, offset: 0, limit: 50 };
    let Response::People { people, .. } = world.ask(asked) else {
        panic!("no people");
    };
    let partners: Vec<(&str, &str, &str)> = people.iter().map(|person| (person.name.as_str(), person.handle.as_str(), person.link.as_str())).collect();
    assert_eq!(partners, [("Ana Ruiz", "ana@contoso.com", "msteams:/l/chat/0/0?users=ana%40contoso.com")]);

    // Connecting listed everything from one call, looked the chats' people up together, and
    // fetched history only for the one unread chat. The blocklist names Bob and also a bare
    // MRI the chat batch never saw, so that person is a second lookup.
    world.until("the unread chat to be warmed", || world.fake.calls("GET", &format!("{CHAT_ANA}/messages")).pop());
    let calls = world.fake.calls.lock().unwrap().clone();
    let asked = |method: &str, ending: &str| calls.iter().filter(|call| call.method == method && call.path.ends_with(ending)).count();
    let profiles: Vec<Value> = calls
        .iter()
        .filter(|call| call.method == "POST" && call.path.ends_with("/beta/users/fetchShortProfile"))
        .map(|call| call.json())
        .collect();
    assert_eq!(profiles.len(), 2);
    assert!(profiles.iter().any(|body| body.as_array().is_some_and(|ids| ids.len() > 1)), "the chats' people are one batch");
    assert!(profiles.iter().any(|body| body == &json!(["8:live:bare_blocked_user"])));
    assert_eq!(asked("GET", "/v1/users/ME/conversations"), 0);
    assert_eq!(asked("GET", &format!("{GENERAL}/messages")) + asked("GET", "19:grp1@thread.v2/messages"), 0);
    assert_eq!(asked("POST", "/beta/users/searchV2"), 0, "the directory is never listed");
    for call in &calls {
        assert_eq!(call.headers["user-agent"], agent(), "{} was asked as another browser", call.path);
    }

    // The teams list was refused once (a token the service no longer took): the token was
    // minted again and the call repeated. Every refresh used the token the last one issued,
    // and the newest is what would be in the keychain, beside the other tenant's untouched.
    assert_eq!(asked("GET", "/api/csa/api/v1/teams/users/me"), 2);
    let tokens = world.fake.tokens.lock().unwrap().clone();
    assert!(tokens.iter().all(|(tenant, ..)| tenant == HOME));
    assert_eq!(tokens.iter().filter(|(_, audience, ..)| audience == "csa").count(), 2);
    assert_eq!(tokens[0].2, "rt-0");
    for pair in tokens.windows(2) {
        assert_eq!(pair[1].2, pair[0].3, "a refresh presented the token before last");
    }
    let saved = world.until("the rotated refresh token to be saved", || {
        let saved: Value = serde_json::from_str(&std::fs::read_to_string(world.dir.join("session.teams")).ok()?).ok()?;
        (saved["tenants"][0]["refresh_token"] == tokens.last().unwrap().3.as_str()).then_some(saved)
    });
    assert_eq!((&saved["tenants"][1]["refresh_token"], &saved["user_agent"]), (&json!("rt-guest"), &json!(agent())));

    // Push: one socket as the same browser, said who it is, and had the chat service deliver
    // to it under the endpoint trouter was told. It did not claim the user is at the desk.
    let shakes = world.fake.shakes.lock().unwrap().clone();
    assert_eq!(shakes.len(), 1);
    assert!(shakes[0].0.starts_with("/socket.io/1/websocket/sid-42?v=v4&") && shakes[0].0.contains("sig=c2VjcmV0K3NpZw%3D%3D"), "{}", shakes[0].0);
    assert_eq!((shakes[0].1["user-agent"].as_str(), shakes[0].1["x-skypetoken"].as_str()), (agent(), Fake::skype_token().as_str()));
    let heard = world.fake.heard.lock().unwrap().clone();
    assert!(heard.iter().any(|frame| frame.starts_with("5:::{") && frame.contains("user.authenticate") && frame.contains("Bearer at.spaces.")));
    assert!(!heard.iter().any(|frame| frame.contains("user.activity")));
    let registered = world.fake.calls("POST", "/registrar/prod/V2/registrations");
    assert_eq!(registered.len(), 1);
    let named = world.fake.calls("POST", "/v4/a").pop().unwrap();
    let registration = registered[0].json();
    assert_eq!(format!("epid={}", registration["registrationId"].as_str().unwrap()), named.query);
    assert_eq!(registration["transports"]["TROUTER"][0]["path"], format!("{}/v4/f/abc123/", world.fake.base));
    assert_eq!(registration["clientDescription"]["appId"], "TeamsCDLWebWorker");
}

#[test]
fn a_channel_page_is_the_one_message_model_and_reply_chains_are_threads() {
    let world = World::start();
    world.ready();
    let general = key(GENERAL);
    let page = world.open(&general, 6);
    let ids: Vec<&str> = page.iter().map(|message| message.id.as_str()).collect();
    assert_eq!(
        ids,
        ["1760000050050", "1760000100100", "1760000200200", "1760000250250", "1760000260260", "1760000300300", "1760000310310"],
        "the deleted post and the replies are not in the channel's own page"
    );
    let by = |id: &str| page.iter().find(|message| message.id == id).unwrap();

    // A grey line in words, with names already known from the chat list.
    assert_eq!((by("1760000050050").text.as_str(), &by("1760000050050").kind), ("Ana Ruiz added Ben Okafor", &MessageKind::System));
    assert_eq!((by("1760000260260").text.as_str(), &by("1760000260260").kind), ("A call ended · 3 min", &MessageKind::System));

    // Formatting: text and ranges, with the post's headline as its first line.
    let post = by("1760000100100");
    assert_eq!(post.text, "Release plan\nShip today, not tomorrow: cargo test then the plan, @Me Myself & @General 🙂\nbuild\ndeploy\nlooks good");
    let found = ranges(post);
    let has = |text: &str, style: Style| found.contains(&(text, &style));
    assert!(has("Release plan", Style::Bold) && has("Ship", Style::Bold) && has("today", Style::Italic) && has("not", Style::Strike));
    assert!(has("cargo test", Style::Code) && has("the plan", Style::Link { url: "https://ex.com/plan?a=1&b=2".into() }));
    assert!(has("@Me Myself", Style::Mention { kind: MentionKind::User, id: ME.into() }));
    assert!(has("@General", Style::Mention { kind: MentionKind::Everyone, id: GENERAL.into() }));
    assert!(has("build", Style::ListItem { ordered: true, depth: 0 }) && has("deploy", Style::ListItem { ordered: true, depth: 0 }));
    assert!(has("looks good", Style::Quote));
    assert!(post.edited && post.mentions_me && !post.outgoing);
    assert_eq!((post.sender.id.as_str(), post.sender.name.as_str()), (ANA, "Ana Ruiz"));
    assert_eq!(post.sender.avatar.as_ref().map(|avatar| avatar.kind), Some(MediaKind::Avatar));

    // A pasted picture is an attachment whose size is known before a byte is fetched, and its
    // file is registered: asking for it puts it on disk.
    let picture = by(ROOT);
    assert_eq!(picture.text, "Dashboard after the fix");
    let file = &picture.attachments[0].file;
    assert_eq!((file.id.as_str(), file.kind, file.width, file.height), ("img:0-weu-d1-0123456789abcdef", MediaKind::Image, 640, 360));
    assert_eq!(picture.attachments[0].thumb.as_ref().map(|thumb| thumb.id.as_str()), Some("img:0-weu-d1-0123456789abcdef"));
    let fetched = world.until("the picture to be fetched", || {
        let asked = Request::Fetch { retry: false, size: None, account: general.account(), ids: vec![file.id.clone()], span: None };
        match world.ask(asked) {
            Response::Media { files } => files.into_iter().find(|file| file.path.is_some()),
            _ => None,
        }
    });
    assert_eq!(std::fs::read(fetched.path.unwrap()).unwrap(), PNG);
    assert!(world.fake.calls("GET", "/ams/v1/objects/0-weu-d1-0123456789abcdef/views/imgo").len() == 1);

    // Reactions: each person once however often Teams recorded them, mine marked, none empty.
    let reactions: Vec<(&str, u32, bool)> = picture.reactions.iter().map(|reaction| (reaction.emoji.as_str(), reaction.count, reaction.mine)).collect();
    assert_eq!(reactions, [("👍", 2, true), ("❤️", 1, false)]);

    // A shared file is listed with its name and size, and its name opens it in the browser.
    let shared = by("1760000250250");
    assert_eq!(shared.text, "Numbers are in\nQ4 plan.xlsx");
    let attached = &shared.attachments[0];
    assert_eq!((attached.name.as_str(), attached.file.kind, attached.file.bytes), ("Q4 plan.xlsx", MediaKind::File, 48_211));
    assert!(ranges(shared).contains(&("Q4 plan.xlsx", &Style::Link { url: "https://contoso.sharepoint.com/:x:/s/Platform/EaBcDeF".into() })));
    // Asking for the file fetches it through Graph's shares route. The name stays a link.
    let share = "https://contoso.sharepoint.com/:x:/s/Platform/EaBcDeF";
    let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(share.as_bytes());
    let content = format!("/v1.0/shares/u!{encoded}/driveItem/content");
    let file_id = attached.file.id.clone();
    let fetched = world.until("the shared file to be fetched or refused", || {
        let asked = Request::Fetch { retry: false, size: None, account: general.account(), ids: vec![file_id.clone()], span: None };
        match world.ask(asked) {
            Response::Media { files } => files.into_iter().find(|file| file.id == file_id && (file.path.is_some() || file.failed.is_some())),
            _ => None,
        }
    });
    let Some(path) = fetched.path else {
        panic!("{}", fetched.failed.unwrap_or_else(|| "the shared file was not fetched".to_owned()));
    };
    assert_eq!(std::fs::read(path).unwrap(), SHEET);
    assert_eq!(world.fake.calls("GET", &content).len(), 1);

    // An adaptive card renders into Message::card and stays a normal message (reactable, quotable).
    let card_msg = by("1760000300300");
    assert_eq!(card_msg.kind, MessageKind::Normal);
    let card = card_msg.card.as_deref().expect("adaptive card parsed into Message::card");
    assert_eq!(card.title, "Build 512 passed");
    assert_eq!(card.actions, vec![protocol::CardAction { label: "Open".into(), url: "https://ci.example/512".into() }]);

    // A Loop component is named and linked to its file, not left as a blank card.
    let looped = by("1760000310310");
    assert_eq!(looped.text, "Loop component · Sprint checklist");
    let MessageKind::Unsupported { link } = &looped.kind else {
        panic!("{:?}", looped.kind);
    };
    assert_eq!(link, "https://contoso.sharepoint.com/:fl:/g/personal/ana/EaBcDeF");

    // The post's replies are a thread: counted on the post, read in a conversation of its own
    // that names its channel and its post.
    let summary = picture.thread.clone().expect("the post has a reply chain");
    assert_eq!((summary.id.as_str(), summary.replies, summary.last), (chain().id.as_str(), 2, 1_760_000_220));
    assert_eq!(summary.participants, [key(ME), key(ANA)]);
    let thread = world.conversation(&chain()).expect("the chain is a conversation");
    assert_eq!((thread.kind, thread.parent.as_deref(), thread.root.as_deref()), (ConversationKind::Thread, Some(GENERAL), Some(ROOT)));
    // Titled by its post, never "Replies in General".
    assert_eq!(thread.title, "Dashboard after the fix");
    // Opening it reads the chain whole, post first, and the post's count is then exact.
    let replies = world.until("the whole chain", || Some(world.messages(&chain())).filter(|replies| replies.len() == 4));
    assert_eq!(replies.iter().map(|reply| reply.text.as_str()).collect::<Vec<_>>(), ["Dashboard after the fix", "nice, which panel?", "on it", "the latency one"]);
    assert!(replies[2].outgoing && !replies[1].outgoing);
    let counted = world.until("the post to count three replies", || world.message(&general, ROOT).filter(|post| post.thread.as_ref().is_some_and(|thread| thread.replies == 3)));
    assert_eq!(counted.thread.unwrap().participants, [key(BEN), key(ME), key(ANA)]);
    assert!(world.fake.calls("GET", &format!("{GENERAL};messageid={ROOT}/messages")).pop().unwrap().raw.contains("%3Bmessageid%3D"));

    // Scrolling past the oldest asks for the page before it by the cursor Teams gave.
    let asked = Request::Messages { conversation: general.clone(), page: Page::Before { id: "1760000050050".to_owned() }, limit: 50 };
    world.ask(asked.clone());
    world.until("the older page", || match world.ask(asked.clone()) {
        Response::Messages { messages, .. } => messages.into_iter().find(|message| message.id == "1759990000000"),
        _ => None,
    });
    let pages = world.fake.calls("GET", &format!("{GENERAL}/messages"));
    assert_eq!(pages.len(), 2);
    assert!(pages[0].query.contains("startTime=1") && pages[0].query.contains("pageSize=50") && !pages[0].query.contains("syncState"));
    assert!(pages[1].query.contains("syncState=3e30cursor1"), "{}", pages[1].query);
}

#[test]
fn push_delivers_messages_edits_reactions_deletes_typing_and_reads() {
    let world = World::start();
    world.ready();
    let ana = key(CHAT_ANA);
    let page = world.open(&ana, 3);
    // A chat reply quotes its original; plain text is not read for markup.
    assert_eq!(page[0].text, "1 < 2 && <b>not bold</b>");
    assert!(page[0].spans.is_empty());
    let quote = page[2].reply_to.clone().expect("the reply quotes");
    assert_eq!(page[2].text, "yes, since noon");
    assert_eq!((quote.id.as_str(), quote.sender.as_str(), quote.snippet.as_str(), quote.person), ("1760000480480", "Me Myself", "is the build green?", Some(key(ME))));

    // Someone types, then says it.
    let mut typing = message(CHAT_ANA, None, 1_760_000_590_000, ANA, "Ana Ruiz", "");
    typing["messagetype"] = "Control/Typing".into();
    typing["contenttype"] = "Application/Message".into();
    world.fake.push("NewMessage", typing, false);
    let watch = || Request::Watch(Watching { conversation: Some(ana.clone()), ..Watching::default() });
    let typist = world.until("Ana to be typing", || match world.ask(watch()) {
        Response::Watching { mut typists, .. } => typists.pop(),
        _ => None,
    });
    assert_eq!((typist.id.as_str(), typist.name.as_str()), (ANA, "Ana Ruiz"));

    world.fake.push("NewMessage", message(CHAT_ANA, None, 1_760_000_600_600, ANA, "Ana Ruiz", "<p>ping</p>"), false);
    let arrived = world.until("the message to arrive", || world.message(&ana, "1760000600600"));
    assert_eq!((arrived.text.as_str(), arrived.sent, arrived.edited), ("ping", 1_760_000_600, false));
    let row = world.conversation(&ana).unwrap();
    assert_eq!((row.unread, row.preview.as_str()), (2, "ping"));
    assert!(matches!(world.ask(watch()), Response::Watching { typists, .. } if typists.is_empty()), "what was typed has been said");

    // An edit is the same message sent again with an edit time; this one arrives gzipped.
    let mut edit = message(CHAT_ANA, None, 1_760_000_600_600, ANA, "Ana Ruiz", "<p>ping<b>!</b></p>");
    edit["properties"] = json!({"edittime": "1760000601000"});
    world.fake.push("MessageUpdate", edit.clone(), true);
    let edited = world.until("the edit", || world.message(&ana, "1760000600600").filter(|message| message.edited));
    assert_eq!(edited.text, "ping!");
    assert_eq!(world.conversation(&ana).unwrap().unread, 2, "an edit is not another unread message");

    // A reaction is the same message again with its reactions; the old edit time rides along.
    edit["properties"]["emotions"] = json!([{"key": "1f389_partypopper", "users": [{"mri": ANA, "time": 1_760_000_602_000u64, "value": "1760000602000"}]}]);
    world.fake.push("MessageUpdate", edit.clone(), false);
    let reacted = world.until("the reaction", || world.message(&ana, "1760000600600").filter(|message| !message.reactions.is_empty()));
    assert_eq!((reacted.reactions[0].emoji.as_str(), reacted.reactions[0].count, reacted.reactions[0].mine, reacted.text.as_str()), ("🎉", 1, false, "ping!"));

    // A delete is the same message again with a delete time and nothing left in it.
    edit["content"] = "".into();
    edit["properties"] = json!({"deletetime": 1_760_000_603_000u64});
    world.fake.push("MessageUpdate", edit, false);
    world.until("the message to go", || world.message(&ana, "1760000600600").is_none().then_some(()));

    // Read on another device: the marker moves and the number goes.
    world.fake.push(
        "ConversationUpdate",
        json!({
            "id": CHAT_ANA, "type": "Conversation", "version": 1_760_000_610_000u64,
            "properties": {"consumptionhorizon": "1760000500500;1760000610000;11931600396359500"},
            "lastMessage": {"id": "1760000500500", "type": "Message", "messagetype": "RichText/Html"},
        }),
        false,
    );
    let read = world.until("the chat to be read elsewhere", || world.conversation(&ana).filter(|row| row.unread == 0));
    assert_eq!(read.last_read.as_deref(), Some("1760000500500"));

    // A reply in a channel goes to its chain, counts on its post, and is not in the channel.
    let general = key(GENERAL);
    world.open(&general, 6);
    world.fake.push("NewMessage", message(GENERAL, Some(ROOT), 1_760_000_700_700, ANA, "Ana Ruiz", "<p>fixed in 513</p>"), false);
    let post = world.until("the post to count the reply", || world.message(&general, ROOT).filter(|post| post.thread.as_ref().is_some_and(|thread| thread.replies == 3)));
    assert_eq!(post.thread.unwrap().last, 1_760_000_700);
    assert!(world.message(&general, "1760000700700").is_none());
    assert_eq!(world.messages(&chain()).last().map(|reply| reply.text.clone()).as_deref(), Some("fixed in 513"));
    // A post in a channel the user hid lands in its row, which stays behind "Show hidden".
    world.fake.push("NewMessage", message("19:platform0hidden@thread.tacv2", Some("1760000710710"), 1_760_000_710_710, ANA, "Ana Ruiz", "<p>psst</p>"), false);
    world.fake.push("NewMessage", message(DEPLOYS, Some("1760000720720"), 1_760_000_720_720, BEN, "Ben Okafor", "<p>v513 is out</p>"), false);
    world.until("the next channel post", || world.conversation(&key(DEPLOYS)).filter(|row| row.unread == 1 && row.preview == "v513 is out"));
    let hidden = world.until("the hidden channel's post", || world.conversation(&key("19:platform0hidden@thread.tacv2")).filter(|row| row.preview == "psst"));
    assert!(hidden.opted_out);

    // Every event was answered, as trouter requires, under its own id.
    let answered = world.until("every event to be answered", || {
        let heard = world.fake.heard.lock().unwrap();
        let answers: Vec<Value> = heard.iter().filter_map(|frame| serde_json::from_str(frame.strip_prefix("3:::")?).ok()).collect();
        (answers.len() as u32 == world.fake.pushed.load(Ordering::Relaxed)).then_some(answers)
    });
    assert!(answered.iter().enumerate().all(|(at, answer)| answer["id"] == at as u64 + 1 && answer["status"] == 200 && answer["body"] == ""));
}

#[test]
fn sending_editing_reacting_deleting_and_reading_go_to_teams() {
    let world = World::start();
    world.ready();
    let ana = key(CHAT_ANA);
    world.open(&ana, 3);
    let path = |tail: &str| format!("/chat/v1/users/ME/conversations/{CHAT_ANA}{tail}");

    // Send: pending at once, then the copy push delivers replaces it under Teams' own id.
    let client_id = "1760000999000111";
    let pending = world.send(&ana, client_id, "hello <there>\nAna");
    assert_eq!((pending.id.as_str(), &pending.state), (client_id, &SendState::Pending));
    let sent = world.until("the message to be accepted", || {
        world.messages(&ana).into_iter().find(|message| message.client_id.as_deref() == Some(client_id) && message.state == SendState::Sent)
    });
    assert_eq!((sent.id.as_str(), sent.text.as_str(), sent.outgoing, sent.sent), ("1760001000000", "hello <there>\nAna", true, 1_760_001_000));
    assert_eq!(sent.sender.id, ME);
    let posted = world.fake.calls("POST", &path("/messages")).pop().unwrap();
    // Exactly these five fields: Teams accepts more and silently drops the message.
    assert_eq!(
        posted.json(),
        json!({
            "clientmessageid": client_id, "content": "<p>hello &lt;there&gt;<br>Ana</p>", "messagetype": "RichText/Html",
            "contenttype": "text", "imdisplayname": "Me Myself",
        })
    );
    // The echo has arrived by now, and there is still one row.
    world.until("the echo on push", || (world.fake.pushed.load(Ordering::Relaxed) == 1).then_some(()));
    sleep(Duration::from_millis(300));
    let copies = world.messages(&ana).into_iter().filter(|message| message.text.starts_with("hello")).count();
    assert_eq!(copies, 1);
    assert_eq!(world.conversation(&ana).unwrap().unread, 0, "answering reads the chat");

    // A rate limit is told to the user, not waited out behind their back.
    world.send(&ana, "1760000999000222", "limit me");
    let failed = world.until("the refused send", || world.message(&ana, "1760000999000222").filter(|message| message.state != SendState::Pending));
    assert_eq!(failed.state, SendState::Failed { reason: "Teams is rate limiting you. Try again in 7 s.".to_owned() });

    // Edit: Teams is asked first, and the message changes once it agreed.
    let edit = Request::Edit { conversation: ana.clone(), message_id: sent.id.clone(), text: "hello Ana".to_owned(), spans: Vec::new(), suppress_embeds: false, keep_attachments: None };
    assert_eq!(world.ask(edit), Response::Ok);
    let put = world.fake.calls("PUT", &path("/messages/1760001000000")).pop().expect("the edit reached Teams");
    assert_eq!((put.json()["content"].as_str(), put.json()["messagetype"].as_str()), (Some("<p>hello Ana</p>"), Some("RichText/Html")));
    let edited = world.message(&ana, &sent.id).unwrap();
    assert_eq!((edited.text.as_str(), edited.edited), ("hello Ana", true));

    // React and take it back, under Teams' name for the emoji.
    let react = |emoji: &str, on: bool| Request::React { conversation: ana.clone(), message_id: "1760000500500".to_owned(), emoji: emoji.to_owned(), on , burst: false };
    assert_eq!(world.ask(react("👍", true)), Response::Ok);
    let given = world.until("the reaction to reach Teams", || world.fake.calls("PUT", &path("/messages/1760000500500/properties")).pop());
    assert_eq!((given.query.as_str(), given.json()["emotions"]["key"].as_str()), ("name=emotions", Some("like")));
    assert!(given.json()["emotions"]["value"].as_u64().is_some_and(|at| at > 1_700_000_000_000));
    assert_eq!(world.ask(react("👍", false)), Response::Ok);
    let taken = world.until("the reaction to be taken back", || world.fake.calls("DELETE", &path("/messages/1760000500500/properties")).pop());
    assert_eq!(taken.json(), json!({"emotions": {"key": "like"}}));
    // A skin tone stays on the catalog's tone base (`yes`), not the plain `like` key.
    assert_eq!(world.ask(react("👍🏽", true)), Response::Ok);
    let toned = world.until("the toned reaction to reach Teams", || {
        world.fake.calls("PUT", &path("/messages/1760000500500/properties")).into_iter().rev().find(|call| call.json()["emotions"]["key"].as_str() == Some("yes-tone3"))
    });
    assert!(toned.json()["emotions"]["value"].as_u64().is_some());
    // Squid is in the catalog, so it goes out under that key.
    assert_eq!(world.ask(react("🦑", true)), Response::Ok);
    let squid = world.until("the squid reaction to reach Teams", || {
        world.fake.calls("PUT", &path("/messages/1760000500500/properties")).into_iter().rev().find(|call| call.json()["emotions"]["key"].as_str() == Some("1f991_squid"))
    });
    assert_eq!(squid.json()["emotions"]["key"].as_str(), Some("1f991_squid"));
    let Response::Reactions { rules, .. } = world.ask(Request::Reactions { conversation: ana.clone() }) else {
        panic!("no rules");
    };
    assert_eq!(rules.set, protocol::ReactionSet::Any);
    assert!(rules.tones);
    assert!(rules.only.is_empty());
    // One the catalog cannot name is refused, and Teams is not asked.
    let before = world.fake.calls("PUT", &path("/messages/1760000500500/properties")).len();
    let unkeyed = world.ask(react("\u{e000}", true));
    assert_eq!(
        unkeyed,
        Response::Error { code: protocol::ErrorCode::Refused, detail: "Teams refused (400: tinyclient does not know Teams' name for that emoji yet).".to_owned() }
    );
    assert_eq!(world.fake.calls("PUT", &path("/messages/1760000500500/properties")).len(), before);

    // Mark read: the read marker, at that message.
    assert_eq!(world.ask(Request::MarkRead { conversation: ana.clone(), message_id: sent.id.clone() }), Response::Ok);
    let marked = world.until("Teams to be told the chat was read", || world.fake.calls("PUT", &path("/properties")).pop());
    assert_eq!(marked.query, "name=consumptionhorizon");
    let horizon = marked.json()["consumptionhorizon"].as_str().unwrap().to_owned();
    let parts: Vec<&str> = horizon.split(';').collect();
    assert_eq!((parts.len(), parts[0], parts[2]), (3, "1760001000000", "1760001000000"));
    assert!(parts[1].parse::<u64>().unwrap() > 1_700_000_000_000);

    // P2 off: the chat is read here and Teams is not told.
    let scope = protocol::settings::account_scope(&ana.account());
    let receipts = |value: Option<&str>| Request::Set { scope: scope.clone(), key: protocol::settings::RECEIPTS.to_owned(), value: value.map(str::to_owned) };
    assert_eq!(world.ask(receipts(Some("off"))), Response::Ok);
    let told = world.fake.calls("PUT", &path("/properties")).len();
    assert_eq!(world.ask(Request::MarkRead { conversation: ana.clone(), message_id: "1760000500500".to_owned() }), Response::Ok);
    sleep(Duration::from_millis(400));
    assert_eq!(world.fake.calls("PUT", &path("/properties")).len(), told, "Teams heard a read with receipts off");
    assert_eq!(world.ask(receipts(None)), Response::Ok);

    // Typing: one signal however often the draft changes.
    for _ in 0..3 {
        assert_eq!(world.ask(Request::Typing { conversation: ana.clone(), activity: protocol::Compose::Typing }), Response::Ok);
    }
    let typed = world.until("the typing signal", || {
        let signals: Vec<Call> = world.fake.calls("POST", &path("/messages")).into_iter().filter(|call| call.json()["messagetype"] == "Control/Typing").collect();
        (!signals.is_empty()).then_some(signals)
    });
    sleep(Duration::from_millis(400));
    assert_eq!(typed.len(), 1);
    assert_eq!(typed[0].json(), json!({"content": "", "contenttype": "Application/Message", "messagetype": "Control/Typing"}));

    // Delete: gone here once Teams agreed.
    assert_eq!(world.ask(Request::Delete { conversation: ana.clone(), message_id: sent.id.clone(), scope: protocol::DeleteScope::Everyone }), Response::Ok);
    let deleted = world.fake.calls("DELETE", &path("/messages/1760001000000")).pop().expect("the delete reached Teams");
    assert_eq!(deleted.query, "behavior=softDelete");
    assert!(world.message(&ana, &sent.id).is_none());

    // A reply typed in a chain's pane goes to the chain and counts on its post.
    let general = key(GENERAL);
    world.open(&general, 6);
    world.until("the chain", || world.conversation(&chain()));
    world.send(&chain(), "1760000999000333", "looking now");
    let reply = world.until("the reply to be accepted", || {
        world.messages(&chain()).into_iter().find(|message| message.client_id.as_deref() == Some("1760000999000333") && message.state == SendState::Sent)
    });
    assert_eq!(reply.text, "looking now");
    let to_chain = world.fake.calls("POST", &format!("{GENERAL};messageid={ROOT}/messages")).pop().expect("posted to the chain");
    assert!(to_chain.raw.ends_with("19%3Aplatform0general%40thread.tacv2%3Bmessageid%3D1760000200200/messages"), "{}", to_chain.raw);
    world.until("the post to count it", || world.message(&general, ROOT).filter(|post| post.thread.as_ref().is_some_and(|thread| thread.replies == 3)));
    assert!(world.message(&general, &reply.id).is_none());
}

#[test]
fn people_are_searched_watched_and_called_through_the_official_app() {
    let world = World::start();
    world.ready();

    // The directory is searched on Teams' side, with the query as the body.
    let asked = || Request::People { network: Some(Network::Teams), relation: None, query: Some("dee".to_owned()), offset: 0, limit: 25 };
    let found = world.until("the search to find Dee", || match world.ask(asked()) {
        Response::People { people, .. } => people.into_iter().find(|person| person.name == "Dee Park"),
        _ => None,
    });
    assert_eq!((found.key.id.as_str(), found.handle.as_str(), found.relation), (DEE, "dee@contoso.com", Relation::None));
    let searched = world.fake.calls("POST", "/beta/users/searchV2");
    assert_eq!((searched.len(), searched[0].body.as_str()), (1, "dee"));

    // Starting a chat creates it on Teams and it is a row at once.
    let Response::Conversation { conversation } = world.ask(Request::StartDirect { person: key(DEE) }) else {
        panic!("no chat");
    };
    assert_eq!((conversation.key.id.as_str(), conversation.kind, conversation.title.as_str()), (CHAT_DEE, ConversationKind::Direct, "Dee Park"));
    assert_eq!((conversation.peer.as_deref(), conversation.space.as_deref()), (Some(DEE), None));
    let created = world.fake.calls("POST", "/chat/v1/threads").pop().unwrap().json();
    assert_eq!(created["members"], json!([{"id": ME, "role": "Admin"}, {"id": DEE, "role": "Admin"}]));
    assert_eq!(created["properties"], json!({"threadType": "chat", "fixedRoster": true, "uniquerosterthread": true}));
    // Asked again, it is the chat already made.
    assert!(matches!(world.ask(Request::StartDirect { person: key(DEE) }), Response::Conversation { conversation } if conversation.key.id == CHAT_DEE));
    assert_eq!(world.fake.calls("POST", "/chat/v1/threads").len(), 1);

    // Opening the card asks for her presence, so the change is in the log from here.
    let Response::Status { seq, .. } = world.ask(Request::Status) else {
        panic!("no status");
    };
    // A person's card says what their organization says of them.
    let Response::Profile { profile } = world.ask(Request::Profile { person: key(ANA), space: None }) else {
        panic!("no profile");
    };
    // Title, department and email each in their place; nothing left as a bio.
    assert_eq!((profile.person.name.as_str(), profile.bio.as_str()), ("Ana Ruiz", ""));
    assert_eq!((profile.title.as_str(), profile.department.as_str()), ("Staff Engineer", "Platform"));
    assert_eq!(
        profile.contacts.iter().map(|contact| contact.value.as_str()).collect::<Vec<_>>(),
        ["ana@contoso.com", "+351 21 555 0100", "+351 91 555 0199"]
    );

    // Presence is asked for exactly who is on screen, together.
    let watch = || Request::Watch(Watching { people: vec![key(ANA)], ..Watching::default() });
    let seen = world.until("Ana's presence", || match world.ask(watch()) {
        Response::Watching { people, .. } => people.into_iter().find(|person| person.presence != Presence::Unknown),
        _ => None,
    });
    // In a meeting is Busy, not do-not-disturb, and what she is doing rides beside it.
    assert_eq!((seen.key.id.as_str(), seen.presence), (ANA, Presence::Busy));
    assert_eq!(seen.activity.as_ref().map(|activity| activity.kind), Some(protocol::ActivityKind::InMeeting));
    // Her note rides with the presence itself, read for its words.
    let Response::Changes { changes, .. } = world.ask(Request::Wait { since: seq }) else {
        panic!("no changes");
    };
    let told = changes.into_iter().find_map(|change| match change {
        Change::Presence { person, presence, status, .. } if person == key(ANA) => Some((presence, status)),
        _ => None,
    });
    // What she is doing comes before her note.
    assert_eq!(told, Some((Presence::Busy, "In a meeting".to_owned())));
    // Opening the card asks for her alone. The watch then asks for her and me, on the adapter thread.
    let together = json!([{"mri": ANA}, {"mri": ME}]);
    world.until("who is on screen, and me", || {
        world.fake.calls("POST", "/presence/v1/presence/getpresence/").into_iter().any(|call| call.json() == together).then_some(())
    });
    // Asked again at once for the same people, Teams is not asked again.
    let asked = world.fake.calls("POST", "/presence/v1/presence/getpresence/").len();
    world.ask(watch());
    sleep(Duration::from_millis(400));
    assert_eq!(world.fake.calls("POST", "/presence/v1/presence/getpresence/").len(), asked);

    // My own presence is set only when I ask.
    assert!(world.fake.calls("PUT", "/presence/v1/me/forceavailability/").is_empty());
    let set = Request::SetPresence { account: key("").account(), presence: Presence::Dnd, status: None, status_emoji: None, clear_at: None };
    assert_eq!(world.ask(set), Response::Ok);
    assert_eq!(world.fake.calls("PUT", "/presence/v1/me/forceavailability/").pop().unwrap().json(), json!({"availability": "DoNotDisturb"}));

    // The team's roster: owners, members and guests, in that order. A bot stays a member.
    let Response::Members { members, sections, .. } = world.ask(Request::Members { conversation: key(GENERAL), offset: 0, limit: 50 }) else {
        panic!("no members");
    };
    let named: Vec<(&str, u32)> = sections.iter().map(|section| (section.name.as_str(), section.count)).collect();
    assert_eq!(named, [("Owners", 1), ("Members", 3), ("Guests", 1)]);
    let listed: Vec<(&str, bool)> = members.iter().map(|member| (member.name.as_str(), member.bot)).collect();
    assert_eq!(listed, [("Me Myself", false), ("Ana Ruiz", false), ("Ben Okafor", false), ("Deploy Bot", true), ("Dee Park", false)]);

    // Calls and meetings are the official app's: a link, never a call here.
    let link = |conversation: &str| match world.ask(Request::Handoff { conversation: key(conversation) }) {
        Response::Link { url } => url,
        other => panic!("{other:?}"),
    };
    assert_eq!(link(CHAT_ANA), "msteams:/l/call/0/0?users=ana%40contoso.com");
    assert_eq!(link("19:grp1@thread.v2"), "msteams:/l/chat/19%3Agrp1%40thread.v2/conversations");
    assert_eq!(
        link(GENERAL),
        format!("msteams:/l/channel/19%3Aplatform0general%40thread.tacv2/General?groupId=e0873025-0000-4000-8000-00000000beef&tenantId={HOME}")
    );
    assert!(matches!(world.ask(Request::CallStart { conversation: key(CHAT_ANA) }), Response::Error { .. }), "a Teams call is never carried here");
}

#[test]
fn a_team_answers_space_info_from_its_own_thread() {
    let world = World::start();
    world.ready();

    let Response::SpaceInfo { info } = world.ask(Request::SpaceInfo { space: key(GENERAL) }) else {
        panic!("no space info");
    };
    assert_eq!(info.space.name.as_str(), "Platform");
    assert_eq!(info.description.as_str(), "How the platform ships");
    assert_eq!(info.members, Some(5));
    assert_eq!(info.roles, ["Owner"]);
    let fetched = world.fake.calls("GET", &format!("/v1/threads/{GENERAL}"));
    assert_eq!(fetched.len(), 1, "the team's thread is read once");
}

#[test]
fn mentions_missed_while_closed_info_mute_seen_hidden_chats_and_files_through_onedrive() {
    let world = World::start();
    world.ready();
    let grp1 = key("19:grp1@thread.v2");

    // The Activity stream is read once at connect: a mention in a chat while tinyclient was
    // closed counts there; one already read (General, before its marker) and a reaction do not.
    let counted = world.until("the missed mention", || world.conversation(&grp1).filter(|row| row.mentions == 1));
    assert_eq!(counted.unread, 1);
    assert_eq!(world.conversation(&key(GENERAL)).unwrap().mentions, 0);
    assert_eq!(world.fake.calls("GET", "/48:notifications/messages").len(), 1);
    let Response::Conversations { counts, .. } = world.ask(Request::Inbox { network: Some(Network::Teams), filter: protocol::InboxFilter::Mentions, offset: 0, limit: 50 }) else {
        panic!("no inbox");
    };
    assert_eq!(counts.mentions, 1);

    // What connecting asked: the token audiences, authz, the one list, one lookup of the chats'
    // people, one lookup of the blocklist's unnamed person, and one page of the Activity stream.
    // History is fetched for the unread chats only.
    world.until("the unread chat to be warmed", || world.fake.calls("GET", &format!("{CHAT_ANA}/messages")).pop());
    let calls = world.fake.calls.lock().unwrap().clone();
    let at_connect: Vec<String> = calls.iter().map(|call| format!("{} {}", call.method, call.path.rsplit('/').next().unwrap_or(""))).collect();
    let lists = calls.iter().filter(|call| call.path.ends_with("/teams/users/me")).count();
    // The list is answered 401 once by the fake (a stale token), so twice.
    assert_eq!(lists, 2, "{at_connect:#?}");
    let profiles: Vec<Value> = calls
        .iter()
        .filter(|call| call.method == "POST" && call.path.ends_with("/fetchShortProfile"))
        .map(|call| call.json())
        .collect();
    assert_eq!(profiles.len(), 2, "{at_connect:#?}");
    assert!(profiles.iter().any(|body| body.as_array().is_some_and(|ids| ids.len() > 1)), "the chats' people are one batch");
    assert!(profiles.iter().any(|body| body == &json!(["8:live:bare_blocked_user"])));
    assert_eq!(calls.iter().filter(|call| call.path.contains("/48:")).count(), 1, "the call log is not read");

    // The info pane: one description of the thread.
    let Response::ConversationInfo { info } = world.ask(Request::ConversationInfo { conversation: key(GENERAL) }) else {
        panic!("no info");
    };
    assert_eq!((info.description.as_str(), info.members, info.notify), ("How the platform ships", Some(5), protocol::Notify::All));
    assert_eq!(
        info.link,
        format!("https://teams.microsoft.com/l/channel/19%3Aplatform0general%40thread.tacv2/General?groupId=e0873025-0000-4000-8000-00000000beef&tenantId={HOME}")
    );
    let Response::ConversationInfo { info: chat } = world.ask(Request::ConversationInfo { conversation: grp1.clone() }) else {
        panic!("no chat info");
    };
    assert_eq!(chat.link, "https://teams.microsoft.com/l/chat/19%3Agrp1%40thread.v2/conversations");

    // Mute is set on Teams, then shown.
    assert_eq!(world.ask(Request::SetMute { conversation: grp1.clone(), notify: protocol::Notify::Nothing, until: None }), Response::Ok);
    let muted = world.fake.calls("PUT", "19:grp1@thread.v2/properties").pop().unwrap();
    assert_eq!((muted.query.as_str(), muted.json()), ("name=alerts", json!({"alerts": "false"})));
    assert!(world.conversation(&grp1).unwrap().muted);

    // Opening a chat whose last message is mine asks who has read it: everyone has.
    let launch = key("19:grp2@thread.v2");
    assert!(!world.conversation(&launch).unwrap().seen);
    world.messages(&launch);
    world.until("the launch chat to be seen", || world.conversation(&launch).filter(|row| row.seen));
    assert_eq!(world.fake.calls("GET", "/consumptionhorizons").len(), 1);
    // A chat whose last message is not mine is not asked about.
    world.messages(&key(CHAT_ANA));
    world.until("Ana's chat to be read", || world.fake.calls("GET", &format!("{CHAT_ANA}/messages")).pop());
    sleep(Duration::from_millis(300));
    assert_eq!(world.fake.calls("GET", "/consumptionhorizons").len(), 1);

    // A hidden chat comes back with a new message, as in Teams.
    world.fake.push("NewMessage", message("19:gone@thread.v2", None, 1_760_000_700_700, DEE, "Dee Park", "<p>still there?</p>"), false);
    world.until("the hidden chat to come back", || world.conversation(&key("19:gone@thread.v2")).filter(|row| !row.hidden));

    // A colleague out of office: their card says so, in their own words, until when.
    let search = || Request::People { network: Some(Network::Teams), relation: None, query: Some("dee".to_owned()), offset: 0, limit: 25 };
    world.until("Dee to be found", || match world.ask(search()) {
        Response::People { people, .. } => people.into_iter().find(|person| person.key == key(DEE)),
        _ => None,
    });
    world.until("Dee's presence", || match world.ask(Request::Watch(Watching { people: vec![key(DEE)], ..Watching::default() })) {
        Response::Watching { people, .. } => people.into_iter().find(|person| person.presence == Presence::Idle),
        _ => None,
    });
    let Response::Profile { profile } = world.ask(Request::Profile { person: key(DEE), space: None }) else {
        panic!("no profile");
    };
    assert_eq!((profile.away.as_str(), profile.away_until), ("Back Monday, ask Ben", Some(1_792_396_800)));
    assert_eq!((profile.title.as_str(), profile.department.as_str()), ("Product Manager", "Product"));

    // A file in a 1:1 chat uploads to OneDrive and shares ONLY with the chat's members via
    // Graph `/invite` — never an organization-wide `/createLink`.
    // On Windows "/tmp" has no drive; chatd takes only absolute paths.
    let staged = std::path::absolute(format!("/tmp/tinyclient-teams-file-{}", std::process::id())).unwrap();
    std::fs::create_dir_all(&staged).unwrap();
    let path = staged.join("notes.txt");
    std::fs::write(&path, b"standup notes").unwrap();
    let with = protocol::Outgoing {
        files: vec![protocol::OutgoingFile { alt: String::new(), path: path.to_string_lossy().into_owned(), name: String::new(), spoiler: false, as_file: false, original: false, view_once: false, media: None }],
        ..Default::default()
    };
    let asked = Request::Send { conversation: key(CHAT_ANA), client_id: "88001".into(), text: "notes attached".into(), reply_to: None, with };
    let answer = world.ask(asked);
    assert!(matches!(answer, Response::Sent { .. }), "chat file send failed: {answer:?}");
    world.until("chat file message sent", || {
        world.messages(&key(CHAT_ANA)).into_iter().find(|m| m.client_id.as_deref() == Some("88001") && m.state == SendState::Sent)
    });
    assert!(!world.fake.calls("POST", ":/createUploadSession").is_empty());
    let invites = world.fake.calls("POST", "/v1.0/me/drive/items/01ITEM/invite");
    assert_eq!(invites.len(), 1, "expected per-member invite");
    let invite_body = invites[0].json();
    assert_eq!(invite_body["recipients"][0]["email"].as_str(), Some("ana@contoso.com"));
    assert_eq!(invite_body["requireSignIn"], true);
    assert_eq!(invite_body["sendInvitation"], false);
    assert!(world.fake.calls("POST", "/createLink").is_empty(), "must never create an organization-wide link");
    let _ = std::fs::remove_dir_all(&staged);
}

/// Walks toward the start of a chain, asking for the page before each edge.
fn reached_reply_one(world: &World, chain: &Key) -> bool {
    let mut page = world.messages(chain);
    if page.is_empty() {
        return false;
    }
    for _ in 0..8 {
        if page.iter().any(|message| message.text == "reply 1") {
            return true;
        }
        let oldest = page.iter().min_by_key(|message| message.id.parse::<u64>().unwrap_or(0)).unwrap().id.clone();
        let asked = Request::Messages { conversation: chain.clone(), page: Page::Before { id: oldest }, limit: 200 };
        let Response::Messages { messages, .. } = world.ask(asked) else {
            return false;
        };
        if messages.is_empty() {
            return false;
        }
        page = messages;
    }
    false
}

#[test]
fn a_chain_of_450_replies_loads_in_three_pages_and_an_old_reply_opens() {
    let world = World::start();
    world.ready();
    let chain = key(&format!("{GENERAL};messageid={LONG}"));
    world.until("the newest replies", || Some(world.messages(&chain)).filter(|messages| messages.iter().any(|message| message.text == "reply 450")));
    world.until("all 450 replies", || reached_reply_one(&world, &chain).then_some(()));
    let pages = world.fake.calls("GET", &format!("{GENERAL};messageid={LONG}/messages"));
    assert_eq!(pages.len(), 3, "{:?}", pages.iter().map(|call| call.query.clone()).collect::<Vec<_>>());
    assert!(pages[0].query.contains("pageSize=200") && pages[0].query.contains("startTime=1") && !pages[0].query.contains("syncState"), "{}", pages[0].query);
    assert!(pages[1].query.contains("syncState=chaincursor1") && pages[1].query.contains("pageSize=200"), "{}", pages[1].query);
    assert!(pages[2].query.contains("syncState=chaincursor2") && pages[2].query.contains("pageSize=200"), "{}", pages[2].query);

    let around = reply_at(10).to_string();
    let jump = key(&format!("{GENERAL};messageid={JUMP}"));
    let asked = Request::Messages { conversation: jump.clone(), page: Page::Around { id: around.clone() }, limit: 50 };
    world.ask(asked.clone());
    world.until("reply 10", || match world.ask(asked.clone()) {
        Response::Messages { messages, .. } => messages.into_iter().find(|message| message.id == around),
        _ => None,
    });
    let jumped = world.fake.calls("GET", &format!("{GENERAL};messageid={JUMP}/messages"));
    assert_eq!(jumped.len(), 1, "{:?}", jumped.iter().map(|call| call.query.clone()).collect::<Vec<_>>());
    assert!(jumped[0].query.contains("pageSize=200") && jumped[0].query.contains(&format!("endTime={}", reply_at(10) + 1)), "{}", jumped[0].query);
}

#[test]
fn presence_is_asked_only_for_who_is_watched_and_a_rate_limit_is_waited_out_once() {
    let world = World::start();
    world.ready();
    // Connected and idle, nobody on screen: presence is pushed or not asked at all.
    sleep(Duration::from_millis(500));
    assert!(world.fake.calls("POST", "/presence/v1/presence/getpresence/").is_empty());

    // Someone on screen whose presence is rate limited: asked, waited out once, asked again,
    // and then left; never a third time.
    let limited = key("8:orgid:limit-me");
    world.ask(Request::Watch(Watching { people: vec![limited], ..Watching::default() }));
    world.until("the second try", || (world.fake.calls("POST", "/presence/v1/presence/getpresence/").len() >= 2).then_some(()));
    sleep(Duration::from_millis(1600));
    assert_eq!(world.fake.calls("POST", "/presence/v1/presence/getpresence/").len(), 2);
}

#[test]
fn leaving_a_group_chat_removes_myself_and_drops_the_row() {
    let world = World::start();
    world.ready();
    let grp1 = key("19:grp1@thread.v2");
    assert!(world.conversation(&grp1).is_some());

    assert_eq!(world.ask(Request::Leave { conversation: grp1.clone(), silent: false }), Response::Ok);
    let left = world.fake.calls("DELETE", &format!("/v1/threads/19:grp1@thread.v2/members/{ME}"));
    assert_eq!(left.len(), 1);
    assert!(world.conversation(&grp1).is_none());
}

#[test]
fn setting_a_status_message_publishes_the_note_and_availability() {
    let world = World::start();
    world.ready();

    let set = Request::SetPresence {
        account: key("").account(),
        presence: Presence::Dnd,
        status: Some("Heads down until 3".to_owned()),
        status_emoji: None,
        clear_at: None,
    };
    assert_eq!(world.ask(set), Response::Ok);
    let avail = world.fake.calls("PUT", "/presence/v1/me/forceavailability/").pop().expect("availability set");
    assert_eq!(avail.json(), json!({"availability": "DoNotDisturb"}));
    let note = world.fake.calls("PUT", "/presence/v1/me/publishnote").pop().expect("note published");
    assert_eq!(note.json()["message"], json!("Heads down until 3"));
    assert!(note.json()["expiry"].as_str().is_some_and(|e| !e.is_empty()));

    // Clearing the status message publishes an empty note.
    let clear = Request::SetPresence {
        account: key("").account(),
        presence: Presence::Online,
        status: Some(String::new()),
        status_emoji: None,
        clear_at: None,
    };
    assert_eq!(world.ask(clear), Response::Ok);
    let cleared = world.fake.calls("PUT", "/presence/v1/me/publishnote").pop().expect("note cleared");
    assert_eq!(cleared.json()["message"], json!(""));
}

#[test]
fn sending_a_mention_writes_the_span_and_properties_mentions() {
    let world = World::start();
    world.ready();
    let ana = key(CHAT_ANA);
    world.open(&ana, 3);

    let client_id = "1760000999000444";
    world.send(&ana, client_id, &format!("hi <@{ANA}|Ana Ruiz> check <#{GENERAL}|General>"));
    let sent = world.until("the mention message to be accepted", || {
        world.messages(&ana).into_iter().find(|message| message.client_id.as_deref() == Some(client_id) && message.state == SendState::Sent)
    });
    let posted = world.fake.calls("POST", &format!("/chat/v1/users/ME/conversations/{CHAT_ANA}/messages")).pop().expect("posted");
    let body = posted.json();
    assert_eq!(
        body["content"].as_str(),
        Some("<p>hi <span itemscope=\"\" itemtype=\"http://schema.skype.com/Mention\" itemid=\"0\">Ana Ruiz</span> check <span itemscope=\"\" itemtype=\"http://schema.skype.com/Mention\" itemid=\"1\">General</span></p>")
    );
    let mentions: Vec<Value> = serde_json::from_str(body["properties"]["mentions"].as_str().expect("properties.mentions string")).unwrap();
    assert_eq!(mentions.len(), 2);
    assert_eq!((mentions[0]["itemid"].as_u64(), mentions[0]["mri"].as_str(), mentions[0]["mentionType"].as_str(), mentions[0]["displayName"].as_str()), (Some(0), Some(ANA), Some("person"), Some("Ana Ruiz")));
    assert_eq!((mentions[1]["itemid"].as_u64(), mentions[1]["mri"].as_str(), mentions[1]["mentionType"].as_str(), mentions[1]["displayName"].as_str()), (Some(1), Some(GENERAL), Some("channel"), Some("General")));
    assert_eq!(sent.text, "hi @Ana Ruiz check @General");
    let found = ranges(&sent);
    assert!(found.contains(&("@Ana Ruiz", &Style::Mention { kind: MentionKind::User, id: ANA.into() })));
    assert!(found.contains(&("@General", &Style::Mention { kind: MentionKind::Everyone, id: GENERAL.into() })));
}

#[test]
fn editing_a_message_preserves_formatting_mentions_images_and_subject() {
    let world = World::start();
    world.ready();
    let general = key(GENERAL);
    world.open(&general, 6);

    let img_url = format!("{}/ams/v1/objects/0-weu-d1-editimg/views/imgo", world.fake.base);
    let post_id = 1_760_000_800_800u64;
    let mut post = message(
        GENERAL,
        Some(&post_id.to_string()),
        post_id,
        ME,
        "Me Myself",
        &format!(
            "<p>Ship <b>today</b> with <span itemscope=\"\" itemtype=\"http://schema.skype.com/Mention\" itemid=\"0\">Ana Ruiz</span></p>\
             <p><img src=\"{img_url}\" alt=\"chart\" itemtype=\"http://schema.skype.com/AMSImage\" width=\"400\" height=\"300\"></p>"
        ),
    );
    post["properties"] = json!({
        "subject": "Release plan",
        "mentions": json!([{"@type": "http://schema.skype.com/Mention", "itemid": 0, "mri": ANA, "mentionType": "person", "displayName": "Ana Ruiz"}]).to_string(),
    });
    world.fake.push("NewMessage", post, false);
    let stored = world.until("the outgoing post to arrive", || world.message(&general, &post_id.to_string()));
    assert_eq!(stored.attachments.len(), 1);

    let edit = Request::Edit {
        conversation: general.clone(),
        message_id: post_id.to_string(),
        text: format!("**Release plan**\nShip **tomorrow** with <@{ANA}|Ana Ruiz>"),
        spans: Vec::new(),
        suppress_embeds: false,
        keep_attachments: None,
    };
    assert_eq!(world.ask(edit), Response::Ok);
    let put = world.fake.calls("PUT", &format!("/chat/v1/users/ME/conversations/{GENERAL}/messages/{post_id}")).pop().expect("edit PUT");
    let body = put.json();
    let html = body["content"].as_str().unwrap_or("");
    assert!(html.contains("<strong>tomorrow</strong>"), "bold stripped: {html}");
    assert!(html.contains("itemtype=\"http://schema.skype.com/Mention\""), "mention markup stripped: {html}");
    assert!(html.contains("0-weu-d1-editimg/views/imgo"), "inline image stripped: {html}");
    assert!(!html.contains("Release plan"), "subject doubled in body: {html}");
    assert_eq!(body["properties"]["subject"].as_str(), Some("Release plan"));
    let mentions: Vec<Value> = serde_json::from_str(body["properties"]["mentions"].as_str().expect("properties.mentions")).unwrap();
    assert_eq!(mentions.len(), 1);
    assert_eq!((mentions[0]["mri"].as_str(), mentions[0]["displayName"].as_str()), (Some(ANA), Some("Ana Ruiz")));

    let updated = world.message(&general, &post_id.to_string()).unwrap();
    assert_eq!(updated.text, "Release plan\nShip tomorrow with @Ana Ruiz");
    let found = ranges(&updated);
    assert!(found.contains(&("Release plan", &Style::Bold)));
    assert!(found.contains(&("tomorrow", &Style::Bold)));
    assert!(found.contains(&("@Ana Ruiz", &Style::Mention { kind: MentionKind::User, id: ANA.into() })));
    assert_eq!(updated.attachments.len(), 1);
}

#[test]
fn reply_to_my_channel_post_marks_chain_and_channel_unread_while_untouched_post_does_not() {
    let world = World::start();
    world.ready();
    let deploys = key(DEPLOYS);
    world.open(&deploys, 1);
    assert_eq!(world.conversation(&deploys).unwrap().unread, 0);

    // 1. A reply to someone else's post I never touched does not raise unread on the chain or channel.
    let ben_root = "1760000400400";
    let ben_chain = key(&format!("{DEPLOYS};messageid={ben_root}"));
    world.fake.push("NewMessage", message(DEPLOYS, Some(ben_root), 1_760_000_850_000, ANA, "Ana Ruiz", "<p>nice</p>"), false);
    let ben_post = world.until("Ben's post to count the reply", || {
        world.message(&deploys, ben_root).filter(|post| post.thread.as_ref().is_some_and(|thread| thread.replies == 1))
    });
    assert_eq!(ben_post.thread.unwrap().unread, 0);
    assert_eq!(world.conversation(&ben_chain).unwrap().unread, 0);
    assert_eq!(world.conversation(&deploys).unwrap().unread, 0);

    // 2. A reply to a post I wrote raises unread on the chain, the post's thread summary, and the channel.
    let client_id = "1760000999000555";
    world.send(&deploys, client_id, "deploying v514?");
    let mine = world.until("my post to be accepted", || {
        world.messages(&deploys).into_iter().find(|message| message.client_id.as_deref() == Some(client_id) && message.state == SendState::Sent)
    });
    assert_eq!(world.conversation(&deploys).unwrap().unread, 0);
    let my_chain = key(&format!("{DEPLOYS};messageid={}", mine.id));
    let reply_id = 1_760_001_500_000u64;
    world.fake.push("NewMessage", message(DEPLOYS, Some(&mine.id), reply_id, ANA, "Ana Ruiz", "<p>go ahead</p>"), false);
    let my_post = world.until("my post to count the reply", || {
        world.message(&deploys, &mine.id).filter(|post| post.thread.as_ref().is_some_and(|thread| thread.replies == 1))
    });
    assert_eq!(my_post.thread.unwrap().unread, 1);
    assert_eq!(world.conversation(&my_chain).unwrap().unread, 1);
    assert!(world.conversation(&deploys).unwrap().unread >= 1);

    // 3. Marking the chain read clears ThreadSummary.unread on the post.
    assert_eq!(world.ask(Request::MarkRead { conversation: my_chain.clone(), message_id: reply_id.to_string() }), Response::Ok);
    let read_post = world.until("my post thread unread to clear", || {
        world.message(&deploys, &mine.id).filter(|post| post.thread.as_ref().is_some_and(|thread| thread.unread == 0))
    });
    assert_eq!(read_post.thread.unwrap().unread, 0);
}

#[test]
fn chat_pin_hide_and_delete_sync_with_teams() {
    let world = World::start();
    world.ready();

    // Capabilities advertise chat pinning, hiding (close_direct), and deleting (clear_history).
    let caps = match world.ask(Request::Status) {
        Response::Status { accounts, .. } => accounts.into_iter().find(|a| a.key.account == HOME).unwrap().can,
        other => panic!("unexpected: {other:?}"),
    };
    assert!(caps.pin_chats > 0 && caps.close_direct && caps.clear_history);

    let grp1 = key("19:grp1@thread.v2");
    let grp2 = key("19:grp2@thread.v2");
    assert_eq!(world.conversation(&grp1).unwrap().pin, None);

    // Pin grp1 and grp2 in order.
    assert_eq!(
        world.ask(Request::File { conversation: grp1.clone(), pinned: Some(true), archived: None, folder_add: None, folder_remove: None }),
        Response::Ok
    );
    let pinned_call = world.fake.calls("PUT", "19:grp1@thread.v2/properties").pop().unwrap();
    assert_eq!((pinned_call.query.as_str(), pinned_call.json()), ("name=pinned", json!({"pinned": "true"})));
    assert_eq!(world.conversation(&grp1).unwrap().pin, Some(0));

    assert_eq!(
        world.ask(Request::File { conversation: grp2.clone(), pinned: Some(true), archived: None, folder_add: None, folder_remove: None }),
        Response::Ok
    );
    assert_eq!(world.conversation(&grp2).unwrap().pin, Some(1));

    // Unpin grp1.
    assert_eq!(
        world.ask(Request::File { conversation: grp1.clone(), pinned: Some(false), archived: None, folder_add: None, folder_remove: None }),
        Response::Ok
    );
    let unpinned_call = world.fake.calls("PUT", "19:grp1@thread.v2/properties").pop().unwrap();
    assert_eq!((unpinned_call.query.as_str(), unpinned_call.json()), ("name=pinned", json!({"pinned": "false"})));
    assert_eq!(world.conversation(&grp1).unwrap().pin, None);

    // Hide grp1 via CloseDirect; it becomes hidden and writes hidden=true.
    assert_eq!(world.ask(Request::CloseDirect { conversation: grp1.clone() }), Response::Ok);
    let hidden_call = world.fake.calls("PUT", "19:grp1@thread.v2/properties").pop().unwrap();
    assert_eq!((hidden_call.query.as_str(), hidden_call.json()), ("name=hidden", json!({"hidden": "true"})));
    assert!(world.conversation(&grp1).unwrap().hidden);

    // A ConversationUpdate from another device unhides grp1 and pins it.
    world.fake.push(
        "ConversationUpdate",
        json!({"id": "19:grp1@thread.v2", "properties": {"hidden": "false", "pinned": "true"}}),
        false,
    );
    world.until("grp1 unhidden and pinned by push", || {
        world.conversation(&grp1).filter(|row| !row.hidden && row.pin.is_some())
    });

    // Delete grp1 for me only via ClearHistory { delete_chat: true }.
    assert_eq!(
        world.ask(Request::ClearHistory { conversation: grp1.clone(), delete_chat: true, revoke: false }),
        Response::Ok
    );
    assert!(!world.fake.calls("DELETE", "19:grp1@thread.v2").is_empty());
    assert!(world.conversation(&grp1).is_none());

    // Channels cannot be deleted as chats.
    assert!(matches!(
        world.ask(Request::ClearHistory { conversation: key(GENERAL), delete_chat: true, revoke: false }),
        Response::Error { .. }
    ));
}

#[test]
fn link_previews_received_sent_and_opted_out() {
    let world = World::start();
    world.ready();

    let caps = match world.ask(Request::Status) {
        Response::Status { accounts, .. } => accounts.into_iter().find(|a| a.key.account == HOME).unwrap().can,
        other => panic!("unexpected: {other:?}"),
    };
    assert!(caps.suppress_embeds);

    // 1. Received message with web link preview and M365 file link card.
    let chat = key(CHAT_ANA);
    let mut incoming = message(CHAT_ANA, None, 1_760_000_950_000, ANA, "Ana Ruiz", "<p>See https://example.com/doc</p>");
    incoming["properties"]["links"] = json!(json!([
        {
            "url": "https://example.com/doc",
            "title": "Architecture Doc",
            "description": "Design overview",
            "siteName": "Example",
            "previewImage": format!("{}/ams/v1/objects/img-1/views/imgo", world.fake.base),
        },
        {
            "url": "https://contoso.sharepoint.com/:w:/s/Platform/Doc1",
            "fileName": "Spec.docx",
            "fileType": "docx",
            "description": "Shared specification"
        }
    ]).to_string());
    world.fake.push("NewMessage", incoming, false);
    let received = world.until("received message with previews", || world.message(&chat, "1760000950000"));
    assert_eq!(received.previews.len(), 2);
    assert_eq!((received.previews[0].title.as_str(), received.previews[0].site.as_str()), ("Architecture Doc", "Example"));
    assert!(received.previews[0].image.is_some());
    assert_eq!((received.previews[1].title.as_str(), received.previews[1].site.as_str()), ("Spec.docx", "Word · SharePoint"));

    // 2. Sent message with a URL unfurls through Teams' middle tier and attaches properties.links.
    world.send(&chat, "1760000960000001", "Check https://example.com/release");
    let sent = world.until("sent message with preview", || {
        world.messages(&chat).into_iter().find(|m| m.client_id.as_deref() == Some("1760000960000001") && m.state == SendState::Sent)
    });
    assert_eq!(sent.previews.len(), 1);
    assert_eq!(sent.previews[0].title, "TinyClient Release");
    assert_eq!(world.fake.calls("POST", "/v1/urlpreview").len(), 1);
    let posted = world.fake.calls("POST", &format!("{CHAT_ANA}/messages")).pop().unwrap();
    assert!(posted.json()["properties"]["links"].as_str().unwrap_or("").contains("TinyClient Release"));

    // 3. Opting out via suppress_embeds skips unfurl and omits properties.links.
    match world.ask(Request::Send {
        conversation: chat.clone(),
        client_id: "1760000960000002".to_owned(),
        text: "No preview https://example.com/release".to_owned(),
        reply_to: None,
        with: protocol::Outgoing { suppress_embeds: true, ..Default::default() },
    }) {
        Response::Sent { .. } => {}
        other => panic!("unexpected: {other:?}"),
    }
    let opted_out = world.until("opted-out message sent", || {
        world.messages(&chat).into_iter().find(|m| m.client_id.as_deref() == Some("1760000960000002") && m.state == SendState::Sent)
    });
    assert!(opted_out.previews.is_empty());
    assert_eq!(world.fake.calls("POST", "/v1/urlpreview").len(), 1, "suppress_embeds must not call urlpreview");
    let posted2 = world.fake.calls("POST", &format!("{CHAT_ANA}/messages")).pop().unwrap();
    assert!(posted2.json()["properties"]["links"].is_null());
}

#[test]
fn notification_levels_read_write_and_live_update() {
    let world = World::start();
    world.ready();

    let general = key(GENERAL);
    let grp1 = key("19:grp1@thread.v2");

    // Unmuted channel with no explicit override starts at All; setting Mentions updates both alerts and channelNotificationSettings.
    let info = match world.ask(Request::ConversationInfo { conversation: general.clone() }) {
        Response::ConversationInfo { info } => info,
        other => panic!("unexpected: {other:?}"),
    };
    assert_eq!(info.notify, protocol::Notify::All);

    assert_eq!(
        world.ask(Request::SetMute { conversation: general.clone(), notify: protocol::Notify::Mentions, until: None }),
        Response::Ok
    );
    let chan_calls = world.fake.calls("PUT", &format!("{GENERAL}/properties"));
    assert!(chan_calls.iter().any(|c| c.query == "name=alerts" && c.json() == json!({"alerts": "false", "mentions": "true"})));
    assert!(chan_calls.iter().any(|c| c.query == "name=channelNotificationSettings" && c.json()["channelNotificationSettings"]["allPosts"] == "off" && c.json()["channelNotificationSettings"]["mentions"] == "bannerAndFeed"));
    assert!(!world.conversation(&general).unwrap().muted);

    // Update channel back to All: writes alerts=true and channelNotificationSettings allPosts=bannerAndFeed.
    assert_eq!(
        world.ask(Request::SetMute { conversation: general.clone(), notify: protocol::Notify::All, until: None }),
        Response::Ok
    );
    let chan_calls = world.fake.calls("PUT", &format!("{GENERAL}/properties"));
    assert!(chan_calls.iter().any(|c| c.query == "name=alerts" && c.json() == json!({"alerts": "true"})));
    assert!(chan_calls.iter().any(|c| c.query == "name=channelNotificationSettings" && c.json()["channelNotificationSettings"]["allPosts"] == "bannerAndFeed"));
    assert!(!world.conversation(&general).unwrap().muted);

    // Update chat to Mentions: writes alerts=false + mentions=true and does NOT mark row muted.
    assert_eq!(
        world.ask(Request::SetMute { conversation: grp1.clone(), notify: protocol::Notify::Mentions, until: None }),
        Response::Ok
    );
    let grp_call = world.fake.calls("PUT", "19:grp1@thread.v2/properties").pop().unwrap();
    assert_eq!((grp_call.query.as_str(), grp_call.json()), ("name=alerts", json!({"alerts": "false", "mentions": "true"})));
    assert!(!world.conversation(&grp1).unwrap().muted);

    // Live ConversationUpdate push muting grp1 reflects in row.muted.
    world.fake.push(
        "ConversationUpdate",
        json!({"id": "19:grp1@thread.v2", "properties": {"alerts": "false"}}),
        false,
    );
    world.until("grp1 muted by ConversationUpdate", || {
        world.conversation(&grp1).filter(|row| row.muted)
    });
}

#[test]
fn scheduled_chat_message_send_edit_cancel_and_channel_refusal() {
    let world = World::start();
    world.ready();

    let caps = match world.ask(Request::Status) {
        Response::Status { accounts, .. } => accounts.into_iter().find(|a| a.key.account == HOME).unwrap().can,
        other => panic!("unexpected: {other:?}"),
    };
    assert!(caps.schedule);

    let chat = key(CHAT_ANA);
    let future_ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
        + 3600;

    // 1. Schedule a message in a chat.
    match world.ask(Request::Send {
        conversation: chat.clone(),
        client_id: "1760000970000001".to_owned(),
        text: "Remind me in an hour".to_owned(),
        reply_to: None,
        with: protocol::Outgoing { schedule: Some(future_ts), ..Default::default() },
    }) {
        Response::Sent { .. } => {}
        other => panic!("unexpected: {other:?}"),
    }
    let scheduled = world.until("scheduled message sent", || {
        world.messages(&chat).into_iter().find(|m| m.client_id.as_deref() == Some("1760000970000001") && m.state == SendState::Sent)
    });
    assert!(scheduled.id.starts_with("scheduled:"), "got id {}", scheduled.id);
    assert_eq!(scheduled.sent, future_ts);
    let posted = world.fake.calls("POST", &format!("{CHAT_ANA}/messages")).pop().unwrap();
    assert!(posted.json()["properties"]["scheduledTime"].as_str().is_some_and(|s| s.ends_with('Z')));

    // 2. Edit the scheduled message preserves scheduledTime and targets the raw message id.
    let raw_id = scheduled.id.trim_start_matches("scheduled:").to_owned();
    assert_eq!(
        world.ask(Request::Edit {
            conversation: chat.clone(),
            message_id: scheduled.id.clone(),
            text: "Updated reminder".to_owned(),
            spans: Vec::new(),
            suppress_embeds: false,
            keep_attachments: None,
        }),
        Response::Ok
    );
    let edited_call = world.fake.calls("PUT", &format!("{CHAT_ANA}/messages/{raw_id}")).pop().unwrap();
    assert!(edited_call.json()["properties"]["scheduledTime"].as_str().is_some_and(|s| s.ends_with('Z')));

    // 3. Cancel (delete) the scheduled message sends DELETE for the raw id and removes it.
    assert_eq!(
        world.ask(Request::Delete {
            conversation: chat.clone(),
            message_id: scheduled.id.clone(),
            scope: protocol::DeleteScope::Everyone,
        }),
        Response::Ok
    );
    assert!(!world.fake.calls("DELETE", &format!("{CHAT_ANA}/messages/{raw_id}")).is_empty());
    assert!(world.message(&chat, &scheduled.id).is_none());

    // 4. Scheduling in a channel is refused cleanly without posting to Teams.
    let general = key(GENERAL);
    let posts_before = world.fake.calls("POST", &format!("{GENERAL}/messages")).len();
    match world.ask(Request::Send {
        conversation: general.clone(),
        client_id: "1760000970000002".to_owned(),
        text: "Channel schedule attempt".to_owned(),
        reply_to: None,
        with: protocol::Outgoing { schedule: Some(future_ts), ..Default::default() },
    }) {
        Response::Sent { .. } => {}
        other => panic!("unexpected: {other:?}"),
    }
    let failed = world.until("channel scheduled send fails", || {
        world.messages(&general).into_iter().find(|m| {
            m.client_id.as_deref() == Some("1760000970000002") && matches!(m.state, SendState::Failed { .. })
        })
    });
    assert!(matches!(failed.state, SendState::Failed { ref reason } if reason.contains("channels")));
    assert_eq!(world.fake.calls("POST", &format!("{GENERAL}/messages")).len(), posts_before);
}

#[test]
fn unread_count_from_horizon_and_mark_unread_sync() {
    let world = World::start();
    world.ready();

    let grp1 = key("19:grp1@thread.v2");

    // 1. Set consumption horizon at msg 1 (1759500000100), then open grp1 (8 messages: 100..=800).
    //    Backfill counts the 7 messages past the horizon instead of collapsing to 1.
    world.fake.push(
        "ConversationUpdate",
        json!({
            "id": "19:grp1@thread.v2",
            "properties": {"consumptionhorizon": "1759500000100;1759500000150;1759500000100"},
            "lastMessage": {"id": "1759500000800"}
        }),
        false,
    );
    world.until("grp1 horizon recorded", || {
        world.conversation(&grp1).filter(|row| row.last_read.as_deref() == Some("1759500000100"))
    });
    world.open(&grp1, 8);
    let counted = world.until("grp1 unread count refined to 7", || {
        world.conversation(&grp1).filter(|row| row.unread == 7)
    });
    assert_eq!(counted.unread, 7);

    // 2. Mark read at msg 8, then MarkUnread from msg 5 (1759500000500) -> writes prior msg (1759500000400) to Teams.
    assert_eq!(world.ask(Request::MarkRead { conversation: grp1.clone(), message_id: "1759500000800".into() }), Response::Ok);
    assert_eq!(world.conversation(&grp1).unwrap().unread, 0);
    world.until("MarkRead PUT consumptionhorizon", || {
        world.fake.calls("PUT", "19:grp1@thread.v2/properties").into_iter().find(|c| {
            c.query == "name=consumptionhorizon"
                && c.json()["consumptionhorizon"].as_str().unwrap_or("").starts_with("1759500000800;")
        })
    });
    assert_eq!(world.ask(Request::MarkUnread { conversation: grp1.clone(), message_id: "1759500000500".into() }), Response::Ok);
    let unread_call = world.until("MarkUnread PUT consumptionhorizon", || {
        world.fake.calls("PUT", "19:grp1@thread.v2/properties").into_iter().find(|c| {
            c.query == "name=consumptionhorizon"
                && c.json()["consumptionhorizon"].as_str().unwrap_or("").starts_with("1759500000400;")
        })
    });
    assert!(unread_call.json()["consumptionhorizon"].as_str().unwrap_or("").starts_with("1759500000400;"));

    // 3. Another device moving consumptionhorizon backwards via ConversationUpdate rewinds last_read and unread count
    //    (with a clientTimestamp newer than our local MarkRead write).
    assert_eq!(world.ask(Request::MarkRead { conversation: grp1.clone(), message_id: "1759500000800".into() }), Response::Ok);
    assert_eq!(world.conversation(&grp1).unwrap().unread, 0);
    let newer_ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
        + 60_000;
    world.fake.push(
        "ConversationUpdate",
        json!({
            "id": "19:grp1@thread.v2",
            "properties": {"consumptionhorizon": format!("1759500000300;{newer_ts};1759500000300")},
            "lastMessage": {"id": "1759500000800"}
        }),
        false,
    );
    let rewound = world.until("grp1 rewound to 5 unread", || {
        world.conversation(&grp1).filter(|row| row.last_read.as_deref() == Some("1759500000300") && row.unread == 5)
    });
    assert_eq!(rewound.unread, 5);
}

#[test]
fn adaptive_connector_and_hero_cards_render_and_malformed_falls_back() {
    let world = World::start();
    world.ready();
    let general = key(GENERAL);
    world.open(&general, 6);
    let fixtures = world.fake.fixture("cards").expect("cards fixture");

    for name in ["connector_alert", "adaptive_facts_buttons", "hero_card", "malformed_card"] {
        world.fake.push("NewMessage", fixtures[name].clone(), false);
    }
    world.until("all four card messages to arrive", || {
        let msgs = world.messages(&general);
        ["1760000801001", "1760000801002", "1760000801003", "1760000801004"]
            .iter()
            .all(|id| msgs.iter().any(|m| m.id == *id))
            .then_some(())
    });

    // 1. Office 365 connector alert
    let alert = world.message(&general, "1760000801001").unwrap();
    assert_eq!(alert.kind, MessageKind::Normal);
    let alert_card = alert.card.as_deref().expect("connector card");
    assert_eq!(alert_card.title, "High latency on checkout");
    assert_eq!(alert_card.author, "PagerDuty");
    assert_eq!(alert_card.color, Some(0xD93025));
    assert_eq!(alert_card.fields, vec![("Service".into(), "checkout-api".into()), ("P99".into(), "2450 ms".into())]);
    assert!(alert_card.image.is_none(), "external connector image must not be fetched");
    assert!(alert_card.actions.iter().any(|a| a.label == "View Incident" && a.url == "https://pagerduty.example/incidents/904"));
    assert!(alert_card.actions.iter().any(|a| a.label == "Acknowledge · Open in Teams"));
    assert!(alert_card.actions.iter().any(|a| a.label == "Latency chart" && a.url == "https://cdn.pagerduty.example/chart.png"));

    // 2. Adaptive card with facts, table, hosted + external image, OpenUrl + Submit
    let adaptive = world.message(&general, "1760000801002").unwrap();
    assert_eq!(adaptive.kind, MessageKind::Normal);
    let ac = adaptive.card.as_deref().expect("adaptive card");
    assert_eq!(ac.title, "Release v2.4.0 approval needed");
    assert_eq!(ac.fields, vec![("Environment".into(), "Production".into()), ("Commit".into(), "a7fa2e22".into())]);
    assert!(ac.text.contains("Check | Result") && ac.text.contains("Tests | Pass"), "{}", ac.text);
    assert!(ac.image.is_some(), "Teams-hosted image should be registered");
    assert!(ac.actions.iter().any(|a| a.label == "External banner" && a.url == "https://external.example/banner.png"));
    assert!(ac.actions.iter().any(|a| a.label == "Diff" && a.url == "https://github.com/org/repo/compare/v2.3...v2.4"));
    assert!(ac.actions.iter().any(|a| a.label == "Approve · Open in Teams"));

    // 3. Hero card
    let hero = world.message(&general, "1760000801003").unwrap();
    assert_eq!(hero.kind, MessageKind::Normal);
    let hc = hero.card.as_deref().expect("hero card");
    assert_eq!(hc.title, "PR #42: Fix timeouts");
    assert_eq!(hc.author, "tinyclient / main");
    assert_eq!(hc.text, "All checks green.");
    assert!(hc.image.is_none(), "external hero image must not be fetched");
    assert!(hc.actions.iter().any(|a| a.label == "View PR" && a.url == "https://github.com/org/repo/pull/42"));
    assert!(hc.actions.iter().any(|a| a.label == "Merge · Open in Teams"));

    // 4. Malformed card falls back cleanly to Unsupported (never a blank row)
    let broken = world.message(&general, "1760000801004").unwrap();
    assert!(broken.card.is_none());
    assert_eq!(broken.text, "Card");
    assert!(matches!(broken.kind, MessageKind::Unsupported { ref link } if link.contains("1760000801004")));
}

#[test]
fn channel_post_subject_announcements_moderation_and_threads_layout() {
    let world = World::start();
    world.ready();
    let general = key(GENERAL);
    world.open(&general, 6);

    // 1. Account advertises channel_subject capability.
    assert!(world.account(HOME).can.channel_subject);

    // 2. Sending a channel post with a subject emits properties.subject and bolds the first line.
    let client_id = "1760000999000617";
    let req = Request::Send {
        conversation: general.clone(),
        client_id: client_id.to_owned(),
        text: "Deployment window is Friday 10:00 UTC.".to_owned(),
        reply_to: None,
        with: protocol::Outgoing {
            subject: Some("Maintenance window".to_owned()),
            ..protocol::Outgoing::default()
        },
    };
    assert!(matches!(world.ask(req), Response::Sent { .. }));
    let sent = world.until("channel post with subject accepted", || {
        world.messages(&general).into_iter().find(|m| m.client_id.as_deref() == Some(client_id) && m.state == SendState::Sent)
    });
    assert_eq!(sent.text, "Maintenance window\nDeployment window is Friday 10:00 UTC.");
    assert!(ranges(&sent).contains(&("Maintenance window", &Style::Bold)));
    let posted = world.fake.calls("POST", &format!("/chat/v1/users/ME/conversations/{GENERAL}/messages")).pop().unwrap();
    assert_eq!(posted.json()["properties"]["subject"].as_str(), Some("Maintenance window"));

    // 3. Moderated channel 403 refusal surfaces a clear moderation message.
    let mod_id = "1760000999000618";
    world.send(&general, mod_id, "moderated post");
    let refused = world.until("moderated post refusal", || {
        world.message(&general, mod_id).filter(|m| m.state != SendState::Pending)
    });
    assert_eq!(
        refused.state,
        SendState::Failed { reason: "Only channel moderators can start new posts here.".to_owned() }
    );

    // 4. Announcement post extracts headline + subhead, treats banner as decoration, marks row.
    let mut ann = message(GENERAL, Some("1760000810001"), 1_760_000_810_001, ANA, "Ana Ruiz", "<p>All hands at 14:00.</p>");
    ann["properties"] = json!({
        "cardType": "announcement",
        "title": "Q4 Town Hall",
        "subject": "Engineering & Product",
        "bannerColor": "#5B5FC7",
        "bannerImage": "https://external.example/banner.jpg"
    });
    world.fake.push("NewMessage", ann, false);
    let stored_ann = world.until("announcement to arrive", || world.message(&general, "1760000810001"));
    assert!(stored_ann.announcement);
    assert_eq!(stored_ann.kind, MessageKind::Normal);
    assert_eq!(stored_ann.text, "Q4 Town Hall\nEngineering & Product\nAll hands at 14:00.");
    assert!(ranges(&stored_ann).contains(&("Q4 Town Hall", &Style::Bold)));
    assert!(ranges(&stored_ann).contains(&("Engineering & Product", &Style::Italic)));
    assert!(stored_ann.attachments.is_empty(), "announcement banner is decoration only");

    // 5. Threads-layout channel reply using rootMessageId (without ;messageid= in conversationLink)
    // still maps to the post's reply chain.
    let mut threaded_reply = message(GENERAL, None, 1_760_000_810_050, BEN, "Ben Okafor", "<p>Count me in!</p>");
    threaded_reply["rootMessageId"] = json!("1760000810001");
    world.fake.push("NewMessage", threaded_reply, false);
    let ann_with_reply = world.until("announcement thread summary", || {
        world.message(&general, "1760000810001").filter(|m| m.thread.as_ref().is_some_and(|t| t.replies == 1))
    });
    assert_eq!(ann_with_reply.thread.unwrap().replies, 1);
    let ann_chain = key(&format!("{GENERAL};messageid=1760000810001"));
    assert_eq!(world.messages(&ann_chain).last().map(|m| m.text.as_str()), Some("Count me in!"));
}

#[test]
fn forwarded_messages_are_read_with_origin_metadata_and_forwarded_to_multiple_chats() {
    let world = World::start();
    world.ready();
    let general = key(GENERAL);
    let ana = key(CHAT_ANA);
    let grp1 = key("19:grp1@thread.v2");
    world.open(&general, 6);
    world.open(&ana, 3);

    // 1. Account advertises native forward capability.
    assert!(world.account(HOME).can.forward);

    // 2. Receiving a forwarded Teams message maps original sender, conversation, link, note, and body.
    let orig_link = format!("https://teams.microsoft.com/l/message/19%3Aplatform0general%40thread.tacv2/1760000100100?tenantId={HOME}");
    let mut inbound = message(
        CHAT_ANA,
        None,
        1_760_000_820_001,
        ANA,
        "Ana Ruiz",
        &format!(
            "<p>FYI see below</p>\
             <blockquote itemscope=\"\" itemtype=\"http://schema.skype.com/Forward\" itemid=\"1760000100100\">\
             <strong itemprop=\"mri\" itemid=\"{BEN}\">Ben Okafor</strong>\
             <span itemprop=\"time\" itemid=\"1760000100100\"></span>\
             <span itemprop=\"conversation\">General</span>\
             <a itemprop=\"sourceLink\" href=\"{orig_link}\"></a>\
             <p itemprop=\"preview\">Deploy is scheduled for 16:00.</p></blockquote>"
        ),
    );
    inbound["properties"] = json!({
        "forwardedMessage": json!({
            "originalMessageId": "1760000100100",
            "originalConversationId": GENERAL,
            "originalConversationTitle": "General",
            "originalSenderDisplayName": "Ben Okafor",
            "originalArrivalTime": 1_760_000_100_100u64,
            "deepLink": orig_link,
        }).to_string()
    });
    world.fake.push("NewMessage", inbound, false);
    let received = world.until("forwarded message to arrive", || world.message(&ana, "1760000820001"));
    assert_eq!(received.text, "FYI see below\nDeploy is scheduled for 16:00.");
    let fwd = received.forwarded.as_deref().expect("Message::forwarded populated");
    assert_eq!(fwd.from_title, "Ben Okafor");
    assert_eq!(fwd.from_space, "General");
    assert_eq!(fwd.link, orig_link);

    // 3. Forwarding a message with a shared file to two chats sends forward markup, optional note,
    // and preserves file references without re-uploading to OneDrive.
    let uploads_before = world.fake.calls("POST", ":/createUploadSession").len();
    let req = Request::Forward {
        from: general.clone(),
        message_ids: vec!["1760000250250".to_owned()],
        to: vec![ana.clone(), grp1.clone()],
        note: "Sharing Q4 numbers".to_owned(),
    };
    let Response::Forwarded { results } = world.ask(req) else {
        panic!("expected Response::Forwarded");
    };
    assert_eq!(results.len(), 2);
    assert!(results.iter().all(|r| r.ok), "{results:?}");
    assert_eq!(world.fake.calls("POST", ":/createUploadSession").len(), uploads_before, "forwarded files must not be re-uploaded");

    for target_id in [CHAT_ANA, "19:grp1@thread.v2"] {
        let sent = world
            .fake
            .calls("POST", &format!("/chat/v1/users/ME/conversations/{target_id}/messages"))
            .pop()
            .expect("forwarded post reached target");
        let body = sent.json();
        let html = body["content"].as_str().unwrap_or("");
        assert!(html.contains("Sharing Q4 numbers"), "{html}");
        assert!(html.contains("http://schema.skype.com/Forward"), "{html}");
        assert!(html.contains("Ana Ruiz"), "{html}");
        assert!(html.contains("Numbers are in"), "{html}");
        assert!(body["properties"]["forwardedMessage"].as_str().is_some(), "forwardedMessage property present");
        let files: Vec<Value> = serde_json::from_str(body["properties"]["files"].as_str().expect("preserved files property")).unwrap();
        assert_eq!(files[0]["fileName"].as_str(), Some("Q4 plan.xlsx"));
    }
}

#[test]
fn important_and_urgent_messages_are_parsed_and_sent_with_properties_importance() {
    let world = World::start();
    world.ready();
    let ana = key(CHAT_ANA);
    world.open(&ana, 3);

    // 1. Account advertises importance capability.
    assert!(world.account(HOME).can.importance);

    // 2. Receive Normal, Important (`high`), and Urgent (`urgent`) fixtures.
    let fixtures = world.fake.fixture("importance").expect("importance fixture");
    for kind in ["normal", "important", "urgent"] {
        world.fake.push("NewMessage", fixtures[kind].clone(), false);
    }
    world.until("all three importance fixtures", || {
        let msgs = world.messages(&ana);
        ["1760000830001", "1760000830002", "1760000830003"]
            .iter()
            .all(|id| msgs.iter().any(|m| m.id == *id))
            .then_some(())
    });
    assert_eq!(world.message(&ana, "1760000830001").unwrap().importance, protocol::Importance::Normal);
    assert_eq!(world.message(&ana, "1760000830002").unwrap().importance, protocol::Importance::Important);
    assert_eq!(world.message(&ana, "1760000830003").unwrap().importance, protocol::Importance::Urgent);

    // 3. Send Important and Urgent messages and verify properties.importance on the wire.
    let send_with_imp = |client_id: &str, text: &str, importance: protocol::Importance| {
        let req = Request::Send {
            conversation: ana.clone(),
            client_id: client_id.to_owned(),
            text: text.to_owned(),
            reply_to: None,
            with: protocol::Outgoing { importance, ..protocol::Outgoing::default() },
        };
        assert!(matches!(world.ask(req), Response::Sent { .. }));
        world.until("sent message accepted", || {
            world
                .messages(&ana)
                .into_iter()
                .find(|m| m.client_id.as_deref() == Some(client_id) && m.state == SendState::Sent)
        })
    };

    let imp_msg = send_with_imp("1760000999000627", "Review before EOD", protocol::Importance::Important);
    assert_eq!(imp_msg.importance, protocol::Importance::Important);
    let imp_call = world
        .fake
        .calls("POST", &format!("/chat/v1/users/ME/conversations/{CHAT_ANA}/messages"))
        .into_iter()
        .find(|c| c.json()["clientmessageid"] == "1760000999000627")
        .expect("important POST");
    assert_eq!(imp_call.json()["properties"]["importance"].as_str(), Some("high"));

    let urg_msg = send_with_imp("1760000999000628", "Site down!", protocol::Importance::Urgent);
    assert_eq!(urg_msg.importance, protocol::Importance::Urgent);
    let urg_call = world
        .fake
        .calls("POST", &format!("/chat/v1/users/ME/conversations/{CHAT_ANA}/messages"))
        .into_iter()
        .find(|c| c.json()["clientmessageid"] == "1760000999000628")
        .expect("urgent POST");
    assert_eq!(urg_call.json()["properties"]["importance"].as_str(), Some("urgent"));
}

#[test]
fn signing_out_removes_push_registration_for_signed_out_tenant() {
    let world = World::start();
    world.ready();

    // Wait until trouter registered the endpoint id.
    let reg_id = world.until("initial push registration", || {
        world
            .fake
            .calls("POST", "/registrar/prod/V2/registrations")
            .into_iter()
            .find_map(|c| c.json()["registrationId"].as_str().map(str::to_owned))
    });
    assert!(!reg_id.is_empty());

    // Sign out of the home tenant; only that tenant's push registration should be deleted.
    // The answer is status, as every other network's sign-out is: the home account is gone and
    // the guest tenant stays Expired with the refusal it already had at connect. No token is
    // minted on the way to the registrar DELETE.
    let minted = world.fake.calls("POST", "/oauth2/v2.0/token").len();
    let answer = world.ask(Request::SignOut {
        account: protocol::AccountKey {
            network: Network::Teams,
            account: HOME.to_owned(),
        },
        erase: false,
    });
    let Response::Status { accounts, .. } = answer else {
        panic!("sign-out returns status: {answer:?}");
    };
    assert!(accounts.iter().all(|status| status.key.account != HOME), "home tenant is signed out: {accounts:?}");
    assert!(
        accounts.iter().any(|status| status.key.account == GUEST && status.link == Link::Expired),
        "the other tenant is left as it was: {accounts:?}"
    );
    assert_eq!(world.fake.calls("POST", "/oauth2/v2.0/token").len(), minted, "sign-out must not refresh a token");

    let delete_path = format!("/registrar/prod/V2/registrations/{reg_id}");
    let deleted = world.until("registrar DELETE on sign-out", || {
        world.fake.calls("DELETE", &delete_path).into_iter().next()
    });
    assert!(
        deleted.headers.get("authorization").is_some_and(|v| v.starts_with("Bearer at.spaces.")),
        "DELETE carries spaces bearer: {:?}",
        deleted.headers
    );
    assert!(
        deleted.headers.contains_key("x-skypetoken"),
        "DELETE carries X-Skypetoken: {:?}",
        deleted.headers
    );
}

#[test]
fn sending_files_in_channels_uses_sharepoint_folder_and_refused_external_invite_fails_clearly() {
    let world = World::start();
    world.ready();
    let general = key(GENERAL);
    world.open(&general, 2);

    // Account advertises file upload capabilities.
    assert!(world.account(HOME).can.max_file_bytes > 0);
    assert!(world.account(HOME).can.max_files > 0);

    let staged = std::path::absolute(format!("/tmp/tinyclient-teams-chfile-{}", std::process::id())).unwrap();
    std::fs::create_dir_all(&staged).unwrap();
    let report = staged.join("report.txt");
    std::fs::write(&report, b"quarterly report").unwrap();

    // 1. Channel upload goes to the channel's SharePoint filesFolder (no /invite, no /createLink).
    let with = protocol::Outgoing {
        files: vec![protocol::OutgoingFile {
            alt: String::new(),
            path: report.to_string_lossy().into_owned(),
            name: String::new(),
            spoiler: false,
            as_file: false,
            original: false,
            view_once: false,
            media: None,
        }],
        ..Default::default()
    };
    let sent = world.ask(Request::Send {
        conversation: general.clone(),
        client_id: "88002".into(),
        text: "Channel report".into(),
        reply_to: None,
        with,
    });
    assert!(matches!(sent, Response::Sent { .. }), "{sent:?}");
    world.until("channel file message sent", || {
        world
            .messages(&general)
            .into_iter()
            .find(|m| m.client_id.as_deref() == Some("88002") && m.state == SendState::Sent)
    });
    assert!(!world.fake.calls("GET", "/filesFolder").is_empty(), "queried channel filesFolder");
    assert!(
        !world.fake.calls("POST", "/v1.0/drives/DRIVE_TEAM1/items/FOLDER_CH1:/report.txt:/createUploadSession").is_empty(),
        "uploaded to channel SharePoint drive"
    );
    assert!(world.fake.calls("POST", "/invite").is_empty(), "channels do not call /invite");
    assert!(world.fake.calls("POST", "/createLink").is_empty(), "must never call /createLink");
    let ch_post = world
        .fake
        .calls("POST", &format!("/chat/v1/users/ME/conversations/{GENERAL}/messages"))
        .into_iter()
        .find(|c| c.json()["clientmessageid"] == "88002")
        .expect("channel message POST");
    let files_prop: Vec<Value> = serde_json::from_str(ch_post.json()["properties"]["files"].as_str().unwrap()).unwrap();
    assert_eq!(files_prop[0]["permissionScope"].as_str(), Some("channel"));
    assert_eq!(files_prop[0]["fileChicletState"]["serviceName"].as_str(), Some("sharepoint"));

    // 2. Chat with a guest whose /invite returns 403 surfaces a clear policy refusal and does not post.
    let Response::Conversation { conversation: dee_row } = world.ask(Request::StartDirect { person: key(DEE) }) else {
        panic!("expected Response::Conversation for Dee");
    };
    let dee_chat = dee_row.key;
    let with_guest = protocol::Outgoing {
        files: vec![protocol::OutgoingFile {
            alt: String::new(),
            path: report.to_string_lossy().into_owned(),
            name: String::new(),
            spoiler: false,
            as_file: false,
            original: false,
            view_once: false,
            media: None,
        }],
        ..Default::default()
    };
    let guest_sent = world.ask(Request::Send {
        conversation: dee_chat.clone(),
        client_id: "88003".into(),
        text: "For Dee".into(),
        reply_to: None,
        with: with_guest,
    });
    assert!(matches!(guest_sent, Response::Sent { .. }), "{guest_sent:?}");
    let failed = world.until("guest file send failed", || {
        world
            .messages(&dee_chat)
            .into_iter()
            .find(|m| m.client_id.as_deref() == Some("88003") && matches!(m.state, SendState::Failed { .. }))
    });
    let SendState::Failed { reason: err_msg } = failed.state else {
        panic!("expected SendState::Failed");
    };
    assert!(
        err_msg.contains("external") || err_msg.contains("guest"),
        "expected clear guest/external policy error, got: {err_msg:?}"
    );
    assert!(
        world
            .fake
            .calls("POST", &format!("/chat/v1/users/ME/conversations/{CHAT_DEE}/messages"))
            .into_iter()
            .all(|c| c.json()["clientmessageid"] != "88003"),
        "failed invite must not post message"
    );
    let _ = std::fs::remove_dir_all(&staged);
}

#[test]
fn out_of_office_profile_fetches_presence_and_mailbox_settings_round_trip() {
    let world = World::start();
    world.ready();
    assert!(world.account(HOME).can.out_of_office);

    // 1. Opening Dee's profile directly (with NO prior Request::Watch) fetches presence so OOO appears.
    let Response::Profile { profile } = world.ask(Request::Profile { person: key(DEE), space: None }) else {
        panic!("expected Response::Profile for Dee");
    };
    assert_eq!(profile.away, "Back Monday, ask Ben");
    assert_eq!(profile.away_until, Some(1_792_396_800));

    // 2. Reading our own automatic replies queries Graph mailboxSettings.
    let account = protocol::AccountKey {
        network: Network::Teams,
        account: HOME.to_owned(),
    };
    let Response::OutOfOffice { ooo } = world.ask(Request::GetOutOfOffice { account: account.clone() }) else {
        panic!("expected Response::OutOfOffice");
    };
    assert!(!ooo.enabled);

    // 3. Updating automatic replies sends PATCH /v1.0/me/mailboxSettings and updates own profile OOO.
    let wanted = protocol::OutOfOffice {
        enabled: true,
        message: "Out at summit, back Thursday".to_owned(),
        start: Some(1_792_396_800),
        end: Some(1_792_656_000),
        send_external: true,
        external_message: "External: back Thursday".to_owned(),
    };
    let Response::OutOfOffice { ooo: saved } = world.ask(Request::SetOutOfOffice {
        account: account.clone(),
        ooo: wanted.clone(),
    }) else {
        panic!("expected Response::OutOfOffice after set");
    };
    assert_eq!(saved, wanted);
    let patch = world
        .fake
        .calls("PATCH", "/graph/v1.0/me/mailboxSettings")
        .pop()
        .expect("PATCH mailboxSettings reached Graph");
    let sent = patch.json();
    assert_eq!(sent["automaticRepliesSetting"]["status"].as_str(), Some("scheduled"));
    assert_eq!(sent["automaticRepliesSetting"]["internalReplyMessage"].as_str(), Some("Out at summit, back Thursday"));
    assert_eq!(sent["automaticRepliesSetting"]["externalAudience"].as_str(), Some("all"));
    assert_eq!(sent["automaticRepliesSetting"]["externalReplyMessage"].as_str(), Some("External: back Thursday"));

    // Reading back confirms Graph persisted it.
    let Response::OutOfOffice { ooo: reread } = world.ask(Request::GetOutOfOffice { account }) else {
        panic!("expected Response::OutOfOffice on re-read");
    };
    assert_eq!(reread, wanted);
}

#[test]
fn rich_org_card_populates_phones_office_local_time_org_chart_and_refreshes_avatar() {
    let world = World::start();
    world.ready();

    // 1. Ana's profile pulls Graph user details, manager, and direct reports.
    let Response::Profile { profile } = world.ask(Request::Profile { person: key(ANA), space: None }) else {
        panic!("expected Response::Profile for Ana");
    };
    assert_eq!(profile.office, "Lisbon — Floor 4");
    assert_eq!(profile.pronouns, "she/her");
    assert_eq!(profile.time_zone, "GMT Standard Time");
    assert_eq!(profile.utc_offset, Some(0));
    let phones: Vec<(&str, bool)> = profile
        .contacts
        .iter()
        .filter(|c| c.kind == protocol::ContactKind::Phone)
        .map(|c| (c.value.as_str(), c.masked))
        .collect();
    assert_eq!(phones, [("+351 21 555 0100", true), ("+351 91 555 0199", true)]);
    let manager = profile.manager.as_ref().expect("manager populated");
    assert_eq!(manager.key, key(BEN));
    assert_eq!(manager.name, "Ben Okafor");
    assert_eq!(profile.reports.len(), 1);
    assert_eq!(profile.reports[0].key, key("8:orgid:00000000-0000-4000-8000-0000000000c3"));
    assert_eq!(profile.reports[0].name, "Cy Tran");

    // 2. Guest whose Graph user endpoint returns 403 still returns short-profile fields cleanly.
    let Response::Profile { profile: dee } = world.ask(Request::Profile { person: key(DEE), space: None }) else {
        panic!("expected Response::Profile for guest Dee");
    };
    assert_eq!(dee.title, "Product Manager");
    assert_eq!(dee.office, "Lisbon");
    assert!(dee.manager.is_none());
}

#[test]
fn polls_praise_and_approvals_cards_render_vote_create_and_act() {
    let world = World::start();
    world.ready();
    let ana = key(CHAT_ANA);
    world.open(&ana, 3);

    // 1. Account advertises poll capability.
    let poll_can = world.account(HOME).can.polls.expect("Teams advertises polls");
    assert!(poll_can.max_options >= 10 && poll_can.multiple && poll_can.anonymous);

    // 2. Push incoming Poll, Praise, and Approval Adaptive Cards.
    let mut poll_msg = message(CHAT_ANA, None, 1_760_000_860_001, ANA, "Ana Ruiz", "");
    poll_msg["messagetype"] = "RichText/Html".into();
    poll_msg["properties"] = json!({
        "cards": json!([{
            "contentType": "application/vnd.microsoft.card.adaptive",
            "appId": "ef56c0de-36fc-4ef8-b417-3d82ba9d073c",
            "content": json!({
                "type": "AdaptiveCard",
                "version": "1.5",
                "body": [
                    {"type": "TextBlock", "text": "Lunch today?", "weight": "bolder", "size": "medium"},
                    {
                        "type": "Input.ChoiceSet",
                        "id": "pollChoice",
                        "isMultiSelect": false,
                        "choices": [
                            {"title": "Ramen", "value": "opt_ramen"},
                            {"title": "Tacos", "value": "opt_tacos"}
                        ]
                    }
                ],
                "actions": [{"type": "Action.Submit", "title": "Submit vote", "data": {"pollId": "p-99", "action": "vote"}}]
            }).to_string()
        }]).to_string()
    });

    let mut praise_msg = message(CHAT_ANA, None, 1_760_000_860_002, ANA, "Ana Ruiz", "");
    praise_msg["messagetype"] = "RichText/Html".into();
    praise_msg["properties"] = json!({
        "cards": json!([{
            "contentType": "application/vnd.microsoft.card.adaptive",
            "appId": "a6b63365-31a4-4f43-92ec-710b71557af9",
            "content": json!({
                "type": "AdaptiveCard",
                "version": "1.5",
                "body": [
                    {"type": "TextBlock", "text": "Ana sent praise to Ben Okafor"},
                    {"type": "TextBlock", "text": "Awesome", "weight": "bolder", "size": "large"},
                    {"type": "TextBlock", "text": "Great launch!"}
                ]
            }).to_string()
        }]).to_string()
    });

    let mut approval_msg = message(CHAT_ANA, None, 1_760_000_860_003, ANA, "Ana Ruiz", "");
    approval_msg["messagetype"] = "RichText/Html".into();
    approval_msg["properties"] = json!({
        "cards": json!([{
            "contentType": "application/vnd.microsoft.card.adaptive",
            "appId": "7c316234-ded0-4f95-8a83-8453d0876592",
            "content": json!({
                "type": "AdaptiveCard",
                "version": "1.5",
                "body": [
                    {"type": "TextBlock", "text": "Deploy hotfix #12", "weight": "bolder", "size": "medium"},
                    {"type": "FactSet", "facts": [
                        {"title": "Requester", "value": "Ana Ruiz"},
                        {"title": "Status", "value": "Requested"}
                    ]}
                ],
                "actions": [
                    {"type": "Action.Submit", "id": "approve", "title": "Approve", "data": {"approvalId": "a-12", "decision": "Approve"}},
                    {"type": "Action.Submit", "id": "reject", "title": "Reject", "data": {"approvalId": "a-12", "decision": "Reject"}}
                ]
            }).to_string()
        }]).to_string()
    });

    for m in [poll_msg, praise_msg, approval_msg] {
        world.fake.push("NewMessage", m, false);
    }
    world.until("poll, praise, and approval messages stored", || {
        let msgs = world.messages(&ana);
        ["1760000860001", "1760000860002", "1760000860003"]
            .iter()
            .all(|id| msgs.iter().any(|m| m.id == *id))
            .then_some(())
    });

    let p = world.message(&ana, "1760000860001").unwrap();
    let poll = p.poll.as_ref().expect("native poll on message");
    assert_eq!(poll.question, "Lunch today?");
    assert_eq!(poll.choices.len(), 2);

    let pr = world.message(&ana, "1760000860002").unwrap();
    let pr_card = pr.card.as_ref().expect("praise card");
    assert_eq!(pr_card.author, "Praise");
    assert_eq!(pr_card.title, "Awesome");
    assert_eq!(pr_card.fields, vec![("To".into(), "Ben Okafor".into())]);

    let ap = world.message(&ana, "1760000860003").unwrap();
    let ap_card = ap.card.as_ref().expect("approval card");
    assert_eq!(ap_card.author, "Approval");
    assert_eq!(ap_card.title, "Deploy hotfix #12");
    assert_eq!(ap.controls.len(), 2);
    assert_eq!(ap.controls[0].label, "Approve");
    assert_eq!(ap.controls[1].label, "Reject");

    // 3. Vote on the poll via Request::Poll -> hits /invoke and updates local mine.
    let vote_res = world.ask(Request::Poll {
        conversation: ana.clone(),
        message_id: "1760000860001".to_owned(),
        votes: Some(vec![1]),
    });
    assert!(matches!(vote_res, Response::Ok), "{vote_res:?}");
    let vote_call = world
        .fake
        .calls("POST", "/messages/1760000860001/invoke")
        .pop()
        .expect("poll vote invoke reached Teams");
    assert_eq!(vote_call.json()["value"]["action"]["data"]["pollChoice"].as_str(), Some("opt_tacos"));
    let updated_poll = world.message(&ana, "1760000860001").unwrap().poll.unwrap();
    assert_eq!(updated_poll.mine, vec![1]);
    assert_eq!(updated_poll.choices[1].count, 1);

    // 4. Approve via Request::MessageAction -> hits /invoke with approval data.
    let act_res = world.ask(Request::MessageAction {
        conversation: ana.clone(),
        message_id: "1760000860003".to_owned(),
        block_id: ap.controls[0].block_id.clone(),
        action_id: ap.controls[0].action_id.clone(),
        element_type: ap.controls[0].element_type.clone(),
        value: ap.controls[0].value.clone(),
        values: Vec::new(),
    });
    assert!(matches!(act_res, Response::Ok), "{act_res:?}");
    let apr_call = world
        .fake
        .calls("POST", "/messages/1760000860003/invoke")
        .pop()
        .expect("approval invoke reached Teams");
    assert_eq!(apr_call.json()["value"]["action"]["data"]["decision"].as_str(), Some("Approve"));

    // 5. Create a new poll via Request::Send with Outgoing::poll.
    let created = world.ask(Request::Send {
        conversation: ana.clone(),
        client_id: "1760000999000650".to_owned(),
        text: String::new(),
        reply_to: None,
        with: protocol::Outgoing {
            poll: Some(protocol::PollDraft {
                question: "Release day?".to_owned(),
                options: vec!["Tuesday".to_owned(), "Wednesday".to_owned()],
                multiple: false,
                duration_secs: None,
                anonymous: true,
            }),
            ..protocol::Outgoing::default()
        },
    });
    assert!(matches!(created, Response::Sent { .. }), "{created:?}");
    let sent_poll = world.until("created poll stored", || {
        world
            .messages(&ana)
            .into_iter()
            .find(|m| m.client_id.as_deref() == Some("1760000999000650") && m.state == SendState::Sent)
    });
    let sp = sent_poll.poll.as_ref().expect("created message carries native poll");
    assert_eq!(sp.question, "Release day?");
    assert_eq!(sp.choices.len(), 2);
    assert!(sp.anonymous);
}

#[test]
fn active_presence_heartbeat_privacy_toggle_timed_status_and_reset() {
    let world = World::start();
    world.ready();

    let account = protocol::AccountKey {
        network: Network::Teams,
        account: HOME.to_owned(),
    };

    // 1. Focused + active Watch triggers trouter `user.activity` = "active".
    let _ = world.ask(Request::Watch(Watching {
        focused: true,
        active: true,
        ..Watching::default()
    }));
    world.until("user.activity active frame", || {
        world
            .fake
            .heard
            .lock()
            .unwrap()
            .iter()
            .any(|f| f.contains("\"user.activity\"") && f.contains("\"active\""))
            .then_some(())
    });

    // 2. Unfocused / idle transitions to `user.activity` = "inactive".
    let _ = world.ask(Request::Watch(Watching {
        focused: false,
        active: false,
        ..Watching::default()
    }));
    world.until("user.activity inactive frame", || {
        world
            .fake
            .heard
            .lock()
            .unwrap()
            .iter()
            .any(|f| f.contains("\"user.activity\"") && f.contains("\"inactive\""))
            .then_some(())
    });

    // 3. Turning off Privacy `presence_activity` suppresses future "active" heartbeats.
    let scope = protocol::settings::account_scope(&account);
    assert_eq!(
        world.ask(Request::Set {
            scope,
            key: protocol::settings::PRESENCE_ACTIVITY.to_owned(),
            value: Some("off".to_owned()),
        }),
        Response::Ok
    );
    let active_before = world
        .fake
        .heard
        .lock()
        .unwrap()
        .iter()
        .filter(|f| f.contains("\"user.activity\"") && f.contains("\"active\""))
        .count();
    let _ = world.ask(Request::Watch(Watching {
        focused: true,
        active: true,
        ..Watching::default()
    }));
    sleep(Duration::from_millis(2500));
    let active_after = world
        .fake
        .heard
        .lock()
        .unwrap()
        .iter()
        .filter(|f| f.contains("\"user.activity\"") && f.contains("\"active\""))
        .count();
    assert_eq!(active_after, active_before, "privacy opt-out must suppress active heartbeats");

    // 4. Timed forced availability sends `expiry` to forceavailability.
    assert_eq!(
        world.ask(Request::SetPresence {
            account: account.clone(),
            presence: Presence::Busy,
            status: Some("Deep work".to_owned()),
            status_emoji: None,
            clear_at: Some(1_800_000_000),
        }),
        Response::Ok
    );
    let put = world
        .fake
        .calls("PUT", "/presence/v1/me/forceavailability/")
        .pop()
        .expect("timed forceavailability PUT");
    assert_eq!(put.json()["availability"].as_str(), Some("Busy"));
    assert_eq!(put.json()["expiry"].as_str(), Some("2027-01-15T08:00:00.000Z"));
    let note = world
        .fake
        .calls("PUT", "/presence/v1/me/publishnote")
        .pop()
        .expect("timed publishnote PUT");
    assert_eq!(note.json()["expiry"].as_str(), Some("2027-01-15T08:00:00.000Z"));

    // 5. Reset status (`Presence::Unknown`, `status: None`) sends DELETE /v1/me/forceavailability/.
    assert_eq!(
        world.ask(Request::SetPresence {
            account,
            presence: Presence::Unknown,
            status: None,
            status_emoji: None,
            clear_at: None,
        }),
        Response::Ok
    );
    assert!(
        !world.fake.calls("DELETE", "/presence/v1/me/forceavailability/").is_empty(),
        "Reset status must DELETE /v1/me/forceavailability/"
    );
}

#[test]
fn team_tags_fetch_mentions_me_outgoing_wire_format_and_group_chat() {
    let world = World::start();
    world.ready();
    let general = key(GENERAL);
    world.open(&general, 2);

    // 1. SpaceTags and SpaceInfo expose the team's tags with member counts and `mine`.
    let Response::SpaceTags { tags, .. } = world.ask(Request::SpaceTags { space: general.clone() }) else {
        panic!("expected Response::SpaceTags");
    };
    assert_eq!(tags.len(), 2);
    let design = tags.iter().find(|t| t.id == "tag-design").expect("Design tag");
    let oncall = tags.iter().find(|t| t.id == "tag-oncall").expect("On-Call tag");
    assert!(!design.mine && design.member_count == 1);
    assert!(oncall.mine && oncall.member_count == 2);
    assert_eq!(oncall.members.len(), 2);

    let Response::SpaceInfo { info } = world.ask(Request::SpaceInfo { space: general.clone() }) else {
        panic!("expected Response::SpaceInfo");
    };
    assert_eq!(info.tags.len(), 2);

    // 2. Incoming message mentioning our tag sets `mentions_me = true`; another tag keeps it false.
    let mut ping_mine = message(GENERAL, Some("1760000880001"), 1_760_000_880_001, ANA, "Ana Ruiz", "<p><at id=\"0\">On-Call</at> alert!</p>");
    ping_mine["properties"] = json!({
        "mentions": json!([{"id": 0, "mri": "tag-oncall", "mentionType": "tag", "displayName": "On-Call"}]).to_string()
    });
    let mut ping_other = message(GENERAL, Some("1760000880002"), 1_760_000_880_002, ANA, "Ana Ruiz", "<p><at id=\"0\">Design</at> fyi</p>");
    ping_other["properties"] = json!({
        "mentions": json!([{"id": 0, "mri": "tag-design", "mentionType": "tag", "displayName": "Design"}]).to_string()
    });
    world.fake.push("NewMessage", ping_mine, false);
    world.fake.push("NewMessage", ping_other, false);
    world.until("both tag mention messages stored", || {
        let msgs = world.messages(&general);
        ["1760000880001", "1760000880002"]
            .iter()
            .all(|id| msgs.iter().any(|m| m.id == *id))
            .then_some(())
    });
    let mine_msg = world.message(&general, "1760000880001").unwrap();
    assert!(mine_msg.mentions_me, "tag we belong to must set mentions_me");
    let other_msg = world.message(&general, "1760000880002").unwrap();
    assert!(!other_msg.mentions_me, "tag we do not belong to must not set mentions_me");

    // 3. Outgoing message with `<@&tag-oncall|On-Call>` posts `mentionType: "tag"` on the wire.
    let sent = world.ask(Request::Send {
        conversation: general.clone(),
        client_id: "1760000999000667".to_owned(),
        text: "Paging <@&tag-oncall|On-Call>".to_owned(),
        reply_to: None,
        with: protocol::Outgoing::default(),
    });
    assert!(matches!(sent, Response::Sent { .. }), "{sent:?}");
    world.until("outgoing tag mention accepted", || {
        world
            .messages(&general)
            .into_iter()
            .find(|m| m.client_id.as_deref() == Some("1760000999000667") && m.state == SendState::Sent)
    });
    let post = world
        .fake
        .calls("POST", &format!("/chat/v1/users/ME/conversations/{GENERAL}/messages"))
        .into_iter()
        .find(|c| c.json()["clientmessageid"] == "1760000999000667")
        .expect("tag mention POST");
    let mentions: Vec<Value> = serde_json::from_str(post.json()["properties"]["mentions"].as_str().unwrap()).unwrap();
    assert_eq!(mentions[0]["mentionType"].as_str(), Some("tag"));
    assert_eq!(mentions[0]["mri"].as_str(), Some("tag-oncall"));

    // 4. Starting a group chat from a tag's members creates the chat with the tag's name as topic.
    assert!(world.account(HOME).can.groups > 0);
    let Response::Conversation { conversation: group_chat } = world.ask(Request::StartGroup {
        account: protocol::AccountKey {
            network: Network::Teams,
            account: HOME.to_owned(),
        },
        people: vec![key(ANA), key(BEN)],
        title: Some("On-Call".to_owned()),
    }) else {
        panic!("expected Response::Conversation from StartGroup");
    };
    assert_eq!(group_chat.key.id, "19:tagchat@thread.v2");
    assert_eq!(group_chat.title, "On-Call");
}

#[test]
fn pinned_and_saved_messages_read_write_and_push_update() {
    let world = World::start();
    world.ready();

    let caps = world.account(HOME).can;
    assert!(caps.pins && caps.save_messages);

    let ana = key(CHAT_ANA);
    let general = key(GENERAL);
    world.open(&ana, 3);
    world.open(&general, 6);

    // 1. Conversation info reports pinned count, and Pinned returns pinned messages with metadata.
    let info = match world.ask(Request::ConversationInfo { conversation: ana.clone() }) {
        Response::ConversationInfo { info } => info,
        other => panic!("unexpected: {other:?}"),
    };
    assert_eq!(info.pinned, Some(1));

    let pinned = match world.ask(Request::Pinned { conversation: ana.clone() }) {
        Response::Pinned { messages, .. } => messages,
        other => panic!("unexpected: {other:?}"),
    };
    assert_eq!(pinned.len(), 1);
    assert_eq!(pinned[0].id, "1760000500100");
    assert!(pinned[0].pinned);
    assert_eq!(pinned[0].pinned_by.as_deref(), Some("Ana Ruiz"));
    assert_eq!(pinned[0].pinned_at, Some(1_760_000_500));

    // 2. Pinning a post in a channel writes properties.pinnedMessages and marks it pinned.
    assert_eq!(
        world.ask(Request::Pin {
            conversation: general.clone(),
            message_id: "1760000100100".to_owned(),
            pinned: true,
            notify: false,
            me_only: false,
        }),
        Response::Ok
    );
    let pin_call = world.fake.calls("PUT", &format!("{GENERAL}/properties")).pop().expect("pin PUT");
    assert!(pin_call.query.contains("name=pinnedMessages"));
    assert!(pin_call.json()["pinnedMessages"].as_str().unwrap_or("").contains("1760000100100"));
    assert!(world.message(&general, "1760000100100").unwrap().pinned);

    let gen_pinned = match world.ask(Request::Pinned { conversation: general.clone() }) {
        Response::Pinned { messages, .. } => messages,
        other => panic!("unexpected: {other:?}"),
    };
    assert_eq!(gen_pinned.len(), 1);
    assert_eq!(gen_pinned[0].id, "1760000100100");

    // 3. Unpinning removes it from properties.pinnedMessages and clears pinned flag.
    assert_eq!(
        world.ask(Request::Pin {
            conversation: general.clone(),
            message_id: "1760000100100".to_owned(),
            pinned: false,
            notify: false,
            me_only: false,
        }),
        Response::Ok
    );
    assert!(!world.message(&general, "1760000100100").unwrap().pinned);

    // 4. Live ThreadUpdate push with pinnedMessages updates local store.
    world.fake.push(
        "ThreadUpdate",
        json!({
            "id": GENERAL,
            "properties": {
                "pinnedMessages": json!([{"messageId": "1760000200200", "pinnedBy": BEN, "pinnedTime": 1_760_000_600_000u64}]).to_string()
            }
        }),
        false,
    );
    world.until("live pinned push applied", || {
        world.message(&general, "1760000200200").filter(|m| m.pinned)
    });

    // 5. Saved messages: StarredMessages reads 48:saved, StarMessage saves and unsaves.
    let saved = match world.ask(Request::StarredMessages {
        account: ana.account(),
        conversation: None,
        limit: 50,
    }) {
        Response::Pinned { messages, .. } => messages,
        other => panic!("unexpected: {other:?}"),
    };
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].id, "1760000500100");
    assert!(saved[0].starred);

    assert_eq!(
        world.ask(Request::StarMessage {
            conversation: general.clone(),
            message_id: "1760000100100".to_owned(),
            starred: true,
        }),
        Response::Ok
    );
    assert!(world.message(&general, "1760000100100").unwrap().starred);
    let saved_after = match world.ask(Request::StarredMessages {
        account: ana.account(),
        conversation: None,
        limit: 50,
    }) {
        Response::Pinned { messages, .. } => messages,
        other => panic!("unexpected: {other:?}"),
    };
    assert_eq!(saved_after.len(), 2);

    assert_eq!(
        world.ask(Request::StarMessage {
            conversation: general.clone(),
            message_id: "1760000100100".to_owned(),
            starred: false,
        }),
        Response::Ok
    );
    assert!(!world.message(&general, "1760000100100").unwrap().starred);
}

#[test]
fn activity_feed_pages_filters_marks_read_and_handles_live_push() {
    let world = World::start();
    world.ready();

    let account = key(GENERAL).account();
    assert!(world.account(HOME).can.activity_feed);

    // 1. The first page is the whole stream: mentions, a reaction, a reply, a missed
    // call, and an invite, with a cursor to the next page.
    let (items, cursor) = match world.ask(Request::ActivityFeed {
        account: account.clone(),
        kind: None,
        cursor: None,
        limit: 20,
    }) {
        Response::ActivityFeed { items, cursor } => (items, cursor),
        other => panic!("unexpected: {other:?}"),
    };
    assert_eq!(items.len(), 6);
    assert_eq!(items[0].kind, protocol::ActivityItemKind::Mention);
    assert_eq!(items[0].conversation, key("19:grp1@thread.v2"));
    assert_eq!(items[0].message_id, "1759600000000");
    assert_eq!(items[0].actor, "Ben Okafor");
    assert!(items[0].unread);
    assert_eq!(items[2].kind, protocol::ActivityItemKind::Reaction);
    assert_eq!(items[3].kind, protocol::ActivityItemKind::ThreadReply);
    assert_eq!(items[4].kind, protocol::ActivityItemKind::MissedCall);
    assert_eq!(items[5].kind, protocol::ActivityItemKind::Invite);
    assert_eq!(cursor.as_deref(), Some("actpage2"));

    // 2. Second page via cursor returns missed call and thread reply (pointing at the reply chain).
    let (page2, cursor2) = match world.ask(Request::ActivityFeed {
        account: account.clone(),
        kind: None,
        cursor,
        limit: 20,
    }) {
        Response::ActivityFeed { items, cursor } => (items, cursor),
        other => panic!("unexpected: {other:?}"),
    };
    assert_eq!(page2.len(), 2);
    assert_eq!(page2[0].kind, protocol::ActivityItemKind::MissedCall);
    assert_eq!(page2[0].actor, "Ana Ruiz");
    assert_eq!(page2[1].kind, protocol::ActivityItemKind::ThreadReply);
    assert_eq!(page2[1].thread_id.as_deref(), Some("19:platform0general@thread.tacv2;messageid=1760000200200"));
    assert_eq!(page2[1].conversation, key("19:platform0general@thread.tacv2;messageid=1760000200200"));
    assert!(cursor2.is_none());

    // 3. Kind filter narrows the feed to only matching entries.
    let only_reactions = match world.ask(Request::ActivityFeed {
        account: account.clone(),
        kind: Some(protocol::ActivityItemKind::Reaction),
        cursor: None,
        limit: 20,
    }) {
        Response::ActivityFeed { items, .. } => items,
        other => panic!("unexpected: {other:?}"),
    };
    assert_eq!(only_reactions.len(), 1);
    assert_eq!(only_reactions[0].kind, protocol::ActivityItemKind::Reaction);

    // 4. Mark single activity item read writes isRead property to 48:notifications and flips unread=false.
    assert_eq!(
        world.ask(Request::ActivityMarkRead {
            account: account.clone(),
            item_id: Some("1760000900001".to_owned()),
        }),
        Response::Ok
    );
    let read_call = world
        .fake
        .calls("PUT", "/48:notifications/messages/1760000900001/properties")
        .pop()
        .expect("activity item mark read PUT");
    assert!(read_call.query.contains("name=isRead"));

    let after_one = match world.ask(Request::ActivityFeed {
        account: account.clone(),
        kind: None,
        cursor: None,
        limit: 20,
    }) {
        Response::ActivityFeed { items, .. } => items,
        other => panic!("unexpected: {other:?}"),
    };
    assert!(!after_one.iter().find(|i| i.id == "1760000900001").unwrap().unread);
    assert!(after_one.iter().find(|i| i.id == "1760000900003").unwrap().unread);

    // 5. Mark all activity read writes consumptionhorizon on 48:notifications.
    assert_eq!(
        world.ask(Request::ActivityMarkRead { account: account.clone(), item_id: None }),
        Response::Ok
    );
    let horizon_call = world
        .fake
        .calls("PUT", "/48:notifications/properties")
        .pop()
        .expect("activity mark all read PUT");
    assert!(horizon_call.query.contains("name=consumptionhorizon"));
    let after_all = match world.ask(Request::ActivityFeed {
        account: account.clone(),
        kind: None,
        cursor: None,
        limit: 20,
    }) {
        Response::ActivityFeed { items, .. } => items,
        other => panic!("unexpected: {other:?}"),
    };
    assert!(after_all.iter().all(|i| !i.unread));

    // 6. Live push on 48:notifications is handled instead of dropped and increments mentions badge.
    let deploys = key(DEPLOYS);
    let mentions_before = world.conversation(&deploys).unwrap().mentions;
    world.fake.push(
        "NewMessage",
        json!({
            "id": "1760009990001",
            "type": "Message",
            "messagetype": "Text",
            "contenttype": "text",
            "content": "Check the release pipeline",
            "conversationid": "48:notifications",
            "conversationLink": "https://emea.ng.msg.teams.microsoft.com/v1/users/ME/conversations/48:notifications",
            "from": format!("https://emea.ng.msg.teams.microsoft.com/v1/users/ME/contacts/{ANA}"),
            "imdisplayname": "Ana Ruiz",
            "properties": {
                "activity": json!({
                    "activityType": "mention",
                    "sourceThreadId": DEPLOYS,
                    "sourceMessageId": "1760009990000",
                    "sourceUserId": ANA,
                    "sourceUserImDisplayName": "Ana Ruiz",
                    "messagePreview": "Check the release pipeline"
                }).to_string()
            }
        }),
        false,
    );
    world.until("live activity mention updates deploys badge", || {
        world.conversation(&deploys).filter(|row| row.mentions > mentions_before)
    });
}

#[test]
fn server_side_search_across_account_team_conversation_filters_and_jump() {
    let world = World::start();
    world.ready();

    let caps = world.account(HOME).can;
    assert!(caps.search && caps.search_global);
    let account = key(GENERAL).account();

    // 1. Account-wide search finds a hit in a chat not yet in the cache AND a hit inside a reply chain.
    let hits = match world.ask(Request::SearchNetwork {
        conversation: None,
        space: None,
        account: Some(account.clone()),
        network: Some(Network::Teams),
        query: "budget".to_owned(),
        filters: protocol::SearchFilters::default(),
        cursor: None,
        home: false,
    }) {
        Response::MessageHits { hits, .. } => hits,
        other => panic!("unexpected: {other:?}"),
    };
    assert_eq!(hits.len(), 2, "{hits:?}");
    let uncached = hits.iter().find(|h| h.conversation == key("19:archive0chat@thread.v2")).expect("uncached chat hit");
    assert_eq!(uncached.message_id, "1758000000200");
    assert!(uncached.snippet.contains("budget") && !uncached.snippet.contains("<c0>"));

    let chain_hit = hits
        .iter()
        .find(|h| h.conversation == key(&format!("{GENERAL};messageid={ROOT}")))
        .expect("reply chain hit mapped to chain conversation");
    assert_eq!(chain_hit.message_id, "1760000210210");

    // 2. Jumping to the uncached chat hit via Messages::Around loads the page around it.
    let archive_chat = key("19:archive0chat@thread.v2");
    assert!(matches!(
        world.ask(Request::Messages {
            conversation: archive_chat.clone(),
            page: Page::Around { id: "1758000000200".to_owned() },
            limit: 20,
        }),
        Response::Messages { .. }
    ));
    let jumped = world.until("HistoryAround loads uncached search hit", || {
        world.message(&archive_chat, "1758000000200")
    });
    assert!(jumped.text.contains("Quarterly budget spreadsheet attached"));

    // 3. Team-scoped search (Scope::Space) restricts hits to that team.
    let team_hits = match world.ask(Request::SearchNetwork {
        conversation: None,
        space: Some(key(GENERAL)),
        account: None,
        network: None,
        query: "budget".to_owned(),
        filters: protocol::SearchFilters::default(),
        cursor: None,
        home: false,
    }) {
        Response::MessageHits { hits, .. } => hits,
        other => panic!("unexpected: {other:?}"),
    };
    assert_eq!(team_hits.len(), 1);
    assert_eq!(team_hits[0].message_id, "1760000210210");

    // 4. In-conversation search (Scope::Conversation) restricts hits to that single conversation.
    let conv_hits = match world.ask(Request::SearchNetwork {
        conversation: Some(key(DEPLOYS)),
        space: None,
        account: None,
        network: None,
        query: "deploy".to_owned(),
        filters: protocol::SearchFilters::default(),
        cursor: None,
        home: false,
    }) {
        Response::MessageHits { hits, .. } => hits,
        other => panic!("unexpected: {other:?}"),
    };
    assert_eq!(conv_hits.len(), 1);
    assert_eq!(conv_hits[0].conversation, key(DEPLOYS));

    // 5. Structured filters (from + has:Files + mentions_me) filter hits and pass KQL to Teams.
    let filtered = match world.ask(Request::SearchNetwork {
        conversation: None,
        space: None,
        account: Some(account.clone()),
        network: Some(Network::Teams),
        query: "budget".to_owned(),
        filters: protocol::SearchFilters {
            from: Some(key(ANA)),
            has: Some(protocol::SearchHas::Files),
            ..Default::default()
        },
        cursor: None,
        home: false,
    }) {
        Response::MessageHits { hits, .. } => hits,
        other => panic!("unexpected: {other:?}"),
    };
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].message_id, "1758000000200");
    let search_call = world.fake.calls("POST", "/msgsearch/v2/query").pop().expect("search POST");
    let qs = search_call.json()["EntityRequests"][0]["Query"]["QueryString"].as_str().unwrap_or("").to_owned();
    assert!(qs.contains("hasAttachment:true"), "{qs}");
    assert!(qs.contains("from:"), "{qs}");
}

#[test]
fn group_chat_create_rename_add_with_history_remove_and_live_topic_update() {
    let world = World::start();
    world.ready();

    let account = key(GENERAL).account();
    assert_eq!(world.account(HOME).can.groups, 250);

    // 1. Create a 3-person group chat (me + Ana + Ben) with a name, without uniquerosterthread.
    let created = match world.ask(Request::StartGroup {
        account: account.clone(),
        people: vec![key(ANA), key(BEN)],
        title: Some("Incident Bridge".to_owned()),
    }) {
        Response::Conversation { conversation } => conversation,
        other => panic!("unexpected: {other:?}"),
    };
    assert_eq!(created.kind, ConversationKind::Group);
    assert_eq!(created.title, "Incident Bridge");
    assert!(created.rights.rename && created.rights.add_members && created.rights.remove_members);

    let post_thread = world.fake.calls("POST", "/chat/v1/threads").pop().expect("POST /v1/threads");
    let post_body = post_thread.json();
    assert!(post_body["properties"]["uniquerosterthread"].is_null());
    assert_eq!(post_body["properties"]["topic"].as_str(), Some("Incident Bridge"));
    assert_eq!(post_body["members"].as_array().unwrap().len(), 3);

    // 2. Rename the group chat -> PUT /v1/threads/{id}/properties?name=topic and local title updates.
    let grp_key = created.key.clone();
    assert_eq!(
        world.ask(Request::ConversationUpdate {
            conversation: grp_key.clone(),
            title: Some("Postmortem Crew".to_owned()),
            topic: None,
            description: None,
        }),
        Response::Ok
    );
    assert_eq!(world.conversation(&grp_key).unwrap().title, "Postmortem Crew");
    let rename_call = world
        .fake
        .calls("PUT", &format!("{}/properties", grp_key.id))
        .pop()
        .expect("topic PUT");
    assert!(rename_call.query.contains("name=topic"));
    assert_eq!(rename_call.json()["topic"].as_str(), Some("Postmortem Crew"));

    // 3. Add a fourth member (Dee) with 7-day history sharing -> shareHistoryTime > 0.
    assert_eq!(
        world.ask(Request::MembersAdd {
            conversation: grp_key.clone(),
            people: vec![DEE.to_owned()],
            share_history: Some(protocol::HistoryShare::Days { days: 7 }),
        }),
        Response::Ok
    );
    let add_call = world
        .fake
        .calls("PUT", &format!("{}/members/{DEE}", grp_key.id))
        .pop()
        .expect("member PUT");
    let share_ms = add_call.json()["shareHistoryTime"].as_i64().expect("shareHistoryTime");
    assert!(share_ms > 0, "7-day history share should send positive unix ms, got {share_ms}");

    // 4. Adding a member to a 1:1 chat is refused with a clear message.
    match world.ask(Request::MembersAdd {
        conversation: key(CHAT_ANA),
        people: vec![BEN.to_owned()],
        share_history: None,
    }) {
        Response::Error { detail, .. } => assert!(detail.contains("group chat"), "{detail}"),
        other => panic!("expected refusal on 1:1 add, got {other:?}"),
    }

    // 5. Remove member (Ben) -> DELETE /v1/threads/{id}/members/{BEN}.
    assert_eq!(
        world.ask(Request::MembersRemove {
            conversation: grp_key.clone(),
            person: BEN.to_owned(),
        }),
        Response::Ok
    );
    assert!(!world.fake.calls("DELETE", &format!("{}/members/{BEN}", grp_key.id)).is_empty());

    // 6. Live ThreadActivity/TopicUpdate push updates the row's title immediately.
    let mut rename_evt = message(
        &grp_key.id,
        None,
        1_760_009_500_000,
        ANA,
        "Ana Ruiz",
        "<topicupdate><initiator>8:orgid:00000000-0000-4000-8000-0000000000a1</initiator><value>Resolved Bridge</value></topicupdate>",
    );
    rename_evt["messagetype"] = json!("ThreadActivity/TopicUpdate");
    world.fake.push("NewMessage", rename_evt, false);
    world.until("live TopicUpdate updates row title", || {
        world.conversation(&grp_key).filter(|row| row.title == "Resolved Bridge")
    });
}

#[test]
fn external_federated_badge_request_accept_block_and_email_lookup() {
    let world = World::start();
    world.ready();

    assert!(world.account(HOME).can.blocks);

    // 1. Blocked list loaded on connect surfaces Blocked Bob under Relation::Blocked.
    let blocked = world.until("initial blocked list loaded", || {
        match world.ask(Request::People {
            network: Some(Network::Teams),
            relation: Some(Relation::Blocked),
            query: None,
            offset: 0,
            limit: 20,
        }) {
            Response::People { people, .. } if !people.is_empty() => Some(people),
            _ => None,
        }
    });
    assert!(blocked.iter().any(|p| p.key.id == "8:orgid:00000000-0000-4000-8000-0000000000bb"));

    // 2. Email search invokes federated externalsearchv3 and marks the outside user Mark::External
    //    with their organization name ("Fabrikam").
    let eva = world.until("federated email search finds Eva", || {
        match world.ask(Request::People {
            network: Some(Network::Teams),
            relation: None,
            query: Some("eva@fabrikam.com".to_owned()),
            offset: 0,
            limit: 20,
        }) {
            Response::People { people, .. } => people
                .into_iter()
                .find(|p| p.key.id == "8:orgid:00000000-0000-4000-8000-0000000000e1"),
            _ => None,
        }
    });
    assert_eq!(eva.mark, Some(protocol::Mark::External));
    let eva_profile = match world.ask(Request::Profile { person: eva.key.clone(), space: None }) {
        Response::Profile { profile } => profile,
        other => panic!("unexpected: {other:?}"),
    };
    assert!(eva_profile.fields.iter().any(|(k, v)| k == "Organization" && v == "Fabrikam"), "{:?}", eva_profile.fields);

    // 3. Incoming pending external chat lands on Shelf::Requests with Mark::External & Special::Request.
    let ext_req1 = key("19:extreq1@unq.gbl.spaces");
    world.fake.push(
        "NewMessage",
        message(
            "19:extreq1@unq.gbl.spaces",
            None,
            1_760_009_600_001,
            "8:orgid:00000000-0000-4000-8000-0000000000e1",
            "Eva Vance",
            "<p>Hello from Fabrikam!</p>",
        ),
        false,
    );
    let pending_row = world.until("pending external request arrives", || {
        world.conversation(&ext_req1).filter(|r| r.special == protocol::Special::Request)
    });
    assert_eq!(pending_row.mark, Some(protocol::Mark::External));

    let req_shelf = match world.ask(Request::Home {
        network: Network::Teams,
        account: None,
        folder: None,
        shelf: protocol::Shelf::Requests,
        offset: 0,
        limit: 20,
    }) {
        Response::Conversations { conversations, .. } => conversations,
        other => panic!("unexpected: {other:?}"),
    };
    assert!(req_shelf.iter().any(|c| c.key == ext_req1));

    // ConversationInfo surfaces the external org name.
    let ext_info = match world.ask(Request::ConversationInfo { conversation: ext_req1.clone() }) {
        Response::ConversationInfo { info } => info,
        other => panic!("unexpected: {other:?}"),
    };
    assert_eq!(ext_info.external, "Fabrikam");

    // 4. Accepting the request clears Special::Request, keeps Mark::External, and writes accepted state.
    assert_eq!(
        world.ask(Request::AnswerMessageRequest { conversation: ext_req1.clone(), accept: true }),
        Response::Ok
    );
    let accepted = world.conversation(&ext_req1).unwrap();
    assert_eq!(accepted.special, protocol::Special::None);
    assert_eq!(accepted.mark, Some(protocol::Mark::External));

    // 5. Declining/blocking a second external request (personal account) blocks the sender and removes the chat.
    let ext_req2 = key("19:extreq2@unq.gbl.spaces");
    world.fake.push(
        "NewMessage",
        message(
            "19:extreq2@unq.gbl.spaces",
            None,
            1_760_009_600_002,
            "8:live:personal_spammer",
            "Sam Consumer",
            "<p>Buy my widgets</p>",
        ),
        false,
    );
    world.until("second external request arrives", || {
        world.conversation(&ext_req2).filter(|r| r.special == protocol::Special::Request)
    });
    assert_eq!(
        world.ask(Request::AnswerMessageRequest { conversation: ext_req2.clone(), accept: false }),
        Response::Ok
    );
    assert!(world.conversation(&ext_req2).is_none());
    assert!(
        !world.fake.calls("PUT", "/beta/users/blocklist/8:live:personal_spammer").is_empty(),
        "declining external request must block sender"
    );

    // 6. Unblocking restores relation via DELETE /beta/users/blocklist/{mri}.
    assert_eq!(
        world.ask(Request::Relate {
            person: key("8:live:personal_spammer"),
            action: protocol::RelateAction::Unblock,
        }),
        Response::Ok
    );
    assert!(!world.fake.calls("DELETE", "/beta/users/blocklist/8:live:personal_spammer").is_empty());
}

#[test]
fn team_and_channel_browse_join_create_rename_delete_members_leave_and_manage_link() {
    let world = World::start();
    world.ready();

    let account = world.account(HOME);
    assert!(account.can.browse_channels);
    assert!(account.can.join_space_by_invite);
    assert!(account.can.leave_space);

    let spaces = || match world.ask(Request::Spaces { network: Some(Network::Teams) }) {
        Response::Spaces { spaces, .. } => spaces,
        other => panic!("unexpected spaces: {other:?}"),
    };
    let platform = spaces().into_iter().find(|s| s.key == key(GENERAL)).expect("Platform space");
    assert!(platform.can_create_channels);

    // 1. SpaceInfo returns a working "Manage in Teams" deep link carrying groupId & tenantId.
    let info = match world.ask(Request::SpaceInfo { space: key(GENERAL) }) {
        Response::SpaceInfo { info } => info,
        other => panic!("unexpected space info: {other:?}"),
    };
    assert!(
        info.link.starts_with("https://teams.microsoft.com/l/team/")
            && info.link.contains("groupId=e0873025-0000-4000-8000-00000000beef")
            && info.link.contains(&format!("tenantId={HOME}")),
        "unexpected team manage link: {}",
        info.link
    );

    // 2. Browse hidden channels in Platform, preview, then show (Join -> isFavorite=true).
    let browsed = match world.ask(Request::BrowseChannels {
        space: key(GENERAL),
        query: "Hidden".into(),
        cursor: None,
        limit: 20,
    }) {
        Response::BrowsedChannels { channels, .. } => channels,
        other => panic!("unexpected browse: {other:?}"),
    };
    assert_eq!(browsed.len(), 1);
    assert_eq!(browsed[0].key, key("19:platform0hidden@thread.tacv2"));
    assert!(!browsed[0].joined);

    let previewed = match world.ask(Request::PreviewChannel {
        conversation: key("19:platform0hidden@thread.tacv2"),
    }) {
        Response::Conversation { conversation } => conversation,
        other => panic!("unexpected preview: {other:?}"),
    };
    assert!(!previewed.joined && previewed.read_only);

    let shown = match world.ask(Request::Join {
        conversation: key("19:platform0hidden@thread.tacv2"),
    }) {
        Response::Conversation { conversation } => conversation,
        other => panic!("unexpected join hidden channel: {other:?}"),
    };
    assert!(shown.joined && !shown.opted_out && !shown.read_only);
    assert!(!world.fake.calls("PUT", "/v1/users/ME/conversations/19:platform0hidden@thread.tacv2/properties").is_empty());

    // 3. Browse public teams (empty space id) and join Engineering.
    let public_teams = match world.ask(Request::BrowseChannels {
        space: key(""),
        query: String::new(),
        cursor: None,
        limit: 20,
    }) {
        Response::BrowsedChannels { channels, .. } => channels,
        other => panic!("unexpected public browse: {other:?}"),
    };
    let eng = public_teams
        .iter()
        .find(|c| c.key == key("19:eng0general@thread.tacv2"))
        .expect("Engineering public team");
    assert!(!eng.joined && eng.members == 18);
    let plat_pub = public_teams.iter().find(|c| c.key == key(GENERAL)).expect("Platform in public list");
    assert!(plat_pub.joined);

    let _ = world.ask(Request::Join {
        conversation: key("19:eng0general@thread.tacv2"),
    });
    assert!(
        spaces().iter().any(|s| s.key == key("19:eng0general@thread.tacv2")),
        "Engineering should appear in Spaces after joining"
    );

    // 4. Join team by code: preview, policy refusal, and successful join.
    let acc_key = protocol::AccountKey { network: Network::Teams, account: HOME.to_owned() };
    let preview = match world.ask(Request::InvitePreview {
        account: acc_key.clone(),
        code: "https://teams.microsoft.com/l/team/join?code=TEAM42".into(),
        event_id: None,
    }) {
        Response::InvitePreview { preview } => preview,
        other => panic!("unexpected invite preview: {other:?}"),
    };
    assert_eq!(preview.code, "TEAM42");
    assert_eq!(preview.name, "Release Guild");
    assert_eq!(preview.members, Some(12));

    match world.ask(Request::InviteJoin {
        account: acc_key.clone(),
        code: "BLOCKED42".into(),
    }) {
        Response::Error { detail, .. } => assert!(detail.contains("organization's policy"), "detail: {detail}"),
        other => panic!("expected policy refusal, got {other:?}"),
    }

    match world.ask(Request::InviteJoin {
        account: acc_key,
        code: "TEAM42".into(),
    }) {
        Response::InviteJoined { space, .. } => assert_eq!(space, Some(key("19:code0general@thread.tacv2"))),
        other => panic!("unexpected invite join: {other:?}"),
    }
    assert!(spaces().iter().any(|s| s.key == key("19:code0general@thread.tacv2")));

    // 5. Create channel (standard + policy refusal), rename, add member to private channel, delete channel.
    match world.ask(Request::CreateChannel {
        space: key(GENERAL),
        name: "Forbidden Channel".into(),
        kind: ConversationKind::Channel,
        private: false,
        group: None,
        description: None,
        username: None,
    }) {
        Response::Error { detail, .. } => assert!(detail.contains("organization's policy"), "detail: {detail}"),
        other => panic!("expected channel create policy refusal, got {other:?}"),
    }

    let created = match world.ask(Request::CreateChannel {
        space: key(GENERAL),
        name: "Incident War Room".into(),
        kind: ConversationKind::Channel,
        private: false,
        group: None,
        description: None,
        username: None,
    }) {
        Response::Conversation { conversation } => conversation,
        other => panic!("unexpected create channel: {other:?}"),
    };
    assert_eq!(created.title, "Incident War Room");
    assert!(created.rights.rename && created.rights.edit_topic);

    assert_eq!(
        world.ask(Request::ConversationUpdate {
            conversation: created.key.clone(),
            title: Some("Incident Response".into()),
            topic: None,
            description: Some("Active sev-1 coordination".into()),
        }),
        Response::Ok
    );
    assert_eq!(world.conversation(&created.key).unwrap().title, "Incident Response");

    // Add member to private channel Leads.
    let leads = world.conversation(&key("19:platform0leads@thread.tacv2")).expect("Leads channel");
    assert!(leads.private && leads.rights.add_members);
    assert_eq!(
        world.ask(Request::MembersAdd {
            conversation: leads.key.clone(),
            people: vec![DEE.to_owned()],
            share_history: None,
        }),
        Response::Ok
    );
    assert!(!world.fake.calls("PUT", &format!("/v1/threads/19:platform0leads@thread.tacv2/members/{DEE}")).is_empty());

    // Archive hides a channel. It does not delete it, including General.
    assert_eq!(
        world.ask(Request::File {
            conversation: key(GENERAL),
            pinned: None,
            archived: Some(true),
            folder_add: None,
            folder_remove: None,
        }),
        Response::Ok
    );
    assert!(world.conversation(&key(GENERAL)).is_some());
    assert_eq!(
        world.ask(Request::File {
            conversation: created.key.clone(),
            pinned: None,
            archived: Some(true),
            folder_add: None,
            folder_remove: None,
        }),
        Response::Ok
    );
    assert!(world.conversation(&created.key).is_some());

    // 6. Leave Design team and verify last-owner refusal.
    assert!(spaces().iter().any(|s| s.key == key("19:design0general@thread.tacv2")));
    assert_eq!(
        world.ask(Request::LeaveSpace { space: key("19:design0general@thread.tacv2") }),
        Response::Ok
    );
    assert!(!spaces().iter().any(|s| s.key == key("19:design0general@thread.tacv2")));
    assert!(!world.fake.calls("DELETE", &format!("/v1/threads/19:design0general@thread.tacv2/members/{ME}")).is_empty());

    match world.ask(Request::LeaveSpace { space: key("19:lastowner@thread.tacv2") }) {
        Response::Error { detail, .. } => assert!(detail.contains("last owner"), "detail: {detail}"),
        other => panic!("expected last owner refusal, got {other:?}"),
    }
}

#[test]
fn a_team_channel_is_renamed_where_the_person_may_and_general_keeps_its_name() {
    let world = World::start();
    world.ready();

    // 1. Every channel of a team that is not archived may be renamed, except General.
    let deploys = key(DEPLOYS);
    assert!(world.conversation(&deploys).unwrap().rights.rename);
    assert!(!world.conversation(&key(GENERAL)).unwrap().rights.rename, "General keeps its name");

    // 2. The rename is the thread's topic on the chat service, and the row and the tree follow.
    assert_eq!(
        world.ask(Request::ConversationUpdate {
            conversation: deploys.clone(),
            title: Some("Deploy Ops".into()),
            topic: None,
            description: None,
        }),
        Response::Ok
    );
    let sent = world.fake.calls("PUT", &format!("/{DEPLOYS}/properties")).pop().expect("the rename was sent");
    assert_eq!(sent.query, "name=topic");
    assert_eq!(sent.json(), json!({"topic": "Deploy Ops"}));
    assert_eq!(world.conversation(&deploys).unwrap().title, "Deploy Ops");
    let (_, rows) = world.tree(GENERAL).unwrap();
    assert!(rows.iter().any(|row| row.key == deploys && row.title == "Deploy Ops"), "the tree shows the new name: {rows:?}");

    // 3. General is refused in words, and nothing is sent for it.
    match world.ask(Request::ConversationUpdate {
        conversation: key(GENERAL),
        title: Some("Main".into()),
        topic: None,
        description: None,
    }) {
        Response::Error { detail, .. } => assert!(detail.contains("The General channel cannot be renamed"), "detail: {detail}"),
        other => panic!("expected General to keep its name, got {other:?}"),
    }
    assert!(!world.fake.calls("PUT", &format!("/{GENERAL}/properties")).iter().any(|call| call.query == "name=topic"));
    assert_eq!(world.conversation(&key(GENERAL)).unwrap().title, "General");
}

#[test]
fn a_channel_of_an_archived_team_keeps_its_name_and_its_description() {
    let world = World::start();
    world.ready();

    // A team that is archived, with a channel of its own. A lost push message makes chatd read the teams again.
    const RETIRED: &str = "19:retired0general@thread.tacv2";
    const NOTES: &str = "19:retired0notes@thread.tacv2";
    let mut listing = world.fake.fixture("teams.users.me").unwrap();
    listing["teams"].as_array_mut().unwrap().push(json!({
        "id": RETIRED,
        "displayName": "Retired",
        "isFavorite": true,
        "isDeleted": false,
        "isArchived": true,
        "tenantId": HOME,
        "channels": [{
            "id": NOTES,
            "displayName": "Notes",
            "parentTeamId": RETIRED,
            "isGeneral": false,
            "isFavorite": true,
            "isMember": true,
            "isDeleted": false,
            "isArchived": false,
            "channelType": 0
        }]
    }));
    *world.fake.teams_override.lock().unwrap() = Some(listing);
    world.fake.socket.lock().unwrap().as_ref().unwrap().send("5:99+::{\"name\":\"trouter.message_loss\"}".to_owned()).unwrap();
    let notes = world.until("the archived team's channel is listed", || world.conversation(&key(NOTES)));

    // 1. It is read-only, and carries no right to be renamed.
    assert!(notes.read_only && !notes.rights.rename, "an archived team's channel is read-only and keeps its name");

    // 2. Its name and its description are refused in words, as its delete is, and Teams is not asked.
    let puts = || world.fake.calls("PUT", &format!("/{NOTES}/properties")).len();
    let update = |title: Option<&str>, topic: Option<&str>| Request::ConversationUpdate {
        conversation: key(NOTES),
        title: title.map(str::to_owned),
        topic: topic.map(str::to_owned),
        description: None,
    };
    for refused in [update(Some("Old notes"), None), update(None, Some("What was left"))] {
        match world.ask(refused) {
            Response::Error { detail, .. } => assert!(detail.contains("This channel is archived"), "detail: {detail}"),
            other => panic!("expected the archived channel to keep its name, got {other:?}"),
        }
    }
    assert_eq!(puts(), 0, "Teams was not asked");
    assert_eq!(world.conversation(&key(NOTES)).unwrap().title, "Notes");
}

#[test]
fn a_team_channel_is_deleted_where_the_person_may_and_kept_where_not() {
    let world = World::start();
    world.ready();
    // Deletes the middle tier was asked for, by channel.
    let deletes = |channel: &str| {
        world.fake.calls.lock().unwrap().iter().filter(|call| call.method == "DELETE" && call.path.ends_with(&format!("/channels/{channel}"))).count()
    };

    // Two more teams: one whose members may not delete channels, with a channel of its own, and
    // one that is archived. A lost push message makes chatd read the teams again.
    const LOCKED: &str = "19:locked0general@thread.tacv2";
    const PLANS: &str = "19:locked0plans@thread.tacv2";
    const RETIRED: &str = "19:retired0general@thread.tacv2";
    const NOTES: &str = "19:retired0notes@thread.tacv2";
    let mut listing = world.fake.fixture("teams.users.me").unwrap();
    listing["teams"].as_array_mut().unwrap().extend([
        json!({
            "id": LOCKED,
            "displayName": "Locked",
            "isFavorite": true,
            "isDeleted": false,
            "isArchived": false,
            "tenantId": HOME,
            "memberSettings": {"allowDeleteChannels": false},
            "channels": [{
                "id": PLANS,
                "displayName": "Plans",
                "parentTeamId": LOCKED,
                "isGeneral": false,
                "isFavorite": true,
                "isMember": true,
                "isDeleted": false,
                "isArchived": false,
                "channelType": 0
            }]
        }),
        json!({
            "id": RETIRED,
            "displayName": "Retired",
            "isFavorite": true,
            "isDeleted": false,
            "isArchived": true,
            "tenantId": HOME,
            "channels": [{
                "id": NOTES,
                "displayName": "Notes",
                "parentTeamId": RETIRED,
                "isGeneral": false,
                "isFavorite": true,
                "isMember": true,
                "isDeleted": false,
                "isArchived": false,
                "channelType": 0
            }]
        }),
    ]);
    *world.fake.teams_override.lock().unwrap() = Some(listing);
    world.fake.socket.lock().unwrap().as_ref().unwrap().send("5:99+::{\"name\":\"trouter.message_loss\"}".to_owned()).unwrap();
    let plans = world.until("the locked team's channel is listed", || world.conversation(&key(PLANS)));
    let notes = world.until("the archived team's channel is listed", || world.conversation(&key(NOTES)));

    // 1. The right to delete follows the team's settings: an archived team's channels and General never have it.
    let deploys = key(DEPLOYS);
    assert!(world.conversation(&deploys).unwrap().rights.delete_channel, "Platform lets its members delete channels");
    assert!(!plans.rights.delete_channel, "Locked does not let its members delete channels");
    assert!(notes.read_only && !notes.rights.delete_channel, "an archived team's channel is read-only and stays");
    assert!(!world.conversation(&key(GENERAL)).unwrap().rights.delete_channel, "General is never deleted");

    // 2. A channel the person may delete, with a reply chain hanging off its post: the middle
    //    tier is asked with the call that creates a channel's other half, and both go.
    let chain = key(&format!("{DEPLOYS};messageid=1760000400400"));
    let reply = message(DEPLOYS, Some("1760000400400"), 1_760_009_100_100, BEN, "Ben Okafor", "<p>on it</p>");
    world.fake.push("NewMessage", reply, false);
    world.until("the reply chain is known", || world.conversation(&chain));
    assert_eq!(world.ask(Request::DeleteChannel { conversation: deploys.clone() }), Response::Ok);
    assert_eq!(deletes(DEPLOYS), 1, "the middle tier was asked once");
    assert!(world.conversation(&deploys).is_none(), "the channel left the store");
    assert!(world.conversation(&chain).is_none(), "its reply chain went with it");
    let (_, rows) = world.tree(GENERAL).unwrap();
    assert!(!rows.iter().any(|row| row.key == deploys), "the channel left the tree: {rows:?}");

    // 3. A channel of a team whose members may not delete: refused in words, Teams is not
    //    asked, and the channel stays.
    match world.ask(Request::DeleteChannel { conversation: key(PLANS) }) {
        Response::Error { detail, .. } => assert!(detail.contains("Only team owners"), "detail: {detail}"),
        other => panic!("expected a refusal where the person may not delete, got {other:?}"),
    }
    assert_eq!(deletes(PLANS), 0, "Teams was not asked");
    assert!(world.conversation(&key(PLANS)).is_some(), "the channel stays");
    assert!(world.tree(LOCKED).unwrap().1.iter().any(|row| row.key.id == PLANS), "the tree keeps it");

    // 4. General is never deleted: refused in words, Teams is not asked, and it stays.
    match world.ask(Request::DeleteChannel { conversation: key(GENERAL) }) {
        Response::Error { detail, .. } => assert!(detail.contains("The General channel cannot be deleted"), "detail: {detail}"),
        other => panic!("expected General to be kept, got {other:?}"),
    }
    assert_eq!(deletes(GENERAL), 0, "nothing was sent for General");
    assert!(world.conversation(&key(GENERAL)).is_some(), "General stays");

    // 5. A channel of an archived team is read-only: refused in words, Teams is not asked.
    match world.ask(Request::DeleteChannel { conversation: key(NOTES) }) {
        Response::Error { detail, .. } => assert!(detail.contains("archived"), "detail: {detail}"),
        other => panic!("expected an archived channel to be kept, got {other:?}"),
    }
    assert_eq!(deletes(NOTES), 0, "nothing was sent for the archived channel");
    assert!(world.conversation(&key(NOTES)).is_some(), "the archived channel stays");

    // 6. A chat and a reply chain are not channels: refused in the words each has, as the window
    //    shows a refusal Teams' adapter words itself, and nothing leaves or is sent.
    for (kept, words) in [
        (key(CHAT_ANA), "Teams refused (400: Only team channels can be deleted here.)."),
        (key(&format!("{GENERAL};messageid={ROOT}")), "Teams refused (400: Channel reply threads cannot be deleted here.)."),
    ] {
        match world.ask(Request::DeleteChannel { conversation: kept.clone() }) {
            Response::Error { detail, .. } => assert_eq!(detail, words, "{}", kept.id),
            other => panic!("expected {} to be kept, got {other:?}", kept.id),
        }
        assert_eq!(deletes(&kept.id), 0, "nothing was sent for {}", kept.id);
    }
    assert!(world.conversation(&key(CHAT_ANA)).is_some(), "the chat stays");

    // 7. A channel nobody listed any more is said to be gone.
    match world.ask(Request::DeleteChannel { conversation: key("19:nowhere0gone@thread.tacv2") }) {
        Response::Error { detail, .. } => assert_eq!(detail, "Teams cannot find that any more."),
        other => panic!("expected a missing channel to be refused, got {other:?}"),
    }

    // 8. What Teams itself refuses stays: a channel just made, whose delete Teams answers 403.
    let created = match world.ask(Request::CreateChannel {
        space: key(GENERAL),
        name: "Sandbox".into(),
        kind: ConversationKind::Channel,
        private: false,
        group: None,
        description: None,
        username: None,
    }) {
        Response::Conversation { conversation } => conversation,
        other => panic!("unexpected create channel: {other:?}"),
    };
    assert!(created.rights.delete_channel, "whoever made the channel is offered its deletion");
    world.fake.refused_deletes.lock().unwrap().push(created.key.id.clone());
    match world.ask(Request::DeleteChannel { conversation: created.key.clone() }) {
        Response::Error { detail, .. } => {
            assert_eq!(detail, "Only team owners or members permitted by your organization's policy can delete this channel.")
        }
        other => panic!("expected the refusal Teams gave, got {other:?}"),
    }
    assert_eq!(deletes(&created.key.id), 1);
    assert!(world.conversation(&created.key).is_some(), "a refused delete removes nothing");
}

#[test]
fn wave7b_review_regressions_pin_failure_activity_dedup_blocklist_group_search_and_preview_rights() {
    let world = World::start();
    world.ready();

    // 1. Bare-MRI blocklist entries (no displayName/email) still surface under Relation::Blocked.
    let blocked = world.until("bare MRI blocked user loaded", || {
        match world.ask(Request::People {
            network: Some(Network::Teams),
            relation: Some(Relation::Blocked),
            query: None,
            offset: 0,
            limit: 50,
        }) {
            Response::People { people, .. }
                if people.iter().any(|p| p.key.id == "8:live:bare_blocked_user") =>
            {
                Some(people)
            }
            _ => None,
        }
    });
    let bare = blocked.iter().find(|p| p.key.id == "8:live:bare_blocked_user").unwrap();
    assert_eq!(bare.relation, Relation::Blocked);
    assert_eq!(bare.mark, Some(protocol::Mark::External));

    // 2. pin_message propagates GET /v1/threads/{id} failure and does NOT overwrite existing pins.
    let ana = key(CHAT_ANA);
    world.open(&ana, 3);
    world.fake.fail_describe.lock().unwrap().push(CHAT_ANA.to_owned());
    let pin_put_before = world.fake.calls("PUT", &format!("{CHAT_ANA}/properties")).len();
    assert!(
        matches!(
            world.ask(Request::Pin {
                conversation: ana.clone(),
                message_id: "1760000500200".to_owned(),
                pinned: true,
                notify: false,
                me_only: false,
            }),
            Response::Error { .. }
        ),
        "pin_message must fail when described() fails"
    );
    assert_eq!(
        world.fake.calls("PUT", &format!("{CHAT_ANA}/properties")).len(),
        pin_put_before,
        "must not PUT pinnedMessages after describe failure"
    );
    world.fake.fail_describe.lock().unwrap().clear();
    let pins_still = match world.ask(Request::Pinned { conversation: ana.clone() }) {
        Response::Pinned { messages, .. } => messages,
        other => panic!("unexpected: {other:?}"),
    };
    assert_eq!(pins_still.len(), 1);
    assert_eq!(pins_still[0].id, "1760000500100");

    // 3. MessageUpdate / duplicate push on 48:notifications does not double-count mentions.
    let deploys = key(DEPLOYS);
    let mentions_before = world.conversation(&deploys).unwrap().mentions;
    let activity_evt = json!({
        "id": "1760009995001",
        "type": "Message",
        "messagetype": "Text",
        "contenttype": "text",
        "content": "Dedup mention check",
        "conversationid": "48:notifications",
        "conversationLink": "https://emea.ng.msg.teams.microsoft.com/v1/users/ME/conversations/48:notifications",
        "from": format!("https://emea.ng.msg.teams.microsoft.com/v1/users/ME/contacts/{ANA}"),
        "imdisplayname": "Ana Ruiz",
        "properties": {
            "activity": json!({
                "activityType": "mention",
                "sourceThreadId": DEPLOYS,
                "sourceMessageId": "1760009995000",
                "sourceUserId": ANA,
                "sourceUserImDisplayName": "Ana Ruiz",
                "messagePreview": "Dedup mention check"
            }).to_string()
        }
    });
    world.fake.push("NewMessage", activity_evt.clone(), false);
    let after_first = world.until("first live activity mention increments once", || {
        world.conversation(&deploys).filter(|r| r.mentions == mentions_before + 1)
    });
    assert_eq!(after_first.mentions, mentions_before + 1);
    // Push MessageUpdate and a duplicate NewMessage for the same activity item, then a barrier message.
    world.fake.push("MessageUpdate", activity_evt.clone(), false);
    world.fake.push("NewMessage", activity_evt, false);
    world.fake.push("NewMessage", message(CHAT_ANA, None, 1_760_009_995_100, ANA, "Ana Ruiz", "<p>barrier</p>"), false);
    world.until("barrier message processed", || world.message(&ana, "1760009995100"));
    assert_eq!(
        world.conversation(&deploys).unwrap().mentions,
        mentions_before + 1,
        "MessageUpdate / duplicate NewMessage must not double-count mentions"
    );

    // 4. GroupId-only team search hits (missing TeamId) match SearchScope::Space via group:{space_id}.
    let group_hits = match world.ask(Request::SearchNetwork {
        conversation: None,
        space: Some(key(GENERAL)),
        account: None,
        network: None,
        query: "roadmap".to_owned(),
        filters: protocol::SearchFilters::default(),
        cursor: None,
        home: false,
    }) {
        Response::MessageHits { hits, .. } => hits,
        other => panic!("unexpected search: {other:?}"),
    };
    assert_eq!(group_hits.len(), 1, "{group_hits:?}");
    assert_eq!(group_hits[0].conversation, key("19:platform0unseen@thread.tacv2"));
    assert_eq!(group_hits[0].message_id, "1760000450450");

    // 5. Channel rights (rename, edit_topic, pin) are preserved across PreviewChannel -> Join.
    let hidden_key = key("19:platform0hidden@thread.tacv2");
    let previewed = match world.ask(Request::PreviewChannel { conversation: hidden_key.clone() }) {
        Response::Conversation { conversation } => conversation,
        other => panic!("unexpected preview: {other:?}"),
    };
    assert!(!previewed.joined && previewed.read_only);
    let shown = match world.ask(Request::Join { conversation: hidden_key }) {
        Response::Conversation { conversation } => conversation,
        other => panic!("unexpected join: {other:?}"),
    };
    assert!(shown.joined && !shown.opted_out && !shown.read_only);
    assert!(shown.can_pin && shown.rights.pin && shown.rights.rename && shown.rights.edit_topic);
}

#[test]
fn activity_feed_lists_mentions_replies_reactions_missed_calls_and_marks_read() {
    let world = World::start();
    world.ready();

    // 1. Account advertises activity_feed capability.
    assert!(world.account(HOME).can.activity_feed);

    // 2. Fetch full activity feed from 48:notifications.
    let account = protocol::AccountKey { network: Network::Teams, account: HOME.to_owned() };
    let Response::ActivityFeed { items, .. } = world.ask(Request::ActivityFeed {
        account: account.clone(),
        kind: None,
        cursor: None,
        limit: 50,
    }) else {
        panic!("expected Response::ActivityFeed");
    };
    assert_eq!(items.len(), 6, "expected all 6 activity items: {items:?}");

    let mention = items.iter().find(|i| i.id == "1760000900001").expect("mention item");
    assert_eq!(mention.kind, protocol::ActivityItemKind::Mention);
    assert_eq!(mention.conversation, key("19:grp1@thread.v2"));
    assert_eq!(mention.message_id, "1759600000000");
    assert!(mention.unread);

    let reaction = items.iter().find(|i| i.id == "1760000900003").expect("reaction item");
    assert_eq!(reaction.kind, protocol::ActivityItemKind::Reaction);
    assert_eq!(reaction.emoji, "👍");
    assert_eq!(reaction.text, "Shipped the fix");

    let reply = items.iter().find(|i| i.id == "1760000900004").expect("reply item");
    assert_eq!(reply.kind, protocol::ActivityItemKind::ThreadReply);
    // A reply's item opens its chain since the activity feed rewrite, not the channel.
    assert_eq!(reply.conversation, key("19:platform0general@thread.tacv2;messageid=1760000200200"));
    assert_eq!(reply.thread_id.as_deref(), Some("19:platform0general@thread.tacv2;messageid=1760000200200"));
    assert_eq!(reply.message_id, "1760000210210");
    assert_eq!(reply.actor, "Ana Ruiz");

    let missed = items.iter().find(|i| i.id == "1760000900005").expect("missed call item");
    assert_eq!(missed.kind, protocol::ActivityItemKind::MissedCall);
    assert_eq!(missed.text, "Missed call");

    let added = items.iter().find(|i| i.id == "1760000900006").expect("added-to-team item");
    assert_eq!(added.kind, protocol::ActivityItemKind::Invite);
    assert_eq!(added.text, "Added you to Design");

    // 3. Kind filter narrows the returned items.
    let Response::ActivityFeed { items: reactions_only, .. } = world.ask(Request::ActivityFeed {
        account: account.clone(),
        kind: Some(protocol::ActivityItemKind::Reaction),
        cursor: None,
        limit: 50,
    }) else {
        panic!("expected filtered Response::ActivityFeed");
    };
    assert_eq!(reactions_only.len(), 1);
    assert_eq!(reactions_only[0].id, "1760000900003");

    // 4. Marking a single item read sends PUT isRead and clears unread on refetch.
    assert_eq!(
        world.ask(Request::ActivityMarkRead {
            account: account.clone(),
            item_id: Some("1760000900001".to_owned()),
        }),
        Response::Ok
    );
    let mark_call = world
        .fake
        .calls("PUT", "/48:notifications/messages/1760000900001/properties")
        .pop()
        .expect("PUT isRead for activity item");
    assert_eq!(mark_call.query, "name=isRead");

    let Response::ActivityFeed { items: after_one, .. } = world.ask(Request::ActivityFeed {
        account: account.clone(),
        kind: None,
        cursor: None,
        limit: 50,
    }) else {
        panic!("expected Response::ActivityFeed after mark-one");
    };
    assert!(!after_one.iter().find(|i| i.id == "1760000900001").unwrap().unread);
    // Checked on the reaction, as the paging test does: after the rewrite the reply's item is no longer unread here.
    assert!(after_one.iter().find(|i| i.id == "1760000900003").unwrap().unread);

    // 5. Marking all read advances 48:notifications consumptionhorizon and clears remaining unread.
    assert_eq!(
        world.ask(Request::ActivityMarkRead { account: account.clone(), item_id: None }),
        Response::Ok
    );
    assert!(
        world
            .fake
            .calls("PUT", "/48:notifications/properties")
            .iter()
            .any(|c| c.query == "name=consumptionhorizon"),
        "expected PUT consumptionhorizon on 48:notifications"
    );
    let Response::ActivityFeed { items: after_all, .. } = world.ask(Request::ActivityFeed {
        account,
        kind: None,
        cursor: None,
        limit: 50,
    }) else {
        panic!("expected Response::ActivityFeed after mark-all");
    };
    assert!(after_all.iter().all(|i| !i.unread), "all activity items should be read");
}

#[test]
fn inline_pasted_images_upload_to_ams_and_send_as_richtext_html() {
    let world = World::start();
    world.ready();
    let ana = key(CHAT_ANA);
    world.open(&ana, 3);

    // 1. Account advertises attachments. Documents stay on the member-scoped OneDrive path
    // (#658), so images_only stays off; a pasted image still goes to AMS.
    let can = world.account(HOME).can;
    assert!(can.max_file_bytes > 0, "Teams should allow image attachments");
    assert!(can.max_files > 0);
    assert!(!can.images_only, "Teams file upload is not image-only");

    // 2. Stage a valid PNG screenshot (with a real IHDR header for 320x200).
    let staged = std::path::absolute(format!("/tmp/tinyclient-teams-ams-{}", std::process::id())).unwrap();
    std::fs::create_dir_all(&staged).unwrap();
    let img_path = staged.join("screenshot.png");
    let mut png_bytes = Vec::from(&b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR"[..]);
    png_bytes.extend_from_slice(&320u32.to_be_bytes());
    png_bytes.extend_from_slice(&200u32.to_be_bytes());
    png_bytes.extend_from_slice(&[8, 6, 0, 0, 0, 0, 0, 0, 0]);
    std::fs::write(&img_path, &png_bytes).unwrap();

    // 3. Send the pasted PNG screenshot with caption text.
    let client_id = "1760000999000647";
    let sent_resp = world.ask(Request::Send {
        conversation: ana.clone(),
        client_id: client_id.into(),
        text: "See attached screenshot".into(),
        reply_to: None,
        with: protocol::Outgoing {
            files: vec![protocol::OutgoingFile {
                alt: String::new(),
                path: img_path.to_string_lossy().into_owned(),
                name: "screenshot.png".into(),
                spoiler: false,
                as_file: false,
                original: false,
                view_once: false,
                media: None,
            }],
            ..Default::default()
        },
    });
    assert!(matches!(sent_resp, Response::Sent { .. }), "image send should be accepted: {sent_resp:?}");

    let sent_msg = world.until("image message sent", || {
        world
            .messages(&ana)
            .into_iter()
            .find(|m| m.client_id.as_deref() == Some(client_id) && m.state == SendState::Sent)
    });
    assert!(sent_msg.text.contains("See attached screenshot"));
    assert_eq!(sent_msg.attachments.len(), 1);
    assert_eq!(sent_msg.attachments[0].file.kind, MediaKind::Image);

    // 4. Verify AMS object creation (POST /ams/v1/objects) and image upload (PUT .../content/imgpsh).
    let create_call = world
        .fake
        .calls("POST", "/ams/v1/objects")
        .pop()
        .expect("POST /ams/v1/objects");
    let create_json = create_call.json();
    assert_eq!(create_json["type"].as_str(), Some("pish/image"));
    assert_eq!(create_json["filename"].as_str(), Some("screenshot.png"));
    assert!(create_json["permissions"][CHAT_ANA].is_array());

    let put_call = world
        .fake
        .calls("PUT", "/content/imgpsh")
        .pop()
        .expect("PUT /ams/v1/objects/{id}/content/imgpsh");
    assert!(
        put_call.headers.get("authorization").is_some_and(|v| v.starts_with("skype_token ")),
        "AMS PUT must carry Authorization: skype_token ..."
    );

    // 5. Verify posted RichText/Html carries the inline AMS <img> tag with dimensions.
    let post_call = world
        .fake
        .calls("POST", &format!("/chat/v1/users/ME/conversations/{CHAT_ANA}/messages"))
        .into_iter()
        .find(|c| c.json()["clientmessageid"] == client_id)
        .expect("chat POST with inline image");
    let post_body = post_call.json();
    let html = post_body["content"].as_str().unwrap_or("");
    assert!(html.contains("See attached screenshot"), "{html}");
    assert!(html.contains("http://schema.skype.com/AMSImage"), "{html}");
    assert!(html.contains("/ams/v1/objects/"), "{html}");
    assert!(html.contains("/views/imgo"), "{html}");
    assert!(html.contains("width=\"320\"") && html.contains("height=\"200\""), "{html}");

    let _ = std::fs::remove_dir_all(&staged);
}

#[test]
fn read_by_lists_readers_and_live_seen_updates_on_horizon_push() {
    let world = World::start();
    world.ready();

    // 1. Account advertises read_by capability.
    assert!(world.account(HOME).can.read_by);

    // 2. Request::ReadBy on Launch crew (19:grp2@thread.v2) returns members who read past message id.
    let grp2 = key("19:grp2@thread.v2");
    let Response::ReadBy { readers } = world.ask(Request::ReadBy {
        conversation: grp2.clone(),
        message_id: "1759000000000".into(),
    }) else {
        panic!("expected Response::ReadBy");
    };
    let reader_ids: Vec<&str> = readers.iter().map(|r| r.person.id.as_str()).collect();
    assert!(reader_ids.contains(&BEN), "Ben read 1759000000000: {readers:?}");
    assert!(
        reader_ids.contains(&"8:orgid:00000000-0000-4000-8000-0000000000c3"),
        "third member read past 1759000000000: {readers:?}"
    );
    assert!(!reader_ids.contains(&ME), "self should not be listed in ReadBy");

    // For a newer message (1759000000250), only member c3 (horizon 1759000000500) has read it.
    let Response::ReadBy { readers: partial } = world.ask(Request::ReadBy {
        conversation: grp2,
        message_id: "1759000000250".into(),
    }) else {
        panic!("expected Response::ReadBy for newer message");
    };
    assert_eq!(partial.len(), 1);
    assert_eq!(partial[0].person.id, "8:orgid:00000000-0000-4000-8000-0000000000c3");

    // 3. Live Seen update: send a message in Ana's 1:1 chat; initially not seen, then push a
    //    ThreadActivity/MemberConsumptionHorizonUpdate from Ana and verify `seen` flips to true live.
    let ana = key(CHAT_ANA);
    world.open(&ana, 3);
    let cid = "1760000999000654";
    world.send(&ana, cid, "Did you see the PR?");
    let sent = world.until("message sent to Ana", || {
        world.messages(&ana).into_iter().find(|m| m.client_id.as_deref() == Some(cid) && m.state == SendState::Sent)
    });
    assert!(!world.conversation(&ana).unwrap().seen, "not seen before peer reads it");

    let horizon_push = json!({
        "id": "1760001999999",
        "conversationid": CHAT_ANA,
        "conversationLink": format!("https://emea.ng.msg.teams.microsoft.com/v1/users/ME/conversations/{CHAT_ANA}"),
        "type": "Message",
        "messagetype": "ThreadActivity/MemberConsumptionHorizonUpdate",
        "contenttype": "text",
        "content": json!({
            "id": ANA,
            "consumptionhorizon": format!("{};1760001999999;{}", sent.id, sent.id)
        }).to_string(),
        "from": format!("https://emea.ng.msg.teams.microsoft.com/v1/users/ME/contacts/{ANA}"),
        "properties": {}
    });
    world.fake.push("NewMessage", horizon_push, false);
    let seen_row = world.until("Ana chat becomes seen live", || {
        world.conversation(&ana).filter(|row| row.seen)
    });
    assert!(seen_row.seen);
}

#[test]
fn shared_channels_are_distinguished_from_private_and_external_orgs_marked() {
    let world = World::start();
    world.ready();

    // Replace the teams/users/me payload with a team having standard (0), private (1),
    // same-org shared (2), and an external-org shared channel whose host team we are not a member of.
    let ext_tenant = "99999999-9999-4999-8999-999999999999";
    let custom = json!({
        "teams": [
            {
                "id": GENERAL,
                "displayName": "Platform",
                "isDeleted": false,
                "isArchived": false,
                "tenantId": HOME,
                "channels": [
                    {
                        "id": GENERAL,
                        "displayName": "General",
                        "isGeneral": true,
                        "isFavorite": true,
                        "isDeleted": false,
                        "channelType": 0,
                        "tenantId": HOME
                    },
                    {
                        "id": "19:platform0leads@thread.tacv2",
                        "displayName": "Leads",
                        "isGeneral": false,
                        "isFavorite": true,
                        "isDeleted": false,
                        "channelType": 1,
                        "tenantId": HOME
                    },
                    {
                        "id": "19:platform0shared@thread.tacv2",
                        "displayName": "Cross-Team Sync",
                        "isGeneral": false,
                        "isFavorite": true,
                        "isDeleted": false,
                        "channelType": 2,
                        "tenantId": HOME
                    }
                ]
            }
        ],
        "sharedChannels": [
            {
                "id": "19:partner0extshared@thread.tacv2",
                "displayName": "Vendor Launch",
                "parentTeamId": "19:partner0general@thread.tacv2",
                "parentTeamName": "Partner Engineering",
                "isGeneral": false,
                "isFavorite": true,
                "isDeleted": false,
                "channelType": 2,
                "tenantId": ext_tenant
            }
        ],
        "chats": []
    });
    *world.fake.teams_override.lock().unwrap() = Some(custom);
    // Trigger a fresh teams/users/me listing via trouter.message_loss.
    world.fake.socket.lock().unwrap().as_ref().unwrap().send("5:99+::{\"name\":\"trouter.message_loss\"}".to_owned()).unwrap();

    // Wait for the external shared channel to appear under its host team.
    let ext_row = world.until("external shared channel listed", || {
        world.conversation(&key("19:partner0extshared@thread.tacv2"))
    });
    assert!(ext_row.shared, "channelType 2 must set shared=true");
    assert!(!ext_row.private, "shared channel must not be marked private (lock)");
    assert_eq!(ext_row.mark, Some(protocol::Mark::External), "cross-tenant shared channel must be marked External");
    assert_eq!(ext_row.space.as_deref(), Some("19:partner0general@thread.tacv2"));

    // Standard, private, and same-org shared channels in Platform.
    let std_row = world.conversation(&key(GENERAL)).unwrap();
    assert!(!std_row.private && !std_row.shared && std_row.mark.is_none());

    let priv_row = world.conversation(&key("19:platform0leads@thread.tacv2")).unwrap();
    assert!(priv_row.private && !priv_row.shared && priv_row.mark.is_none());

    let same_org_shared = world.conversation(&key("19:platform0shared@thread.tacv2")).unwrap();
    assert!(same_org_shared.shared, "same-org channelType 2 must set shared=true");
    assert!(!same_org_shared.private, "same-org shared channel must not set private=true");
    assert_eq!(same_org_shared.mark, None, "same-org shared channel should not be marked External");
}

#[test]
fn channels_can_be_shown_hidden_and_pinned_with_filing_updates() {
    let world = World::start();
    world.ready();

    // 1. All channels of Platform (including hidden `Hidden one`) are listed, with hidden flagged opted_out.
    let deploys = key(DEPLOYS);
    let hidden = key("19:platform0hidden@thread.tacv2");
    assert!(!world.conversation(&deploys).unwrap().opted_out);
    assert!(world.conversation(&hidden).unwrap().opted_out);
    assert_eq!(world.conversation(&deploys).unwrap().pin, None);

    // 2. Pin Deploys channel -> PUT properties?name=pinned and Filing::pin updated.
    assert_eq!(
        world.ask(Request::File {
            conversation: deploys.clone(),
            pinned: Some(true),
            archived: None,
            folder_add: None,
            folder_remove: None,
        }),
        Response::Ok
    );
    assert!(
        world
            .fake
            .calls("PUT", &format!("/{DEPLOYS}/properties"))
            .iter()
            .any(|c| c.query == "name=pinned" && c.json()["pinned"] == "true"),
        "expected PUT pinned=true for Deploys channel"
    );
    assert_eq!(world.conversation(&deploys).unwrap().pin, Some(0));

    // 3. Unpin Deploys channel -> PUT properties?name=pinned=false and Filing::pin cleared.
    assert_eq!(
        world.ask(Request::File {
            conversation: deploys.clone(),
            pinned: Some(false),
            archived: None,
            folder_add: None,
            folder_remove: None,
        }),
        Response::Ok
    );
    assert_eq!(world.conversation(&deploys).unwrap().pin, None);

    // 4. Hide Deploys channel (`archived: Some(true)`) -> PUT channelSettings isFavorite=false, opted_out=true.
    assert_eq!(
        world.ask(Request::File {
            conversation: deploys.clone(),
            pinned: None,
            archived: Some(true),
            folder_add: None,
            folder_remove: None,
        }),
        Response::Ok
    );
    assert!(
        world
            .fake
            .calls("PUT", &format!("/{DEPLOYS}/properties"))
            .iter()
            .any(|c| c.query == "name=channelSettings" && c.json()["channelSettings"]["isFavorite"] == false),
        "expected PUT channelSettings isFavorite=false when hiding channel"
    );
    assert!(world.conversation(&deploys).unwrap().opted_out, "hidden channel should have opted_out=true");

    // 5. Show Hidden one (`archived: Some(false)`) -> PUT channelSettings isFavorite=true, opted_out=false.
    assert_eq!(
        world.ask(Request::File {
            conversation: hidden.clone(),
            pinned: None,
            archived: Some(false),
            folder_add: None,
            folder_remove: None,
        }),
        Response::Ok
    );
    assert!(
        world
            .fake
            .calls("PUT", &format!("/19:platform0hidden@thread.tacv2/properties"))
            .iter()
            .any(|c| c.query == "name=channelSettings" && c.json()["channelSettings"]["isFavorite"] == true),
        "expected PUT channelSettings isFavorite=true when showing channel"
    );
    assert!(!world.conversation(&hidden).unwrap().opted_out, "shown channel should have opted_out=false");
}

#[test]
fn gcc_high_session_mints_sovereign_audiences_and_uses_sovereign_origin() {
    let world = World::start_with_cloud(Some("gcc_high"));
    world.ready();

    let calls = world.fake.calls.lock().unwrap().clone();
    let token_calls: Vec<&Call> = calls.iter().filter(|c| c.path.ends_with("/oauth2/v2.0/token")).collect();
    assert!(!token_calls.is_empty());
    let scopes: Vec<String> = token_calls
        .iter()
        .filter_map(|c| form(&c.body).remove("scope"))
        .collect();
    assert!(scopes.iter().any(|s| s.starts_with("https://gov.teams.microsoft.us/.default")));
    assert!(scopes.iter().any(|s| s.starts_with("https://chatsvcagg.gov.teams.microsoft.us/.default")));
    assert!(
        !scopes.iter().any(|s| s.contains(".com") || s.contains("skype") || s.contains("teams.microsoft.cn")),
        "GCC High session must never mint worldwide or Skype audiences: {scopes:?}"
    );

    let list_call = world.fake.calls("GET", "/api/csa/api/v1/teams/users/me").pop().unwrap();
    assert_eq!(list_call.headers.get("origin").map(String::as_str), Some("https://gov.teams.microsoft.us"));
    assert_eq!(list_call.headers.get("referer").map(String::as_str), Some("https://gov.teams.microsoft.us/"));

    let Response::ConversationInfo { info } = world.ask(Request::ConversationInfo { conversation: key(GENERAL) }) else {
        panic!("no info");
    };
    assert!(info.link.starts_with("https://gov.teams.microsoft.us/l/channel/"), "{}", info.link);
}

#[test]
fn voice_messages_and_video_clips_can_be_played_and_recorded() {
    let world = World::start();
    world.ready();
    let ana = key(CHAT_ANA);
    world.open(&ana, 3);

    // 1. Teams advertises voice notes, beside the member-scoped file uploads main already has.
    let status = world.account(HOME);
    assert!(status.can.voice_notes, "Teams must advertise voice_notes");
    assert_eq!(status.can.max_file_bytes, 250 * 1024 * 1024, "file uploads stay on");

    // 2. Receive voice message, video clip, and unhosted fallback fixtures.
    let fixtures = world.fake.fixture("clips").expect("clips fixture");
    for kind in ["voice", "video", "unhosted_voice"] {
        world.fake.push("NewMessage", fixtures[kind].clone(), false);
    }
    world.until("all three clip fixtures", || {
        let msgs = world.messages(&ana);
        ["1760000840001", "1760000840002", "1760000840003"]
            .iter()
            .all(|id| msgs.iter().any(|m| m.id == *id))
            .then_some(())
    });

    let voice = world.message(&ana, "1760000840001").unwrap();
    assert_eq!(voice.attachments.len(), 1);
    assert_eq!(voice.attachments[0].file.kind, MediaKind::Audio);
    assert_eq!(voice.attachments[0].duration, 12);
    assert_eq!(voice.attachments[0].waveform, vec![5, 18, 29, 12]);
    let voice_id = voice.attachments[0].file.id.clone();
    let fetched_voice = world.until("voice message audio to be fetched", || {
        match world.ask(Request::Fetch { retry: false, size: None, account: ana.account(), ids: vec![voice_id.clone()], span: None }) {
            Response::Media { files } => files.into_iter().find(|f| f.id == voice_id && f.path.is_some()),
            _ => None,
        }
    });
    assert_eq!(std::fs::read(fetched_voice.path.as_deref().unwrap()).unwrap(), b"OggSfake-voice-bytes");

    let video = world.message(&ana, "1760000840002").unwrap();
    assert_eq!(video.attachments.len(), 1);
    assert_eq!(video.attachments[0].file.kind, MediaKind::Video);
    assert_eq!(video.attachments[0].duration, 25);
    assert_eq!(video.attachments[0].file.width, 640);
    assert_eq!(video.attachments[0].file.height, 360);
    let thumb = video.attachments[0].thumb.as_ref().expect("video clip thumbnail");
    assert_eq!(thumb.kind, MediaKind::Image);
    let video_id = video.attachments[0].file.id.clone();
    let fetched_video = world.until("video clip to be fetched", || {
        match world.ask(Request::Fetch { retry: false, size: None, account: ana.account(), ids: vec![video_id.clone()], span: None }) {
            Response::Media { files } => files.into_iter().find(|f| f.id == video_id && f.path.is_some()),
            _ => None,
        }
    });
    assert_eq!(std::fs::read(fetched_video.path.as_deref().unwrap()).unwrap(), b"\x00\x00\x00\x18ftypmp42video");

    let unhosted = world.message(&ana, "1760000840003").unwrap();
    assert!(unhosted.attachments.is_empty());
    assert_eq!(unhosted.text, "Voice message", "unhosted clip must not say Card");

    // 3. Send a recorded voice note: accepted even though max_file_bytes == 0.
    let clip_path = std::env::temp_dir().join(format!("tiny-teams-voice-{}.opus", std::process::id()));
    std::fs::write(&clip_path, b"OggSrecorded-voice-note").unwrap();
    let send_voice = Request::Send {
        conversation: ana.clone(),
        client_id: "1760000999000672".to_owned(),
        text: String::new(),
        reply_to: None,
        with: protocol::Outgoing {
            files: vec![protocol::OutgoingFile {
                alt: String::new(),
                path: clip_path.to_string_lossy().into_owned(),
                name: "voice-note.opus".to_owned(),
                spoiler: false,
                as_file: false,
                original: false,
                view_once: false,
                media: None,
            }],
            voice: Some(protocol::VoiceNote { duration: 4_600, waveform: vec![10, 20, 30] }),
            ..protocol::Outgoing::default()
        },
    };
    assert!(matches!(world.ask(send_voice), Response::Sent { .. }));
    let sent_voice = world.until("sent voice note", || {
        world
            .messages(&ana)
            .into_iter()
            .find(|m| m.client_id.as_deref() == Some("1760000999000672") && m.state == SendState::Sent)
    });
    assert_eq!(sent_voice.attachments.len(), 1);
    assert_eq!(sent_voice.attachments[0].file.kind, MediaKind::Audio);
    assert_eq!(sent_voice.attachments[0].duration, 5);
    assert!(!world.fake.calls("POST", "/ams/v1/objects").is_empty());
    assert!(!world.fake.calls("PUT", "/ams/v1/objects/0-weu-d1-sentvoice/content/audio").is_empty());
    let posted = world
        .fake
        .calls("POST", &format!("/chat/v1/users/ME/conversations/{CHAT_ANA}/messages"))
        .into_iter()
        .find(|c| c.json()["clientmessageid"] == "1760000999000672")
        .expect("voice message POST");
    assert_eq!(posted.json()["messagetype"].as_str(), Some("RichText/Media_AudioMsg"));
    assert!(posted.json()["content"].as_str().unwrap_or("").contains("type=\"Audio.1\""));
    assert_eq!(posted.json()["properties"]["amsreferences"][0].as_str(), Some("0-weu-d1-sentvoice"));

    // A voice send of a document is refused before AMS, and is not posted as an audio clip.
    let ams_posts = world.fake.calls("POST", "/ams/v1/objects").len();
    for (client_id, name) in [("1760000999000674", "notes.txt"), ("1760000999000675", "brief.pdf")] {
        let refused = world.ask(Request::Send {
            conversation: ana.clone(),
            client_id: client_id.to_owned(),
            text: String::new(),
            reply_to: None,
            with: protocol::Outgoing {
                files: vec![protocol::OutgoingFile {
                    alt: String::new(),
                    path: clip_path.to_string_lossy().into_owned(),
                    name: name.to_owned(),
                    spoiler: false,
                    as_file: false,
                    original: false,
                    view_once: false,
                    media: None,
                }],
                voice: Some(protocol::VoiceNote { duration: 4_600, waveform: vec![10, 20, 30] }),
                ..protocol::Outgoing::default()
            },
        });
        assert!(
            matches!(&refused, Response::Error { detail, .. } if detail == &format!("{name} is not an audio or video clip.")),
            "{name}: {refused:?}"
        );
        let posted = world
            .fake
            .calls("POST", &format!("/chat/v1/users/ME/conversations/{CHAT_ANA}/messages"))
            .into_iter()
            .any(|call| call.json()["clientmessageid"] == client_id);
        assert!(!posted, "{name} was posted");
    }
    assert_eq!(world.fake.calls("POST", "/ams/v1/objects").len(), ams_posts);

    // 4. An ordinary file is not a clip: it goes the member-scoped upload way, not refused.
    let plain_file = Request::Send {
        conversation: ana.clone(),
        client_id: "1760000999000673".to_owned(),
        text: String::new(),
        reply_to: None,
        with: protocol::Outgoing {
            files: vec![protocol::OutgoingFile {
                alt: String::new(),
                path: clip_path.to_string_lossy().into_owned(),
                name: "notes.txt".to_owned(),
                spoiler: false,
                as_file: false,
                original: false,
                view_once: false,
                media: None,
            }],
            ..protocol::Outgoing::default()
        },
    };
    let sent = world.ask(plain_file);
    assert!(!matches!(sent, Response::Error { .. }), "{sent:?}");
    let _ = std::fs::remove_file(&clip_path);
}

#[test]
fn gif_search_and_stickers_work_in_catalog_and_send() {
    let world = World::start();
    world.ready();
    let ana = key(CHAT_ANA);
    world.open(&ana, 3);

    // 1. Commercial Teams advertises both GIFs and stickers.
    let status = world.account(HOME);
    assert!(status.can.gifs, "Teams should advertise GIF picker");
    assert!(status.can.stickers, "Teams should advertise Stickers picker");

    // 2. Trending GIFs and searched GIFs come from Teams' middle-tier Giphy proxy.
    let Response::Catalog { items: trending, cursor } = world.ask(Request::Catalog { refresh: false,
        account: ana.account(),
        kind: protocol::CatalogKind::Gifs,
        space: None,
        query: String::new(),
        cursor: None,
    }) else {
        panic!("expected Response::Catalog for trending GIFs");
    };
    assert_eq!(trending.len(), 2);
    assert_eq!(trending[0].pack, "Trending");
    assert!(cursor.is_some());

    let Response::Catalog { items: searched, .. } = world.ask(Request::Catalog { refresh: false,
        account: ana.account(),
        kind: protocol::CatalogKind::Gifs,
        space: None,
        query: "rocket".to_owned(),
        cursor: None,
    }) else {
        panic!("expected Response::Catalog for GIF search");
    };
    assert_eq!(searched.len(), 1);
    assert_eq!(searched[0].name, "Ship It Rocket");
    let chosen_gif = searched[0].id.clone();

    // 3. Picking a GIF posts Teams' Giphy HTML img and produces a GIF attachment.
    assert!(matches!(
        world.ask(Request::Send {
            conversation: ana.clone(),
            client_id: "1760000999000623".to_owned(),
            text: String::new(),
            reply_to: None,
            with: protocol::Outgoing {
                pick: Some(protocol::Pick { kind: protocol::CatalogKind::Gifs, id: chosen_gif.clone() }),
                ..protocol::Outgoing::default()
            },
        }),
        Response::Sent { .. }
    ));
    let sent_gif = world.until("sent GIF message", || {
        world
            .messages(&ana)
            .into_iter()
            .find(|m| m.client_id.as_deref() == Some("1760000999000623") && m.state == SendState::Sent)
    });
    assert_eq!(sent_gif.attachments.len(), 1);
    assert_eq!(sent_gif.attachments[0].file.kind, MediaKind::Gif);
    let gif_post = world
        .fake
        .calls("POST", &format!("/chat/v1/users/ME/conversations/{CHAT_ANA}/messages"))
        .into_iter()
        .find(|c| c.json()["clientmessageid"] == "1760000999000623")
        .expect("GIF POST");
    let gif_html = gif_post.json()["content"].as_str().unwrap_or("").to_owned();
    assert!(gif_html.contains("http://schema.skype.com/Giphy"), "{gif_html}");
    assert!(gif_html.contains(&chosen_gif), "{gif_html}");

    // 4. Sticker & meme packs are listed, filtered by query, and sent as Sticker markup.
    let Response::Catalog { items: stickers, .. } = world.ask(Request::Catalog { refresh: false,
        account: ana.account(),
        kind: protocol::CatalogKind::Stickers,
        space: None,
        query: "meme".to_owned(),
        cursor: None,
    }) else {
        panic!("expected Response::Catalog for stickers");
    };
    assert_eq!(stickers.len(), 1);
    assert_eq!(stickers[0].pack, "Memes");
    assert_eq!(stickers[0].name, "LGTM Ship It");
    let chosen_sticker = stickers[0].id.clone();

    assert!(matches!(
        world.ask(Request::Send {
            conversation: ana.clone(),
            client_id: "1760000999000624".to_owned(),
            text: String::new(),
            reply_to: None,
            with: protocol::Outgoing {
                pick: Some(protocol::Pick { kind: protocol::CatalogKind::Stickers, id: chosen_sticker.clone() }),
                ..protocol::Outgoing::default()
            },
        }),
        Response::Sent { .. }
    ));
    let sent_sticker = world.until("sent sticker message", || {
        world
            .messages(&ana)
            .into_iter()
            .find(|m| m.client_id.as_deref() == Some("1760000999000624") && m.state == SendState::Sent)
    });
    assert_eq!(sent_sticker.attachments.len(), 1);
    assert!(sent_sticker.attachments[0].sticker);
    let sticker_post = world
        .fake
        .calls("POST", &format!("/chat/v1/users/ME/conversations/{CHAT_ANA}/messages"))
        .into_iter()
        .find(|c| c.json()["clientmessageid"] == "1760000999000624")
        .expect("Sticker POST");
    assert!(sticker_post.json()["content"].as_str().unwrap_or("").contains("http://schema.skype.com/Sticker"));

    // 5. GCC High cloud does not enable external Giphy while keeping Teams-hosted stickers.
    let gov = World::start_with_cloud(Some("gcc_high"));
    gov.ready();
    let gov_status = gov.account(HOME);
    assert!(!gov_status.can.gifs, "GCC High must not advertise worldwide Giphy");
    assert!(gov_status.can.stickers, "GCC High keeps Teams-hosted stickers");
}

#[test]
fn translate_message_returns_ephemeral_translation_without_mutating_store() {
    let world = World::start();
    world.ready();
    let ana = key(CHAT_ANA);
    world.open(&ana, 3);

    // 1. Teams advertises message translation.
    assert!(world.account(HOME).can.translate);

    // 2. Receive a Spanish message.
    let inbound = message(CHAT_ANA, None, 1_760_000_850_001, ANA, "Ana Ruiz", "<p>¡Buenos días equipo!</p>");
    world.fake.push("NewMessage", inbound, false);
    let orig = world.until("Spanish message arrives", || world.message(&ana, "1760000850001"));
    assert_eq!(orig.text, "¡Buenos días equipo!");

    // 3. Translate into English on demand.
    let Response::Translated { translation, .. } = world.ask(Request::Translate {
        conversation: ana.clone(),
        message_id: "1760000850001".to_owned(),
        to: "en".to_owned(),
    }) else {
        panic!("expected Response::Translated");
    };
    assert_eq!(translation.text, "Good morning team!");
    assert_eq!(translation.source_lang.as_deref(), Some("es"));

    // 4. Stored message in SQLite is completely unchanged (ephemeral translation).
    let after = world.message(&ana, "1760000850001").unwrap();
    assert_eq!(after.text, "¡Buenos días equipo!");

    // 5. Configuring `translate_lang` in settings drives empty `to` requests, and invalid tags are refused.
    assert!(matches!(
        world.ask(Request::Set {
            scope: protocol::settings::GLOBAL.to_owned(),
            key: protocol::settings::TRANSLATE_LANG.to_owned(),
            value: Some("fr".to_owned()),
        }),
        Response::Ok
    ));
    assert!(matches!(
        world.ask(Request::Set {
            scope: protocol::settings::GLOBAL.to_owned(),
            key: protocol::settings::TRANSLATE_LANG.to_owned(),
            value: Some("not a tag!!".to_owned()),
        }),
        Response::Error { .. }
    ));
    let Response::Translated { translation: fr, .. } = world.ask(Request::Translate {
        conversation: ana.clone(),
        message_id: "1760000850001".to_owned(),
        to: String::new(),
    }) else {
        panic!("expected Response::Translated with stored target language");
    };
    assert!(fr.text.starts_with("Bonjour"), "{}", fr.text);
}

#[test]
fn channel_and_chat_tabs_are_listed_and_tab_added_activity_is_readable() {
    let world = World::start();
    world.ready();
    let general = key(GENERAL);
    world.open(&general, 1);

    // 1. Channel info lists Files, Planner, and Website tabs with validated external URLs.
    let Response::ConversationInfo { info } = world.ask(Request::ConversationInfo { conversation: general.clone() }) else {
        panic!("expected Response::ConversationInfo");
    };
    assert_eq!(info.tabs.len(), 3, "{:?}", info.tabs);
    assert_eq!((info.tabs[0].name.as_str(), info.tabs[0].kind.as_str()), ("Files", "files"));
    assert!(info.tabs[0].web_url.starts_with("https://contoso.sharepoint.com/"));
    assert_eq!((info.tabs[1].name.as_str(), info.tabs[1].app.as_str(), info.tabs[1].kind.as_str()), ("Sprint Board", "Planner", "planner"));
    assert_eq!((info.tabs[2].name.as_str(), info.tabs[2].kind.as_str()), ("Runbook", "website"));
    assert_eq!(info.tabs[2].web_url, "https://docs.contoso.example/runbook");

    // 2. "New tab added" ThreadActivity arrives as a readable system message naming the tab.
    let mut tab_event = message(
        GENERAL,
        None,
        1_760_000_860_001,
        ANA,
        "Ana Ruiz",
        "<addtab><initiator>8:orgid:00000000-0000-4000-8000-0000000000a1</initiator><tabName>Sprint Board</tabName></addtab>",
    );
    tab_event["messagetype"] = json!("ThreadActivity/AddTab");
    world.fake.push("NewMessage", tab_event, false);
    let added = world.until("tab added system message", || world.message(&general, "1760000860001"));
    assert_eq!(added.kind, MessageKind::System);
    assert!(added.text.contains("Sprint Board"), "{}", added.text);
    assert!(!added.text.contains("Card"), "{}", added.text);
}

/// Calendar rows relative to the view's `startDateTime`, kept on the machine's local today.
fn calendar_view(query: &str) -> Value {
    let start_raw = query.split('&').find_map(|pair| pair.strip_prefix("startDateTime=")).map(unescape).unwrap_or_default();
    let anchor = unix_of_iso(&start_raw);
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|since| since.as_secs() as i64).unwrap_or(anchor);
    let hour = anchor.rem_euclid(86_400) / 3600;
    let (early, late) = if hour <= 20 { (60_i64, 180) } else { (-180, -60) };
    let mut first = anchor + early * 60;
    let mut second = anchor + late * 60;
    if !same_local_day(first, now) || !same_local_day(second, now) {
        let (early, late) = if hour <= 20 { (-180_i64, -60) } else { (60, 180) };
        first = anchor + early * 60;
        second = anchor + late * 60;
    }
    if !same_local_day(first, now) || !same_local_day(second, now) {
        let step = if local_hour(now) >= 22 { -1 } else { 1 };
        first = now + step * 20 * 60;
        second = now + step * 50 * 60;
    }
    if first > second {
        std::mem::swap(&mut first, &mut second);
    }
    let middle = first + (second - first) / 2;
    let thread = "19:meeting_NzQ2YjE@thread.v2";
    json!({
        "value": [
            {
                "id": "AAMkAGI2/stand=up",
                "subject": "Standup",
                "start": {"dateTime": iso_utc(first), "timeZone": "UTC"},
                "end": {"dateTime": iso_utc(first + 1800), "timeZone": "UTC"},
                "organizer": {"emailAddress": {"name": "Ada Lovelace"}},
                "onlineMeeting": {"joinUrl": format!("https://teams.microsoft.com/l/meetup-join/{thread}/0")},
                "responseStatus": {"response": "notResponded"}
            },
            {
                "id": "bad-link",
                "subject": "Bad link",
                "start": iso_utc(middle),
                "end": iso_utc(middle + 1800),
                "joinUrl": "javascript:alert(1)"
            },
            {
                "id": "design-review",
                "title": "Design review",
                "start": second,
                "end": second + 1800,
                "joinWebUrl": "https://teams.microsoft.com/l/meetup-join/19:meeting_design@thread.v2/0",
                "organizerName": "Grace Hopper"
            }
        ]
    })
}

fn unix_of_iso(iso: &str) -> i64 {
    let number = |range: std::ops::Range<usize>| iso.get(range).and_then(|part| part.parse::<i64>().ok());
    let (Some(year), Some(month), Some(day)) = (number(0..4), number(5..7), number(8..10)) else {
        return 0;
    };
    let (Some(hour), Some(minute), Some(second)) = (number(11..13), number(14..16), number(17..19)) else {
        return 0;
    };
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let of_era = year.rem_euclid(400);
    let of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let days = era * 146_097 + of_era * 365 + of_era / 4 - of_era / 100 + of_year - 719_468;
    days * 86_400 + hour * 3600 + minute * 60 + second
}

fn iso_utc(unix_secs: i64) -> String {
    let days = unix_secs.div_euclid(86_400) + 719_468;
    let secs = unix_secs.rem_euclid(86_400);
    let era = days.div_euclid(146_097);
    let doe = days.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    let hour = secs / 3600;
    let minute = (secs % 3600) / 60;
    let second = secs % 60;
    format!("{year:04}-{m:02}-{d:02}T{hour:02}:{minute:02}:{second:02}.000Z")
}

fn same_local_day(a: i64, b: i64) -> bool {
    match (local_yday(a), local_yday(b)) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

fn local_hour(unix: i64) -> i64 {
    unsafe {
        let mut local: libc::tm = std::mem::zeroed();
        let unix = unix as libc::time_t;
        #[cfg(unix)]
        libc::localtime_r(&unix, &mut local);
        #[cfg(windows)]
        if libc::localtime_s(&mut local, &unix) != 0 {
            return 0;
        }
        local.tm_hour as i64
    }
}

fn local_yday(unix: i64) -> Option<(i32, i32)> {
    unsafe {
        let mut local: libc::tm = std::mem::zeroed();
        let unix = unix as libc::time_t;
        #[cfg(unix)]
        libc::localtime_r(&unix, &mut local);
        #[cfg(windows)]
        if libc::localtime_s(&mut local, &unix) != 0 {
            return None;
        }
        Some((local.tm_year, local.tm_yday))
    }
}

#[test]
fn todays_meetings_are_soonest_first_with_join_and_rsvp() {
    let world = World::start();
    world.ready();
    let account = key(HOME).account();
    let Response::Meetings { events } = world.ask(Request::Meetings { account: account.clone() }) else {
        panic!("expected today's meetings");
    };
    assert_eq!(events.iter().map(|event| event.title.as_str()).collect::<Vec<_>>(), ["Standup", "Bad link", "Design review"]);
    assert!(events.windows(2).all(|pair| pair[0].start <= pair[1].start));
    assert!(events.iter().all(|event| !event.join_url.to_ascii_lowercase().contains("javascript")));
    assert!(events.iter().all(|event| event.join_url.is_empty() || event.join_url.starts_with("https://")));
    let standup = events.iter().find(|event| event.title == "Standup").unwrap();
    assert_eq!(standup.conversation, "19:meeting_NzQ2YjE@thread.v2");
    assert!(standup.join_url.contains("meetup-join"), "{}", standup.join_url);
    assert_eq!(standup.organizer, "Ada Lovelace");
    assert!(standup.id.contains('=') && standup.id.contains('/'));
    assert!(events.iter().find(|event| event.title == "Bad link").unwrap().join_url.is_empty());

    let Response::ConversationInfo { info } = world.ask(Request::ConversationInfo { conversation: key("19:meeting_NzQ2YjE@thread.v2") }) else {
        panic!("expected the meeting chat's info");
    };
    let meeting = info.meeting.expect("the calendar row is attached to the meeting chat");
    assert_eq!(meeting.title, "Standup");
    assert!(meeting.join_url.starts_with("https://"));
    assert!(meeting.start > 0);

    let id = standup.id.clone();
    assert!(matches!(
        world.ask(Request::MeetingRsvp { account: account.clone(), id: id.clone(), response: MeetingResponse::Accepted, propose: None }),
        Response::Ok
    ));
    assert!(!world.fake.calls("POST", "/accept").is_empty(), "accept is posted");
    assert!(matches!(
        world.ask(Request::MeetingRsvp {
            account: account.clone(),
            id: id.clone(),
            response: MeetingResponse::Tentative,
            propose: Some(standup.start + 15 * 60),
        }),
        Response::Ok
    ));
    let proposed = world.fake.calls("POST", "/tentativelyAccept");
    assert_eq!(proposed.len(), 1);
    assert_eq!(proposed[0].json()["sendResponse"], true);
    assert!(proposed[0].json()["proposedNewTime"]["start"]["dateTime"].as_str().unwrap_or("").contains('T'));
    assert_eq!(proposed[0].json()["proposedNewTime"]["start"]["timeZone"], "UTC");
    assert!(matches!(
        world.ask(Request::MeetingRsvp { account, id, response: MeetingResponse::Declined, propose: None }),
        Response::Ok
    ));
    assert_eq!(world.fake.calls("POST", "/decline").len(), 1);
}


