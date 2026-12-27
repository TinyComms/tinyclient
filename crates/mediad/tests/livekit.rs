//! A real mediad, a binary LiveKit signal socket and two ICE-lite str0m peers. The virtual
//! microphone and speaker let the test check what went over RTP and what was actually played.

#[path = "../src/livekit/proto.rs"]
mod proto;
#[path = "../src/livekit/crypto.rs"]
mod crypto;

use mediad::framing::Conn;
use mediad::opus::{Decoder, Encoder};
use mediad::{FRAME, FRAME_SAMPLES};
use prost::Message as _;
use protocol::{read_frame, write_frame, LiveKitJoin, MediaRequest, MediaResponse};
use proto::{Recv, Send};
use std::collections::HashMap;
use std::net::{SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
use std::sync::mpsc::{channel, Receiver};
use std::sync::Arc;
use std::thread::{sleep, JoinHandle};
use std::time::{Duration, Instant};
use str0m::change::{SdpAnswer, SdpOffer, SdpPendingOffer};
use str0m::media::{Direction, Frequency, MediaKind, MediaTime, Mid};
use str0m::net::{Protocol, Receive, TcpType};
use str0m::{Candidate, Event, Input, Output, Rtc, RtcConfig};
use tungstenite::{Message, WebSocket};

const WAIT: Duration = Duration::from_secs(15);
const TICK: Duration = Duration::from_millis(20);
const KEY: &str = "test-room-key_-";
const TOKEN: &str = "fresh-test-token";
const REFRESHED: &str = "refreshed-test-token";

#[derive(Default)]
struct Seen {
    halt: AtomicBool,
    reoffer: AtomicBool,
    drop_signal: AtomicBool,
    joins: AtomicUsize,
    subscribed: AtomicUsize,
    answers: AtomicUsize,
    frames: AtomicUsize,
    pings: AtomicUsize,
    muted: AtomicBool,
    left: AtomicBool,
}

struct Fake {
    address: SocketAddr,
    seen: Arc<Seen>,
    thread: Option<JoinHandle<()>>,
}

impl Fake {
    fn start(keyed: bool, muted: bool) -> Self {
        Self::listen(keyed, muted, false)
    }

    fn listen(keyed: bool, muted: bool, reconnect: bool) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let seen = Arc::new(Seen::default());
        let view = seen.clone();
        let thread = std::thread::spawn(move || {
            for token in [TOKEN, REFRESHED].into_iter().take(if reconnect { 2 } else { 1 }) {
                let deadline = Instant::now() + WAIT;
                let tcp = loop {
                    if view.halt.load(Relaxed) || Instant::now() >= deadline {
                        return;
                    }
                    match listener.accept() {
                        Ok((tcp, _)) => break tcp,
                        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => sleep(Duration::from_millis(5)),
                        Err(err) => panic!("accept: {err}"),
                    }
                };
                session(tcp, &view, keyed, muted, token, reconnect);
            }
        });
        Self { address, seen, thread: Some(thread) }
    }

    fn grant(&self, keyed: bool) -> MediaRequest {
        MediaRequest::LiveKitJoin(LiveKitJoin {
            url: format!("http://{}/voice/?tenant=test", self.address),
            token: TOKEN.into(), user_id: "123".into(),
            e2ee_key: if keyed { KEY.into() } else { String::new() },
            muted: false, deafened: false, kbps: 64,
        })
    }

    fn finish(mut self) {
        self.thread.take().unwrap().join().unwrap();
    }
}

