//! A loopback Slack a scratch chatd serves for the inbox-thread-activity scenario.
//!
//! `TINYCLIENT_SLACK_FAKE=1` or `TINYCLIENT_PROVE=inbox-thread-activity` with `TINYCLIENT_DIR`
//! set makes chatd bind an HTTP API and a websocket on loopback, point this process's Slack
//! session at them, and keep serving the core. The fake holds one workspace with one channel,
//! one thread and one `thread_v2` activity item; its address is written to `slack-fake.json` in
//! the support directory so a driver can wait for it and read where it listens.

use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tungstenite::Message;

const ACCOUNT: &str = "T0PROOF";
const TEAM: &str = "Proof Workspace";
const ME: &str = "U0ME";
const PAT: &str = "U0PAT";
const CHANNEL: &str = "C0INBOX";
const CHANNEL_NAME: &str = "inbox-proof";

struct World {
    root: String,
    reply: String,
    now: i64,
}

pub struct Fake {
    pub api: String,
    pub socket: String,
}

/// True when this process was asked for the fake Slack.
pub fn requested() -> bool {
    std::env::var("TINYCLIENT_PROVE").ok().as_deref() == Some("inbox-thread-activity")
        || std::env::var_os("TINYCLIENT_SLACK_FAKE").is_some()
}

/// Binds the fake on loopback, writes its address to `TINYCLIENT_DIR/slack-fake.json`, and points
/// this process's Slack session and adapter at it. Keeps the listener threads running.
pub fn start() -> Result<Fake, String> {
    if std::env::var_os("TINYCLIENT_DIR").is_none() {
        return Err("a scratch directory (TINYCLIENT_DIR) is required".to_owned());
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|err| err.to_string())?
        .as_secs() as i64;
    let world = Arc::new(World {
        root: format!("{now}.000100"),
        reply: format!("{now}.000200"),
        now,
    });

    let http = TcpListener::bind("127.0.0.1:0").map_err(|err| format!("http bind: {err}"))?;
    let http_port = http.local_addr().map_err(|err| format!("http addr: {err}"))?.port();
    let ws = TcpListener::bind("127.0.0.1:0").map_err(|err| format!("socket bind: {err}"))?;
    let ws_port = ws.local_addr().map_err(|err| format!("socket addr: {err}"))?.port();
    let api = format!("http://127.0.0.1:{http_port}/");
    let socket = format!("ws://127.0.0.1:{ws_port}/");

    let http_world = world.clone();
    std::thread::Builder::new()
        .name("slack-fake-http".into())
        .spawn(move || serve_http(http, http_world))
        .map_err(|err| format!("http thread: {err}"))?;
    std::thread::Builder::new()
        .name("slack-fake-socket".into())
        .spawn(move || serve_socket(ws))
        .map_err(|err| format!("socket thread: {err}"))?;

    let session = json!({
        "token": "xoxc-proof",
        "cookie": "xoxd-proof",
        "url": api,
        "team_id": ACCOUNT,
        "name": TEAM,
        "user_agent": "TinyClientProof/1",
    })
    .to_string();
    std::env::set_var("TINYCLIENT_SESSION_SLACK", &session);
    std::env::set_var("TINYCLIENT_SLACK_API", &api);
    std::env::set_var("TINYCLIENT_SLACK_SOCKET", &socket);

    let path = protocol::support_dir().join("slack-fake.json");
    let body = json!({"api": api, "socket": socket}).to_string();
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, body).map_err(|err| format!("{}: {err}", tmp.display()))?;
    std::fs::rename(&tmp, &path).map_err(|err| format!("{}: {err}", path.display()))?;
    Ok(Fake { api, socket })
}

fn serve_socket(listener: TcpListener) {
    for stream in listener.incoming().flatten() {
        std::thread::spawn(move || {
            let Ok(mut socket) = tungstenite::accept(stream) else { return };
            loop {
                match socket.read() {
                    Ok(Message::Close(_)) | Err(_) => break,
                    Ok(_) => {}
                }
            }
        });
    }
}

