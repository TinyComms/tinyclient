//! The live socket: one per signed-in server, at `GET /v1/live`. Its frames, close codes and
//! reconnect rules are tinyserver's `docs/calls.md`. It holds the link, who is online, and who
//! is in each room's call, and it tells the page when people, roles, invites or rooms change, so
//! the page never polls.
//!
//! Sync tungstenite, as Discord's gateway: the thread sleeps in `poll` on the socket and on a
//! wake socket, so it wakes for a frame, for a call request from the command thread, or for the
//! next ping, and for nothing else. It does not use `keep_connected`: the server says by its
//! close code whether to resume, start over, sign in again or stop, and asks for a fixed backoff.
//! A ping nobody answers ends the socket, sooner while we hold a seat, and a reconnect whose
//! `ready` lists that seat leaves the call's media alone.
//!
//! On a server whose `/health` says its audio is up, a join carries audio: chatd's call starts
//! mediad, mediad makes the offer, and it goes out as `call.join` `sdp`. The `call.answer` and
//! every `call.slots` go back to mediad (`Context::tiny_answer`, `tiny_slots`); str0m and every
//! packet stay inside mediad. Mute and deafen go out as `call.state`, and hanging up as
//! `call.leave`. After a server restart the seat is taken again with a fresh offer. On a server
//! without audio a join only takes a seat, and nothing here touches mediad.

use super::super::discord::gateway::{wait_sockets, Pollable, WakePair, POLL_IN, POLL_OUT};
use super::super::{net, Context, ReconnectWait, Refusal, Reply, PANIC_PAUSE, RECONNECTING};
use super::{members_of, Saved};
use crate::hub::lock;
use crate::store::PersonRow;
use protocol::{
    join_host, CallFailure, CallState, Cue, Link, MediaRequest, Occupant, Participant, PictureKind,
    Presence, TinyE2ee, TinyOffer, TinyPicture, TinySeat, TinySlot,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::{self, ErrorKind};
use std::net::{TcpStream, ToSocketAddrs};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::Ordering;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tungstenite::client::IntoClientRequest;
use tungstenite::handshake::HandshakeError;
use tungstenite::http::HeaderValue;
use tungstenite::protocol::WebSocketConfig;
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Message, WebSocket};

/// How long each part of the connection may take, and how the pauses between them grow. Tests
/// shorten them; the server's own values are [`SERVER`].
#[derive(Clone, Copy)]
pub(crate) struct Timing {
    /// A ping this often. The server closes a socket that says nothing for 60 s.
    pub ping: Duration,
    /// A ping this often while we hold a seat: nothing else says a socket went half dead, and a
    /// late reconnect loses the call's signalling, and on an older server its seat.
    pub call_ping: Duration,
    /// A ping nobody answers (no frame of any kind) within this ends the socket.
    pub pong: Duration,
    /// The same, for the ping sent because media dropped: the path that carried it may have
    /// taken this socket too, and the rejoin should not wait out a dead one.
    pub doubt: Duration,
    /// The longest a connect, the handshake, a REST read or the answer to a call request takes.
    pub answer: Duration,
    /// The first pause after a drop, doubled after each one up to `cap`.
    pub first: Duration,
    pub cap: Duration,
    /// A connection that held this long starts the pauses from `first` again.
    pub held: Duration,
    /// A server with no live socket (an older tinyserver) is asked again after this.
    pub absent: Duration,
    /// Media down and no socket to bring it back for this long: the call ends. Without a socket
    /// the resume budget cannot be spent, and the server's SFU gives up on us about now anyway.
    pub stranded: Duration,
}

/// `docs/calls.md`: ping every 25 s; reconnect after 0.5, 1, 2 and 4 s, capped at 10.
pub(crate) const SERVER: Timing = Timing {
    ping: Duration::from_secs(25),
    call_ping: Duration::from_secs(5),
    pong: Duration::from_secs(10),
    doubt: Duration::from_secs(3),
    answer: Duration::from_secs(10),
    first: Duration::from_millis(500),
    cap: Duration::from_secs(10),
    held: Duration::from_secs(60),
    absent: Duration::from_secs(300),
    stranded: Duration::from_secs(30),
};

/// The server sends at most 64 KiB a frame today. `ready` lists everyone online, so it is
/// allowed more.
const FRAME: usize = 4 << 20;
/// Names kept for the people in calls. The server's call frames carry only user ids.
const NAMES: usize = 2_000;
/// Rooms with someone in them, and people in one room. Large calls can hold hundreds of
/// participants (many silent without an audio slot), so the roster cap matches `NAMES`.
const ROOMS: usize = 256;
const SEATS: usize = 2_000;
/// Call requests waiting for the socket. A user clicks; nothing queues many.
const QUEUED: usize = 16;
/// How often a held socket looks up, to notice it was stopped.
const HELD: Duration = Duration::from_secs(30);
/// People in one room's call, the server's default cap (`TINYSERVER_CALL_ROOM_MAX`). The offer
/// has a receive slot for each of the others.
const ROOM_CAP: u16 = 12;

pub(crate) const OFFLINE: &str = "Tiny server isn't connected. Try again in a moment.";
const LOST: &str = "The connection to the server dropped. Try again.";
const NO_ANSWER: &str = "The server didn't answer. Try again.";
/// A watch asked before this call can take one: not in the call yet, or its video mids
/// are not known. A single slot is kept locally instead of refused.
const WATCH_UNREADY: &str = "This call can't watch that yet. Try again in a moment.";
const BUSY: &str = "Wait for the last request to finish.";
const AUDIO_DOWN: &str = "This server's audio is down. Try again later.";
const MEDIA_TIMEOUT: &str =
    "Call audio couldn't connect to the server. A VPN or firewall may be blocking it.";
const MEDIA_LOST: &str = "The server stopped hearing this call's audio, so you've left the call.";
/// The sentence mediad used to end a Tiny call that did not come back. Said once the resume
/// budget is spent, in the same voice as a Discord call that did not come back.
const DROPPED: &str =
    "The connection to the server dropped and didn't come back. You've left the call.";
/// A reason this build has no words of its own for: a newer server's.
const SERVER_ENDED: &str = "The server ended this call.";
const KICKED: &str = "You were removed from the call.";
const ROOM_GONE: &str = "The room was deleted, so the call ended.";
const ELSEWHERE: &str = "You joined a call on another device.";
const BANNED: &str = "You were banned from this server.";
const TIMED_OUT: &str = "You were timed out on this server, so you've left the call.";
pub(crate) const ENDED: &str = "Tiny server signed you out. Sign in again.";
pub(crate) const REMOVED: &str = "You were removed from this server.";
pub(crate) const REPLACED: &str = "This account connected on another device, so this one stopped. Open the server to connect again.";

/// What the command thread hands the socket thread.
pub enum Ask {
    Join {
        room_id: String,
        reply: Reply<()>,
    },
    /// Ring the other person of a direct message. The answer is only the ok, not the whole ring.
    Ring {
        direct_id: String,
        attempt: Option<u64>,
        reply: Reply<()>,
    },
    /// Accept a direct ring that is already showing. Media starts when `call.accepted` arrives.
    Accept {
        direct_id: String,
        reply: Reply<()>,
    },
    Leave {
        reply: Reply<()>,
    },
    Kick {
        room_id: String,
        user_id: String,
        reply: Reply<()>,
    },
    /// The page was opened. A socket another device replaced tries again.
    Look,
    /// The call in this room ended in chatd (hung up, or failed): leave it on the server if
    /// we are still in it there.
    Hangup {
        room_id: String,
    },
    /// Our mute and deafen changed in a call with audio.
    State {
        muted: bool,
        deafened: bool,
    },
    /// The draft in this conversation is changing. The shell already paces it.
    Type {
        conversation_id: String,
    },
    /// Server-mute or server-deafen someone in a room's call, or undo it. `None` leaves it.
    Moderate {
        room_id: String,
        user_id: String,
        server_muted: Option<bool>,
        server_deafened: Option<bool>,
        reply: Reply<()>,
    },
    /// Move someone in a call to another room.
    Move {
        user_id: String,
        room_id: String,
        reply: Reply<()>,
    },
    /// The priority key is held, or let go: told to the server with our mute and deafen.
    Priority {
        on: bool,
    },
    /// A `call.e2ee` frame from mediad, for the server as it is.
    E2ee {
        frame: String,
    },
    /// A renegotiation offer from mediad, for `call.offer`.
    Offer {
        sdp: String,
    },
    /// Desired incoming video quality (`"high"`, `"low"`, `"off"`), for `call.quality`.
    CallQuality {
        video: String,
    },
    /// Moderator action to stop the active screen share in `room_id`, for `call.share_end`.
    ShareEnd {
        room_id: String,
        reply: Reply<()>,
    },
    /// Multi-stream watch selection for `call.watch` (sent only when server advertises `multi_video`).
    Watch {
        sources: Vec<protocol::WatchSource>,
        reply: Reply<()>,
    },
    /// mediad lost the link, and the call is still up. Join again after the resume pause. Not
    /// kept while the socket is down: the call's state says it, and `ready` reads that.
    Resume,
    /// Media is flowing again. The resume clock starts over once the link has held.
    Settled,
    /// Update this user's presence state and optional status text on the live socket.
    SetPresence {
        presence: Presence,
        status: Option<String>,
        clear_at: Option<i64>,
        reply: Reply<()>,
    },
    /// Start a group call. `from_direct` is the 1:1 being moved, when this call grew out of one.
    GroupStart {
        group_id: String,
        from_direct: Option<(String, String)>,
        reply: Reply<()>,
    },
    /// Join a group call that is already up.
    GroupJoin {
        group_id: String,
        reply: Reply<()>,
    },
    /// Leave a group call, or decline one that is only ringing here. The call stays up for everyone else.
    GroupLeave {
        group_id: String,
    },
    /// Ring people into the group call. `None` rings the members who are not already in it.
    GroupRing {
        group_id: String,
        people: Option<Vec<String>>,
        reply: Reply<()>,
    },
    /// Stop ringing people in the group call.
    GroupUnring {
        group_id: String,
        people: Option<Vec<String>>,
        reply: Reply<()>,
    },
}

impl Ask {
    fn into_reply(self) -> Option<Reply<()>> {
        match self {
            Ask::Join { reply, .. }
            | Ask::Ring { reply, .. }
            | Ask::Accept { reply, .. }
            | Ask::Leave { reply }
            | Ask::Kick { reply, .. }
            | Ask::Moderate { reply, .. }
            | Ask::Move { reply, .. }
            | Ask::ShareEnd { reply, .. }
            | Ask::SetPresence { reply, .. }
            | Ask::Watch { reply, .. }
            | Ask::GroupStart { reply, .. }
            | Ask::GroupJoin { reply, .. }
            | Ask::GroupRing { reply, .. }
            | Ask::GroupUnring { reply, .. } => Some(reply),
            Ask::Look
            | Ask::Hangup { .. }
            | Ask::GroupLeave { .. }
            | Ask::State { .. }
            | Ask::Type { .. }
            | Ask::Priority { .. }
            | Ask::E2ee { .. }
            | Ask::Offer { .. }
            | Ask::CallQuality { .. }
            | Ask::Resume
            | Ask::Settled => None,
        }
    }

    fn refuse(self, words: &str) {
        if let Some(reply) = self.into_reply() {
            let _ = reply.send(Err(Refusal::Refused(words.to_owned())));
        }
    }

    pub fn unsupported(self) {
        if let Some(reply) = self.into_reply() {
            let _ = reply.send(Err(Refusal::Unsupported));
        }
    }
}

/// Shared by the socket thread and the command thread.
pub struct Live {
    wake: WakePair,
    inner: Mutex<Inner>,
    /// What the socket thread chose to wait for, so tests read the choices, not a clock.
    #[cfg(test)]
    did: Mutex<Vec<Did>>,
}

/// One timing choice of the socket thread.
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) enum Did {
    /// A connection is up, and its first ping is due a ping interval from `at`.
    Opened { at: Instant },
    /// A ping went out at `sent`, due at `due`.
    Pinged { due: Instant, sent: Instant },
    /// The pause asked for before the next connection.
    Paused(Duration),
}

#[derive(Default)]
struct Inner {
    queued: VecDeque<Ask>,
    /// `ready` was heard on the socket that is up now.
    connected: bool,
    /// Closed with 4008: nothing is tried until the user opens the server.
    held: bool,
    /// `/health`'s `media`, read at each fresh `ready`. Empty or `off` takes a seat without audio.
    media: String,
    /// `(direct_id, ring_id)` of the 1:1 this socket is in. The ring is empty until it is accepted.
    direct: Option<(String, String)>,
}

impl Live {
    pub fn new() -> io::Result<Live> {
        Ok(Live {
            wake: WakePair::new()?,
            inner: Mutex::new(Inner::default()),
            #[cfg(test)]
            did: Mutex::default(),
        })
    }

    /// From the command thread. A request while the socket is down is refused at once.
    pub fn ask(&self, ask: Ask) {
        let mut inner = lock(&self.inner);
        match ask {
            Ask::Look => {
                if std::mem::take(&mut inner.held) {
                    drop(inner);
                    self.wake.signal();
                }
            }
            // A hang-up while down needs nothing sent now: the seat is not taken again without
            // the call (`rejoin`), and one the server kept is left on `ready` (`seat_kept`).
            ask if !inner.connected => ask.refuse(OFFLINE),
            ask @ (Ask::Join { .. } | Ask::Ring { .. } | Ask::Accept { .. } | Ask::GroupStart { .. } | Ask::GroupJoin { .. }) if inner.media == "down" => ask.refuse(AUDIO_DOWN),
            ask if inner.queued.len() >= QUEUED => ask.refuse(BUSY),
            ask => {
                inner.queued.push_back(ask);
                drop(inner);
                self.wake.signal();
            }
        }
    }

    #[cfg(test)]
    fn note(&self, did: Did) {
        lock(&self.did).push(did);
    }

    #[cfg(not(test))]
    fn note(&self, _: Did) {}

    /// Wakes the socket thread, to notice it was stopped.
    pub fn wake(&self) {
        self.wake.signal();
    }

    fn connected(&self, connected: bool) {
        let refused: Vec<Ask> = {
            let mut inner = lock(&self.inner);
            inner.connected = connected;
            if connected { Vec::new() } else { inner.queued.drain(..).collect() }
        };
        refused.into_iter().for_each(|ask| ask.refuse(LOST));
    }

    fn take(&self) -> Vec<Ask> {
        lock(&self.inner).queued.drain(..).collect()
    }

    fn set_media(&self, media: String) {
        lock(&self.inner).media = media;
    }

    /// A join without an offer can work: the server runs without audio.
    fn seats_only(&self) -> bool {
        matches!(lock(&self.inner).media.as_str(), "" | "off")
    }

    fn hold(&self, held: bool) {
        lock(&self.inner).held = held;
    }

    fn held(&self) -> bool {
        lock(&self.inner).held
    }

    /// The accepted 1:1 this socket is seated in, so Add people can name it on `call.group.start`.
    pub fn direct_here(&self) -> Option<(String, String)> {
        lock(&self.inner).direct.clone().filter(|(_, ring)| !ring.is_empty())
    }

    fn remember_direct(&self, seat: &Seat) {
        lock(&self.inner).direct = seat.direct.as_ref().map(|direct| (direct.direct_id.clone(), direct.ring_id.clone()));
    }
}

/// A direct call on this socket. The shell names it by `direct_id`. Media and the MLS group
/// name it `d:{ring_id}`, which is never stored as a room.
#[derive(Clone)]
struct DirectSeat {
    direct_id: String,
    ring_id: String,
    intent: Option<u64>,
    outgoing: bool,
    /// This device sent `call.accept`.
    accepting: bool,
    /// `call.join` for this direct has been sent.
    joining: bool,
    caller_id: String,
    callee_id: String,
    people: Vec<Sitting>,
}

/// What is known across connections. Ephemeral: gone at restart, and `ready` replaces it.
struct Seat {
    /// The server and user, for what the page reads of each seat (`manage::Known::seats`).
    saved: Saved,
    since: Option<i64>,
    me: String,
    role: String,
    names: HashMap<String, String>,
    /// Who is in each room's call, in the order they joined.
    calls: BTreeMap<String, Vec<Sitting>>,
    /// The room the user joined and has not left. A socket that drops (a server restart) does
    /// not hear the seat go, so `ready` without us in it means take it again.
    wanted: Option<String>,
    described: bool,
    /// The status text this person last set or was heard with. Every `presence.set` states the
    /// text again, so a change of state alone sends this one back.
    my_status: String,
    /// The media session of our seat, from `call.answer`. `call.slots` for any other is stale.
    call_id: Option<String>,
    /// Who is speaking in our room's call, from `call.speaking`.
    speaking: Vec<String>,
    /// The room our seat was last taken in. A move carries the call from there.
    last: Option<String>,
    /// The server moved us here (`call.moved`): join it once the frame is read.
    move_to: Option<String>,
    /// The server stopped hearing our media (`media_lost`) on a socket that is still up: take
    /// the seat again with a fresh offer once the frame is read, as after a restart.
    recover: Option<String>,
    /// When the call last came back that way, so a link that keeps failing is let go.
    recovered: Vec<Instant>,
    /// Our own mute, deafen and priority, as last told to the server.
    muted: bool,
    deafened: bool,
    priority: bool,
    /// Who holds priority speech in our room's call, as mediad was last told.
    ducking: Vec<String>,
    /// The server encrypts calls end to end (`e2ee_calls`), read at each fresh `ready`.
    e2ee: bool,
    /// Receive-only video slots negotiated for this server (1 when `multi_video` is absent).
    video_slots: u8,
    /// Receive-only video mids from our last SDP offer, in offer order (`mids[0]` = primary).
    video_mids: Vec<String>,
    /// The watch list mediad is on. A refusal puts mediad back to this.
    watch_applied: Vec<protocol::WatchSource>,
    /// Generation of `watch_applied`. A late ack of an older watch does not replace it.
    watch_kept: u64,
    /// Next generation handed to a watch ask. Counts for the life of the seat.
    watch_epoch: u64,
    /// Everyone in our room's call, as mediad was last told: whom its MLS group may hold.
    rostered: Vec<String>,
    /// Resumes spent since media last held for [`MEDIA_HELD`]. Same budget as a Discord call.
    resumes: u32,
    /// When media last came up. A link that held [`MEDIA_HELD`] starts `resumes` over.
    up_at: Option<Instant>,
    /// Join again at this instant. Set when a drop is counted, cleared when the join goes out
    /// or the link comes back on its own.
    resume_at: Option<Instant>,
    /// The next `Interrupted` is the echo of a rejoin sent while the call still looked up.
    echo: bool,
    /// The direct call this socket is ringing, accepting, or seated in. Its media room is
    /// `d:{ring_id}`. The shell's conversation stays `direct_id`.
    direct: Option<DirectSeat>,
    /// That direct, parked while this socket follows it into a group call. A refused join puts it back.
    moving: Option<DirectSeat>,
    /// Outgoing intent belongs to this socket, not every device of the caller.
    placed_direct: Option<(String, u64)>,
    /// Recently ended attempts, so late frames cannot revive one or end a redial.
    ended_directs: VecDeque<(String, String)>,
    /// An accepted attempt the user already ended must be left without joining media.
    leave_direct: Option<(String, String)>,
    /// `call.accepted` was ours: join once this frame has been read.
    join_direct: bool,
    /// Group calls this socket knows, keyed by the group conversation.
    groups: HashMap<String, GroupCall>,
    /// A `call.group.start` we sent and have not heard `call.group.started` for.
    starting: Option<String>,
    /// Join this group once the frame that said it started has been read.
    join_group: Option<String>,
    /// Mute and deafen still to tell, once the direct call has a media session.
    say_state: bool,
    /// A `call.join` for a drop is in flight. Another drop waits for it.
    rejoining: bool,
    /// When the socket was first seen down with the call's media down too. `ready` clears it.
    stranded: Option<Instant>,
}

