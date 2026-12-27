//! Runs the real chatd against a local fake of a self-hosted Fluxer instance and asks it, over
//! its own socket, what the shell would ask.
//!
//! The fake answers discovery, the REST API and the gateway on one port, with invented people,
//! and records what it was sent. Nothing here reaches a real instance, the keychain, the real
//! support directory or the user's browser.

use protocol::{
    read_frame, write_frame, Call as LiveCall, ChatStream, Conversation, ConversationKind, Key, Link, Message, Network, Notify, Outgoing, OutgoingFile, Page,
    Request, Response, SendState, SignInInput, SignInProblem, SignInStep, Watching,
};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Mutex};
use std::thread::sleep;
use std::time::{Duration, Instant};

#[path = "support/mediad.rs"]
mod test_mediad;

const SESSION: &str = "flx_sessiontoken0123456789";
const ME: &str = "100";
const BOB: &str = "200";
const GUILD: &str = "10";
const TOWN: &str = "11";
const LOUNGE: &str = "12";
const DM: &str = "20";

#[derive(Clone, Debug)]
struct Call {
    method: String,
    path: String,
    session: String,
    body: Vec<u8>,
}

impl Call {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }
}

struct Fake {
    port: u16,
    calls: Mutex<Vec<Call>>,
    sockets: Mutex<Vec<Sender<String>>>,
    /// What clients sent the gateway.
    frames: Mutex<Vec<Value>>,
    /// Voice rooms opened: the path and the query of each.
    rooms: Mutex<Vec<String>>,
    /// The user confirmed the code in the browser.
    confirmed: AtomicBool,
    /// The instance no longer knows the session.
    ended: AtomicBool,
}

fn person(id: &str, username: &str, name: &str) -> Value {
    json!({"id": id, "username": username, "discriminator": "0000", "global_name": name, "avatar": null, "flags": 0})
}

fn message(id: &str, channel: &str, author: Value, content: &str) -> Value {
    json!({"id": id, "channel_id": channel, "type": 0, "author": author, "content": content, "timestamp": "2026-12-01T10:00:00.000Z",
           "edited_timestamp": null, "mention_everyone": false, "mentions": [], "mention_roles": [], "attachments": [], "embeds": [], "pinned": false, "flags": 0})
}

fn thread(id: &str, name: &str, archived: bool) -> Value {
    json!({"id": id, "guild_id": GUILD, "parent_id": TOWN, "type": 11, "name": name, "owner_id": ME, "last_message_id": null, "message_count": 3,
           "thread_metadata": {"archived": archived, "locked": false, "auto_archive_duration": 1440, "archive_timestamp": "2026-12-01T10:00:00.000Z"}})
}

fn voice(user: Value, channel: Value, connection: &str) -> Value {
    json!({"guild_id": GUILD, "channel_id": channel, "user_id": user["id"], "connection_id": connection, "session_id": if user["id"] == ME { "gw-1" } else { "s" }, "mute": false, "deaf": false,
           "self_mute": false, "self_deaf": false, "self_video": false, "self_stream": false, "suppress": false, "member": {"user": user, "nick": null, "roles": []}})
}