fn serve_http(listener: TcpListener, world: Arc<World>) {
    for stream in listener.incoming().flatten() {
        let world = world.clone();
        std::thread::spawn(move || handle_http(stream, &world));
    }
}

fn handle_http(mut stream: TcpStream, world: &World) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let Some((path, body)) = read_request(&mut stream) else { return };
    let clean = path.split(['?', '#']).next().unwrap_or("");
    let answer = if let Some(rest) = clean.strip_prefix("/api/") {
        api(rest, &body, world)
    } else if clean.contains("/users/info") {
        json!({"ok": true, "results": []})
    } else {
        json!({"ok": true})
    };
    let text = answer.to_string();
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        text.len(),
        text
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
}

fn read_request(stream: &mut TcpStream) -> Option<(String, Vec<u8>)> {
    let mut buf = Vec::new();
    let mut head = [0u8; 4096];
    let split = loop {
        if let Some(at) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break at;
        }
        let n = stream.read(&mut head).ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&head[..n]);
        if buf.len() > 1024 * 1024 {
            return None;
        }
    };
    let headers = String::from_utf8_lossy(&buf[..split]).into_owned();
    let path = headers.lines().next()?.split_whitespace().nth(1)?.to_owned();
    let mut length = 0usize;
    for line in headers.lines().skip(1) {
        if let Some((name, value)) = line.split_once(':') {
            if name.trim().eq_ignore_ascii_case("content-length") {
                length = value.trim().parse().unwrap_or(0);
            }
        }
    }
    let mut body = buf[split + 4..].to_vec();
    while body.len() < length {
        let n = stream.read(&mut head).ok()?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&head[..n]);
    }
    body.truncate(length);
    Some((path, body))
}

fn api(method: &str, body: &[u8], world: &World) -> Value {
    let params = form_params(body);
    let param = |name: &str| params.iter().find(|(key, _)| key == name).map(|(_, value)| value.as_str()).unwrap_or("");
    match method {
        "auth.test" => json!({
            "ok": true, "user_id": ME, "user": "proof-me", "team": TEAM, "team_id": ACCOUNT,
            "url": format!("https://{CHANNEL_NAME}.slack.com/"),
        }),
        "team.info" => json!({
            "ok": true,
            "team": {"id": ACCOUNT, "name": TEAM, "domain": "proof", "icon": {"image_default": true}},
        }),
        "client.counts" => json!({
            "ok": true,
            "channels": [{
                "id": CHANNEL, "mention_count": 0, "has_unreads": false,
                "last_read": world.root, "latest": world.reply, "updated": world.root,
            }],
            "mpims": [], "ims": [], "threads": [],
        }),
        "users.conversations" => json!({
            "ok": true,
            "channels": [channel(world)],
            "response_metadata": {"next_cursor": ""},
        }),
        "conversations.info" => json!({"ok": true, "channel": channel(world)}),
        "users.channelSections.list" => json!({"ok": true, "channel_sections": []}),
        "users.prefs.get" => json!({
            "ok": true,
            "prefs": {"muted_channels": "", "highlight_words": "", "threads_everything": false},
        }),
        "users.info" => {
            let id = if param("user").is_empty() { ME } else { param("user") };
            json!({"ok": true, "user": user(id)})
        }
        "conversations.history" => history(&param("latest"), &param("oldest"), world),
        "conversations.replies" => json!({
            "ok": true,
            "messages": [root_message(world), reply_message(world)],
            "response_metadata": {"next_cursor": ""},
        }),
        "activity.feed" => json!({
            "ok": true,
            "items": [activity_item(world)],
            "response_metadata": {"next_cursor": ""},
        }),
        "activity.mark" | "conversations.mark" | "subscriptions.thread.mark" | "users.setPresence" => {
            json!({"ok": true})
        }
        "drafts.list" => json!({"ok": true, "drafts": []}),
        "dnd.info" => json!({"ok": true, "dnd_enabled": false, "snooze_enabled": false}),
        "usergroups.list" => json!({"ok": true, "usergroups": []}),
        "messages.list" => json!({"ok": true, "messages_data": {}}),
        "users.list" => json!({"ok": true, "members": [], "response_metadata": {"next_cursor": ""}}),
        _ => json!({"ok": true}),
    }
}

