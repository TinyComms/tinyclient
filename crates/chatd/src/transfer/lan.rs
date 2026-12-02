//! The direct connection on the local network, and how the two devices first reach each other.
//!
//! The device that shows a code listens on an ephemeral TCP port (`0.0.0.0:0`) and, through one of
//! its Tiny servers, a relay mailbox; the one that scans or pastes it tries every LAN address the
//! code names at once for 1.5 s, then the relay (Happy Eyeballs). A frame is
//! `u32_be len || type || body` (`e2ee::transfer::write_frame`), capped before its body is read.
//!
//! Anyone on the LAN can connect and send a handshake. A code's pending half is therefore only
//! borrowed for each one (`TransferPending::accept`) and spent once the first message from the
//! other device opens on one connection. The new device always speaks first (`HelloNew`), so
//! whichever side listens, the first message from its peer authenticates the connection.

use super::{
    discovery, e2ee_words, lock, next_message, relay, spawn, BulkFile, BulkSpec, Link, Pending, Session, PERSON, STEP,
};
use e2ee::transfer::{
    self as wire, FrameType, HandshakeInit, LanPake, TransferChannel, TransferCode, TransferPending, TransferRole, TransferWire,
    HANDSHAKE_LEN, PAKE_CONFIRM_LEN, PAKE_MESSAGE_LEN,
};
use protocol::{DeviceTransferPhase, DeviceTransferRole, DeviceTransferTransport};
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use e2ee::Zeroizing;

/// How long one LAN address is tried before the relay.
pub const HAPPY_EYEBALLS: Duration = Duration::from_millis(1500);
/// How long a connection may take to say its handshake.
const HANDSHAKE_WAIT: Duration = Duration::from_secs(10);
/// A write that takes longer than this has lost the other device.
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);
/// LAN connections handled at once while waiting: a flood on the LAN cannot take every thread.
const MAX_CANDIDATES: usize = 8;
/// Wrong PINs one shown code allows. After that the PIN is gone for this code; the code itself
/// (scanned or pasted) still pairs, and a new code brings a new PIN.
const MAX_WRONG_PINS: usize = 5;
/// One bulk frame's payload.
const BULK_CHUNK: usize = 64 * 1024;

/// This machine's LAN addresses, best first: the one each private range (and the default route)
/// would leave by, as UDP "connects" find them without sending anything. No loopback, nothing
/// unspecified, no link-local.
pub fn local_ips() -> Vec<IpAddr> {
    let mut found = Vec::new();
    let probes: [(IpAddr, &str); 5] = [
        (IpAddr::V4(Ipv4Addr::UNSPECIFIED), "192.0.2.1:9"),
        (IpAddr::V4(Ipv4Addr::UNSPECIFIED), "10.255.255.254:9"),
        (IpAddr::V4(Ipv4Addr::UNSPECIFIED), "172.31.255.254:9"),
        (IpAddr::V4(Ipv4Addr::UNSPECIFIED), "192.168.255.254:9"),
        (IpAddr::V6(Ipv6Addr::UNSPECIFIED), "[2001:db8::1]:9"),
    ];
    for (bind, target) in probes {
        let Ok(socket) = UdpSocket::bind(SocketAddr::new(bind, 0)) else {
            continue;
        };
        if socket.connect(target).is_err() {
            continue;
        }
        let Ok(local) = socket.local_addr() else {
            continue;
        };
        let ip = local.ip();
        let usable = match ip {
            IpAddr::V4(v4) => !v4.is_loopback() && !v4.is_unspecified() && !v4.is_link_local() && !v4.is_broadcast(),
            IpAddr::V6(v6) => !v6.is_loopback() && !v6.is_unspecified() && (v6.segments()[0] & 0xffc0) != 0xfe80,
        };
        if usable && !found.contains(&ip) {
            found.push(ip);
        }
    }
    found
}

// ---------------------------------------------------------------------------------------------
// The link.

/// A LAN connection: frames are read on a thread of their own, so a wait can be cut short.
pub(crate) struct LanLink {
    stream: TcpStream,
    frames: Receiver<Result<(FrameType, Vec<u8>), String>>,
    closed: bool,
}