/// Someone in a call: the mute and deafen they set, and what the server says of them.
#[derive(Clone, Default, PartialEq)]
struct Sitting {
    user: String,
    muted: bool,
    deafened: bool,
    server_muted: bool,
    server_deafened: bool,
    suppressed: bool,
    priority: bool,
    camera: bool,
    sharing: bool,
}

impl Sitting {
    fn new(user: &str) -> Sitting {
        Sitting { user: user.to_owned(), ..Sitting::default() }
    }

    /// The flags a participant object carries, on the frame itself or in its `participant`.
    /// An older server sends none: all off.
    fn heard(&mut self, frame: &Value) {
        let from = frame.get("participant").filter(|inner| inner.is_object()).unwrap_or(frame);
        let flag = |field| from.get(field).and_then(Value::as_bool).unwrap_or(false);
        (self.muted, self.deafened) = (flag("muted"), flag("deafened"));
        (self.server_muted, self.server_deafened, self.suppressed, self.priority) = (flag("server_muted"), flag("server_deafened"), flag("suppressed"), flag("priority"));
        (self.camera, self.sharing) = (flag("camera"), flag("sharing"));
    }

    /// What the server enforces changed, or a camera or share started or stopped: the page reads
    /// it again. Its seats carry those flags, and the stage offers a picture to watch only from
    /// them, so a share that began after the page was read would otherwise never be shown.
    fn reread(&self, before: &Sitting) -> bool {
        (self.server_muted, self.server_deafened, self.suppressed, self.camera, self.sharing)
            != (before.server_muted, before.server_deafened, before.suppressed, before.camera, before.sharing)
    }
}

/// How one connection ended, and so what happens next.
#[derive(Debug, PartialEq)]
enum End {
    Stopped,
    /// 401 at the handshake, or 4001.
    SignedOut,
    /// 4003.
    Removed,
    /// 4008.
    Replaced,
    /// `resync`, or 4002: start over without `since`.
    Resync,
    /// 4029.
    SlowDown,
    /// No live socket at this address: a 404 to the upgrade.
    Absent,
    /// Anything else, 1011, 1012 and 4000 among it: resume with `since`.
    Dropped(String),
}

fn closed(code: u16, reason: &str) -> End {
    match code {
        4001 => End::SignedOut,
        4002 => End::Resync,
        4003 => End::Removed,
        4008 => End::Replaced,
        4029 => End::SlowDown,
        _ => End::Dropped(format!("closed {code} {reason}").trim().to_owned()),
    }
}

fn video_refusal(code: &str) -> &'static str {
    match code {
        "share_taken" => "Someone else is already sharing.",
        "slow_down" => words(false, code),
        "video_disabled" | "forbidden" => "Video is disabled in this call.",
        "not_found" => "The call is no longer connected.",
        "media_unavailable" => "Video is unavailable on this server. Try again later.",
        _ => "The server couldn't apply the video change. Try again.",
    }
}

fn stop_share() -> MediaRequest {
    MediaRequest::ShareSend {
        on: false,
        screen: None,
        quality: None,
        show_cursor: None,
        sound: None,
        preview: None,
        resolution: None,
        fps: None,
    }
}

/// A reply or timeout for the previous call must not complete a new call's pending change.
fn finish_video_offer(ctx: &Context, seat: &Seat, id: &str, answer: Result<&str, &str>) {
    if seat.call_id.as_deref() != Some(id) {
        return;
    }
    if let Some(room) = &seat.wanted {
        let request = match answer {
            Ok(sdp) => MediaRequest::TinyRenegotiation { sdp: sdp.to_owned() },
            Err(detail) => MediaRequest::TinyRenegotiationFailed { detail: detail.to_owned() },
        };
        ctx.tell_media(room, request);
    }
}

/// What a refused call request says. `someone`: the request was about another person.
fn words(someone: bool, code: &str) -> &'static str {
    match code {
        "full" | "room_full" => "That room is full.",
        "server_full" => "Every seat on this server is taken. Try again later.",
        "banned" => "You're banned from this server.",
        "timed_out" => "You're timed out on this server, so you can't join calls for now.",
        "hierarchy" => super::HIERARCHY,
        "not_found" if someone => "They're not in that room's call.",
        "not_found" => "That room is gone.",
        "forbidden" => "You can't do that.",
        "slow_down" => "Too many tries. Wait a moment, then try again.",
        "unavailable" => "The server had a problem. Try again in a moment.",
        "unknown_type" => "This server doesn't take calls yet.",
        "bad_frame" => "The server couldn't read that request.",
        "bad_sdp" => "The server couldn't use tinyclient's audio setup.",
        "media_unavailable" => "This server's audio isn't available. Try again later.",
        "e2ee_required" => {
            "This room only takes calls encrypted end to end, and this one couldn't be. Try again."
        }
        "busy" => "They're already in a call.",
        _ => "That didn't work. Try again.",
    }
}

/// `http://host:8080` is `ws://host:8080/v1/live`, `https` is `wss`.
fn live_url(base: &str, since: Option<i64>) -> Option<String> {
    let rest = base.strip_prefix("https://").map(|rest| ("wss://", rest)).or_else(|| base.strip_prefix("http://").map(|rest| ("ws://", rest)));
    let (scheme, rest) = rest?;
    let rest = rest.trim_end_matches('/');
    Some(match since {
        Some(since) => format!("{scheme}{rest}/v1/live?since={since}"),
        None => format!("{scheme}{rest}/v1/live"),
    })
}

fn new_seat(saved: &Saved) -> Seat {
    Seat {
        saved: saved.clone(),
        since: None,
        me: saved.user_id.clone(),
        role: saved.role.clone(),
        names: HashMap::new(),
        calls: BTreeMap::new(),
        wanted: None,
        described: false,
        my_status: String::new(),
        call_id: None,
        speaking: Vec::new(),
        last: None,
        move_to: None,
        recover: None,
        recovered: Vec::new(),
        muted: false,
        deafened: false,
        priority: false,
        ducking: Vec::new(),
        e2ee: false,
        video_slots: 1,
        video_mids: Vec::new(),
        watch_applied: Vec::new(),
        watch_kept: 0,
        watch_epoch: 0,
        rostered: Vec::new(),
        resumes: 0,
        up_at: None,
        resume_at: None,
        echo: false,
        rejoining: false,
        stranded: None,
        direct: None,
        moving: None,
        placed_direct: None,
        ended_directs: VecDeque::new(),
        leave_direct: None,
        join_direct: false,
        say_state: false,
        groups: HashMap::new(),
        starting: None,
        join_group: None,
    }
}

/// Keeps the socket up until the adapter stops, the session ends, or the account is removed.
pub(super) fn keep_live(ctx: &Context, saved: &Saved, live: &Live, timing: &Timing) {
    let mut seat = new_seat(saved);
    let mut pause = timing.first;
    while !ctx.stopped() {
        let generation = ctx.stop.recovery.load(Ordering::Relaxed);
        let began = Instant::now();
        let end = match catch_unwind(AssertUnwindSafe(|| {
            connect(ctx, saved, live, &mut seat, timing)
        })) {
            Ok(end) => end,
            Err(_) => {
                live.connected(false);
                super::e2ee::set_ws_connected(saved, false);
                if !ctx.panicked("connection") || ctx.pause(PANIC_PAUSE) {
                    return;
                }
                End::Dropped("tinyclient failed on this connection".to_owned())
            }
        };
        live.connected(false);
        super::e2ee::set_ws_connected(saved, false);
        if ctx.stopped() || end == End::Stopped {
            return;
        }
        // Nothing heard while down is true any more; `ready` brings it all back.
        seat.calls.clear();
        seat.speaking.clear();
        seat.move_to = None;
        // An offer that had not landed is the ready-path rejoin instead, so it costs nothing.
        let unsettled = seat.resume_at.take().is_some() || seat.rejoining;
        if unsettled {
            seat.resumes = seat.resumes.saturating_sub(1);
        }
        seat.rejoining = false;
        seat.echo = false;
        stranded(ctx, &mut seat, timing);
        ctx.hub.forget_live(&ctx.account);
        super::manage::remember(saved, |known| known.seats.clear());
        if began.elapsed() >= timing.held {
            pause = timing.first;
        }
        // Resuming and starting over climb the server's ladder; the others have their own pause.
        let climbs = matches!(end, End::Resync | End::Dropped(_));
        let absent_here = end == End::Absent;
        let wait = match end {
            End::Stopped => return,
            End::SignedOut => {
                tracing::warn!("chatd: {}: the session ended", ctx.account.network.label());
                ctx.hub.set_link(&ctx.account, Link::Expired, ENDED);
                call_gone(ctx, &mut seat, CallFailure::Refused, ENDED);
                return;
            }
            End::Removed => {
                tracing::warn!(
                    "chatd: {}: removed from the server",
                    ctx.account.network.label()
                );
                ctx.hub.set_link(&ctx.account, Link::Expired, REMOVED);
                call_gone(ctx, &mut seat, CallFailure::Refused, REMOVED);
                return;
            }
            End::Replaced => {
                // Two devices that each reconnect at once would close each other forever.
                tracing::warn!(
                    "chatd: {}: replaced by another device; waiting for the user",
                    ctx.account.network.label()
                );
                ctx.hub.set_offline(&ctx.account, false, "");
                ctx.attention(REPLACED);
                call_gone(ctx, &mut seat, CallFailure::Refused, REPLACED);
                if hold(ctx, live) {
                    return;
                }
                ctx.attention("");
                pause = timing.first;
                continue;
            }
            End::Resync => {
                seat.since = None;
                pause
            }
            End::SlowDown => timing.cap,
            End::Absent => {
                // An older server: what REST can do still works, and the socket is asked for
                // now and then.
                if !absent(ctx, saved, &mut seat) {
                    return;
                }
                timing.absent
            }
            End::Dropped(why) => {
                tracing::warn!(
                    "chatd: {}: live socket: {}",
                    ctx.account.network.label(),
                    net::redact(&why)
                );
                pause
            }
        };
        if climbs {
            pause = (pause * 2).min(timing.cap);
        }
        if !absent_here || ctx.hub.link(&ctx.account) != Link::Connected {
            ctx.hub.set_offline(&ctx.account, wait <= RECONNECTING, "");
        }
        live.note(Did::Paused(wait));
        match ctx.reconnect_pause(wait, generation) {
            ReconnectWait::Stopped => return,
            ReconnectWait::Elapsed => {}
            ReconnectWait::Recovered => {
                pause = timing.first;
                if ctx.pause(timing.first.saturating_sub(began.elapsed())) {
                    return;
                }
            }
        }
    }
}

/// Waits for the user to open the server again. True if the adapter was stopped meanwhile.
fn hold(ctx: &Context, live: &Live) -> bool {
    live.hold(true);
    let wake = live.wake.poll_read();
    while live.held() {
        if ctx.stopped() {
            return true;
        }
        wait_sockets(Instant::now() + HELD, &[(wake, POLL_IN)]);
        live.wake.drain();
    }
    ctx.stopped()
}

/// Names the account by its server and says who we are on it. `me` is our person id, not the
/// email: the pending row, presence and the shell all look us up by it. When no person of ours is
/// cached yet, the session's display name stands in for it, so a pending message is not "You".
fn describe_self(ctx: &Context, saved: &Saved) {
    let _ = ctx.describe(&join_host(&saved.base_url), &saved.user_id);
    let named = ctx.hub.store().person(&ctx.key(&saved.user_id)).ok().flatten().is_some_and(|person| !person.name.is_empty());
    if !named && !saved.display_name.is_empty() {
        let avatar = ctx.avatar_of(&saved.user_id);
        let _ = ctx.people(&[PersonRow { id: saved.user_id.clone(), name: saved.display_name.clone(), avatar, ..PersonRow::default() }]);
    }
}

/// A server with no live socket: connected if its session still works. False once it does not.
fn absent(ctx: &Context, saved: &Saved, seat: &mut Seat) -> bool {
    match super::get_me(saved) {
        Ok(_) => {
            if !seat.described {
                describe_self(ctx, saved);
                seat.described = true;
            }
            ctx.link(Link::Connected);
            true
        }
        Err(super::Fault::Unauthorized) => {
            ctx.hub.set_link(&ctx.account, Link::Expired, ENDED);
            false
        }
        Err(_) => true,
    }
}

/// One request the server has not answered yet. A rejoin has nobody waiting on it.
struct Pending {
    reference: String,
    asked: Asked,
    until: Instant,
    reply: Option<Reply<()>>,
}

#[derive(Clone)]
enum Asked {
    /// A join, and whether it carries audio. The id is the shell's: a room, or a direct message.
    Join(String, bool, Option<u64>),
    /// `call.ring`. The id is the direct message.
    Ring(String, u64),
    /// `call.accept`. The id is the direct message.
    Accept(String, u64),
    Leave,
    Kick,
    State,
    /// Server mute or deafen, or a move: about someone else.
    Moderate,
    /// The media session that asked for a camera or share change.
    Offer(String),
    /// A `call.watch` subscription update, the list that was sent, and its generation.
    Watch { sources: Vec<protocol::WatchSource>, epoch: u64 },
    /// `call.cancel`, `call.decline`, or `call.leave` of a direct. A room seat is left alone.
    Direct,
    /// `call.group.start`. The id is the group. A failure does not clear a room seat.
    GroupStart(String),
    /// `call.group.ring` or `call.group.unring`. A failure does not clear a room seat.
    Group,
    /// `call.leave` or `call.group.decline` for a group.
    GroupLeave(String),
}

fn connect(ctx: &Context, saved: &Saved, live: &Live, seat: &mut Seat, timing: &Timing) -> End {
    let Some(url) = live_url(&saved.base_url, seat.since) else {
        return End::Dropped("the server's address is not http or https".to_owned());
    };
    let mut wire = match Wire::open(&url, &saved.token, timing.answer) {
        Ok(wire) => wire,
        Err(Opened::Status(401)) => return End::SignedOut,
        Err(Opened::Status(404)) => return End::Absent,
        Err(Opened::Status(status)) => return End::Dropped(format!("the server answered {status}")),
        Err(Opened::Failed(why)) => return End::Dropped(why),
    };
    let mut pending = Vec::new();
    let end = serve(ctx, saved, live, seat, timing, &mut wire, &mut pending);
    for pending in pending {
        if let Asked::Offer(id) = &pending.asked {
            finish_video_offer(ctx, seat, id, Err("The connection was lost during the video change."));
        }
        if let Some(reply) = pending.reply {
            // A join with audio that never got its answer has a mediad waiting for nothing.
            if let Asked::Join(room, true, _) | Asked::GroupStart(room) = &pending.asked {
                ctx.call_over(room);
            }
            let _ = reply.send(Err(Refusal::Refused(LOST.to_owned())));
        }
    }
    if end == End::Stopped {
        wire.close();
    }
    end
}

