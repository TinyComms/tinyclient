//! Fluxer voice uses LiveKit's legacy binary /rtc signal socket and two str0m PCs. The vendored
//! LiveKit JS RTCEngine offers on the publisher and answers on the subscriber. Its FrameCryptor
//! defines the Opus transform. LiveKit v1.12's WrappedReceiver supplies plain Opus from an
//! unencrypted RED source when the subscriber answers with Opus alone.
//!
//! This client offers host UDP and active ICE-TCP. There is no TURN relay or STUN gathering.
//! On a drop, we take a fresh seat with the latest token and keep the audio devices running.

mod crypto;
mod proto;
mod signal;

use crate::audio::Audio;
use crate::cue::Clip;
use crate::framing::Conn;
use crate::hear::Limiter;
use crate::media::{self, Devices, Gate, Stream, MICROPHONE_DENIED};
use crate::opus::Encoder;
use crate::permission::{self, Microphone};
use crate::process::Processor;
use crate::session::Controls;
use crate::stats::Meter;
use crate::{out, rt, tiny, FRAME_SAMPLES};
use mio::net::{TcpStream, UdpSocket};
use mio::{Events, Interest, Poll, Registry, Token};
use protocol::{CallFailure, CallPath, Cue, LiveKitJoin, MediaResponse};
use proto::{Recv, Send, GCM, MICROPHONE, PUBLISHER, SUBSCRIBER};
use std::collections::{HashMap, HashSet};
use std::io::{self, ErrorKind};
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use str0m::change::{SdpAnswer, SdpOffer, SdpPendingOffer};
use str0m::channel::{ChannelConfig, Reliability};
use str0m::media::{Direction, Frequency, MediaData, MediaKind, MediaTime, Mid};
use str0m::net::{Protocol, Receive, TcpType};
use str0m::{Candidate, Event, IceConnectionState, Input, Output, Rtc, RtcConfig};

const TICK: Duration = Duration::from_millis(20);
const CONNECT: Duration = Duration::from_secs(12);
const SIGNAL: Token = Token(0);
const TCP_LIMIT: usize = 16;
const TRACK_LIMIT: usize = 64;
const CANDIDATE_LIMIT: usize = 64;
const NO_PATH: &str = "LiveKit call audio could not get through over UDP or ICE-TCP. Check your firewall or VPN. This client does not support TURN relay.";
const RELAY_REQUIRED: &str = "This LiveKit server requires a TURN relay, which this client does not support.";
const ENGINE: &str = "The LiveKit call engine could not start. Try again.";
const MIC: &str = "tinyclient-microphone";

pub(crate) fn valid(join: &LiveKitJoin) -> bool {
    join.url.len() <= 8192 && !join.token.is_empty() && join.token.len() <= 16384
        && join.e2ee_key.len() <= 1024 && id(&join.user_id) && signal::url(&join.url, &join.token).is_some()
}

fn id(value: &str) -> bool {
    !value.is_empty() && value.len() <= 128
}

fn user_id(identity: &str) -> Option<&str> {
    let (user, connection) = identity.strip_prefix("user_")?.split_once('_')?;
    (id(user) && id(connection)).then_some(user)
}

struct Peer {
    rtc: Rtc,
    udp: Option<(SocketAddr, UdpSocket)>,
    tcp: Option<SocketAddr>,
    streams: HashMap<SocketAddr, (Token, Conn)>,
    tcp_again: HashSet<Token>,
    udp_token: Token,
    candidates: Vec<Candidate>,
    remote_ufrag: Option<String>,
    queued: Vec<(Option<String>, Candidate)>,
    remote_count: usize,
    local_ufrag: Option<String>,
    connected: bool,
    disconnected: Option<Instant>,
    due: Instant,
}

fn ice_ufrag(sdp: &str) -> Option<&str> {
    sdp.lines().find_map(|line| line.strip_prefix("a=ice-ufrag:"))
}

impl Peer {
    fn new(ip: IpAddr, registry: &Registry, udp_token: Token) -> io::Result<Self> {
        let config = RtcConfig::new().clear_codecs().enable_opus(true, false)
            .set_reordering_size_audio(0)
            .set_reordering_timeout_audio(Some(Duration::from_millis(40)))
            .set_stats_interval(Some(Duration::from_secs(1)));
        let config = match tiny::dtls_cert() {
            Some(cert) => config.set_dtls_cert(cert),
            None => config,
        };
        let now = Instant::now();
        let mut rtc = config.build(now);
        let (udp, tcp) = tiny::transports();
        let mut candidates = Vec::new();
        let udp = if udp {
            let mut socket = if ip.is_ipv4() {
                tiny::bind_udp()?
            } else {
                let socket = std::net::UdpSocket::bind("[::]:0")?;
                socket.set_nonblocking(true)?;
                UdpSocket::from_std(socket)
            };
            registry.register(&mut socket, udp_token, Interest::READABLE)?;
            let local = SocketAddr::new(ip, socket.local_addr()?.port());
            candidates.push(Candidate::host(local, "udp").map_err(|_| io::Error::other(NO_PATH))?);
            Some((local, socket))
        } else {
            None
        };
        let tcp = if tcp {
            let local = SocketAddr::new(ip, tiny::ACTIVE_PORT);
            candidates.push(Candidate::builder().tcp().host(local).tcptype(TcpType::Active).build()
                .map_err(|_| io::Error::other(NO_PATH))?);
            Some(local)
        } else {
            None
        };
        for candidate in &candidates {
            rtc.add_local_candidate(candidate.clone());
        }
        Ok(Self {
            rtc, udp, tcp, streams: HashMap::new(), tcp_again: HashSet::new(), udp_token, candidates,
            remote_ufrag: None, queued: Vec::new(), remote_count: 0, local_ufrag: None,
            connected: false, disconnected: None, due: now,
        })
    }