impl LanLink {
    pub(crate) fn new(stream: TcpStream) -> Result<LanLink, String> {
        let lost = |err: std::io::Error| format!("The connection to the other device failed: {err}");
        stream.set_nodelay(true).map_err(lost)?;
        stream.set_write_timeout(Some(WRITE_TIMEOUT)).map_err(lost)?;
        let mut reader = stream.try_clone().map_err(lost)?;
        // An idle connection ends on its own once no step could still be waiting on it.
        reader.set_read_timeout(Some(PERSON + STEP)).map_err(lost)?;
        let (tell, frames) = mpsc::sync_channel::<Result<(FrameType, Vec<u8>), String>>(64);
        spawn("transfer-lan-read", move || loop {
            match wire::read_frame(&mut reader) {
                Ok(frame) => {
                    if tell.send(Ok(frame)).is_err() {
                        return;
                    }
                }
                Err(err) => {
                    let _ = tell.send(Err(match err {
                        e2ee::Error::Io(_) => "The connection to the other device was lost.".to_owned(),
                        _ => "The other device sent something that is not a transfer frame.".to_owned(),
                    }));
                    return;
                }
            }
        });
        Ok(LanLink { stream, frames, closed: false })
    }

    pub(crate) fn send_frame(&mut self, kind: FrameType, body: &[u8]) -> Result<(), String> {
        wire::write_frame(&mut self.stream, kind, body).map_err(|_| "The connection to the other device was lost.".to_owned())?;
        self.stream.flush().map_err(|_| "The connection to the other device was lost.".to_owned())
    }

    pub(crate) fn recv_frame(&mut self, wait: Duration) -> Result<Option<(FrameType, Vec<u8>)>, String> {
        match self.frames.recv_timeout(wait) {
            Ok(frame) => frame.map(Some),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => Err("The connection to the other device was lost.".to_owned()),
        }
    }

    /// The next handshake frame, `wait` at most.
    fn handshake(&mut self, wait: Duration) -> Result<Vec<u8>, String> {
        match self.recv_frame(wait)? {
            Some((FrameType::Handshake, body)) => Ok(body),
            Some(_) => Err("The other device did not start with a handshake.".to_owned()),
            None => Err("The other device did not answer.".to_owned()),
        }
    }
}

impl Link for LanLink {
    fn transport(&self) -> DeviceTransferTransport {
        DeviceTransferTransport::Lan
    }

    fn send(&mut self, channel: &mut TransferChannel, message: &TransferWire) -> Result<(), String> {
        let sealed = channel.send(message).map_err(e2ee_words)?;
        self.send_frame(FrameType::Control, &sealed)
    }

    fn recv(&mut self, channel: &mut TransferChannel, wait: Duration) -> Result<Option<TransferWire>, String> {
        match self.recv_frame(wait)? {
            None => Ok(None),
            Some((FrameType::Control, body)) => channel.receive(&body).map(Some).map_err(e2ee_words),
            Some(_) => Err("The other device sent something out of turn, so the transfer was stopped.".to_owned()),
        }
    }

    fn fits(&self, plaintext: usize) -> bool {
        plaintext <= wire::MAX_CONTROL_PLAINTEXT
    }

    fn deliver(&mut self, channel: &mut TransferChannel, control: &TransferWire, bulk: &[BulkFile], moved: &dyn Fn(u64)) -> Result<(), String> {
        self.send(channel, control)?;
        let mut done = 0u64;
        let mut body = Vec::with_capacity(4 + BULK_CHUNK);
        for file in bulk {
            let mut input = std::fs::File::open(&file.path).map_err(|err| format!("A file to send could not be read: {err}"))?;
            let mut chunk = vec![0u8; BULK_CHUNK];
            let mut sent = 0u64;
            loop {
                let n = input.read(&mut chunk).map_err(|err| format!("A file to send could not be read: {err}"))?;
                if n == 0 {
                    break;
                }
                body.clear();
                body.extend_from_slice(&file.stream_id.to_be_bytes());
                body.extend_from_slice(&chunk[..n]);
                self.send_frame(FrameType::BulkChunk, &body)?;
                sent += n as u64;
                done += n as u64;
                moved(done);
            }
            if sent != file.bytes {
                return Err("A file changed while it was being sent.".to_owned());
            }
        }
        Ok(())
    }

