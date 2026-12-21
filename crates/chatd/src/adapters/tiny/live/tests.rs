//! The live socket against a local fake: a WebSocket at `/v1/live` that each test scripts, and
//! the REST routes the socket reads beside it. Timings are shortened through `Timing`.

use super::*;
use crate::adapters::{local, Adapter, Command};
use crate::hub::Hub;
use crate::store::Store;
use protocol::{AccountKey, Change, Key, Network};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::thread::JoinHandle;
use tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tungstenite::protocol::frame::coding::CloseCode;
use tungstenite::protocol::CloseFrame;

const ME: &str = "11111111-1111-1111-1111-111111111111";
const BEA: &str = "22222222-2222-2222-2222-222222222222";
const ROOM: &str = "33333333-3333-3333-3333-333333333333";
const OTHER_ROOM: &str = "44444444-4444-4444-4444-444444444444";

/// Short enough that a test is quick, long enough that a loaded machine keeps the order.
const QUICK: Timing = Timing {
    ping: Duration::from_secs(30),
    call_ping: Duration::from_secs(30),
    pong: Duration::from_secs(2),
    doubt: Duration::from_secs(2),
    answer: Duration::from_secs(2),
    first: Duration::from_millis(40),
    cap: Duration::from_millis(160),
    held: Duration::from_secs(60),
    absent: Duration::from_millis(200),
    stranded: Duration::from_secs(30),
};

/// What the fake saw.
#[derive(Debug)]
enum Seen {
    Live { since: Option<i64>, bearer: String, at: Instant },
    Rest(String),
    Ping,
}

/// The server's end of one live socket.
struct Conn {
    ws: WebSocket<TcpStream>,
    seen: Sender<Seen>,
    /// Pings are answered unless a test wants a silent server.
    pong: bool,
}

impl Conn {
    fn send(&mut self, frame: Value) {
        let mut sent = self.ws.send(Message::text(frame.to_string()));
        for _ in 0..200 {
            match sent {
                Err(tungstenite::Error::Io(err)) if err.kind() == ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                    sent = self.ws.flush();
                }
                _ => return,
            }
        }
    }

    fn close(mut self, code: u16) {
        let _ = self.ws.close(Some(CloseFrame { code: CloseCode::from(code), reason: "".into() }));
        let deadline = Instant::now() + Duration::from_secs(1);
        while Instant::now() < deadline {
            match self.ws.read() {
                Err(tungstenite::Error::Io(err)) if err.kind() == ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(5)),
                Err(_) => break,
                Ok(_) => {}
            }
        }
    }

    /// The client's next frame that is not a ping, answering pings on the way. `None` once
    /// `wait` passes or the client went.
    fn next(&mut self, wait: Duration) -> Option<Value> {
        let deadline = Instant::now() + wait;
        while Instant::now() < deadline {
            match self.ws.read() {
                Ok(Message::Text(text)) => {
                    let frame: Value = serde_json::from_str(text.as_str()).expect("the client sends JSON");
                    if frame["type"] == "ping" {
                        let _ = self.seen.send(Seen::Ping);
                        if self.pong {
                            self.send(json!({"type": "pong"}));
                        }
                        continue;
                    }
                    return Some(frame);
                }
                Ok(_) => {}
                Err(tungstenite::Error::Io(err)) if err.kind() == ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(5)),
                Err(_) => return None,
            }
        }
        None
    }

    /// Holds the socket open for `wait`, answering pings. False if the client went first.
    fn idle(&mut self, wait: Duration) -> bool {
        let deadline = Instant::now() + wait;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return true;
            }
            if self.next(left).is_none() && Instant::now() < deadline {
                return false;
            }
        }
    }
}

struct Fake {
    base: String,
    seen: Receiver<Seen>,
    /// What `connected` read past on its way to a connection.
    kept: std::cell::RefCell<Vec<Seen>>,
}

impl Fake {
    /// The next live connection the fake accepted.
    fn connected(&self, within: Duration) -> Option<(Option<i64>, String, Instant)> {
        let deadline = Instant::now() + within;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.seen.recv_timeout(left) {
                Ok(Seen::Live { since, bearer, at }) => return Some((since, bearer, at)),
                Ok(other) => self.kept.borrow_mut().push(other),
                Err(_) => return None,
            }
        }
    }

    /// REST requests and pings seen so far, without waiting.
    fn drained(&self) -> Vec<Seen> {
        let mut seen = std::mem::take(&mut *self.kept.borrow_mut());
        seen.extend(self.seen.try_iter());
        seen
    }
}

fn members() -> String {
    format!(
        r#"[{{"user_id":"{ME}","email":"ada@example.com","display_name":"Ada","role":"owner","created_at":"2026-01-01T00:00:00Z"}},{{"user_id":"{BEA}","email":"bea@example.com","display_name":"Bea","role":"member","created_at":"2026-01-01T00:00:00Z"}}]"#
    )
}

/// A fake server. `refuse` answers the live connection with that number with an HTTP status
/// instead of upgrading it. `script` runs each live connection that is upgraded, numbered from 0.
fn fake(refuse: &'static [(usize, u16)], script: impl Fn(usize, Conn) + Send + Sync + 'static) -> Fake {
    fake_with("off", refuse, script)
}

/// The same, with `/health` saying `media` of the server's audio.
fn fake_with(media: &'static str, refuse: &'static [(usize, u16)], script: impl Fn(usize, Conn) + Send + Sync + 'static) -> Fake {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let base = format!("http://{}", listener.local_addr().expect("addr"));
    let (seen, heard) = channel();
    let script = Arc::new(script);
    let count = Arc::new(AtomicUsize::new(0));
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { return };
            let (seen, script, count) = (seen.clone(), script.clone(), count.clone());
            std::thread::spawn(move || {
                let mut first = [0u8; 16];
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                if stream.peek(&mut first).is_err() {
                    return;
                }
                if first.starts_with(b"GET /v1/live") {
                    let n = count.fetch_add(1, Ordering::SeqCst);
                    upgrade(n, stream, refuse, &seen, &*script);
                } else {
                    rest(stream, &seen, media);
                }
            });
        }
    });
    Fake { base, seen: heard, kept: Default::default() }
}