    fn remote_description(&mut self, sdp: &str) {
        let ufrag = ice_ufrag(sdp).map(str::to_owned);
        if self.remote_ufrag != ufrag {
            self.remote_count = 0;
            self.remote_ufrag = ufrag;
        }
        for (ufrag, candidate) in std::mem::take(&mut self.queued) {
            if ufrag.is_none() || ufrag == self.remote_ufrag {
                self.add_remote(candidate);
            }
        }
    }

    fn add_remote(&mut self, candidate: Candidate) {
        if self.remote_count < CANDIDATE_LIMIT {
            self.remote_count += 1;
            self.rtc.add_remote_candidate(candidate);
        }
    }

    fn trickle(&mut self, message: &str) {
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Ice {
            candidate: String,
            username_fragment: Option<String>,
        }
        if message.len() > 2048 {
            return;
        }
        let Ok(ice) = serde_json::from_str::<Ice>(message) else { return };
        let Ok(candidate) = Candidate::from_sdp_string(&ice.candidate) else { return };
        if self.remote_ufrag.is_some() && (ice.username_fragment.is_none() || ice.username_fragment == self.remote_ufrag) {
            self.add_remote(candidate);
        } else if self.queued.len() < CANDIDATE_LIMIT {
            self.queued.push((ice.username_fragment, candidate));
        }
    }

    fn send_description(&mut self, socket: &mut signal::Socket, mut desc: proto::Sdp, target: i32) -> io::Result<()> {
        let sdp = std::mem::take(&mut desc.sdp);
        // These candidates are already installed in str0m. Send them after the description
        // so the server can associate them with the corresponding ICE generation.
        desc.sdp = sdp.lines().filter(|line| !line.starts_with("a=candidate:") && *line != "a=end-of-candidates")
            .map(|line| format!("{line}\r\n")).collect();
        let offer = desc.kind == "offer";
        socket.send(if offer { Send::Offer(desc) } else { Send::Answer(desc) })?;
        let ufrag = ice_ufrag(&sdp).map(str::to_owned);
        if self.local_ufrag != ufrag {
            self.local_ufrag = ufrag;
            for candidate in &self.candidates {
                socket.send(Send::Trickle(signal::trickle(candidate, &sdp, target)))?;
            }
            socket.send(Send::Trickle(proto::Trickle { target, final_candidate: true, ..Default::default() }))?;
        }
        Ok(())
    }

    fn send_packet(&mut self, registry: &Registry, proto: Protocol, to: SocketAddr, bytes: &[u8]) -> bool {
        if proto == Protocol::Udp {
            return self.udp.as_ref().is_some_and(|(_, udp)| udp.send_to(bytes, to).is_ok());
        }
        if proto != Protocol::Tcp || self.tcp.is_none() {
            return false;
        }
        if !self.streams.contains_key(&to) {
            let Some(token) = (1..=TCP_LIMIT).map(|n| Token(self.udp_token.0 + n))
                .find(|token| self.streams.values().all(|(held, _)| held != token)) else { return false };
            let Ok(mut stream) = TcpStream::connect(to) else { return false };
            let _ = stream.set_nodelay(true);
            if registry.register(&mut stream, token, Interest::READABLE | Interest::WRITABLE).is_err() {
                return false;
            }
            self.streams.insert(to, (token, Conn::new(stream)));
        }
        match self.streams.get_mut(&to).unwrap().1.send(bytes) {
            Ok(()) => true,
            Err(err) if err.kind() == ErrorKind::WouldBlock => false,
            Err(_) => {
                self.drop_tcp(registry, to);
                false
            }
        }
    }

    fn drop_tcp(&mut self, registry: &Registry, address: SocketAddr) {
        if let Some((token, mut conn)) = self.streams.remove(&address) {
            self.tcp_again.remove(&token);
            let _ = registry.deregister(&mut conn.socket);
        }
    }

    fn receive_udp(&mut self, meter: &mut Meter) {
        let Some((destination, socket)) = &self.udp else { return };
        let mut packet = [0; 2000];
        for _ in 0..64 {
            let Ok((size, source)) = socket.recv_from(&mut packet) else { break };
            rtc_packet(&mut self.rtc, meter, Protocol::Udp, source, *destination, &packet[..size]);
        }
    }

    fn receive_tcp(&mut self, registry: &Registry, token: Token, writable: bool, meter: &mut Meter) {
        let Some(destination) = self.tcp else { return };
        let Some((&source, (_, conn))) = self.streams.iter_mut().find(|(_, (held, _))| *held == token) else { return };
        let open = if writable && conn.flush().is_err() {
            Some(false)
        } else {
            conn.read_batch(8, |packet| {
                rtc_packet(&mut self.rtc, meter, Protocol::Tcp, source, destination, &packet);
            })
        };
        match open {
            Some(false) => self.drop_tcp(registry, source),
            Some(true) => { self.tcp_again.remove(&token); }
            None => { self.tcp_again.insert(token); }
        }
    }