    fn receive_bulk(&mut self, specs: &[BulkSpec], dir: &Path, moved: &dyn Fn(u64)) -> Result<(), String> {
        let mut done = 0u64;
        for spec in specs {
            let path = spec.path(dir);
            let mut out = protocol::private::create(&path).map_err(|err| format!("The staging folder could not be written: {err}"))?;
            let mut hasher = Sha256::new();
            let mut got = 0u64;
            while got < spec.bytes {
                let Some((kind, body)) = self.recv_frame(STEP)? else {
                    return Err("The other device stopped sending.".to_owned());
                };
                if kind != FrameType::BulkChunk || body.len() < 5 {
                    return Err("The other device sent something out of turn, so the transfer was stopped.".to_owned());
                }
                let id = u32::from_be_bytes([body[0], body[1], body[2], body[3]]);
                let data = &body[4..];
                if id != spec.stream_id || got + data.len() as u64 > spec.bytes {
                    return Err("A file that came does not match what the other device said it is.".to_owned());
                }
                out.write_all(data).map_err(|err| format!("The staging folder could not be written: {err}"))?;
                hasher.update(data);
                got += data.len() as u64;
                done += data.len() as u64;
                moved(done);
            }
            out.flush().map_err(|err| format!("The staging folder could not be written: {err}"))?;
            let sum: [u8; 32] = hasher.finalize().into();
            if !same_sum(&sum, &spec.sha256) {
                return Err("A file that came does not match its checksum, so nothing was taken in.".to_owned());
            }
        }
        Ok(())
    }

    fn close(&mut self) {
        if !self.closed {
            self.closed = true;
            let _ = self.stream.shutdown(std::net::Shutdown::Both);
        }
    }
}

impl Drop for LanLink {
    fn drop(&mut self) {
        self.close();
    }
}

