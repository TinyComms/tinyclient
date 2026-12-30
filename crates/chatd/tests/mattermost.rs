//! Runs the real chatd against a local fake of a Mattermost server and asks it, over its own
//! socket, what the shell would ask.
//!
//! The fake answers Mattermost's REST API (v4) from the hand-written payloads in
//! `fixtures/mattermost/`, serves its websocket on the same port, records what it was sent, and
//! pushes events when a test tells it to. Nothing here reaches a real server, the keychain or the
//! real support directory.

use protocol::{
    read_frame, write_frame, AccountKey, Change, ChatStream, Conversation, ConversationKind, ErrorCode, Group, GroupKind, HistoryCheck,
    Key, Link, Message, MessageKind, Network, Page, Request, Response, SignInInput, SignInProblem, SignInStep, Style, Watching,
};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::sleep;
use std::time::{Duration, Instant};

/// The session token the fake hands out and then insists on.
const SESSION: &str = "sessiontoken0123456789ab";
const ME: &str = "u_me";

fn fixture(name: &str) -> Value {
    let path = format!("{}/tests/fixtures/mattermost/{name}.json", env!("CARGO_MANIFEST_DIR"));
    serde_json::from_str(&std::fs::read_to_string(&path).unwrap_or_else(|_| panic!("fixture {path}"))).unwrap()
}

/// One request the fake received.
#[derive(Clone, Debug)]
struct Call {
    method: String,
    path: String,
    query: HashMap<String, String>,
    bearer: String,
    content_type: String,
    body: Value,
    raw: Vec<u8>,
}

/// One file the fake was sent in `POST /files`.
#[derive(Clone, Debug)]
struct Uploaded {
    info: Value,
    bytes: Vec<u8>,
    channel_id: String,
    filename: String,
}

/// Holds one API path's answer until the test has observed what came before it.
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
    base: String,
    calls: Mutex<Vec<Call>>,
    gate: Mutex<Option<(String, Arc<Gate>)>>,
    fail: Mutex<Option<String>>,
    uploads: Mutex<Vec<Uploaded>>,
    sockets: Mutex<Vec<Sender<String>>>,
    /// Bearers the websocket was opened with.
    shakes: Mutex<Vec<String>>,
    /// Channels read on another device: the server then says the member is caught up.
    read: Mutex<Vec<String>>,
    /// Emoji made after chatd connected.
    fresh: Mutex<Vec<Value>>,
    /// Strip `reply_count` from channel pages (simulating servers that omit page reply counts).
    omit_reply_counts: AtomicBool,
    /// Reply post ids removed from `/posts/{root}/thread` answers.
    deleted_replies: Mutex<HashSet<String>>,
}