    fn drive(&mut self, registry: &Registry, meter: &mut Meter, mut event: impl FnMut(Event)) -> io::Result<()> {
        if !self.rtc.is_alive() {
            return Err(io::Error::other(NO_PATH));
        }
        for token in std::mem::take(&mut self.tcp_again) {
            self.receive_tcp(registry, token, false, meter);
        }
        let now = Instant::now();
        if self.due <= now {
            self.rtc.handle_input(Input::Timeout(now)).map_err(|_| io::Error::other(NO_PATH))?;
        }
        for _ in 0..128 {
            match self.rtc.poll_output().map_err(|_| io::Error::other(NO_PATH))? {
                Output::Timeout(due) => {
                    self.due = due;
                    break;
                }
                Output::Transmit(packet) => {
                    if self.send_packet(registry, packet.proto, packet.destination, &packet.contents) {
                        meter.sent(packet.contents.len());
                    }
                }
                Output::Event(Event::Connected) => self.connected = true,
                Output::Event(Event::IceConnectionStateChange(IceConnectionState::Disconnected)) => {
                    self.disconnected.get_or_insert(now);
                }
                Output::Event(Event::IceConnectionStateChange(IceConnectionState::Connected | IceConnectionState::Completed)) =>
                    self.disconnected = None,
                Output::Event(event_value) => event(event_value),
            }
        }
        if self.disconnected.is_some_and(|since| since.elapsed() >= Duration::from_secs(5)) {
            return Err(io::Error::other(NO_PATH));
        }
        Ok(())
    }
}

fn rtc_packet(rtc: &mut Rtc, meter: &mut Meter, proto: Protocol, source: SocketAddr, destination: SocketAddr, bytes: &[u8]) {
    if let Ok(receive) = Receive::new(proto, source, destination, bytes) {
        let input = Input::Receive(Instant::now(), receive);
        if rtc.accepts(&input) {
            meter.received(bytes.len());
            let _ = rtc.handle_input(input);
        }
    }
}

struct Publication {
    participant: String,
    user: String,
    muted: bool,
    encryption: i32,
    subscribed: bool,
    stream: Option<Stream>,
}

struct Room {
    socket: signal::Socket,
    _signal_poll: TcpStream,
    poll: Poll,
    publisher: Peer,
    subscriber: Peer,
    primary_sub: bool,
    joined: bool,
    participant: String,
    can_publish: bool,
    microphone: Option<Mid>,
    channels_offered: bool,
    pending: Option<SdpPendingOffer>,
    publisher_offer_id: u32,
    publisher_due: Option<Instant>,
    track_sid: Option<String>,
    signaled_mute: bool,
    server_muted: bool,
    tracks: HashMap<String, Publication>,
    mids: HashMap<String, String>,
    key: Option<crypto::Key>,
    sif: Vec<u8>,
    started: Instant,
    ready: bool,
    heartbeat: Option<(Duration, Duration)>,
    next_ping: Instant,
    pong_due: Option<Instant>,
    ping_rtt: i64,
    send_count: u32,
    meter: Meter,
    uplink_loss: Option<f32>,
}

enum Action {
    Stay,
    Left,
    Rejoin,
    RelayRequired,
}

impl Room {
    fn connect(join: &LiveKitJoin) -> io::Result<Self> {
        let key = (!join.e2ee_key.is_empty()).then(|| crypto::Key::new(&join.e2ee_key));
        let (socket, ip) = signal::Socket::connect(&join.url, &join.token)?;
        let poll = Poll::new()?;
        let mut signal_poll = TcpStream::from_std(socket.tcp().try_clone()?);
        poll.registry().register(&mut signal_poll, SIGNAL, Interest::READABLE | Interest::WRITABLE)?;
        let publisher = Peer::new(ip, poll.registry(), Token(1))?;
        let subscriber = Peer::new(ip, poll.registry(), Token(2 + TCP_LIMIT))?;
        let now = Instant::now();
        Ok(Self {
            socket, _signal_poll: signal_poll, poll, publisher, subscriber,
            primary_sub: false, joined: false, participant: String::new(), can_publish: false,
            microphone: None, channels_offered: false, pending: None, publisher_offer_id: 0, publisher_due: None, track_sid: None, signaled_mute: false, server_muted: false,
            tracks: HashMap::new(), mids: HashMap::new(),
            key, sif: Vec::new(), started: now, ready: false, heartbeat: None, next_ping: now, pong_due: None,
            ping_rtt: 0, send_count: rand::random::<u32>() % 0xffff, meter: Meter::own_path(CallPath::Unknown), uplink_loss: None,
        })
    }

    fn participant(&mut self, participant: proto::Participant, own: &str) {
        if participant.sid == self.participant {
            if let Some(permission) = participant.permission {
                self.can_publish = permission.can_publish && (permission.can_publish_sources.is_empty()
                    || permission.can_publish_sources.contains(&MICROPHONE));
            }
            return;
        }
        if !id(&participant.sid) {
            return;
        }
        let user = user_id(&participant.identity).filter(|user| *user != own);
        self.tracks.retain(|sid, track| track.participant != participant.sid
            || (participant.state != proto::DISCONNECTED && user.is_some()
                && participant.tracks.iter().any(|track| track.sid == *sid && microphone(track))));
        let Some(user) = user.filter(|_| participant.state != proto::DISCONNECTED) else { return };
        for info in participant.tracks.into_iter().filter(microphone) {
            if let Some(track) = self.tracks.get_mut(&info.sid) {
                if track.participant != participant.sid {
                    continue;
                }
                if track.encryption != info.encryption || track.muted != info.muted {
                    track.stream = None;
                }
                track.encryption = info.encryption;
                track.muted = info.muted;
            } else if self.tracks.len() < TRACK_LIMIT {
                self.tracks.insert(info.sid, Publication {
                    participant: participant.sid.clone(), user: user.to_owned(), muted: info.muted,
                    encryption: info.encryption, subscribed: false, stream: None,
                });
            }
        }
    }