impl Drop for Fake {
    fn drop(&mut self) {
        self.seen.halt.store(true, Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

enum Wire {
    Udp(UdpSocket),
    Tcp(TcpListener, Option<(SocketAddr, Conn)>),
}

struct Peer {
    rtc: Rtc,
    wire: Wire,
    address: SocketAddr,
    candidate: Candidate,
    connected: bool,
    remote: bool,
    early: Vec<Candidate>,
}

impl Peer {
    fn new(tcp: bool) -> Self {
        let (wire, address, candidate) = if tcp {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let address = listener.local_addr().unwrap();
            let candidate = Candidate::builder().tcp().host(address).tcptype(TcpType::Passive).build().unwrap();
            (Wire::Tcp(listener, None), address, candidate)
        } else {
            let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
            socket.set_nonblocking(true).unwrap();
            let address = socket.local_addr().unwrap();
            (Wire::Udp(socket), address, Candidate::host(address, "udp").unwrap())
        };
        // Offer RED as the real SFU would. Its answer must select Opus.
        let mut rtc = RtcConfig::new().clear_codecs().enable_opus(true, true).set_ice_lite(true).build(Instant::now());
        rtc.add_local_candidate(candidate.clone());
        Self { rtc, wire, address, candidate, connected: false, remote: false, early: Vec::new() }
    }

    fn trickle(&mut self, trickle: proto::Trickle) {
        if trickle.final_candidate {
            return;
        }
        let init: serde_json::Value = serde_json::from_str(&trickle.candidate_init).unwrap();
        let candidate = Candidate::from_sdp_string(init["candidate"].as_str().unwrap()).unwrap();
        if self.remote {
            self.rtc.add_remote_candidate(candidate);
        } else {
            self.early.push(candidate);
        }
    }

    fn installed(&mut self) {
        self.remote = true;
        for candidate in self.early.drain(..) {
            self.rtc.add_remote_candidate(candidate);
        }
    }

    fn step(&mut self, mut media: impl FnMut(&[u8])) {
        let now = Instant::now();
        let mut input = |proto, source, bytes: &[u8]| {
            if let Ok(packet) = Receive::new(proto, source, self.address, bytes) {
                let input = Input::Receive(now, packet);
                if self.rtc.accepts(&input) {
                    self.rtc.handle_input(input).unwrap();
                }
            }
        };
        match &mut self.wire {
            Wire::Udp(socket) => {
                let mut bytes = [0; 2000];
                while let Ok((size, source)) = socket.recv_from(&mut bytes) {
                    input(Protocol::Udp, source, &bytes[..size]);
                }
            }
            Wire::Tcp(listener, conn) => {
                if let Ok((stream, source)) = listener.accept() {
                    stream.set_nonblocking(true).unwrap();
                    *conn = Some((source, Conn::new(mio::net::TcpStream::from_std(stream))));
                }
                if let Some((source, conn)) = conn {
                    let _ = conn.flush();
                    let _ = conn.read(|bytes| input(Protocol::Tcp, *source, &bytes));
                }
            }
        }
        self.rtc.handle_input(Input::Timeout(now)).unwrap();
        loop {
            match self.rtc.poll_output().unwrap() {
                Output::Transmit(packet) => match &mut self.wire {
                    Wire::Udp(socket) => { socket.send_to(&packet.contents, packet.destination).unwrap(); }
                    Wire::Tcp(_, Some((_, conn))) => { let _ = conn.send(&packet.contents); }
                    Wire::Tcp(_, None) => {}
                },
                Output::Event(Event::Connected) => self.connected = true,
                Output::Event(Event::MediaData(data)) => media(&data.data),
                Output::Timeout(_) => break,
                _ => {}
            }
        }
    }

    fn description(&self, ws: &mut WebSocket<TcpStream>, mut sdp: proto::Sdp, offer: bool, target: i32) {
        // Intentionally trickle before sending the remote description.
        let candidate_init = serde_json::json!({"candidate": self.candidate.to_sdp_string()}).to_string();
        send(ws, Recv::Trickle(proto::Trickle { candidate_init, target, final_candidate: false }));
        sdp.sdp = sdp.sdp.lines().filter(|line| !line.starts_with("a=candidate:") && *line != "a=end-of-candidates")
            .map(|line| format!("{line}\r\n")).collect();
        send(ws, if offer { Recv::Offer(sdp) } else { Recv::Answer(sdp) });
    }

    fn offer(&mut self, ws: &mut WebSocket<TcpStream>, track: &str, id: u32) -> (Mid, SdpPendingOffer) {
        let mut change = self.rtc.sdp_api();
        let mid = change.add_media(MediaKind::Audio, Direction::SendOnly, Some("PA_other".into()), Some(track.into()), None);
        let (offer, pending) = change.apply().unwrap();
        let map = if id == 1 { HashMap::from([(mid.to_string(), track.to_owned())]) } else { HashMap::new() };
        if id == 1 {
            assert!(offer.to_sdp_string().contains(" red/48000"), "the subscriber offered RED");
        }
        self.description(ws, proto::Sdp { kind: "offer".into(), sdp: offer.to_sdp_string(), id, mid_to_track_id: map },
            true, proto::SUBSCRIBER);
        (mid, pending)
    }

    fn voice(&mut self, mid: Mid, opus: &[u8], ticks: u64, key: Option<&crypto::Key>) {
        let time = MediaTime::new(ticks * FRAME as u64, Frequency::FORTY_EIGHT_KHZ);
        let payload = if let Some(key) = key {
            let ssrc = *self.rtc.direct_api().stream_tx_by_mid(mid, None).unwrap().ssrc();
            key.seal(opus, ssrc, time.numer() as u32, ticks as u32).unwrap()
        } else {
            opus.to_vec()
        };
        if let Some(writer) = self.rtc.writer(mid) {
            let payload_type = writer.payload_params().next().unwrap().pt();
            writer.audio_level(-14, true).write(payload_type, Instant::now(), time, payload).unwrap();
        }
    }
}

fn send(ws: &mut WebSocket<TcpStream>, body: Recv) {
    ws.send(Message::binary(proto::Response { body: Some(body) }.encode_to_vec())).unwrap();
}

fn participant(sid: &str, identity: &str, track: &str, key: bool, muted: bool) -> proto::Participant {
    proto::Participant {
        sid: sid.into(), identity: identity.into(),
        tracks: vec![proto::Track {
            sid: track.into(), kind: proto::AUDIO, source: proto::MICROPHONE, muted,
            encryption: if key { proto::GCM } else { 0 }, ..Default::default()
        }],
        ..Default::default()
    }
}

fn session(tcp: TcpStream, seen: &Seen, keyed: bool, initial_mute: bool, token: &str, ice_tcp: bool) {
    tcp.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    tcp.set_write_timeout(Some(Duration::from_secs(1))).unwrap();
    let mut ws = tungstenite::accept_hdr(tcp, |request: &tungstenite::handshake::server::Request, response| {
        assert_eq!(request.uri().path(), "/voice/rtc");
        let access_token = format!("access_token={token}");
        for query in ["tenant=test", "auto_subscribe=0", &access_token, "protocol=17"] {
            assert!(request.uri().query().unwrap().split('&').any(|part| part == query));
        }
        Ok(response)
    }).unwrap();
    ws.get_ref().set_read_timeout(Some(Duration::from_millis(5))).unwrap();
    seen.joins.fetch_add(1, Relaxed);
    let mut pub_pc = Peer::new(ice_tcp);
    let mut sub_pc = Peer::new(ice_tcp);
    let mut encoder = Encoder::new().unwrap();
    let mut decoder = Decoder::new().unwrap();
    let key = keyed.then(|| crypto::Key::new(KEY));
    send(&mut ws, Recv::Join(proto::Join {
        subscriber_primary: true,
        ping_interval: 1, ping_timeout: 3,
        participant: Some(proto::Participant { sid: "PA_self".into(), identity: "user_123_self".into(), ..Default::default() }),
        others: vec![
            participant("PA_other", "user_456_other", "TR_one", keyed, false),
            participant("PA_second", "user_456_second", "TR_two", keyed, true),
            participant("PA_same_user", "user_123_other-device", "TR_own", keyed, false),
            proto::Participant {
                state: proto::DISCONNECTED,
                ..participant("PA_left", "user_777_left", "TR_left", keyed, false)
            },
            proto::Participant {
                tracks: vec![proto::Track { sid: "TR_share".into(), source: 4, ..Default::default() }],
                ..participant("PA_screen", "user_456_screen", "unused", keyed, false)
            },
        ],
        ..Default::default()
    }));
    let mut change = sub_pc.rtc.sdp_api();
    change.add_channel("_reliable".to_owned());
    let (offer, pending) = change.apply().unwrap();
    sub_pc.description(&mut ws, proto::Sdp {
        kind: "offer".into(), sdp: offer.to_sdp_string(), ..Default::default()
    }, true, proto::SUBSCRIBER);
    let mut pending = Some((0, pending));
    let mut wanted = None;
    let mut next_voice = Instant::now();
    let mut ticks = 0;
    let mut mid = None;
    let mut next_mid = None;
    let mut requested = false;
    let mut subscribed = 0;
    let mut answered = 0;
    let mut added = false;
    let mut deadline = Instant::now() + WAIT;
    while !seen.halt.load(Relaxed) && Instant::now() < deadline {
        let message = match ws.read() {
            Ok(Message::Binary(bytes)) => proto::Request::decode(bytes).unwrap().body,
            Err(tungstenite::Error::Io(err)) if matches!(err.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => None,
            Ok(Message::Close(_)) | Err(tungstenite::Error::ConnectionClosed) => return,
            Ok(_) => None,
            Err(err) => panic!("signal socket: {err}"),
        };
        if let Some(message) = message {
            match message {
                Send::AddTrack(track) => {
                    assert!(!added);
                    assert_eq!(track.source, proto::MICROPHONE);
                    assert_eq!(track.encryption, if keyed { proto::GCM } else { 0 });
                    assert!(track.disable_red && track.disable_dtx);
                    assert_eq!(track.muted, initial_mute);
                    seen.muted.store(track.muted, Relaxed);
                    added = true;
                    send(&mut ws, Recv::Published(proto::Published {
                        cid: track.cid, track: Some(proto::Track { sid: "TR_mic".into(), ..Default::default() }),
                    }));
                }
                Send::Offer(offer) => {
                    assert!(added);
                    assert!(offer.sdp.contains("a=msid:") && offer.sdp.contains("tinyclient-microphone"));
                    let id = offer.id;
                    let offer = SdpOffer::from_sdp_string(&offer.sdp).unwrap();
                    let answer = pub_pc.rtc.sdp_api().accept_offer(offer).unwrap();
                    pub_pc.installed();
                    pub_pc.description(&mut ws, proto::Sdp {
                        kind: "answer".into(), sdp: answer.to_sdp_string(), id, ..Default::default()
                    }, false, proto::PUBLISHER);
                }
                Send::Answer(answer) => {
                    assert!(!answer.sdp.contains(" red/48000"), "the client must answer with plain Opus");
                    let (id, offer) = pending.take().unwrap();
                    assert_eq!(answer.id, id);
                    let answer = SdpAnswer::from_sdp_string(&answer.sdp).unwrap();
                    sub_pc.rtc.sdp_api().accept_answer(offer, answer).unwrap();
                    sub_pc.installed();
                    if id != 0 {
                        mid = next_mid.take();
                        answered = id;
                        seen.answers.fetch_add(1, Relaxed);
                    }
                }
                Send::Subscribe(sub) => {
                    subscribed += 1;
                    seen.subscribed.fetch_add(1, Relaxed);
                    let track = if subscribed == 1 { "TR_one" } else { "TR_two" };
                    assert!(sub.subscribe);
                    assert_eq!(sub.track_sids, [track]);
                    wanted = Some((track, subscribed));
                }
                Send::Mute(mute) => {
                    assert_eq!(mute.sid, "TR_mic");
                    seen.muted.store(mute.muted, Relaxed);
                }
                Send::Trickle(trickle) => if trickle.target == proto::PUBLISHER { pub_pc.trickle(trickle) } else { sub_pc.trickle(trickle) },
                Send::LegacyPing(ts) => send(&mut ws, Recv::LegacyPong(ts)),
                Send::Ping(ping) => {
                    seen.pings.fetch_add(1, Relaxed);
                    send(&mut ws, Recv::Pong(proto::Pong { last_ping_timestamp: ping.timestamp }));
                    deadline = Instant::now() + WAIT;
                }
                Send::Leave(_) => {
                    seen.left.store(true, Relaxed);
                    return;
                }
            }
        }
        if pending.is_none() {
            if let Some((track, id)) = wanted.take() {
                let (offered, offer) = sub_pc.offer(&mut ws, track, id);
                pending = Some((id, offer));
                next_mid = Some(offered);
            }
        }
        if seen.drop_signal.swap(false, Relaxed) {
            send(&mut ws, Recv::RefreshToken(REFRESHED.to_owned()));
            ws.close(None).unwrap();
            return;
        }
        if !requested && seen.reoffer.load(Relaxed) {
            requested = true;
            send(&mut ws, Recv::Update(proto::Update {
                participants: vec![participant("PA_second", "user_456_second", "TR_two", keyed, false)],
            }));
        }
        pub_pc.step(|wire| {
            let opus = if keyed {
                crypto::open(key.as_ref(), wire, &[]).expect("publisher encrypted the Opus with the grant key")
            } else {
                wire.to_vec()
            };
            let mut frame = [0; FRAME_SAMPLES];
            if decoder.decode(Some(&opus), 0, &mut frame).is_some() && frame.iter().any(|s| s.unsigned_abs() > 1500) {
                seen.frames.fetch_add(1, Relaxed);
            }
        });
        sub_pc.step(|_| {});
        let now = Instant::now();
        if now >= next_voice && sub_pc.connected {
            if now.duration_since(next_voice) > 4 * TICK {
                next_voice = now;
            }
            next_voice += TICK;
            if let Some(mid) = mid {
                let mut frame = [0; FRAME_SAMPLES];
                for (sample, stereo) in frame.chunks_exact_mut(2).enumerate() {
                    let pitch = if answered == 2 { 880. } else { 660. };
                    let phase = (sample + ticks as usize * FRAME) as f64 * pitch * std::f64::consts::TAU / 48_000.;
                    stereo.fill((phase.sin() * 8000.) as i16);
                }
                ticks += 1;
                let mut packet = [0; 1275];
                let size = encoder.encode(&frame, &mut packet).unwrap();
                sub_pc.voice(mid, &packet[..size], ticks, key.as_ref());
            }
        }
    }
}

struct Mediad {
    child: Child,
    input: Option<ChildStdin>,
    frames: Receiver<MediaResponse>,
    seen: Vec<MediaResponse>,
    dir: PathBuf,
    sink: PathBuf,
}

impl Mediad {
    fn start(ice: &str) -> Self {
        static STARTED: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!("tc-livekit-{}-{}", std::process::id(), STARTED.fetch_add(1, Relaxed)));
        std::fs::create_dir_all(&dir).unwrap();
        let sink = dir.join("speaker.pcm");
        let mut child = Command::new(env!("CARGO_BIN_EXE_mediad")).arg("1")
            .env("TINYCLIENT_DIR", &dir).env("TINYCLIENT_MEDIAD_AUDIO", "tone").env("TINYCLIENT_MEDIAD_SINK", &sink)
            .env("TINYCLIENT_MEDIAD_ICE", ice)
            .stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        let input = child.stdin.take();
        let mut output = child.stdout.take().unwrap();
        let (send, frames) = channel();
        std::thread::spawn(move || {
            while let Ok(frame) = read_frame::<MediaResponse>(&mut output) {
                if send.send(frame).is_err() { break }
            }
        });
        let mut mediad = Self { child, input, frames, seen: Vec::new(), dir, sink };
        mediad.event(|frame| matches!(frame, MediaResponse::Ready { .. }));
        mediad
    }

    fn event(&mut self, found: impl Fn(&MediaResponse) -> bool) -> MediaResponse {
        if let Some(at) = self.seen.iter().position(&found) {
            return self.seen.remove(at);
        }
        let deadline = Instant::now() + WAIT;
        loop {
            let within = deadline.saturating_duration_since(Instant::now());
            let frame = self.frames.recv_timeout(within).unwrap_or_else(|_| panic!("missing event, saw {:?}", self.seen));
            if found(&frame) { return frame }
            self.seen.push(frame);
        }
    }

    fn ask(&mut self, request: MediaRequest) -> MediaResponse {
        write_frame(self.input.as_mut().unwrap(), &request).unwrap();
        self.event(MediaResponse::is_reply)
    }

    fn hears(&self, hz: f64) -> bool {
        let bytes = std::fs::read(&self.sink).unwrap_or_default();
        let samples = bytes.as_chunks::<4>().0;
        let tail = &samples[samples.len().saturating_sub(4800)..];
        let (sin, cos) = tail.iter().enumerate().fold((0., 0.), |(sin, cos), (n, sample)| {
            let phase = n as f64 * hz * std::f64::consts::TAU / 48_000.;
            let sample = f64::from(i16::from_le_bytes([sample[0], sample[1]]));
            (sin + sample * phase.sin(), cos + sample * phase.cos())
        });
        2. * sin.hypot(cos) / tail.len().max(1) as f64 > 3000.
    }

    fn hang_up(&mut self) {
        self.input.take();
        let deadline = Instant::now() + WAIT;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                assert!(status.success());
                break;
            }
            assert!(Instant::now() < deadline, "mediad did not exit after hangup");
            sleep(Duration::from_millis(20));
        }
    }

}

impl Drop for Mediad {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn until(what: &str, mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !ready() {
        assert!(Instant::now() < deadline, "{what}");
        sleep(Duration::from_millis(20));
    }
}

#[test]
fn voice_renegotiates_and_takes_a_keyed_replacement_grant() {
    let first = Fake::start(false, false);
    let mut app = Mediad::start("udp");
    assert_eq!(app.ask(first.grant(false)), MediaResponse::Done);
    app.event(|frame| matches!(frame, MediaResponse::Connected { .. }));
    app.event(|frame| matches!(frame, MediaResponse::Speaking { user_id, speaking: true } if user_id == "456"));
    until("the server decodes the virtual microphone", || first.seen.frames.load(Relaxed) >= 10);
    until("the speaker plays the remote Opus", || app.hears(660.));
    until("LiveKit pings arrive", || first.seen.pings.load(Relaxed) > 0);
    until("mediad reports Opus stats over UDP", || {
        matches!(app.ask(MediaRequest::Stats), MediaResponse::Stats(stats)
            if stats.codec == "opus" && stats.path == protocol::CallPath::Udp)
    });

    first.seen.reoffer.store(true, Relaxed);
    until("the second subscriber offer is answered", || first.seen.answers.load(Relaxed) == 2);
    until("the reoffered audio is played", || app.hears(880.));
    assert_eq!(app.ask(MediaRequest::Audio { muted: true, deafened: true }), MediaResponse::Done);
    until("deafening silences the speaker", || !app.hears(880.));
    assert_eq!(app.ask(MediaRequest::Audio { muted: true, deafened: false }), MediaResponse::Done);
    until("the server sees the microphone mute", || first.seen.muted.load(Relaxed));
    sleep(Duration::from_millis(240));
    let count = first.seen.frames.load(Relaxed);
    sleep(Duration::from_millis(280));
    assert_eq!(count, first.seen.frames.load(Relaxed));

    let before = std::fs::metadata(&app.sink).unwrap().len();
    let next = Fake::start(true, true);
    assert_eq!(app.ask(next.grant(true)), MediaResponse::Done);
    app.event(|frame| matches!(frame, MediaResponse::Interrupted));
    app.event(|frame| matches!(frame, MediaResponse::Connected { .. }));
    until("the keyed room gets the existing mute", || next.seen.muted.load(Relaxed));
    assert_eq!(next.seen.frames.load(Relaxed), 0);
    app.event(|frame| matches!(frame, MediaResponse::Speaking { user_id, speaking: true } if user_id == "456"));
    until("the keyed room's Opus decrypts and plays", || app.hears(660.));
    assert!(std::fs::metadata(&app.sink).unwrap().len() > before, "the speaker stayed open");
    assert_eq!(app.ask(MediaRequest::Audio { muted: false, deafened: false }), MediaResponse::Done);
    until("the server decrypts and decodes the microphone", || next.seen.frames.load(Relaxed) >= 10);
    until("the replaced room got Leave", || first.seen.left.load(Relaxed));
    app.hang_up();
    until("the keyed room got Leave", || next.seen.left.load(Relaxed));
    first.finish();
    next.finish();
}

#[test]
fn a_lost_signal_rejoins_with_the_refreshed_token() {
    let fake = Fake::listen(false, false, true);
    let mut app = Mediad::start("tcp");
    assert_eq!(app.ask(fake.grant(false)), MediaResponse::Done);
    app.event(|frame| matches!(frame, MediaResponse::Connected { .. }));
    until("the first room publishes audio", || fake.seen.frames.load(Relaxed) >= 10);
    fake.seen.drop_signal.store(true, Relaxed);
    app.event(|frame| matches!(frame, MediaResponse::Interrupted));
    app.event(|frame| matches!(frame, MediaResponse::Connected { .. }));
    assert_eq!(fake.seen.joins.load(Relaxed), 2);
    let before = fake.seen.frames.load(Relaxed);
    until("the rejoined room publishes audio", || fake.seen.frames.load(Relaxed) > before + 10);
    until("mediad reports the TCP path", || {
        matches!(app.ask(MediaRequest::Stats), MediaResponse::Stats(stats) if stats.path == protocol::CallPath::Tcp)
    });
    app.hang_up();
    until("the rejoined room got Leave", || fake.seen.left.load(Relaxed));
    fake.finish();
}