fn upgrade(n: usize, stream: TcpStream, refuse: &[(usize, u16)], seen: &Sender<Seen>, script: &(dyn Fn(usize, Conn) + Send + Sync)) {
    let status = refuse.iter().find(|(at, _)| *at == n).map(|(_, status)| *status);
    let mut asked = (None, String::new());
    let accepted = tungstenite::accept_hdr(stream.try_clone().expect("clone"), |request: &Request, response: Response| -> Result<Response, ErrorResponse> {
        let query = request.uri().query().unwrap_or("");
        asked.0 = query.strip_prefix("since=").and_then(|since| since.parse().ok());
        asked.1 = request.headers().get("Authorization").and_then(|value| value.to_str().ok()).unwrap_or("").to_owned();
        match status {
            Some(status) => Err(tungstenite::http::Response::builder().status(status).body(Some(r#"{"error":"no"}"#.to_owned())).expect("a response")),
            None => Ok(response),
        }
    })
    .ok();
    let _ = seen.send(Seen::Live { since: asked.0, bearer: asked.1, at: Instant::now() });
    let Some(ws) = accepted else { return };
    // Not a read timeout: on Windows a socket whose read timed out is not to be used again.
    let _ = stream.set_nonblocking(true);
    script(n, Conn { ws, seen: seen.clone(), pong: true });
}

fn rest(mut stream: TcpStream, seen: &Sender<Seen>, media: &str) {
    let mut got = Vec::new();
    let mut buf = [0u8; 1024];
    while !got.windows(4).any(|window| window == b"\r\n\r\n") {
        match stream.read(&mut buf) {
            Ok(0) | Err(_) => return,
            Ok(read) => got.extend_from_slice(&buf[..read]),
        }
    }
    let line = String::from_utf8_lossy(&got).lines().next().unwrap_or("").to_owned();
    let _ = seen.send(Seen::Rest(line.clone()));
    let (status, body) = if line.starts_with("GET /v1/members ") {
        ("200 OK", members())
    } else if line.starts_with("GET /health ") {
        // `e2ee` is a server whose audio is up and that encrypts calls end to end.
        let media = if media == "e2ee" { "up" } else { media };
        ("200 OK", format!(r#"{{"ok":true,"database":"ok","media":"{media}"}}"#))
    } else if line.starts_with("GET /v1/capabilities ") && media == "e2ee" {
        ("200 OK", r#"{"version":"0.4.0","features":["server","roles","e2ee_calls"]}"#.to_owned())
    } else if line.starts_with("GET /v1/me ") {
        ("200 OK", format!(r#"{{"user_id":"{ME}","email":"ada@example.com","display_name":"Ada","role":"owner"}}"#))
    } else {
        ("404 Not Found", "{}".to_owned())
    };
    let answer = format!("HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
    let _ = stream.write_all(answer.as_bytes());
}

fn ready(seq: i64, online: &[&str], calls: Value) -> Value {
    json!({"type": "ready", "seq": seq, "me": {"user_id": ME, "role": "owner"}, "online": online, "calls": calls})
}

/// The socket thread, against a fake, with a hub to look at.
struct Running {
    hub: Arc<Hub>,
    account: AccountKey,
    live: Arc<Live>,
    adapter: Option<Adapter>,
    thread: Option<JoinHandle<()>>,
}

fn run(base: &str, timing: Timing) -> Running {
    let hub = Arc::new(Hub::new(Store::open(std::path::Path::new(":memory:")).expect("a store in memory")));
    let account = AccountKey { network: Network::Tiny, account: ME.to_owned() };
    let (adapter, ctx, _inbox) = local(account.clone(), hub.clone());
    ctx.link(Link::Offline);
    let saved = Saved {
        base_url: base.to_owned(),
        token: "t".to_owned(),
        user_id: ME.to_owned(),
        email: Some("ada@example.com".to_owned()),
        display_name: "Ada".to_owned(),
        role: "owner".to_owned(),
        plain_http_ok: false,
        e2ee: None,
    };
    let live = Arc::new(Live::new().expect("a wake pair"));
    let socket_live = live.clone();
    let thread = std::thread::spawn(move || keep_live(&ctx, &saved, &socket_live, &timing));
    Running { hub, account, live, adapter: Some(adapter), thread: Some(thread) }
}

impl Running {
    fn link(&self) -> (Link, String) {
        self.hub.links().into_iter().find(|linked| linked.account == self.account).map_or((Link::SignedOut, String::new()), |linked| (linked.link, linked.detail))
    }

    fn key(&self, id: &str) -> Key {
        Key::new(&self.account, id)
    }

    /// Who in a room's call muted or deafened themselves, by name.
    fn quiet_in(&self, room: &str) -> Vec<(String, bool, bool)> {
        self.hub.occupants(&self.key(room)).map(|inside| inside.people.into_iter().map(|who| (who.name, who.muted, who.deafened)).collect()).unwrap_or_default()
    }

    /// Who is in a room's call, by name.
    fn in_room(&self, room: &str) -> Vec<String> {
        self.hub.occupants(&self.key(room)).map(|inside| inside.people.into_iter().map(|who| who.name).collect()).unwrap_or_default()
    }

    fn told_tiny(&self, since: u64) -> bool {
        let (_, _, changes) = self.hub.wait(since, Duration::ZERO);
        changes.iter().any(|change| matches!(change, Change::Tiny { account } if *account == self.account))
    }

    /// Asks the socket thread, as the command thread would, and waits for the answer.
    fn ask(&self, ask: impl FnOnce(Reply<()>) -> Ask) -> Result<(), String> {
        self.ask_within(Duration::from_secs(5), ask)
    }

    /// As `ask`, for a join with audio, which starts mediad first: a loaded machine is slow at it.
    fn join_with_audio(&self, room: &str) -> Result<(), String> {
        self.ask_within(Duration::from_secs(30), |reply| Ask::Join { room_id: room.into(), reply })
    }

    fn ask_within(&self, wait: Duration, ask: impl FnOnce(Reply<()>) -> Ask) -> Result<(), String> {
        let (reply, answer) = channel();
        self.live.ask(ask(reply));
        match answer.recv_timeout(wait).expect("an answer") {
            Ok(()) => Ok(()),
            Err(Refusal::Refused(words)) => Err(words),
            Err(Refusal::Unsupported) => Err("unsupported".to_owned()),
        }
    }

    /// The timing choices the socket thread has made so far.
    fn did(&self) -> Vec<Did> {
        lock(&self.live.did).clone()
    }

    fn pauses(&self) -> Vec<Duration> {
        self.did().into_iter().filter_map(|did| match did { Did::Paused(wait) => Some(wait), _ => None }).collect()
    }

    fn done(&self) -> bool {
        self.thread.as_ref().is_some_and(|thread| thread.is_finished())
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        drop(self.adapter.take());
        self.live.wake();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn until(what: &str, check: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !check() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn rest_hits(seen: &[Seen], route: &str) -> usize {
    seen.iter().filter(|seen| matches!(seen, Seen::Rest(line) if line.starts_with(route))).count()
}

#[test]
fn ready_fills_presence_and_rooms_and_the_frames_after_it_move_them() {
    let fake = fake(&[], |_, mut conn| {
        conn.send(ready(5, &[ME, BEA], json!([{"room_id": ROOM, "participants": [{"user_id": BEA, "muted": true, "deafened": false}]}])));
        conn.idle(Duration::from_millis(300));
        conn.send(json!({"type": "call.state", "room_id": ROOM, "user_id": BEA, "muted": true, "deafened": true}));
        conn.send(json!({"type": "call.speaking", "room_id": ROOM, "user_ids": [BEA]}));
        conn.idle(Duration::from_millis(300));
        conn.send(json!({"type": "presence", "user_id": BEA, "online": false}));
        conn.send(json!({"type": "call.joined", "room_id": OTHER_ROOM, "user_id": BEA}));
        conn.idle(Duration::from_millis(300));
        conn.send(json!({"type": "call.left", "room_id": OTHER_ROOM, "user_id": BEA, "reason": "left"}));
        conn.send(json!({"type": "something.new", "x": 1}));
        conn.idle(Duration::from_secs(5));
    });
    let running = run(&fake.base, QUICK);
    let since = running.hub.seq();
    let (asked, bearer, _) = fake.connected(Duration::from_secs(5)).expect("a live connection");
    assert_eq!(asked, None, "a first connection has nothing to resume");
    assert_eq!(bearer, "Bearer t", "the session goes in the header, never the address");
    until("the link", || running.link().0 == Link::Connected);
    assert_eq!(running.hub.presence(&running.key(BEA)), Presence::Online);
    assert_eq!(running.hub.presence(&running.key(ME)), Presence::Online);
    assert_eq!(running.in_room(ROOM), ["Bea"], "names come from the member list");
    assert!(running.told_tiny(since), "the page reads the server again after a fresh ready");
    assert_eq!(running.quiet_in(ROOM), [("Bea".to_owned(), true, false)], "ready carries each seat's mute");
    until("Bea deafened", || running.quiet_in(ROOM) == [("Bea".to_owned(), true, true)]);
    let seen = fake.drained();
    assert_eq!(rest_hits(&seen, "GET /v1/members "), 1);
    assert_eq!(rest_hits(&seen, "GET /health "), 1, "a fresh ready asks whether the server has audio");

    until("Bea going offline", || running.hub.presence(&running.key(BEA)) == Presence::Offline);
    until("Bea moving rooms", || running.in_room(OTHER_ROOM) == ["Bea"]);
    assert!(running.hub.occupants(&running.key(ROOM)).is_none(), "one seat a person: the first room emptied");
    until("Bea leaving", || running.hub.occupants(&running.key(OTHER_ROOM)).is_none());
    assert_eq!(running.link().0, Link::Connected, "an unknown frame is ignored");
}

#[test]
fn events_apply_in_order_a_replay_is_skipped_and_a_drop_resumes_with_since() {
    let fake = fake(&[], |n, mut conn| match n {
        0 => {
            conn.send(ready(5, &[ME], json!([{"room_id": ROOM, "participants": [{"user_id": BEA}]}])));
            conn.send(json!({"type": "member.renamed", "seq": 6, "member": {"user_id": BEA, "display_name": "Bea Two", "role": "member"}}));
            conn.send(json!({"type": "member.renamed", "seq": 7, "member": {"user_id": BEA, "display_name": "Bea Three", "role": "member"}}));
            // The same event again, as an overlapping replay would send it.
            conn.send(json!({"type": "member.renamed", "seq": 6, "member": {"user_id": BEA, "display_name": "Stale", "role": "member"}}));
            conn.idle(Duration::from_millis(400));
            conn.close(1012);
        }
        _ => {
            conn.send(ready(7, &[ME], json!([{"room_id": ROOM, "participants": [{"user_id": BEA}]}])));
            conn.idle(Duration::from_secs(5));
        }
    });
    let running = run(&fake.base, QUICK);
    fake.connected(Duration::from_secs(5)).expect("the first connection");
    until("the renames, in order", || running.in_room(ROOM) == ["Bea Three"]);
    let (since, bearer, _) = fake.connected(Duration::from_secs(5)).expect("a reconnect after 1012");
    assert_eq!(since, Some(7), "the last seq heard, not the stale replay");
    assert_eq!(bearer, "Bearer t");
    until("the link again", || running.link().0 == Link::Connected && running.in_room(ROOM) == ["Bea Three"]);
    assert_eq!(rest_hits(&fake.drained(), "GET /v1/members "), 1, "a resume reads nothing over REST");
}

#[test]
fn resync_starts_over_without_since_and_reads_rest_again() {
    let fake = fake(&[], |n, mut conn| match n {
        0 => {
            conn.send(ready(3, &[ME], json!([])));
            conn.idle(Duration::from_millis(200));
            conn.send(json!({"type": "resync"}));
            conn.close(4002);
        }
        1 => {
            conn.send(ready(90, &[ME], json!([])));
            conn.idle(Duration::from_millis(200));
            // A 4002 without the resync frame means the same.
            conn.close(4002);
        }
        _ => {
            conn.send(ready(91, &[ME], json!([])));
            conn.idle(Duration::from_secs(5));
        }
    });
    let running = run(&fake.base, QUICK);
    assert_eq!(fake.connected(Duration::from_secs(5)).expect("first").0, None);
    until("the first ready", || running.link().0 == Link::Connected);
    let before = running.hub.seq();
    assert_eq!(fake.connected(Duration::from_secs(5)).expect("after resync").0, None, "a resync starts over");
    assert_eq!(fake.connected(Duration::from_secs(5)).expect("after 4002").0, None, "so does 4002");
    until("the third ready", || running.link().0 == Link::Connected && running.told_tiny(before));
    // The first ready read the members, and each fresh ready after a resync reads them again.
    let mut seen = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    while rest_hits(&seen, "GET /v1/members ") < 3 && Instant::now() < deadline {
        seen.extend(fake.drained());
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(rest_hits(&seen, "GET /v1/members "), 3, "{seen:?}");
}

#[test]
fn a_drop_backs_off_doubling_to_the_cap_and_each_reconnect_resumes() {
    let timing = Timing { first: Duration::from_millis(200), cap: Duration::from_millis(400), ..QUICK };
    let fake = fake(&[(4, 503)], |n, mut conn| {
        conn.send(ready(10 + n as i64, &[ME], json!([])));
        conn.idle(Duration::from_millis(20));
        match n {
            0 => conn.close(1012),
            1 => conn.close(1011),
            2 => conn.close(4000),
            3 => conn.close(1012),
            _ => {
                conn.idle(Duration::from_secs(5));
            }
        }
    });
    let running = run(&fake.base, timing);
    let mut since = Vec::new();
    for _ in 0..6 {
        let (asked, _, _) = fake.connected(Duration::from_secs(5)).expect("a connection");
        since.push(asked);
    }
    // 1012, 1011, 4000 and 1012 resume; the 503 before the last is retried the same way.
    assert_eq!(since, [None, Some(10), Some(11), Some(12), Some(13), Some(13)]);
    // The pauses asked for: doubling from the first, held at the cap.
    let expected = [200, 400, 400, 400, 400].map(Duration::from_millis);
    until("five pauses", || running.pauses().len() >= 5);
    assert_eq!(running.pauses()[..5], expected);
    until("connected at the end", || running.link().0 == Link::Connected);
}

#[test]
fn a_401_at_the_door_or_a_4001_close_is_a_sign_in_and_nothing_more_is_tried() {
    let refused = fake(&[(0, 401)], |_, _| {});
    let running = run(&refused.base, QUICK);
    refused.connected(Duration::from_secs(5)).expect("one try");
    until("expired", || running.link().0 == Link::Expired);
    assert_eq!(running.link().1, ENDED);
    until("the thread ends", || running.done());
    assert!(refused.connected(Duration::from_millis(300)).is_none(), "an ended session is never retried");

    let ended = fake(&[], |_, mut conn| {
        conn.send(ready(1, &[ME], json!([])));
        conn.idle(Duration::from_millis(100));
        conn.close(4001);
    });
    let running = run(&ended.base, QUICK);
    ended.connected(Duration::from_secs(5)).expect("one connection");
    until("expired", || running.link().0 == Link::Expired);
    assert_eq!(running.link().1, ENDED);
    until("the thread ends", || running.done());
    assert!(ended.connected(Duration::from_millis(300)).is_none());
}

#[test]
fn a_removed_account_stops_and_says_why() {
    let fake = fake(&[], |_, mut conn| {
        conn.send(ready(1, &[ME], json!([])));
        conn.send(json!({"type": "member.removed", "seq": 2, "user_id": ME}));
        conn.close(4003);
    });
    let running = run(&fake.base, QUICK);
    fake.connected(Duration::from_secs(5)).expect("one connection");
    until("expired", || running.link().0 == Link::Expired);
    assert_eq!(running.link().1, REMOVED);
    until("the thread ends", || running.done());
    assert!(fake.connected(Duration::from_millis(300)).is_none(), "a removed account is not tried again");
}

#[test]
fn a_replaced_socket_waits_for_the_user_and_a_slow_down_waits_the_cap() {
    let fake = fake(&[], |n, mut conn| {
        conn.send(ready(1, &[ME], json!([])));
        conn.idle(Duration::from_millis(50));
        match n {
            0 => conn.close(4008),
            1 => conn.close(4029),
            _ => {
                conn.idle(Duration::from_secs(5));
            }
        }
    });
    let running = run(&fake.base, QUICK);
    fake.connected(Duration::from_secs(5)).expect("the first connection");
    until("offline and held", || running.link().0 == Link::Offline && running.live.held());
    assert!(fake.connected(Duration::from_millis(500)).is_none(), "4008 is not answered by reconnecting");
    assert!(!running.done());
    running.live.ask(Ask::Look);
    let (since, _, _) = fake.connected(Duration::from_secs(5)).expect("the user opened the server");
    assert_eq!(since, Some(1));
    assert!(running.pauses().is_empty(), "opening the server connects at once: {:?}", running.pauses());
    fake.connected(Duration::from_secs(5)).expect("a reconnect after 4029");
    assert_eq!(running.pauses(), [QUICK.cap], "4029 waits the longest pause");
    until("connected", || running.link().0 == Link::Connected);
}

#[test]
fn pings_go_on_time_and_a_silent_server_is_dropped() {
    let timing = Timing { ping: Duration::from_millis(80), ..QUICK };
    let fake = fake(&[], |n, mut conn| {
        conn.send(ready(1, &[ME], json!([])));
        if n == 0 {
            conn.idle(Duration::from_millis(600));
            // Stops answering, as a server that hung would.
            conn.pong = false;
            conn.idle(Duration::from_secs(3));
        } else {
            conn.idle(Duration::from_secs(5));
        }
    });
    let running = run(&fake.base, timing);
    fake.connected(Duration::from_secs(5)).expect("a connection");
    let (since, _, _) = fake.connected(Duration::from_secs(5)).expect("a reconnect once pings went unanswered");
    assert_eq!(since, Some(1));
    // The pings of the first connection, as the socket thread timed them.
    let did = running.did();
    let opened: Vec<Instant> = did.iter().filter_map(|did| match did { Did::Opened { at } => Some(*at), _ => None }).collect();
    let pings: Vec<(Instant, Instant)> = did.iter().filter_map(|did| match did { Did::Pinged { due, sent } => Some((*due, *sent)), _ => None }).filter(|(_, sent)| opened.len() < 2 || *sent < opened[1]).collect();
    assert!(pings.len() >= 3, "{} pings", pings.len());
    // The first is due one interval after the connection opened, each next one an interval
    // after the last went out, and none goes out before it is due.
    assert_eq!(pings[0].0, opened[0] + timing.ping);
    for pair in pings.windows(2) {
        assert_eq!(pair[1].0, pair[0].1 + timing.ping);
    }
    assert!(pings.iter().all(|(due, sent)| sent >= due));
    // The server stopped answering, and the connection was dropped for it: no pause was the
    // reason, since a drop climbs from the first.
    assert_eq!(running.pauses().first(), Some(&timing.first));
    until("connected again", || running.link().0 == Link::Connected);
}

/// A half-dead socket is given up a pong deadline after the ping, not a whole interval later.
#[test]
fn a_ping_nobody_answers_is_given_up_at_its_deadline() {
    let timing = Timing { ping: Duration::from_millis(1500), pong: Duration::from_millis(100), ..QUICK };
    let fake = fake(&[], |n, mut conn| {
        conn.send(ready(1, &[ME], json!([])));
        conn.pong = n != 0;
        conn.idle(Duration::from_secs(10));
    });
    let _running = run(&fake.base, timing);
    let (_, _, first) = fake.connected(Duration::from_secs(5)).expect("a connection");
    let (_, _, second) = fake.connected(Duration::from_secs(5)).expect("a reconnect");
    assert!(second - first < timing.ping * 2, "a ping interval and its deadline, not two intervals: {:?}", second - first);
}

/// Nothing else says a socket died during a call, so it is looked at more often then. The
/// interval goes back once the call is over.
#[test]
fn a_seat_pings_faster_until_it_is_left() {
    let timing = Timing { ping: Duration::from_secs(20), call_ping: Duration::from_millis(50), ..QUICK };
    let fake = fake(&[], |_, mut conn| {
        conn.send(ready(1, &[ME], json!([])));
        while let Some(frame) = conn.next(Duration::from_secs(10)) {
            conn.send(json!({"type": "ok", "ref": frame["ref"]}));
            if frame["type"] == "call.join" {
                conn.send(json!({"type": "call.joined", "room_id": ROOM, "user_id": ME}));
            }
            if frame["type"] == "call.leave" {
                conn.send(left_with(ROOM, "left"));
            }
        }
    });
    let running = run(&fake.base, timing);
    until("connected", || running.link().0 == Link::Connected);
    assert_eq!(running.ask(|reply| Ask::Join { room_id: ROOM.into(), reply }), Ok(()));
    let pings = || running.did().iter().filter(|did| matches!(did, Did::Pinged { .. })).count();
    until("pings during the call", || pings() >= 4);
    assert_eq!(running.ask(|reply| Ask::Leave { reply }), Ok(()));
    let after = pings();
    std::thread::sleep(Duration::from_millis(300));
    assert!(pings() <= after + 1, "back to the idle interval");
}

/// Media dropped: the path that carried it may have taken the socket too, so the socket is
/// asked at once and has little time to say. A rejoin does not wait out a dead socket.
#[test]
fn a_media_drop_finds_a_dead_socket_at_once() {
    with_mediad();
    let timing = Timing { doubt: Duration::from_millis(200), pong: Duration::from_secs(20), answer: Duration::from_secs(20), ..QUICK };
    let (said, heard) = channel();
    let fake = fake_with("up", &[], move |n, mut conn| {
        conn.send(ready(1, &[ME], json!([])));
        match n {
            0 => {
                answer_join(&mut conn, "c-1");
                conn.pong = false;
                conn.idle(Duration::from_secs(20));
            }
            _ => {
                let _ = said.send(answer_resume(&mut conn, "c-2", false));
                conn.idle(Duration::from_secs(5));
            }
        }
    });
    let running = in_a_call(&fake, timing);
    running.hub.calls.set_state(&running.hub, &running.key(ROOM), protocol::CallState::Reconnecting);
    let asked = Instant::now();
    running.live.ask(Ask::Resume);
    heard.recv_timeout(Duration::from_secs(10)).expect("a join on a new socket");
    assert!(asked.elapsed() < Duration::from_secs(5), "{:?}", asked.elapsed());
}

/// Media is down and the socket that could bring it back stays down: the budget cannot be spent
/// without a socket, so a clock says when to stop.
#[test]
fn a_call_whose_media_and_socket_stay_down_ends_in_words() {
    with_mediad();
    static DOWN: [(usize, u16); 40] = {
        let mut down = [(0, 503); 40];
        let mut n = 0;
        while n < 40 {
            down[n].0 = n + 1;
            n += 1;
        }
        down
    };
    let timing = Timing { stranded: Duration::from_millis(300), ..QUICK };
    let fake = fake_with("up", &DOWN, |_, mut conn| {
        conn.send(ready(1, &[ME], json!([])));
        answer_join(&mut conn, "c-1");
        conn.idle(Duration::from_millis(300));
        conn.close(1006);
    });
    let running = in_a_call(&fake, timing);
    running.hub.calls.set_state(&running.hub, &running.key(ROOM), protocol::CallState::Reconnecting);
    until("the call failed in words", || failed_with(&running, CallFailure::Lost, super::DROPPED));
}

/// The server's side of call requests: a full room, a kick that is refused, and one that is
/// never answered.
fn calls_script(_: usize, mut conn: Conn) {
    conn.send(ready(1, &[ME, BEA], json!([{"room_id": OTHER_ROOM, "participants": [{"user_id": BEA}]}])));
    while let Some(frame) = conn.next(Duration::from_secs(10)) {
        let reference = frame["ref"].clone();
        match (frame["type"].as_str().unwrap_or(""), frame["room_id"].as_str().unwrap_or(""), frame["user_id"].as_str().unwrap_or("")) {
            ("call.join", "full", _) => conn.send(json!({"type": "error", "ref": reference, "code": "full"})),
            ("call.join", "gone", _) => conn.send(json!({"type": "error", "ref": reference, "code": "not_found"})),
            ("call.join", "quiet", _) => {}
            ("call.join", room, _) => {
                conn.send(json!({"type": "ok", "ref": reference}));
                conn.send(json!({"type": "call.joined", "room_id": room, "user_id": ME}));
            }
            ("call.leave", _, _) => {
                conn.send(json!({"type": "ok", "ref": reference}));
                conn.send(json!({"type": "call.left", "room_id": ROOM, "user_id": ME, "reason": "left"}));
            }
            ("call.kick", _, "owner") => conn.send(json!({"type": "error", "ref": reference, "code": "forbidden"})),
            ("call.kick", _, "nobody") => conn.send(json!({"type": "error", "ref": reference, "code": "not_found"})),
            ("call.kick", room, user) => {
                conn.send(json!({"type": "ok", "ref": reference}));
                conn.send(json!({"type": "call.left", "room_id": room, "user_id": user, "reason": "kicked"}));
            }
            _ => conn.send(json!({"type": "error", "ref": reference, "code": "unknown_type"})),
        }
    }
}

#[test]
fn joining_leaving_and_kicking_get_the_servers_answer_in_words() {
    let fake = fake(&[], calls_script);
    let timing = Timing { answer: Duration::from_millis(400), ..QUICK };
    let running = run(&fake.base, timing);
    assert_eq!(running.ask(|reply| Ask::Join { room_id: ROOM.into(), reply }), Err(OFFLINE.to_owned()), "nothing is queued while down");
    until("connected", || running.link().0 == Link::Connected);

    assert_eq!(running.ask(|reply| Ask::Join { room_id: ROOM.into(), reply }), Ok(()));
    until("my seat", || running.in_room(ROOM) == ["Ada"]);
    assert_eq!(running.ask(|reply| Ask::Join { room_id: "full".into(), reply }), Err("That room is full.".to_owned()));
    assert_eq!(running.ask(|reply| Ask::Join { room_id: "gone".into(), reply }), Err("That room is gone.".to_owned()));
    assert_eq!(running.ask(|reply| Ask::Join { room_id: "quiet".into(), reply }), Err(NO_ANSWER.to_owned()));
    assert_eq!(running.in_room(ROOM), ["Ada"], "a refused join keeps the seat");

    assert_eq!(running.ask(|reply| Ask::Kick { room_id: OTHER_ROOM.into(), user_id: "owner".into(), reply }), Err("You can't do that.".to_owned()));
    assert_eq!(running.ask(|reply| Ask::Kick { room_id: OTHER_ROOM.into(), user_id: "nobody".into(), reply }), Err("They're not in that room's call.".to_owned()));
    assert_eq!(running.ask(|reply| Ask::Kick { room_id: OTHER_ROOM.into(), user_id: BEA.into(), reply }), Ok(()));
    until("Bea removed from the call", || running.hub.occupants(&running.key(OTHER_ROOM)).is_none());

    assert_eq!(running.ask(|reply| Ask::Leave { reply }), Ok(()));
    until("my seat gone", || running.hub.occupants(&running.key(ROOM)).is_none());
}

#[test]
fn a_server_with_audio_down_is_sent_no_join() {
    let fake = fake_with("down", &[], |_, mut conn| {
        conn.send(ready(1, &[ME], json!([])));
        let asked = conn.next(Duration::from_secs(2));
        assert!(asked.is_none(), "no join reaches a server whose audio is down: {asked:?}");
        conn.idle(Duration::from_secs(5));
    });
    let running = run(&fake.base, QUICK);
    until("connected", || running.link().0 == Link::Connected);
    until("the health read", || !running.live.seats_only());
    assert_eq!(running.ask(|reply| Ask::Join { room_id: ROOM.into(), reply }), Err(AUDIO_DOWN.to_owned()));
}

/// The real mediad, for the joins with audio. It hears a tone, so it opens no device.
fn with_mediad() {
    static BUILT: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    BUILT.get_or_init(|| {
        let mediad = crate::test_mediad::path();
        std::env::set_var("TINYCLIENT_MEDIAD", mediad);
        std::env::set_var("TINYCLIENT_MEDIAD_AUDIO", "tone");
        // These tests start the engine themselves; one started ahead of a ring would also hold the
        // file the next build of mediad replaces.
        std::env::set_var("TINYCLIENT_PREWARM", "off");
    });
}

/// An answer to mediad's real offer, worded as an ICE-lite SFU would, for an address nothing
/// listens on: mediad takes it, and waits to connect.
fn answer_for(offer: &str) -> String {
    let mut lines = vec![];
    let mut candidate = true;
    for line in offer.lines() {
        if ["a=candidate:", "a=ice-options", "a=ssrc:", "a=msid:"].iter().any(|skip| line.starts_with(skip)) {
            continue;
        }
        let line = match line {
            line if line.starts_with("a=ice-ufrag:") => "a=ice-ufrag:fakeufrag",
            line if line.starts_with("a=ice-pwd:") => "a=ice-pwd:fakepasswordfakepassword12",
            "a=setup:actpass" => "a=setup:passive",
            "a=sendonly" => "a=recvonly",
            "a=recvonly" => "a=sendonly",
            line => line,
        };
        lines.push(line.to_owned());
        if line == "t=0 0" {
            lines.push("a=ice-lite".to_owned());
        }
        if line.starts_with("c=") && candidate {
            lines.push("a=candidate:1 1 udp 2130706431 127.0.0.1 9 typ host".to_owned());
            candidate = false;
        }
    }
    lines.join("\r\n") + "\r\n"
}

/// The mids of an offer's receive slots, in order.
fn slot_mids(offer: &str) -> Vec<String> {
    offer.split("m=audio").skip(1).filter(|section| section.contains("a=recvonly")).filter_map(|section| section.lines().find_map(|line| line.strip_prefix("a=mid:")).map(str::to_owned)).collect()
}

fn the_call(running: &Running) -> Option<protocol::Call> {
    running.hub.calls.describe().0.filter(|call| call.conversation == running.key(ROOM))
}

/// The server's side of a join with audio: the answer, the seat, the slots and who speaks.
fn answer_join(conn: &mut Conn, call_id: &str) -> Value {
    let join = conn.next(Duration::from_secs(30)).expect("a join");
    assert_eq!(join["type"], "call.join");
    let sdp = join["sdp"].as_str().expect("a join to a server with audio carries an offer");
    conn.send(json!({"type": "call.answer", "ref": join["ref"], "call_id": call_id, "sdp": answer_for(sdp)}));
    conn.send(json!({"type": "call.joined", "room_id": ROOM, "user_id": ME}));
    conn.send(json!({"type": "call.slots", "call_id": "c-stale", "audio": [], "video": null}));
    conn.send(json!({"type": "call.slots", "call_id": call_id, "audio": [{"mid": slot_mids(sdp)[0], "user_id": BEA}], "video": null}));
    join
}

#[test]
fn a_join_with_audio_carries_mediads_offer_out_and_the_answer_back() {
    with_mediad();
    let (said, heard) = channel();
    let fake = fake_with("up", &[], move |_, mut conn| {
        conn.send(ready(1, &[ME, BEA], json!([{"room_id": ROOM, "participants": [{"user_id": BEA}]}])));
        let join = answer_join(&mut conn, "c-1");
        let _ = said.send(join["sdp"].as_str().unwrap_or("").to_owned());
        conn.send(json!({"type": "call.speaking", "room_id": ROOM, "user_ids": [BEA]}));
        // Muting is told to the server.
        let state = conn.next(Duration::from_secs(5)).expect("call.state");
        assert_eq!((state["type"].as_str(), state["muted"].as_bool(), state["deafened"].as_bool()), (Some("call.state"), Some(true), Some(false)));
        conn.send(json!({"type": "ok", "ref": state["ref"]}));
        // Hanging up in chatd leaves the room.
        let leave = conn.next(Duration::from_secs(5)).expect("call.leave");
        assert_eq!(leave["type"], "call.leave");
        conn.send(json!({"type": "ok", "ref": leave["ref"]}));
        conn.send(json!({"type": "call.left", "room_id": ROOM, "user_id": ME, "reason": "left"}));
        // Joined again, and the server loses the audio: a blip, so the call joins again by
        // itself with a fresh offer, as after a restart. Three times; the fourth is the end.
        answer_join(&mut conn, "c-2");
        for n in 0..3 {
            conn.idle(Duration::from_millis(300));
            conn.send(json!({"type": "call.left", "room_id": ROOM, "user_id": ME, "reason": "media_lost"}));
            let again = answer_join(&mut conn, &format!("c-again-{n}"));
            assert!(again["sdp"].is_string(), "a fresh offer: {again}");
        }
        conn.idle(Duration::from_millis(300));
        conn.send(json!({"type": "call.left", "room_id": ROOM, "user_id": ME, "reason": "media_lost"}));
        // chatd hangs up after a failure; we are out of the room already, so nothing is sent.
        let after = conn.next(Duration::from_millis(800));
        assert!(after.is_none(), "nothing to leave: {after:?}");
        conn.idle(Duration::from_secs(5));
    });
    let running = run(&fake.base, QUICK);
    until("connected", || running.link().0 == Link::Connected);
    until("the health read", || !running.live.seats_only());

    assert_eq!(running.join_with_audio(ROOM), Ok(()));
    let offer = heard.recv_timeout(Duration::from_secs(5)).expect("the offer");
    assert_eq!(offer.matches("m=audio").count(), ROOM_CAP as usize, "a microphone and a slot for each other seat");
    assert_eq!(offer.matches("a=sendonly").count(), 1);
    let call = the_call(&running).expect("chatd holds the call");
    assert!(call.engine_linked);
    assert_eq!(call.state, protocol::CallState::Connecting, "connecting until media flows");
    until("Bea speaking in the room", || running.hub.occupants(&running.key(ROOM)).is_some_and(|inside| inside.people.iter().any(|who| who.name == "Bea" && who.speaking)));

    running.live.ask(Ask::State { muted: true, deafened: false });
    // What chatd does on CallEnd: its call goes, and the adapter is told to hang up.
    assert!(running.hub.calls.end(&running.hub).is_some());
    running.live.ask(Ask::Hangup { room_id: ROOM.into() });
    until("my seat gone", || running.hub.occupants(&running.key(ROOM)).is_some_and(|inside| inside.people.iter().all(|who| who.name != "Ada")));

    assert_eq!(running.join_with_audio(ROOM), Ok(()));
    until("the call failed in words", || the_call(&running).is_some_and(|call| call.state == protocol::CallState::Failed { reason: CallFailure::Lost, detail: MEDIA_LOST.to_owned() }));
    running.live.ask(Ask::Hangup { room_id: ROOM.into() });
    std::thread::sleep(Duration::from_millis(1000));
}

#[test]
fn a_call_that_keeps_losing_its_media_stops_joining_again() {
    let start = Instant::now();
    let mut recovered = Vec::new();
    for n in 0..3 {
        assert!(super::recovering(&mut recovered, start + Duration::from_secs(n)), "try {n}");
    }
    assert!(!super::recovering(&mut recovered, start + Duration::from_secs(10)), "a fourth within two minutes is given up");
    assert!(super::recovering(&mut recovered, start + Duration::from_secs(121)), "the first has aged out");
}

/// Discord's resume budget: three tries, at once, then after 2s and 3s, and a link that held a minute starts over.
#[test]
fn a_link_that_held_for_a_minute_starts_the_resume_count_over() {
    let start = Instant::now();
    assert_eq!(super::plan(0, None, start), super::Plan::Resume { resumes: 1, pause: Duration::ZERO });
    assert_eq!(super::plan(1, None, start), super::Plan::Resume { resumes: 2, pause: Duration::from_secs(2) });
    assert_eq!(super::plan(2, None, start), super::Plan::Resume { resumes: 3, pause: Duration::from_secs(3) });
    assert_eq!(super::plan(3, None, start), super::Plan::GiveUp);
    assert_eq!(super::plan(3, Some(start), start + Duration::from_secs(59)), super::Plan::GiveUp, "59s has not restored the budget");
    let again = super::Plan::Resume { resumes: 1, pause: Duration::ZERO };
    assert_eq!(super::plan(3, Some(start), start + Duration::from_secs(60)), again, "60s starts the count over");
    assert_eq!(super::plan(2, Some(start), start + Duration::from_secs(60)), again);
}

/// The server's answer to a resume, and a speaking bit the test can see once that answer is in.
fn answer_resume(conn: &mut Conn, call_id: &str, speaking: bool) -> Value {
    let join = conn.next(Duration::from_secs(8)).expect("a resume join");
    assert_eq!(join["type"], "call.join", "a drop joins again: {join}");
    let sdp = join["sdp"].as_str().expect("a fresh offer");
    conn.send(json!({"type": "call.answer", "ref": join["ref"], "call_id": call_id, "sdp": answer_for(sdp)}));
    let users: Vec<&str> = if speaking { vec![BEA] } else { vec![] };
    conn.send(json!({"type": "call.speaking", "room_id": ROOM, "user_ids": users}));
    join
}

fn bea_speaking(running: &Running) -> bool {
    running.hub.occupants(&running.key(ROOM)).is_some_and(|inside| inside.people.iter().any(|who| who.name == "Bea" && who.speaking))
}

#[test]
fn a_media_drop_while_the_socket_is_up_joins_again_until_the_budget_is_spent() {
    with_mediad();
    let (said, heard) = channel();
    let fake = fake_with("up", &[], move |_, mut conn| {
        conn.send(ready(1, &[ME, BEA], json!([{"room_id": ROOM, "participants": [{"user_id": BEA}]}])));
        answer_join(&mut conn, "c-1");
        for n in 0..3 {
            let again = answer_resume(&mut conn, &format!("c-resume-{n}"), n % 2 == 0);
            assert!(again["sdp"].as_str().is_some_and(|sdp| sdp.contains("a=ice-ufrag:")), "a fresh offer");
            let _ = said.send(n);
        }
        let extra = conn.next(Duration::from_millis(1500));
        assert!(extra.is_none(), "the budget sends no further join: {extra:?}");
        let _ = said.send(3);
        conn.idle(Duration::from_secs(3));
    });
    let running = run(&fake.base, QUICK);
    until("connected", || running.link().0 == Link::Connected);
    until("the health read", || !running.live.seats_only());
    assert_eq!(running.join_with_audio(ROOM), Ok(()));
    running.hub.calls.set_state(&running.hub, &running.key(ROOM), protocol::CallState::Reconnecting);
    assert!(running.hub.calls.describe().1, "mediad is up before the drop is resumed");

    for n in 0..3 {
        running.live.ask(Ask::Resume);
        assert_eq!(heard.recv_timeout(Duration::from_secs(10)).expect("the resume was answered"), n);
        if n % 2 == 0 {
            until("Bea speaking, so the answer is in", || bea_speaking(&running));
        } else {
            until("Bea quiet, so the answer is in", || !bea_speaking(&running));
        }
        let call = the_call(&running).expect("the call stays up");
        assert!(!matches!(call.state, protocol::CallState::Failed { .. }), "resume {n} does not end the call: {:?}", call.state);
        assert!(running.hub.calls.describe().1, "mediad stays up through resume {n}");
    }

    running.live.ask(Ask::Resume);
    until("the budget is spent", || {
        the_call(&running).is_some_and(|call| call.state == protocol::CallState::Failed { reason: CallFailure::Lost, detail: super::DROPPED.to_owned() })
    });
    assert!(!running.hub.calls.describe().1, "giving up stops mediad");
    assert_eq!(heard.recv_timeout(Duration::from_secs(5)).expect("no further join"), 3);
}

#[test]
fn hangup_during_a_reconnect_leaves_at_once() {
    with_mediad();
    let (said, heard) = channel();
    let fake = fake_with("up", &[], move |_, mut conn| {
        conn.send(ready(1, &[ME], json!([])));
        answer_join(&mut conn, "c-1");
        let leave = conn.next(Duration::from_secs(3)).expect("leave");
        assert_eq!(leave["type"], "call.leave", "hangup leaves without joining again: {leave}");
        conn.send(json!({"type": "ok", "ref": leave["ref"]}));
        conn.send(json!({"type": "call.left", "room_id": ROOM, "user_id": ME, "reason": "left"}));
        let extra = conn.next(Duration::from_millis(1500));
        assert!(extra.is_none(), "no join after hangup: {extra:?}");
        let _ = said.send(());
        conn.idle(Duration::from_secs(2));
    });
    let running = run(&fake.base, QUICK);
    until("connected", || running.link().0 == Link::Connected);
    until("the health read", || !running.live.seats_only());
    assert_eq!(running.join_with_audio(ROOM), Ok(()));
    running.hub.calls.set_state(&running.hub, &running.key(ROOM), protocol::CallState::Reconnecting);
    // Both in one wake: a first try joins at once, and the hang-up has to win that wake.
    {
        let mut inner = lock(&running.live.inner);
        inner.queued.push_back(Ask::Resume);
        inner.queued.push_back(Ask::Hangup { room_id: ROOM.into() });
    }
    running.live.wake();
    heard.recv_timeout(Duration::from_secs(6)).expect("hung up without joining again");
    until("the seat is gone", || running.hub.occupants(&running.key(ROOM)).is_none());
}

fn left_with(room: &str, reason: &str) -> Value {
    json!({"type": "call.left", "room_id": room, "user_id": ME, "reason": reason})
}

fn failed_with(running: &Running, reason: CallFailure, detail: &str) -> bool {
    the_call(running).is_some_and(|call| call.state == protocol::CallState::Failed { reason, detail: detail.to_owned() })
}

/// A join with audio on a fake that has answered it, with the socket thread's reads settled.
fn in_a_call(fake: &Fake, timing: Timing) -> Running {
    let running = run(&fake.base, timing);
    until("connected", || running.link().0 == Link::Connected);
    until("the health read", || !running.live.seats_only());
    assert_eq!(running.join_with_audio(ROOM), Ok(()));
    running
}

/// The grace ran out with us still seated, as on a server that does not rebind a seat: the call
/// joins again on the resume budget, and when that is spent it says so.
#[test]
fn a_seat_the_server_let_go_is_taken_again_and_the_end_of_the_budget_is_said() {
    with_mediad();
    let fake = fake_with("up", &[], |_, mut conn| {
        conn.send(ready(1, &[ME, BEA], json!([{"room_id": ROOM, "participants": [{"user_id": BEA}]}])));
        answer_join(&mut conn, "c-1");
        for n in 0..3 {
            conn.idle(Duration::from_millis(200));
            conn.send(left_with(ROOM, "disconnected"));
            let again = answer_join(&mut conn, &format!("c-again-{n}"));
            assert!(again["sdp"].is_string(), "a fresh offer: {again}");
        }
        conn.idle(Duration::from_millis(200));
        conn.send(left_with(ROOM, "disconnected"));
        let after = conn.next(Duration::from_millis(800));
        assert!(after.is_none(), "the budget sends no further join: {after:?}");
        conn.idle(Duration::from_secs(5));
    });
    let running = in_a_call(&fake, QUICK);
    let long = Instant::now() + Duration::from_secs(30);
    while !failed_with(&running, CallFailure::Lost, super::DROPPED) {
        assert!(Instant::now() < long, "the call ends in words, not in silence: {:?}", the_call(&running).map(|call| call.state));
        assert!(the_call(&running).is_some(), "the call went with no words");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Every way the server ends a seat says why, a reason this build has not heard of too. Only
/// our own hang-up is quiet.
#[test]
fn every_reason_the_server_gives_for_ending_a_call_has_words() {
    with_mediad();
    let fake = fake_with("up", &[], |_, mut conn| {
        conn.send(ready(1, &[ME, BEA], json!([{"room_id": ROOM, "participants": [{"user_id": BEA}]}])));
        for reason in ["removed", "session_ended", "something_new"] {
            answer_join(&mut conn, "c-1");
            conn.idle(Duration::from_millis(100));
            conn.send(left_with(ROOM, reason));
        }
        conn.idle(Duration::from_secs(5));
    });
    let running = run(&fake.base, QUICK);
    until("connected", || running.link().0 == Link::Connected);
    until("the health read", || !running.live.seats_only());
    for (reason, words) in [(CallFailure::Refused, REMOVED), (CallFailure::Refused, ENDED), (CallFailure::Lost, super::SERVER_ENDED)] {
        assert_eq!(running.join_with_audio(ROOM), Ok(()));
        until("the call failed in words", || failed_with(&running, reason, words));
        assert!(running.hub.calls.end(&running.hub).is_some());
        running.live.ask(Ask::Hangup { room_id: ROOM.into() });
    }
}

/// A close that ends this account's socket for good ends its call too, in words. Nothing would
/// ever bring the call back, and it would sit reconnecting.
#[test]
fn a_socket_closed_for_good_ends_the_call_in_words() {
    with_mediad();
    for (code, reason, words) in [(4001, CallFailure::Refused, ENDED), (4003, CallFailure::Refused, REMOVED), (4008, CallFailure::Refused, REPLACED)] {
        let fake = fake_with("up", &[], move |_, mut conn| {
            conn.send(ready(1, &[ME], json!([])));
            answer_join(&mut conn, "c-1");
            conn.idle(Duration::from_millis(300));
            conn.close(code);
        });
        let running = in_a_call(&fake, QUICK);
        until("the call failed in words", || failed_with(&running, reason, words));
    }
}

/// Media and the socket went together (Wi-Fi to Ethernet). mediad's one word about it was
/// refused while down, but `ready` still lists our seat, so the call joins again from there.
#[test]
fn media_lost_while_the_socket_was_down_joins_again_on_ready() {
    with_mediad();
    let (said, heard) = channel();
    let fake = fake_with("up", &[], move |n, mut conn| {
        let seated = if n == 0 { json!([]) } else { json!([{"room_id": ROOM, "participants": [{"user_id": ME}]}]) };
        conn.send(ready(1, &[ME], seated));
        match n {
            0 => {
                answer_join(&mut conn, "c-1");
                conn.idle(Duration::from_millis(500));
                conn.close(1006);
            }
            _ => {
                let _ = said.send(answer_resume(&mut conn, "c-2", false));
                conn.idle(Duration::from_secs(5));
            }
        }
    });
    let running = in_a_call(&fake, QUICK);
    running.hub.calls.set_state(&running.hub, &running.key(ROOM), protocol::CallState::Reconnecting);
    heard.recv_timeout(Duration::from_secs(10)).expect("a fresh offer after the socket came back");
    until("the same call goes on", || the_call(&running).is_some_and(|call| !matches!(call.state, protocol::CallState::Failed { .. })));
}

/// The server stopped hearing our media and the call takes the seat again by itself. Until the
/// fresh offer is answered the server lists nobody, but the page still shows us seated: the
/// stage would otherwise say nobody is here under a connected call.
#[test]
fn a_seat_being_taken_again_keeps_us_on_the_page() {
    with_mediad();
    let (go, dropped) = channel::<()>();
    let dropped = std::sync::Mutex::new(dropped);
    let (said, heard) = channel();
    let fake = fake_with("up", &[], move |_, mut conn| {
        conn.send(ready(1, &[ME], json!([])));
        answer_join(&mut conn, "c-1");
        let _ = dropped.lock().expect("the drop signal").recv_timeout(Duration::from_secs(5));
        conn.send(json!({"type": "call.left", "room_id": ROOM, "user_id": ME, "reason": "media_lost"}));
        let again = conn.next(Duration::from_secs(5)).expect("the fresh offer");
        assert_eq!(again["type"], "call.join", "{again}");
        // Left unanswered: the seat is not back while the test looks.
        let _ = said.send(());
        conn.idle(Duration::from_secs(5));
    });
    let running = run(&fake.base, QUICK);
    until("connected", || running.link().0 == Link::Connected);
    until("the health read", || !running.live.seats_only());
    assert_eq!(running.join_with_audio(ROOM), Ok(()));
    until("my seat", || running.in_room(ROOM) == ["Ada"]);
    running.hub.calls.set_state(&running.hub, &running.key(ROOM), protocol::CallState::Joined);
    let _ = go.send(());
    heard.recv_timeout(Duration::from_secs(10)).expect("the rejoin went out");
    assert_eq!(running.in_room(ROOM), ["Ada"], "still seated on the page while the seat is taken again");
    assert_eq!(running.hub.occupants(&running.key(ROOM)).map(|inside| inside.total), Some(1));
}

/// The same, with the resume's own join lost with the socket: it is not forgotten.
#[test]
fn a_resume_lost_with_its_socket_is_taken_up_again_on_ready() {
    with_mediad();
    let (said, heard) = channel();
    let fake = fake_with("up", &[], move |n, mut conn| {
        let seated = if n == 0 { json!([]) } else { json!([{"room_id": ROOM, "participants": [{"user_id": ME}]}]) };
        conn.send(ready(1, &[ME], seated));
        match n {
            0 => {
                answer_join(&mut conn, "c-1");
                let lost = conn.next(Duration::from_secs(10)).expect("the resume's join");
                assert_eq!(lost["type"], "call.join");
                conn.close(1006);
            }
            _ => {
                let _ = said.send(answer_resume(&mut conn, "c-2", false));
                conn.idle(Duration::from_secs(5));
            }
        }
    });
    let running = in_a_call(&fake, QUICK);
    running.hub.calls.set_state(&running.hub, &running.key(ROOM), protocol::CallState::Reconnecting);
    running.live.ask(Ask::Resume);
    heard.recv_timeout(Duration::from_secs(10)).expect("a fresh offer after the socket came back");
}

/// The server keeps a seat across a reconnect, so a call hung up while the socket was down has
/// to leave it, or the seat stays with nobody behind it until the SFU gives up on it.
#[test]
fn a_seat_kept_for_a_call_hung_up_while_down_is_left_on_ready() {
    with_mediad();
    let (said, heard) = channel();
    let fake = fake_with("up", &[], move |n, mut conn| {
        let seated = if n == 0 { json!([]) } else { json!([{"room_id": ROOM, "participants": [{"user_id": ME}]}]) };
        conn.send(ready(1, &[ME], seated));
        match n {
            0 => {
                answer_join(&mut conn, "c-1");
                conn.idle(Duration::from_millis(500));
                conn.close(1006);
            }
            _ => {
                let _ = said.send(conn.next(Duration::from_secs(5)));
                conn.idle(Duration::from_secs(5));
            }
        }
    });
    let running = in_a_call(&fake, QUICK);
    assert!(running.hub.calls.end(&running.hub).is_some());
    let frame = heard.recv_timeout(Duration::from_secs(10)).expect("the second connection").expect("a frame");
    assert_eq!(frame["type"], "call.leave", "{frame}");
}

/// A reconnect whose `ready` lists our seat leaves the media alone: no join, nothing to mediad.
#[test]
fn a_reconnect_that_kept_the_seat_does_not_touch_working_media() {
    with_mediad();
    let (said, heard) = channel();
    let fake = fake_with("up", &[], move |n, mut conn| {
        let seated = if n == 0 { json!([]) } else { json!([{"room_id": ROOM, "participants": [{"user_id": ME}]}]) };
        conn.send(ready(1, &[ME], seated));
        match n {
            0 => {
                answer_join(&mut conn, "c-1");
                conn.idle(Duration::from_millis(300));
                conn.close(1006);
            }
            _ => {
                let _ = said.send(conn.next(Duration::from_millis(800)));
                conn.idle(Duration::from_secs(5));
            }
        }
    });
    let running = in_a_call(&fake, QUICK);
    let frame = heard.recv_timeout(Duration::from_secs(10)).expect("the second connection");
    assert!(frame.is_none(), "nothing is sent: {frame:?}");
    let call = the_call(&running).expect("the call stays up");
    assert!(!matches!(call.state, protocol::CallState::Failed { .. }), "{:?}", call.state);
    assert!(running.hub.calls.describe().1, "mediad stays up");
}

/// A rejoin the server never answers (a socket half dead) does not end the call at once: each
/// try spends the budget, and the budget's end is said as any other drop's is.
#[test]
fn a_rejoin_nobody_answers_is_tried_again_within_the_budget() {
    with_mediad();
    let tries = Arc::new(AtomicUsize::new(0));
    let counted = tries.clone();
    let fake = fake_with("up", &[], move |_, mut conn| {
        conn.send(ready(1, &[ME], json!([])));
        answer_join(&mut conn, "c-1");
        while let Some(frame) = conn.next(Duration::from_secs(12)) {
            if frame["type"] == "call.join" {
                counted.fetch_add(1, Ordering::SeqCst);
            }
        }
    });
    let timing = Timing { answer: Duration::from_millis(300), ..QUICK };
    let running = in_a_call(&fake, timing);
    running.hub.calls.set_state(&running.hub, &running.key(ROOM), protocol::CallState::Reconnecting);
    running.live.ask(Ask::Resume);
    let long = Instant::now() + Duration::from_secs(15);
    while !failed_with(&running, CallFailure::Lost, super::DROPPED) {
        assert!(Instant::now() < long, "{:?}", the_call(&running).map(|call| call.state));
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(tries.load(Ordering::SeqCst), 3, "each of the three resumes joined");
}

#[test]
fn a_join_with_audio_the_server_refuses_says_why_and_stops_mediad() {
    with_mediad();
    let fake = fake_with("up", &[], |_, mut conn| {
        conn.send(ready(1, &[ME], json!([])));
        for code in ["bad_sdp", "media_unavailable"] {
            let join = conn.next(Duration::from_secs(30)).expect("a join");
            assert!(join["sdp"].is_string());
            conn.send(json!({"type": "error", "ref": join["ref"], "code": code}));
        }
        conn.idle(Duration::from_secs(5));
    });
    let running = run(&fake.base, QUICK);
    until("connected", || running.link().0 == Link::Connected);
    until("the health read", || !running.live.seats_only());
    for words in ["The server couldn't use tinyclient's audio setup.", "This server's audio isn't available. Try again later."] {
        assert_eq!(running.join_with_audio(ROOM), Err(words.to_owned()));
        until("no call left behind", || running.hub.calls.describe().0.is_none());
    }
}

/// A TLS `ExternalSender`, as tinyserver sends it in `start`: a P-256 key (not checked until a
/// proposal is) and a basic credential.
fn external_sender() -> String {
    use base64::Engine;
    let mut sender = vec![0x40, 0x41, 0x04];
    sender.extend([7u8; 64]);
    sender.extend([0x00, 0x01, 10]);
    sender.extend(b"tinyserver");
    base64::engine::general_purpose::STANDARD.encode(sender)
}

/// On a server that encrypts calls end to end, the join says so, the server's `call.e2ee`
/// frames reach mediad in order, what mediad answers reaches the server, and the call says how
/// it is protected: never end to end before the group has keys, and transport-only, naming who
/// cannot, when the server turns it off.
#[test]
fn an_end_to_end_encrypted_join_carries_mediads_key_package_and_says_how_the_call_is_protected() {
    with_mediad();
    let (said, heard) = channel();
    let fake = fake_with("e2ee", &[], move |_, mut conn| {
        conn.send(ready(1, &[ME, BEA], json!([{"room_id": ROOM, "participants": [{"user_id": BEA, "e2ee": true}]}])));
        let join = conn.next(Duration::from_secs(30)).expect("a join");
        assert_eq!(join["e2ee"], 1, "the join offers end-to-end encryption: {join}");
        let sdp = join["sdp"].as_str().expect("an offer");
        conn.send(json!({"type": "call.answer", "ref": join["ref"], "call_id": "c-1", "sdp": answer_for(sdp)}));
        conn.send(json!({"type": "call.e2ee", "room_id": ROOM, "op": "start", "version": 1, "external_sender": external_sender()}));
        conn.send(json!({"type": "call.joined", "room_id": ROOM, "user_id": ME, "e2ee": true}));
        let package = conn.next(Duration::from_secs(10)).expect("mediad's key package");
        let _ = said.send(package);
        // Someone without end-to-end encryption joins: the server turns it off for the room.
        conn.send(json!({"type": "call.joined", "room_id": ROOM, "user_id": "55555555-5555-5555-5555-555555555555", "e2ee": false}));
        conn.send(json!({"type": "call.e2ee", "room_id": ROOM, "op": "off", "user_ids": ["55555555-5555-5555-5555-555555555555"]}));
        conn.idle(Duration::from_secs(5));
    });
    let running = run(&fake.base, QUICK);
    // What chatd's server does: mediad's frames for the server go to this account's socket.
    let socket = running.live.clone();
    running.hub.calls.on_signal(move |_, frame| socket.ask(Ask::E2ee { frame }));
    until("connected", || running.link().0 == Link::Connected);
    until("the health read", || !running.live.seats_only());
    assert_eq!(running.join_with_audio(ROOM), Ok(()));
    let package = heard.recv_timeout(Duration::from_secs(15)).expect("the key package reached the server");
    assert_eq!((package["type"].as_str(), package["op"].as_str()), (Some("call.e2ee"), Some("key_package")), "{package}");
    assert!(package["data"].as_str().is_some_and(|data| data.len() > 100));
    let security = || the_call(&running).and_then(|call| call.security);
    let off = Instant::now() + Duration::from_secs(10);
    // The server's `off` blocks the call: it is not carried on unencrypted on the server's word.
    while security().is_none_or(|security| security.mode != protocol::SecurityMode::Blocked) {
        assert!(Instant::now() < off, "the call says encryption was turned off: {:?}", security());
        // Until then it is being set up, and never end to end without a group.
        assert_ne!(security().map(|security| security.mode), Some(protocol::SecurityMode::EndToEnd));
        std::thread::sleep(Duration::from_millis(20));
    }
    let said = security().expect("said");
    assert_eq!(said.unsupported, ["55555555-5555-5555-5555-555555555555"]);
    assert!(!said.server_lacks && !said.required && said.code.is_empty() && said.members.is_empty());
    // The person chooses to carry on: only then is it transport only.
    assert!(matches!(running.hub.calls.request(&running.hub, &protocol::MediaRequest::TinyTransport), Ok(protocol::MediaResponse::Done)));
    until("transport only, by choice", || security().is_some_and(|security| security.mode == protocol::SecurityMode::Transport));
    assert!(running.hub.calls.end(&running.hub).is_some());
    running.live.ask(Ask::Hangup { room_id: ROOM.into() });
}

#[test]
fn after_a_restart_a_call_with_audio_joins_again_with_a_fresh_offer() {
    with_mediad();
    let (said, heard) = channel();
    let fake = fake_with("up", &[], move |n, mut conn| {
        conn.send(ready(1, &[ME], json!([])));
        match n {
            0 => {
                let join = answer_join(&mut conn, "c-1");
                let _ = said.send(join["sdp"].as_str().unwrap_or("").to_owned());
                conn.idle(Duration::from_millis(200));
                conn.close(1012);
            }
            _ => {
                let join = answer_join(&mut conn, "c-2");
                let _ = said.send(join["sdp"].as_str().unwrap_or("").to_owned());
                conn.idle(Duration::from_secs(5));
            }
        }
    });
    let running = run(&fake.base, QUICK);
    until("connected", || running.link().0 == Link::Connected);
    until("the health read", || !running.live.seats_only());
    assert_eq!(running.join_with_audio(ROOM), Ok(()));
    let first = heard.recv_timeout(Duration::from_secs(5)).expect("the first offer");
    let again = heard.recv_timeout(Duration::from_secs(30)).expect("the offer after the restart");
    let ufrag = |sdp: &str| sdp.lines().find(|line| line.starts_with("a=ice-ufrag:")).map(str::to_owned);
    assert_ne!(ufrag(&first), ufrag(&again), "a new media session");
    until("the seat again", || running.in_room(ROOM) == ["Ada"]);
    let call = the_call(&running).expect("the same call goes on");
    assert!(!matches!(call.state, protocol::CallState::Failed { .. }), "{:?}", call.state);
}

#[test]
fn a_seat_lost_with_the_socket_is_taken_again_and_one_left_on_purpose_is_not() {
    let fake = fake(&[], |n, mut conn| {
        conn.send(ready(1, &[ME], json!([])));
        match n {
            0 => {
                let join = conn.next(Duration::from_secs(5)).expect("a join");
                conn.send(json!({"type": "ok", "ref": join["ref"]}));
                conn.send(json!({"type": "call.joined", "room_id": ROOM, "user_id": ME}));
                conn.idle(Duration::from_millis(100));
                // A restart: no call.left, the close is the signal.
                conn.close(1012);
            }
            1 => {
                let join = conn.next(Duration::from_secs(5)).expect("the seat taken again");
                assert_eq!(join["type"], "call.join");
                assert_eq!(join["room_id"], ROOM);
                conn.send(json!({"type": "ok", "ref": join["ref"]}));
                conn.send(json!({"type": "call.joined", "room_id": ROOM, "user_id": ME}));
                conn.idle(Duration::from_millis(600));
                conn.send(json!({"type": "call.left", "room_id": ROOM, "user_id": ME, "reason": "media_lost"}));
                conn.idle(Duration::from_millis(100));
                conn.close(1012);
            }
            _ => {
                let unasked = conn.next(Duration::from_millis(500));
                assert!(unasked.is_none(), "a seat taken away is not taken back: {unasked:?}");
                conn.idle(Duration::from_secs(5));
            }
        }
    });
    let running = run(&fake.base, QUICK);
    until("connected", || running.link().0 == Link::Connected);
    assert_eq!(running.join_with_audio(ROOM), Ok(()));
    for _ in 0..2 {
        fake.connected(Duration::from_secs(5)).expect("a connection");
    }
    until("in the room after the restart", || running.in_room(ROOM) == ["Ada"]);
    until("the seat lost", || running.hub.occupants(&running.key(ROOM)).is_none());
    fake.connected(Duration::from_secs(5)).expect("the third connection");
    std::thread::sleep(Duration::from_millis(700));
    assert!(running.hub.occupants(&running.key(ROOM)).is_none());
}

fn saved_for(base: &str) -> Saved {
    Saved { base_url: base.to_owned(), token: "t".to_owned(), user_id: ME.to_owned(), email: None, display_name: "Ada".to_owned(), role: "owner".to_owned(), plain_http_ok: false, e2ee: None }
}

/// What the page reads of one seat beyond mute and deafen.
fn flags_of(base: &str, room: &str, user: &str) -> Option<protocol::TinySeat> {
    let known = super::super::manage::known(&saved_for(base));
    known.seats.get(room).and_then(|seats| seats.iter().find(|seat| seat.user_id == user)).cloned()
}

#[test]
fn moderation_and_moves_reach_the_server_and_its_flags_reach_the_page() {
    let fake = fake(&[], |_, mut conn| {
        conn.send(ready(1, &[ME, BEA], json!([{"room_id": OTHER_ROOM, "participants": [{"user_id": BEA, "server_muted": true, "suppressed": true}]}])));
        while let Some(frame) = conn.next(Duration::from_secs(10)) {
            let reference = frame["ref"].clone();
            match frame["type"].as_str().unwrap_or("") {
                "call.moderate" => {
                    assert_eq!((frame["room_id"].as_str(), frame["user_id"].as_str()), (Some(OTHER_ROOM), Some(BEA)));
                    assert_eq!(frame["server_deafened"], true);
                    assert!(frame.get("server_muted").is_none(), "what was not asked is not sent");
                    conn.send(json!({"type": "ok", "ref": reference}));
                    conn.send(json!({"type": "call.state", "room_id": OTHER_ROOM, "user_id": BEA, "muted": false, "deafened": false, "server_muted": true, "server_deafened": true, "suppressed": true, "priority": false}));
                }
                "call.move" if frame["user_id"] == "owner" => conn.send(json!({"type": "error", "ref": reference, "code": "hierarchy"})),
                "call.move" => {
                    assert_eq!(frame["room_id"], ROOM);
                    conn.send(json!({"type": "ok", "ref": reference}));
                    conn.send(json!({"type": "call.left", "room_id": OTHER_ROOM, "user_id": BEA, "reason": "moved"}));
                    conn.send(json!({"type": "call.joined", "room_id": ROOM, "user_id": BEA, "participant": {"user_id": BEA, "server_muted": true}}));
                }
                "call.join" if frame["room_id"] == "crowded" => conn.send(json!({"type": "error", "ref": reference, "code": "room_full"})),
                "call.join" => {
                    let room = frame["room_id"].as_str().unwrap_or("").to_owned();
                    conn.send(json!({"type": "ok", "ref": reference}));
                    conn.send(json!({"type": "call.joined", "room_id": room, "user_id": ME}));
                    if room == ROOM {
                        // A moderator moves us: the old seat goes, and we are told where to.
                        conn.idle(Duration::from_millis(100));
                        conn.send(json!({"type": "call.left", "room_id": ROOM, "user_id": ME, "reason": "moved"}));
                        conn.send(json!({"type": "call.moved", "room_id": OTHER_ROOM}));
                    }
                }
                _ => conn.send(json!({"type": "error", "ref": reference, "code": "unknown_type"})),
            }
        }
    });
    let running = run(&fake.base, QUICK);
    until("connected", || running.link().0 == Link::Connected);
    until("Bea's seat as the server describes it", || flags_of(&fake.base, OTHER_ROOM, BEA).is_some_and(|seat| seat.server_muted && seat.suppressed && !seat.server_deafened));

    let since = running.hub.seq();
    let moderate = |reply| Ask::Moderate { room_id: OTHER_ROOM.into(), user_id: BEA.into(), server_muted: None, server_deafened: Some(true), reply };
    assert_eq!(running.ask(moderate), Ok(()));
    until("Bea server-deafened", || flags_of(&fake.base, OTHER_ROOM, BEA).is_some_and(|seat| seat.server_deafened));
    until("the page told", || running.told_tiny(since));

    assert_eq!(running.ask(|reply| Ask::Move { user_id: "owner".into(), room_id: ROOM.into(), reply }), Err(crate::adapters::tiny::HIERARCHY.to_owned()));
    assert_eq!(running.ask(|reply| Ask::Move { user_id: BEA.into(), room_id: ROOM.into(), reply }), Ok(()));
    until("Bea moved, still server-muted", || running.in_room(ROOM) == ["Bea"] && flags_of(&fake.base, ROOM, BEA).is_some_and(|seat| seat.server_muted));
    assert!(running.hub.occupants(&running.key(OTHER_ROOM)).is_none());

    assert_eq!(running.ask(|reply| Ask::Join { room_id: "crowded".into(), reply }), Err("That room is full.".to_owned()));
    // Moved by a moderator, we join where we were sent without being asked.
    assert_eq!(running.ask(|reply| Ask::Join { room_id: ROOM.into(), reply }), Ok(()));
    until("in the room we were moved to", || running.in_room(OTHER_ROOM) == ["Ada"]);
    assert_eq!(running.in_room(ROOM), ["Bea"]);
}

#[test]
fn a_share_or_camera_started_mid_call_reaches_the_page() {
    let fake = fake(&[], |_, mut conn| {
        conn.send(ready(1, &[ME, BEA], json!([{"room_id": ROOM, "participants": [{"user_id": BEA}]}])));
        conn.idle(Duration::from_millis(300));
        conn.send(json!({"type": "call.state", "room_id": ROOM, "user_id": BEA, "muted": false, "deafened": false, "camera": false, "sharing": true}));
        conn.idle(Duration::from_millis(300));
        conn.send(json!({"type": "call.state", "room_id": ROOM, "user_id": BEA, "muted": false, "deafened": false, "camera": true, "sharing": false}));
        conn.idle(Duration::from_secs(5));
    });
    let running = run(&fake.base, QUICK);
    until("Bea seated, not sharing", || flags_of(&fake.base, ROOM, BEA).is_some_and(|seat| !seat.sharing && !seat.camera));
    let since = running.hub.seq();
    until("Bea sharing", || flags_of(&fake.base, ROOM, BEA).is_some_and(|seat| seat.sharing));
    until("the page told of the share", || running.told_tiny(since));
    let since = running.hub.seq();
    until("Bea's camera on, share off", || flags_of(&fake.base, ROOM, BEA).is_some_and(|seat| seat.camera && !seat.sharing));
    until("the page told of the camera", || running.told_tiny(since));
}

#[test]
fn a_moved_call_with_audio_goes_along_muted_and_priority_reaches_the_server() {
    with_mediad();
    let (said, heard) = channel();
    let fake = fake_with("up", &[], move |_, mut conn| {
        conn.send(ready(1, &[ME, BEA], json!([{"room_id": ROOM, "participants": [{"user_id": BEA, "priority": true}]}])));
        answer_join(&mut conn, "c-1");
        let state = conn.next(Duration::from_secs(5)).expect("call.state with priority");
        assert_eq!((state["type"].as_str(), state["muted"].as_bool(), state["priority"].as_bool()), (Some("call.state"), Some(false), Some(true)));
        conn.send(json!({"type": "ok", "ref": state["ref"]}));
        let state = conn.next(Duration::from_secs(5)).expect("call.state without priority");
        assert!(state.get("priority").is_none(), "{state}");
        conn.send(json!({"type": "ok", "ref": state["ref"]}));
        conn.send(json!({"type": "call.moved", "room_id": OTHER_ROOM}));
        conn.send(json!({"type": "call.left", "room_id": ROOM, "user_id": ME, "reason": "moved"}));
        let join = conn.next(Duration::from_secs(30)).expect("a join where we were moved");
        assert_eq!(join["room_id"], OTHER_ROOM);
        let sdp = join["sdp"].as_str().expect("a fresh offer");
        conn.send(json!({"type": "call.answer", "ref": join["ref"], "call_id": "c-2", "sdp": answer_for(sdp)}));
        conn.send(json!({"type": "call.joined", "room_id": OTHER_ROOM, "user_id": ME}));
        let _ = said.send(());
        conn.idle(Duration::from_secs(5));
    });
    let running = run(&fake.base, QUICK);
    until("connected", || running.link().0 == Link::Connected);
    until("the health read", || !running.live.seats_only());
    assert_eq!(running.join_with_audio(ROOM), Ok(()));
    until("the call", || the_call(&running).is_some());
    running.hub.calls.set_audio(&running.hub, true, false).expect("mute in the call");
    until("Bea holds priority in the roster", || the_call(&running).is_some_and(|call| call.participants.iter().any(|who| who.id == BEA && who.priority)));
    running.live.ask(Ask::Priority { on: true });
    running.live.ask(Ask::Priority { on: true });
    running.live.ask(Ask::Priority { on: false });
    heard.recv_timeout(Duration::from_secs(30)).expect("the moved join answered");
    let moved = running.key(OTHER_ROOM);
    until("the same call, in the new room", || running.hub.calls.describe().0.is_some_and(|call| call.conversation == moved));
    let call = running.hub.calls.describe().0.expect("the call");
    assert!(call.muted, "mute goes along");
    assert!(!matches!(call.state, protocol::CallState::Failed { .. }), "{:?}", call.state);
    until("in the new room", || running.in_room(OTHER_ROOM) == ["Ada"]);
    running.live.ask(Ask::Hangup { room_id: OTHER_ROOM.into() });
}

#[test]
fn every_refusal_has_words_and_every_address_has_a_socket() {
    assert_eq!(words(false, "full"), "That room is full.");
    assert_eq!(words(false, "room_full"), "That room is full.");
    assert_eq!(words(false, "banned"), "You're banned from this server.");
    assert_eq!(words(false, "timed_out"), "You're timed out on this server, so you can't join calls for now.");
    assert_eq!(words(true, "hierarchy"), crate::adapters::tiny::HIERARCHY);
    assert_eq!(words(false, "server_full"), "Every seat on this server is taken. Try again later.");
    assert_eq!(words(false, "not_found"), "That room is gone.");
    assert_eq!(words(true, "not_found"), "They're not in that room's call.");
    assert_eq!(words(true, "forbidden"), "You can't do that.");
    assert_eq!(words(false, "slow_down"), "Too many tries. Wait a moment, then try again.");
    assert_eq!(words(false, "unavailable"), "The server had a problem. Try again in a moment.");
    assert_eq!(words(false, "unknown_type"), "This server doesn't take calls yet.");
    assert_eq!(words(false, "bad_frame"), "The server couldn't read that request.");
    assert_eq!(words(false, "bad_sdp"), "The server couldn't use tinyclient's audio setup.");
    assert_eq!(words(false, "media_unavailable"), "This server's audio isn't available. Try again later.");
    assert_eq!(words(false, "share_taken"), "That didn't work. Try again.");

    assert_eq!(live_url("http://127.0.0.1:8080", None).as_deref(), Some("ws://127.0.0.1:8080/v1/live"));
    assert_eq!(live_url("https://chat.example/", Some(42)).as_deref(), Some("wss://chat.example/v1/live?since=42"));
    assert_eq!(live_url("ftp://chat.example", None), None);

    for (code, end) in [(4001, End::SignedOut), (4002, End::Resync), (4003, End::Removed), (4008, End::Replaced), (4029, End::SlowDown)] {
        assert_eq!(closed(code, ""), end);
    }
    for code in [1011, 1012, 4000, 1009, 1006] {
        assert!(matches!(closed(code, "x"), End::Dropped(_)), "{code}");
    }
}

/// Against a tinyserver that is already serving, as an owner or an admin. Not part of
/// `cargo test`: it needs `TINY_LIVE_SESSION`, one saved session (sign in once with the sheet,
/// then copy it). It makes one room, sits in it, leaves, and deletes the room again. The session
/// is left signed in.
#[test]
#[ignore]
fn live_socket_round_trip() {
    let session = std::env::var("TINY_LIVE_SESSION").expect("TINY_LIVE_SESSION");
    let saved = super::super::parse(&session).expect("a saved Tiny session");
    let base = saved.base_url.clone();
    assert!(matches!(saved.role.as_str(), "owner" | "admin"), "the room is made by an owner or an admin");
    let hub = Arc::new(Hub::new(Store::open(std::path::Path::new(":memory:")).expect("a store in memory")));
    let account = AccountKey { network: Network::Tiny, account: saved.user_id.clone() };
    let (adapter, ctx, _inbox) = local(account.clone(), hub.clone());
    ctx.link(Link::Offline);
    let live = Arc::new(Live::new().expect("a wake pair"));
    let (socket, socket_live) = (saved.clone(), live.clone());
    let thread = std::thread::spawn(move || keep_live(&ctx, &socket, &socket_live, &SERVER));
    let running = Running { hub, account, live, adapter: Some(adapter), thread: Some(thread) };
    until("the live socket", || running.link().0 == Link::Connected);
    assert_eq!(running.hub.presence(&running.key(&saved.user_id)), Presence::Online, "ready lists me online");

    let made = super::super::call("POST", &format!("{base}/v1/rooms"), Some(&saved.token), Some(json!({"name": "tinyclient live test"})));
    let room = match made {
        Ok((201, body)) => body["id"].as_str().expect("a room id").to_owned(),
        _ => panic!("the room was not made"),
    };
    let since = running.hub.seq();
    until("room.created reaches the page", || running.told_tiny(since));
    let joined = running.ask(|reply| Ask::Join { room_id: room.clone(), reply });
    let left = joined.as_ref().ok().map(|()| {
        until("my seat", || running.in_room(&room).len() == 1);
        running.ask(|reply| Ask::Leave { reply })
    });
    let gone = super::super::call("DELETE", &format!("{base}/v1/rooms/{room}"), Some(&saved.token), None);
    assert!(matches!(gone, Ok((204, _))), "the room was put back");
    assert_eq!(joined, Ok(()));
    assert_eq!(left, Some(Ok(())));
    until("the seat gone", || running.hub.occupants(&running.key(&room)).is_none());
    drop(running);
}

/// One side of a call played by hand, as a second tinyclient would: its own live socket and its
/// own mediad, with the offer and answer carried between them here.
struct Hand {
    ws: WebSocket<tungstenite::stream::MaybeTlsStream<TcpStream>>,
    mediad: std::process::Child,
    stdin: Option<std::process::ChildStdin>,
    frames: Receiver<protocol::MediaResponse>,
}

impl Hand {
    fn join(saved: &Saved, room: &str, ice: &str, sink: &std::path::Path) -> Hand {
        let url = live_url(&saved.base_url, None).expect("a live address");
        let mut request = url.into_client_request().expect("a request");
        request.headers_mut().insert("Authorization", HeaderValue::from_str(&format!("Bearer {}", saved.token)).expect("a header"));
        let (ws, _) = tungstenite::connect(request).expect("the second live socket");
        if let tungstenite::stream::MaybeTlsStream::Plain(tcp) = ws.get_ref() {
            tcp.set_read_timeout(Some(Duration::from_millis(200))).expect("a read timeout");
        }
        let mut mediad = std::process::Command::new(std::env::var_os("TINYCLIENT_MEDIAD").expect("mediad"))
            .arg("1")
            .env("TINYCLIENT_MEDIAD_AUDIO", "tone")
            .env("TINYCLIENT_MEDIAD_SINK", sink)
            .env("TINYCLIENT_MEDIAD_ICE", ice)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("the second mediad");
        let stdin = mediad.stdin.take();
        let mut stdout = mediad.stdout.take().expect("stdout");
        let (found, frames) = channel();
        std::thread::spawn(move || {
            while let Ok(frame) = protocol::read_frame::<protocol::MediaResponse>(&mut stdout) {
                if found.send(frame).is_err() {
                    break;
                }
            }
        });
        let mut hand = Hand { ws, mediad, stdin, frames };
        assert!(matches!(hand.frames.recv_timeout(Duration::from_secs(10)), Ok(protocol::MediaResponse::Ready { .. })));
        let host = tungstenite::http::Uri::try_from(saved.base_url.as_str()).expect("an address").host().unwrap_or("").to_owned();
        let offer = TinyOffer { user_id: saved.user_id.clone(), host, slots: ROOM_CAP - 1, muted: false, deafened: false, e2ee: None, video_slots: 0 };
        let protocol::MediaResponse::Offer { sdp } = hand.ask(protocol::MediaRequest::TinyOffer(offer)) else {
            panic!("no offer");
        };
        hand.send(json!({"type": "call.join", "ref": "join", "room_id": room, "sdp": sdp}));
        let answer = hand.until("call.answer", |frame| frame["type"] == "call.answer");
        let call_id = answer["call_id"].as_str().expect("a call id").to_owned();
        assert_eq!(hand.ask(protocol::MediaRequest::TinyAnswer { sdp: answer["sdp"].as_str().expect("an answer").to_owned() }), protocol::MediaResponse::Done);
        let slots = hand.until("call.slots", |frame| frame["type"] == "call.slots" && frame["call_id"] == call_id.as_str());
        let audio = slots["audio"].as_array().into_iter().flatten().map(|slot| TinySlot { mid: slot["mid"].as_str().unwrap_or("").into(), user_id: slot["user_id"].as_str().unwrap_or("").into() });
        assert_eq!(hand.ask(protocol::MediaRequest::TinySlots { audio: audio.collect() }), protocol::MediaResponse::Done);
        hand
    }

    fn send(&mut self, frame: Value) {
        self.ws.send(Message::text(frame.to_string())).expect("sent");
    }

    fn ask(&mut self, request: protocol::MediaRequest) -> protocol::MediaResponse {
        protocol::write_frame(self.stdin.as_mut().expect("stdin"), &request).expect("written");
        loop {
            let frame = self.frames.recv_timeout(Duration::from_secs(10)).expect("mediad answered");
            if frame.is_reply() {
                return frame;
            }
        }
    }

    /// The first frame from the server that matches, pinging meanwhile.
    fn until(&mut self, what: &str, matches: impl Fn(&Value) -> bool) -> Value {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            assert!(Instant::now() < deadline, "no {what}");
            match self.ws.read() {
                Ok(Message::Text(text)) => {
                    let frame: Value = serde_json::from_str(text.as_str()).expect("JSON");
                    if matches(&frame) {
                        return frame;
                    }
                }
                Ok(_) => {}
                Err(tungstenite::Error::Io(err)) if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
                Err(err) => panic!("the second live socket: {err}"),
            }
        }
    }

    fn leave(mut self) {
        self.send(json!({"type": "call.leave", "ref": "leave"}));
        self.until("its leave answered", |frame| frame["ref"] == "leave");
        self.stdin.take();
        let _ = self.mediad.wait();
        let _ = self.ws.close(None);
    }
}

/// The level of the last half second a mediad played into `sink`. The tone is about 5657.
fn played_level(sink: &std::path::Path) -> f64 {
    let bytes = std::fs::read(sink).unwrap_or_default();
    let pcm: Vec<i16> = bytes.chunks_exact(2).map(|pair| i16::from_le_bytes([pair[0], pair[1]])).collect();
    let tail = &pcm[pcm.len().saturating_sub(48_000)..];
    (tail.iter().map(|&s| f64::from(s).powi(2)).sum::<f64>() / tail.len().max(1) as f64).sqrt()
}

/// A call with audio against a real tinyserver with media on, over UDP and then over ICE-TCP
/// alone. Not part of `cargo test`: it needs the server running. From tinyserver's checkout:
///
/// ```sh
/// TINYSERVER_PUBLIC_IP=127.0.0.1 cargo run -- serve
/// ```
///
/// and from this one, with two saved sessions (sign in once with the sheet for each, then copy
/// them): an owner's or an admin's, and a member's on the same server.
///
/// ```sh
/// TINY_LIVE_SESSION='{…}' TINY_LIVE_SESSION_BEA='{…}' \
///   cargo test -p chatd --lib tiny_server_call -- --ignored --nocapture
/// ```
///
/// Ada is the first, through chatd's own live socket and call, as the app runs it. Bea is the
/// second, played by hand. Each must hear the other's tone. The room is removed afterwards and
/// both sessions are left signed in.
#[test]
#[ignore]
fn tiny_server_call() {
    with_mediad();
    let session = std::env::var("TINY_LIVE_SESSION").expect("TINY_LIVE_SESSION");
    let owner = super::super::parse(&session).expect("a saved Tiny session");
    let base = owner.base_url.clone();
    assert!(matches!(owner.role.as_str(), "owner" | "admin"), "the room is made by an owner or an admin");
    let made = super::super::call("POST", &format!("{base}/v1/rooms"), Some(&owner.token), Some(json!({"name": "tinyclient audio test"})));
    let Ok((201, room)) = made else { panic!("the room was not made") };
    let room = room["id"].as_str().expect("a room id").to_owned();
    let bea = std::env::var("TINY_LIVE_SESSION_BEA").expect("TINY_LIVE_SESSION_BEA");
    let bea = super::super::parse(&bea).expect("Bea's saved Tiny session");
    assert_eq!(bea.base_url, base, "both sessions are on the same server");

    let outcome = std::panic::catch_unwind(|| {
        for ice in ["udp", "tcp"] {
            let (ada_sink, bea_sink) = (std::env::temp_dir().join(format!("tc-call-{ice}-ada.pcm")), std::env::temp_dir().join(format!("tc-call-{ice}-bea.pcm")));
            std::env::set_var("TINYCLIENT_MEDIAD_ICE", ice);
            std::env::set_var("TINYCLIENT_MEDIAD_SINK", &ada_sink);
            let hub = Arc::new(Hub::new(Store::open(std::path::Path::new(":memory:")).expect("a store in memory")));
            let account = AccountKey { network: Network::Tiny, account: owner.user_id.clone() };
            let (adapter, ctx, _inbox) = local(account.clone(), hub.clone());
            ctx.link(Link::Offline);
            let live = Arc::new(Live::new().expect("a wake pair"));
            let (socket, socket_live) = (owner.clone(), live.clone());
            let thread = std::thread::spawn(move || keep_live(&ctx, &socket, &socket_live, &SERVER));
            let ada = Running { hub, account, live, adapter: Some(adapter), thread: Some(thread) };
            until("the live socket", || ada.link().0 == Link::Connected);
            until("the server's audio is up", || !ada.live.seats_only());

            assert_eq!(ada.join_with_audio(&room), Ok(()));
            let bea_hand = Hand::join(&bea, &room, ice, &bea_sink);
            let joined = Instant::now();
            let call = || ada.hub.calls.describe().0.filter(|call| call.conversation == ada.key(&room));
            while call().is_none_or(|call| call.state != protocol::CallState::Joined) {
                assert!(joined.elapsed() < Duration::from_secs(15), "Ada's call is up over {ice}: {:?}", call());
                std::thread::sleep(Duration::from_millis(50));
            }
            while !((3000. ..7000.).contains(&played_level(&ada_sink)) && (3000. ..7000.).contains(&played_level(&bea_sink))) {
                assert!(joined.elapsed() < Duration::from_secs(20), "each hears the other over {ice}: {} {}", played_level(&ada_sink), played_level(&bea_sink));
                std::thread::sleep(Duration::from_millis(100));
            }
            tracing::warn!("over {ice}: Ada hears {:.0}, Bea hears {:.0}", played_level(&ada_sink), played_level(&bea_sink));
            assert!(call().is_some_and(|call| call.participants.iter().any(|who| who.id == bea.user_id)), "Bea is on Ada's roster");
            bea_hand.leave();
            assert_eq!(ada.ask(|reply| Ask::Leave { reply }), Ok(()));
            until("Ada's call over", || call().is_none());
            drop(ada);
            let _ = std::fs::remove_file(&ada_sink);
            let _ = std::fs::remove_file(&bea_sink);
        }
    });
    std::env::remove_var("TINYCLIENT_MEDIAD_ICE");
    std::env::remove_var("TINYCLIENT_MEDIAD_SINK");
    let gone = super::super::call("DELETE", &format!("{base}/v1/rooms/{room}"), Some(&owner.token), None);
    assert!(matches!(gone, Ok((204, _))), "the room was put back");
    if let Err(panic) = outcome {
        std::panic::resume_unwind(panic);
    }
}

#[test]
fn an_incognito_host_or_a_requiring_room_never_carries_a_call_on_unencrypted() {
    // An ordinary self-hosted server: the person decides, call by call.
    assert_eq!(must_encrypt("chat.example.org", false, true), Ok(false));
    assert_eq!(must_encrypt("192.168.1.120", false, false), Ok(false), "a server with no e2ee is joined, and says so");
    // Incognito promises encrypted calls: required, and not joined at all without encryption.
    assert_eq!(must_encrypt("c-7f3k2x9q.incognito.tinyclient.io", false, true), Ok(true));
    assert_eq!(must_encrypt("incognito.tinyclient.io", false, false), Err(INCOGNITO_CANNOT_ENCRYPT));
    assert_eq!(must_encrypt("evilincognito.tinyclient.io", false, true), Ok(false), "only Incognito's own names");
    assert_eq!(must_encrypt("c-1.tinycloud.chat", false, true), Ok(false), "not a domain Incognito owns");
    // A room that requires it, on any server.
    assert_eq!(must_encrypt("chat.example.org", true, true), Ok(true));
    assert_eq!(must_encrypt("chat.example.org", true, false), Err(ROOM_CANNOT_ENCRYPT));
}

const DIRECT: &str = "55555555-5555-5555-5555-555555555555";
const RING_ID: &str = "66666666-6666-6666-6666-666666666666";

fn ringing(kind: &str, caller: &str) -> Value {
    json!({
        "type": kind,
        "direct_id": DIRECT,
        "ring_id": RING_ID,
        "caller_id": caller,
        "callee_id": if caller == ME { BEA } else { ME },
    })
}

fn direct_call(running: &Running) -> Option<protocol::Call> {
    running
        .hub
        .calls
        .describe()
        .0
        .filter(|call| call.conversation == running.key(DIRECT))
}

#[test]
fn a_declined_direct_ring_fails_without_joining() {
    let fake = fake(&[], |_, mut conn| {
        conn.send(ready(1, &[ME, BEA], json!([])));
        let ring = conn.next(Duration::from_secs(5)).expect("call.ring");
        assert_eq!(ring["type"], "call.ring");
        assert_eq!(ring["direct_id"], DIRECT);
        conn.send(ringing("call.ringing", ME));
        conn.send(ringing("call.declined", ME));
        conn.send(json!({"type": "ok", "ref": ring["ref"]}));
        let extra = conn.next(Duration::from_millis(400));
        assert!(extra.is_none(), "a declined ring never joins: {extra:?}");
        conn.idle(Duration::from_millis(400));
    });
    let running = run(&fake.base, QUICK);
    until("connected", || running.link().0 == Link::Connected);
    assert!(running
        .hub
        .calls
        .place(&running.hub, running.key(DIRECT))
        .is_ok());
    assert_eq!(
        running.ask(|reply| Ask::Ring {
            attempt: None,
            direct_id: DIRECT.into(),
            reply
        }),
        Ok(())
    );
    until("declined", || {
        direct_call(&running).is_some_and(|call| {
            matches!(call.state, protocol::CallState::Failed { reason: protocol::CallFailure::NoAnswer, ref detail } if detail.contains("declined"))
        })
    });
    assert!(!running.hub.calls.describe().1);
    let _ = running.hub.calls.end(&running.hub);
}

#[test]
fn cancelling_an_outgoing_direct_ring_sends_call_cancel() {
    let fake = fake(&[], |_, mut conn| {
        conn.send(ready(1, &[ME], json!([])));
        let ring = conn.next(Duration::from_secs(5)).expect("call.ring");
        assert_eq!(ring["type"], "call.ring");
        conn.send(ringing("call.ringing", ME));
        conn.send(json!({"type": "ok", "ref": ring["ref"]}));
        let cancel = conn.next(Duration::from_secs(5)).expect("call.cancel");
        assert_eq!(cancel["type"], "call.cancel");
        assert_eq!(cancel["direct_id"], DIRECT);
        assert!(cancel.get("room_id").is_none());
        conn.send(json!({"type": "ok", "ref": cancel["ref"]}));
        conn.idle(Duration::from_millis(400));
    });
    let running = run(&fake.base, QUICK);
    until("connected", || running.link().0 == Link::Connected);
    assert!(running
        .hub
        .calls
        .place(&running.hub, running.key(DIRECT))
        .is_ok());
    assert_eq!(
        running.ask(|reply| Ask::Ring {
            attempt: None,
            direct_id: DIRECT.into(),
            reply
        }),
        Ok(())
    );
    running.live.ask(Ask::Hangup {
        room_id: DIRECT.into(),
    });
    std::thread::sleep(Duration::from_millis(300));
    let _ = running.hub.calls.end(&running.hub);
}

#[test]
fn a_direct_call_rings_before_it_joins_and_stays_ringing_with_an_empty_roster() {
    with_mediad();
    let (said, heard) = channel();
    let fake = fake_with("up", &[], move |_, mut conn| {
        conn.send(ready(1, &[ME, BEA], json!([])));
        let ring = conn.next(Duration::from_secs(5)).expect("call.ring");
        assert_eq!(
            (ring["type"].as_str(), ring["direct_id"].as_str()),
            (Some("call.ring"), Some(DIRECT))
        );
        conn.send(ringing("call.ringing", ME));
        conn.send(json!({"type": "ok", "ref": ring["ref"]}));
        let early = conn.next(Duration::from_millis(300));
        assert!(
            early.is_none(),
            "no join before the other person accepts: {early:?}"
        );
        conn.send(ringing("call.accepted", ME));
        let join = conn.next(Duration::from_secs(30)).expect("call.join");
        assert_eq!(join["type"], "call.join");
        assert_eq!(join["direct_id"], DIRECT);
        assert!(join.get("room_id").is_none());
        let sdp = join["sdp"].as_str().expect("an offer");
        conn.send(json!({"type": "call.answer", "ref": join["ref"], "call_id": "c-direct", "sdp": answer_for(sdp)}));
        let _ = said.send("offered");
        // A delayed media departure from an older attempt must not clear this call's engine.
        conn.send(json!({"type":"call.left", "room_id":"d:77777777-7777-7777-7777-777777777777", "direct_id":DIRECT, "user_id":ME, "reason":"left"}));
        conn.send(json!({
            "type": "call.joined",
            "room_id": format!("d:{RING_ID}"),
            "direct_id": DIRECT,
            "user_id": BEA,
        }));
        let state = conn.next(Duration::from_secs(5)).expect("call.state");
        assert_eq!(state["type"], "call.state");
        assert_eq!(state["muted"], true);
        assert!(state.get("room_id").is_none());
        conn.send(json!({"type": "ok", "ref": state["ref"]}));
        let _ = said.send("muted");
        conn.idle(Duration::from_secs(2));
    });
    let running = run(&fake.base, QUICK);
    until("connected", || running.link().0 == Link::Connected);
    until("audio is up", || !running.live.seats_only());
    assert!(running
        .hub
        .calls
        .place(&running.hub, running.key(DIRECT))
        .is_ok());
    assert_eq!(
        running.ask(|reply| Ask::Ring {
            attempt: None,
            direct_id: DIRECT.into(),
            reply
        }),
        Ok(())
    );
    assert_eq!(
        heard
            .recv_timeout(Duration::from_secs(30))
            .expect("the offer went out"),
        "offered"
    );
    until("ringing out, mediad up, nobody counted as joined", || {
        let (call, media) = running.hub.calls.describe();
        media
            && call.is_some_and(|call| {
                call.conversation == running.key(DIRECT)
                    && call.state == protocol::CallState::RingingOut
                    && call.joined == 0
            })
    });
    running.live.ask(Ask::State {
        muted: true,
        deafened: false,
    });
    assert_eq!(
        heard.recv_timeout(Duration::from_secs(5)).expect("mute"),
        "muted"
    );
    until("Bea is on the roster", || {
        direct_call(&running).is_some_and(|call| call.participants.iter().any(|who| who.id == BEA))
    });
    let call = direct_call(&running).expect("the call");
    assert_eq!(call.state, protocol::CallState::RingingOut);
    assert_eq!(call.joined, 0);
    assert!(running.hub.occupants(&running.key(DIRECT)).is_none());
}

#[test]
fn an_incoming_direct_ring_has_no_mediad_until_it_is_accepted() {
    with_mediad();
    let fake = fake_with("up", &[], |_, mut conn| {
        conn.send(ready(1, &[ME, BEA], json!([])));
        conn.send(ringing("call.ringing", BEA));
        let accept = conn.next(Duration::from_secs(5)).expect("call.accept");
        assert_eq!(accept["type"], "call.accept");
        assert_eq!(accept["direct_id"], DIRECT);
        conn.send(json!({"type": "ok", "ref": accept["ref"]}));
        conn.send(ringing("call.accepted", BEA));
        let join = conn.next(Duration::from_secs(30)).expect("call.join");
        assert_eq!(join["type"], "call.join");
        assert_eq!(join["direct_id"], DIRECT);
        assert!(join.get("room_id").is_none());
        let sdp = join["sdp"].as_str().expect("an offer");
        conn.send(json!({"type": "call.answer", "ref": join["ref"], "call_id": "c-in", "sdp": answer_for(sdp)}));
        conn.idle(Duration::from_secs(2));
    });
    let running = run(&fake.base, QUICK);
    until("connected", || running.link().0 == Link::Connected);
    until("audio is up", || !running.live.seats_only());
    until("ringing in", || {
        direct_call(&running)
            .is_some_and(|call| matches!(call.state, protocol::CallState::RingingIn { .. }))
    });
    assert!(!running.hub.calls.describe().1);
    assert_eq!(
        running.ask(|reply| Ask::Accept {
            direct_id: DIRECT.into(),
            reply
        }),
        Ok(())
    );
    until("mediad is up and the ring is over", || {
        let (call, media) = running.hub.calls.describe();
        media
            && call.is_some_and(|call| {
                call.conversation == running.key(DIRECT)
                    && !matches!(call.state, protocol::CallState::RingingIn { .. })
            })
    });
}

#[test]
fn a_direct_ring_during_a_room_call_waits_beside_it() {
    with_mediad();
    let fake = fake_with("up", &[], |_, mut conn| {
        conn.send(ready(
            1,
            &[ME, BEA],
            json!([{"room_id": ROOM, "participants": [{"user_id": BEA}]}]),
        ));
        answer_join(&mut conn, "c-room");
        conn.send(ringing("call.ringing", BEA));
        let extra = conn.next(Duration::from_millis(800));
        assert!(extra.is_none(), "the room call is not replaced: {extra:?}");
        conn.idle(Duration::from_secs(2));
    });
    let running = run(&fake.base, QUICK);
    until("connected", || running.link().0 == Link::Connected);
    until("audio is up", || !running.live.seats_only());
    assert_eq!(running.join_with_audio(ROOM), Ok(()));
    until("the direct ring is waiting", || {
        running.hub.calls.aside().is_some_and(|ring| {
            ring.conversation == running.key(DIRECT)
                && matches!(ring.state, protocol::CallState::RingingIn { .. })
        })
    });
    let (call, media) = running.hub.calls.describe();
    assert!(media);
    let call = call.expect("the room call");
    assert_eq!(call.conversation, running.key(ROOM));
    assert!(!matches!(call.state, protocol::CallState::RingingIn { .. }));
}


#[test]
fn a_cancelled_direct_never_rejoins_when_acceptance_arrives_late() {
    with_mediad();
    let (seen, heard) = channel();
    let fake = fake_with("up", &[], move |_, mut conn| {
        conn.send(ready(1, &[ME, BEA], json!([])));
        let ring = conn.next(Duration::from_secs(5)).unwrap();
        conn.send(ringing("call.ringing", ME));
        conn.send(json!({"type":"ok","ref":ring["ref"]}));
        let cancel = conn.next(Duration::from_secs(5)).unwrap();
        assert_eq!(cancel["type"], "call.cancel");
        conn.send(json!({"type":"error","ref":cancel["ref"],"code":"not_found"}));
        conn.send(ringing("call.accepted", ME));
        seen.send(conn.next(Duration::from_secs(3))).unwrap();
        conn.idle(Duration::from_millis(300));
    });
    let running = run(&fake.base, QUICK);
    until("connected", || running.link().0 == Link::Connected && !running.live.seats_only());
    running.hub.calls.place(&running.hub, running.key(DIRECT)).unwrap();
    assert_eq!(running.ask(|reply| Ask::Ring { attempt: None, direct_id: DIRECT.into(), reply }), Ok(()));
    running.hub.calls.end(&running.hub);
    running.live.ask(Ask::Hangup { room_id: DIRECT.into() });
    let frame = heard.recv_timeout(Duration::from_secs(8)).unwrap().expect("scoped cleanup");
    assert_eq!(frame["type"], "call.leave", "late acceptance must clean up, never join");
    assert_eq!(frame["direct_id"], DIRECT);
    assert_eq!(frame["ring_id"], RING_ID);
    assert!(running.hub.calls.describe().0.is_none());
    assert!(!running.hub.calls.describe().1);
}

#[test]
fn a_passive_caller_device_does_not_join_or_end_another_devices_direct() {
    with_mediad();
    let (seen, heard) = channel();
    let fake = fake_with("up", &[], move |_, mut conn| {
        conn.send(ready(1, &[ME, BEA], json!([])));
        conn.send(ringing("call.ringing", ME));
        conn.send(ringing("call.accepted", ME));
        seen.send(conn.next(Duration::from_secs(2))).unwrap();
        conn.idle(Duration::from_millis(300));
    });
    let running = run(&fake.base, QUICK);
    assert!(heard.recv_timeout(Duration::from_secs(8)).unwrap().is_none(), "a passive device neither joins nor leaves the active device's call");
    assert!(running.hub.calls.describe().0.is_none());
    assert!(!running.hub.calls.describe().1);
}

#[test]
fn an_accepted_direct_ready_recovers_a_missed_acceptance_event() {
    with_mediad();
    let (seen, heard) = channel();
    let fake = fake_with("up", &[], move |attempt, mut conn| {
        if attempt == 0 {
            conn.send(ready(1, &[ME, BEA], json!([])));
            let ring = conn.next(Duration::from_secs(5)).unwrap();
            conn.send(ringing("call.ringing", ME));
            conn.send(json!({"type":"ok","ref":ring["ref"]}));
            conn.close(1012);
        } else {
            let mut accepted = ready(1, &[ME, BEA], json!([]));
            let mut ring = ringing("call.ringing", ME);
            ring["accepted"] = json!(true);
            accepted["ring"] = ring;
            conn.send(accepted);
            let joined = conn.next(Duration::from_secs(3));
            seen.send(joined.clone()).unwrap();
            if let Some(joined) = joined.filter(|frame| frame["type"] == "call.join") {
                conn.send(json!({"type":"call.answer","ref":joined["ref"],"call_id":"recovered-direct","sdp":answer_for(joined["sdp"].as_str().unwrap())}));
            }
            conn.idle(Duration::from_secs(1));
        }
    });
    let running = run(&fake.base, QUICK);
    until("connected", || running.link().0 == Link::Connected && !running.live.seats_only());
    running.hub.calls.place(&running.hub, running.key(DIRECT)).unwrap();
    assert_eq!(running.ask(|reply| Ask::Ring { attempt: None, direct_id: DIRECT.into(), reply }), Ok(()));
    let joined = heard.recv_timeout(Duration::from_secs(10)).unwrap().expect("accepted-ready must send the missed join");
    assert_eq!(joined["type"], "call.join");
    assert_eq!(joined["direct_id"], DIRECT);
    running.hub.calls.end(&running.hub);
    running.live.ask(Ask::Hangup { room_id: DIRECT.into() });
}


#[test]
fn a_previous_direct_cancel_does_not_end_a_rapid_redial() {
    let fake = fake(&[], |_, mut conn| {
        conn.send(ready(1, &[ME, BEA], json!([])));
        let first = conn.next(Duration::from_secs(5)).unwrap();
        conn.send(ringing("call.ringing", ME));
        conn.send(json!({"type":"ok","ref":first["ref"]}));
        let cancel = conn.next(Duration::from_secs(5)).unwrap();
        assert_eq!(cancel["type"], "call.cancel");
        let second = conn.next(Duration::from_secs(5)).unwrap();
        assert_eq!(second["type"], "call.ring");
        conn.send(ringing("call.cancelled", ME));
        conn.send(json!({"type":"ok","ref":cancel["ref"]}));
        let mut new_ring = ringing("call.ringing", ME);
        new_ring["ring_id"] = json!("77777777-7777-7777-7777-777777777777");
        conn.send(new_ring);
        conn.send(json!({"type":"ok","ref":second["ref"]}));
        conn.idle(Duration::from_secs(1));
    });
    let running = run(&fake.base, QUICK);
    until("connected", || running.link().0 == Link::Connected);
    running.hub.calls.place(&running.hub, running.key(DIRECT)).unwrap();
    assert_eq!(running.ask(|reply| Ask::Ring { attempt: None, direct_id: DIRECT.into(), reply }), Ok(()));
    running.hub.calls.end(&running.hub);
    running.live.ask(Ask::Hangup { room_id: DIRECT.into() });
    running.hub.calls.place(&running.hub, running.key(DIRECT)).unwrap();
    assert_eq!(running.ask(|reply| Ask::Ring { attempt: None, direct_id: DIRECT.into(), reply }), Ok(()));
    assert!(running.hub.calls.describe().0.is_some_and(|call| call.state == protocol::CallState::RingingOut), "the previous ring's cancellation must not end the new attempt");
    running.hub.calls.end(&running.hub);
    running.live.ask(Ask::Hangup { room_id: DIRECT.into() });
}


#[test]
fn a_passive_callee_stops_ringing_when_another_device_accepts() {
    let (accept, accepted) = channel();
    let accepted = Arc::new(std::sync::Mutex::new(accepted));
    let (done, finished) = channel();
    let fake = fake(&[], move |_, mut conn| {
        conn.send(ready(1, &[ME, BEA], json!([])));
        conn.send(ringing("call.ringing", BEA));
        accepted.lock().unwrap().recv_timeout(Duration::from_secs(5)).unwrap();
        conn.send(ringing("call.accepted", BEA));
        done.send(conn.next(Duration::from_millis(400))).unwrap();
        conn.idle(Duration::from_millis(200));
    });
    let running = run(&fake.base, QUICK);
    until("incoming ring", || direct_call(&running).is_some());
    accept.send(()).unwrap();
    assert!(finished.recv_timeout(Duration::from_secs(5)).unwrap().is_none(), "the device that did not answer never joins or leaves");
    assert!(direct_call(&running).is_none(), "another device's acceptance stops this ring");
    assert!(!running.hub.calls.describe().1);
}

#[test]
fn a_refused_direct_attempt_does_not_poison_the_next_ring() {
    let (first_seen, first_received) = channel();
    let (observed, saw) = channel();
    let fake = fake(&[], move |_, mut conn| {
        conn.send(ready(1, &[ME, BEA], json!([])));
        let first = conn.next(Duration::from_secs(5)).unwrap();
        first_seen.send(()).unwrap();
        let cancel = conn.next(Duration::from_secs(5)).unwrap();
        assert_eq!(cancel["type"], "call.cancel");
        conn.send(json!({"type":"error","ref":first["ref"],"code":"busy"}));
        conn.send(json!({"type":"ok","ref":cancel["ref"]}));
        let second = conn.next(Duration::from_secs(5)).unwrap();
        conn.send(ringing("call.ringing", ME));
        conn.send(json!({"type":"ok","ref":second["ref"]}));
        conn.send(ringing("call.accepted", ME));
        observed.send(conn.next(Duration::from_secs(2))).unwrap();
        conn.idle(Duration::from_millis(200));
    });
    let running = run(&fake.base, QUICK);
    until("connected", || running.link().0 == Link::Connected);
    running.hub.calls.place(&running.hub, running.key(DIRECT)).unwrap();
    let (reply, result) = channel();
    running.live.ask(Ask::Ring { attempt: None, direct_id: DIRECT.into(), reply });
    first_received.recv_timeout(Duration::from_secs(5)).unwrap();
    running.hub.calls.end(&running.hub);
    running.live.ask(Ask::Hangup { room_id: DIRECT.into() });
    assert!(result.recv_timeout(Duration::from_secs(5)).unwrap().is_err());
    running.hub.calls.place(&running.hub, running.key(DIRECT)).unwrap();
    assert_eq!(running.ask(|reply| Ask::Ring { attempt: None, direct_id: DIRECT.into(), reply }), Ok(()));
    assert_eq!(saw.recv_timeout(Duration::from_secs(5)).unwrap().expect("new call joins")["type"], "call.join");
    running.hub.calls.end(&running.hub);
    running.live.ask(Ask::Hangup { room_id: DIRECT.into() });
}

mod direct_probe;

#[test]
fn opening_a_conversation_reads_its_newest_page_from_the_server() {
    // A conversation opened on the shell is `Backfill`: before, the Tiny adapter took it and did
    // nothing, so a conversation showed only what the socket or scrolling up had brought.
    let fake = fake(&[], |_, _| {});
    let hub = Arc::new(Hub::new(Store::open(std::path::Path::new(":memory:")).expect("a store in memory")));
    let (adapter, ctx, inbox) = local(AccountKey { network: Network::Tiny, account: ME.to_owned() }, hub);
    let saved = Saved {
        base_url: fake.base.clone(),
        token: "t".to_owned(),
        user_id: ME.to_owned(),
        email: None,
        display_name: "Ada".to_owned(),
        role: "owner".to_owned(),
        plain_http_ok: false,
        e2ee: None,
    };
    let live = Arc::new(Live::new().expect("a wake pair"));
    let (serving, serving_live) = (ctx.clone(), live.clone());
    let thread = std::thread::spawn(move || super::super::serve_inbox(&serving, &saved, &serving_live, inbox));
    let conversation = "c0ffee00-0000-4000-8000-000000000001";
    ctx.commands.send(Command::Backfill(conversation.to_owned())).expect("the inbox");
    let wanted = format!("GET /v1/conversations/{conversation}/messages?limit=");
    let deadline = Instant::now() + Duration::from_secs(10);
    let asked = loop {
        match fake.seen.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(Seen::Rest(line)) if line.starts_with(&wanted) => break true,
            Ok(_) => {}
            Err(_) => break false,
        }
    };
    drop(adapter);
    let _ = ctx.commands.send(Command::Stop);
    let _ = thread.join();
    assert!(asked, "the newest page was asked of the server");
}

#[test]
fn the_command_inbox_accepts_an_incoming_direct_before_starting_media() {
    with_mediad();
    let (saw_accept, accepted) = channel();
    let fake = fake_with("up", &[], move |_, mut conn| {
        conn.send(ready(1, &[ME, BEA], json!([])));
        conn.send(ringing("call.ringing", BEA));
        let frame = conn.next(Duration::from_secs(3));
        if let Some(frame) = &frame {
            conn.send(json!({"type": "ok", "ref": frame["ref"]}));
        }
        let _ = saw_accept.send(frame);
        conn.idle(Duration::from_millis(500));
    });
    let hub = Arc::new(Hub::new(Store::open(std::path::Path::new(":memory:")).unwrap()));
    let account = AccountKey { network: Network::Tiny, account: ME.to_owned() };
    let (adapter, ctx, inbox) = local(account.clone(), hub.clone());
    let saved = Saved {
        base_url: fake.base.clone(), token: "t".into(), user_id: ME.into(),
        email: None, display_name: "Ada".into(), role: "owner".into(),
        plain_http_ok: false, e2ee: None,
    };
    let live = Arc::new(Live::new().unwrap());
    let (socket_ctx, socket_saved, socket_live) = (ctx.clone(), saved.clone(), live.clone());
    let socket = std::thread::spawn(move || keep_live(&socket_ctx, &socket_saved, &socket_live, &QUICK));
    let running = Running { hub, account, live: live.clone(), adapter: Some(adapter), thread: Some(socket) };
    let (command_ctx, command_live) = (ctx.clone(), live.clone());
    let commands = std::thread::spawn(move || super::super::serve_inbox(&command_ctx, &saved, &command_live, inbox));
    until("incoming ring reached the shared call slot", || {
        direct_call(&running).is_some_and(|call| matches!(call.state, protocol::CallState::RingingIn { .. }))
    });
    ctx.commands.send(Command::CallJoin(DIRECT.into())).unwrap();
    let observed = accepted.recv_timeout(Duration::from_secs(5));
    let media_started = running.hub.calls.describe().1;
    let _ = ctx.commands.send(Command::Stop);
    drop(running);
    commands.join().unwrap();
    let frame = observed.expect("fake server completed its observation").expect("inbox sent call.accept");
    assert_eq!(frame["type"], "call.accept");
    assert_eq!(frame["direct_id"], DIRECT);
    assert!(!media_started, "media waits for the server's acceptance event");
}

#[test]
fn the_account_is_described_by_the_person_id_and_a_pending_send_can_name_them() {
    let hub = Arc::new(Hub::new(Store::open(std::path::Path::new(":memory:")).expect("store")));
    let account = AccountKey { network: Network::Tiny, account: ME.to_owned() };
    let (_adapter, ctx, _inbox) = local(account.clone(), hub.clone());
    let mut saved = saved_for("http://127.0.0.1:9");
    saved.email = Some("ada@example.com".to_owned());
    describe_self(&ctx, &saved);
    let row = hub.store().accounts().unwrap().into_iter().find(|row| row.key == account).expect("account row");
    assert_eq!(row.me, ME, "our id on the account is the person id, never the email");
    let person = hub.store().person(&Key::new(&account, ME)).unwrap().expect("self person");
    assert_eq!(person.name, "Ada", "the session's display name stands in until the people list names us");

    // A name the server gave is not replaced by the session's.
    hub.store().upsert_people(&account, &[PersonRow { id: ME.to_owned(), name: "Ada Vale".to_owned(), ..PersonRow::default() }]).unwrap();
    describe_self(&ctx, &saved);
    assert_eq!(hub.store().person(&Key::new(&account, ME)).unwrap().unwrap().name, "Ada Vale");
}

#[test]
fn parse_offer_video_mids_and_build_watch_frame_match_tinyserver_contract() {
    let sdp = "v=0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=mid:0\r\na=sendonly\r\nm=video 9 UDP/TLS/RTP/SAVPF 96\r\na=mid:cam\r\na=inactive\r\nm=video 9 UDP/TLS/RTP/SAVPF 96\r\na=mid:shr\r\na=inactive\r\nm=video 9 UDP/TLS/RTP/SAVPF 96\r\na=mid:v0\r\na=recvonly\r\nm=video 9 UDP/TLS/RTP/SAVPF 96\r\na=mid:v1\r\na=recvonly\r\nm=video 9 UDP/TLS/RTP/SAVPF 96\r\na=mid:v2\r\na=recvonly\r\n";
    let mids = parse_offer_video_mids(sdp);
    assert_eq!(mids, vec!["v0", "v1", "v2"]);

    let sources = vec![
        protocol::WatchSource { user_id: "bea".into(), kind: PictureKind::Camera, size: protocol::WatchSize::Small },
        protocol::WatchSource { user_id: "ada".into(), kind: PictureKind::Share, size: protocol::WatchSize::Large },
        protocol::WatchSource { user_id: "cy".into(), kind: PictureKind::Camera, size: protocol::WatchSize::Small },
    ];
    let frame = build_watch_frame("42", &mids, &sources);
    assert_eq!(frame["type"], "call.watch");
    assert_eq!(frame["ref"], "42");
    let entries = frame["video"].as_array().unwrap();
    assert_eq!(entries.len(), 3);
    // Large always claims slot 0 with max="high", small sources take slots 1.. with max="low".
    assert_eq!(entries[0], json!({"mid": "v0", "user_id": "ada", "kind": "share", "max": "high"}));
    assert_eq!(entries[1], json!({"mid": "v1", "user_id": "bea", "kind": "camera", "max": "low"}));
    assert_eq!(entries[2], json!({"mid": "v2", "user_id": "cy", "kind": "camera", "max": "low"}));

    // Empty watch list sends `"video": []`.
    let empty = build_watch_frame("43", &mids, &[]);
    assert_eq!(empty["video"], json!([]));
}

#[test]
fn a_late_watch_ack_does_not_replace_a_newer_list() {
    assert!(watch_ack_keeps(1, 0));
    assert!(watch_ack_keeps(2, 1));
    assert!(!watch_ack_keeps(1, 2));
    assert!(!watch_ack_keeps(4, 4));
}

#[test]
fn a_single_video_slot_keeps_the_watch_locally() {
    assert!(!watch_wire(true, 1, true));
    assert!(watch_local(true, 1));
    assert!(watch_wire(true, 5, true));
    assert!(!watch_local(true, 5));
    assert!(!watch_wire(true, 5, false), "multi-video without mids is not ready");
    assert!(!watch_local(false, 1), "a watch before the call is up is not kept locally");
}

const GROUP: &str = "77777777-7777-7777-7777-777777777777";
const CALL: &str = "88888888-8888-8888-8888-888888888888";

fn group_started(participants: Value, rings: Value) -> Value {
    json!({
        "type": "call.group.started",
        "group_id": GROUP,
        "call_id": CALL,
        "started_by": BEA,
        "started_at": "2024-01-02T03:04:05Z",
        "participants": participants,
        "rings": rings,
    })
}

fn group_call(running: &Running) -> Option<protocol::Call> {
    running.hub.calls.describe().0.filter(|call| call.conversation == running.key(GROUP))
}

#[test]
fn only_a_share_conflict_is_described_as_someone_else_sharing() {
    assert_eq!(video_refusal("share_taken"), "Someone else is already sharing.");
    for code in ["bad_sdp", "slow_down", "media_unavailable", "not_found", "forbidden"] {
        assert_ne!(video_refusal(code), video_refusal("share_taken"));
    }
}

#[test]
fn the_group_roster_never_replaces_the_media_id_used_for_slots() {
    let hub = Arc::new(Hub::new(Store::open(std::path::Path::new(":memory:")).unwrap()));
    let (_adapter, ctx, _inbox) = local(AccountKey { network: Network::Tiny, account: ME.into() }, hub);
    let joined = json!({"type": "call.group.joined", "group_id": GROUP, "call_id": CALL, "user_id": ME});
    for answer_first in [false, true] {
        let mut seat = new_seat(&saved_for("http://127.0.0.1"));
        ensure_group(&mut seat, GROUP, CALL, ME);
        seat.wanted = Some(GROUP.to_owned());
        if answer_first {
            seat.call_id = Some("media-session".to_owned());
        }
        hear_group_person(&ctx, &mut seat, &joined, true);
        assert_eq!(seat.call_id.as_deref(), answer_first.then_some("media-session"));
        assert_eq!(seat.groups[GROUP].call_id, CALL);
        assert!(seat.groups[GROUP].seated);
    }
}

/// A group call is `call.group.start`, then `call.join` of the group, and leaving sends
/// `call.leave` for that call only. The other person stays.
#[test]
fn a_group_call_starts_joins_and_leaves_without_ending() {
    let fake = fake(&[], |_, mut conn| {
        conn.send(ready(1, &[ME, BEA], json!([])));
        let start = conn.next(Duration::from_secs(5)).expect("call.group.start");
        assert_eq!(start["type"], "call.group.start");
        assert_eq!(start["group_id"], GROUP);
        assert!(start.get("from_direct").is_none(), "a group start is not a moved direct: {start}");
        conn.send(json!({"type": "ok", "ref": start["ref"]}));
        conn.send(group_started(json!([]), json!([{"user_id": BEA, "state": "ringing"}])));
        let join = conn.next(Duration::from_secs(5)).expect("call.join");
        assert_eq!(join["type"], "call.join");
        assert_eq!(join["group_id"], GROUP);
        assert!(join.get("room_id").is_none(), "a group join names the group, not a room: {join}");
        assert!(join.get("sdp").is_none(), "a server without audio takes a seat: {join}");
        conn.send(json!({"type": "ok", "ref": join["ref"], "call_id": CALL}));
        conn.send(json!({"type": "call.group.joined", "group_id": GROUP, "call_id": CALL, "user_id": BEA}));
        let leave = conn.next(Duration::from_secs(5)).expect("call.leave");
        assert_eq!(leave["type"], "call.leave");
        assert_eq!(leave["group_id"], GROUP);
        assert_eq!(leave["call_id"], CALL);
        conn.send(json!({"type": "ok", "ref": leave["ref"]}));
        conn.idle(Duration::from_millis(300));
    });
    let running = run(&fake.base, QUICK);
    until("connected", || running.link().0 == Link::Connected);
    assert_eq!(
        running.ask(|reply| Ask::GroupStart { group_id: GROUP.into(), from_direct: None, reply }),
        Ok(())
    );
    until("both seated", || {
        let names = running.in_room(GROUP);
        names.iter().any(|name| name == "Ada") && names.iter().any(|name| name == "Bea")
    });
    running.live.ask(Ask::GroupLeave { group_id: GROUP.into() });
    until("only Bea remains", || {
        let names = running.in_room(GROUP);
        names == ["Bea"]
    });
}

/// `call.group.ended` clears the people and a ring. It does not leave a phantom room.
#[test]
fn a_group_call_ending_clears_the_people_and_the_ring() {
    let go = Arc::new(AtomicBool::new(false));
    let flag = go.clone();
    let fake = fake(&[], move |_, mut conn| {
        conn.send(ready(1, &[ME, BEA], json!([])));
        conn.send(group_started(
            json!([{"user_id": BEA}]),
            json!([{"user_id": ME, "state": "ringing"}]),
        ));
        let deadline = Instant::now() + Duration::from_secs(5);
        while !flag.load(Ordering::SeqCst) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        conn.send(json!({"type": "call.group.ended", "group_id": GROUP, "call_id": CALL, "outcome": "ended"}));
        let extra = conn.next(Duration::from_millis(400));
        assert!(extra.is_none(), "an ended call is not joined: {extra:?}");
        conn.idle(Duration::from_millis(200));
    });
    let running = run(&fake.base, QUICK);
    until("connected", || running.link().0 == Link::Connected);
    until("Bea is listed and we are ringing", || {
        running.in_room(GROUP) == ["Bea"]
            && group_call(&running).is_some_and(|call| matches!(call.state, protocol::CallState::RingingIn { .. }))
    });
    go.store(true, Ordering::SeqCst);
    until("the call is gone", || running.in_room(GROUP).is_empty() && group_call(&running).is_none());
    assert!(running.in_room(&format!("g:{CALL}")).is_empty());
}

/// A `group_calls` value that is not a list does not fail `ready`, and a voice room still lists.
#[test]
fn a_bad_group_calls_list_still_connects_and_a_room_still_lists() {
    let fake = fake(&[], |_, mut conn| {
        let mut frame = ready(1, &[ME, BEA], json!([{"room_id": ROOM, "participants": [{"user_id": BEA}]}]));
        frame["group_calls"] = json!("nope");
        conn.send(frame);
        conn.idle(Duration::from_millis(400));
    });
    let running = run(&fake.base, QUICK);
    until("connected", || running.link().0 == Link::Connected);
    until("the room lists Bea", || running.in_room(ROOM) == ["Bea"]);
}

/// A media `call.joined` for `g:{call}` is not a voice room.
#[test]
fn a_group_media_room_is_not_a_voice_channel() {
    let media = format!("g:{CALL}");
    let fake = fake(&[], {
        let media = media.clone();
        move |_, mut conn| {
            conn.send(ready(1, &[ME, BEA], json!([])));
            conn.send(json!({"type": "call.joined", "room_id": media, "user_id": BEA}));
            conn.send(json!({"type": "call.joined", "room_id": ROOM, "user_id": BEA}));
            conn.idle(Duration::from_millis(300));
        }
    });
    let running = run(&fake.base, QUICK);
    until("the real room lists Bea", || running.link().0 == Link::Connected && running.in_room(ROOM) == ["Bea"]);
    assert!(running.in_room(&format!("g:{CALL}")).is_empty());
}

/// A group ring while a call is already showing waits beside it, and another device answering
/// clears that ring without joining.
#[test]
fn a_group_ring_beside_a_call_clears_when_another_device_answers() {
    let step = Arc::new(AtomicU8::new(0));
    let seen = step.clone();
    let fake = fake(&[], move |_, mut conn| {
        conn.send(ready(1, &[ME, BEA], json!([])));
        let wait = |at: u8| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while seen.load(Ordering::SeqCst) < at && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        wait(1);
        conn.send(json!({
            "type": "call.group.ring",
            "group_id": GROUP,
            "call_id": CALL,
            "user_id": ME,
            "state": "ringing",
            "by": BEA,
        }));
        wait(2);
        conn.send(json!({
            "type": "call.group.ring",
            "group_id": GROUP,
            "call_id": CALL,
            "user_id": ME,
            "state": "answered",
            "by": BEA,
        }));
        let extra = conn.next(Duration::from_millis(400));
        assert!(extra.is_none(), "answering elsewhere does not join: {extra:?}");
        conn.idle(Duration::from_millis(200));
    });
    let running = run(&fake.base, QUICK);
    until("connected", || running.link().0 == Link::Connected);
    running.hub.calls.place(&running.hub, running.key(ROOM)).expect("a shown ring");
    step.store(1, Ordering::SeqCst);
    until("the group ring waits", || {
        running.hub.calls.aside().is_some_and(|ring| {
            ring.conversation == running.key(GROUP) && matches!(ring.state, protocol::CallState::RingingIn { .. })
        })
    });
    let shown = running.hub.calls.describe().0.expect("the room ring stays");
    assert_eq!(shown.conversation, running.key(ROOM));
    assert!(matches!(shown.state, protocol::CallState::RingingOut));
    step.store(2, Ordering::SeqCst);
    until("the aside is gone", || running.hub.calls.aside().is_none());
    let shown = running.hub.calls.describe().0.expect("the room ring stays");
    assert_eq!(shown.conversation, running.key(ROOM));
    assert!(running.in_room(GROUP).is_empty());
}

/// A listed ring rings us. Leaving while only ringing declines, and does not end the call.
#[test]
fn a_listed_group_ring_is_declined_without_ending_the_call() {
    let fake = fake(&[], |_, mut conn| {
        let mut frame = ready(1, &[ME, BEA], json!([]));
        frame["group_calls"] = json!([{
            "group_id": GROUP,
            "call_id": CALL,
            "started_by": BEA,
            "participants": [{"user_id": BEA}],
            "rings": [{"user_id": ME, "state": "ringing"}],
        }]);
        conn.send(frame);
        let decline = conn.next(Duration::from_secs(5)).expect("call.group.decline");
        assert_eq!(decline["type"], "call.group.decline");
        assert_eq!(decline["group_id"], GROUP);
        assert_eq!(decline["call_id"], CALL);
        conn.send(json!({"type": "ok", "ref": decline["ref"]}));
        let extra = conn.next(Duration::from_millis(400));
        assert!(extra.is_none(), "a decline does not leave or join: {extra:?}");
        conn.idle(Duration::from_millis(200));
    });
    let running = run(&fake.base, QUICK);
    until("ringing", || {
        running.link().0 == Link::Connected
            && group_call(&running).is_some_and(|call| matches!(call.state, protocol::CallState::RingingIn { .. }))
            && running.in_room(GROUP) == ["Bea"]
    });
    running.live.ask(Ask::GroupLeave { group_id: GROUP.into() });
    until("the ring stopped", || group_call(&running).is_none());
    assert_eq!(running.in_room(GROUP), ["Bea"]);
}

/// A server whose audio is down refuses to start a group call, and sends nothing.
#[test]
fn a_group_start_is_refused_when_audio_is_down() {
    let fake = fake_with("down", &[], |_, mut conn| {
        conn.send(ready(1, &[ME], json!([])));
        let extra = conn.next(Duration::from_millis(500));
        assert!(extra.is_none(), "audio down never starts: {extra:?}");
        conn.idle(Duration::from_millis(200));
    });
    let running = run(&fake.base, QUICK);
    until("connected", || running.link().0 == Link::Connected);
    assert_eq!(
        running.ask(|reply| Ask::GroupStart { group_id: GROUP.into(), from_direct: None, reply }),
        Err(AUDIO_DOWN.to_owned())
    );
}

/// The direct this device is in becomes the group call. A refused join puts the call back.
#[test]
fn a_direct_call_follows_a_group_it_moved_into_and_returns_when_the_join_is_refused() {
    let phase = Arc::new(AtomicU8::new(0));
    let seen = phase.clone();
    let fake = fake(&[], move |_, mut conn| {
        conn.send(ready(1, &[ME, BEA], json!([])));
        let ring = conn.next(Duration::from_secs(5)).expect("call.ring");
        conn.send(ringing("call.ringing", ME));
        conn.send(json!({"type": "ok", "ref": ring["ref"]}));
        conn.send(ringing("call.accepted", ME));
        let join = conn.next(Duration::from_secs(5)).expect("direct join");
        assert_eq!((join["type"].as_str(), join["direct_id"].as_str()), (Some("call.join"), Some(DIRECT)));
        conn.send(json!({"type": "ok", "ref": join["ref"], "call_id": "c-direct"}));
        let mut started = group_started(
            json!([]),
            json!([{"user_id": "33333333-3333-3333-3333-333333333333", "state": "ringing"}]),
        );
        started["moved_from"] = json!({"direct_id": DIRECT, "ring_id": RING_ID});
        conn.send(started);
        let moved = conn.next(Duration::from_secs(5)).expect("group join");
        assert_eq!((moved["type"].as_str(), moved["group_id"].as_str()), (Some("call.join"), Some(GROUP)));
        assert!(moved.get("direct_id").is_none(), "the move joins the group: {moved}");
        seen.store(1, Ordering::SeqCst);
        let deadline = Instant::now() + Duration::from_secs(5);
        while seen.load(Ordering::SeqCst) < 2 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        conn.send(json!({"type": "error", "ref": moved["ref"], "code": "room_full"}));
        let back = conn.next(Duration::from_secs(5)).expect("back on the direct");
        assert_eq!((back["type"].as_str(), back["direct_id"].as_str()), (Some("call.join"), Some(DIRECT)));
        conn.send(json!({"type": "ok", "ref": back["ref"], "call_id": "c-direct"}));
        conn.idle(Duration::from_millis(200));
    });
    let running = run(&fake.base, QUICK);
    until("connected", || running.link().0 == Link::Connected);
    running.hub.calls.place(&running.hub, running.key(DIRECT)).unwrap();
    assert_eq!(running.ask(|reply| Ask::Ring { attempt: None, direct_id: DIRECT.into(), reply }), Ok(()));
    until("the move is on the wire", || phase.load(Ordering::SeqCst) >= 1);
    let call = running.hub.calls.describe().0.expect("the call was not ended");
    assert_eq!(call.conversation, running.key(GROUP));
    assert_eq!(call.state, protocol::CallState::Reconnecting);
    assert_eq!(call.moved_from.as_ref(), Some(&running.key(DIRECT)));
    assert_eq!(call.move_notice.as_deref(), Some("Bea added Someone. The call moved to the group."));
    phase.store(2, Ordering::SeqCst);
    until("the call is back on the direct", || {
        running.hub.calls.describe().0.is_some_and(|call| call.conversation == running.key(DIRECT))
    });
    let call = running.hub.calls.describe().0.expect("the refused join did not end the call");
    assert!(call.moved_from.is_none());
    assert_eq!(call.move_notice.as_deref(), Some("This call is full."));
}

/// `moved_from` for a direct this device is not in does not join and does not end our call.
#[test]
fn a_group_start_for_another_direct_does_not_take_this_call() {
    let phase = Arc::new(AtomicU8::new(0));
    let seen = phase.clone();
    let fake = fake(&[], move |_, mut conn| {
        conn.send(ready(1, &[ME, BEA], json!([])));
        let ring = conn.next(Duration::from_secs(5)).expect("call.ring");
        conn.send(ringing("call.ringing", ME));
        conn.send(json!({"type": "ok", "ref": ring["ref"]}));
        conn.send(ringing("call.accepted", ME));
        let join = conn.next(Duration::from_secs(5)).expect("direct join");
        conn.send(json!({"type": "ok", "ref": join["ref"], "call_id": "c-direct"}));
        let mut started = group_started(json!([]), json!([]));
        started["moved_from"] = json!({"direct_id": "99999999-9999-9999-9999-999999999999", "ring_id": RING_ID});
        conn.send(started);
        let extra = conn.next(Duration::from_millis(400));
        assert!(extra.is_none(), "another direct's move is not joined: {extra:?}");
        seen.store(1, Ordering::SeqCst);
        conn.idle(Duration::from_millis(200));
    });
    let running = run(&fake.base, QUICK);
    until("connected", || running.link().0 == Link::Connected);
    running.hub.calls.place(&running.hub, running.key(DIRECT)).unwrap();
    assert_eq!(running.ask(|reply| Ask::Ring { attempt: None, direct_id: DIRECT.into(), reply }), Ok(()));
    until("the other move was ignored", || phase.load(Ordering::SeqCst) == 1);
    let call = running.hub.calls.describe().0.expect("our direct stays");
    assert_eq!(call.conversation, running.key(DIRECT));
    assert!(group_call(&running).is_none());
}

#[test]
fn share_viewers_frame_updates_call_viewers_with_member_names() {
    let fake = fake(&[], move |_, mut conn| {
        conn.send(ready(1, &[ME, BEA], json!([{"room_id": ROOM, "participants": [{"user_id": BEA}]}])));
        let join = conn.next(Duration::from_secs(5)).expect("call.join");
        conn.send(json!({"type": "ok", "ref": join["ref"]}));
        conn.send(json!({"type": "call.joined", "room_id": ROOM, "user_id": ME}));
        conn.send(json!({"type": "call.share_viewers", "room_id": ROOM, "user_ids": [BEA]}));
        conn.idle(Duration::from_millis(500));
        conn.send(json!({"type": "call.share_viewers", "room_id": ROOM, "user_ids": []}));
        conn.idle(Duration::from_secs(2));
    });
    let running = run(&fake.base, QUICK);
    until("connected", || running.link().0 == Link::Connected);
    running.hub.calls.place(&running.hub, running.key(ROOM)).unwrap();
    assert_eq!(running.ask(|reply| Ask::Join { room_id: ROOM.into(), reply }), Ok(()));
    until("bea watching", || {
        running
            .hub
            .calls
            .describe()
            .0
            .is_some_and(|call| call.viewers.len() == 1 && call.viewers[0].id == BEA && call.viewers[0].name == "Bea")
    });
    until("viewers cleared", || {
        running.hub.calls.describe().0.is_some_and(|call| call.viewers.is_empty())
    });
}