    fn subscribe(&mut self) -> io::Result<()> {
        let mut track_sids = Vec::new();
        for (sid, track) in &mut self.tracks {
            if !track.subscribed && !track.muted {
                track.subscribed = true;
                track_sids.push(sid.clone());
            }
        }
        if !track_sids.is_empty() {
            self.socket.send(Send::Subscribe(proto::Subscribe { track_sids, subscribe: true }))?;
        }
        Ok(())
    }

    fn start_publisher(&mut self, muted: bool) -> io::Result<()> {
        if self.pending.is_some() || self.microphone.is_some() || !self.joined {
            return Ok(());
        }
        // A publisher-primary server needs its data channels even in a listen-only room.
        if !self.can_publish && (self.primary_sub || self.channels_offered) {
            return Ok(());
        }
        self.signaled_mute = muted;
        if self.can_publish {
            self.socket.send(Send::AddTrack(proto::AddTrack {
                cid: MIC.to_owned(), name: "microphone".to_owned(), muted, disable_dtx: true,
                source: MICROPHONE, disable_red: true, encryption: if self.key.is_some() { GCM } else { 0 },
                audio_features: vec![1],
            }))?;
        }
        let mut change = self.publisher.rtc.sdp_api();
        if self.can_publish {
            self.microphone = Some(change.add_media(MediaKind::Audio, Direction::SendOnly,
                None, Some(MIC.to_owned()), None));
        }
        if !self.channels_offered {
            change.add_channel("_reliable".into());
            change.add_channel_with_config(ChannelConfig {
                label: "_lossy".into(), ordered: false,
                reliability: Reliability::MaxRetransmits { retransmits: 0 }, ..Default::default()
            });
            self.channels_offered = true;
        }
        let (offer, pending) = change.apply().ok_or_else(|| io::Error::other(ENGINE))?;
        self.pending = Some(pending);
        self.publisher_offer_id += 1;
        self.publisher_due = Some(Instant::now() + CONNECT);
        self.publisher.send_description(&mut self.socket, proto::Sdp {
            kind: "offer".to_owned(), sdp: offer.to_sdp_string(), id: self.publisher_offer_id, ..Default::default()
        }, PUBLISHER)
    }

    fn signal(&mut self, body: Recv, join: &mut LiveKitJoin, muted: bool) -> io::Result<Action> {
        match body {
            Recv::Join(info) if !self.joined => {
                if info.configuration.is_some_and(|config| config.force_relay == 2) {
                    return Ok(Action::RelayRequired);
                }
                self.joined = true;
                self.primary_sub = info.subscriber_primary;
                self.can_publish = true;
                if let Some(ours) = info.participant {
                    self.participant = ours.sid.clone();
                    self.participant(ours, &join.user_id);
                }
                if info.sif_trailer.len() <= 256 {
                    self.sif = info.sif_trailer;
                }
                if info.ping_interval > 0 && info.ping_timeout > 0 {
                    let interval = Duration::from_secs(info.ping_interval.clamp(1, 120) as u64);
                    let timeout = Duration::from_secs(info.ping_timeout.clamp(1, 180) as u64);
                    self.heartbeat = Some((interval, timeout));
                    self.next_ping = Instant::now() + interval;
                }
                for participant in info.others {
                    self.participant(participant, &join.user_id);
                }
            }
            Recv::Update(update) => {
                for participant in update.participants {
                    self.participant(participant, &join.user_id);
                }
            }
            Recv::Offer(offer) => self.answer(offer)?,
            Recv::Answer(answer) if answer.id == 0 || answer.id == self.publisher_offer_id => {
                if let Some(pending) = self.pending.take() {
                    let parsed = SdpAnswer::from_sdp_string(&answer.sdp).map_err(|_| io::Error::other("LiveKit sent an invalid publisher answer"))?;
                    self.publisher.rtc.sdp_api().accept_answer(pending, parsed)
                        .map_err(|_| io::Error::other("LiveKit and tinyclient could not agree on the microphone setup"))?;
                    self.publisher.remote_description(&answer.sdp);
                }
            }
            Recv::Trickle(trickle) => match trickle.target {
                PUBLISHER => self.publisher.trickle(&trickle.candidate_init),
                SUBSCRIBER => self.subscriber.trickle(&trickle.candidate_init),
                _ => {}
            },
            Recv::Published(published) if published.cid == MIC => {
                self.track_sid = published.track.map(|track| track.sid).filter(|sid| id(sid));
            }
            Recv::Unpublished(track) if self.track_sid.as_ref() == Some(&track.sid) => {
                self.track_sid = None;
                self.server_muted = true;
            }
            Recv::Mute(mute) if self.track_sid.as_ref() == Some(&mute.sid) => self.server_muted = mute.muted,
            Recv::RefreshToken(token) if !token.is_empty() && token.len() <= 16384 => join.token = token,
            Recv::LegacyPong(_) => self.pong_due = None,
            Recv::Pong(pong) => {
                self.pong_due = None;
                self.ping_rtt = epoch_ms().saturating_sub(pong.last_ping_timestamp).clamp(0, 180_000);
            }
            Recv::Leave(leave) => return Ok(if leave.action == 1 || leave.action == 2
                || (leave.action == 0 && leave.can_reconnect) { Action::Rejoin } else { Action::Left }),
            _ => {}
        }
        self.start_publisher(muted)?;
        self.subscribe()?;
        Ok(Action::Stay)
    }