#[allow(clippy::too_many_arguments)]
fn serve(
    ctx: &Context,
    saved: &Saved,
    live: &Live,
    seat: &mut Seat,
    timing: &Timing,
    wire: &mut Wire,
    pending: &mut Vec<Pending>,
) -> End {
    let wake = live.wake.poll_read();
    let opened = Instant::now();
    live.note(Did::Opened { at: opened });
    let mut next_ping = opened + timing.ping;
    let mut pinged = opened;
    // A ping has gone out and nothing has come in since: the socket ends at this instant.
    let mut owed: Option<Instant> = None;
    // Media dropped, so the next ping goes now and has `timing.doubt` to be answered.
    let mut doubted = false;
    let mut ready = false;
    let mut refs = 0u64;
    loop {
        if ctx.stopped() {
            return End::Stopped;
        }
        loop {
            match wire.read() {
                Ok(Some(text)) => {
                    owed = None;
                    let frame: Value = match serde_json::from_str(&text) {
                        Ok(frame) => frame,
                        Err(_) => continue,
                    };
                    if let Some(end) =
                        heard_frame(ctx, saved, live, seat, pending, &mut ready, &frame)
                    {
                        return end;
                    }
                    if ready && frame.get("type").and_then(Value::as_str) == Some("ready") {
                        seat.stranded = None;
                        refs += 1;
                        let sent = match rejoin(seat) {
                            Some(room) => rejoin_with(
                                ctx, saved, live, seat, wire, pending, refs, room, timing,
                            ),
                            None => seat_kept(ctx, saved, live, seat, wire, pending, refs, timing),
                        };
                        if let Err(err) = sent {
                            return End::Dropped(err.to_string());
                        }
                    }
                    if let Some(room) = seat.move_to.take() {
                        refs += 1;
                        if let Err(err) =
                            move_with(ctx, saved, live, seat, wire, pending, refs, room, timing)
                        {
                            return End::Dropped(err.to_string());
                        }
                    }
                    if let Some(room) = seat.recover.take() {
                        refs += 1;
                        tracing::warn!(
                            "chatd: Tiny server: the call's media was lost; joining again"
                        );
                        if let Err(err) =
                            rejoin_with(ctx, saved, live, seat, wire, pending, refs, room, timing)
                        {
                            return End::Dropped(err.to_string());
                        }
                    }
                    if let Some((direct_id, ring_id)) = seat.leave_direct.take() {
                        refs += 1;
                        if let Err(err) = send_direct_leave(wire, pending, refs, &direct_id, &ring_id, timing) {
                            return End::Dropped(err.to_string());
                        }
                    }
                    if std::mem::take(&mut seat.join_direct) {
                        refs += 1;
                        if let Err(err) =
                            join_direct(ctx, saved, live, seat, wire, pending, refs, timing)
                        {
                            return End::Dropped(err.to_string());
                        }
                    }
                    if let Some(group_id) = seat.join_group.take() {
                        refs += 1;
                        if let Err(err) = join_group_now(ctx, saved, live, seat, wire, pending, refs, &group_id, timing) {
                            return End::Dropped(err.to_string());
                        }
                    }
                    if std::mem::take(&mut seat.say_state) {
                        refs += 1;
                        if let Err(err) = state(wire, pending, refs, seat, timing) {
                            return End::Dropped(err.to_string());
                        }
                    }
                }
                Ok(None) => break,
                Err(Lost::Closed(code, reason)) => return closed(code, &reason),
                Err(Lost::Broken(why)) => return End::Dropped(why),
            }
        }
        if ready {
            for ask in live.take() {
                refs += 1;
                let sent = match ask {
                    Ask::Ring { direct_id, attempt, reply } => {
                        let attempt = attempt.unwrap_or_else(|| ctx.hub.calls.ring_attempt());
                        if attempt != ctx.hub.calls.ring_attempt() {
                            let _ = reply.send(Err(Refusal::Refused("That call is gone.".into())));
                            continue;
                        }
                        seat.placed_direct = Some((direct_id.clone(), attempt));
                        seat.direct = Some(DirectSeat {
                            direct_id: direct_id.clone(), ring_id: String::new(), intent: Some(attempt), outgoing: true,
                            accepting: false, joining: false, caller_id: seat.me.clone(),
                            callee_id: String::new(), people: Vec::new(),
                        });
                        let reference = refs.to_string();
                        pending.push(Pending {
                            reference: reference.clone(),
                            asked: Asked::Ring(direct_id.clone(), attempt),
                            until: Instant::now() + timing.answer,
                            reply: Some(reply),
                        });
                        wire.send(
                            json!({"type": "call.ring", "ref": reference, "direct_id": direct_id})
                                .to_string(),
                        )
                    }
                    Ask::Accept { direct_id, reply } => {
                        let Some(intent) = ctx.hub.calls.call_intent(&ctx.key(&direct_id)) else {
                            let _ = reply.send(Err(Refusal::Refused("That call is gone.".into())));
                            continue;
                        };
                        match seat.direct.as_mut() {
                            Some(direct) if direct.direct_id == direct_id => {
                                direct.accepting = true;
                                direct.intent = ctx.hub.calls.call_intent(&ctx.key(&direct_id));
                            }
                            _ => {
                                seat.direct = Some(DirectSeat {
                                    direct_id: direct_id.clone(),
                                    ring_id: String::new(),
                                    intent: ctx.hub.calls.call_intent(&ctx.key(&direct_id)),
                                    outgoing: false,
                                    accepting: true,
                                    joining: false,
                                    caller_id: String::new(),
                                    callee_id: seat.me.clone(),
                                    people: Vec::new(),
                                });
                            }
                        }
                        let reference = refs.to_string();
                        pending.push(Pending {
                            reference: reference.clone(),
                            asked: Asked::Accept(direct_id.clone(), intent),
                            until: Instant::now() + timing.answer,
                            reply: Some(reply),
                        });
                        wire.send(json!({"type": "call.accept", "ref": reference, "direct_id": direct_id}).to_string())
                    }
                    Ask::Join { room_id, reply } if live.seats_only() => {
                        ask_join(wire, pending, refs, room_id, None, Some(reply), timing)
                    }
                    Ask::Join { room_id, reply } => match offer(ctx, saved, seat, &room_id) {
                        Ok(sdp) => send_then_room(ctx, saved, seat, wire, pending, refs, room_id, sdp, Some(reply), timing),
                        Err(words) => {
                            let _ = reply.send(Err(Refusal::Refused(words)));
                            Ok(())
                        }
                    },
                    Ask::Leave { reply } => {
                        // Leaving from the page ends the call's audio here too.
                        forget_resume(seat);
                        if let Some(room) = seat.wanted.clone() {
                            ctx.call_over(&room);
                        }
                        let reference = refs.to_string();
                        pending.push(Pending {
                            reference: reference.clone(),
                            asked: Asked::Leave,
                            until: Instant::now() + timing.answer,
                            reply: Some(reply),
                        });
                        wire.send(json!({"type": "call.leave", "ref": reference}).to_string())
                    }
                    Ask::Hangup { room_id } => hangup(seat, wire, pending, refs, &room_id, timing),
                    Ask::State { muted, deafened } => {
                        (seat.muted, seat.deafened) = (muted, deafened);
                        state(wire, pending, refs, seat, timing)
                    }
                    Ask::Priority { on } if on != seat.priority => {
                        seat.priority = on;
                        state(wire, pending, refs, seat, timing)
                    }
                    Ask::Priority { .. } => Ok(()),
                    // Only for the seat that has media; one from a call that has gone is stale.
                    Ask::E2ee { frame } if seat.call_id.is_some() => wire.send(frame),
                    Ask::E2ee { .. } => Ok(()),
                    Ask::Offer { sdp } if seat.call_id.is_some() => {
                        let reference = refs.to_string();
                        pending.push(Pending {
                            reference: reference.clone(),
                            asked: Asked::Offer(seat.call_id.clone().expect("checked media session")),
                            until: Instant::now() + timing.answer,
                            reply: None,
                        });
                        wire.send(
                            json!({"type": "call.offer", "ref": reference, "sdp": sdp}).to_string(),
                        )
                    }
                    Ask::Offer { .. } => Ok(()),
                    Ask::Watch { sources, reply } if watch_goes_on_wire(seat) => {
                        let epoch = next_watch_epoch(seat);
                        let reference = refs.to_string();
                        pending.push(Pending {
                            reference: reference.clone(),
                            asked: Asked::Watch { sources: sources.clone(), epoch },
                            until: Instant::now() + timing.answer,
                            reply: Some(reply),
                        });
                        wire.send(build_watch_frame(&reference, &seat.video_mids, &sources).to_string())
                    }
                    Ask::Watch { sources, reply } if watch_stays_local(seat) => {
                        // One video slot: `call.watch` is not this server's subscription. The list
                        // still reaches mediad, and ok lets the shell keep it. Refusing would
                        // restore the empty list and leave that ask retrying.
                        let epoch = next_watch_epoch(seat);
                        keep_watch(ctx, seat, &sources, epoch);
                        let _ = reply.send(Ok(()));
                        Ok(())
                    }
                    Ask::Watch { reply, .. } => {
                        // The shell already asked. Ok would leave that list stuck with nothing sent.
                        restore_watch(ctx, seat);
                        let _ = reply.send(Err(Refusal::Refused(WATCH_UNREADY.to_owned())));
                        Ok(())
                    },
                    Ask::Moderate {
                        room_id,
                        user_id,
                        server_muted,
                        server_deafened,
                        reply,
                    } => {
                        let reference = refs.to_string();
                        pending.push(Pending {
                            reference: reference.clone(),
                            asked: Asked::Moderate,
                            until: Instant::now() + timing.answer,
                            reply: Some(reply),
                        });
                        let mut frame = json!({"type": "call.moderate", "ref": reference, "room_id": room_id, "user_id": user_id});
                        if let Some(muted) = server_muted {
                            frame["server_muted"] = json!(muted);
                        }
                        if let Some(deafened) = server_deafened {
                            frame["server_deafened"] = json!(deafened);
                        }
                        wire.send(frame.to_string())
                    }
                    Ask::Move {
                        user_id,
                        room_id,
                        reply,
                    } => {
                        let reference = refs.to_string();
                        pending.push(Pending {
                            reference: reference.clone(),
                            asked: Asked::Moderate,
                            until: Instant::now() + timing.answer,
                            reply: Some(reply),
                        });
                        wire.send(json!({"type": "call.move", "ref": reference, "user_id": user_id, "room_id": room_id}).to_string())
                    }
                    Ask::CallQuality { video } if seat.call_id.is_some() => {
                        let reference = refs.to_string();
                        wire.send(json!({"type": "call.quality", "ref": reference, "video": video}).to_string())
                    }
                    Ask::CallQuality { .. } => Ok(()),
                    Ask::ShareEnd { room_id, reply } => {
                        let reference = refs.to_string();
                        pending.push(Pending {
                            reference: reference.clone(),
                            asked: Asked::Moderate,
                            until: Instant::now() + timing.answer,
                            reply: Some(reply),
                        });
                        wire.send(json!({"type": "call.share_end", "ref": reference, "room_id": room_id}).to_string())
                    }
                    Ask::Kick {
                        room_id,
                        user_id,
                        reply,
                    } => {
                        let reference = refs.to_string();
                        pending.push(Pending {
                            reference: reference.clone(),
                            asked: Asked::Kick,
                            until: Instant::now() + timing.answer,
                            reply: Some(reply),
                        });
                        wire.send(json!({"type": "call.kick", "ref": reference, "room_id": room_id, "user_id": user_id}).to_string())
                    }
                    Ask::GroupStart { group_id, from_direct, reply } => {
                        seat.starting = Some(group_id.clone());
                        ask_group_start(wire, pending, refs, group_id, from_direct, reply, timing)
                    }
                    Ask::GroupJoin { group_id, reply } => {
                        ensure_group(seat, &group_id, "", "");
                        if let Some(group) = seat.groups.get_mut(&group_id) {
                            group.joining = true;
                        }
                        if live.seats_only() {
                            ask_group_join(wire, pending, refs, group_id, None, Some(reply), timing)
                        } else {
                            match offer_group(ctx, saved, seat, &group_id) {
                                Ok(sdp) => {
                                    let sent = ask_group_join(wire, pending, refs, group_id.clone(), Some(sdp), Some(reply), timing);
                                    ctx.tiny_room(&group_id, DIRECT_CALL_KBPS, false);
                                    ctx.tiny_video_allowed(&group_id, true);
                                    sent
                                }
                                Err(words) => {
                                    if let Some(group) = seat.groups.get_mut(&group_id) {
                                        group.joining = false;
                                    }
                                    let _ = reply.send(Err(Refusal::Refused(words.clone())));
                                    ctx.call_over(&group_id);
                                    Ok(())
                                }
                            }
                        }
                    }
                    Ask::GroupLeave { group_id } => send_group_leave(ctx, wire, pending, refs, seat, &group_id, timing),
                    Ask::GroupRing { group_id, people, reply } => {
                        let people = expand_ring(saved, seat, &group_id, people);
                        ask_group_people(wire, pending, refs, seat, group_id, people, true, reply, timing)
                    }
                    Ask::GroupUnring { group_id, people, reply } => {
                        let people = expand_ring(saved, seat, &group_id, people);
                        ask_group_people(wire, pending, refs, seat, group_id, people, false, reply, timing)
                    }
                    Ask::Look => Ok(()),
                    Ask::Resume => {
                        resume_media(ctx, seat, pending);
                        doubted = true;
                        next_ping = Instant::now();
                        Ok(())
                    }
                    Ask::Settled => {
                        settled(seat);
                        Ok(())
                    }
                    Ask::Type { conversation_id } => wire.send(
                        json!({"type": "typing", "conversation_id": conversation_id}).to_string(),
                    ),
                    Ask::SetPresence { presence, status, clear_at, reply } => {
                        // The server clears a text the frame leaves out. A change of state alone
                        // keeps the text the person has.
                        let status = status.unwrap_or_else(|| seat.my_status.clone());
                        let frame = presence_set_frame(presence, Some(&status), clear_at);
                        match wire.send(frame.to_string()) {
                            Ok(()) => {
                                seat.my_status = status;
                                let _ = reply.send(Ok(()));
                                Ok(())
                            }
                            Err(err) => {
                                let _ = reply.send(Err(Refusal::Refused(LOST.to_owned())));
                                Err(err)
                            }
                        }
                    }
                };
                if let Err(err) = sent {
                    return End::Dropped(err.to_string());
                }
            }
        }
        live.remember_direct(seat);
        let now = Instant::now();
        let (late, waiting): (Vec<Pending>, Vec<Pending>) = std::mem::take(pending)
            .into_iter()
            .partition(|pending| pending.until <= now);
        *pending = waiting;
        for late in late {
            if let Asked::Join(id, _, Some(intent)) = &late.asked {
                if ctx.hub.calls.call_intent(&ctx.key(id)) != Some(*intent) { continue; }
            }
            if let Asked::Offer(id) = &late.asked {
                finish_video_offer(ctx, seat, id, Err(NO_ANSWER));
            }
            if let Asked::Watch { .. } = &late.asked {
                restore_watch(ctx, seat);
            }
            if let Asked::Join(room, media, _) = &late.asked {
                seat.rejoining = false;
                if *media {
                    if late.reply.is_some() {
                        ctx.call_over(room);
                    } else {
                        // A half-dead socket, most likely. The swap this rejoin would have made
                        // never came, so no echo of it will either.
                        seat.echo = false;
                        if !spend_resume(seat) {
                            ctx.call_failed(room, CallFailure::Lost, DROPPED);
                            showed(ctx, seat, room);
                        }
                    }
                }
            }
            if let Some(reply) = late.reply {
                let _ = reply.send(Err(Refusal::Refused(NO_ANSWER.to_owned())));
            }
        }
        // After asks, so a hang-up in this wake leaves before a due resume joins again.
        if seat.resume_at.is_some_and(|at| Instant::now() >= at) {
            seat.resume_at = None;
            if let Some(room) = seat.wanted.clone() {
                if ctx.in_call(&room) && !seat.rejoining && seat.recover.is_none() {
                    refs += 1;
                    tracing::warn!("chatd: Tiny server: media dropped; joining again");
                    if let Err(err) =
                        rejoin_with(ctx, saved, live, seat, wire, pending, refs, room, timing)
                    {
                        return End::Dropped(err.to_string());
                    }
                }
            }
        }
        if owed.is_some_and(|by| now >= by) {
            return End::Dropped("the server stopped answering".to_owned());
        }
        // A seat taken since the last ping brings the next one forward.
        let every = if seat.wanted.is_some() {
            timing.call_ping
        } else {
            timing.ping
        };
        next_ping = next_ping.min(pinged + every);
        if now >= next_ping {
            if let Err(err) = wire.send(json!({"type": "ping"}).to_string()) {
                return End::Dropped(err.to_string());
            }
            live.note(Did::Pinged {
                due: next_ping,
                sent: now,
            });
            let by = now
                + if std::mem::take(&mut doubted) {
                    timing.doubt
                } else {
                    timing.pong
                };
            owed = Some(owed.map_or(by, |at| at.min(by)));
            pinged = now;
            next_ping = now + every;
        }
        let mut until = pending
            .iter()
            .map(|pending| pending.until)
            .fold(next_ping, Instant::min);
        if let Some(by) = owed {
            until = until.min(by);
        }
        if let Some(at) = seat.resume_at {
            until = until.min(at);
        }
        wire.wait(wake, until);
        live.wake.drain();
    }
}

/// Our mute, deafen and priority, in a call with audio. `priority` goes only while held, so an
/// older server never sees the field.
fn state(wire: &mut Wire, pending: &mut Vec<Pending>, refs: u64, seat: &Seat, timing: &Timing) -> io::Result<()> {
    if seat.call_id.is_none() {
        return Ok(());
    }
    let reference = refs.to_string();
    pending.push(Pending { reference: reference.clone(), asked: Asked::State, until: Instant::now() + timing.answer, reply: None });
    let mut frame = json!({"type": "call.state", "ref": reference, "muted": seat.muted, "deafened": seat.deafened});
    if seat.priority {
        frame["priority"] = json!(true);
    }
    wire.send(frame.to_string())
}

/// The server moved us to `room` (`call.moved`): join it with no confirmation. A call with
/// audio goes along, with its mediad, devices, mute and deafen, and a fresh offer.
#[allow(clippy::too_many_arguments)]
fn move_with(ctx: &Context, saved: &Saved, live: &Live, seat: &mut Seat, wire: &mut Wire, pending: &mut Vec<Pending>, refs: u64, room: String, timing: &Timing) -> io::Result<()> {
    let from = seat.last.clone().or_else(|| seat.wanted.clone());
    seat.call_id = None;
    drop_watch(seat);
    seat.speaking.clear();
    if live.seats_only() {
        seat.wanted = Some(room.clone());
        return ask_join(wire, pending, refs, room, None, None, timing);
    }
    let carried = from.as_deref().is_some_and(|from| from == room || ctx.tiny_moved(from, &room));
    if !carried {
        // No call of ours was in that room here: there is nothing to carry.
        seat.wanted = None;
        return Ok(());
    }
    seat.wanted = Some(room.clone());
    match offer(ctx, saved, seat, &room) {
        Ok(sdp) => {
            note_rejoin(ctx, seat, &room);
            send_then_room(ctx, saved, seat, wire, pending, refs, room, sdp, None, timing)
        }
        Err(words) => {
            seat.wanted = None;
            ctx.call_failed(&room, CallFailure::Lost, &words);
            tell(ctx, seat, &room);
            Ok(())
        }
    }
}

/// The offer, and whether it comes with end-to-end encryption.
type Offered = (String, bool);

/// The version of the server's `call.e2ee` mediad speaks.
const E2EE_VERSION: u16 = 1;

#[allow(clippy::too_many_arguments)]
fn ask_join(wire: &mut Wire, pending: &mut Vec<Pending>, refs: u64, room_id: String, sdp: Option<Offered>, reply: Option<Reply<()>>, timing: &Timing) -> io::Result<()> {
    let reference = refs.to_string();
    let mut frame = json!({"type": "call.join", "ref": reference, "room_id": room_id});
    let media = sdp.is_some();
    if let Some((sdp, e2ee)) = sdp {
        frame["sdp"] = json!(sdp);
        // An older server ignores the field; a newer one says after its answer what the call is.
        if e2ee {
            frame["e2ee"] = json!(E2EE_VERSION);
        }
    }
    pending.push(Pending { reference, asked: Asked::Join(room_id, media, None), until: Instant::now() + timing.answer, reply });
    wire.send(frame.to_string())
}

