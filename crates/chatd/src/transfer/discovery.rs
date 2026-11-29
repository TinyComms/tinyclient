//! Same-LAN discovery: while a transfer sheet is open (and only then), a device says on UDP that
//! it is there, and another device lists those it hears. A beacon carries nothing of the person:
//! no account, no server, no count, no secret. Only the session id (random, single use), which
//! side the device is, a short label, the OS and the TCP port. Picking one pairs by the six-digit
//! PIN its screen shows, through SPAKE2 (`e2ee::transfer::LanPake`), so a device on the same
//! Wi-Fi that answers in its place learns nothing and gets one try.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use protocol::DeviceTransferRole;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The UDP port beacons go to.
pub const PORT: u16 = 41973;
/// A beacon's kind word: anything else on the port is ignored.
const KIND: &str = "tiny-transfer-beacon";
/// How often a beacon is sent.
const EVERY: Duration = Duration::from_millis(1000);
/// The largest beacon read.
const MAX_BEACON: usize = 512;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct Beacon {
    t: String,
    v: u32,
    session_id: String,
    role: DeviceTransferRole,
    #[serde(default)]
    label: String,
    #[serde(default)]
    os: String,
    tcp_port: u16,
}

/// A device heard on the LAN.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Peer {
    pub session_id: [u8; 16],
    /// The side the device that sent the beacon is.
    pub role: DeviceTransferRole,
    pub label: String,
    pub os: String,
    /// Where it listens: the beacon's source address and its TCP port.
    pub addr: SocketAddr,
}

impl Peer {
    /// Opaque, for `TransferJoin::lan_peer_id`: the session id, as a beacon writes it.
    pub fn id(&self) -> String {
        URL_SAFE_NO_PAD.encode(self.session_id)
    }

    /// The role of the device that pairs with this one.
    pub fn joiner_role(&self) -> e2ee::transfer::TransferRole {
        match self.role {
            DeviceTransferRole::New => e2ee::transfer::TransferRole::Old,
            DeviceTransferRole::Old => e2ee::transfer::TransferRole::New,
        }
    }
}

fn clean(text: &str, most: usize) -> String {
    text.chars().filter(|c| !c.is_control()).take(most).collect()
}

/// Sends a beacon every second until `stop` is set. Broadcast on the LAN, and to this machine.
pub fn beacon(port: u16, session_id: [u8; 16], role: DeviceTransferRole, label: &str, os: &str, tcp_port: u16, stop: Arc<AtomicBool>) {
    let beacon = Beacon {
        t: KIND.to_owned(),
        v: 1,
        session_id: URL_SAFE_NO_PAD.encode(session_id),
        role,
        label: clean(label, 40),
        os: clean(os, 20),
        tcp_port,
    };
    let Ok(bytes) = serde_json::to_vec(&beacon) else {
        return;
    };
    let Ok(socket) = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)) else {
        return;
    };
    let _ = socket.set_broadcast(true);
    while !stop.load(Ordering::SeqCst) {
        let _ = socket.send_to(&bytes, (Ipv4Addr::BROADCAST, port));
        let _ = socket.send_to(&bytes, (Ipv4Addr::LOCALHOST, port));
        let until = Instant::now() + EVERY;
        while Instant::now() < until && !stop.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

/// The devices heard on `port` within `listen`, one per session. Nothing when the port is taken.
pub fn scan(port: u16, listen: Duration) -> Vec<Peer> {
    let Ok(socket) = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, port)) else {
        return Vec::new();
    };
    let _ = socket.set_read_timeout(Some(Duration::from_millis(100)));
    let deadline = Instant::now() + listen;
    let mut found: BTreeMap<[u8; 16], Peer> = BTreeMap::new();
    let mut buffer = [0u8; MAX_BEACON];
    while Instant::now() < deadline && found.len() < 32 {
        let Ok((n, from)) = socket.recv_from(&mut buffer) else {
            continue;
        };
        if let Some(peer) = parse(&buffer[..n], from) {
            found.entry(peer.session_id).or_insert(peer);
        }
    }
    found.into_values().collect()
}

fn parse(bytes: &[u8], from: SocketAddr) -> Option<Peer> {
    let beacon: Beacon = serde_json::from_slice(bytes).ok()?;
    if beacon.t != KIND || beacon.v != 1 || beacon.tcp_port == 0 {
        return None;
    }
    let session_id: [u8; 16] = URL_SAFE_NO_PAD.decode(&beacon.session_id).ok()?.try_into().ok()?;
    Some(Peer {
        session_id,
        role: beacon.role,
        label: clean(&beacon.label, 40),
        os: clean(&beacon.os, 20),
        addr: SocketAddr::new(from.ip(), beacon.tcp_port),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_beacon_carries_nothing_but_the_session_and_reads_back() {
        let stop = Arc::new(AtomicBool::new(false));
        let port = {
            let probe = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).unwrap();
            probe.local_addr().unwrap().port()
        };
        let sending = stop.clone();
        let sender = std::thread::spawn(move || beacon(port, [9u8; 16], DeviceTransferRole::New, "Laptop\n", "Windows", 4242, sending));
        let peers = scan(port, Duration::from_millis(2500));
        stop.store(true, Ordering::SeqCst);
        sender.join().unwrap();
        let peer = peers.into_iter().find(|peer| peer.session_id == [9u8; 16]).expect("the beacon was heard");
        assert_eq!(peer.role, DeviceTransferRole::New);
        assert_eq!(peer.label, "Laptop");
        assert_eq!(peer.addr.port(), 4242);
        assert_eq!(peer.joiner_role(), e2ee::transfer::TransferRole::Old);
        // Junk and other kinds are ignored.
        let from: SocketAddr = "127.0.0.1:1".parse().unwrap();
        assert!(parse(b"{}", from).is_none());
        assert!(parse(br#"{"t":"other","v":1,"session_id":"AAAAAAAAAAAAAAAAAAAAAA","role":"new","tcp_port":1}"#, from).is_none());
        assert!(parse(br#"{"t":"tiny-transfer-beacon","v":1,"session_id":"AAAAAAAAAAAAAAAAAAAAAA","role":"new","tcp_port":0}"#, from).is_none());
    }
}