    fn answer(&mut self, offer: proto::Sdp) -> io::Result<()> {
        if offer.sdp.lines().filter(|line| line.starts_with("m=")).count() > TRACK_LIMIT + 1 {
            return Err(io::Error::other("The LiveKit room offered too many media tracks"));
        }
        let parsed = SdpOffer::from_sdp_string(&offer.sdp).map_err(|_| io::Error::other("LiveKit sent an invalid subscriber offer"))?;
        let answer = self.subscriber.rtc.sdp_api().accept_offer(parsed)
            .map_err(|_| io::Error::other("LiveKit and tinyclient could not agree on the speaker setup"))?;
        self.subscriber.remote_description(&offer.sdp);
        self.mids = track_mids(&offer);
        self.subscriber.send_description(&mut self.socket, proto::Sdp {
            kind: "answer".to_owned(), sdp: answer.to_sdp_string(), id: offer.id, ..Default::default()
        }, SUBSCRIBER)
    }

    fn ping(&mut self, now: Instant) -> io::Result<()> {
        if self.pong_due.is_some_and(|due| now >= due) {
            return Err(io::Error::other("The LiveKit voice server stopped answering pings"));
        }
        if let Some((interval, timeout)) = self.heartbeat.filter(|_| now >= self.next_ping) {
            self.next_ping = now + interval;
            self.pong_due.get_or_insert(now + timeout);
            let timestamp = epoch_ms();
            self.socket.send(Send::LegacyPing(timestamp))?;
            self.socket.send(Send::Ping(proto::Ping { timestamp, rtt: self.ping_rtt }))?;
        }
        Ok(())
    }

    fn step(&mut self, join: &mut LiveKitJoin, controls: &Controls) -> io::Result<Action> {
        let muted = controls.muted.load(Ordering::Relaxed);
        for _ in 0..32 {
            let Some(response) = self.socket.read()? else { break };
            if let Some(body) = response.body {
                match self.signal(body, join, muted)? {
                    Action::Stay => {}
                    action => return Ok(action),
                }
            }
        }
        if let Some(sid) = &self.track_sid {
            if muted != self.signaled_mute && (!self.server_muted || muted) {
                self.socket.send(Send::Mute(proto::Mute { sid: sid.clone(), muted }))?;
                self.signaled_mute = muted;
            }
        }
        self.ping(Instant::now())?;
        self.socket.flush()?;
        let registry = self.poll.registry();
        let deafened = controls.deafened.load(Ordering::Relaxed);
        self.publisher.receive_udp(&mut self.meter);
        self.subscriber.receive_udp(&mut self.meter);
        let mut stats_events = Vec::new();
        self.publisher.drive(registry, &mut self.meter, |event| {
            if matches!(event, Event::PeerStats(_) | Event::MediaEgressStats(_)) {
                stats_events.push(event);
            }
        })?;
        let tracks = &mut self.tracks;
        let (mids, key, sif) = (&self.mids, self.key.as_ref(), &self.sif);
        self.subscriber.drive(registry, &mut self.meter, |event| match event {
            Event::MediaData(data) if !deafened => hear(tracks, mids, key, sif, data),
            Event::PeerStats(_) => stats_events.push(event),
            _ => {}
        })?;
        for event in stats_events {
            match event {
                Event::PeerStats(stats) => {
                    let pair = stats.selected_candidate_pair.as_ref();
                    self.meter.round_trip(pair.and_then(|pair| pair.current_round_trip_time), stats.rtt);
                    if let Some(pair) = pair {
                        self.meter.path = if pair.protocol == Protocol::Udp { CallPath::Udp } else { CallPath::Tcp };
                    }
                }
                Event::MediaEgressStats(stats) if Some(stats.mid) == self.microphone && self.meter.spoke(stats.packets) => {
                    self.uplink_loss = stats.loss;
                    self.meter.path_loss(stats.loss, None);
                    if let Some(remote) = stats.remote {
                        self.meter.uplink_jitter(remote.jitter);
                    }
                }
                _ => {}
            }
        }
        let primary = if self.primary_sub { &self.subscriber } else { &self.publisher };
        if !self.ready && self.joined && primary.connected {
            self.ready = true;
        }
        if !self.ready && self.started.elapsed() >= CONNECT {
            return Err(io::Error::other(if self.joined { NO_PATH } else { "LiveKit did not admit this voice call in time" }));
        }
        if self.publisher_due.is_some_and(|due| Instant::now() >= due) {
            if !self.publisher.connected {
                return Err(io::Error::other(NO_PATH));
            }
            if self.pending.is_some() || (self.microphone.is_some() && self.track_sid.is_none() && self.can_publish && !self.server_muted) {
                return Err(io::Error::other("LiveKit did not accept the microphone in time"));
            }
            self.publisher_due = None;
        }
        Ok(Action::Stay)
    }

    fn wait(&mut self, events: &mut Events, tick: Instant) -> io::Result<()> {
        let due = if self.publisher.tcp_again.is_empty() && self.subscriber.tcp_again.is_empty() {
            tick.min(self.publisher.due).min(self.subscriber.due)
        } else {
            Instant::now()
        };
        let within = due.saturating_duration_since(Instant::now()).max(Duration::from_millis(1));
        match self.poll.poll(events, Some(within)) {
            Ok(()) => {}
            Err(err) if err.kind() == ErrorKind::Interrupted => return Ok(()),
            Err(err) => return Err(err),
        }
        for event in events.iter().filter(|event| event.token().0 > 1) {
            let peer = if event.token().0 < self.subscriber.udp_token.0 { &mut self.publisher } else { &mut self.subscriber };
            peer.receive_tcp(self.poll.registry(), event.token(), event.is_writable(), &mut self.meter);
        }
        Ok(())
    }