/// Said when a call that must be end to end is on a server that does not offer it.
const INCOGNITO_CANNOT_ENCRYPT: &str =
    "This is an Incognito server, whose calls are always end-to-end encrypted, but it didn't offer encryption. tinyclient won't join it unencrypted.";
const ROOM_CANNOT_ENCRYPT: &str = "This room only takes end-to-end encrypted calls, but the server didn't offer encryption. tinyclient won't join it unencrypted.";

/// Whether a call on `host` in a room that requires it (`room_required`) may never carry on
/// unencrypted, and, when the server does not offer encryption at all (`!offered`), why it is
/// not joined. An Incognito host promises end-to-end encrypted calls, so its own `off`, or its
/// lack of `e2ee_calls`, is never taken at its word.
fn must_encrypt(host: &str, room_required: bool, offered: bool) -> Result<bool, &'static str> {
    let required = protocol::incognito_host(host) || room_required;
    match (required, offered) {
        (true, false) if protocol::incognito_host(host) => Err(INCOGNITO_CANNOT_ENCRYPT),
        (true, false) => Err(ROOM_CANNOT_ENCRYPT),
        _ => Ok(required),
    }
}

/// mediad's offer for a room, with mediad started for it, then what the room asks of the call.
/// On a server that encrypts calls end to end, the offer says so, with the room that names the
/// group and where this account keeps its identity key; mediad then hears who is in the call.
/// On an Incognito host, or in a room that requires it, the offer is `required`: the server
/// turning encryption off blocks the call for good, and a server that offers none is not joined.
fn server_host(saved: &Saved) -> String {
    tungstenite::http::Uri::try_from(saved.base_url.as_str())
        .ok()
        .and_then(|uri| {
            uri.host()
                .map(|host| host.trim_matches(['[', ']']).to_owned())
        })
        .unwrap_or_default()
}

/// Maximum concurrent receive video slots this device will ask for (desktop: 5, phone: 3).
fn local_video_budget() -> u8 {
    if cfg!(any(target_os = "android", target_os = "ios")) { 3 } else { 5 }
}

/// Extracts `a=mid:<mid>` values for every `a=recvonly` `m=video` section in an SDP offer, in order.
fn parse_offer_video_mids(sdp: &str) -> Vec<String> {
    let mut mids = Vec::new();
    let mut in_video = false;
    let mut recvonly = false;
    let mut cur_mid: Option<String> = None;
    let flush = |in_video: bool, recvonly: bool, cur_mid: &mut Option<String>, mids: &mut Vec<String>| {
        if in_video && recvonly {
            if let Some(mid) = cur_mid.take() {
                mids.push(mid);
            }
        } else {
            *cur_mid = None;
        }
    };
    for raw in sdp.lines() {
        let line = raw.trim_end_matches('\r');
        if let Some(rest) = line.strip_prefix("m=") {
            flush(in_video, recvonly, &mut cur_mid, &mut mids);
            in_video = rest.starts_with("video ");
            recvonly = false;
        } else if in_video {
            if line == "a=recvonly" {
                recvonly = true;
            } else if let Some(mid) = line.strip_prefix("a=mid:") {
                if !mid.is_empty() {
                    cur_mid = Some(mid.to_owned());
                }
            }
        }
    }
    flush(in_video, recvonly, &mut cur_mid, &mut mids);
    mids
}

/// Builds a `call.watch` JSON frame matching tinyserver's PR #84 protocol:
/// `Large` maps to `"high"` on slot 0, `Small` maps to `"low"` on subsequent slots.
fn build_watch_frame(reference: &str, mids: &[String], sources: &[protocol::WatchSource]) -> Value {
    let mut ordered: Vec<&protocol::WatchSource> = sources
        .iter()
        .filter(|s| !s.user_id.is_empty() && s.size == protocol::WatchSize::Large)
        .collect();
    ordered.extend(
        sources
            .iter()
            .filter(|s| !s.user_id.is_empty() && s.size == protocol::WatchSize::Small),
    );
    let entries: Vec<Value> = mids
        .iter()
        .zip(ordered.into_iter())
        .map(|(mid, src)| {
            let kind = match src.kind {
                PictureKind::Share => "share",
                PictureKind::Camera => "camera",
            };
            let max = match src.size {
                protocol::WatchSize::Large => "high",
                protocol::WatchSize::Small => "low",
            };
            json!({
                "mid": mid,
                "user_id": src.user_id,
                "kind": kind,
                "max": max,
            })
        })
        .collect();
    json!({
        "type": "call.watch",
        "ref": reference,
        "video": entries,
    })
}

fn offer(ctx: &Context, saved: &Saved, seat: &mut Seat, room: &str) -> Result<Offered, String> {
    let host = server_host(saved);
    let required = must_encrypt(
        &host,
        super::manage::room_e2ee_required(saved, room),
        seat.e2ee,
    )?;
    let identity = || {
        crate::verified::identity_path(&ctx.account)
            .to_string_lossy()
            .into_owned()
    };
    let e2ee = seat.e2ee.then(|| TinyE2ee {
        room_id: room.to_owned(),
        identity: identity(),
        required,
    });
    let offered = e2ee.is_some();
    let offer = TinyOffer {
        user_id: seat.me.clone(),
        host,
        slots: ROOM_CAP - 1,
        muted: false,
        deafened: false,
        e2ee,
        video_slots: seat.video_slots,
    };
    let sdp = ctx.tiny_offer(room, offer)?;
    seat.video_mids = parse_offer_video_mids(&sdp);
    Ok((sdp, offered))
}

/// What follows mediad's offer. The room's bitrate and push-to-talk wait on mediad, so
/// `call.join` goes out first.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum AfterOffer {
    Join,
    Room,
}

pub(crate) fn after_offer() -> [AfterOffer; 2] {
    [AfterOffer::Join, AfterOffer::Room]
}

/// Sends `call.join`, then applies the room, in `after_offer`'s order.
fn send_then_room(
    ctx: &Context,
    saved: &Saved,
    seat: &mut Seat,
    wire: &mut Wire,
    pending: &mut Vec<Pending>,
    refs: u64,
    room_id: String,
    sdp: Offered,
    mut reply: Option<Reply<()>>,
    timing: &Timing,
) -> io::Result<()> {
    for step in after_offer() {
        match step {
            AfterOffer::Join => ask_join(wire, pending, refs, room_id.clone(), Some(sdp.clone()), reply.take(), timing)?,
            AfterOffer::Room => apply_room(ctx, saved, seat, &room_id),
        }
    }
    Ok(())
}

/// The room's bitrate, push-to-talk, video flag, and roster. These wait on mediad.
fn apply_room(ctx: &Context, saved: &Saved, seat: &mut Seat, room: &str) {
    let (kbps, push_to_talk) = super::manage::room_audio(saved, room);
    ctx.tiny_room(room, kbps, push_to_talk);
    ctx.tiny_video_allowed(room, super::manage::room_video_enabled(saved, room));
    seat.rostered.clear();
    roster(ctx, seat, room);
}

/// The room to take again after `ready`, when the user's seat went with the old socket.
fn rejoin(seat: &Seat) -> Option<String> {
    let room = seat.wanted.clone()?;
    // A direct call's shell id is not a room. Joining it again is `join_direct`, not `call.join` of a room.
    if seat.direct.as_ref().is_some_and(|direct| direct.direct_id == room) || seat.groups.contains_key(&room) {
        return None;
    }
    let seated = seat
        .calls
        .values()
        .any(|people| people.iter().any(|who| who.user == seat.me));
    (!seated).then_some(room)
}

/// Takes the seat again. With audio, only while chatd still holds the call, and with a fresh
/// offer: the old media session went with the server.
#[allow(clippy::too_many_arguments)]
fn rejoin_with(
    ctx: &Context,
    saved: &Saved,
    live: &Live,
    seat: &mut Seat,
    wire: &mut Wire,
    pending: &mut Vec<Pending>,
    refs: u64,
    room: String,
    timing: &Timing,
) -> io::Result<()> {
    if seat.groups.contains_key(&room) {
        if let Some(group) = seat.groups.get_mut(&room) {
            group.joining = false;
        }
        return join_group_now(ctx, saved, live, seat, wire, pending, refs, &room, timing);
    }
    if seat
        .direct
        .as_ref()
        .is_some_and(|direct| direct.direct_id == room)
    {
        if let Some(direct) = seat.direct.as_mut() {
            direct.joining = false;
        }
        return join_direct(ctx, saved, live, seat, wire, pending, refs, timing);
    }
    if live.seats_only() {
        return ask_join(wire, pending, refs, room, None, None, timing);
    }
    if !ctx.in_call(&room) {
        seat.wanted = None;
        return Ok(());
    }
    match offer(ctx, saved, seat, &room) {
        Ok(sdp) => {
            note_rejoin(ctx, seat, &room);
            send_then_room(ctx, saved, seat, wire, pending, refs, room, sdp, None, timing)
        }
        Err(words) => {
            seat.wanted = None;
            ctx.call_failed(&room, CallFailure::Lost, &words);
            tell(ctx, seat, &room);
            Ok(())
        }
    }
}

/// `ready` lists our seat, so working media is left alone. What the socket could not carry while
/// it was down is settled here: a call hung up meanwhile leaves the seat the server kept for it,
/// and a call whose media went meanwhile (mediad says so once, and that word was refused, or the
/// join it started went with the socket) is resumed now.
fn seat_kept(
    ctx: &Context,
    saved: &Saved,
    live: &Live,
    seat: &mut Seat,
    wire: &mut Wire,
    pending: &mut Vec<Pending>,
    refs: u64,
    timing: &Timing,
) -> io::Result<()> {
    let Some(room) = seat.wanted.clone().filter(|_| !live.seats_only()) else {
        return Ok(());
    };
    // A direct message is not a room. The seat is taken again with `call.join` of `direct_id`
    // only while this process still holds the call. A restart does not.
    if seat
        .direct
        .as_ref()
        .is_some_and(|direct| direct.direct_id == room)
    {
        if !ctx.in_call(&room) {
            let ring = seat.direct.as_ref().unwrap().ring_id.clone();
            return send_direct_leave(wire, pending, refs, &room, &ring, timing);
        }
        let seated = seat
            .direct
            .as_ref()
            .is_some_and(|direct| direct.people.iter().any(|who| who.user == seat.me));
        if !seated {
            if let Some(direct) = seat.direct.as_mut() {
                direct.joining = false;
            }
            return join_direct(ctx, saved, live, seat, wire, pending, refs, timing);
        }
        if call_is_down(ctx, &room) {
            resume_media(ctx, seat, pending);
        }
        return Ok(());
    }
    if seat.groups.contains_key(&room) {
        if !ctx.in_call(&room) {
            return send_group_leave(ctx, wire, pending, refs, seat, &room, timing);
        }
        let seated = seat.groups.get(&room).is_some_and(|group| group.seated);
        if !seated {
            if let Some(group) = seat.groups.get_mut(&room) {
                group.joining = false;
            }
            return join_group_now(ctx, saved, live, seat, wire, pending, refs, &room, timing);
        }
        return Ok(());
    }
    if !ctx.in_call(&room) {
        let reference = refs.to_string();
        pending.push(Pending {
            reference: reference.clone(),
            asked: Asked::Leave,
            until: Instant::now() + timing.answer,
            reply: None,
        });
        return wire.send(json!({"type": "call.leave", "ref": reference}).to_string());
    }
    if call_is_down(ctx, &room) {
        resume_media(ctx, seat, pending);
    }
    Ok(())
}

fn seated_in(seat: &Seat, room: &str) -> bool {
    seat.calls.get(room).is_some_and(|people| people.iter().any(|who| who.user == seat.me))
}

#[derive(Deserialize)]
struct PresenceEntry {
    user_id: String,
    #[serde(default, deserialize_with = "protocol::text_or_null")]
    state: String,
    #[serde(default, deserialize_with = "protocol::text_or_null")]
    text: String,
}

fn presence_from_str(state: &str) -> Presence {
    match state {
        "online" => Presence::Online,
        "idle" => Presence::Idle,
        "dnd" | "busy" => Presence::Dnd,
        "offline" | "invisible" => Presence::Offline,
        _ => Presence::Online,
    }
}

fn presence_to_str(presence: Presence) -> &'static str {
    match presence {
        Presence::Online | Presence::Unknown => "online",
        Presence::Idle => "idle",
        Presence::Dnd | Presence::Busy => "dnd",
        // The server's word for "show me as away from here". It knows no `invisible`.
        Presence::Offline => "offline",
    }
}

/// Build the `presence.set` live frame. The server takes every frame as both the state and the
/// text: one with no `"text"`, or an empty one, clears the text.
pub(crate) fn presence_set_frame(presence: Presence, status: Option<&str>, clear_at: Option<i64>) -> Value {
    let mut map = serde_json::Map::new();
    map.insert("type".to_owned(), Value::String("presence.set".to_owned()));
    map.insert("state".to_owned(), Value::String(presence_to_str(presence).to_owned()));
    if let Some(text) = status {
        map.insert("text".to_owned(), Value::String(text.to_owned()));
    }
    if let Some(ts) = clear_at {
        map.insert("clear_at".to_owned(), json!(ts));
    }
    Value::Object(map)
}

/// Parse a `presence` live frame, supporting both `state` + `text` (newer servers) and
/// `online: bool` (older servers).
pub(crate) fn parse_presence_frame(frame: &Value) -> Option<(&str, Presence, &str)> {
    let user = text(frame, "user_id")?;
    let state = text(frame, "state");
    let online = frame.get("online").and_then(Value::as_bool);
    // `online` is whether a socket of theirs is open. The frame that says they left still names
    // the state they had set, so it is read first.
    let presence = match (state, online) {
        (_, Some(false)) => Presence::Offline,
        (Some(s), _) if !s.is_empty() => presence_from_str(s),
        (_, Some(true)) => Presence::Online,
        _ => return None,
    };
    let status = text(frame, "text").unwrap_or("");
    Some((user, presence, status))
}

#[derive(Deserialize)]
struct ReadyFrame {
    seq: i64,
    #[serde(default)]
    me: MeFrame,
    #[serde(default, deserialize_with = "protocol::or_default")]
    online: Vec<String>,
    /// Rich presence entries (`user_id`, `state`, `text`) from servers with `presence_status`.
    #[serde(default, deserialize_with = "protocol::or_default")]
    presence: Vec<PresenceEntry>,
    /// Read row by row (`calls_of`): one call this client cannot read leaves the others.
    #[serde(default)]
    calls: Value,
    /// A direct ring this person is in. Not a room, and it does not start mediad.
    #[serde(default)]
    ring: Option<RingReady>,
    /// The direct call this person is seated in. Kept out of `calls`.
    #[serde(default)]
    direct_call: Option<DirectReady>,
    /// Group calls this person can see. Read row by row: one bad entry leaves the others, and a
    /// value that is not a list leaves the socket's own record alone.
    #[serde(default)]
    group_calls: Value,
}

#[derive(Deserialize)]
struct RingReady {
    direct_id: String,
    ring_id: String,
    caller_id: String,
    callee_id: String,
    #[serde(default)]
    accepted: bool,
}

#[derive(Deserialize)]
struct DirectReady {
    direct_id: String,
    ring_id: String,
    #[serde(default)]
    participants: Value,
}

#[derive(Deserialize, Default)]
struct MeFrame {
    #[serde(default, deserialize_with = "protocol::text_or_null")]
    role: String,
}

#[derive(Deserialize)]
struct CallFrame {
    room_id: String,
    #[serde(default)]
    participants: Value,
}

#[derive(Deserialize)]
struct ParticipantFrame {
    user_id: String,
    #[serde(default, deserialize_with = "protocol::or_default")]
    muted: bool,
    #[serde(default, deserialize_with = "protocol::or_default")]
    deafened: bool,
    #[serde(default, deserialize_with = "protocol::or_default")]
    server_muted: bool,
    #[serde(default, deserialize_with = "protocol::or_default")]
    server_deafened: bool,
    #[serde(default, deserialize_with = "protocol::or_default")]
    suppressed: bool,
    #[serde(default, deserialize_with = "protocol::or_default")]
    priority: bool,
    #[serde(default, deserialize_with = "protocol::or_default")]
    camera: bool,
    #[serde(default, deserialize_with = "protocol::or_default")]
    sharing: bool,
}

fn text<'a>(frame: &'a Value, field: &str) -> Option<&'a str> {
    frame.get(field).and_then(Value::as_str)
}