impl Fake {
    fn start() -> Arc<Fake> {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let fake = Arc::new(Fake {
            base: format!("http://{}", listener.local_addr().unwrap()),
            calls: Mutex::new(Vec::new()),
            gate: Mutex::new(None),
            fail: Mutex::new(None),
            uploads: Mutex::new(Vec::new()),
            sockets: Mutex::new(Vec::new()),
            shakes: Mutex::new(Vec::new()),
            read: Mutex::new(Vec::new()),
            fresh: Mutex::new(Vec::new()),
            omit_reply_counts: AtomicBool::new(false),
            deleted_replies: Mutex::new(HashSet::new()),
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

    /// One connection: a websocket upgrade or a single request.
    fn serve(self: Arc<Self>, stream: TcpStream) {
        let mut buf = [0u8; 8192];
        let mut waited = 0;
        let head = loop {
            let n = stream.peek(&mut buf).unwrap_or(0);
            if n == 0 {
                return;
            }
            if let Some(end) = buf[..n].windows(4).position(|window| window == b"\r\n\r\n") {
                break String::from_utf8_lossy(&buf[..end]).to_ascii_lowercase();
            }
            waited += 1;
            if waited > 500 {
                return;
            }
            sleep(Duration::from_millis(2));
        };
        if head.contains("upgrade: websocket") {
            self.socket(stream);
        } else {
            self.http(stream);
        }
    }

    fn http(&self, stream: TcpStream) {
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let mut parts = line.split_whitespace();
        let (method, target) = (parts.next().unwrap_or("").to_owned(), parts.next().unwrap_or("").to_owned());
        let (path, query) = target.split_once('?').unwrap_or((&target, ""));
        let query = query.split('&').filter_map(|pair| pair.split_once('=')).map(|(k, v)| (k.to_owned(), v.to_owned())).collect();
        let (mut length, mut bearer, mut content_type) = (0usize, String::new(), String::new());
        loop {
            let mut header = String::new();
            reader.read_line(&mut header).unwrap();
            let header = header.trim_end().to_owned();
            if header.is_empty() {
                break;
            }
            if let Some((name, value)) = header.split_once(':') {
                match name.to_ascii_lowercase().as_str() {
                    "content-length" => length = value.trim().parse().unwrap_or(0),
                    "authorization" => bearer = value.trim().strip_prefix("Bearer ").unwrap_or_default().to_owned(),
                    "content-type" => content_type = value.trim().to_owned(),
                    _ => {}
                }
            }
        }
        let mut body = vec![0u8; length];
        reader.read_exact(&mut body).unwrap();
        let value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        let call = Call { method, path: path.to_owned(), query, bearer, content_type, body: value, raw: body };
        self.calls.lock().unwrap().push(call.clone());
        if let Some(picture) = self.picture(&call) {
            let mut stream = stream;
            let head = format!("HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", picture.len());
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(&picture);
            return;
        }
        let gate = self.gate.lock().unwrap().as_ref().filter(|(path, _)| *path == call.path).map(|(_, gate)| gate.clone());
        if let Some(gate) = gate {
            gate.wait();
        }
        let (status, headers, answer) = self.answer(&call);
        let reason = if status == 200 { "OK" } else { "Error" };
        let body = answer.to_string();
        let mut out = format!("HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n", body.len());
        for (name, value) in headers {
            out.push_str(&format!("{name}: {value}\r\n"));
        }
        out.push_str("\r\n");
        let mut stream = stream;
        let _ = stream.write_all(out.as_bytes());
        let _ = stream.write_all(body.as_bytes());
    }

    /// A file, a preview, an emoji or a person's picture: a real image, to anyone with the session.
    fn picture(&self, call: &Call) -> Option<Vec<u8>> {
        use base64::Engine;
        let path = call.path.strip_prefix("/api/v4")?;
        let segments: Vec<&str> = path.trim_start_matches('/').split('/').collect();
        let is_picture = call.method == "GET"
            && matches!(segments.as_slice(), ["files", _] | ["files", _, "preview"] | ["emoji", _, "image"] | ["users", _, "image"]);
        // The session or nothing: a picture is not for whoever asks.
        (is_picture && call.bearer == SESSION)
            .then(|| base64::engine::general_purpose::STANDARD.decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==").unwrap())
    }

    fn answer(&self, call: &Call) -> (u16, Vec<(&'static str, String)>, Value) {
        let ok = |body: Value| (200, Vec::new(), body);
        let path = call.path.strip_prefix("/api/v4").unwrap_or(&call.path);
        if self.fail.lock().unwrap().as_deref() == Some(path) {
            return (500, Vec::new(), json!({"id": "api.context.internal", "message": "boom", "status_code": 500}));
        }
        match (call.method.as_str(), path) {
            ("GET", "/system/ping") => return ok(json!({"status": "OK"})),
            ("POST", "/users/login") => return self.login(&call.body),
            _ => {}
        }
        if call.bearer != SESSION {
            return (401, Vec::new(), json!({"id": "api.context.session_expired.app_error", "message": "expired", "status_code": 401}));
        }
        let segments: Vec<&str> = path.trim_start_matches('/').split('/').collect();
        match (call.method.as_str(), segments.as_slice()) {
            ("GET", ["users", "me"]) => ok(self.users().iter().find(|user| user["id"] == ME).cloned().unwrap()),
            ("GET", ["users", "me", "teams"]) => ok(fixture("teams")),
            ("GET", ["users", "me", "channels"]) => ok(fixture("channels")),
            ("GET", ["users", "me", "teams", team, "channels", "members"]) => ok(fixture(&format!("members_{team}"))),
            // The whole list, as pages of at most 30: the reader must not take a short page for the end.
            ("GET", ["emoji"]) => {
                let mut all: Vec<Value> = vec![json!({"id": "em_parrot", "name": "partyparrot", "delete_at": 0}), json!({"id": "em_my", "name": "mycustom", "delete_at": 0})];
                all.extend((1..=40).map(|n| json!({"id": format!("em_m{n:02}"), "name": format!("many{n:02}"), "delete_at": 0})));
                all.extend(self.fresh.lock().unwrap().iter().cloned());
                let page: usize = call.query.get("page").and_then(|page| page.parse().ok()).unwrap_or(0);
                ok(Value::Array(all.into_iter().skip(page * 30).take(30).collect()))
            }
            // A thread: the root and what answers it, from the channel's fixture.
            ("GET", ["posts", root, "thread"]) => {
                let all = fixture("posts_c_town");
                let deleted = self.deleted_replies.lock().unwrap();
                let posts: serde_json::Map<String, Value> = all["posts"]
                    .as_object()
                    .unwrap()
                    .iter()
                    .filter(|(id, post)| !deleted.contains(id.as_str()) && (id.as_str() == *root || post["root_id"] == *root))
                    .map(|(id, post)| (id.clone(), post.clone()))
                    .collect();
                let order: Vec<&String> = posts.keys().collect();
                ok(json!({"order": order, "posts": posts}))
            }
            ("GET", ["emoji", "name", name]) => match *name {
                "partyparrot" => ok(json!({"id": "em_parrot", "name": "partyparrot"})),
                "mycustom" => ok(json!({"id": "em_my", "name": "mycustom"})),
                _ => (404, Vec::new(), json!({"id": "app.emoji.get_by_name.app_error", "message": "no such emoji", "status_code": 404})),
            },
            ("POST", ["users", "ids"]) => {
                let wanted: Vec<&str> = call.body.as_array().map(|ids| ids.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
                ok(Value::Array(self.users().into_iter().filter(|user| wanted.contains(&user["id"].as_str().unwrap())).collect()))
            }
            ("GET", ["channels", channel, "posts"]) => {
                let mut page = match call.query.get("before") {
                    Some(before) => fixture(&format!("posts_{channel}_before_{before}")),
                    None => fixture(&format!("posts_{channel}")),
                };
                // A real server fills a root's reply count only when asked for collapsed threads
                // or to skip fetching them, and collapsed threads leave replies out of the page.
                let collapsed = call.query.get("collapsedThreads").is_some_and(|value| value == "true");
                let skip = call.query.get("skipFetchThreads").is_some_and(|value| value == "true");
                let listed: Vec<String> = page["order"].as_array().unwrap().iter().filter_map(Value::as_str).map(str::to_owned).collect();
                let posts = page["posts"].as_object_mut().unwrap();
                if collapsed {
                    posts.retain(|_, post| post["root_id"].as_str().unwrap_or_default().is_empty());
                }
                if self.omit_reply_counts.load(Ordering::Relaxed) {
                    for post in posts.values_mut() {
                        if let Some(obj) = post.as_object_mut() {
                            obj.remove("reply_count");
                        }
                    }
                } else if !collapsed && !skip {
                    for post in posts.values_mut() {
                        if let Some(obj) = post.as_object_mut() {
                            obj.insert("reply_count".into(), json!(0));
                            obj.insert("last_reply_at".into(), json!(0));
                        }
                    }
                }
                let order: Vec<String> = listed.into_iter().filter(|id| posts.contains_key(id)).collect();
                page["order"] = json!(order);
                ok(page)
            }
            ("GET", ["channels", channel, "members", "me"]) => {
                let all = fixture("members_t_harbor");
                let mut member = all.as_array().unwrap().iter().find(|member| member["channel_id"] == *channel).cloned().unwrap_or(json!({"channel_id": channel, "msg_count": 5, "mention_count": 0, "notify_props": {}}));
                if self.read.lock().unwrap().iter().any(|read| read == channel) {
                    let total = fixture("channels").as_array().unwrap().iter().find(|chan| chan["id"] == *channel).map_or(5, |chan| chan["total_msg_count"].as_i64().unwrap());
                    member["msg_count"] = json!(total);
                    member["mention_count"] = json!(0);
                }
                ok(member)
            }
            ("POST", ["files"]) => {
                let fields = multipart(&call.content_type, &call.raw);
                let channel_id = fields
                    .iter()
                    .find(|field| field.name == "channel_id")
                    .map(|field| String::from_utf8_lossy(&field.data).into_owned())
                    .unwrap_or_default();
                let Some(file) = fields.into_iter().find(|field| field.name == "files") else {
                    return (400, Vec::new(), json!({"id": "api.file.upload.no_file.app_error", "message": "no file"}));
                };
                let filename = file.filename.unwrap_or_else(|| "file".to_owned());
                let extension = filename.rsplit_once('.').map(|(_, ext)| ext.to_ascii_lowercase()).unwrap_or_default();
                let mime_type = match extension.as_str() {
                    "png" => "image/png",
                    "jpg" | "jpeg" => "image/jpeg",
                    "gif" => "image/gif",
                    "mp4" => "video/mp4",
                    "txt" => "text/plain",
                    "pdf" => "application/pdf",
                    _ => "application/octet-stream",
                };
                let info = {
                    let mut uploads = self.uploads.lock().unwrap();
                    let id = format!("f_upload{}", uploads.len() + 1);
                    let info = json!({
                        "id": id, "user_id": ME, "channel_id": channel_id.clone(), "create_at": 1_760_000_100_000_i64,
                        "update_at": 1_760_000_100_000_i64, "delete_at": 0, "name": filename.clone(), "extension": extension,
                        "size": file.data.len(), "mime_type": mime_type, "width": 0, "height": 0, "has_preview_image": false
                    });
                    uploads.push(Uploaded { info: info.clone(), bytes: file.data, channel_id, filename });
                    info
                };
                ok(json!({"file_infos": [info]}))
            }
            ("POST", ["posts"]) => {
                let ids: Vec<String> = call.body["file_ids"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect();
                let files: Vec<Value> = self.uploads.lock().unwrap().iter().filter(|uploaded| ids.iter().any(|id| id == uploaded.info["id"].as_str().unwrap_or_default())).map(|uploaded| uploaded.info.clone()).collect();
                let metadata = if files.is_empty() { json!({}) } else { json!({"files": files}) };
                let post = json!({
                    "id": "newpost1", "create_at": 1_760_000_100_000_i64, "edit_at": 0, "delete_at": 0, "user_id": ME,
                    "channel_id": call.body["channel_id"], "root_id": call.body["root_id"], "message": call.body["message"],
                    "pending_post_id": call.body["pending_post_id"], "type": "", "metadata": metadata
                });
                self.echo("posted", &post);
                ok(post)
            }
            ("PUT", ["posts", id, "patch"]) => {
                let post = json!({
                    "id": id, "create_at": 1_760_000_003_000_i64, "edit_at": 1_760_000_200_000_i64, "delete_at": 0, "user_id": ME,
                    "channel_id": "c_town", "root_id": "", "message": call.body["message"], "type": "", "metadata": {}
                });
                self.echo("post_edited", &post);
                ok(post)
            }
            ("DELETE", ["posts", id]) => {
                self.echo("post_deleted", &json!({"id": id, "channel_id": "c_town", "user_id": ME}));
                ok(json!({"status": "OK"}))
            }
            // The server's own emoji list is the limit: a standard emoji newer than its release is turned down.
            ("POST", ["reactions"]) if call.body["emoji_name"] == "beans" => (404, Vec::new(), json!({"id": "app.emoji.get_by_name.app_error", "message": "We couldn't find the emoji.", "status_code": 404})),
            ("POST", ["reactions"]) | ("DELETE", ["users", _, "posts", _, "reactions", _]) | ("POST", ["channels", "members", _, "view"]) => ok(json!({"status": "OK"})),
            _ => (404, Vec::new(), json!({"id": "api.not_found", "message": "No route", "status_code": 404})),
        }
    }

    fn users(&self) -> Vec<Value> {
        fixture("users").as_array().unwrap().clone()
    }

    /// `login_id` `mfa` needs a code, `1 2 3 4 5 6`; "wrong" as a password never works.
    fn login(&self, body: &Value) -> (u16, Vec<(&'static str, String)>, Value) {
        let denied = |id: &str| (401, Vec::new(), json!({"id": id, "message": "no", "status_code": 401}));
        if body["password"] != "right-password" {
            return denied("api.user.login.invalid_credentials_email_username");
        }
        if body["login_id"] == "mfa" && body["token"] != "123456" {
            return denied("mfa.validate_token.authenticate.app_error");
        }
        (200, vec![("Token", SESSION.to_owned())], self.users().into_iter().find(|user| user["id"] == ME).unwrap())
    }

    /// Mattermost pushes a post's own event as JSON inside a string, shortly after it answers.
    fn echo(&self, event: &str, data: &Value) {
        let key = if event == "post_deleted" { json!({"post": data.to_string()}) } else { json!({"post": data.to_string()}) };
        let frame = json!({"event": event, "data": key, "broadcast": {"channel_id": data["channel_id"]}, "seq": 1}).to_string();
        let sockets: Vec<Sender<String>> = self.sockets.lock().unwrap().clone();
        std::thread::spawn(move || {
            sleep(Duration::from_millis(150));
            for socket in sockets {
                let _ = socket.send(frame.clone());
            }
        });
    }

    fn socket(&self, stream: TcpStream) {
        let shakes = &self.shakes;
        let callback = |request: &tungstenite::handshake::server::Request, response: tungstenite::handshake::server::Response| {
            let bearer = request.headers().get("authorization").and_then(|value| value.to_str().ok()).unwrap_or_default();
            shakes.lock().unwrap().push(bearer.strip_prefix("Bearer ").unwrap_or_default().to_owned());
            Ok(response)
        };
        let Ok(mut socket) = tungstenite::accept_hdr(stream, callback) else { return };
        let (send, receive) = channel::<String>();
        self.sockets.lock().unwrap().push(send);
        let _ = socket.send(tungstenite::Message::text(json!({"event": "hello", "data": {"server_version": "9.0.0"}, "seq": 0}).to_string()));
        let _ = socket.get_ref().set_read_timeout(Some(Duration::from_millis(40)));
        loop {
            while let Ok(frame) = receive.try_recv() {
                if socket.send(tungstenite::Message::text(frame)).is_err() {
                    return;
                }
            }
            match socket.read() {
                Ok(tungstenite::Message::Text(text)) => {
                    let asked: Value = serde_json::from_str(text.as_str()).unwrap_or(Value::Null);
                    if asked["action"] == "ping" {
                        let _ = socket.send(tungstenite::Message::text(json!({"status": "OK", "seq_reply": asked["seq"]}).to_string()));
                    }
                }
                Ok(tungstenite::Message::Close(_)) | Err(tungstenite::Error::ConnectionClosed) => return,
                Err(tungstenite::Error::Io(err)) if matches!(err.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {}
                Err(_) => return,
                Ok(_) => {}
            }
        }
    }

    /// Tells every open websocket something happened.
    fn push(&self, event: &str, data: Value, channel: &str) {
        let frame = json!({"event": event, "data": data, "broadcast": {"channel_id": channel}, "seq": 2}).to_string();
        for socket in self.sockets.lock().unwrap().iter() {
            let _ = socket.send(frame.clone());
        }
    }

    fn calls(&self, method: &str, path: &str) -> Vec<Call> {
        self.calls.lock().unwrap().iter().filter(|call| call.method == method && call.path == format!("/api/v4{path}")).cloned().collect()
    }
}

/// One field of a `multipart/form-data` body.
struct FormPart {
    name: String,
    filename: Option<String>,
    data: Vec<u8>,
}

/// Splits a `multipart/form-data` body into its fields, or nothing for any other body.
fn multipart(content_type: &str, raw: &[u8]) -> Vec<FormPart> {
    let boundary = content_type
        .split(';')
        .filter_map(|part| part.trim().strip_prefix("boundary="))
        .next()
        .unwrap_or("")
        .trim_matches('"');
    if boundary.is_empty() {
        return Vec::new();
    }
    let marker = format!("--{boundary}").into_bytes();
    let end_marker = format!("\r\n--{boundary}").into_bytes();
    let mut out = Vec::new();
    let mut pos = 0;
    while let Some(found) = raw[pos..].windows(marker.len()).position(|window| window == marker) {
        let after = pos + found + marker.len();
        if raw[after..].starts_with(b"--") {
            break;
        }
        let head_start = if raw[after..].starts_with(b"\r\n") { after + 2 } else { after };
        let Some(head_len) = raw[head_start..].windows(4).position(|window| window == b"\r\n\r\n") else { break };
        let headers = String::from_utf8_lossy(&raw[head_start..head_start + head_len]);
        let data_start = head_start + head_len + 4;
        let Some(next) = raw[data_start..].windows(end_marker.len()).position(|window| window == end_marker) else { break };
        let data_end = data_start + next;
        let header = |key: &str| -> Option<String> {
            headers.lines().find(|line| line.to_ascii_lowercase().starts_with("content-disposition:")).and_then(|line| {
                line.split(';').skip(1).find_map(|part| {
                    let (name, value) = part.split_once('=')?;
                    name.trim().eq_ignore_ascii_case(key).then(|| value.trim().trim_matches('"').to_owned())
                })
            })
        };
        out.push(FormPart {
            name: header("name").unwrap_or_default(),
            filename: header("filename"),
            data: raw[data_start..data_end].to_vec(),
        });
        pos = data_end + 2;
    }
    out
}

struct World {
    fake: Arc<Fake>,
    child: Child,
    dir: PathBuf,
}

fn session(fake: &Fake) -> Value {
    json!({"url": fake.base, "token": SESSION, "user_id": ME, "username": "sam", "name": "Sam Rivers"})
}

impl World {
    /// With a saved session: the account connects at once.
    fn start() -> World {
        World::spawn(true)
    }

    /// Signed out: a test signs in through chatd's socket.
    fn signed_out() -> World {
        World::spawn(false)
    }

    fn spawn(signed_in: bool) -> World {
        World::spawn_with(signed_in, |_| {})
    }

    fn spawn_with(signed_in: bool, setup: impl FnOnce(&Fake)) -> World {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let fake = Fake::start();
        setup(&fake);
        let dir = std::env::temp_dir().join(format!("tinyclient-mm-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        std::fs::create_dir_all(&dir).unwrap();
        let log = if std::env::var_os("TINYCLIENT_TEST_LOG").is_some() { Stdio::inherit() } else { Stdio::null() };
        let mut command = Command::new(std::env::var("CHATD_TEST_BIN").unwrap_or_else(|_| env!("CARGO_BIN_EXE_chatd").to_owned()));
        command.env("TINYCLIENT_DIR", &dir).env_remove("TINYCLIENT_SESSION_DISCORD").env_remove("TINYCLIENT_SESSION_SLACK").stderr(log);
        if signed_in {
            command.env("TINYCLIENT_SESSION_MATTERMOST", session(&fake).to_string());
        } else {
            command.env_remove("TINYCLIENT_SESSION_MATTERMOST");
        }
        let child = command.spawn().unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while ChatStream::connect(&dir.join("chat.sock")).is_err() {
            assert!(Instant::now() < deadline, "chatd did not open its socket");
            sleep(Duration::from_millis(10));
        }
        World { fake, child, dir }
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
                let calls = self.fake.calls.lock().unwrap();
                let asked: Vec<String> = calls.iter().map(|call| format!("{} {}", call.method, call.path)).collect();
                panic!("waited 20s for {what}; the server was asked: {asked:#?}");
            }
            sleep(Duration::from_millis(40));
        }
    }

    fn account(&self) -> Option<protocol::AccountStatus> {
        match self.ask(Request::Status) {
            Response::Status { accounts, .. } => accounts.into_iter().find(|account| account.key.network == Network::Mattermost),
            other => panic!("{other:?}"),
        }
    }

    fn key(&self, id: &str) -> Key {
        let account = self.until("the account", || self.account()).key;
        Key { network: Network::Mattermost, account: account.account, id: id.to_owned() }
    }

    fn conversation(&self, id: &str) -> Option<Conversation> {
        match self.ask(Request::Conversation { conversation: self.key(id) }) {
            Response::Conversation { conversation } => Some(conversation),
            _ => None,
        }
    }

    fn tree(&self, space: &str) -> Option<(Vec<Group>, Vec<Conversation>)> {
        match self.ask(Request::Tree { space: self.key(space), offset: 0, limit: 500, peek: false }) {
            Response::Tree { groups, conversations, .. } => Some((groups, conversations)),
            _ => None,
        }
    }

    fn messages(&self, id: &str) -> Vec<Message> {
        match self.ask(Request::Messages { conversation: self.key(id), page: Page::Newest, limit: 100 }) {
            Response::Messages { messages, .. } => messages,
            _ => Vec::new(),
        }
    }

    fn message(&self, id: &str, message: &str) -> Option<Message> {
        self.messages(id).into_iter().find(|found| found.id == message)
    }

    /// Connected, with the chats and their counts read.
    fn ready(&self) {
        self.until("the account to connect", || self.account().filter(|account| account.link == Link::Connected));
        self.until("the chats and their counts", || self.conversation("c_town").filter(|row| row.mentions == 1).map(|_| ()));
    }
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn answer(world: &World, input: SignInInput) -> SignInStep {
    match world.ask(Request::SignInAnswer { network: Network::Mattermost, input }) {
        Response::SignIn { step, .. } => step,
        other => panic!("{other:?}"),
    }
}

#[test]
fn signing_in_takes_an_address_then_a_login_and_the_session_is_all_that_is_kept() {
    let world = World::signed_out();
    let begun = world.ask(Request::SignInBegin { network: Network::Mattermost, account: None, server: None });
    assert!(matches!(begun, Response::SignIn { step: SignInStep::Server { problem: None }, .. }), "{begun:?}");

    // Something that is not Mattermost, then something that is not an address.
    assert!(matches!(answer(&world, SignInInput::Server { url: "chat example".into() }), SignInStep::Server { problem: Some(SignInProblem::UrlInvalid) }));
    let login = answer(&world, SignInInput::Server { url: world.fake.base.clone() });
    assert!(matches!(&login, SignInStep::Login { server, problem: None } if *server == world.fake.base), "{login:?}");

    let wrong = answer(&world, SignInInput::Login { login: "sam".into(), password: "wrong".into() });
    assert!(matches!(wrong, SignInStep::Login { problem: Some(SignInProblem::PasswordInvalid), .. }), "{wrong:?}");

    // An account with an authenticator app asks for its code, and a wrong one is said so.
    let code = answer(&world, SignInInput::Login { login: "mfa".into(), password: "right-password".into() });
    assert!(matches!(code, SignInStep::Mfa { problem: None, .. }), "{code:?}");
    let bad = answer(&world, SignInInput::Mfa { code: "000000".into() });
    assert!(matches!(bad, SignInStep::Mfa { problem: Some(SignInProblem::CodeInvalid), .. }), "{bad:?}");
    let back = answer(&world, SignInInput::Back);
    assert!(matches!(back, SignInStep::Server { problem: None }), "{back:?}");

    // Start again, with the code the second time.
    answer(&world, SignInInput::Server { url: world.fake.base.clone() });
    answer(&world, SignInInput::Login { login: "mfa".into(), password: "right-password".into() });
    let done = answer(&world, SignInInput::Mfa { code: "123456".into() });
    let SignInStep::Done { account: Some(AccountKey { network: Network::Mattermost, account }) } = done else { panic!("{done:?}") };
    assert!(account.ends_with("-u_me") && account.starts_with("127.0.0.1_"), "{account}");

    // The account starts with the token the server gave, and nothing else is sent in its place.
    world.until("the account to connect", || world.account().filter(|status| status.link == Link::Connected));
    world.until("the websocket", || world.fake.shakes.lock().unwrap().first().cloned()).eq(SESSION).then_some(()).expect("the socket opened with the session token");
    assert!(world.fake.calls.lock().unwrap().iter().filter(|call| call.path != "/api/v4/users/login" && call.path != "/api/v4/system/ping").all(|call| call.bearer == SESSION));
    // The password went to the login and nowhere else.
    let sent = world.fake.calls.lock().unwrap().iter().filter(|call| call.body.to_string().contains("right-password")).count();
    assert_eq!(sent, 4, "only the four logins carried the password");
    assert!(world.fake.calls.lock().unwrap().iter().filter(|call| call.body.to_string().contains("right-password")).all(|call| call.path == "/api/v4/users/login"));
}

#[test]
fn a_plain_http_address_on_the_open_internet_is_refused_and_a_dead_one_is_unreachable() {
    let world = World::signed_out();
    world.ask(Request::SignInBegin { network: Network::Mattermost, account: None, server: None });
    let open = answer(&world, SignInInput::Server { url: "http://chat.example.com".into() });
    assert!(matches!(open, SignInStep::Server { problem: Some(SignInProblem::UrlInvalid) }), "{open:?}");
    let dead = answer(&world, SignInInput::Server { url: "http://127.0.0.1:9".into() });
    assert!(matches!(dead, SignInStep::Server { problem: Some(SignInProblem::Unreachable) }), "{dead:?}");
}

#[test]
fn the_server_is_one_workspace_with_a_section_for_each_team_and_one_for_the_chats() {
    let world = World::start();
    world.ready();
    let (groups, rows) = world.until("the tree", || world.tree("server").filter(|(_, rows)| rows.len() == 5));
    // Teams by name, then the chats, which belong to no team. A section nobody is in is not drawn,
    // and a team that was deleted is not one.
    let sections: Vec<(&str, &str)> = groups.iter().map(|group| (group.id.as_str(), group.name.as_str())).collect();
    assert_eq!(sections, [("t_fern", "Fernhill Collective"), ("t_harbor", "Harbor Labs"), ("directs", "Direct messages")]);
    assert_eq!(groups.last().unwrap().kind, GroupKind::Directs);
    let titles = |group: &str| -> Vec<String> {
        let mut found: Vec<String> = rows.iter().filter(|row| row.group.as_deref() == Some(group)).map(|row| row.title.clone()).collect();
        found.sort();
        found
    };
    assert_eq!(titles("t_fern"), ["Fernhill General"]);
    assert_eq!(titles("t_harbor"), ["Ops", "Town Square"]);
    assert_eq!(titles("directs"), ["Robin Vale", "ines, robin"]);
    let kind_of = |id: &str| rows.iter().find(|row| row.key.id == id).unwrap().kind;
    assert_eq!((kind_of("c_town"), kind_of("c_dm"), kind_of("c_group")), (ConversationKind::Channel, ConversationKind::Direct, ConversationKind::Group));
    // One Space, the server, named for its address.
    let spaces = match world.ask(Request::Spaces { network: Some(Network::Mattermost) }) {
        Response::Spaces { spaces } => spaces,
        other => panic!("{other:?}"),
    };
    assert_eq!(spaces.len(), 1);
    assert!(spaces[0].key.id == "server" && spaces[0].name.starts_with("127.0.0.1:"), "{:?}", spaces[0]);

    let town = world.conversation("c_town").unwrap();
    assert_eq!((town.unread, town.mentions, town.muted), (2, 1, false));
    let ops = world.conversation("c_ops").unwrap();
    assert!(ops.muted && ops.private && ops.topic == "Run it well", "{ops:?}");
    let chat = world.conversation("c_dm").unwrap();
    assert_eq!((chat.unread, chat.mentions), (1, 1));
    assert!(world.conversation("c_old").is_none(), "a deleted channel is not listed");
}

#[test]
fn history_reads_as_it_does_in_mattermost() {
    let world = World::start();
    world.ready();
    let town = world.until("the newest page of Town Square", || Some(world.messages("c_town")).filter(|messages| messages.len() >= 5));
    let by_id = |id: &str| town.iter().find(|message| message.id == id).unwrap_or_else(|| panic!("{id}"));

    let plan = by_id("p1");
    assert_eq!(plan.text, "Plan\none\ntwo\nfmt.Println()\nsee docs");
    let styled = |message: &Message, text: &str, style: Style| message.spans.iter().any(|span| span.style == style && message.text.get(span.start as usize..span.end as usize) == Some(text));
    assert!(styled(plan, "Plan", Style::Heading { level: 1 }) && styled(plan, "one", Style::ListItem { ordered: false, depth: 0 }));
    assert!(styled(plan, "fmt.Println()", Style::CodeBlock { language: "go".into() }));
    assert!(styled(plan, "docs", Style::Link { url: "https://example.com/a".into() }));
    assert_eq!(plan.sender.name, "Robin Vale");

    let heads_up = by_id("p5");
    assert_eq!(heads_up.text, "Heads up @sam the creek route is on \u{1F604} :partyparrot:");
    assert!(styled(heads_up, "creek route", Style::Bold) && heads_up.mentions_me);
    let thumbs: Vec<(u32, bool)> = heads_up.reactions.iter().map(|reaction| (reaction.count, reaction.mine)).collect();
    assert_eq!(thumbs, [(3, true), (1, false)]);
    assert_eq!(heads_up.reactions[1].emoji, ":mycustom:");

    // A reply is in its thread and not in the channel's list, and its root says how many there are.
    assert!(town.iter().all(|message| message.id != "p4"), "the reply is not in the channel");
    let summary = plan.thread.as_ref().expect("the root opens a thread");
    assert_eq!((summary.id.as_str(), summary.replies), ("c_town:p1", 1));
    assert_eq!(summary.participants.iter().map(|person| person.id.as_str()).collect::<Vec<_>>(), ["u2", "u3"], "the last to speak first");
    assert!(by_id("p2").kind == MessageKind::System);
    let mine = by_id("p3");
    assert!(mine.outgoing && mine.edited && mine.client_id.as_deref() == Some("CLIENT3"));

    // Scrolling past the oldest asks for the page before it.
    let older = world.ask(Request::Messages { conversation: world.key("c_town"), page: Page::Before { id: "p1".into() }, limit: 50 });
    let _ = older;
    world.until("the page before p1", || world.message("c_town", "p0"));
    assert_eq!(world.fake.calls("GET", "/channels/c_town/posts").iter().filter(|call| call.query.get("before").map(String::as_str) == Some("p1")).count(), 1);
}

/// What the shell asks when it draws a picture: the file, once it is on disk.
fn fetched(world: &World, id: &str) -> protocol::MediaFile {
    world.until("the file to be on disk", || {
        let asked = Request::Fetch { retry: false, size: None, account: world.key("c_town").account(), ids: vec![id.to_owned()], span: None };
        match world.ask(asked) {
            Response::Media { mut files } => files.pop().filter(|file| file.path.is_some()),
            other => panic!("{other:?}"),
        }
    })
}

#[test]
fn files_pictures_and_custom_emoji_come_from_the_server_with_the_session() {
    let world = World::start();
    world.ready();
    let town = world.until("the newest page", || Some(world.messages("c_town")).filter(|messages| messages.len() >= 5));
    let by_id = |id: &str| town.iter().find(|message| message.id == id).unwrap();

    // A picture in a post is an attachment, drawn from the server's preview and opened whole.
    let plan = by_id("p1");
    assert_eq!(plan.attachments.len(), 1);
    let shown = &plan.attachments[0];
    assert_eq!((shown.name.as_str(), shown.file.id.as_str(), shown.mime.as_str()), ("trail.jpg", "file:f_trail", "image/jpeg"));
    let thumb = shown.thumb.as_ref().expect("a preview");
    assert_eq!(thumb.id, "preview:f_trail");
    assert!(fetched(&world, &thumb.id).path.is_some());
    assert!(fetched(&world, &shown.file.id).path.is_some());

    // A custom emoji is a picture in the text, and in a reaction. A name that is not one stays text.
    let heads_up = by_id("p5");
    let parrot = heads_up.spans.iter().find_map(|span| match &span.style {
        Style::Emoji { file } => Some((file.clone(), &heads_up.text[span.start as usize..span.end as usize])),
        _ => None,
    });
    let (parrot, typed) = parrot.expect("the custom emoji is drawn");
    assert_eq!((parrot.id.as_str(), typed), ("emoji:partyparrot:em_parrot", ":partyparrot:"));
    assert!(fetched(&world, &parrot.id).path.is_some());
    let reacted = heads_up.reactions[1].file.as_ref().expect("a custom reaction carries its picture");
    assert_eq!(reacted.id, "emoji:mycustom:em_my");
    assert!(heads_up.reactions[0].file.is_none(), "a standard emoji needs none");
    assert!(fetched(&world, &reacted.id).path.is_some());

    // A person's picture, by when it last changed.
    let avatar = plan.sender.avatar.as_ref().expect("Robin has a picture");
    assert_eq!(avatar.id, "avatar:u_robin:7");
    assert!(fetched(&world, &avatar.id).path.is_some());

    // Every picture was asked for with the session, and from the server alone.
    let calls = world.fake.calls.lock().unwrap();
    let asked = |path: &str| calls.iter().filter(|call| call.path == format!("/api/v4{path}")).collect::<Vec<_>>();
    for path in ["/files/f_trail", "/files/f_trail/preview", "/emoji/em_parrot/image", "/emoji/em_my/image", "/users/u_robin/image"] {
        let found = asked(path);
        assert!(!found.is_empty(), "{path} was not asked for");
        assert!(found.iter().all(|call| call.bearer == SESSION), "{path} went without the session");
    }
    assert_eq!(asked("/users/u_robin/image")[0].query.get("_").map(String::as_str), Some("7"));
    // The server's emoji came as a list, read once, and no name was asked about one by one.
    assert!(asked("/emoji/name/partyparrot").is_empty());
}

/// What the shell is told when it says which people are on screen: their names, if chatd has them.
fn named(world: &World, ids: &[&str]) -> Vec<String> {
    let people = ids.iter().map(|id| world.key(id)).collect();
    match world.ask(Request::Watch(Watching { people, ..Watching::default() })) {
        Response::Watching { people, .. } => {
            let mut names: Vec<String> = people.into_iter().map(|person| person.name).collect();
            names.sort();
            names
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn everyone_who_reacted_is_a_known_person_even_if_they_never_wrote() {
    let world = World::start();
    world.ready();
    world.until("the newest page", || Some(world.messages("c_town")).filter(|messages| messages.len() >= 5));
    // The trail bot only reacted: its name is what a reaction's tooltip says, not Someone.
    assert_eq!(named(&world, &["u_bot"]), ["trailbot"]);

    // The same for a reaction that arrives live from someone not seen before.
    let post = json!({"id": "live2", "create_at": 1_760_000_050_000_i64, "user_id": "u_robin", "channel_id": "c_town", "message": "hi", "metadata": {}});
    world.fake.push("posted", json!({"post": post.to_string()}), "c_town");
    world.until("the message", || world.message("c_town", "live2"));
    assert!(named(&world, &["u_late"]).is_empty(), "not known before they react");
    world.fake.push("reaction_added", json!({"reaction": json!({"user_id": "u_late", "post_id": "live2", "emoji_name": "tada"}).to_string()}), "c_town");
    world.until("the reaction", || world.message("c_town", "live2").filter(|message| !message.reactions.is_empty()));
    assert_eq!(named(&world, &["u_late"]), ["Late Comer"]);
}

#[test]
fn a_page_full_of_custom_emoji_shows_every_one_and_a_new_one_shows_at_once() {
    let world = World::start();
    world.ready();
    let town = world.until("the newest page", || Some(world.messages("c_town")).filter(|messages| messages.len() >= 5));
    // Forty different custom emoji on one message, more than a page may ask the server about one by
    // one. Each is a picture, because the server's list was read once.
    let many = town.iter().find(|message| message.id == "p6").unwrap();
    assert_eq!(many.reactions.len(), 40);
    for (at, reaction) in many.reactions.iter().enumerate() {
        let want = format!("emoji:many{:02}:em_m{:02}", at + 1, at + 1);
        assert_eq!(reaction.file.as_ref().map(|file| file.id.as_str()), Some(want.as_str()), "{}", reaction.emoji);
    }
    assert!(world.fake.calls("GET", "/emoji/name/many01").is_empty(), "no name was asked about one by one");
    assert!(world.fake.calls("GET", "/emoji").len() >= 2, "a page of 30 is not the end of the list");

    // A name that is not in the list stays text, and is not asked about.
    world.fake.push("posted", json!({"post": json!({"id": "live3", "create_at": 1_760_000_050_000_i64, "user_id": "u_robin", "channel_id": "c_town", "message": "not :nosuchemoji: here", "metadata": {}}).to_string()}), "c_town");
    let plain = world.until("the message", || world.message("c_town", "live3"));
    assert!(plain.spans.iter().all(|span| !matches!(span.style, Style::Emoji { .. })));
    assert!(world.fake.calls("GET", "/emoji/name/nosuchemoji").is_empty());

    // An emoji the server announces is known from then on.
    world.fake.fresh.lock().unwrap().push(json!({"id": "em_fresh", "name": "fresh", "delete_at": 0}));
    world.fake.push("emoji_added", json!({"emoji": json!({"id": "em_fresh", "name": "fresh"}).to_string()}), "");
    sleep(Duration::from_millis(300));
    world.fake.push("posted", json!({"post": json!({"id": "live4", "create_at": 1_760_000_060_000_i64, "user_id": "u_robin", "channel_id": "c_town", "message": "new :fresh:", "metadata": {}}).to_string()}), "c_town");
    let fresh = world.until("the message", || world.message("c_town", "live4"));
    assert!(fresh.spans.iter().any(|span| matches!(&span.style, Style::Emoji { file } if file.id == "emoji:fresh:em_fresh")), "{:?}", fresh.spans);
}

/// Chooses how Mattermost people are named, as the Settings window does.
fn name_people(world: &World, how: &str) {
    let set = Request::Set { scope: String::new(), key: "mattermost_names".into(), value: (how != "full").then(|| how.to_owned()) };
    assert_eq!(world.ask(set), Response::Ok);
}

#[test]
fn people_can_go_by_their_user_names_and_back_and_what_is_stored_follows() {
    let world = World::start();
    world.ready();
    world.until("the newest page", || Some(world.messages("c_town")).filter(|messages| messages.len() >= 5));
    let sender = |id: &str| world.message("c_town", id).unwrap_or_else(|| panic!("no message {id}")).sender.name;
    // By full name to begin with, as they always were.
    assert_eq!((sender("p1").as_str(), world.conversation("c_dm").unwrap().title.as_str()), ("Robin Vale", "Robin Vale"));
    assert_eq!(named(&world, &["u_robin"]), ["Robin Vale"]);

    name_people(&world, "username");
    // Messages already stored, a chat's title, the people list, a quote of someone: all follow, with
    // no reconnect and no message read again.
    world.until("the senders to be renamed", || (sender("p1") == "robin").then_some(()));
    let replied = world.until("the thread", || world.messages("c_town:p1").into_iter().find(|message| message.id == "p4"));
    assert_eq!(replied.sender.name, "ines", "a sender with only a nickname goes by the user name too, in a thread as well");
    world.until("the chat to be renamed", || (world.conversation("c_dm").unwrap().title == "robin").then_some(()));
    assert_eq!(named(&world, &["u_robin"]), ["robin"]);

    // What arrives next goes by the user name as well.
    let post = json!({"id": "live5", "create_at": 1_760_000_070_000_i64, "user_id": "u_robin", "channel_id": "c_town", "message": "hello", "metadata": {}});
    world.fake.push("posted", json!({"post": post.to_string()}), "c_town");
    assert_eq!(world.until("the message", || world.message("c_town", "live5")).sender.name, "robin");

    // And back.
    name_people(&world, "full");
    world.until("the senders to be named in full", || (sender("p1") == "Robin Vale" && sender("live5") == "Robin Vale").then_some(()));
    world.until("the chat to be named in full", || (world.conversation("c_dm").unwrap().title == "Robin Vale").then_some(()));
}

#[test]
fn a_thread_is_a_conversation_of_its_own_with_its_root_and_replies() {
    let world = World::start();
    world.ready();
    let town = world.until("the newest page", || Some(world.messages("c_town")).filter(|messages| messages.len() >= 5));
    let thread = "c_town:p1";

    // The summary on the root opens it: the root, then the reply, read whole.
    assert_eq!(town.iter().find(|message| message.id == "p1").unwrap().thread.as_ref().unwrap().id, thread);
    let read = world.until("the thread", || Some(world.messages(thread)).filter(|found| found.len() == 2));
    assert_eq!(read.iter().map(|message| (message.id.as_str(), message.sender.name.as_str())).collect::<Vec<_>>(), [("p1", "Robin Vale"), ("p4", "Ines")]);
    let row = world.until("the thread's row", || world.conversation(thread));
    assert_eq!((row.kind, row.title.as_str(), row.parent.as_deref(), row.root.as_deref()), (ConversationKind::Thread, "Thread in Town Square", Some("c_town"), Some("p1")));
    assert!(world.fake.calls("GET", "/posts/p1/thread").len() == 1);

    // A reply sent from the thread goes under its root, shows in the thread, and counts on the root.
    let asked = Request::Send { conversation: world.key(thread), client_id: "client-t1".into(), text: "me too".into(), reply_to: Some("p1".into()), with: Default::default() };
    let Response::Sent { .. } = world.ask(asked) else { panic!("not sent") };
    let posted = world.until("the post", || world.fake.calls("POST", "/posts").pop());
    assert_eq!((posted.body["channel_id"].as_str(), posted.body["root_id"].as_str()), (Some("c_town"), Some("p1")));
    world.until("the reply in the thread", || world.message(thread, "newpost1"));
    assert!(world.message("c_town", "newpost1").is_none(), "a reply is not in the channel");
    let counted = world.until("the root's count", || world.message("c_town", "p1")?.thread.filter(|summary| summary.replies == 2));
    assert_eq!(counted.id, thread);
    // Answered once and heard of once on the socket: counted once.
    sleep(Duration::from_millis(500));
    assert_eq!(world.message("c_town", "p1").unwrap().thread.unwrap().replies, 2);

    // A reply from someone else arrives live in the thread, counts on the root, and is not in the channel.
    let reply = json!({"id": "live6", "create_at": 1_760_000_080_000_i64, "user_id": "u_ines", "channel_id": "c_town", "root_id": "p1", "message": "and me", "metadata": {}});
    world.fake.push("posted", json!({"post": reply.to_string()}), "c_town");
    world.until("the live reply in the thread", || world.message(thread, "live6"));
    assert!(world.message("c_town", "live6").is_none());
    world.until("the root's count", || world.message("c_town", "p1")?.thread.filter(|summary| summary.replies == 3));

    // A reaction on a reply goes to the reply, and one on the root to the root in both places.
    let react = |post: &str| json!({"reaction": json!({"user_id": "u_ines", "post_id": post, "emoji_name": "tada"}).to_string()});
    world.fake.push("reaction_added", react("live6"), "c_town");
    world.until("the reaction on the reply", || world.message(thread, "live6").filter(|message| message.reactions.len() == 1));
    world.fake.push("reaction_added", react("p1"), "c_town");
    world.until("the reaction on the root in the thread", || world.message(thread, "p1").filter(|message| message.reactions.len() == 1));
    world.until("the reaction on the root in the channel", || world.message("c_town", "p1").filter(|message| message.reactions.len() == 1));

    // A reply taken away is taken off the count.
    world.fake.push("post_deleted", json!({"post": reply.to_string()}), "c_town");
    world.until("the reply to go", || world.message(thread, "live6").is_none().then_some(()));
    world.until("the root's count", || world.message("c_town", "p1")?.thread.filter(|summary| summary.replies == 2));

    // A thread is read whole: there is nothing older to ask for, and marking it read asks nothing.
    let before = world.fake.calls.lock().unwrap().len();
    assert_eq!(world.ask(Request::MarkRead { conversation: world.key(thread), message_id: "p4".into() }), Response::Ok);
    sleep(Duration::from_millis(300));
    assert_eq!(world.fake.calls.lock().unwrap().len(), before, "a thread has no read marker to move");
}

#[test]
fn the_picker_lists_the_servers_emoji_and_reactions_may_use_them() {
    let world = World::start();
    world.ready();
    let account = world.key("c_town").account();
    let page = |query: &str, cursor: Option<String>| match world.ask(Request::Catalog { refresh: false, account: account.clone(), kind: protocol::CatalogKind::Emoji, space: None, query: query.into(), cursor }) {
        Response::Catalog { items, cursor } => (items, cursor),
        other => panic!("{other:?}"),
    };
    // Every one the server has, by name, a page at a time, each with its picture.
    let (first, next) = page("", None);
    assert_eq!(first.len(), 42, "two named and forty numbered");
    assert!(next.is_none());
    assert_eq!(first[0].name, ":many01:");
    assert_eq!(first[0].file.as_ref().map(|file| file.id.as_str()), Some("emoji:many01:em_m01"));
    assert!(first.iter().any(|item| item.name == ":partyparrot:"));
    // Narrowed by what was typed, colons and capitals ignored.
    let (found, _) = page(":Parrot", None);
    assert_eq!(found.iter().map(|item| item.name.as_str()).collect::<Vec<_>>(), [":partyparrot:"]);
    // A picked emoji is a picture the shell can fetch.
    assert!(fetched(&world, "emoji:partyparrot:em_parrot").path.is_some());

    world.until("history", || Some(world.messages("c_town")).filter(|messages| messages.len() >= 5));
    // The conversation takes the server's emoji as reactions, beside the standard ones.
    match world.ask(Request::Reactions { conversation: world.key("c_town") }) {
        Response::Reactions { rules, .. } => assert_eq!(rules.custom, protocol::EmojiScope::All),
        other => panic!("{other:?}"),
    }
    let react = |emoji: &str| world.ask(Request::React { conversation: world.key("c_town"), message_id: "p5".into(), emoji: emoji.into(), on: true, burst: false });
    assert_eq!(react("emoji:partyparrot:em_parrot"), Response::Ok);
    assert_eq!(world.fake.calls("POST", "/reactions").pop().unwrap().body["emoji_name"], "partyparrot");
    assert_eq!(react("\u{1F389}"), Response::Ok);
    assert_eq!(world.fake.calls("POST", "/reactions").pop().unwrap().body["emoji_name"], "tada");
    // One Slack's table lacks still has a name, from the full list: a beetle is `beetle`.
    assert_eq!(react("\u{1FAB2}"), Response::Ok);
    assert_eq!(world.fake.calls("POST", "/reactions").pop().unwrap().body["emoji_name"], "beetle");
    // A standard emoji this server's own list lacks is turned down by the server, and says so in words.
    let beans = react("\u{1FAD8}");
    assert!(matches!(beans, Response::Error { code: ErrorCode::Refused, ref detail } if detail == "This Mattermost server does not have that emoji."), "{beans:?}");
    // Something that is no emoji at all is refused in words, and nothing is sent.
    let sent = world.fake.calls("POST", "/reactions").len();
    let refused = react("\u{e000}");
    assert!(matches!(refused, Response::Error { code: ErrorCode::Refused, ref detail } if detail.contains("name of that emoji")), "{refused:?}");
    assert_eq!(world.fake.calls("POST", "/reactions").len(), sent);
}

#[test]
fn a_direct_chat_names_every_message_as_for_the_user() {
    let world = World::start();
    world.ready();
    let chat = world.until("the chat", || Some(world.messages("c_dm")).filter(|messages| messages.len() == 2));
    assert!(chat.iter().find(|message| message.id == "d1").unwrap().mentions_me);
    assert!(!chat.iter().find(|message| message.id == "d2").unwrap().mentions_me);
}

#[test]
fn live_events_arrive_edit_and_delete_and_react() {
    let world = World::start();
    world.ready();
    world.until("history", || Some(world.messages("c_town")).filter(|messages| messages.len() >= 5));
    let post = |id: &str, user: &str, text: &str| json!({"id": id, "create_at": 1_760_000_050_000_i64, "user_id": user, "channel_id": "c_town", "message": text, "metadata": {}});

    world.fake.push("posted", json!({"post": post("live1", "u_robin", "hello **there** @sam").to_string(), "mentions": "[\"u_me\"]"}), "c_town");
    let live = world.until("the live message", || world.message("c_town", "live1"));
    assert_eq!(live.text, "hello there @sam");
    assert!(live.mentions_me);
    assert_eq!(world.conversation("c_town").unwrap().unread, 3, "a new message counts as unread");

    let edited = json!({"id": "live1", "create_at": 1_760_000_050_000_i64, "edit_at": 1_760_000_060_000_i64, "user_id": "u_robin", "channel_id": "c_town", "message": "hello again", "metadata": {}});
    world.fake.push("post_edited", json!({"post": edited.to_string()}), "c_town");
    world.until("the edit", || world.message("c_town", "live1").filter(|message| message.text == "hello again" && message.edited));

    world.fake.push("reaction_added", json!({"reaction": json!({"user_id": "u_ines", "post_id": "live1", "emoji_name": "tada"}).to_string()}), "c_town");
    world.until("the reaction", || world.message("c_town", "live1").filter(|message| message.reactions.len() == 1 && message.reactions[0].emoji == "\u{1F389}"));
    world.fake.push("reaction_removed", json!({"reaction": json!({"user_id": "u_ines", "post_id": "live1", "emoji_name": "tada"}).to_string()}), "c_town");
    world.until("the reaction to go", || world.message("c_town", "live1").filter(|message| message.reactions.is_empty()));

    // A channel the user is added to appears without a restart.
    world.fake.push("channel_created", json!({"channel_id": "c_fern"}), "c_fern");
    world.until("the tree to be read again", || (world.fake.calls("GET", "/users/me/channels").len() >= 2).then_some(()));
    // The user reading a channel elsewhere clears its count here.
    world.fake.read.lock().unwrap().push("c_town".to_owned());
    world.fake.push("channel_viewed", json!({"channel_id": "c_town"}), "");
    world.until("the count to clear", || world.conversation("c_town").filter(|row| row.unread == 0).map(|_| ()));

    world.fake.push("post_deleted", json!({"post": post("live1", "u_robin", "").to_string()}), "c_town");
    world.until("the delete", || world.message("c_town", "live1").is_none().then_some(()));
}

#[test]
fn sending_editing_deleting_reacting_and_reading_go_to_the_server() {
    let world = World::start();
    world.ready();
    world.until("history", || Some(world.messages("c_town")).filter(|messages| messages.len() >= 5));
    let town = world.key("c_town");

    // Into the channel: a new post, under no root.
    let asked = Request::Send { conversation: town.clone(), client_id: "client-9".into(), text: "on my way **now**".into(), reply_to: None, with: Default::default() };
    let Response::Sent { message } = world.ask(asked) else { panic!("not sent") };
    assert_eq!(message.client_id.as_deref(), Some("client-9"));
    let sent = world.until("the post to be accepted", || world.message("c_town", "newpost1"));
    assert!(sent.outgoing && sent.text == "on my way now");
    assert_eq!(world.messages("c_town").iter().filter(|message| message.id == "newpost1").count(), 1, "the echo on the socket is not a second message");
    let posted = world.fake.calls("POST", "/posts").pop().unwrap();
    assert_eq!(posted.body["message"], "on my way **now**", "the markdown goes as typed");
    assert_eq!((posted.body["channel_id"].as_str(), posted.body["root_id"].as_str(), posted.body["pending_post_id"].as_str()), (Some("c_town"), Some(""), Some("u_me:client-9")));

    let edit = Request::Edit { conversation: town.clone(), message_id: "p3".into(), text: "good morning, again".into(), spans: Vec::new(), suppress_embeds: false, keep_attachments: None };
    assert_eq!(world.ask(edit), Response::Ok);
    assert_eq!(world.fake.calls("PUT", "/posts/p3/patch").pop().unwrap().body["message"], "good morning, again");
    world.until("the edit to show", || world.message("c_town", "p3").filter(|message| message.text == "good morning, again"));

    assert_eq!(world.ask(Request::React { conversation: town.clone(), message_id: "p5".into(), emoji: "\u{1F440}".into(), on: true, burst: false }), Response::Ok);
    assert_eq!(world.fake.calls("POST", "/reactions").pop().unwrap().body["emoji_name"], "eyes");
    assert_eq!(world.ask(Request::React { conversation: town.clone(), message_id: "p5".into(), emoji: "\u{1F440}".into(), on: false, burst: false }), Response::Ok);
    assert_eq!(world.fake.calls("DELETE", "/users/u_me/posts/p5/reactions/eyes").len(), 1);

    // A custom emoji is reacted with as the shell has it: its file's id, or `:name:`.
    for spelled in ["emoji:mycustom:em_my", ":mycustom:"] {
        assert_eq!(world.ask(Request::React { conversation: town.clone(), message_id: "p5".into(), emoji: spelled.into(), on: true, burst: false }), Response::Ok, "{spelled}");
        assert_eq!(world.fake.calls("POST", "/reactions").pop().unwrap().body["emoji_name"], "mycustom", "{spelled}");
    }

    // Mattermost deletes for everyone only.
    let alone = world.ask(Request::Delete { conversation: town.clone(), message_id: "p3".into(), scope: protocol::DeleteScope::Me });
    assert!(matches!(alone, Response::Error { code: ErrorCode::Refused, .. }), "{alone:?}");
    assert_eq!(world.ask(Request::Delete { conversation: town.clone(), message_id: "p3".into(), scope: protocol::DeleteScope::Everyone }), Response::Ok);
    world.until("the delete to show", || world.message("c_town", "p3").is_none().then_some(()));

    assert_eq!(world.ask(Request::MarkRead { conversation: town, message_id: "p5".into() }), Response::Ok);
    let viewed = world.until("the channel to be marked read", || world.fake.calls("POST", "/channels/members/u_me/view").pop());
    assert_eq!(viewed.body["channel_id"], "c_town");
}

#[test]
fn files_and_pictures_are_uploaded_then_named_by_one_post() {
    let world = World::start();
    world.ready();
    world.until("history", || Some(world.messages("c_town")).filter(|messages| messages.len() >= 5));
    let town = world.key("c_town");
    let dir = world.dir.with_extension("uploads-test");
    std::fs::create_dir_all(&dir).unwrap();
    let (notes, photo, clip) = (dir.join("notes.txt"), dir.join("photo.png"), dir.join("clip.mp4"));
    std::fs::write(&notes, b"hello files").unwrap();
    std::fs::write(&photo, b"\x89PNG\r\n\x1a\nnot-really-png").unwrap();
    std::fs::write(&clip, b"video-bytes").unwrap();

    let file = |path: &std::path::Path| protocol::OutgoingFile {
        alt: String::new(),
        path: path.to_string_lossy().into_owned(),
        name: String::new(),
        spoiler: false,
        as_file: false,
        original: false,
        view_once: false,
        media: None,
    };
    let with = protocol::Outgoing { files: vec![file(&notes), file(&photo), file(&clip)], ..Default::default() };
    let asked = Request::Send { conversation: town.clone(), client_id: "client-files".into(), text: "take a look".into(), reply_to: None, with };
    let Response::Sent { message: pending } = world.ask(asked) else { panic!("not sent") };
    assert_eq!(pending.attachments.iter().map(|attachment| attachment.name.as_str()).collect::<Vec<_>>(), ["notes.txt", "photo.png", "clip.mp4"]);

    // Each file goes up on its own, with the channel and the session, before one post names them all.
    let uploaded = world.until("the three files to be uploaded", || {
        let uploads = world.fake.uploads.lock().unwrap();
        (uploads.len() == 3).then(|| uploads.clone())
    });
    assert_eq!(uploaded.iter().map(|upload| upload.filename.as_str()).collect::<Vec<_>>(), ["notes.txt", "photo.png", "clip.mp4"]);
    assert_eq!(uploaded.iter().map(|upload| upload.bytes.as_slice()).collect::<Vec<_>>(), [&b"hello files"[..], &b"\x89PNG\r\n\x1a\nnot-really-png"[..], &b"video-bytes"[..]]);
    assert!(uploaded.iter().all(|upload| upload.channel_id == "c_town"));
    assert!(world.fake.calls("POST", "/files").iter().all(|call| call.bearer == SESSION));
    let posted = world.until("the post naming the files", || world.fake.calls("POST", "/posts").pop());
    assert_eq!(posted.body["message"], "take a look");
    assert_eq!(posted.body["file_ids"], json!(["f_upload1", "f_upload2", "f_upload3"]));

    let settled = world.until("the sent message", || world.message("c_town", "newpost1"));
    assert!(settled.outgoing && settled.client_id.as_deref() == Some("client-files"));
    assert_eq!(settled.text, "take a look");
    let shown: Vec<(&str, &str, protocol::MediaKind)> = settled.attachments.iter().map(|attachment| (attachment.name.as_str(), attachment.file.id.as_str(), attachment.file.kind)).collect();
    assert_eq!(
        shown,
        [
            ("notes.txt", "file:f_upload1", protocol::MediaKind::File),
            ("photo.png", "file:f_upload2", protocol::MediaKind::Image),
            ("clip.mp4", "file:f_upload3", protocol::MediaKind::Video),
        ]
    );
    assert_eq!(settled.attachments[1].mime, "image/png");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn silent_pages_cache_empty_thread_probes_and_clear_removed_last_replies() {
    let world = World::spawn_with(true, |fake| {
        fake.omit_reply_counts.store(true, Ordering::Relaxed);
    });
    world.ready();

    // First load of a silent page: history arrives and background probing discovers p1's reply
    // while caching empty roots (p2, p3, p5, p6).
    let town = world.key("c_town");
    world.until("p1 thread discovered in background", || {
        world.message("c_town", "p1")?.thread.filter(|summary| summary.replies == 1)
    });
    world.until("empty root p3 probed once", || {
        (world.fake.calls("GET", "/posts/p3/thread").len() == 1).then_some(())
    });
    assert!(world.message("c_town", "p3").unwrap().thread.is_none());

    // Second load of the same silent page must not re-probe roots already confirmed empty.
    let pages_before = world.fake.calls("GET", "/channels/c_town/posts").len();
    let _ = world.ask(Request::Messages { conversation: town.clone(), page: Page::After { id: "p6".into() }, limit: 50 });
    world.until("second page load", || {
        (world.fake.calls("GET", "/channels/c_town/posts").len() > pages_before).then_some(())
    });
    sleep(Duration::from_millis(400));
    assert_eq!(world.fake.calls("GET", "/posts/p3/thread").len(), 1, "empty root p3 must not be re-probed on a second page load");
    assert_eq!(world.fake.calls("GET", "/posts/p5/thread").len(), 1, "empty root p5 must not be re-probed on a second page load");
    assert_eq!(world.message("c_town", "p1").unwrap().thread.unwrap().replies, 1, "p1 keeps its thread chip");

    // A new live reply on a cached-empty root invalidates its empty cache and gives it a chip;
    // deleting that last reply clears the chip back to None.
    let new_reply = json!({
        "id": "live_p3_1", "create_at": 1_760_000_090_000_i64, "user_id": "u_ines",
        "channel_id": "c_town", "root_id": "p3", "message": "first reply on p3", "metadata": {}
    });
    world.fake.push("posted", json!({"post": new_reply.to_string()}), "c_town");
    world.until("p3 gets a thread chip from the new reply", || {
        world.message("c_town", "p3")?.thread.filter(|summary| summary.replies == 1)
    });
    world.fake.push("post_deleted", json!({"post": new_reply.to_string()}), "c_town");
    world.until("removing the last reply clears p3's thread chip", || {
        world.message("c_town", "p3").filter(|m| m.thread.is_none()).map(|_| ())
    });

    // Reloading a visible thread whose last reply was removed on the server also clears the root's chip
    // instead of keeping the stale stored summary.
    world.fake.deleted_replies.lock().unwrap().insert("p4".into());
    let _ = world.ask(Request::Messages { conversation: world.key("c_town:p1"), page: Page::Before { id: "p1".into() }, limit: 50 });
    world.until("reloading empty thread clears p1's thread chip", || {
        world.message("c_town", "p1").filter(|m| m.thread.is_none()).map(|_| ())
    });

    // Another silent page load does not resurrect either cleared thread or re-probe them.
    let p1_probes = world.fake.calls("GET", "/posts/p1/thread").len();
    let pages_before = world.fake.calls("GET", "/channels/c_town/posts").len();
    let _ = world.ask(Request::Messages { conversation: town, page: Page::After { id: "p6".into() }, limit: 50 });
    world.until("third page load", || {
        (world.fake.calls("GET", "/channels/c_town/posts").len() > pages_before).then_some(())
    });
    sleep(Duration::from_millis(400));
    assert!(world.message("c_town", "p1").unwrap().thread.is_none());
    assert!(world.message("c_town", "p3").unwrap().thread.is_none());
    assert_eq!(world.fake.calls("GET", "/posts/p1/thread").len(), p1_probes, "cleared p1 thread is cached empty");
    assert_eq!(world.fake.calls("GET", "/posts/p3/thread").len(), 1, "cleared p3 thread stays cached empty");
}

#[test]
fn a_session_the_server_has_ended_asks_to_sign_in_again() {
    let world = World::spawn(true);
    // The session the fake knows is not the one chatd was handed.
    world.child_session_is_stale();
}

impl World {
    /// Restarts chatd with a token the fake does not accept, which is what an ended session is.
    fn child_session_is_stale(&self) {
        let fake = &self.fake;
        let dir = std::path::absolute(format!("{}-stale", self.dir.display())).unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        let mut stale = session(fake);
        stale["token"] = json!("an-old-token-the-server-forgot");
        let mut child = Command::new(std::env::var("CHATD_TEST_BIN").unwrap_or_else(|_| env!("CARGO_BIN_EXE_chatd").to_owned()))
            .env("TINYCLIENT_DIR", &dir)
            .env("TINYCLIENT_SESSION_MATTERMOST", stale.to_string())
            .env_remove("TINYCLIENT_SESSION_DISCORD")
            .env_remove("TINYCLIENT_SESSION_SLACK")
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while ChatStream::connect(&dir.join("chat.sock")).is_err() {
            assert!(Instant::now() < deadline, "chatd did not open its socket");
            sleep(Duration::from_millis(10));
        }
        let status = || {
            let mut stream = ChatStream::connect(&dir.join("chat.sock")).unwrap();
            write_frame(&mut stream, &Request::Status).unwrap();
            match read_frame::<Response>(&mut stream).unwrap() {
                Response::Status { accounts, .. } => accounts.into_iter().find(|account| account.key.network == Network::Mattermost),
                other => panic!("{other:?}"),
            }
        };
        let deadline = Instant::now() + Duration::from_secs(20);
        let account = loop {
            if let Some(account) = status().filter(|account| account.link == Link::Expired) {
                break account;
            }
            assert!(Instant::now() < deadline, "the account never said its session ended");
            sleep(Duration::from_millis(40));
        };
        assert_eq!(account.link, Link::Expired);
        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_dir_all(&dir);
    }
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
fn opening_a_mattermost_thread_reports_checking_then_current() {
    let world = World::start();
    world.ready();
    let thread = world.key("c_town:p1");
    let gate = Gate::new();
    *world.fake.gate.lock().unwrap() = Some(("/api/v4/posts/p1/thread".to_owned(), gate.clone()));
    let mut seq = history_seq(&world);
    let answer = world.ask(Request::Messages { conversation: thread.clone(), page: Page::Newest, limit: 10 });
    assert!(matches!(answer, Response::Messages { .. }), "{answer:?}");
    wait_history_check(&world, &mut seq, &thread, HistoryCheck::Checking);
    gate.release();
    wait_history_check(&world, &mut seq, &thread, HistoryCheck::Current);
}

#[test]
fn opening_a_mattermost_channel_reports_failed_when_the_server_errors() {
    let world = World::start();
    world.ready();
    let channel = world.key("c_town");
    *world.fake.fail.lock().unwrap() = Some("/channels/c_town/posts".to_owned());
    let gate = Gate::new();
    *world.fake.gate.lock().unwrap() = Some(("/api/v4/channels/c_town/posts".to_owned(), gate.clone()));
    let mut seq = history_seq(&world);
    let answer = world.ask(Request::Messages { conversation: channel.clone(), page: Page::Newest, limit: 10 });
    assert!(matches!(answer, Response::Messages { .. }), "{answer:?}");
    wait_history_check(&world, &mut seq, &channel, HistoryCheck::Checking);
    gate.release();
    wait_history_check(&world, &mut seq, &channel, HistoryCheck::Failed);
}