/// Equal, compared without stopping at the first difference.
pub(crate) fn same_sum(a: &[u8; 32], b: &[u8; 32]) -> bool {
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

// ---------------------------------------------------------------------------------------------
// The device that shows the code.

/// A connection that authenticated: the first message from the other device opened on it.
pub(crate) struct Won {
    pub link: Box<dyn Link>,
    pub channel: TransferChannel,
    pub first: TransferWire,
    pub hello_sent: bool,
}

/// Listens (LAN, relay mailbox, beacon) as the device in `role`, shows the code, and runs the
/// transfer on a thread of its own once one connection authenticates.
pub(crate) fn start_initiator(session: &Arc<Session>, role: TransferRole) -> Result<(), String> {
    let options = session.options.clone();
    let listener = if options.lan {
        Some(TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0)).map_err(|err| format!("This device could not listen on the network: {err}"))?)
    } else {
        None
    };
    let port = match &listener {
        Some(listener) => listener.local_addr().map_err(|err| err.to_string())?.port(),
        None => 0,
    };
    let mut lan = Vec::new();
    if port != 0 {
        let ips = options.lan_ips.clone().unwrap_or_else(local_ips);
        for ip in ips.into_iter().take(wire::MAX_LAN_ADDRS.saturating_sub(options.extra_lan.len())) {
            lan.push(SocketAddr::new(ip, port));
        }
    }
    lan.extend(options.extra_lan.iter().copied());
    lan.truncate(wire::MAX_LAN_ADDRS);
    let mailbox = if options.relay { relay::open_any(session.host.as_ref()) } else { None };
    let relay_url = mailbox.as_ref().map(|mailbox| mailbox.url().to_owned());
    if lan.is_empty() && relay_url.is_none() {
        return Err("This device isn't on a network another device can reach, and none of its Tiny servers relays transfers. Use a transfer file instead.".to_owned());
    }
    let pending = TransferPending::create(role, lan.clone(), relay_url).map_err(e2ee_words)?;
    let pending = Arc::new(Pending { pending, spent: AtomicBool::new(false) });
    let discovery = options.discovery && listener.is_some();
    let pin = if discovery { Some(wire::generate_pin().map_err(e2ee_words)?) } else { None };
    let code = pending.code().encode();
    let expires_at = super::now_secs() + wire::CODE_TTL.as_secs() as i64;
    {
        let mut inner = session.inner();
        inner.pin = pin.clone();
    }
    session.show(|view| {
        view.phase = DeviceTransferPhase::Waiting;
        view.code = code.to_string();
        view.expires_at = expires_at;
        view.pin = pin.as_ref().map(|pin| pin.to_string()).unwrap_or_default();
        view.lan_discovery = discovery;
        view.transport = None;
    });
    let stop = Arc::new(AtomicBool::new(false));
    let (tell, won) = mpsc::sync_channel::<Won>(1);
    if let Some(listener) = listener {
        let session_id = pending.code().session_id;
        {
            let (session, pending, stop, tell) = (session.clone(), pending.clone(), stop.clone(), tell.clone());
            spawn("transfer-listen", move || accept_loop(&session, listener, &pending, role, &stop, &tell));
        }
        if discovery {
            let (session, stop) = (session.clone(), stop.clone());
            let ipc_role = if role == TransferRole::Old { DeviceTransferRole::Old } else { DeviceTransferRole::New };
            spawn("transfer-beacon", move || {
                let (label, os) = (session.host.device_label(), session.host.os());
                discovery::beacon(session.options.discovery_port, session_id, ipc_role, &label, &os, port, stop)
            });
        }
    }
    if let Some(mailbox) = &mailbox {
        let (session, pending, stop, tell, mailbox) = (session.clone(), pending.clone(), stop.clone(), tell.clone(), mailbox.clone());
        spawn("transfer-relay-wait", move || relay::wait_initiator(&session, mailbox, &pending, role, &stop, &tell));
    }
    drop(tell);
    let session = session.clone();
    spawn("transfer", move || {
        let deadline = Instant::now() + wire::CODE_TTL;
        let winner = loop {
            if session.stopped() {
                break Err(super::STOPPED.to_owned());
            }
            match won.recv_timeout(Duration::from_millis(250)) {
                Ok(winner) => break Ok(winner),
                Err(RecvTimeoutError::Timeout) if Instant::now() < deadline => {}
                Err(RecvTimeoutError::Timeout) => break Err("The code ran out. Show a new one.".to_owned()),
                Err(RecvTimeoutError::Disconnected) => break Err("Nothing is listening for the other device any more.".to_owned()),
            }
        };
        stop.store(true, Ordering::SeqCst);
        match winner {
            Ok(Won { link, channel, first, hello_sent }) => {
                // The code is spent: drop its pending half (and its key) now.
                drop(pending);
                let relayed = link.transport() == DeviceTransferTransport::Relay;
                super::converse(&session, link, channel, Some(first), hello_sent);
                // The mailbox goes whichever way the devices talked.
                if !relayed {
                    if let Some(mailbox) = mailbox {
                        mailbox.delete();
                    }
                }
            }
            Err(why) => {
                if let Some(mailbox) = mailbox {
                    mailbox.delete();
                }
                session.fail(&why);
            }
        }
    });
    Ok(())
}

fn accept_loop(session: &Arc<Session>, listener: TcpListener, pending: &Arc<Pending>, role: TransferRole, stop: &Arc<AtomicBool>, tell: &SyncSender<Won>) {
    if listener.set_nonblocking(true).is_err() {
        return;
    }
    let busy = Arc::new(AtomicUsize::new(0));
    let wrong = Arc::new(AtomicUsize::new(0));
    while !stop.load(Ordering::SeqCst) && !session.stopped() && !pending.pending.is_expired() {
        match listener.accept() {
            Ok((stream, _)) => {
                if busy.load(Ordering::SeqCst) >= MAX_CANDIDATES || stream.set_nonblocking(false).is_err() {
                    continue;
                }
                busy.fetch_add(1, Ordering::SeqCst);
                let (session, pending, stop, tell, busy, wrong) = (session.clone(), pending.clone(), stop.clone(), tell.clone(), busy.clone(), wrong.clone());
                spawn("transfer-candidate", move || {
                    if let Err(why) = candidate(&session, stream, &pending, role, &stop, &tell, &wrong) {
                        tracing::debug!("chatd: transfer: a LAN connection was dropped: {why}");
                    }
                    busy.fetch_sub(1, Ordering::SeqCst);
                });
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(50)),
            Err(_) => std::thread::sleep(Duration::from_millis(100)),
        }
    }
}