/// One frame from the server. `Some` ends the connection.
fn heard_frame(
    ctx: &Context,
    saved: &Saved,
    live: &Live,
    seat: &mut Seat,
    pending: &mut Vec<Pending>,
    ready: &mut bool,
    frame: &Value,
) -> Option<End> {
    let kind = text(frame, "type").unwrap_or("");
    if kind.starts_with("call.group.") {
        hear_group(ctx, seat, kind, frame);
        return None;
    }
    if text(frame, "room_id").is_some_and(|room| room.starts_with("g:")) {
        hear_group_media(ctx, seat, kind, frame);
        return None;
    }
    if let Some(ring) = text(frame, "room_id").and_then(|room| room.strip_prefix("d:")) {
        if seat.direct.as_ref().is_none_or(|direct| direct.ring_id != ring
            || text(frame, "direct_id").is_some_and(|id| id != direct.direct_id)) {
            return None;
        }
    }
    match kind {
        "ready" => {
            let Ok(heard) = serde_json::from_value::<ReadyFrame>(frame.clone()) else {
                return Some(End::Dropped(
                    "the server's ready could not be read".to_owned(),
                ));
            };
            ready_heard(ctx, saved, live, seat, heard);
            *ready = true;
            live.connected(true);
            super::e2ee::set_ws_connected(saved, true);
            ctx.link(Link::Connected);
            // The server answers again: a device that could not enrol at launch tries now, off
            // this thread, and rereads what it showed as undecryptable.
            let (ctx2, saved2) = (ctx.clone(), saved.clone());
            let _ = std::thread::Builder::new().name("tiny-e2ee-retry".into()).spawn(move || {
                if super::e2ee::retry_failed(&saved2) {
                    tracing::info!("chatd: Tiny e2ee: enrolled after the server came back");
                    super::messages::refresh(&ctx2, &saved2);
                }
            });
        }
        "resync" => return Some(End::Resync),
        "pong" => {}
        "presence" => {
            if let Some((user, presence, status)) = parse_presence_frame(frame) {
                if user == seat.me {
                    seat.my_status = status.to_owned();
                }
                ctx.presence(user, presence, status, true);
            }
        }
        "call.joined" => {
            if let (Some(room), Some(user)) = (text(frame, "room_id"), text(frame, "user_id")) {
                if let Some(direct_id) = direct_key(seat, room, frame) {
                    direct_seated(ctx, seat, &direct_id, user, frame);
                } else {
                    seated(ctx, seat, room, user, frame);
                    duck(ctx, seat, room);
                }
            }
        }
        // Whatever the reason, `media_timeout` and `media_lost` among them.
        "call.left" => {
            if let (Some(room), Some(user)) = (text(frame, "room_id"), text(frame, "user_id")) {
                if let Some(direct_id) = direct_key(seat, room, frame) {
                    let reason = text(frame, "reason").unwrap_or("");
                    if user == seat.me {
                        left(ctx, seat, &direct_id, reason);
                    }
                    // A move into a group call must keep this seat until `call.group.started` retargets it.
                    if !(user == seat.me && reason == "moved") {
                        direct_unseated(ctx, seat, &direct_id, user);
                    }
                } else {
                    // `left` first, while this is still our seat: a media blip, or a resume already
                    // underway, can keep it. `unseated` then drops us from the room.
                    if user == seat.me {
                        left(ctx, seat, room, text(frame, "reason").unwrap_or(""));
                    }
                    unseated(ctx, seat, room, user);
                    duck(ctx, seat, room);
                }
            }
        }
        // A moderator moved us. Joining the new room needs the socket, so it happens once this
        // frame is read (`move_with`).
        "call.moved" => {
            if let Some(room) = text(frame, "room_id").filter(|room| !room.is_empty()) {
                seat.move_to = Some(room.to_owned());
            }
        }
        "call.answer" => answered(ctx, seat, pending, frame, true),
        // The room's end-to-end encryption, for mediad alone: str0m's keys and the group's
        // never leave it. Only for the seat that has media, in the order it came.
        "call.e2ee" => {
            if let (true, Some(room)) = (seat.call_id.is_some(), seat.wanted.clone()) {
                ctx.tell_media(
                    &room,
                    MediaRequest::TinyE2ee {
                        frame: frame.to_string(),
                    },
                );
            }
        }
        "call.slots" => {
            let current =
                seat.call_id.is_some() && text(frame, "call_id") == seat.call_id.as_deref();
            if let (true, Some(room)) = (current, seat.wanted.clone()) {
                let audio = frame
                    .get("audio")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .take(SEATS);
                let audio = audio.filter_map(|slot| {
                    Some(TinySlot {
                        mid: text(slot, "mid")?.to_owned(),
                        user_id: text(slot, "user_id")?.to_owned(),
                    })
                });
                ctx.tiny_slots(&room, audio.collect());
                let parse_pic = |video: &Value| -> Option<TinyPicture> {
                    Some(TinyPicture {
                        mid: text(video, "mid")?.to_owned(),
                        user_id: text(video, "user_id")?.to_owned(),
                        kind: if text(video, "kind") == Some("share") {
                            PictureKind::Share
                        } else {
                            PictureKind::Camera
                        },
                    })
                };
                if let Some(videos) = frame.get("videos").and_then(Value::as_array) {
                    let pictures: Vec<TinyPicture> = videos.iter().take(16).filter_map(parse_pic).collect();
                    ctx.tell_media(&room, MediaRequest::TinyPictures { pictures });
                } else {
                    let video = frame.get("video").filter(|video| !video.is_null());
                    let picture = video.and_then(parse_pic);
                    ctx.tell_media(&room, MediaRequest::TinyPicture { picture });
                }
            }
        }
        "call.speaking" => {
            if let Some(room) = text(frame, "room_id") {
                let users = frame
                    .get("user_ids")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .take(SEATS);
                seat.speaking = users.map(str::to_owned).collect();
                if let Some(direct_id) = direct_key(seat, room, frame) {
                    tell_direct(ctx, seat, &direct_id);
                } else {
                    tell(ctx, seat, room);
                }
            }
        }
        "call.share_viewers" => {
            if let Some(room) = text(frame, "room_id") {
                let target = direct_key(seat, room, frame)
                    .or_else(|| text(frame, "group_id").map(str::to_owned))
                    .unwrap_or_else(|| room.to_owned());
                let viewers: Vec<Participant> = frame
                    .get("user_ids")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .take(SEATS)
                    .map(|id| {
                        let name = seat
                            .names
                            .get(id)
                            .filter(|n| !n.is_empty())
                            .cloned()
                            .unwrap_or_else(|| "Someone".to_owned());
                        Participant {
                            id: id.to_owned(),
                            name,
                            ..Participant::default()
                        }
                    })
                    .collect();
                ctx.set_viewers(&target, viewers);
            }
        }
        "call.ringing" => hear_ring(ctx, seat, frame),
        "call.accepted" => hear_accepted(ctx, seat, frame),
        "call.declined" => hear_declined(ctx, seat, frame),
        "call.cancelled" => hear_cancelled(ctx, seat, frame),
        "call.missed" => hear_missed(ctx, seat, frame),
        "call.busy" => hear_busy(ctx, seat, frame),
        "call.state" => {
            if let (Some(room), Some(user)) = (text(frame, "room_id"), text(frame, "user_id")) {
                if let Some(direct_id) = direct_key(seat, room, frame) {
                    direct_state(ctx, seat, &direct_id, user, frame);
                } else if let Some(who) = seat
                    .calls
                    .get_mut(room)
                    .and_then(|people| people.iter_mut().find(|who| who.user == user))
                {
                    let before = who.clone();
                    who.heard(frame);
                    let reread = who.reread(&before);
                    if user == seat.me && before.sharing && !who.sharing {
                        ctx.set_viewers(room, Vec::new());
                        ctx.tell_media(room, stop_share());
                    }
                    if user == seat.me && before.camera && !who.camera {
                        ctx.tell_media(room, MediaRequest::Camera { on: false });
                    }
                    tell(ctx, seat, room);
                    duck(ctx, seat, room);
                    if reread {
                        ctx.community_changed();
                    }
                }
            }
        }
        "ok" | "error" => answered(ctx, seat, pending, frame, kind == "ok"),
        "typing" => {
            let user = text(frame, "user_id").unwrap_or("");
            let named =
                text(frame, "display_name").or_else(|| seat.names.get(user).map(String::as_str));
            super::messages::heard_typing(ctx, named, frame);
        }
        // A device transfer signed another device of this person in. Durable or not, the same.
        "session.handoff_added" if frame.get("seq").is_none() => {
            tracing::info!("chatd: Tiny: a new device was signed in by a device transfer");
            ctx.community_changed();
        }
        _ if frame.get("seq").is_some() => durable(ctx, saved, seat, kind, frame),
        _ if super::messages::live_kind(kind) => {
            super::messages::on_live(ctx, saved, &seat.names, kind, frame);
            if kind.starts_with("channel.") {
                ctx.community_changed();
            }
        }
        // A type this client does not know yet, from a newer server.
        _ => {}
    }
    None
}

fn ready_heard(ctx: &Context, saved: &Saved, live: &Live, seat: &mut Seat, heard: ReadyFrame) {
    // Without `since` nothing was replayed: what REST says is the truth now.
    let fresh = seat.since.is_none();
    if fresh {
        live.set_media(super::media_of(&saved.base_url));
        let caps = super::manage::capabilities_of(saved);
        seat.e2ee = caps.has(protocol::TINY_FEATURE_E2EE_CALLS);
        seat.video_slots = caps.multi_video_slots().min(local_video_budget());
    }
    seat.since = Some(heard.seq);
    if heard.me.role != seat.role && matches!(heard.me.role.as_str(), "owner" | "admin" | "member")
    {
        seat.role = heard.me.role.clone();
        save_role(ctx, &seat.me, &seat.role);
    }
    if fresh || !seat.described {
        if let Ok(members) = members_of(saved) {
            let avatars = {
                let mut store = ctx.hub.store();
                super::manage::register_member_avatars(&mut store, &ctx.account, saved, &members)
            };
            let people: Vec<PersonRow> = members
                .iter()
                .take(NAMES)
                .filter(|member| super::safe_id(&member.user_id))
                .map(|member| PersonRow {
                    id: member.user_id.clone(),
                    name: member.display_name.clone(),
                    avatar: avatars.get(&member.user_id).map(|file| file.id.clone()),
                    ..PersonRow::default()
                })
                .collect();
            if !people.is_empty() {
                let _ = ctx.people(&people);
            }
            seat.names = members
                .iter()
                .take(NAMES)
                .map(|member| (member.user_id.clone(), member.display_name.clone()))
                .collect();
            if !seat.described {
                describe_self(ctx, saved);
                seat.described = true;
            }
        }
    }
    for user in heard.online.iter().take(NAMES) {
        ctx.presence(user, Presence::Online, "", true);
    }
    let mut me_listed = false;
    for entry in heard.presence.iter().take(NAMES) {
        if entry.user_id.is_empty() {
            continue;
        }
        if entry.user_id == seat.me {
            me_listed = true;
            seat.my_status = entry.text.clone();
        }
        let state = if entry.state.is_empty() { Presence::Online } else { presence_from_str(&entry.state) };
        ctx.presence(&entry.user_id, state, &entry.text, true);
    }
    // The server counts us online while this socket is up, but may not list us to ourselves.
    if !seat.me.is_empty() && !me_listed {
        ctx.presence(&seat.me, Presence::Online, "", true);
    }
    // Before `calls` is taken off the frame. A ring here does not start mediad.
    restore_direct(ctx, seat, &heard);
    restore_groups(ctx, seat, &heard.group_calls);
    let before: Vec<String> = seat.calls.keys().cloned().collect();
    let calls: Vec<CallFrame> = super::rows(heard.calls, "calls").unwrap_or_default();
    seat.calls = calls
        .into_iter()
        .take(ROOMS)
        .map(|call| {
            let people: Vec<ParticipantFrame> =
                super::rows(call.participants, "call seats").unwrap_or_default();
            let people = people.into_iter().take(SEATS).map(|who| Sitting {
                user: who.user_id,
                muted: who.muted,
                deafened: who.deafened,
                server_muted: who.server_muted,
                server_deafened: who.server_deafened,
                suppressed: who.suppressed,
                priority: who.priority,
                camera: who.camera,
                sharing: who.sharing,
            });
            (call.room_id, people.collect::<Vec<_>>())
        })
        .filter(|(room, people)| !people.is_empty() && !room.starts_with("d:") && !room.starts_with("g:"))
        .collect();
    super::manage::remember(saved, |known| known.seats.clear());
    // A room `ready` no longer lists is told as empty, or as ours alone while our call is up in
    // it: the seat is taken again below, and the page does not say nobody is here meanwhile.
    let mut told: Vec<&str> = before
        .iter()
        .map(String::as_str)
        .chain(seat.calls.keys().map(String::as_str))
        .chain(seat.wanted.as_deref())
        .collect();
    told.sort_unstable();
    told.dedup();
    for room in told {
        tell(ctx, seat, room);
    }
    let ours: Vec<String> = seat
        .calls
        .keys()
        .filter(|room| ctx.in_call(room))
        .cloned()
        .collect();
    for room in ours {
        duck(ctx, seat, &room);
    }
    // Who went offline while the socket was down is never told; the page reads it all again.
    ctx.community_changed();
    // A fresh ready has the member names already. Channels and directs are published from those,
    // without another members read: a resume is not fresh and reads nothing here. Skip the
    // duplicate publish burst when startup `messages::refresh` just ran for this account.
    if fresh {
        super::messages::publish_if_stale(ctx, saved, &seat.names);
    }
    // Both fresh ready and resume can follow a missed membership hint. UI list
    // refreshes also call publish, so catch-up belongs here rather than there.
    super::e2ee::resume(saved);
}

/// Who is in one room's call, with their names, as a voice channel's occupants. A call chatd
/// holds in that room gets everyone but us as its roster.
fn tell(ctx: &Context, seat: &Seat, room: &str) {
    let listed = seat.calls.get(room).map(Vec::as_slice).unwrap_or_default();
    // While a call of ours is up here, we stay seated on the page even when the server does not
    // list us for a moment: a `media_lost` the call is taking again, or a `ready` after a drop
    // whose rejoin has not been answered. The stage would otherwise say nobody is here under a
    // connected call. `seat.calls` stays the server's word, so the rejoin still sees no seat.
    let mine = (may_resume(ctx, room) && !listed.iter().any(|who| who.user == seat.me))
        .then(|| Sitting { muted: seat.muted, deafened: seat.deafened, priority: seat.priority, ..Sitting::new(&seat.me) });
    let people: Vec<Sitting> = listed.iter().cloned().chain(mine).collect();
    let name = |user: &str| {
        seat.names
            .get(user)
            .filter(|name| !name.is_empty())
            .cloned()
            .or_else(|| (user == seat.me && !seat.saved.display_name.is_empty()).then(|| seat.saved.display_name.clone()))
            .unwrap_or_else(|| "Someone".to_owned())
    };
    if ctx.in_call(room) {
        let others = people.iter().filter(|who| who.user != seat.me);
        let roster = others.map(|who| Participant {
            id: who.user.clone(),
            name: name(&who.user),
            avatar: None,
            speaking: false,
            muted: who.muted,
            deafened: who.deafened,
            server_muted: who.server_muted,
            server_deafened: who.server_deafened,
            suppressed: who.suppressed,
            priority: who.priority,
            camera: who.camera,
            sharing: who.sharing,
            ringing: false,
            ..Participant::default()
        });
        ctx.participants(room, roster.collect());
    }
    // The page reads each seat's moderation from here; the hub's occupants carry only mute.
    let flagged: Vec<TinySeat> = people
        .iter()
        .map(|who| TinySeat {
            user_id: who.user.clone(),
            muted: who.muted,
            deafened: who.deafened,
            speaking: seat.speaking.contains(&who.user),
            server_muted: who.server_muted,
            server_deafened: who.server_deafened,
            suppressed: who.suppressed,
            priority: who.priority,
            camera: who.camera,
            sharing: who.sharing,
        })
        .collect();
    super::manage::remember(&seat.saved, |known| {
        if flagged.is_empty() {
            known.seats.remove(room);
        } else {
            known.seats.insert(room.to_owned(), flagged);
        }
    });
    let occupants = people
        .iter()
        .map(|who| Occupant {
            person: ctx.key(&who.user),
            name: name(&who.user),
            avatar: None,
            muted: who.muted,
            deafened: who.deafened,
            server_muted: who.server_muted,
            server_deafened: who.server_deafened,
            suppressed: who.suppressed,
            streaming: who.sharing,
            camera: who.camera,
            speaking: seat.speaking.contains(&who.user),
            hand_raised: false,
            is_channel: false,
        })
        .collect();
    ctx.occupants(room, occupants, people.len() as u32);
}

/// Everyone in our room's call, us included, told to mediad when it changes: its MLS group
/// takes in only people the call has, and names its members by them.
fn roster(ctx: &Context, seat: &mut Seat, room: &str) {
    if !seat.e2ee || !ctx.in_call(room) {
        return;
    }
    let people: Vec<String> = people_of(seat, room)
        .iter()
        .map(|who| who.user.clone())
        .collect();
    if people != seat.rostered {
        seat.rostered = people.clone();
        ctx.tell_media(room, MediaRequest::TinyRoster { user_ids: people });
    }
}

/// Who in our room's call holds priority speech, told to mediad when it changes, so it ducks
/// everyone else while they talk.
fn duck(ctx: &Context, seat: &mut Seat, room: &str) {
    roster(ctx, seat, room);
    if !ctx.in_call(room) {
        return;
    }
    let holders: Vec<String> = people_of(seat, room)
        .iter()
        .filter(|who| who.priority && who.user != seat.me)
        .map(|who| who.user.clone())
        .collect();
    if holders != seat.ducking {
        seat.ducking = holders.clone();
        ctx.tell_media(room, MediaRequest::Priority { user_ids: holders });
    }
}

/// One seat a person: joining a room leaves any other.
fn seated(ctx: &Context, seat: &mut Seat, room: &str, user: &str, frame: &Value) {
    let left: Vec<String> = seat.calls.iter().filter(|(other, people)| other.as_str() != room && people.iter().any(|who| who.user == user)).map(|(other, _)| other.clone()).collect();
    for other in &left {
        unseat(seat, other, user);
        tell(ctx, seat, other);
    }
    if !seat.calls.contains_key(room) && seat.calls.len() >= ROOMS {
        return;
    }
    let people = seat.calls.entry(room.to_owned()).or_default();
    if !people.iter().any(|who| who.user == user) && people.len() < SEATS {
        let mut who = Sitting::new(user);
        who.heard(frame);
        people.push(who);
    }
    if user == seat.me {
        seat.wanted = Some(room.to_owned());
        seat.last = Some(room.to_owned());
    }
    tell(ctx, seat, room);
}

fn unseated(ctx: &Context, seat: &mut Seat, room: &str, user: &str) {
    unseat(seat, room, user);
    // Gone for good, unless this drop is already being taken again: the server's blip, or the
    // client's own resume. Clearing `wanted` there would drop the rejoin.
    let again = seat.recover.is_some() || seat.resume_at.is_some() || seat.rejoining;
    if !again && user == seat.me && seat.wanted.as_deref() == Some(room) {
        seat.wanted = None;
    }
    tell(ctx, seat, room);
}

fn unseat(seat: &mut Seat, room: &str, user: &str) {
    if let Some(people) = seat.calls.get_mut(room) {
        people.retain(|who| who.user != user);
        if people.is_empty() {
            seat.calls.remove(room);
        }
    }
}