    fn send_opus(&mut self, opus: &[u8], time: MediaTime, dbov: i8, voice: bool) {
        let Some(mid) = self.microphone else { return };
        if self.server_muted || !self.can_publish || !self.publisher.connected || self.track_sid.is_none() {
            return;
        }
        let payload = if let Some(key) = &self.key {
            let Some(stream) = self.publisher.rtc.direct_api().stream_tx_by_mid(mid, None).map(|stream| stream.ssrc()) else { return };
            self.send_count = self.send_count.wrapping_add(1);
            let Some(wire) = key.seal(opus, *stream, time.numer() as u32, self.send_count) else { return };
            wire
        } else {
            opus.to_vec()
        };
        let Some(writer) = self.publisher.rtc.writer(mid) else { return };
        let Some(pt) = writer.payload_params().next().map(|params| params.pt()) else { return };
        let _ = writer.audio_level(dbov, voice).write(pt, Instant::now(), time, payload);
    }

    fn leave(&mut self) {
        let _ = self.socket.send(Send::Leave(proto::Leave { reason: 1, ..Default::default() }));
        self.socket.close();
    }
}

fn microphone(track: &proto::Track) -> bool {
    track.kind == proto::AUDIO && track.source == MICROPHONE && id(&track.sid)
}

fn track_mids(offer: &proto::Sdp) -> HashMap<String, String> {
    // Older servers use the SDP msid. Pion may put it on the SSRC instead of the m-line.
    let mut result = HashMap::new();
    for section in offer.sdp.split("\nm=").skip(1).filter(|section| section.starts_with("audio ")) {
        let Some(mid) = section.lines().find_map(|line| line.strip_prefix("a=mid:")) else { continue };
        let msid = section.lines().find_map(|line| {
            line.strip_prefix("a=msid:").or_else(|| line.strip_prefix("a=ssrc:")?.split_once(" msid:").map(|(_, msid)| msid))
        });
        let track = offer.mid_to_track_id.get(mid).map(String::as_str).or_else(|| {
            let mut fields = msid?.split_ascii_whitespace();
            let stream = fields.next()?;
            stream.split_once('|').map(|(_, track)| track).filter(|track| track.starts_with("TR_"))
                .or_else(|| fields.next())
        });
        if let Some(track) = track.filter(|track| id(track)) {
            result.insert(mid.to_owned(), track.to_owned());
        }
    }
    result
}

fn hear(tracks: &mut HashMap<String, Publication>, mids: &HashMap<String, String>, key: Option<&crypto::Key>, sif: &[u8], data: MediaData) {
    let Some(track) = mids.get(&*data.mid).and_then(|sid| tracks.get_mut(sid)) else { return };
    if !track.subscribed || track.muted || data.data.len() > 1500 {
        return;
    }
    let opus = match track.encryption {
        0 => data.data.to_vec(),
        GCM => {
            let Some(opus) = crypto::open(key, &data.data, sif) else { return };
            opus
        }
        _ => return,
    };
    if track.stream.is_none() {
        track.stream = Stream::clocked();
    }
    if let Some(stream) = &mut track.stream {
        stream.packet_at(data.time.numer(), data.network_time, opus, false);
    }
}

fn epoch_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as i64
}

fn speaking(user_id: &str, speaking: bool) {
    out::send(&MediaResponse::Speaking { user_id: user_id.to_owned(), speaking });
}

struct Sound {
    audio: Audio,
    devices: Devices,
    encoder: Encoder,
    encoder_audio_app: bool,
    gate: Gate,
    processor: Processor,
    limiter: Limiter,
    cues: Vec<Clip>,
    heard: HashSet<String>,
    self_speaking: bool,
    ticks: u64,
    levels: (u8, u8),
}

impl Sound {
    fn new(audio: Audio, controls: &Controls, unasked: bool) -> Self {
        let quality = controls.quality();
        let Some(encoder) = Encoder::voice_quality(quality) else { out::fail(CallFailure::Engine, ENGINE) };
        media::announce(&audio);
        Self {
            audio, devices: Devices::start(unasked), encoder, encoder_audio_app: quality.prefer_audio_application(),
            gate: Gate::default(), processor: Processor::new(), limiter: Limiter::default(), cues: Vec::new(),
            heard: HashSet::new(), self_speaking: false, ticks: 0, levels: (0, 0),
        }
    }

    fn encode(&mut self, room: &mut Room, frame: &[i16; FRAME_SAMPLES], tick: u64, voice: bool) {
        let mut packet = [0; 1275];
        if let Some(len) = self.encoder.encode(frame, &mut packet) {
            let (dbov, voice) = if len > 2 { (tiny::dbov(frame), voice) } else { (-127, false) };
            let time = MediaTime::new(tick * crate::FRAME as u64, Frequency::FORTY_EIGHT_KHZ);
            room.send_opus(&packet[..len], time, dbov, voice);
        }
    }