/// One LAN connection to the device that shows the code: a code handshake, or a PIN pairing.
fn candidate(session: &Arc<Session>, stream: TcpStream, pending: &Pending, role: TransferRole, stop: &AtomicBool, tell: &SyncSender<Won>, wrong: &AtomicUsize) -> Result<(), String> {
    let mut link = LanLink::new(stream)?;
    let first = link.handshake(HANDSHAKE_WAIT)?;
    let mut channel = match first.len() {
        HANDSHAKE_LEN => {
            let init = HandshakeInit::parse(&first).map_err(e2ee_words)?;
            pending.pending.accept(&init).map_err(e2ee_words)?
        }
        PAKE_MESSAGE_LEN => {
            let Some(pin) = session.inner().pin.clone() else {
                return Err("no PIN is shown".to_owned());
            };
            let pake = LanPake::start(role, pending.code().session_id, &pin).map_err(e2ee_words)?;
            let share = pake.message();
            let confirm = pake.finish(&first).map_err(e2ee_words)?;
            let mut answer = Vec::with_capacity(PAKE_MESSAGE_LEN + PAKE_CONFIRM_LEN);
            answer.extend_from_slice(&share);
            answer.extend_from_slice(&confirm.confirmation());
            link.send_frame(FrameType::Handshake, &answer)?;
            let theirs = link.handshake(HANDSHAKE_WAIT)?;
            match confirm.verify(&theirs) {
                Ok(channel) => channel,
                Err(_) => {
                    // One try per PIN: a wrong one (or someone in the middle) gets a new PIN shown,
                    // a few times. Then no PIN pairs with this code any more.
                    if pin_survives(wrong.fetch_add(1, Ordering::SeqCst) + 1) {
                        rotate_pin(session);
                    } else {
                        session.inner().pin = None;
                        session.show(|view| view.pin.clear());
                    }
                    return Err("a PIN pairing failed".to_owned());
                }
            }
        }
        _ => return Err("not a handshake".to_owned()),
    };
    if pending.spent.load(Ordering::SeqCst) || stop.load(Ordering::SeqCst) {
        return Ok(());
    }
    let mut hello_sent = false;
    if role == TransferRole::New {
        link.send(&mut channel, &super::apply::hello(session.host.as_ref()))?;
        hello_sent = true;
    }
    let deadline = Instant::now() + wire::CODE_TTL;
    let first = loop {
        if stop.load(Ordering::SeqCst) || session.stopped() {
            return Ok(());
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err("no first message".to_owned());
        }
        if let Some(message) = link.recv(&mut channel, left.min(Duration::from_millis(500)))? {
            break message;
        }
    };
    if pending.spent.swap(true, Ordering::SeqCst) {
        return Ok(());
    }
    let _ = tell.send(Won { link: Box::new(link), channel, first, hello_sent });
    Ok(())
}

/// Whether another PIN is shown after `wrong` failed pairings.
fn pin_survives(wrong: usize) -> bool {
    wrong < MAX_WRONG_PINS
}

fn rotate_pin(session: &Session) {
    let Ok(pin) = wire::generate_pin() else {
        return;
    };
    session.inner().pin = Some(pin.clone());
    session.show(|view| view.pin = pin.to_string());
}

// ---------------------------------------------------------------------------------------------
// The device that scans or pastes the code, or picks a device nearby.

/// Reaches the device whose code this is (LAN first, then its relay) and runs the transfer.
pub(crate) fn run_responder(session: &Arc<Session>, code: TransferCode) {
    let result = (|| -> Result<(Box<dyn Link>, TransferChannel), String> {
        let (init, channel) = wire::join_transfer(&code).map_err(e2ee_words)?;
        if let Some(stream) = happy_eyeballs(&code.lan) {
            let mut link = LanLink::new(stream)?;
            link.send_frame(FrameType::Handshake, &init.to_bytes())?;
            return Ok((Box::new(link), channel));
        }
        let Some(url) = &code.relay_url else {
            return Err("Couldn't reach the other device on this network, and its code names no relay. Put both on the same Wi-Fi, or use a transfer file.".to_owned());
        };
        let mailbox = relay::Mailbox::from_url(url, &session.staging_dir())?;
        let mine = code.role.other();
        let mut link = relay::RelayLink::new(mailbox, mine, &session.staging_dir());
        link.post_raw(&init.to_bytes())?;
        Ok((Box::new(link), channel))
    })();
    match result {
        Ok((link, channel)) => super::converse(session, link, channel, None, false),
        Err(why) => session.fail(&why),
    }
}