/// We left a room's call on the server. If chatd's call is in it, it ends: in words, unless we
/// left it ourselves somewhere.
fn left(ctx: &Context, seat: &mut Seat, room: &str, reason: &str) {
    // Moved by a moderator: `call.moved` carries the call on to the new room, before this
    // frame or after it.
    if reason == "moved" {
        return;
    }
    if seat.wanted.is_none() || seat.wanted.as_deref() == Some(room) {
        seat.call_id = None;
        drop_watch(seat);
        seat.speaking.clear();
    }
    if !ctx.in_call(room) {
        if seat.wanted.as_deref() == Some(room) {
            forget_resume(seat);
        }
        return;
    }
    // A network blip the server noticed before we did: the call joins again by itself, a few
    // times, before it is given up in words. A drop the client is already resuming stays on
    // that budget instead, so the two paths do not each join.
    if reason == "media_lost" && seat.wanted.as_deref() == Some(room) {
        if seat.resume_at.is_some() || seat.rejoining {
            return;
        }
        if recovering(&mut seat.recovered, Instant::now()) {
            seat.recover = Some(room.to_owned());
            return;
        }
    }
    // The grace ran out on the socket that held the seat (a server that does not rebind one):
    // the seat is gone and the media with it, and the call takes it again as for any drop.
    if reason == "disconnected"
        && seat.wanted.as_deref() == Some(room)
        && (seat.resume_at.is_some()
            || seat.rejoining
            || seat.recover.is_some()
            || spend_resume(seat))
    {
        return;
    }
    forget_resume(seat);
    let words = match reason {
        "media_timeout" => Some((CallFailure::Lost, MEDIA_TIMEOUT)),
        "media_lost" => Some((CallFailure::Lost, MEDIA_LOST)),
        "disconnected" => Some((CallFailure::Lost, DROPPED)),
        "kicked" => Some((CallFailure::Refused, KICKED)),
        "room_deleted" => Some((CallFailure::Refused, ROOM_GONE)),
        "joined_elsewhere" => Some((CallFailure::Refused, ELSEWHERE)),
        "banned" => Some((CallFailure::Refused, BANNED)),
        "timed_out" => Some((CallFailure::Refused, TIMED_OUT)),
        "removed" => Some((CallFailure::Refused, REMOVED)),
        "session_ended" => Some((CallFailure::Refused, ENDED)),
        // Only our own hang-up, here or on another device, ends a call without a word.
        // The other person of a direct call hanging up is the same: the dock says it ended.
        "left" | "peer_left" => None,
        _ => Some((CallFailure::Lost, SERVER_ENDED)),
    };
    // Put out by someone: the cue that says so plays out as the call ends.
    if matches!(reason, "kicked" | "banned" | "timed_out" | "room_deleted") {
        ctx.tell_media(
            room,
            MediaRequest::Cue {
                cue: Cue::Disconnected,
            },
        );
    }
    match words {
        // chatd then has the adapter hang up, which sends nothing: we are not in the room.
        Some((reason, detail)) => ctx.call_failed(room, reason, detail),
        None => drop(ctx.call_over(room)),
    }
}

/// Times a call whose media the server lost joins again by itself within [`RECOVER_WINDOW`].
const RECOVERIES: usize = 3;
const RECOVER_WINDOW: Duration = Duration::from_secs(120);

/// Same budget as a Discord call (`mediad` session `RESUMES` / `HELD`).
const RESUMES: u32 = 3;
/// A link up at least this long starts the resume count over. Discord's check is a strict
/// `>`; a link that held the whole minute starts over too.
const MEDIA_HELD: Duration = Duration::from_secs(60);

#[derive(Debug, PartialEq, Eq)]
enum Plan {
    /// Join again after `pause`. `resumes` is how many of [`RESUMES`] this drop uses.
    Resume {
        resumes: u32,
        pause: Duration,
    },
    GiveUp,
}

/// What one media drop may do. `used` is how many resumes are already spent; `up_since` is when
/// media last came up, if it has.
fn plan(used: u32, up_since: Option<Instant>, now: Instant) -> Plan {
    let held = up_since.map(|at| now.saturating_duration_since(at)).unwrap_or(Duration::ZERO);
    let used = if held >= MEDIA_HELD { 0 } else { used };
    if used >= RESUMES {
        return Plan::GiveUp;
    }
    let used = used + 1;
    // What noticed the drop has already waited. A second try means the first did not hold.
    let pause = if used == 1 { Duration::ZERO } else { Duration::from_secs(u64::from(used)) };
    Plan::Resume { resumes: used, pause }
}

/// The call is up, or already reconnecting, with mediad still running.
fn may_resume(ctx: &Context, room: &str) -> bool {
    let (call, running) = ctx.hub.calls.describe();
    running && call.is_some_and(|call| call.conversation == ctx.key(room) && matches!(call.state, CallState::Joined | CallState::Reconnecting))
}

/// mediad still says the call is up, so a rejoin's swap will report the old link as lost.
fn call_is_joined(ctx: &Context, room: &str) -> bool {
    let (call, running) = ctx.hub.calls.describe();
    running && call.is_some_and(|call| call.conversation == ctx.key(room) && call.state == CallState::Joined)
}

/// This socket is not coming back to bring the call back. It would sit reconnecting, so it ends,
/// in words.
fn call_gone(ctx: &Context, seat: &mut Seat, reason: CallFailure, words: &str) {
    forget_resume(seat);
    if let Some(room) = seat.wanted.take().filter(|room| ctx.in_call(room)) {
        ctx.call_failed(&room, reason, words);
        showed(ctx, seat, &room);
    }
}

/// The socket is down. While the call's media is too, a clock runs: the budget that bounds a
/// resume cannot be spent without a socket, and mediad will not end the call on its own.
fn stranded(ctx: &Context, seat: &mut Seat, timing: &Timing) {
    if !seat.wanted.as_deref().is_some_and(|room| call_is_down(ctx, room)) {
        seat.stranded = None;
        return;
    }
    if seat.stranded.get_or_insert_with(Instant::now).elapsed() >= timing.stranded {
        tracing::warn!("chatd: Tiny server: neither the media nor the socket came back");
        call_gone(ctx, seat, CallFailure::Lost, DROPPED);
    }
}

/// mediad has said the call's media is down, and nothing has brought it back.
fn call_is_down(ctx: &Context, room: &str) -> bool {
    let (call, running) = ctx.hub.calls.describe();
    running && call.is_some_and(|call| call.conversation == ctx.key(room) && call.state == CallState::Reconnecting)
}

/// The user left, or the call ended: nothing joins again, and the next call starts its count over.
fn forget_resume(seat: &mut Seat) {
    seat.resume_at = None;
    seat.rejoining = false;
    seat.echo = false;
    seat.resumes = 0;
    seat.up_at = None;
}

/// A fresh offer is about to go out for a seat we already hold. An unsent client resume is this
/// join instead, so it is not counted twice.
fn note_rejoin(ctx: &Context, seat: &mut Seat, room: &str) {
    if seat.resume_at.take().is_some() {
        seat.resumes = seat.resumes.saturating_sub(1);
    }
    seat.rejoining = true;
    seat.echo = call_is_joined(ctx, room);
}

/// mediad lost the link. Count it like a Discord resume, or give the call up once the budget is spent.
fn resume_media(ctx: &Context, seat: &mut Seat, pending: &[Pending]) {
    if seat.echo {
        seat.echo = false;
        return;
    }
    let Some(room) = seat.wanted.clone() else {
        return;
    };
    if seat.resume_at.is_some() || seat.rejoining || seat.recover.is_some() {
        return;
    }
    if pending
        .iter()
        .any(|waiting| matches!(&waiting.asked, Asked::Join(id, true, _) if id == &room))
    {
        return;
    }
    if !may_resume(ctx, &room) {
        return;
    }
    if !spend_resume(seat) {
        ctx.call_failed(&room, CallFailure::Lost, DROPPED);
        showed(ctx, seat, &room);
    }
}

/// Counts one drop against the budget and sets its join going. False once the budget is spent.
fn spend_resume(seat: &mut Seat) -> bool {
    match plan(seat.resumes, seat.up_at.take(), Instant::now()) {
        Plan::GiveUp => {
            seat.resume_at = None;
            tracing::warn!("chatd: Tiny server: the connection dropped and didn't come back");
            false
        }
        Plan::Resume { resumes, pause } => {
            seat.resumes = resumes;
            seat.resume_at = Some(Instant::now() + pause);
            tracing::warn!("chatd: Tiny server: media dropped; resume {resumes} of {RESUMES} in {}s", pause.as_secs());
            true
        }
    }
}

/// Media is flowing. A resume that had not sent its offer yet did not cost a try.
fn settled(seat: &mut Seat) {
    if seat.resume_at.take().is_some() {
        seat.resumes = seat.resumes.saturating_sub(1);
    }
    seat.up_at = Some(Instant::now());
    // Media came back under a join still in flight: its swap will report this link as lost.
    seat.echo = seat.rejoining;
}

/// Whether a call that lost its media may join again now, counting this time if so.
fn recovering(recovered: &mut Vec<Instant>, now: Instant) -> bool {
    recovered.retain(|at| now.saturating_duration_since(*at) < RECOVER_WINDOW);
    if recovered.len() >= RECOVERIES {
        return false;
    }
    recovered.push(now);
    true
}

/// Who a room or a direct call lists, for the roster mediad keeps.
fn people_of<'a>(seat: &'a Seat, room: &str) -> &'a [Sitting] {
    if let Some(direct) = seat
        .direct
        .as_ref()
        .filter(|direct| direct.direct_id == room)
    {
        return direct.people.as_slice();
    }
    if let Some(group) = seat.groups.get(room) {
        return group.people.as_slice();
    }
    seat.calls.get(room).map(Vec::as_slice).unwrap_or(&[])
}

/// A direct call is not a voice channel. The page must not gain a join pill for its id.
fn showed(ctx: &Context, seat: &Seat, room: &str) {
    if seat.groups.contains_key(room) {
        publish_group(ctx, seat, room);
    } else if seat.direct.as_ref().is_some_and(|direct| direct.direct_id == room) {
        tell_direct(ctx, seat, room);
    } else {
        tell(ctx, seat, room);
    }
}

fn person_name(seat: &Seat, user: &str) -> String {
    seat.names
        .get(user)
        .filter(|name| !name.is_empty())
        .cloned()
        .or_else(|| {
            (user == seat.me && !seat.saved.display_name.is_empty())
                .then(|| seat.saved.display_name.clone())
        })
        .unwrap_or_else(|| "Someone".to_owned())
}

fn sittings(value: &Value) -> Vec<Sitting> {
    let people: Vec<ParticipantFrame> =
        super::rows(value.clone(), "call seats").unwrap_or_default();
    people
        .into_iter()
        .take(SEATS)
        .map(|who| Sitting {
            user: who.user_id,
            muted: who.muted,
            deafened: who.deafened,
            server_muted: who.server_muted,
            server_deafened: who.server_deafened,
            suppressed: who.suppressed,
            priority: who.priority,
            camera: who.camera,
            sharing: who.sharing,
        })
        .collect()
}

/// `ready` names a ring or a seated direct. Neither starts mediad. A restart has no call here,
/// so a seat the server still holds is left until it times out, the same as a room.
fn restore_direct(ctx: &Context, seat: &mut Seat, heard: &ReadyFrame) {
    if let Some(call) = &heard.direct_call {
        if call.direct_id.is_empty() || call.ring_id.is_empty() {
            return;
        }
        let people = sittings(&call.participants);
        let previous = seat
            .direct
            .clone()
            .filter(|direct| direct.direct_id == call.direct_id);
        let outgoing = heard
            .ring
            .as_ref()
            .is_some_and(|ring| ring.caller_id == seat.me)
            || previous.as_ref().is_some_and(|direct| direct.outgoing);
        let caller_id = heard
            .ring
            .as_ref()
            .map(|ring| ring.caller_id.clone())
            .or_else(|| previous.as_ref().map(|direct| direct.caller_id.clone()))
            .unwrap_or_default();
        let callee_id = heard
            .ring
            .as_ref()
            .map(|ring| ring.callee_id.clone())
            .or_else(|| previous.as_ref().map(|direct| direct.callee_id.clone()))
            .unwrap_or_default();
        seat.direct = Some(DirectSeat {
            direct_id: call.direct_id.clone(),
            ring_id: call.ring_id.clone(),
            intent: previous.as_ref().and_then(|direct| direct.intent),
            outgoing,
            accepting: previous.as_ref().is_some_and(|direct| direct.accepting),
            joining: previous.as_ref().is_some_and(|direct| direct.joining),
            caller_id,
            callee_id,
            people,
        });
        hear_accepted(ctx, seat, &json!({
            "direct_id": call.direct_id, "ring_id": call.ring_id,
            "caller_id": seat.direct.as_ref().map(|direct| direct.caller_id.clone()).unwrap_or_default(),
            "callee_id": seat.direct.as_ref().map(|direct| direct.callee_id.clone()).unwrap_or_default(),
        }));
        return;
    }
    let Some(ring) = &heard.ring else {
        return;
    };
    if ring.direct_id.is_empty() {
        return;
    }
    if seat
        .direct
        .as_ref()
        .is_some_and(|direct| direct.direct_id == ring.direct_id && direct.joining)
    {
        if let Some(direct) = seat.direct.as_mut() {
            direct.ring_id.clone_from(&ring.ring_id);
        }
        return;
    }
    let outgoing = ring.caller_id == seat.me;
    let accepting = seat
        .direct
        .as_ref()
        .is_some_and(|direct| direct.direct_id == ring.direct_id && direct.accepting);
    seat.direct = Some(DirectSeat {
        direct_id: ring.direct_id.clone(),
        ring_id: ring.ring_id.clone(),
        intent: seat.direct.as_ref().and_then(|direct| direct.intent),
        outgoing,
        accepting,
        joining: false,
        caller_id: ring.caller_id.clone(),
        callee_id: ring.callee_id.clone(),
        people: Vec::new(),
    });
    // The caller already placed the ring. Answering on this device joins from `call.accepted`.
    if ring.accepted {
        hear_accepted(ctx, seat, &json!({"direct_id": ring.direct_id, "ring_id": ring.ring_id,
            "caller_id": ring.caller_id, "callee_id": ring.callee_id}));
        return;
    }
    if outgoing { return; }
    ctx.ring(&ring.direct_id, &person_name(seat, &ring.caller_id));
}

fn send_leave(
    wire: &mut Wire,
    pending: &mut Vec<Pending>,
    refs: u64,
    timing: &Timing,
) -> io::Result<()> {
    let reference = refs.to_string();
    pending.push(Pending {
        reference: reference.clone(),
        asked: Asked::Leave,
        until: Instant::now() + timing.answer,
        reply: None,
    });
    wire.send(json!({"type": "call.leave", "ref": reference}).to_string())
}

/// Hangs up one call. A room leaves only that room. A direct cancels, declines, or leaves,
/// and does not drop a room the person is still in.
fn hangup(
    seat: &mut Seat,
    wire: &mut Wire,
    pending: &mut Vec<Pending>,
    refs: u64,
    room_id: &str,
    timing: &Timing,
) -> io::Result<()> {
    if seat
        .direct
        .as_ref()
        .is_some_and(|direct| direct.direct_id == room_id)
    {
        return hangup_direct(seat, wire, pending, refs, room_id, timing);
    }
    forget_resume(seat);
    let joining = pending
        .iter()
        .any(|waiting| matches!(&waiting.asked, Asked::Join(room, _, _) if room == room_id));
    if seat.wanted.as_deref() == Some(room_id) {
        seat.wanted = None;
    }
    if seated_in(seat, room_id) || joining {
        send_leave(wire, pending, refs, timing)
    } else {
        Ok(())
    }
}

fn hangup_direct(
    seat: &mut Seat,
    wire: &mut Wire,
    pending: &mut Vec<Pending>,
    refs: u64,
    room_id: &str,
    timing: &Timing,
) -> io::Result<()> {
    let Some(direct) = seat.direct.clone() else {
        return Ok(());
    };
    let seated = direct.joining
        || direct.people.iter().any(|who| who.user == seat.me)
        || (seat.call_id.is_some() && seat.wanted.as_deref() == Some(room_id));
    let kind = if seated {
        "call.leave"
    } else if direct.outgoing {
        "call.cancel"
    } else {
        "call.decline"
    };
    if seat.wanted.as_deref() == Some(room_id) {
        forget_resume(seat);
        seat.wanted = None;
    }
    ended_direct(seat, &direct.direct_id, &direct.ring_id);
    seat.placed_direct = None;
    seat.direct = None;
    seat.join_direct = false;
    seat.say_state = false;
    if seated {
        seat.call_id = None;
        drop_watch(seat);
    }
    let reference = refs.to_string();
    pending.push(Pending {
        reference: reference.clone(),
        asked: Asked::Direct,
        until: Instant::now() + timing.answer,
        reply: None,
    });
    let mut frame = json!({"type": kind, "ref": reference});
    frame["direct_id"] = json!(direct.direct_id);
    if kind == "call.leave" { frame["ring_id"] = json!(direct.ring_id); }
    wire.send(frame.to_string())
}

/// The shell id of a direct-call frame. A `d:` room is never stored as a voice channel.
fn direct_key(seat: &Seat, room: &str, frame: &Value) -> Option<String> {
    let named = text(frame, "direct_id")
        .filter(|id| !id.is_empty())
        .map(str::to_owned);
    if named.is_some() || room.starts_with("d:") {
        return Some(named.unwrap_or_else(|| {
            room.strip_prefix("d:")
                .and_then(|ring| {
                    seat.direct
                        .as_ref()
                        .filter(|direct| direct.ring_id == ring)
                        .map(|direct| direct.direct_id.clone())
                })
                .unwrap_or_default()
        }));
    }
    None
}

fn direct_matches(seat: &Seat, direct_id: &str) -> bool {
    !direct_id.is_empty()
        && seat
            .direct
            .as_ref()
            .is_some_and(|direct| direct.direct_id == direct_id)
}

fn direct_seated(ctx: &Context, seat: &mut Seat, direct_id: &str, user: &str, frame: &Value) {
    if !direct_matches(seat, direct_id) {
        return;
    }
    if let Some(direct) = seat.direct.as_mut() {
        if !direct.people.iter().any(|who| who.user == user) && direct.people.len() < SEATS {
            let mut who = Sitting::new(user);
            who.heard(frame);
            direct.people.push(who);
        }
    }
    if user == seat.me {
        seat.wanted = Some(direct_id.to_owned());
    }
    tell_direct(ctx, seat, direct_id);
    roster(ctx, seat, direct_id);
    duck(ctx, seat, direct_id);
}

fn direct_unseated(ctx: &Context, seat: &mut Seat, direct_id: &str, user: &str) {
    if !direct_matches(seat, direct_id) {
        return;
    }
    if let Some(direct) = seat.direct.as_mut() {
        direct.people.retain(|who| who.user != user);
    }
    let again = seat.recover.is_some() || seat.resume_at.is_some() || seat.rejoining;
    if user == seat.me && !again {
        if seat.wanted.as_deref() == Some(direct_id) {
            seat.wanted = None;
        }
        seat.call_id = None;
        drop_watch(seat);
        seat.direct = None;
        seat.join_direct = false;
    }
    tell_direct(ctx, seat, direct_id);
}