    fn tick(&mut self, mut room: Option<&mut Room>, controls: &Controls, join: &LiveKitJoin) {
        self.ticks += 1;
        let mut mix = [0; FRAME_SAMPLES];
        let mut input = 0;
        let mut heard = HashSet::new();
        let mut talking = false;
        if let Some(room) = room.as_deref_mut().filter(|room| room.ready) {
            let quality = controls.quality();
            if quality.prefer_audio_application() != self.encoder_audio_app {
                if let Some(encoder) = Encoder::voice_quality(quality) {
                    self.encoder = encoder;
                    self.encoder_audio_app = quality.prefer_audio_application();
                }
            }
            if let Some(loss) = room.uplink_loss.take() {
                self.encoder.set_loss(loss);
            }
            self.encoder.set_bitrate(controls.bitrate().or_else(|| (join.kbps > 0).then(|| join.kbps.clamp(6, 510) as i32 * 1000)));
            let mut frame = [0; FRAME_SAMPLES];
            let (step, captured) = media::listen(controls, &mut self.audio, &mut self.processor, &mut self.gate, &mut frame);
            input = captured;
            talking = self.gate.talking() && room.track_sid.is_some() && room.publisher.connected
                && room.can_publish && !room.server_muted;
            // The server already got the microphone mute. Leave the speech gate to handle
            // short pauses and push-to-talk without an extra round trip.
            step.frames(self.ticks, |frame, tick, voice| self.encode(room, frame, tick, voice));
            let ear = controls.ear();
            let deafened = controls.deafened.load(Ordering::Relaxed);
            let ducked = ear.ducking(room.tracks.values().filter_map(|track| Some((track.user.as_str(), track.stream.as_ref()?.speaking()))));
            for track in room.tracks.values_mut() {
                let Some(stream) = &mut track.stream else { continue };
                if deafened {
                    stream.drop_audio();
                }
                let loud = if !deafened {
                    if let Some(frame) = stream.pull(&"LiveKit microphone") {
                        stream.mix_into(&mut mix, &frame, ear.factor(&track.user, ducked));
                        crate::audio::level(&frame) >= 25
                    } else {
                        false
                    }
                } else {
                    false
                };
                stream.hear(loud);
                if stream.speaking() && !deafened {
                    heard.insert(track.user.clone());
                }
            }
        } else {
            self.audio.listen(false);
            self.gate = Gate::default();
        }
        if talking != self.self_speaking {
            self.self_speaking = talking;
            speaking(&join.user_id, talking);
        }
        for user in self.heard.difference(&heard) {
            speaking(user, false);
        }
        for user in heard.difference(&self.heard) {
            speaking(user, true);
        }
        self.heard = heard;
        let output = media::mixdown(&mix, controls, &mut self.cues, &mut self.audio, &mut self.processor, &mut self.limiter);
        if self.ticks.is_multiple_of(5) && controls.metering() && self.levels != (input, output) {
            self.levels = (input, output);
            out::send(&MediaResponse::Levels { input, output });
        }
        if self.ticks.is_multiple_of(50) {
            self.audio.log_glitches();
            if let Some(room) = room.filter(|room| room.ready) {
                room.meter.troubles = self.audio.troubles();
                controls.publish_stats(room.meter.second(room.tracks.values_mut().filter_map(|track| Some(track.stream.as_mut()?.counts()))));
            }
            if let Err((reason, detail)) = self.devices.permission() {
                out::fail(reason, detail);
            }
        }
        if let Err((reason, detail)) = self.devices.service(&mut self.audio, controls, self.ticks) {
            out::fail(reason, detail);
        }
    }

    fn clear_speakers(&mut self, own: &str) {
        for user in self.heard.drain() {
            speaking(&user, false);
        }
        if std::mem::take(&mut self.self_speaking) {
            speaking(own, false);
        }
        self.gate = Gate::default();
    }
}

fn connecting(join: &LiveKitJoin) -> io::Result<std::sync::mpsc::Receiver<io::Result<Room>>> {
    let join = join.clone();
    let (send, receive) = std::sync::mpsc::sync_channel(1);
    out::spawn(std::thread::Builder::new().name("livekit-connect".to_owned()), move || {
        if let Err(std::sync::mpsc::SendError(Ok(mut room))) = send.send(Room::connect(&join)) {
            room.leave();
        }
    })?;
    Ok(receive)
}