/// Every address at once, `HAPPY_EYEBALLS` at most: the first that connects.
pub(crate) fn happy_eyeballs(addrs: &[SocketAddr]) -> Option<TcpStream> {
    if addrs.is_empty() {
        return None;
    }
    let (tell, connected) = mpsc::channel::<TcpStream>();
    let winner = Arc::new(Mutex::new(false));
    for addr in addrs.iter().copied() {
        let (tell, winner) = (tell.clone(), winner.clone());
        spawn("transfer-connect", move || {
            if let Ok(stream) = TcpStream::connect_timeout(&addr, HAPPY_EYEBALLS) {
                let mut won = lock(&winner);
                if !*won {
                    *won = true;
                    let _ = tell.send(stream);
                }
            }
        });
    }
    drop(tell);
    connected.recv_timeout(HAPPY_EYEBALLS + Duration::from_millis(200)).ok()
}

/// Pairs with a device found nearby by the PIN its screen shows, then runs the transfer.
pub(crate) fn run_pake_responder(session: &Arc<Session>, peer: discovery::Peer, pin: Zeroizing<String>) {
    let result = (|| -> Result<(LanLink, TransferChannel), String> {
        let stream = TcpStream::connect_timeout(&peer.addr, Duration::from_secs(3)).map_err(|_| "Couldn't reach that device on this network.".to_owned())?;
        let mut link = LanLink::new(stream)?;
        let pake = LanPake::start(peer.joiner_role(), peer.session_id, &pin).map_err(e2ee_words)?;
        link.send_frame(FrameType::Handshake, &pake.message())?;
        let answer = link.handshake(HANDSHAKE_WAIT)?;
        if answer.len() != PAKE_MESSAGE_LEN + PAKE_CONFIRM_LEN {
            return Err("That device did not pair.".to_owned());
        }
        let confirm = pake.finish(&answer[..PAKE_MESSAGE_LEN]).map_err(e2ee_words)?;
        // Ours goes first, whatever theirs says: a wrong PIN is then seen on both sides, and the
        // device that shows it draws a new one (one try per PIN).
        link.send_frame(FrameType::Handshake, &confirm.confirmation())?;
        let channel = confirm
            .verify(&answer[PAKE_MESSAGE_LEN..])
            .map_err(|_| "That PIN didn't match. The other device now shows a new one: try again with it.".to_owned())?;
        Ok((link, channel))
    })();
    match result {
        Ok((link, channel)) => super::converse(session, Box::new(link), channel, None, false),
        Err(why) => session.fail(&why),
    }
}

/// Waits for the next message on `link` while the person decides, for the old device's sheet.
pub(crate) fn idle_until<T>(
    session: &Session,
    link: &mut dyn Link,
    channel: &mut TransferChannel,
    total: Duration,
    mut ready: impl FnMut(&mut super::Inner) -> Option<T>,
) -> Result<T, String> {
    let deadline = Instant::now() + total;
    loop {
        if session.stopped() {
            return Err(super::STOPPED.to_owned());
        }
        if let Some(found) = ready(&mut session.inner()) {
            return Ok(found);
        }
        if Instant::now() >= deadline {
            return Err("The transfer waited too long and was stopped.".to_owned());
        }
        // Anything from the other device now is an abort (or out of turn).
        match link.recv(channel, Duration::from_millis(300))? {
            None => {}
            Some(TransferWire::Abort { .. }) => return Err("The other device stopped the transfer.".to_owned()),
            Some(_) => return Err("The other device said something out of turn, so the transfer was stopped.".to_owned()),
        }
    }
}

#[allow(dead_code)]
pub(crate) fn expect(link: &mut dyn Link, channel: &mut TransferChannel, session: &Session, total: Duration) -> Result<TransferWire, String> {
    next_message(link, channel, total, &|| session.stopped())
}