fn direct_state(ctx: &Context, seat: &mut Seat, direct_id: &str, user: &str, frame: &Value) {
    if !direct_matches(seat, direct_id) {
        return;
    }
    let Some(who) = seat
        .direct
        .as_mut()
        .and_then(|direct| direct.people.iter_mut().find(|who| who.user == user))
    else {
        return;
    };
    let before = who.clone();
    who.heard(frame);
    let share_off = user == seat.me && before.sharing && !who.sharing;
    let camera_off = user == seat.me && before.camera && !who.camera;
    if share_off {
        ctx.set_viewers(direct_id, Vec::new());
        ctx.tell_media(direct_id, stop_share());
    }
    if camera_off {
        ctx.tell_media(direct_id, MediaRequest::Camera { on: false });
    }
    tell_direct(ctx, seat, direct_id);
    duck(ctx, seat, direct_id);
}

/// Everyone in the direct call but us. No occupants, and no room seat on the server page.
fn tell_direct(ctx: &Context, seat: &Seat, direct_id: &str) {
    if !ctx.in_call(direct_id) {
        return;
    }
    let Some(direct) = seat
        .direct
        .as_ref()
        .filter(|direct| direct.direct_id == direct_id)
    else {
        return;
    };
    let roster = direct
        .people
        .iter()
        .filter(|who| who.user != seat.me)
        .map(|who| {
            let name = seat
                .names
                .get(&who.user)
                .filter(|name| !name.is_empty())
                .cloned()
                .or_else(|| {
                    ctx.hub
                        .store()
                        .person(&ctx.key(&who.user))
                        .ok()
                        .flatten()
                        .map(|p| p.name)
                        .filter(|n| !n.is_empty())
                })
                .unwrap_or_else(|| person_name(seat, &who.user));
            Participant {
                id: who.user.clone(),
                name,
                avatar: None,
                speaking: seat.speaking.contains(&who.user),
                muted: who.muted,
                deafened: who.deafened,
                server_muted: who.server_muted,
                server_deafened: who.server_deafened,
                suppressed: who.suppressed,
                priority: who.priority,
                camera: who.camera,
                sharing: who.sharing,
                ringing: false,
                ..Participant::default()
            }
        });
    ctx.participants(direct_id, roster.collect());
}

fn remember_direct(
    seat: &mut Seat,
    direct_id: &str,
    ring_id: &str,
    caller_id: &str,
    callee_id: &str,
    outgoing: bool,
) {
    let previous = seat
        .direct
        .clone()
        .filter(|direct| direct.direct_id == direct_id);
    seat.direct = Some(DirectSeat {
        direct_id: direct_id.to_owned(),
        ring_id: if ring_id.is_empty() {
            previous
                .as_ref()
                .map(|direct| direct.ring_id.clone())
                .unwrap_or_default()
        } else {
            ring_id.to_owned()
        },
        intent: previous.as_ref().and_then(|direct| direct.intent),
        outgoing,
        accepting: previous.as_ref().is_some_and(|direct| direct.accepting),
        joining: previous.as_ref().is_some_and(|direct| direct.joining),
        caller_id: if caller_id.is_empty() {
            previous
                .as_ref()
                .map(|direct| direct.caller_id.clone())
                .unwrap_or_default()
        } else {
            caller_id.to_owned()
        },
        callee_id: if callee_id.is_empty() {
            previous
                .as_ref()
                .map(|direct| direct.callee_id.clone())
                .unwrap_or_default()
        } else {
            callee_id.to_owned()
        },
        people: previous.map(|direct| direct.people).unwrap_or_default(),
    });
}

fn clear_direct(seat: &mut Seat, direct_id: &str) {
    if seat
        .direct
        .as_ref()
        .is_some_and(|direct| direct.direct_id == direct_id && !direct.joining)
    {
        seat.direct = None;
        seat.join_direct = false;
    }
}

fn ended_direct(seat: &mut Seat, direct_id: &str, ring_id: &str) {
    if !seat.ended_directs.iter().any(|(id, ring)| id == direct_id && ring == ring_id) {
        seat.ended_directs.push_back((direct_id.to_owned(), ring_id.to_owned()));
        while seat.ended_directs.len() > 16 { seat.ended_directs.pop_front(); }
    }
}

fn was_ended(seat: &Seat, direct_id: &str, ring_id: &str) -> bool {
    seat.ended_directs.iter().any(|(id, ring)| id == direct_id && (ring.is_empty() || ring == ring_id))
}

fn direct_intent(ctx: &Context, seat: &Seat, direct_id: &str) -> bool {
    let owned = seat.placed_direct.as_ref().is_some_and(|(id, attempt)| id == direct_id && *attempt == ctx.hub.calls.ring_attempt())
        || seat.wanted.as_deref() == Some(direct_id)
        || seat.direct.as_ref().is_some_and(|direct| direct.direct_id == direct_id && direct.accepting);
    owned && seat.direct.as_ref().filter(|direct| direct.direct_id == direct_id)
        .and_then(|direct| direct.intent).is_some_and(|intent| ctx.hub.calls.call_intent(&ctx.key(direct_id)) == Some(intent))
}

fn same_direct_attempt(seat: &Seat, direct_id: &str, frame: &Value) -> bool {
    seat.direct.as_ref().is_some_and(|direct| direct.direct_id == direct_id
        && !direct.ring_id.is_empty() && text(frame, "ring_id") == Some(direct.ring_id.as_str()))
}

fn send_direct_leave(wire: &mut Wire, pending: &mut Vec<Pending>, refs: u64,
    direct_id: &str, ring_id: &str, timing: &Timing) -> io::Result<()> {
    let reference = refs.to_string();
    pending.push(Pending { reference: reference.clone(), asked: Asked::Direct,
        until: Instant::now() + timing.answer, reply: None });
    wire.send(json!({"type":"call.leave", "ref":reference, "direct_id":direct_id, "ring_id":ring_id}).to_string())
}

fn hear_ring(ctx: &Context, seat: &mut Seat, frame: &Value) {
    let Some(direct_id) = text(frame, "direct_id").filter(|id| !id.is_empty()) else {
        return;
    };
    let caller_id = text(frame, "caller_id").unwrap_or("");
    let outgoing = caller_id == seat.me;
    let ring_id = text(frame, "ring_id").unwrap_or("");
    // A ring cancelled before its first event has no id yet. Learn that id once and ignore it.
    if let Some((_, ended_ring)) = seat.ended_directs.iter_mut().find(|(id, ring)| id == direct_id && ring.is_empty()) {
        *ended_ring = ring_id.to_owned();
        return;
    }
    if was_ended(seat, direct_id, ring_id) { return; }

    remember_direct(
        seat,
        direct_id,
        text(frame, "ring_id").unwrap_or(""),
        caller_id,
        text(frame, "callee_id").unwrap_or(""),
        outgoing,
    );
    if !outgoing {
        ctx.ring(direct_id, &person_name(seat, caller_id));
    }
}

fn hear_accepted(ctx: &Context, seat: &mut Seat, frame: &Value) {
    let Some(direct_id) = text(frame, "direct_id").filter(|id| !id.is_empty()) else {
        return;
    };
    let ring_id = text(frame, "ring_id").unwrap_or("");
    if was_ended(seat, direct_id, ring_id) {
        if !ring_id.is_empty() { seat.leave_direct = Some((direct_id.to_owned(), ring_id.to_owned())); }
        return;
    }
    if !direct_intent(ctx, seat, direct_id) {
        let owned = seat.placed_direct.as_ref().is_some_and(|(id, attempt)| id == direct_id && *attempt == ctx.hub.calls.ring_attempt())
            || seat.direct.as_ref().is_some_and(|direct| direct.direct_id == direct_id && direct.accepting);
        if owned && !ring_id.is_empty() {
            ended_direct(seat, direct_id, ring_id);
            seat.leave_direct = Some((direct_id.to_owned(), ring_id.to_owned()));
            seat.placed_direct = None;
        }
        if !owned && text(frame, "caller_id") != Some(seat.me.as_str()) {
            ctx.ring_stopped(direct_id);
            clear_direct(seat, direct_id);
        }
        // A passive caller device must neither join nor end another device's call.
        return;
    }
    let caller_id = text(frame, "caller_id").unwrap_or("");
    let outgoing = caller_id == seat.me;
    let accepting = seat
        .direct
        .as_ref()
        .is_some_and(|direct| direct.direct_id == direct_id && direct.accepting);
    if !outgoing && !accepting {
        ctx.ring_stopped(direct_id);
        clear_direct(seat, direct_id);
        return;
    }
    remember_direct(
        seat,
        direct_id,
        text(frame, "ring_id").unwrap_or(""),
        caller_id,
        text(frame, "callee_id").unwrap_or(""),
        outgoing,
    );
    if seat
        .direct
        .as_ref()
        .is_some_and(|direct| direct.direct_id == direct_id && !direct.joining)
    {
        seat.join_direct = true;
    }
}

fn hear_declined(ctx: &Context, seat: &mut Seat, frame: &Value) {
    let Some(direct_id) = text(frame, "direct_id").filter(|id| !id.is_empty()) else {
        return;
    };
    if !same_direct_attempt(seat, direct_id, frame) { return; }

    let outgoing = text(frame, "caller_id") == Some(seat.me.as_str())
        || seat
            .direct
            .as_ref()
            .is_some_and(|direct| direct.direct_id == direct_id && direct.outgoing);
    if outgoing {
        ctx.hub.calls.show_failed(
            &ctx.hub,
            ctx.key(direct_id),
            CallFailure::NoAnswer,
            "They declined.",
        );
    } else {
        ctx.ring_stopped(direct_id);
    }
    seat.placed_direct = None;
    clear_direct(seat, direct_id);
}

fn hear_cancelled(ctx: &Context, seat: &mut Seat, frame: &Value) {
    let Some(direct_id) = text(frame, "direct_id").filter(|id| !id.is_empty()) else {
        return;
    };
    if !same_direct_attempt(seat, direct_id, frame) { return; }

    if text(frame, "caller_id") == Some(seat.me.as_str()) {
        let key = ctx.key(direct_id);
        let (call, _) = ctx.hub.calls.describe();
        let ringing = call.is_some_and(|call| {
            call.conversation == key
                && matches!(call.state, CallState::RingingOut | CallState::Connecting)
        });
        if ringing {
            ctx.call_over(direct_id);
        }
    } else {
        ctx.ring_stopped(direct_id);
    }
    seat.placed_direct = None;
    clear_direct(seat, direct_id);
}

fn hear_missed(ctx: &Context, seat: &mut Seat, frame: &Value) {
    let Some(direct_id) = text(frame, "direct_id").filter(|id| !id.is_empty()) else {
        return;
    };
    if !same_direct_attempt(seat, direct_id, frame) { return; }

    let outgoing = text(frame, "caller_id") == Some(seat.me.as_str())
        || seat
            .direct
            .as_ref()
            .is_some_and(|direct| direct.direct_id == direct_id && direct.outgoing);
    if outgoing {
        ctx.hub.calls.show_failed(
            &ctx.hub,
            ctx.key(direct_id),
            CallFailure::NoAnswer,
            crate::media::NO_ANSWER,
        );
    } else {
        ctx.ring_stopped(direct_id);
    }
    seat.placed_direct = None;
    clear_direct(seat, direct_id);
}

fn hear_busy(ctx: &Context, seat: &mut Seat, frame: &Value) {
    let Some(direct_id) = text(frame, "direct_id").filter(|id| !id.is_empty()) else {
        return;
    };
    ctx.hub.calls.show_failed(
        &ctx.hub,
        ctx.key(direct_id),
        CallFailure::Refused,
        "They're already in a call.",
    );
    clear_direct(seat, direct_id);
}

/// A direct call encodes like a seat in a default room: the voice-quality ladder over the
/// server's room default, since a direct has no room row of its own to ask.
const DIRECT_CALL_KBPS: u32 = protocol::TINY_BITRATE_DEFAULT;

/// Joins an accepted direct. Media is `d:{ring_id}`. The shell keeps the direct message's id.
#[allow(clippy::too_many_arguments)]
fn join_direct(
    ctx: &Context,
    saved: &Saved,
    live: &Live,
    seat: &mut Seat,
    wire: &mut Wire,
    pending: &mut Vec<Pending>,
    refs: u64,
    timing: &Timing,
) -> io::Result<()> {
    let Some(direct) = seat.direct.clone() else {
        return Ok(());
    };
    if !direct_intent(ctx, seat, &direct.direct_id) {
        if !direct.ring_id.is_empty() {
            ended_direct(seat, &direct.direct_id, &direct.ring_id);
            return send_direct_leave(wire, pending, refs, &direct.direct_id, &direct.ring_id, timing);
        }
        return Ok(());
    }
    if direct.ring_id.is_empty() || direct.joining {
        return Ok(());
    }
    if let Some((muted, deafened)) = shown_audio(ctx, &direct.direct_id) {
        seat.muted = muted;
        seat.deafened = deafened;
    }
    let direct_id = direct.direct_id.clone();
    if live.seats_only() {
        let intent = direct.intent.unwrap();
        if let Some(direct) = seat.direct.as_mut() {
            direct.joining = true;
        }
        seat.wanted = Some(direct_id.clone());
        let sent =
            ask_direct_join(wire, pending, refs, direct_id.clone(), None, intent, timing);
        ctx.tiny_room(&direct_id, DIRECT_CALL_KBPS, false);
        return sent;
    }
    match offer_direct(ctx, saved, seat) {
        Ok(sdp) => {
            if !direct_intent(ctx, seat, &direct_id) {
                return send_direct_leave(wire, pending, refs, &direct_id, &direct.ring_id, timing);
            }

            if let Some(direct) = seat.direct.as_mut() {
                direct.joining = true;
            }
            seat.wanted = Some(direct_id.clone());
            let sent = ask_direct_join(
                wire,
                pending,
                refs,
                direct_id.clone(),
                Some(sdp),
                direct.intent.unwrap(),
                timing,
            );
            ctx.tiny_room(&direct_id, DIRECT_CALL_KBPS, false);
            sent
        }
        Err(words) => {
            if let Some(intent) = direct.intent {
                ctx.hub.calls.fail_ring_attempt(&ctx.hub, &ctx.key(&direct_id), intent, CallFailure::Lost, &words);
            }
            send_direct_leave(wire, pending, refs, &direct_id, &direct.ring_id, timing)
        }
    }
}

/// Mute and deafen chosen while the ring had no mediad.
fn shown_audio(ctx: &Context, direct_id: &str) -> Option<(bool, bool)> {
    let (call, running) = ctx.hub.calls.describe();
    if running {
        return None;
    }
    call.filter(|call| call.conversation == ctx.key(direct_id))
        .map(|call| (call.muted, call.deafened))
}

/// mediad's offer for a direct call. The group name is `d:{ring_id}`, not the conversation.
/// The caller's shell stays on ringing until the other person is actually in.
fn offer_direct(ctx: &Context, saved: &Saved, seat: &mut Seat) -> Result<Offered, String> {
    let Some(direct) = seat.direct.clone() else {
        return Err("That call is gone.".to_owned());
    };
    if direct.ring_id.is_empty() {
        return Err("That call is gone.".to_owned());
    }
    let host = server_host(saved);
    let required = must_encrypt(&host, false, seat.e2ee)?;
    let identity = crate::verified::identity_path(&ctx.account)
        .to_string_lossy()
        .into_owned();
    let e2ee = seat.e2ee.then(|| TinyE2ee {
        room_id: format!("d:{}", direct.ring_id),
        identity,
        required,
    });
    let offered = e2ee.is_some();
    let proposal = TinyOffer {
        user_id: seat.me.clone(),
        host,
        slots: ROOM_CAP - 1,
        muted: seat.muted,
        deafened: seat.deafened,
        e2ee,
        video_slots: seat.video_slots,
    };
    let sdp = ctx.tiny_direct_offer(&direct.direct_id, proposal, direct.intent.ok_or("That call is gone.")?)?;
    seat.video_mids = parse_offer_video_mids(&sdp);
    if seat.muted || seat.deafened {
        let _ = ctx.hub.calls.set_audio(&ctx.hub, seat.muted, seat.deafened);
    }
    let connecting = ctx.hub.calls.describe().0.is_some_and(|call| {
        call.conversation == ctx.key(&direct.direct_id) && call.state == CallState::Connecting
    });
    if direct.outgoing && connecting {
        ctx.ringing_out(&direct.direct_id);
    }
    seat.rostered.clear();
    roster(ctx, seat, &direct.direct_id);
    Ok((sdp, offered))
}

#[allow(clippy::too_many_arguments)]
fn ask_direct_join(
    wire: &mut Wire,
    pending: &mut Vec<Pending>,
    refs: u64,
    direct_id: String,
    sdp: Option<Offered>,
    intent: u64,
    timing: &Timing,
) -> io::Result<()> {
    let reference = refs.to_string();
    let mut frame = json!({"type": "call.join", "ref": reference, "direct_id": direct_id});
    let media = sdp.is_some();
    if let Some((sdp, e2ee)) = sdp {
        frame["sdp"] = json!(sdp);
        if e2ee {
            frame["e2ee"] = json!(E2EE_VERSION);
        }
    }
    pending.push(Pending {
        reference,
        asked: Asked::Join(direct_id, media, Some(intent)),
        until: Instant::now() + timing.answer,
        reply: None,
    });
    wire.send(frame.to_string())
}

/// True when `epoch` is strictly newer than the generation already kept.
/// A late ack of an older list is not newer, so it does not rewind mediad.
fn watch_ack_keeps(epoch: u64, kept: u64) -> bool {
    epoch != kept && epoch.wrapping_sub(kept) <= u64::MAX / 2
}

/// `call.watch` is the subscription only once the server offered more than one video slot
/// and the offer has mids to name them.
fn watch_goes_on_wire(seat: &Seat) -> bool {
    watch_wire(seat.call_id.is_some(), seat.video_slots, !seat.video_mids.is_empty())
}

fn watch_wire(in_call: bool, video_slots: u8, have_mids: bool) -> bool {
    in_call && video_slots > 1 && have_mids
}

/// A joined call with one slot (no `multi_video`) keeps the list on mediad and does not
/// send `call.watch`.
fn watch_stays_local(seat: &Seat) -> bool {
    watch_local(seat.call_id.is_some(), seat.video_slots)
}

fn watch_local(in_call: bool, video_slots: u8) -> bool {
    in_call && video_slots <= 1
}