pub(crate) fn run(mut join: LiveKitJoin, controls: Arc<Controls>) {
    let _audio_session = crate::platform::call_audio();
    let _timer = rt::FineTimer::hold();
    rt::tick_thread();
    let unasked = if Audio::simulated() { false } else {
        match permission::microphone() {
            Some(Microphone::Denied) => out::fail(CallFailure::Audio, MICROPHONE_DENIED),
            Some(Microphone::Unasked) => true,
            _ => false,
        }
    };
    let mut opening = tiny::open_beside_connecting(&controls);
    let mut sound: Option<Sound> = None;
    let mut events = Events::with_capacity(64);
    let mut room: Option<Room> = None;
    let mut connecting_room = None;
    let mut stale = false;
    let mut retry_at = Instant::now();
    let mut tick = retry_at;
    let mut failures = 0;
    let mut was_up = false;
    let mut interrupted = false;
    while !controls.hangup.load(Ordering::Relaxed) {
        let now = Instant::now();
        let grant = controls.livekit_join.lock().unwrap().take();
        if let Some(grant) = grant {
            if let Some(mut old) = room.take() {
                old.leave();
            }
            if let Some(sound) = &mut sound {
                sound.clear_speakers(&join.user_id);
            }
            stale = connecting_room.is_some();
            join = grant;
            failures = 0;
            retry_at = now;
            if was_up && !interrupted {
                controls.cue(Cue::Lost);
                out::send(&MediaResponse::Interrupted);
                interrupted = true;
            }
        }
        let mut lost = None;
        if let Some(rx) = &connecting_room {
            match std::sync::mpsc::Receiver::try_recv(rx) {
                Ok(result) => {
                    connecting_room = None;
                    if !std::mem::take(&mut stale) {
                        match result {
                            Ok(open) => room = Some(open),
                            Err(err) => lost = Some(err),
                        }
                    } else if let Ok(mut old) = result {
                        old.leave();
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    connecting_room = None;
                    if !std::mem::take(&mut stale) {
                        lost = Some(io::Error::other(ENGINE));
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        if let Some(active) = &mut room {
            let ready = active.ready;
            match active.step(&mut join, &controls) {
                Ok(Action::Stay) => {}
                Ok(Action::Left) => {
                    room = None;
                    break;
                }
                Ok(Action::RelayRequired) => {
                    active.leave();
                    out::fail(CallFailure::Refused, RELAY_REQUIRED);
                }
                Ok(Action::Rejoin) => lost = Some(io::Error::other("LiveKit asked the voice call to reconnect")),
                Err(err) => lost = Some(err),
            }
            if active.ready && !ready && lost.is_none() {
                if sound.is_none() {
                    let opened = match opening.take().and_then(|opening| opening.recv().ok()) {
                        Some(opened) => opened,
                        None => {
                            let (input, output) = controls.take_chosen();
                            Audio::open(input, output)
                        }
                    };
                    match opened {
                        Ok(audio) => sound = Some(Sound::new(audio, &controls, unasked)),
                        Err(err) => {
                            active.leave();
                            let (reason, detail) = media::failure(err);
                            out::fail(reason, detail);
                        }
                    }
                }
                if interrupted {
                    if let Some(sound) = &mut sound {
                        // Opus FEC can copy part of the previous frame. Start a fresh encoder
                        // so the new room cannot recover audio from the old one.
                        let quality = controls.quality();
                        let Some(encoder) = Encoder::voice_quality(quality) else {
                            active.leave();
                            out::fail(CallFailure::Engine, ENGINE);
                        };
                        sound.encoder = encoder;
                        sound.encoder_audio_app = quality.prefer_audio_application();
                    }
                    controls.cue(Cue::Back);
                }
                interrupted = false;
                was_up = true;
                out::send(&MediaResponse::Connected { ssrc: 0, dave_version: 0 });
            }
            // A room that lasted has earned a fresh retry budget. Rapid connect/drop cycles
            // must still run out.
            if active.ready && active.started.elapsed() > Duration::from_secs(30) {
                failures = 0;
            }
        }
        if let Some(err) = lost {
            room = None;
            failures += 1;
            if failures >= 4 {
                let detail = if err.to_string() == NO_PATH {
                    NO_PATH
                } else if was_up {
                    "The LiveKit voice connection could not be restored. Try leaving and joining the call again."
                } else {
                    "LiveKit could not connect this voice call. Check the voice server address or try joining again."
                };
                out::fail(CallFailure::Lost, detail);
            }
            if !interrupted {
                controls.cue(Cue::Lost);
                out::send(&MediaResponse::Interrupted);
                interrupted = true;
            }
            retry_at = now + Duration::from_millis(250 << (failures - 1));
        }
        if room.is_none() && connecting_room.is_none() && now >= retry_at {
            match connecting(&join) {
                Ok(rx) => connecting_room = Some(rx),
                Err(_) => out::fail(CallFailure::Engine, ENGINE),
            }
        }
        if now >= tick {
            if let Some(sound) = &mut sound {
                sound.tick(room.as_mut(), &controls, &join);
            }
            tick += TICK;
            if tick <= now {
                tick = now + TICK;
            }
            // The encoder just queued RTP. Let str0m send it before waiting for another tick.
            if room.as_ref().is_some_and(|room| room.ready) {
                continue;
            }
        }
        if let Some(active) = &mut room {
            if active.wait(&mut events, tick).is_err() {
                // The socket could not be polled. Treat it like a read failure on the next turn.
                active.publisher.rtc.disconnect();
            }
        } else {
            std::thread::sleep(tick.saturating_duration_since(Instant::now()));
        }
    }
    if let Some(room) = &mut room {
        room.leave();
    }
    if let Some(sound) = &mut sound {
        sound.clear_speakers(&join.user_id);
        media::finish_cue(&controls, &mut sound.cues, &mut sound.audio);
        media::sign_off(&sound.audio);
        sound.devices.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fluxer_identity() {
        assert_eq!(user_id("user_123_abc"), Some("123"));
        assert_eq!(user_id("user_123_xyz_extra"), Some("123"));
        assert_eq!(user_id("user_123"), None);
        assert_eq!(user_id("user__xyz"), None);
        assert_eq!(user_id("user_123_"), None);
        assert_eq!(user_id("bot_123_xyz"), None);
    }

    #[test]
    fn legacy_and_explicit_track_ids() {
        let offer = proto::Sdp {
            sdp: "v=0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=mid:0\r\na=ssrc:10 msid:PA_room|TR_a old\r\n\
                  m=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=mid:1\r\na=msid:PA_room old\r\n".into(),
            mid_to_track_id: HashMap::from([("1".into(), "TR_b".into())]),
            ..Default::default()
        };
        assert_eq!(track_mids(&offer), HashMap::from([("0".into(), "TR_a".into()), ("1".into(), "TR_b".into())]));
    }
}