fn channel(world: &World) -> Value {
    json!({
        "id": CHANNEL,
        "name": CHANNEL_NAME,
        "is_channel": true,
        "is_private": false,
        "is_im": false,
        "is_mpim": false,
        "is_archived": false,
        "is_member": true,
        "topic": {"value": "Proof channel"},
        "purpose": {"value": "Proof channel"},
        "updated": world.root,
    })
}

fn user(id: &str) -> Value {
    let (name, full) = match id {
        ME => ("Ada Proof", "Ada Proof"),
        PAT => ("Pat Thread", "Pat Thread"),
        _ => ("Proof Person", "Proof Person"),
    };
    json!({
        "id": id,
        "team_id": ACCOUNT,
        "name": name.to_lowercase().replace(' ', "."),
        "real_name": full,
        "is_bot": false,
        "profile": {
            "display_name": name,
            "real_name": full,
            "image_72": "",
            "image_192": "",
            "image_512": "",
        },
    })
}

fn root_message(world: &World) -> Value {
    json!({
        "type": "message",
        "user": PAT,
        "ts": world.root,
        "thread_ts": world.root,
        "reply_count": 1,
        "latest_reply": world.reply,
        "reply_users": [PAT],
        "text": "Thread root in the proof channel",
    })
}

fn reply_message(world: &World) -> Value {
    json!({
        "type": "message",
        "user": PAT,
        "ts": world.reply,
        "thread_ts": world.root,
        "text": "Reply that the Activity feed names",
    })
}

fn activity_item(world: &World) -> Value {
    json!({
        "id": format!("act-{}", world.reply),
        "feed_ts": world.reply,
        "time": world.now,
        "is_unread": true,
        "item": {
            "type": "thread_v2",
            "bundle_info": {
                "payload": {
                    "thread_entry": {
                        "channel_id": CHANNEL,
                        "thread_ts": world.root,
                        "latest_ts": world.reply,
                    },
                    "message": {
                        "channel": CHANNEL,
                        "ts": world.reply,
                        "thread_ts": world.root,
                        "user": PAT,
                        "text": "Reply that the Activity feed names",
                    },
                },
            },
        },
    })
}

fn history(latest: &str, oldest: &str, world: &World) -> Value {
    let mut messages = Vec::new();
    if !oldest.is_empty() {
        // Nothing newer than the root in the channel itself; the reply lives in the thread.
    } else if !latest.is_empty() {
        if world.root.as_str() <= latest {
            messages.push(root_message(world));
        }
    } else {
        messages.push(root_message(world));
    }
    json!({"ok": true, "messages": messages, "has_more": false})
}

fn form_params(body: &[u8]) -> Vec<(String, String)> {
    let text = String::from_utf8_lossy(body);
    text.split('&')
        .filter(|pair| !pair.is_empty())
        .filter_map(|pair| {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            Some((decode(key), decode(value)))
        })
        .collect()
}

fn decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        match bytes[at] {
            b'+' => {
                out.push(b' ');
                at += 1;
            }
            b'%' if at + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[at + 1..at + 3]).ok();
                match hex.and_then(|hex| u8::from_str_radix(hex, 16).ok()) {
                    Some(byte) => {
                        out.push(byte);
                        at += 3;
                    }
                    None => {
                        out.push(bytes[at]);
                        at += 1;
                    }
                }
            }
            byte => {
                out.push(byte);
                at += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}