fn next_watch_epoch(seat: &mut Seat) -> u64 {
    seat.watch_epoch = seat.watch_epoch.wrapping_add(1);
    seat.watch_epoch
}

/// The call no longer has a watch. An ack already in flight is not newer than this, so it
/// cannot put the old list back onto mediad.
fn drop_watch(seat: &mut Seat) {
    seat.watch_applied.clear();
    seat.watch_kept = seat.watch_epoch;
}

/// Records `sources` and tells mediad, when this generation is still the newest kept.
fn keep_watch(ctx: &Context, seat: &mut Seat, sources: &[protocol::WatchSource], epoch: u64) {
    if !watch_ack_keeps(epoch, seat.watch_kept) {
        return;
    }
    seat.watch_kept = epoch;
    seat.watch_applied = sources.to_vec();
    restore_watch(ctx, seat);
}

/// Puts mediad back on the last watch list that was kept.
fn restore_watch(ctx: &Context, seat: &Seat) {
    let Some(room) = seat.wanted.clone() else {
        return;
    };
    ctx.tell_media(&room, MediaRequest::Watch { sources: seat.watch_applied.clone() });
}

fn answered(ctx: &Context, seat: &mut Seat, pending: &mut Vec<Pending>, frame: &Value, ok: bool) {
    let reference = match frame.get("ref") {
        Some(Value::String(reference)) => reference.clone(),
        Some(Value::Number(reference)) => reference.to_string(),
        _ => {
            if !ok {
                tracing::warn!(
                    "chatd: Tiny server: live socket error {}",
                    text(frame, "code").unwrap_or("?")
                );
            }
            return;
        }
    };
    let Some(at) = pending
        .iter()
        .position(|pending| pending.reference == reference)
    else {
        return;
    };
    let pending = pending.remove(at);
    if let Asked::Join(id, _, Some(intent)) = &pending.asked {
        if ctx.hub.calls.call_intent(&ctx.key(id)) != Some(*intent) { return; }
    }
    if matches!(pending.asked, Asked::Join(_, _, _)) {
        seat.rejoining = false;
    }
    let answer = if ok {
        match &pending.asked {
            Asked::Join(room, media, _) => {
                let direct = seat.direct.as_ref().is_some_and(|direct| direct.direct_id == *room);
                let group = seat.groups.contains_key(room.as_str());
                seat.wanted = Some(room.clone());
                // `last` is the room a move carries the call from. A direct or a group is not one.
                if !direct && !group {
                    seat.last = Some(room.clone());
                }
                // With audio the answer is `call.answer`, and it goes to mediad first.
                if let (true, Some(sdp)) = (*media, text(frame, "sdp")) {
                    seat.call_id = text(frame, "call_id").map(str::to_owned);
                    ctx.tiny_answer(room, sdp.to_owned());
                }
                if group {
                    note_group_join(seat, room);
                    publish_group(ctx, seat, room);
                    // The group join landed. The direct call is no longer somewhere to return to.
                    seat.moving = None;
                }
                if (direct || group) && (seat.muted || seat.deafened) {
                    seat.say_state = true;
                }
            }
            Asked::Leave => {
                seat.wanted = None;
                seat.call_id = None;
                drop_watch(seat);
            }
            Asked::Kick
            | Asked::State
            | Asked::Moderate
            | Asked::Ring(_, _)
            | Asked::Accept(_, _)
            | Asked::Direct
            | Asked::GroupStart(_)
            | Asked::Group => {}
            Asked::GroupLeave(group) => {
                let group = group.clone();
                group_unseat_me(ctx, seat, &group);
            }
            Asked::Watch { sources, epoch } => {
                // A newer list may already be the one mediad is on. This ack must not rewind it.
                keep_watch(ctx, seat, sources, *epoch);
            }
            Asked::Offer(id) => {
                let sdp = text(frame, "sdp").filter(|sdp| !sdp.is_empty()).ok_or("The server didn't confirm the video change.");
                finish_video_offer(ctx, seat, id, sdp);
            }
        }
        Ok(())
    } else {
        let code = text(frame, "code").unwrap_or("");
        if let Asked::GroupStart(group) = &pending.asked {
            if seat.starting.as_deref() == Some(group) {
                seat.starting = None;
            }
            let said = group_words(code);
            if let Some(reply) = pending.reply {
                let _ = reply.send(Err(Refusal::Refused(said.to_owned())));
            }
            return;
        }
        if let Asked::Group = &pending.asked {
            let said = group_words(code);
            if let Some(reply) = pending.reply {
                let _ = reply.send(Err(Refusal::Refused(said.to_owned())));
            }
            return;
        }
        if let Asked::GroupLeave(_) = &pending.asked {
            return;
        }
        if let Asked::Join(room, _, _) = &pending.asked {
            if seat.groups.contains_key(room.as_str()) {
                let said = group_words(code).to_owned();
                let room = room.clone();
                group_join_refused(ctx, seat, &room, &said);
                if let Some(reply) = pending.reply {
                    let _ = reply.send(Err(Refusal::Refused(said)));
                }
                return;
            }
        }
        let said = words(matches!(pending.asked, Asked::Kick | Asked::Moderate), code);
        if let Asked::Join(room, true, _) = &pending.asked {
            // A join with audio the server refused: its mediad goes. A rejoin that fails is
            // shown as the end of the call; the user asked for the first join, and is told.
            // A direct id is not a room, so it is not published as a channel to join.
            let direct = seat
                .direct
                .as_ref()
                .is_some_and(|direct| direct.direct_id == *room);
            if direct {
                ctx.hub
                    .calls
                    .show_failed(&ctx.hub, ctx.key(room), CallFailure::Refused, said);
                seat.direct = None;
                seat.join_direct = false;
            } else if pending.reply.is_none() {
                ctx.call_failed(room, CallFailure::Refused, said);
                tell(ctx, seat, room);
            } else {
                ctx.call_over(room);
            }
        }
        if let Asked::Ring(direct_id, _) = &pending.asked {
            seat.ended_directs.retain(|(id, ring)| id != direct_id || !ring.is_empty());
        }
        let direct_failure = match &pending.asked {
            Asked::Ring(id, attempt) | Asked::Accept(id, attempt)
                if ctx.hub.calls.call_intent(&ctx.key(id)) == Some(*attempt) => Some((id, *attempt)),
            _ => None,
        };
        if let Some((direct_id, attempt)) = direct_failure {
            ctx.hub.calls.fail_ring_attempt(&ctx.hub, &ctx.key(direct_id), attempt, CallFailure::Refused, said);
            if seat
                .direct
                .as_ref()
                .is_some_and(|direct| &direct.direct_id == direct_id && direct.intent == Some(attempt))
            {
                seat.direct = None;
                if seat.placed_direct.as_ref().is_some_and(|(_, token)| *token == attempt) { seat.placed_direct = None; }
            }
        }
        if matches!(pending.asked, Asked::State) {
            tracing::warn!("chatd: Tiny server: call.state refused ({code})");
        }
        if let Asked::Offer(id) = &pending.asked {
            finish_video_offer(ctx, seat, id, Err(video_refusal(code)));
        }
        if let Asked::Watch { .. } = &pending.asked {
            restore_watch(ctx, seat);
        }
        // A rejoin nobody asked for that fails is not tried again. A refused renegotiation
        // leaves the seat. A refused watch keeps the last list the server accepted.
        if pending.reply.is_none()
            && !matches!(pending.asked, Asked::Offer(_) | Asked::Direct | Asked::Watch { .. } | Asked::Group | Asked::GroupStart(_) | Asked::GroupLeave(_))
        {
            seat.wanted = None;
        }
        Err(Refusal::Refused(said.to_owned()))
    };
    if let Some(reply) = pending.reply {
        let _ = reply.send(answer);
    }
}

/// Room, member and invite events, in order. One already heard (a replay overlapping what
/// arrived before the drop) is skipped.
fn durable(ctx: &Context, saved: &super::Saved, seat: &mut Seat, kind: &str, frame: &Value) {
    let seq = frame.get("seq").and_then(Value::as_i64);
    if let (Some(seq), Some(since)) = (seq, seat.since) {
        if seq <= since {
            return;
        }
    }
    if let Some(seq) = seq {
        seat.since = Some(seq);
    }
    match kind {
        "member.joined" | "member.renamed" | "member.role" | "member.roles" => {
            let Some(member) = frame.get("member") else {
                return;
            };
            let (Some(user), name, role) = (text(member, "user_id"), text(member, "display_name"), text(member, "role")) else {
                return;
            };
            if let Some(name) = name {
                if seat.names.len() < NAMES || seat.names.contains_key(user) {
                    seat.names.insert(user.to_owned(), name.to_owned());
                }
                if kind == "member.renamed" {
                    super::messages::member_renamed(ctx, saved, user, name);
                }
                if !name.is_empty() {
                    let avatar = ctx.avatar_of(user);
                    let _ = ctx.people(&[crate::store::PersonRow {
                        id: user.to_owned(),
                        name: name.to_owned(),
                        avatar,
                        ..crate::store::PersonRow::default()
                    }]);
                }
            }
            if let Some(role) = role.filter(|role| user == seat.me && *role != seat.role && matches!(*role, "owner" | "admin" | "member")) {
                seat.role = role.to_owned();
                save_role(ctx, &seat.me, &seat.role);
            }
            let rooms: Vec<String> = seat.calls.iter().filter(|(_, people)| people.iter().any(|who| who.user == user)).map(|(room, _)| room.clone()).collect();
            for room in rooms {
                tell(ctx, seat, &room);
            }
            if let Some(direct_id) = seat.direct.as_ref().filter(|d| d.people.iter().any(|p| p.user == user)).map(|d| d.direct_id.clone()) {
                tell_direct(ctx, seat, &direct_id);
            }
        }
        "member.removed" | "member.banned" => {
            if let Some(user) = text(frame, "user_id") {
                seat.names.remove(user);
            }
        }
        // Another device of this person was handed a session of its own by a device transfer
        // (`POST /v1/auth/device-handoff/redeem`). Nothing in the frame is logged: the server
        // page's sessions and audit are read again, and they say which device it was.
        "session.handoff_added" => {
            tracing::info!("chatd: Tiny: a new device was signed in by a device transfer");
            ctx.community_changed();
        }
        // The room's `call.left` frames may come before or after this; either way it is empty.
        "room.deleted" => {
            if let Some(room) = text(frame, "room_id") {
                if seat.calls.remove(room).is_some() {
                    ctx.occupants(room, Vec::new(), 0);
                }
                if seat.wanted.as_deref() == Some(room) {
                    seat.wanted = None;
                }
            }
        }
        _ => super::messages::on_live(ctx, saved, &seat.names, kind, frame),
    }
    // Anything the page shows: the server, its roles, categories and order, rooms, members
    // and invites. `role.*` and `member.roles` can also change what this account may do; the
    // page's next read learns it.
    let shown = ["server.", "role.", "roles.", "category.", "layout.", "room.", "member.", "invite.", "channel."];
    if shown.iter().any(|prefix| kind.starts_with(prefix)) {
        ctx.community_changed();
    }
}

/// The role the session holds decides what the page offers. It changed on the server.
fn save_role(ctx: &Context, me: &str, role: &str) {
    ctx.save_session(|stored| super::with_role(stored, me, role));
    ctx.community_changed();
}

/// How the socket was lost.
enum Lost {
    Closed(u16, String),
    Broken(String),
}

/// Why the handshake failed: the server's HTTP status, or the connection itself.
enum Opened {
    Status(u16),
    Failed(String),
}

struct Wire {
    socket: WebSocket<MaybeTlsStream<TcpStream>>,
    poll: Pollable,
}

impl Wire {
    /// The bearer goes in the header only, so no address that is logged holds it. Every step
    /// has `limit`: a host that does not answer is not waited on for the system's minute.
    fn open(url: &str, token: &str, limit: Duration) -> Result<Wire, Opened> {
        let failed = |err: &dyn std::fmt::Display| Opened::Failed(net::redact(&err.to_string()));
        let mut request = url.into_client_request().map_err(|err| failed(&err))?;
        let bearer = HeaderValue::from_str(&format!("Bearer {token}")).map_err(|err| failed(&err))?;
        request.headers_mut().insert("Authorization", bearer);
        request.headers_mut().insert("User-Agent", HeaderValue::from_static("tinyclient"));
        let uri = request.uri();
        let host = uri.host().unwrap_or("").trim_start_matches('[').trim_end_matches(']').to_owned();
        let port = uri.port_u16().unwrap_or(if uri.scheme_str() == Some("wss") { 443 } else { 80 });
        let addrs = (host.as_str(), port).to_socket_addrs().map_err(|err| failed(&err))?;
        let mut tcp = Err(io::Error::new(ErrorKind::NotFound, "the server's name did not resolve"));
        for addr in addrs {
            tcp = TcpStream::connect_timeout(&addr, limit);
            if tcp.is_ok() {
                break;
            }
        }
        let tcp = tcp.map_err(|err| failed(&err))?;
        let _ = tcp.set_nodelay(true);
        tcp.set_read_timeout(Some(limit)).map_err(|err| failed(&err))?;
        tcp.set_write_timeout(Some(limit)).map_err(|err| failed(&err))?;
        let config = WebSocketConfig::default().max_frame_size(Some(FRAME)).max_message_size(Some(FRAME));
        let socket = match tungstenite::client_tls_with_config(request, tcp, Some(config), None) {
            Ok((socket, _)) => socket,
            Err(HandshakeError::Failure(tungstenite::Error::Http(response))) => return Err(Opened::Status(response.status().as_u16())),
            Err(HandshakeError::Failure(err)) => return Err(failed(&err)),
            Err(HandshakeError::Interrupted(_)) => return Err(Opened::Failed("the server did not finish the handshake".to_owned())),
        };
        let Some(tcp) = crate::tls::tcp(socket.get_ref()) else {
            return Err(Opened::Failed("unexpected stream".to_owned()));
        };
        tcp.set_nonblocking(true).map_err(|err| failed(&err))?;
        let poll = Pollable::from_tcp(tcp);
        Ok(Wire { socket, poll })
    }

    /// The next text frame already here, or `None` when there is nothing more to read now.
    fn read(&mut self) -> Result<Option<String>, Lost> {
        loop {
            match self.socket.read() {
                Ok(Message::Text(text)) => return Ok(Some(text.as_str().to_owned())),
                Ok(Message::Close(frame)) => {
                    let (code, reason) = frame.map_or((0, String::new()), |f| (u16::from(f.code), f.reason.to_string()));
                    return Err(Lost::Closed(code, reason));
                }
                // WebSocket pings are answered by tungstenite on the next read or write.
                Ok(_) => {}
                Err(tungstenite::Error::Io(err)) if err.kind() == ErrorKind::WouldBlock => return Ok(None),
                Err(tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed) => {
                    return Err(Lost::Broken("the server closed the connection".to_owned()))
                }
                Err(err) => return Err(Lost::Broken(net::redact(&err.to_string()))),
            }
        }
    }

    fn send(&mut self, text: String) -> io::Result<()> {
        let mut sent = self.socket.send(Message::text(text));
        // A full socket buffer keeps the frame queued inside tungstenite; flush until it is out.
        for _ in 0..50 {
            match sent {
                Err(tungstenite::Error::Io(err)) if err.kind() == ErrorKind::WouldBlock => {
                    wait_sockets(Instant::now() + Duration::from_millis(200), &[(self.poll, POLL_OUT)]);
                    sent = self.socket.flush();
                }
                other => return other.map_err(io::Error::other),
            }
        }
        Err(io::Error::new(ErrorKind::TimedOut, "the server is not taking what is sent"))
    }

    /// Sleeps until the socket has something, the wake socket is written to, or `until`.
    fn wait(&self, wake: Pollable, until: Instant) {
        wait_sockets(until, &[(self.poll, POLL_IN), (wake, POLL_IN)]);
    }

    /// Says goodbye. Best effort: the adapter is going either way.
    fn close(&mut self) {
        let _ = self.socket.close(None);
        let _ = self.socket.flush();
    }
}

#[cfg(test)]
mod join_order {
    use super::{after_offer, AfterOffer};

    #[test]
    fn call_join_goes_out_before_the_room_settings() {
        let steps = after_offer();
        let join = steps.iter().position(|step| *step == AfterOffer::Join).expect("a join step");
        let room = steps.iter().position(|step| *step == AfterOffer::Room).expect("a room step");
        assert!(join < room, "room settings ran before call.join");
    }
}

include!("group_call.rs");

#[cfg(test)]
mod presence_tests {
    use super::{parse_presence_frame, presence_set_frame};
    use protocol::Presence;
    use serde_json::json;

    #[test]
    fn presence_set_frame_omits_text_when_none_and_sends_empty_to_clear() {
        let state_only = presence_set_frame(Presence::Dnd, None, None);
        assert_eq!(state_only, json!({"type": "presence.set", "state": "dnd"}));

        let with_text = presence_set_frame(Presence::Idle, Some("grabbing coffee"), Some(1_700_000_000));
        assert_eq!(
            with_text,
            json!({"type": "presence.set", "state": "idle", "text": "grabbing coffee", "clear_at": 1_700_000_000})
        );

        // "Invisible" goes as the one word the server has for it.
        let cleared = presence_set_frame(Presence::Offline, Some(""), None);
        assert_eq!(cleared, json!({"type": "presence.set", "state": "offline", "text": ""}));
    }

    #[test]
    fn parse_presence_frame_handles_new_and_legacy_shapes() {
        let rich = json!({"type": "presence", "user_id": "u1", "state": "dnd", "text": "in a meeting"});
        assert_eq!(parse_presence_frame(&rich), Some(("u1", Presence::Dnd, "in a meeting")));

        let legacy_on = json!({"type": "presence", "user_id": "u2", "online": true});
        assert_eq!(parse_presence_frame(&legacy_on), Some(("u2", Presence::Online, "")));

        let legacy_off = json!({"type": "presence", "user_id": "u2", "online": false});
        assert_eq!(parse_presence_frame(&legacy_off), Some(("u2", Presence::Offline, "")));

        let invisible = json!({"type": "presence", "user_id": "u3", "online": true, "state": "offline"});
        assert_eq!(parse_presence_frame(&invisible), Some(("u3", Presence::Offline, "")));

        // Someone who left is offline, whatever state they had set before.
        let left = json!({"type": "presence", "user_id": "u4", "online": false, "state": "dnd", "text": "back at 3"});
        assert_eq!(parse_presence_frame(&left), Some(("u4", Presence::Offline, "back at 3")));
    }
}

#[cfg(test)]
mod tests;