impl Fake {
    fn start() -> Arc<Fake> {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let fake = Arc::new(Fake {
            port: listener.local_addr().unwrap().port(),
            calls: Mutex::default(),
            sockets: Mutex::default(),
            frames: Mutex::default(),
            rooms: Mutex::default(),
            confirmed: AtomicBool::new(false),
            ended: AtomicBool::new(false),
        });
        let serving = fake.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let fake = serving.clone();
                std::thread::spawn(move || fake.serve(stream));
            }
        });
        fake
    }

    fn base(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    fn serve(self: Arc<Self>, stream: TcpStream) {
        let mut buf = [0u8; 8192];
        for _ in 0..500 {
            let n = stream.peek(&mut buf).unwrap_or(0);
            if n == 0 {
                return;
            }
            if let Some(end) = buf[..n].windows(4).position(|window| window == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&buf[..end]).to_ascii_lowercase();
                return match (head.contains("upgrade: websocket"), head.starts_with("get /livekit")) {
                    (true, true) => self.room(stream),
                    (true, false) => self.gateway(stream),
                    _ => self.http(stream),
                };
            }
            sleep(Duration::from_millis(2));
        }
    }

    fn room(&self, stream: TcpStream) {
        let callback = |request: &tungstenite::handshake::server::Request, response: tungstenite::handshake::server::Response| {
            self.rooms.lock().unwrap().push(request.uri().to_string());
            Ok(response)
        };
        let _open = tungstenite::accept_hdr(stream, callback);
        sleep(Duration::from_secs(20));
    }

    fn http(&self, mut stream: TcpStream) {
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let mut parts = line.split_whitespace();
        let (method, path) = (parts.next().unwrap_or("").to_owned(), parts.next().unwrap_or("").to_owned());
        let (mut length, mut session, mut chunked) = (0usize, String::new(), false);
        loop {
            let mut header = String::new();
            reader.read_line(&mut header).unwrap();
            let Some((name, value)) = header.trim_end().split_once(':') else { break };
            match name.to_ascii_lowercase().as_str() {
                "content-length" => length = value.trim().parse().unwrap(),
                "transfer-encoding" => chunked = true,
                "authorization" => session = value.trim().to_owned(),
                _ => {}
            }
        }
        assert!(!chunked, "an instance behind a proxy wants a length");
        let mut body = vec![0u8; length];
        reader.read_exact(&mut body).unwrap();
        let call = Call { method, path, session, body };
        self.calls.lock().unwrap().push(call.clone());
        let (status, answer) = self.answer(&call);
        let body = if status == 204 { String::new() } else { answer.to_string() };
        let _ = write!(stream, "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
    }

    fn discovery(&self) -> Value {
        let base = self.base();
        json!({
            "endpoints": {"api": format!("{base}/api"), "api_public": format!("{base}/api"), "gateway": format!("ws://127.0.0.1:{}/gateway", self.port),
                          "media": format!("{base}/media"), "static_cdn": format!("{base}/static"), "webapp": base, "invite": format!("{base}/invite")},
            "features": {"self_hosted": true, "voice_enabled": true, "tag_style": "none"},
            "sso": {"enabled": true, "enforced": true, "display_name": "Harbor Entra"},
            "community": {"personal_notes_enabled": true},
            "limits": {"rules": [{"id": "default", "overrides": {"max_message_length": 3000, "max_attachments_per_message": 5}}]}
        })
    }

    fn answer(&self, call: &Call) -> (u16, Value) {
        let (path, _) = call.path.split_once('?').unwrap_or((&call.path, ""));
        if path == "/.well-known/fluxer" {
            return (200, self.discovery());
        }
        let Some(path) = path.strip_prefix("/api/v1/") else { return (404, json!({"code": "NOT_FOUND", "message": "No route"})) };
        let parts: Vec<&str> = path.split('/').collect();
        match (call.method.as_str(), parts.as_slice()) {
            ("POST", ["auth", "handoff", "initiate"]) => return (200, json!({"code": "ABCDEF-GHJKMN", "poll_secret": "poll-secret-1", "expires_at": "2099-01-01T00:00:00Z"})),
            ("POST", ["auth", "handoff", "ABCDEF-GHJKMN", "status"]) => {
                assert_eq!(call.json()["poll_secret"], "poll-secret-1");
                return if self.confirmed.load(Ordering::Relaxed) {
                    (200, json!({"status": "completed", "token": SESSION, "user_id": ME, "user": person(ME, "ada", "Ada Reyes")}))
                } else {
                    (200, json!({"status": "pending"}))
                };
            }
            ("DELETE", ["auth", "handoff", _]) => return (204, Value::Null),
            _ => {}
        }
        if call.session != SESSION || self.ended.load(Ordering::Relaxed) {
            return (401, json!({"code": "UNAUTHORIZED", "message": "Unauthorized"}));
        }
        match (call.method.as_str(), parts.as_slice()) {
            ("GET", ["channels", TOWN, "messages"]) => {
                let mut hello = message("1002", TOWN, person(BOB, "bob", "Bob Vale"), "hello <@100>");
                hello["mentions"] = json!([person(ME, "ada", "Ada Reyes")]);
                let (mine, first) = (message("1003", TOWN, person(ME, "ada", "Ada Reyes"), "mine, **bold**"), message("1001", TOWN, person(BOB, "bob", "Bob Vale"), "first"));
                (200, json!([mine, hello, first]))
            }
            ("GET", ["channels", _, "messages"]) => (200, json!([])),
            ("POST", ["channels", channel, "messages"]) => {
                let sent = call.json();
                if sent["content"] == "slow down" {
                    return (400, json!({"code": "MESSAGE_CONTENT_NOT_ALLOWED", "message": "This server does not allow that."}));
                }
                let mut answer = message("1010", channel, person(ME, "ada", "Ada Reyes"), sent["content"].as_str().unwrap_or("with files"));
                answer["nonce"] = sent["nonce"].clone();
                (200, answer)
            }
            ("PATCH", ["channels", channel, "messages", id]) => {
                let mut answer = message(id, channel, person(ME, "ada", "Ada Reyes"), call.json()["content"].as_str().unwrap_or_default());
                answer["edited_timestamp"] = json!("2026-12-01T10:05:00.000Z");
                (200, answer)
            }
            ("PATCH", ["users", "@me", "guilds", GUILD, "settings"]) => {
                let mut answer = json!({"guild_id": GUILD, "muted": false, "message_notifications": 3, "suppress_everyone": false, "suppress_roles": false, "channel_overrides": {}});
                for (name, value) in call.json().as_object().unwrap() {
                    answer[name] = value.clone();
                }
                (200, answer)
            }
            ("POST", ["channels", TOWN, "messages", "1001", "threads"]) => (200, thread("1001", "first", false)),
            ("GET", ["channels", TOWN, "threads", "search"]) if call.path.contains("archived=true") => (200, json!({"threads": [thread("901", "Old berth", true)], "members": [], "has_more": false, "total_results": 1})),
            ("PATCH", ["channels", "1001"]) => (200, thread("1001", "Moorings", false)),
            ("GET", ["invites", "harbor"]) => (200, json!({"code": "harbor", "type": 0, "guild": {"id": "77", "name": "Other place"}, "channel": {"id": "78", "name": "general", "type": 0}, "member_count": 9, "presence_count": 4})),
            ("GET", ["users", BOB, "profile"]) => (200, json!({"user": person(BOB, "bob", "Bob Vale"), "user_profile": {"bio": "Boats.", "pronouns": "they/them"}, "mutual_friends": [], "mutual_guilds": [{"id": GUILD, "nick": null}]})),
            ("POST" | "PUT" | "DELETE", _) => (204, Value::Null),
            _ => (404, json!({"code": "NOT_FOUND", "message": "No route"})),
        }
    }

    fn ready(&self) -> Value {
        json!({
            "session_id": "gw-1", "version": 1, "user": person(ME, "ada", "Ada Reyes"),
            "guilds": [{
                "id": GUILD, "properties": {"id": GUILD, "name": "Harbor Labs", "icon": null, "owner_id": ME, "features": []},
                "roles": [{"id": GUILD, "name": "@everyone", "permissions": "0", "position": 0}],
                "channels": [
                    {"id": "13", "type": 4, "guild_id": GUILD, "name": "Rooms", "position": 0, "permission_overwrites": []},
                    {"id": TOWN, "type": 0, "guild_id": GUILD, "name": "town-square", "position": 1, "parent_id": "13", "last_message_id": "1003", "permission_overwrites": []},
                    {"id": LOUNGE, "type": 2, "guild_id": GUILD, "name": "lounge", "position": 2, "parent_id": "13", "permission_overwrites": []}
                ],
                "emojis": [], "stickers": [], "members": [{"user": {"id": ME}, "nick": null, "roles": [], "joined_at": "2026-01-01T00:00:00.000Z"}],
                "member_count": 2, "online_count": 2, "presences": [], "voice_states": [], "joined_at": "2026-01-01T00:00:00.000Z"
            }],
            "private_channels": [{"id": DM, "type": 1, "recipients": [{"id": BOB}], "last_message_id": "900"}],
            "relationships": [{"id": BOB, "type": 1, "nickname": null}],
            "users": [person(ME, "ada", "Ada Reyes"), person(BOB, "bob", "Bob Vale")],
            "presences": [{"user": {"id": BOB}, "status": "idle"}], "sessions": [], "pinned_dms": [], "notes": {},
            "read_states": [{"id": TOWN, "mention_count": 1, "last_message_id": "1001", "last_pin_timestamp": null}],
            "user_settings": {"status": "online"}, "user_guild_settings": []
        })
    }

    fn gateway(&self, stream: TcpStream) {
        let Ok(mut socket) = tungstenite::accept(stream) else { return };
        let (send, receive) = channel::<String>();
        self.sockets.lock().unwrap().push(send);
        let _ = socket.send(tungstenite::Message::text(json!({"op": 10, "d": {"heartbeat_interval": 30_000}}).to_string()));
        let _ = socket.get_ref().set_read_timeout(Some(Duration::from_millis(20)));
        loop {
            while let Ok(frame) = receive.try_recv() {
                if socket.send(tungstenite::Message::text(frame)).is_err() {
                    return;
                }
            }
            let text = match socket.read() {
                Ok(tungstenite::Message::Text(text)) => text,
                Err(tungstenite::Error::Io(err)) if matches!(err.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => continue,
                Err(_) | Ok(tungstenite::Message::Close(_)) => return,
                Ok(_) => continue,
            };
            let asked: Value = serde_json::from_str(text.as_str()).unwrap();
            self.frames.lock().unwrap().push(asked.clone());
            match asked["op"].as_u64() {
                Some(1) => drop(socket.send(tungstenite::Message::text(json!({"op": 11}).to_string()))),
                Some(2) => drop(socket.send(tungstenite::Message::text(json!({"op": 0, "t": "READY", "s": 1, "d": self.ready()}).to_string()))),
                _ => {}
            }
        }
    }

    fn push(&self, event: &str, data: Value) {
        let frame = json!({"op": 0, "t": event, "s": 2, "d": data}).to_string();
        for socket in self.sockets.lock().unwrap().iter() {
            let _ = socket.send(frame.clone());
        }
    }

    /// The gateway turned something down.
    fn refuse(&self, code: &str) {
        let frame = json!({"op": 12, "d": {"code": code, "message": "no"}}).to_string();
        for socket in self.sockets.lock().unwrap().iter() {
            let _ = socket.send(frame.clone());
        }
    }

    fn frames(&self, op: u64) -> Vec<Value> {
        self.frames.lock().unwrap().iter().filter(|frame| frame["op"] == op).map(|frame| frame["d"].clone()).collect()
    }

    fn calls(&self, method: &str, path: &str) -> Vec<Call> {
        self.calls.lock().unwrap().iter().filter(|call| call.method == method && call.path == format!("/api/v1{path}")).cloned().collect()
    }
}

struct World {
    fake: Arc<Fake>,
    child: Child,
    dir: PathBuf,
}

impl World {
    fn start() -> World {
        let world = World::spawn(true);
        world.until("the account to connect", || world.account().filter(|account| account.link == Link::Connected));
        world.until("the channel", || world.conversation(TOWN));
        world
    }

    fn spawn(signed_in: bool) -> World {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let fake = Fake::start();
        let dir = std::env::temp_dir().join(format!("tinyclient-fx-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        // The browser is a script that writes down the page it was given.
        #[cfg(unix)]
        for name in ["xdg-open", "open"] {
            use std::os::unix::fs::PermissionsExt;
            let path = dir.join("bin").join(name);
            std::fs::write(&path, format!("#!/bin/sh\nprintf %s \"$1\" > '{}'\n", dir.join("page").display())).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let mut paths = vec![dir.join("bin")];
        paths.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()));
        let log = if std::env::var_os("TINYCLIENT_TEST_LOG").is_some() { Stdio::inherit() } else { Stdio::null() };
        let mut command = Command::new(std::env::var("CHATD_TEST_BIN").unwrap_or_else(|_| env!("CARGO_BIN_EXE_chatd").to_owned()));
        command
            .env("TINYCLIENT_DIR", &dir)
            .env("PATH", std::env::join_paths(paths).unwrap())
            .env("TINYCLIENT_MEDIAD", mediad())
            .env("TINYCLIENT_MEDIAD_AUDIO", "null")
            .env_remove("TINYCLIENT_SESSION_DISCORD")
            .env_remove("TINYCLIENT_SESSION_FLUXER")
            .stderr(log);
        if signed_in {
            command.env("TINYCLIENT_SESSION_FLUXER", json!({"url": fake.base(), "token": SESSION, "user_id": ME, "username": "ada", "name": "Ada Reyes"}).to_string());
        }
        let child = command.spawn().unwrap();
        let world = World { fake, child, dir };
        world.until("chatd's socket", || ChatStream::connect(&world.dir.join("chat.sock")).ok());
        world
    }

    fn ask(&self, request: Request) -> Response {
        let mut stream = ChatStream::connect(&self.dir.join("chat.sock")).unwrap();
        write_frame(&mut stream, &request).unwrap();
        read_frame(&mut stream).unwrap()
    }

    fn until<T>(&self, what: &str, mut look: impl FnMut() -> Option<T>) -> T {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(found) = look() {
                return found;
            }
            if Instant::now() > deadline {
                let asked: Vec<String> = self.fake.calls.lock().unwrap().iter().map(|call| format!("{} {}", call.method, call.path)).collect();
                panic!("waited 20s for {what}; asked: {asked:#?}; gateway: {:#?}", self.fake.frames.lock().unwrap());
            }
            sleep(Duration::from_millis(25));
        }
    }

    fn status(&self) -> (Option<protocol::AccountStatus>, Option<LiveCall>) {
        match self.ask(Request::Status) {
            Response::Status { accounts, call, .. } => (accounts.into_iter().find(|account| account.key.network == Network::Fluxer), call),
            other => panic!("{other:?}"),
        }
    }

    fn account(&self) -> Option<protocol::AccountStatus> {
        self.status().0
    }

    fn key(&self, id: &str) -> Key {
        let account = self.until("the account", || self.account()).key;
        Key { network: Network::Fluxer, account: account.account, id: id.to_owned() }
    }

    fn conversation(&self, id: &str) -> Option<Conversation> {
        match self.ask(Request::Conversation { conversation: self.key(id) }) {
            Response::Conversation { conversation } => Some(conversation),
            _ => None,
        }
    }

    fn message(&self, channel: &str, id: &str) -> Option<Message> {
        match self.ask(Request::Messages { conversation: self.key(channel), page: Page::Newest, limit: 100 }) {
            Response::Messages { messages, .. } => messages.into_iter().find(|message| message.id == id),
            _ => None,
        }
    }

    fn send(&self, client_id: &str, text: &str, with: Outgoing) {
        self.ask(Request::Send { conversation: self.key(TOWN), client_id: client_id.to_owned(), text: text.to_owned(), reply_to: None, with });
    }
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn mediad() -> PathBuf {
    static ENGINE: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    ENGINE.get_or_init(test_mediad::path).clone()
}

#[cfg(unix)]
#[test]
fn a_custom_instance_signs_in_through_its_own_page_in_the_browser() {
    let world = World::spawn(false);
    let answer = |input| match world.ask(Request::SignInAnswer { network: Network::Fluxer, input }) {
        Response::SignIn { step, .. } => step,
        other => panic!("{other:?}"),
    };
    let begun = world.ask(Request::SignInBegin { network: Network::Fluxer, account: None, server: None });
    assert!(matches!(begun, Response::SignIn { step: SignInStep::Server { problem: None }, .. }), "{begun:?}");
    let open = answer(SignInInput::Server { url: "http://chat.example.com".into() });
    assert!(matches!(open, SignInStep::Server { problem: Some(SignInProblem::UrlInvalid) }), "{open:?}");

    let step = answer(SignInInput::Server { url: world.fake.base() });
    let SignInStep::Browser { provider, waiting: true, problem: None, code, .. } = &step else { panic!("{step:?}") };
    assert_eq!((provider.as_str(), code.as_str()), ("Harbor Entra", "ABCDEF-GHJKMN"));
    let page = world.until("the browser", || std::fs::read_to_string(world.dir.join("page")).ok().filter(|page| !page.is_empty()));
    assert!(page.starts_with(&format!("{}/login?handoff=1&code=ABCDEF-GHJKMN&api=", world.fake.base())) && page.ends_with("&sso=1"), "{page}");
    assert!(!page.contains("poll-secret"), "the secret stays here");

    assert!(world.account().is_none());
    world.fake.confirmed.store(true, Ordering::Relaxed);
    let account = world.until("the account to connect", || world.account().filter(|account| account.link == Link::Connected));
    assert!(account.key.account.ends_with(&format!("-{ME}")) || account.key.account.contains(ME), "{:?}", account.key);
    let identify = world.fake.frames(2).remove(0);
    assert_eq!((&identify["token"], &identify["flags"]), (&json!(SESSION), &json!(22)));

    let log = std::fs::read_to_string(world.dir.join("logs").join("chatd.log")).unwrap_or_default();
    assert!(!log.contains(SESSION) && !log.contains("poll-secret-1") && !log.contains("ABCDEF-GHJKMN"), "nothing secret is logged");
}

#[cfg(unix)]
#[test]
fn closing_the_sheet_takes_the_code_back() {
    let world = World::spawn(false);
    world.ask(Request::SignInBegin { network: Network::Fluxer, account: None, server: None });
    world.ask(Request::SignInAnswer { network: Network::Fluxer, input: SignInInput::Server { url: world.fake.base() } });
    world.ask(Request::SignInCancel { network: Network::Fluxer });
    let taken = world.until("the code to be taken back", || world.fake.calls("DELETE", "/auth/handoff/ABCDEF-GHJKMN").pop());
    assert_eq!(taken.json()["poll_secret"], "poll-secret-1");
}

#[test]
fn servers_channels_and_history_read_as_they_do_in_fluxer() {
    let world = World::start();
    let spaces = match world.ask(Request::Spaces { network: Some(Network::Fluxer) }) {
        Response::Spaces { spaces } => spaces,
        other => panic!("{other:?}"),
    };
    assert_eq!(spaces.iter().map(|space| space.name.as_str()).collect::<Vec<_>>(), ["Harbor Labs"]);
    assert_eq!(world.conversation(TOWN).unwrap().title, "town-square");
    assert_eq!(world.conversation(DM).unwrap().title, "Bob Vale");
    assert_eq!(world.conversation(TOWN).unwrap().mentions, 1);

    let hello = world.until("the history", || world.message(TOWN, "1002"));
    assert_eq!((hello.text.as_str(), hello.sender.name.as_str(), hello.mentions_me), ("hello @Ada Reyes", "Bob Vale", true));
    let mine = world.message(TOWN, "1003").unwrap();
    assert!(mine.outgoing && mine.text == "mine, bold", "{mine:?}");

    // The name Bob has in this server comes after the page, asked for by his id.
    world.ask(Request::Watch(Watching { space: Some(world.key(GUILD)), conversation: Some(world.key(TOWN)), ..Watching::default() }));
    let asked = world.until("the question for members", || world.fake.frames(8).pop());
    assert_eq!(asked["user_ids"], json!([BOB]));
    world.fake.push("GUILD_MEMBERS_CHUNK", json!({"guild_id": GUILD, "chunk_index": 0, "chunk_count": 1, "members": [{"user": person(BOB, "bob", "Bob Vale"), "nick": "Harbormaster", "roles": []}]}));
    world.until("the name", || world.message(TOWN, "1002").filter(|message| message.sender.name == "Harbormaster"));

    // Live: a message, its edit, a reaction, and its end.
    let mut posted = message("1020", TOWN, person(BOB, "bob", "Bob Vale"), "live");
    posted["guild_id"] = json!(GUILD);
    world.fake.push("MESSAGE_CREATE", posted.clone());
    world.until("the live message", || world.message(TOWN, "1020"));
    posted["content"] = json!("live, edited");
    posted["edited_timestamp"] = json!("2026-12-01T10:01:00.000Z");
    world.fake.push("MESSAGE_UPDATE", posted);
    world.until("its edit", || world.message(TOWN, "1020").filter(|message| message.text == "live, edited" && message.edited));
    world.fake.push("MESSAGE_REACTION_ADD", json!({"channel_id": TOWN, "guild_id": GUILD, "message_id": "1020", "user_id": BOB, "emoji": {"id": null, "name": "\u{1F44D}"}}));
    world.until("its reaction", || world.message(TOWN, "1020").filter(|message| message.reactions.len() == 1 && message.reactions[0].count == 1));
    world.fake.push("MESSAGE_DELETE", json!({"channel_id": TOWN, "guild_id": GUILD, "id": "1020"}));
    world.until("its end", || world.message(TOWN, "1020").is_none().then_some(()));
}

#[test]
fn a_message_is_sent_edited_reacted_to_and_deleted() {
    let world = World::start();
    world.until("the history", || world.message(TOWN, "1003"));
    world.send("client-1", "hello there", Outgoing::default());
    let sent = world.until("the sent message", || world.message(TOWN, "1010"));
    assert_eq!((sent.text.as_str(), sent.outgoing), ("hello there", true));
    let body = world.fake.calls("POST", &format!("/channels/{TOWN}/messages"))[0].json();
    assert_eq!(body["content"], "hello there");
    assert!(body["nonce"].as_str().is_some_and(|nonce| !nonce.is_empty() && nonce.len() <= 32));

    // What the instance says of a message it does not take is what the user reads.
    world.send("client-2", "slow down", Outgoing::default());
    world.until("the refusal", || match world.ask(Request::Messages { conversation: world.key(TOWN), page: Page::Newest, limit: 100 }) {
        Response::Messages { messages, .. } => messages.into_iter().find(|message| matches!(&message.state, SendState::Failed { .. }) && message.text == "slow down"),
        _ => None,
    });

    let done = world.ask(Request::Edit { conversation: world.key(TOWN), message_id: "1010".into(), text: "hello again".into(), spans: Vec::new(), suppress_embeds: false, keep_attachments: None });
    assert!(!matches!(done, Response::Error { .. }), "{done:?}");
    world.until("the edit", || world.message(TOWN, "1010").filter(|message| message.text == "hello again"));
    world.ask(Request::React { conversation: world.key(TOWN), message_id: "1010".into(), emoji: "\u{1F44D}".into(), on: true, burst: false });
    world.until("the reaction", || world.fake.calls("PUT", &format!("/channels/{TOWN}/messages/1010/reactions/%F0%9F%91%8D/@me")).pop());
    world.ask(Request::Delete { conversation: world.key(TOWN), message_id: "1010".into(), scope: Default::default() });
    world.until("the deletion", || world.fake.calls("DELETE", &format!("/channels/{TOWN}/messages/1010")).pop());
    world.until("the message to go", || world.message(TOWN, "1010").is_none().then_some(()));
    assert!(world.fake.calls.lock().unwrap().iter().filter(|call| call.path.starts_with("/api/")).all(|call| call.session == SESSION));
}

#[test]
fn several_files_go_in_one_message() {
    let world = World::start();
    // Not in chatd's own folder: nothing in there is sent.
    let place = world.dir.with_extension("files");
    std::fs::create_dir_all(&place).unwrap();
    let paths: Vec<PathBuf> = ["one.txt", "two.txt"].into_iter().map(|name| place.join(name)).collect();
    for path in &paths {
        std::fs::write(path, format!("contents of {}", path.file_name().unwrap().to_string_lossy())).unwrap();
    }
    let files = paths.iter().map(|path| OutgoingFile { path: path.display().to_string(), ..OutgoingFile::default() }).collect();
    world.send("client-3", "two files", Outgoing { files, ..Outgoing::default() });
    let call = world.until("the upload", || world.fake.calls("POST", &format!("/channels/{TOWN}/messages")).pop());
    let form = String::from_utf8_lossy(&call.body);
    for part in ["name=\"payload_json\"", "name=\"files[0]\"", "name=\"files[1]\"", "contents of one.txt", "contents of two.txt", "\"content\":\"two files\""] {
        assert!(form.contains(part), "{part} in {form}");
    }
    assert_eq!(world.fake.calls("POST", &format!("/channels/{TOWN}/messages")).len(), 1);
    let _ = std::fs::remove_dir_all(&place);
}

#[test]
fn a_mute_an_invite_and_a_profile_are_the_instances_own() {
    let world = World::start();
    world.ask(Request::SetMute { conversation: world.key(TOWN), notify: Notify::Nothing, until: None });
    world.until("the mute", || world.conversation(TOWN).filter(|row| row.muted));
    let asked = world.fake.calls("PATCH", &format!("/users/@me/guilds/{GUILD}/settings"))[0].json();
    assert_eq!(asked["channel_overrides"][TOWN]["muted"], true);

    let code = format!("{}/invite/harbor", world.fake.base());
    let Response::InvitePreview { preview } = world.ask(Request::InvitePreview { account: world.key(TOWN).account(), code, event_id: None }) else { panic!("no preview") };
    assert_eq!((preview.name.as_str(), preview.members, preview.online, preview.joined), ("Other place", Some(9), Some(4), false));

    let profile = world.ask(Request::Profile { person: world.key(BOB), space: None });
    assert!(format!("{profile:?}").contains("Boats."), "{profile:?}");
}

#[test]
fn a_voice_channel_is_joined_with_the_seat_the_gateway_gives_and_left() {
    let world = World::start();
    let call = || world.status().1;
    world.ask(Request::CallStart { conversation: world.key(LOUNGE) });
    let asked = world.until("the join", || world.fake.frames(4).pop());
    assert_eq!((&asked["guild_id"], &asked["channel_id"]), (&json!(GUILD), &json!(LOUNGE)));
    let me = person(ME, "ada", "Ada Reyes");
    world.fake.push("VOICE_STATE_UPDATE", voice(me.clone(), json!(LOUNGE), "conn-1"));
    let endpoint = format!("ws://127.0.0.1:{}/livekit", world.fake.port);
    world.fake.push("VOICE_SERVER_UPDATE", json!({"token": "room-token", "endpoint": endpoint, "guild_id": GUILD, "channel_id": LOUNGE, "connection_id": "conn-1"}));
    let room = world.until("mediad to open the room", || world.fake.rooms.lock().unwrap().first().cloned());
    assert!(room.starts_with("/livekit/rtc?") && room.contains("access_token=room-token"), "{room}");

    world.fake.push("VOICE_STATE_UPDATE", voice(person(BOB, "bob", "Bob Vale"), json!(LOUNGE), "conn-2"));
    world.until("Bob in the call", || call().filter(|call| call.participants.iter().any(|person| person.name == "Bob Vale")));
    world.fake.push("VOICE_STATE_UPDATE", voice(person(BOB, "bob", "Bob Vale"), Value::Null, "conn-2"));
    world.until("Bob gone", || call().filter(|call| call.participants.is_empty()));

    world.ask(Request::CallEnd);
    let left = world.until("the leave", || world.fake.frames(4).into_iter().find(|frame| frame["channel_id"].is_null()));
    assert_eq!(left["connection_id"], "conn-1");
    let log = std::fs::read_to_string(world.dir.join("logs").join("chatd.log")).unwrap_or_default();
    assert!(!log.contains("room-token"));
}

#[test]
fn another_device_and_a_call_given_up_are_not_the_call_begun_now() {
    let world = World::start();
    let lounge = || Request::CallStart { conversation: world.key(LOUNGE) };
    let left = |connection: &str| world.fake.frames(4).into_iter().any(|frame| frame["channel_id"].is_null() && frame["connection_id"] == connection);
    let joins = || world.fake.frames(4).into_iter().filter(|frame| frame["channel_id"] == LOUNGE && frame["connection_id"].is_null()).count();
    let seat = |connection: &str, port: u16| json!({"token": connection, "endpoint": format!("ws://127.0.0.1:{port}/livekit"), "guild_id": GUILD, "channel_id": LOUNGE, "connection_id": connection});
    let me = |connection: &str| voice(person(ME, "ada", "Ada Reyes"), json!(LOUNGE), connection);

    // Given up before the gateway answered, and begun again at once.
    world.ask(lounge());
    world.until("the first join", || (joins() == 1).then_some(()));
    world.ask(Request::CallEnd);
    world.ask(lounge());
    world.until("the second join", || (joins() == 2).then_some(()));
    // A phone that is in the same channel says something about itself.
    let mut phone = me("conn-phone");
    phone["session_id"] = json!("gw-phone");
    world.fake.push("VOICE_STATE_UPDATE", phone);
    // The first join's seat comes now. It is given back, and the second's is taken.
    world.fake.push("VOICE_STATE_UPDATE", me("conn-old"));
    world.fake.push("VOICE_SERVER_UPDATE", seat("conn-old", world.fake.port));
    world.fake.push("VOICE_STATE_UPDATE", me("conn-new"));
    world.fake.push("VOICE_SERVER_UPDATE", seat("conn-new", world.fake.port));
    let room = world.until("the room", || world.fake.rooms.lock().unwrap().first().cloned());
    assert!(room.contains("access_token=conn-new"), "{room}");
    world.until("the old seat given back", || left("conn-old").then_some(()));
    assert!(!left("conn-phone") && !left("conn-new"));

    // In a server not told in full only what changed comes: Bob stays when somebody else moves.
    let bob = voice(person(BOB, "bob", "Bob Vale"), json!(LOUNGE), "conn-bob");
    let eve = |channel: Value| voice(person("77", "eve", "Eve Sand"), channel, "conn-eve");
    let there = || world.status().1.map_or(0, |call| call.participants.len());
    world.fake.push("PASSIVE_UPDATES", json!({"guild_id": GUILD, "channels": {}, "voice_states": [bob, eve(json!(LOUNGE))]}));
    world.until("two people", || (there() == 2).then_some(()));
    world.fake.push("PASSIVE_UPDATES", json!({"guild_id": GUILD, "channels": {}, "voice_states": [eve(Value::Null)]}));
    world.until("one of them gone", || (there() == 1).then_some(()));

    // Signing out ends the call, whatever the instance says to it.
    world.fake.ended.store(true, Ordering::Relaxed);
    world.ask(Request::SignOut { account: world.key(LOUNGE).account(), erase: false });
    world.until("no call", || world.status().1.is_none().then_some(()));
}

#[test]
fn a_thread_is_started_renamed_and_the_archived_ones_are_listed() {
    let world = World::start();
    world.ask(Request::Watch(Watching { space: Some(world.key(GUILD)), conversation: Some(world.key(TOWN)), ..Watching::default() }));
    world.until("the page", || world.message(TOWN, "1001"));
    let started = world.ask(Request::StartThread { conversation: world.key(TOWN), message: Some("1001".into()), name: String::new(), private: false, auto_archive_minutes: None, first_message: String::new() });
    let Response::Conversation { conversation } = started else { panic!("{started:?}") };
    assert_eq!((conversation.key.id.as_str(), conversation.kind, conversation.parent.as_deref()), ("1001", ConversationKind::Thread, Some(TOWN)));

    let renamed = Request::ThreadUpdate { conversation: conversation.key.clone(), name: Some("Moorings".into()), archived: None, locked: None, auto_archive_minutes: None, slowmode_seconds: None };
    assert!(matches!(world.ask(renamed), Response::Ok));
    assert_eq!(world.fake.calls("PATCH", "/channels/1001").pop().unwrap().json(), json!({"name": "Moorings"}));

    let listed = world.ask(Request::ChannelThreads { conversation: world.key(TOWN), archived: true, query: String::new(), cursor: None });
    let Response::ChannelThreads { threads, .. } = listed else { panic!("{listed:?}") };
    assert_eq!(threads.iter().map(|thread| (thread.conversation.title.as_str(), thread.replies)).collect::<Vec<_>>(), [("Old berth", 3)]);
}

#[test]
fn a_member_list_with_everybodys_presence_is_read() {
    let world = World::start();
    let members = || match world.ask(Request::Members { conversation: world.key(TOWN), offset: 0, limit: 50 }) {
        Response::Members { members, .. } => members,
        other => panic!("{other:?}"),
    };
    members();
    world.until("the list to be asked for", || world.fake.frames(14).into_iter().find(|frame| frame.to_string().contains("member_list_channels")));
    let bob = json!({"member": {"user": person(BOB, "bob", "Bob Vale"), "roles": [], "presence": {"status": "idle", "custom_status": null}}});
    world.fake.push("GUILD_MEMBER_LIST_UPDATE", json!({"guild_id": GUILD, "channel_id": TOWN, "id": TOWN, "member_count": 1, "online_count": 1, "groups": [{"id": "online", "count": 1}],
        "ops": [{"op": "SYNC", "range": [0, 99], "items": [{"group": {"id": "online", "count": 1}}, bob]}]}));
    world.until("Bob in the list", || members().into_iter().find(|member| member.name == "Bob Vale"));
}

#[test]
fn a_refused_call_ends_and_leaves_nothing_behind() {
    let world = World::start();
    world.ask(Request::CallStart { conversation: world.key(LOUNGE) });
    world.until("the join", || world.fake.frames(4).pop());
    world.fake.refuse("VOICE_CHANNEL_FULL");
    world.until("the refusal in words", || format!("{:?}", world.status().1).contains("This channel is full.").then_some(()));
    // A seat that comes after all is given back.
    world.fake.push("VOICE_SERVER_UPDATE", json!({"token": "late", "endpoint": "ws://127.0.0.1:9", "guild_id": GUILD, "channel_id": LOUNGE, "connection_id": "conn-9"}));
    let left = world.until("the leave", || world.fake.frames(4).into_iter().find(|frame| frame["channel_id"].is_null()));
    assert_eq!(left["connection_id"], "conn-9");
}

#[test]
fn a_direct_call_rings_the_other_side_once_we_are_in() {
    let world = World::start();
    world.ask(Request::CallStart { conversation: world.key(DM) });
    let asked = world.until("the join", || world.fake.frames(4).pop());
    assert_eq!((&asked["guild_id"], &asked["channel_id"]), (&Value::Null, &json!(DM)));
    let path = format!("/channels/{DM}/call/ring");
    assert!(world.fake.calls("POST", &path).is_empty(), "nobody is rung before the call exists");
    let mut mine = voice(person(ME, "ada", "Ada Reyes"), json!(DM), "conn-3");
    mine["guild_id"] = Value::Null;
    world.fake.push("VOICE_STATE_UPDATE", mine);
    world.until("the ring", || world.fake.calls("POST", &path).pop());
}

#[test]
fn an_ended_session_is_signed_out_and_not_tried_forever() {
    let world = World::start();
    world.fake.ended.store(true, Ordering::Relaxed);
    world.send("client-9", "anyone?", Outgoing::default());
    world.until("the account to say so", || world.account().filter(|account| !matches!(account.link, Link::Connected | Link::Offline)));
}
