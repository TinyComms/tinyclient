//! Discord pictures on the voice UDP socket.
//!
//! A camera is up to two H.264 simulcast layers (`rid` `"100"` high, `"50"` low) on the call's own
//! voice connection, driven from the audio loop. A screen share is a second voice connection (Go
//! Live) and this module's [`run`] is its whole media loop. Each watched Go Live stream runs on its
//! own receive-only leg with its own DAVE session and can receive Opus audio as well as H.264, VP8,
//! or AV1 video. Multiple remote cameras on the voice connection decode concurrently in their own
//! decoder slots (subject to the device decode budget) and stay visible while Go Live streams are
//! watched.

use crate::dave::Dave;
use crate::media::{FromMedia, Stream};
use crate::picture::{self, camera_high_bps, camera_profile};
use crate::rtp::{self, Cipher, Sender as AudioSender, VideoSender, H264, RTX};
use crate::session::{lock, Controls};
use crate::video::{Rates, Received, Track, Video, VideoCodec, Wants, Word};
use crate::{av1, h264, hear::Ear, opus, out, rt, share_audio, vp8, FRAME, FRAME_SAMPLES};
use protocol::{MediaResponse, PictureKind, WatchSize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::net::UdpSocket;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// What the gateway says when a send was asked for and Ready named no video SSRC.
pub const NO_ASSIGNED: &str = "Discord didn't assign a video stream on this call.";

/// Whose video one SSRC carries. `repair_of` is the primary SSRC when this one retransmits it.
#[derive(Clone, Debug)]
pub struct Remote {
    pub user_id: String,
    pub repair_of: Option<u32>,
    /// The simulcast layer RID announced in op 12 (e.g. `"100"` or `"50"`).
    pub rid: String,
    /// Announced quality score (e.g. `100` or `50`).
    pub quality: u32,
    /// Whether the sender reported this layer active.
    pub active: bool,
}

struct Sent {
    timestamp: u32,
    marker: bool,
    payload: Vec<u8>,
}

#[derive(Default)]
struct History {
    items: VecDeque<(u16, Sent)>,
}

impl History {
    fn remember(&mut self, sequence: u16, sent: Sent) {
        if self.items.len() >= 128 {
            self.items.pop_front();
        }
        self.items.push_back((sequence, sent));
    }

    fn recall(&self, sequence: u16) -> Option<Sent> {
        self.items.iter().rev().find(|(got, _)| *got == sequence).map(|(_, sent)| Sent {
            timestamp: sent.timestamp,
            marker: sent.marker,
            payload: sent.payload.clone(),
        })
    }
}

/// The two SSRCs we send one simulcast layer on: the picture, and the retransmission of its packets.
pub struct Pipe {
    ssrc: u32,
    rid: &'static str,
    media: VideoSender,
    rtx: VideoSender,
    history: History,
}

impl Pipe {
    pub fn new(cipher: Cipher, ssrc: u32, rtx: u32) -> Pipe {
        Pipe::with_rid(cipher, ssrc, rtx, "100")
    }

    pub fn with_rid(cipher: Cipher, ssrc: u32, rtx: u32, rid: &'static str) -> Pipe {
        Pipe {
            ssrc,
            rid,
            media: VideoSender::new(cipher.clone(), ssrc),
            rtx: VideoSender::new(cipher, rtx),
            history: History::default(),
        }
    }

    fn send_sealed(&mut self, screen: bool, socket: &UdpSocket, timestamp: u32, sealed: &[u8]) {
        let extension = rtp::video_extension_rid(self.rid, screen, false);
        for piece in h264::packetize(sealed, h264::MAX_PAYLOAD) {
            let Some((datagram, sequence)) = self.media.seal(H264, piece.marker, timestamp, &piece.payload, &extension) else {
                continue;
            };
            if socket.send(&datagram).is_ok() {
                self.history.remember(sequence, Sent { timestamp, marker: piece.marker, payload: piece.payload });
            }
        }
    }

    fn resend(&mut self, screen: bool, socket: &UdpSocket, sequence: u16) {
        let Some(sent) = self.history.recall(sequence) else {
            return;
        };
        let mut payload = sequence.to_be_bytes().to_vec();
        payload.extend_from_slice(&sent.payload);
        let extension = rtp::video_extension_rid(self.rid, screen, true);
        if let Some((datagram, _)) = self.rtx.seal(RTX, sent.marker, sent.timestamp, &payload, &extension) {
            let _ = socket.send(&datagram);
        }
    }
}

/// Per-SSRC RTP frame reassembler, dynamically matching the codec signalled by RTP payload type.
enum StreamAssembler {
    H264(h264::Assembler),
    Vp8(vp8::Assembler),
    Av1(av1::Assembler),
}

impl StreamAssembler {
    fn for_codec(codec: VideoCodec) -> Self {
        match codec {
            VideoCodec::H264 => Self::H264(h264::Assembler::default()),
            VideoCodec::Vp8 => Self::Vp8(vp8::Assembler::default()),
            VideoCodec::Av1 => Self::Av1(av1::Assembler::default()),
        }
    }

    fn codec(&self) -> VideoCodec {
        match self {
            Self::H264(_) => VideoCodec::H264,
            Self::Vp8(_) => VideoCodec::Vp8,
            Self::Av1(_) => VideoCodec::Av1,
        }
    }

    fn push(&mut self, sequence: u16, timestamp: u32, marker: bool, payload: &[u8]) -> Option<Vec<u8>> {
        match self {
            Self::H264(a) => a.push(sequence, timestamp, marker, payload),
            Self::Vp8(a) => a.push(sequence, timestamp, marker, payload),
            Self::Av1(a) => a.push(sequence, timestamp, marker, payload),
        }
    }
}

/// An RTCP Picture Loss Indication (PT 206, FMT 1) from `ours` about the stream `media`: the
/// request for a keyframe. The 8-byte header stays clear, the rest is sealed like any datagram.
fn picture_loss(cipher: &Cipher, ours: u32, media: u32) -> Option<Vec<u8>> {
    let mut header = [0x81, 206, 0, 2, 0, 0, 0, 0];
    header[4..].copy_from_slice(&ours.to_be_bytes());
    cipher.seal_aad(&header, &media.to_be_bytes())
}

/// The least time between two keyframe requests for one picture.
const PLI_EVERY: Duration = Duration::from_millis(500);

fn pli_due(last: Option<Instant>, now: Instant) -> bool {
    last.is_none_or(|last| now.saturating_duration_since(last) >= PLI_EVERY)
}

/// An RTCP Generic NACK (RFC 4585 §6.2.1: PT 205, FMT 1) from `ours` about the stream `media`:
/// the packets `missing`, each named by its 16-bit sequence number. The 8-byte header stays
/// clear; the media SSRC and the (pid, blp) pairs are sealed behind it, as a keyframe request
/// is; the nonce counter follows. `None` when there is nothing to ask for, or the key's nonces
/// are spent.
fn lost_packets(cipher: &Cipher, ours: u32, media: u32, missing: &[u16]) -> Option<Vec<u8>> {
    let pairs = missing_packets(missing);
    if pairs.is_empty() {
        return None;
    }
    let mut header = [0x81, 205, 0, 0, 0, 0, 0, 0];
    // The length, in 32-bit words, of the whole packet less one (RFC 3550 §6.4.1).
    header[2..4].copy_from_slice(&u16::try_from(pairs.len() + 2).ok()?.to_be_bytes());
    header[4..].copy_from_slice(&ours.to_be_bytes());
    let mut body = media.to_be_bytes().to_vec();
    for (pid, blp) in pairs {
        body.extend_from_slice(&pid.to_be_bytes());
        body.extend_from_slice(&blp.to_be_bytes());
    }
    cipher.seal_aad(&header, &body)
}

/// `missing`, in order, as the (pid, blp) pairs of a Generic NACK: a pid names one packet, and
/// bit `i` of its blp the packet `pid + i + 1` (RFC 4585 §6.2.1).
fn missing_packets(missing: &[u16]) -> Vec<(u16, u16)> {
    let mut pairs: Vec<(u16, u16)> = Vec::new();
    for &at in missing {
        // A pid reaches the sixteen packets after it.
        match pairs
            .last_mut()
            .filter(|(pid, _)| at.wrapping_sub(*pid) <= 16)
        {
            Some((pid, blp)) => *blp |= 1 << (at.wrapping_sub(*pid) - 1),
            None => pairs.push((at, 0)),
        }
    }
    pairs
}

/// A hole is left alone this long before it is first asked for, so that a packet which was only
/// reordered has time to come: 60 ms, as long as the audio playout holds for the same reason
/// (`jitter::START`), and three of the loop's 20 ms ticks. Too long holds every real loss back
/// from the decoder for nothing; too short asks for packets that were only reordered, and the
/// sender sends each of them twice.
const REORDER_WINDOW: Duration = Duration::from_millis(60);

/// How often a hole that is still open is asked for again: 100 ms, about one round trip to a
/// voice server. Shorter asks again before the first retransmission can have arrived; longer
/// gives a lost packet up before it has been tried.
const RETRY_EVERY: Duration = Duration::from_millis(100);

/// The most times one hole is asked for. After the last ask one more [`RETRY_EVERY`] is waited
/// for its repair, so a hole is held at most 360 ms in all, and a picture does not stand still
/// for a packet that is not coming.
const MAX_ASKS: u8 = 3;

/// After this many holes in a row that were asked for and given up unfilled, a stream makes no
/// new hole that it asks for in full, but one probe in [`PROBE_EVERY`], and holds its other new
/// holes for the reorder window alone: a server that answers no NACK must not cost a wait at
/// every loss. Only a hole that was asked for counts, for one that no tick asked about says
/// nothing of the server, and neither does one the buffer bound gives up. Only a hole filled
/// while it is still waited for, after it was asked for, starts the count again, for a packet
/// that was only reordered is no repair.
const UNANSWERED: u8 = 3;

/// While a stream makes no hole it asks for in full, one hole in this long is a probe: it is
/// asked for once, and held as long as a hole asked for in full is, so that its ask has the
/// time such a hole gives its first. A server that answers again is found out at the first loss
/// one interval after the last probe, and the asking starts again. It costs a stream whose
/// server never answers one such wait, at most this often.
const PROBE_EVERY: Duration = Duration::from_secs(2);

/// A hole further back than this, in packets, is never asked for: a sender keeps only its last
/// packets to retransmit. This client's own sending side keeps 128 ([`History`]); what Discord's
/// senders keep is not written in this repository, so 128 is a choice, made to match our own.
/// The hole is still waited on, in case its packet was only very late, until the end of its life
/// or the buffer's bound, whichever comes first.
const ASK_BACK: i64 = 128;

/// The most packets one stream holds ahead of a hole, and the most bytes. What waits is what came
/// after the oldest hole, so this is how far behind a stream may be held for one packet. 192 is
/// a few frames of a Go Live at its worst; the bound gives up the oldest hole first.
const HOLD_PACKETS: usize = 192;
const HOLD_BYTES: usize = 256 << 10;

/// A jump this large in sequence numbers is a new stream on the same SSRC: nothing between is
/// asked for, and nothing of the old stream is kept.
const RESTART: i64 = 1000;

/// A packet held ahead of a hole, as the assembler will take it.
struct Packet {
    sequence: u16,
    timestamp: u32,
    marker: bool,
    payload: Vec<u8>,
}

/// A packet that did not arrive when its neighbours did.
struct Hole {
    /// When the packet after it arrived.
    since: Instant,
    /// How many times it has been asked for.
    asks: u8,
    /// The most times it is asked for, fixed when it is made: [`MAX_ASKS`] while its stream
    /// asks; once, for the one hole in [`PROBE_EVERY`] that is asked for while its stream asks
    /// for nothing; not at all for any other hole made then.
    limit: u8,
}

impl Hole {
    /// How long it is held: the whole life of three asks for any hole with a limit above zero,
    /// whoever made it and whenever; the reorder window alone for the rest.
    fn lived(&self) -> Duration {
        REORDER_WINDOW + RETRY_EVERY * u32::from(if self.limit == 0 { 0 } else { MAX_ASKS })
    }
}

/// One stream's holes, and the packets that came after them, waiting. Sequence numbers are
/// unwrapped so that 65535 is followed by 65536.
#[derive(Default)]
struct Receive {
    /// Whose stream, and what it carries: what a held packet needs to go on.
    user: String,
    codec: VideoCodec,
    /// The newest sequence number seen, unwrapped.
    newest: Option<i64>,
    /// The sequence number the assembler takes next.
    next: i64,
    waiting: BTreeMap<i64, Packet>,
    holes: BTreeMap<i64, Hole>,
    held_bytes: usize,
    /// Holes that were asked for and given up unfilled, since one was filled after an ask.
    unanswered: u8,
    /// When the last hole was made a probe. `None` while the stream asks: the first hole after
    /// it stops is a probe.
    probed: Option<Instant>,
    /// Sequence numbers given up that the assembler has not passed yet. A later packet that
    /// notices the gap again must not make them holes a second time: with a new life, each would
    /// hold what came after it for one more window, and would be asked for, and counted, if its
    /// stream asked in full again by then.
    given_up: BTreeSet<i64>,
}

impl Receive {
    /// `sequence` on the stream's own count, which does not wrap at 65536.
    fn unwrap(&self, sequence: u16) -> i64 {
        let Some(newest) = self.newest else {
            return i64::from(sequence);
        };
        // The 16-bit distance from the newest, taken as signed: a little behind or ahead.
        let delta = sequence.wrapping_sub(newest as u16) as i16;
        newest + i64::from(delta)
    }

    /// A packet arrived at `now`. Gives the packets the assembler takes now, in order.
    fn push(
        &mut self,
        sequence: u16,
        timestamp: u32,
        marker: bool,
        payload: &[u8],
        now: Instant,
    ) -> Vec<Packet> {
        let mut unwrapped = self.unwrap(sequence);
        if self
            .newest
            .is_some_and(|newest| (unwrapped - newest).abs() > RESTART)
        {
            // A new stream on the same SSRC: nothing of the old one is kept.
            let (user, codec) = (std::mem::take(&mut self.user), self.codec);
            *self = Receive {
                user,
                codec,
                ..Receive::default()
            };
            unwrapped = i64::from(sequence);
        }
        let mut out = Vec::new();
        let packet = Packet {
            sequence,
            timestamp,
            marker,
            payload: payload.to_vec(),
        };
        if self.newest.is_none() {
            self.newest = Some(unwrapped);
            self.next = unwrapped + 1;
            out.push(packet);
            return out;
        }
        self.newest = Some(
            self.newest
                .map_or(unwrapped, |newest| newest.max(unwrapped)),
        );
        if unwrapped < self.next {
            // Settled already: a duplicate, or a packet its hole gave up waiting for.
            return out;
        }
        if unwrapped > self.next && !self.holes.contains_key(&unwrapped) {
            // What should have come before it did not. Each is a hole from now, the newest first:
            // if one of them is a probe, it is the one nearest to what the sender still has. What
            // was given up is not made a hole again.
            for at in (self.next..unwrapped).rev() {
                if !self.waiting.contains_key(&at)
                    && !self.holes.contains_key(&at)
                    && !self.given_up.contains(&at)
                {
                    let limit = self.allowance(now);
                    self.holes.insert(at, Hole { since: now, asks: 0, limit });
                }
            }
        }
        if self
            .holes
            .remove(&unwrapped)
            .is_some_and(|hole| hole.asks > 0)
        {
            // Asked for, and filled while it was waited for. Whatever was given up before is
            // forgotten, and the first hole after another stop is a probe at once.
            self.unanswered = 0;
            self.probed = None;
        }
        if let Some(old) = self.waiting.insert(unwrapped, packet) {
            self.held_bytes -= old.payload.len();
        }
        self.held_bytes += payload.len();
        self.release(&mut out);
        // What waits is what came after the oldest hole. Past what the buffer keeps, that hole
        // is given up first, and the packets behind it go on to the assembler. That says nothing
        // of the server, so it is not held against it.
        while self.held() > HOLD_PACKETS || self.held_bytes() > HOLD_BYTES {
            let Some(at) = self.holes.first_key_value().map(|(at, _)| *at) else {
                break;
            };
            self.holes.remove(&at);
            self.given_up.insert(at);
            self.move_on(&mut out);
        }
        out
    }

    /// The most times a hole made at `now` is asked for: in full while the stream asks; once
    /// for a probe, the one hole in [`PROBE_EVERY`] that is asked for while the stream asks for
    /// nothing, so that a server that answers again is found out; not at all for any other hole
    /// made then. A hole with a limit above zero is held for the whole life (`Hole::lived`).
    fn allowance(&mut self, now: Instant) -> u8 {
        if self.unanswered < UNANSWERED {
            self.probed = None;
            return MAX_ASKS;
        }
        let since = self
            .probed
            .map_or(PROBE_EVERY, |probed| now.saturating_duration_since(probed));
        if since >= PROBE_EVERY {
            self.probed = Some(now);
            return 1;
        }
        0
    }

    /// Asks for what is still missing: the holes to ask for now, and the packets whose hole was
    /// given up, in order.
    fn due(&mut self, now: Instant) -> (Vec<u16>, Vec<Packet>) {
        let mut out = Vec::new();
        // A hole is held for the life it was made with. Past that it is given up, whether or not
        // it was asked for.
        let expired: Vec<i64> = self
            .holes
            .iter()
            .filter(|(_, hole)| now.saturating_duration_since(hole.since) >= hole.lived())
            .map(|(at, _)| *at)
            .collect();
        for at in expired {
            self.give_up(at, &mut out);
        }
        // Asked for at the window's end, then once per retry interval, as often as it may be and
        // while the sender can still have the packet.
        let newest = self.newest.unwrap_or(0);
        let missing: Vec<u16> = self
            .holes
            .iter_mut()
            .filter_map(|(at, hole)| {
                let ask_at = hole.since + REORDER_WINDOW + RETRY_EVERY * u32::from(hole.asks);
                if hole.asks < hole.limit && now >= ask_at && newest - *at < ASK_BACK {
                    hole.asks += 1;
                    Some(*at as u16)
                } else {
                    None
                }
            })
            .collect();
        (missing, out)
    }

    /// Hands on what waited, from the next sequence number, while it is here. `move_on` keeps
    /// that number the oldest of the open holes and of the waiting packets. Each hole keeps the
    /// life it was made with, so a younger hole can end before an older one: a number that was
    /// given up behind an older hole is stepped over here, and nothing that waits is ever left
    /// above it.
    fn release(&mut self, out: &mut Vec<Packet>) {
        loop {
            let Some(first) = self.waiting.first_key_value().map(|(at, _)| *at) else {
                break;
            };
            if first == self.next {
                if let Some((_, packet)) = self.waiting.pop_first() {
                    self.held_bytes -= packet.payload.len();
                    self.next += 1;
                    out.push(packet);
                }
            } else if first > self.next && !self.holes.contains_key(&self.next) {
                self.next += 1;
            } else {
                break;
            }
        }
        // What the assembler has passed is not looked for again.
        self.given_up = self.given_up.split_off(&self.next);
    }

    /// The hole at `at` has outlived its life. It is not waited for any more, and if it was
    /// asked for it counts against the server. What can go on now, goes on.
    fn give_up(&mut self, at: i64, out: &mut Vec<Packet>) {
        if self
            .holes
            .remove(&at)
            .is_some_and(|hole| hole.asks > 0)
        {
            // Asked for, and not filled while it was waited for.
            self.unanswered = self.unanswered.saturating_add(1);
        }
        self.given_up.insert(at);
        self.move_on(out);
    }

    /// A hole is gone. The next sequence number the assembler takes is the oldest of
    /// the holes still open and of the packets waiting, so a packet that waits behind a hole
    /// that ends goes on, unless a hole still open lies below it. What can go on now, goes on.
    fn move_on(&mut self, out: &mut Vec<Packet>) {
        self.next = self
            .holes
            .first_key_value()
            .map(|(at, _)| *at)
            .into_iter()
            .chain(self.waiting.first_key_value().map(|(at, _)| *at))
            .min()
            .unwrap_or_else(|| self.newest.map_or(self.next, |newest| newest + 1));
        self.release(out);
    }

    /// Packets held ahead of a hole.
    fn held(&self) -> usize {
        self.waiting.len()
    }

    /// Bytes held ahead of a hole.
    fn held_bytes(&self) -> usize {
        self.held_bytes
    }

    /// The holes still open, in order.
    #[cfg(test)]
    fn holes(&self) -> Vec<u16> {
        self.holes.keys().map(|at| *at as u16).collect()
    }
}

fn frame_is_key(codec: VideoCodec, frame: &[u8]) -> bool {
    match codec {
        VideoCodec::H264 => h264::is_key(frame),
        VideoCodec::Vp8 => vp8::is_key(frame),
        VideoCodec::Av1 => av1::is_key(frame),
    }
}

struct SlotState {
    slot: usize,
    ssrc: u32,
    last_seen: Instant,
    /// When this picture's sender was last asked for a keyframe.
    last_pli: Option<Instant>,
}

/// One picture leg: capture, packetizing, and the decoded pictures arriving for other people.
pub struct Drive {
    controls: Arc<Controls>,
    video: Video,
    /// This leg's picture is a screen, not a camera.
    screen: bool,
    /// This leg may send. A watch connection only receives.
    can_send: bool,
    /// High layer (or screen share) send pipe (`rid` `"100"`).
    pipe: Option<Pipe>,
    /// Optional low camera simulcast send pipe (`rid` `"50"`).
    low_pipe: Option<Pipe>,
    announced: Arc<AtomicBool>,
    videos: Arc<Mutex<HashMap<u32, Remote>>>,
    assemblers: HashMap<u32, StreamAssembler>,
    /// The control as it was when we last told the gateway.
    wanted: bool,
    /// Active decoder slots keyed by remote `user_id` so every camera / stream paints at once.
    slots: HashMap<String, SlotState>,
    free_slots: Vec<usize>,
    next_slot: usize,
    /// Remote sources dropped because this leg hit its concurrent decode ceiling.
    refused: Vec<(String, PictureKind)>,
    /// The sequence numbers the assembler was given, in that order: for the tests.
    #[cfg(test)]
    taken: Vec<u16>,
    /// What each remote stream is missing, and the packets that came ahead of it.
    streams: HashMap<u32, Receive>,
    last_prune: Instant,
    /// Last share config version announced to the gateway.
    announced_version: u64,
    user_id: String,
    /// Our audio SSRC, which signs an RTCP message while we send no picture.
    pub audio_ssrc: u32,
}

impl Drive {
    pub fn new(
        controls: Arc<Controls>,
        user_id: String,
        videos: Arc<Mutex<HashMap<u32, Remote>>>,
        announced: Arc<AtomicBool>,
        pipe: Option<Pipe>,
        screen: bool,
        can_send: bool,
    ) -> Drive {
        Drive::new_with_low(controls, user_id, videos, announced, pipe, None, screen, can_send)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new_with_low(
        controls: Arc<Controls>,
        user_id: String,
        videos: Arc<Mutex<HashMap<u32, Remote>>>,
        announced: Arc<AtomicBool>,
        pipe: Option<Pipe>,
        low_pipe: Option<Pipe>,
        screen: bool,
        can_send: bool,
    ) -> Drive {
        Drive {
            video: Video::new(controls.clone()),
            controls,
            screen,
            can_send,
            pipe,
            low_pipe,
            announced,
            videos,
            assemblers: HashMap::new(),
            wanted: false,
            slots: HashMap::new(),
            free_slots: Vec::new(),
            next_slot: 0,
            refused: Vec::new(),
            #[cfg(test)]
            taken: Vec::new(),
            streams: HashMap::new(),
            last_prune: Instant::now(),
            announced_version: picture::share_config_version(),
            user_id,
            audio_ssrc: 0,
        }
    }

    fn wants(&self) -> Wants {
        if self.screen {
            Wants {
                share: true,
                camera: false,
                preview_camera: false,
                keep_camera: false,
                rates: Rates { share: picture::share_quality().bps, high: 0, low: 0 },
                share_version: picture::share_config_version(),
            }
        } else {
            let low = if self.low_pipe.is_some() { camera_profile().low_layer().bps } else { 0 };
            Wants {
                share: false,
                camera: true,
                preview_camera: false,
                keep_camera: true,
                rates: Rates { share: 0, high: camera_high_bps(), low },
                share_version: 0,
            }
        }
    }

    fn decode_ceiling(&self) -> usize {
        if self.screen {
            1
        } else {
            let (max_large, max_small) = crate::video::default_budget();
            (max_large + max_small).max(1)
        }
    }

    fn tile_is_small(&self, user: &str, kind: PictureKind) -> bool {
        let sources = self.controls.watch_sources();
        if let Some(entry) = sources.iter().find(|s| s.user_id == user && s.kind == kind) {
            return entry.size == WatchSize::Small;
        }
        if self.screen {
            return false;
        }
        if let Some(speaker) = self.controls.speaker() {
            return speaker != user;
        }
        // First camera tile stays full size; additional concurrent camera tiles use small budget.
        !self.slots.is_empty()
    }

    /// True when the datagram was video or RTCP, so the audio loop leaves it alone.
    pub fn take(&mut self, datagram: &[u8], opener: &Cipher, dave: &Mutex<Dave>, socket: &UdpSocket) -> bool {
        if datagram.len() < 12 || datagram[0] >> 6 != 2 {
            return false;
        }
        if (200..=206).contains(&datagram[1]) {
            self.rtcp(datagram, opener, socket);
            return true;
        }
        let ssrc = u32::from_be_bytes([datagram[8], datagram[9], datagram[10], datagram[11]]);
        let remote = lock(&self.videos).get(&ssrc).cloned();
        let Some(remote) = remote else {
            return datagram[1] & 0x7f != rtp::PAYLOAD_TYPE;
        };
        if remote.user_id == self.user_id {
            return true;
        }
        let Ok(packet) = opener.unseal(datagram) else {
            return true;
        };
        let now = Instant::now();
        if let Some(primary) = remote.repair_of {
            let codec = rtp::rtx_codec(packet.payload_type).unwrap_or(VideoCodec::H264);
            if packet.payload.len() >= 2 {
                let sequence = u16::from_be_bytes([packet.payload[0], packet.payload[1]]);
                self.receive(
                    primary,
                    &remote.user_id,
                    codec,
                    sequence,
                    packet.timestamp,
                    packet.marker,
                    &packet.payload[2..],
                    dave,
                    now,
                );
            }
            return true;
        }
        let Some(codec) = rtp::video_codec(packet.payload_type) else {
            return true;
        };
        self.receive(
            packet.ssrc,
            &remote.user_id,
            codec,
            packet.sequence,
            packet.timestamp,
            packet.marker,
            &packet.payload,
            dave,
            now,
        );
        true
    }

    /// One primary packet of a stream, at `now`: held ahead of a hole, or given to the assembler.
    /// Gives the sequence numbers the assembler took, in order.
    #[allow(clippy::too_many_arguments)]
    fn receive(
        &mut self,
        ssrc: u32,
        user: &str,
        codec: VideoCodec,
        sequence: u16,
        timestamp: u32,
        marker: bool,
        payload: &[u8],
        dave: &Mutex<Dave>,
        now: Instant,
    ) -> Vec<u16> {
        let stream = self.streams.entry(ssrc).or_default();
        if stream.user != user {
            stream.user = user.to_owned();
        }
        stream.codec = codec;
        let taken = stream.push(sequence, timestamp, marker, payload, now);
        for packet in &taken {
            self.assemble(
                ssrc,
                user,
                codec,
                packet.sequence,
                packet.timestamp,
                packet.marker,
                &packet.payload,
                dave,
            );
        }
        #[cfg(test)]
        self.taken.extend(taken.iter().map(|packet| packet.sequence));
        taken.iter().map(|packet| packet.sequence).collect()
    }

    /// Asks for every packet a stream has been missing for longer than the reorder window, and
    /// gives the assembler what waited on a hole that was given up. One NACK per stream, about
    /// its primary SSRC.
    fn ask_missing(
        &mut self,
        opener: &Cipher,
        dave: &Mutex<Dave>,
        socket: &UdpSocket,
        now: Instant,
    ) {
        let ours = self.ours();
        let mut asking = Vec::new();
        let mut gone = Vec::new();
        for (ssrc, stream) in &mut self.streams {
            let (missing, released) = stream.due(now);
            if !missing.is_empty() {
                asking.push((*ssrc, missing));
            }
            if !released.is_empty() {
                gone.push((*ssrc, stream.user.clone(), stream.codec, released));
            }
        }
        for (ssrc, user, codec, packets) in gone {
            for packet in packets {
                self.assemble(
                    ssrc,
                    &user,
                    codec,
                    packet.sequence,
                    packet.timestamp,
                    packet.marker,
                    &packet.payload,
                    dave,
                );
                #[cfg(test)]
                self.taken.push(packet.sequence);
            }
        }
        for (media, missing) in asking {
            if let Some(datagram) = lost_packets(opener, ours, media, &missing) {
                let _ = socket.send(&datagram);
            }
        }
    }

    /// Our SSRC on this connection, which signs an RTCP message: our picture's, or our audio's
    /// while we send none.
    fn ours(&self) -> u32 {
        self.pipe
            .as_ref()
            .map_or(self.audio_ssrc, |pipe| pipe.ssrc)
            .max(1)
    }

    /// The holes one stream still waits on, in order.
    #[cfg(test)]
    fn holes(&self, ssrc: u32) -> Vec<u16> {
        self.streams
            .get(&ssrc)
            .map_or_else(Vec::new, Receive::holes)
    }

    /// Packets one stream holds ahead of a hole.
    #[cfg(test)]
    fn held(&self, ssrc: u32) -> usize {
        self.streams.get(&ssrc).map_or(0, Receive::held)
    }

    /// Bytes one stream holds ahead of a hole.
    #[cfg(test)]
    fn held_bytes(&self, ssrc: u32) -> usize {
        self.streams.get(&ssrc).map_or(0, Receive::held_bytes)
    }

    /// The sequence numbers the assembler was given, in that order.
    #[cfg(test)]
    fn taken(&self) -> Vec<u16> {
        self.taken.clone()
    }

    #[allow(clippy::too_many_arguments)]
    fn assemble(
        &mut self,
        ssrc: u32,
        user: &str,
        codec: VideoCodec,
        sequence: u16,
        timestamp: u32,
        marker: bool,
        payload: &[u8],
        dave: &Mutex<Dave>,
    ) {
        let assembler = self.assemblers.entry(ssrc).or_insert_with(|| StreamAssembler::for_codec(codec));
        if assembler.codec() != codec {
            *assembler = StreamAssembler::for_codec(codec);
        }
        let Some(sealed) = assembler.push(sequence, timestamp, marker, payload) else {
            return;
        };
        let Some(id) = user.parse().ok() else {
            return;
        };
        let Some(clear) = lock(&dave).decrypt_video(Some(id), &sealed) else {
            return;
        };
        self.paint(ssrc, user, codec, clear);
    }

    fn paint(&mut self, ssrc: u32, user: &str, codec: VideoCodec, frame: Vec<u8>) {
        let now = Instant::now();
        let kind = if self.screen { PictureKind::Share } else { PictureKind::Camera };
        let slot = if let Some(state) = self.slots.get_mut(user) {
            if state.ssrc != ssrc {
                // Another layer of the same picture: the old stream's holes are not its new one's.
                self.streams.remove(&state.ssrc);
                state.ssrc = ssrc;
                state.last_pli = None;
                self.video.reset_slot(state.slot);
            }
            state.last_seen = now;
            state.slot
        } else {
            if self.slots.len() >= self.decode_ceiling() {
                let entry = (user.to_owned(), kind);
                if !self.refused.contains(&entry) {
                    self.refused.push(entry);
                    out::send(&MediaResponse::WatchRefused { refused: self.refused.clone() });
                }
                return;
            }
            let small = self.tile_is_small(user, kind);
            let slot = self.free_slots.pop().unwrap_or_else(|| {
                let idx = self.next_slot;
                self.next_slot += 1;
                idx
            });
            self.video.watch_slot(slot, small);
            self.slots.insert(user.to_owned(), SlotState { slot, ssrc, last_seen: now, last_pli: None });
            let before = self.refused.len();
            self.refused.retain(|(uid, k)| !(uid == user && *k == kind));
            if self.refused.len() != before {
                out::send(&MediaResponse::WatchRefused { refused: self.refused.clone() });
            }
            slot
        };
        self.video.picture_slot(
            slot,
            Received {
                codec,
                data: Arc::<[u8]>::from(frame.clone()),
                key: frame_is_key(codec, &frame),
                contiguous: true,
                user: user.to_owned(),
                kind,
            },
        );
    }

    /// Drops decoder slots and assemblers for remote videos that op 12 or disconnect removed.
    fn prune_vanished(&mut self) {
        if self.last_prune.elapsed() < Duration::from_millis(200) {
            return;
        }
        self.last_prune = Instant::now();
        let (active_ssrcs, active_users): (HashSet<u32>, HashSet<String>) = {
            let videos = lock(&self.videos);
            let ssrcs = videos.keys().copied().collect();
            let users = videos
                .values()
                .filter(|r| r.repair_of.is_none() && r.active)
                .map(|r| r.user_id.clone())
                .collect();
            (ssrcs, users)
        };
        self.assemblers.retain(|ssrc, _| active_ssrcs.contains(ssrc));
        self.streams.retain(|ssrc, _| active_ssrcs.contains(ssrc));
        let kind = if self.screen { PictureKind::Share } else { PictureKind::Camera };
        let gone: Vec<String> = self
            .slots
            .iter()
            .filter(|(uid, _)| !active_users.contains(*uid))
            .map(|(uid, _)| uid.clone())
            .collect();
        for uid in gone {
            if let Some(state) = self.slots.remove(&uid) {
                self.video.clear_slot(state.slot, uid, kind);
                self.free_slots.push(state.slot);
            }
        }
        let before = self.refused.len();
        self.refused.retain(|(uid, _)| active_users.contains(uid));
        if self.refused.len() != before {
            out::send(&MediaResponse::WatchRefused { refused: self.refused.clone() });
        }
    }

    /// Sends what the capture thread has, once the gateway has announced the SSRC. A change of
    /// the control is only reported here: nothing is sent in that same turn, because the
    /// announcement has to be on the wire first.
    pub fn tick(&mut self, opener: &Cipher, dave: &Mutex<Dave>, socket: &UdpSocket, report: &Sender<FromMedia>) {
        self.tick_at(opener, dave, socket, report, Instant::now());
    }

    /// [`Drive::tick`] at a given time.
    fn tick_at(
        &mut self,
        opener: &Cipher,
        dave: &Mutex<Dave>,
        socket: &UdpSocket,
        report: &Sender<FromMedia>,
        now: Instant,
    ) {
        self.prune_vanished();
        self.ask_keys(opener, socket);
        self.ask_missing(opener, dave, socket, now);
        if !self.can_send {
            return;
        }
        let on = if self.screen { self.controls.share() } else { self.controls.camera() };
        if on != self.wanted {
            self.wanted = on;
            self.announced_version = picture::share_config_version();
            if !on {
                self.announced.store(false, Ordering::Relaxed);
            }
            let _ = report.send(FromMedia::Picture { share: self.screen, on });
            self.video.want(if on { self.wants() } else { Wants::default() });
            return;
        }
        if !on || !self.announced.load(Ordering::Relaxed) {
            return;
        }
        if self.screen {
            let version = picture::share_config_version();
            if version != self.announced_version {
                self.announced_version = version;
                let _ = report.send(FromMedia::Picture { share: true, on: true });
            }
        }
        self.video.want(self.wants());
        while let Some(word) = self.video.next() {
            match word {
                Word::Frame { track, payload, rtp, .. } => self.send_frame(track, dave, socket, rtp as u32, &payload),
                Word::Failed { words, .. } => out::send(&MediaResponse::Notice { detail: words }),
                // The capture thread paints my own tile: my screen, from a screen leg.
                Word::SelfView { share, painted } => out::send(&match painted {
                    Some(painted) => MediaResponse::SelfView {
                        path: painted.path.display().to_string(),
                        width: painted.width,
                        height: painted.height,
                        generation: painted.generation,
                        share,
                    },
                    None => MediaResponse::SelfView { path: String::new(), width: 0, height: 0, generation: 0, share },
                }),
            }
        }
    }

    /// Asks the sender of every picture whose decoder is waiting for a keyframe to send one.
    /// Without this a tile that lost a packet, or whose sender changed layer, stays frozen
    /// until the sender happens to send a keyframe by itself.
    fn ask_keys(&mut self, opener: &Cipher, socket: &UdpSocket) {
        let ours = self.ours();
        let now = Instant::now();
        for slot in self.video.keys_wanted() {
            let Some(state) = self.slots.values_mut().find(|state| state.slot == slot) else {
                continue;
            };
            // A decoder asks again on every frame it cannot paint; the sender is asked at most
            // twice a second, and the decoder's own retry covers a request skipped here.
            if !pli_due(state.last_pli, now) {
                continue;
            }
            state.last_pli = Some(now);
            if let Some(datagram) = picture_loss(opener, ours, state.ssrc) {
                let _ = socket.send(&datagram);
            }
        }
    }

    fn send_frame(&mut self, track: Track, dave: &Mutex<Dave>, socket: &UdpSocket, timestamp: u32, frame: &[u8]) {
        let pipe = match track {
            Track::Low => self.low_pipe.as_mut(),
            Track::High | Track::Share => self.pipe.as_mut(),
        };
        let Some(pipe) = pipe else {
            return;
        };
        let Some(sealed) = lock(&dave).encrypt_video(frame) else {
            return;
        };
        pipe.send_sealed(self.screen, socket, timestamp, &sealed);
    }

    /// Handles RTCP feedback: Generic NACK (PT 205, FMT 1) and PLI/FIR keyframe requests (PT 206, FMT 1 or 4).
    fn rtcp(&mut self, datagram: &[u8], opener: &Cipher, socket: &UdpSocket) {
        let pt = datagram[1];
        let fmt = datagram[0] & 0x1f;
        if pt == 206 && (fmt == 1 || fmt == 4) {
            if datagram.len() < 8 + 16 + 4 {
                return;
            }
            let end = datagram.len() - 4;
            let Ok(counter) = datagram[end..].try_into() else {
                return;
            };
            if opener.open_aad(counter, &datagram[..8], &datagram[8..end]).is_some() {
                self.video.ask_key(if self.screen { Track::Share } else { Track::High });
            }
            return;
        }
        if datagram.len() < 8 + 16 + 4 || pt != 205 || fmt != 1 {
            return;
        }
        let end = datagram.len() - 4;
        let Ok(counter) = datagram[end..].try_into() else {
            return;
        };
        let Some(plain) = opener.open_aad(counter, &datagram[..8], &datagram[8..end]) else {
            return;
        };
        if plain.len() < 4 {
            return;
        }
        let media_ssrc = u32::from_be_bytes([plain[0], plain[1], plain[2], plain[3]]);
        let mut at = 4;
        let mut missing = Vec::new();
        while at + 4 <= plain.len() {
            let pid = u16::from_be_bytes([plain[at], plain[at + 1]]);
            let blp = u16::from_be_bytes([plain[at + 2], plain[at + 3]]);
            at += 4;
            missing.push(pid);
            for bit in 0..16 {
                if blp & (1 << bit) != 0 {
                    missing.push(pid.wrapping_add(bit + 1));
                }
            }
        }
        for sequence in missing {
            self.resend(media_ssrc, socket, sequence);
        }
    }

    fn resend(&mut self, media_ssrc: u32, socket: &UdpSocket, sequence: u16) {
        if let Some(low) = self.low_pipe.as_mut().filter(|p| p.ssrc == media_ssrc) {
            low.resend(self.screen, socket, sequence);
            return;
        }
        if let Some(high) = self.pipe.as_mut() {
            high.resend(self.screen, socket, sequence);
        }
    }

    pub fn finish(&mut self) {
        let kind = if self.screen { PictureKind::Share } else { PictureKind::Camera };
        let users: Vec<String> = self.slots.drain().map(|(uid, _)| uid).collect();
        let video = std::mem::replace(&mut self.video, Video::new(self.controls.clone()));
        video.stop();
        // Clear only this leg's active pictures so stopping one watched stream leaves other
        // watched streams and cameras on screen.
        for user_id in users {
            out::send(&MediaResponse::Picture {
                path: String::new(),
                width: 0,
                height: 0,
                generation: 0,
                user_id,
                kind,
            });
        }
    }
}

/// What a Go Live connection's media thread is given. The gateway thread keeps the websocket.
pub struct Leg {
    pub socket: UdpSocket,
    pub opener: Cipher,
    /// Our audio SSRC on this connection: who a keyframe request is from when no picture is sent.
    pub ssrc: u32,
    pub dave: Arc<Mutex<Dave>>,
    pub controls: Arc<Controls>,
    pub report: Sender<FromMedia>,
    pub stop: Arc<AtomicBool>,
    pub videos: Arc<Mutex<HashMap<u32, Remote>>>,
    pub announced: Arc<AtomicBool>,
    pub user_id: String,
    pub pipe: Option<Pipe>,
    /// Opus on the audio SSRC, when this leg sends. A watcher has none.
    pub audio: Option<AudioSender>,
    pub watch: bool,
    pub stream_owner: Option<String>,
    pub users: Arc<Mutex<HashMap<u32, String>>>,
}

/// One watched share's audio, buffered by RTP sequence and played on the main call's clock.
pub(crate) struct WatchAudio {
    stream: Stream,
    ssrc: u32,
    gain_key: String,
}

impl WatchAudio {
    pub(crate) fn mix(&mut self, mix: &mut [i32; FRAME_SAMPLES], ear: &Ear, ducked: bool) {
        if let Some(frame) = self.stream.pull(&format_args!("Go Live audio ssrc {}", self.ssrc)) {
            self.stream.mix_into(mix, &frame, ear.factor(&self.gain_key, ducked));
        }
    }
}

/// Only the owner of this Go Live leg can contribute sound. The voice connection can have
/// the same audio SSRC, but it has a different transport cipher and DAVE session.
fn receive_audio(leg: &Leg, datagram: &[u8], owner: &str, owner_id: u64, gain_key: &str) {
    if leg.controls.deafened.load(Ordering::Relaxed) || datagram.get(1).is_none_or(|pt| pt & 0x7f != rtp::PAYLOAD_TYPE) {
        return;
    }
    let Ok(packet) = leg.opener.unseal(datagram) else {
        return;
    };
    if lock(&leg.users).get(&packet.ssrc).map(String::as_str) != Some(owner) {
        return;
    }
    let mut again = Vec::new();
    let frame = lock(&leg.dave).open(Some(owner_id), &packet.payload, &mut again);
    if !again.is_empty() {
        let _ = leg.report.send(FromMedia::Dave(again));
    }
    let Ok(frame) = frame else {
        return;
    };
    // Hold the SSRC map through insertion so a disconnect or remap can clear the old audio.
    let users = lock(&leg.users);
    if users.get(&packet.ssrc).map(String::as_str) != Some(owner) {
        return;
    }
    let mut playing = lock(&leg.controls.watched_audio);
    // Stop and deafen can clear the buffer while authentication is in progress.
    if leg.controls.leg_done(true, Some(owner)) || leg.controls.deafened.load(Ordering::Relaxed) {
        return;
    }
    let needs_new = playing.get(owner).is_none_or(|audio| audio.ssrc != packet.ssrc);
    if needs_new {
        if let Some(stream) = Stream::new() {
            playing.insert(owner.to_owned(), WatchAudio { stream, ssrc: packet.ssrc, gain_key: gain_key.to_owned() });
        }
    }
    if let Some(audio) = playing.get_mut(owner) {
        let now = Instant::now();
        audio.stream.last_packet = now;
        audio.stream.arrivals.arrived(packet.timestamp, now);
        if frame == rtp::SILENCE {
            audio.stream.arrivals.paused();
        }
        audio.stream.jitter.insert(packet.sequence, frame);
    }
}

/// Quiet frames after the sound drops before the speaking flag is cleared.
const SOUND_TRAIL: u32 = 5;
/// Below this the share is not "making sound". The 440 Hz harness sits far above it.
const SOUND_GATE: u8 = 8;
const SOUND_BITRATE: i32 = 128_000;

/// The share's sound on a sending Go Live leg. Opened only once sound is asked for, so a
/// silent share never touches a loopback device.
struct Sound {
    sender: AudioSender,
    encoder: Option<opus::Encoder>,
    capture: share_audio::Capture,
    speaking: bool,
    quiet: u32,
}

impl Sound {
    fn tick(&mut self, leg: &Leg) {
        let source = if leg.controls.share() { leg.controls.share_sound() } else { None };
        if !self.capture.current(source.as_ref()) {
            self.quiet = 0;
            if self.speaking {
                let _ = leg.report.send(FromMedia::Soundshare(false));
                self.speaking = false;
            }
            if let Err(detail) = self.capture.select(source, share_audio::open) {
                tracing::warn!("mediad: share audio: {detail}");
                out::send(&MediaResponse::Notice { detail });
            }
        }
        let Some(frame) = self.capture.pull().filter(|_| self.capture.current(leg.controls.share_sound().as_ref())) else {
            self.sender.advance(FRAME as u32);
            return;
        };
        if crate::audio::level(&frame) >= SOUND_GATE {
            self.quiet = 0;
            if !self.speaking {
                let _ = leg.report.send(FromMedia::Soundshare(true));
                self.speaking = true;
            }
            let mut packet = [0u8; 1500];
            if let Some(len) = self.encoder.as_mut().and_then(|encoder| encoder.encode(&frame, &mut packet)) {
                let sealed = lock(&leg.dave).encrypt(&packet[..len]);
                if let Some(sealed) = sealed {
                    if let Some(datagram) = self.sender.seal(&sealed) {
                        let _ = leg.socket.send(&datagram);
                    }
                }
            }
        } else if self.speaking {
            self.quiet += 1;
            if self.quiet > SOUND_TRAIL {
                let _ = leg.report.send(FromMedia::Soundshare(false));
                self.speaking = false;
                self.quiet = 0;
            }
        }
        self.sender.advance(FRAME as u32);
    }
}

/// The media loop of a stream connection. Returns when the leg is stopped. It does not end
/// the process: the voice call's thread is the one that does.
pub fn run(mut leg: Leg) {
    let _timer = rt::FineTimer::hold();
    rt::tick_thread();
    let mut sound = leg.audio.take().map(|sender| Sound {
        sender,
        encoder: opus::Encoder::at(SOUND_BITRATE),
        capture: share_audio::Capture::default(),
        speaking: false,
        quiet: 0,
    });
    let mut drive = Drive::new(leg.controls.clone(), leg.user_id.clone(), leg.videos.clone(), leg.announced.clone(), leg.pipe.take(), true, !leg.watch);
    drive.audio_ssrc = leg.ssrc;
    let owner = leg.stream_owner.as_deref().filter(|_| leg.watch).and_then(|owner| {
        Some((owner.to_owned(), owner.parse().ok()?, protocol::discord_stream_gain_key(owner)))
    });
    let mut datagram = [0u8; 2048];
    let mut next = Instant::now();
    let tick = Duration::from_millis(20);
    while !leg.stop.load(Ordering::Relaxed)
        && !out::over()
        && !leg.controls.leg_done(leg.watch, leg.stream_owner.as_deref())
    {
        let now = Instant::now();
        if now < next {
            let _ = leg.socket.set_read_timeout(Some((next - now).max(Duration::from_micros(200))));
            if let Ok(len) = leg.socket.recv(&mut datagram) {
                let datagram = &datagram[..len];
                if !drive.take(datagram, &leg.opener, &leg.dave, &leg.socket) {
                    if let Some((owner, owner_id, gain_key)) = &owner {
                        receive_audio(&leg, datagram, owner, *owner_id, gain_key);
                    }
                }
            }
            continue;
        }
        next += tick;
        if now > next + tick * 5 {
            next = now + tick;
        }
        drive.tick(&leg.opener, &leg.dave, &leg.socket, &leg.report);
        if let Some(sound) = sound.as_mut() {
            sound.tick(&leg);
        }
    }
    if let Some((owner, _, _)) = &owner {
        lock(&leg.controls.watched_audio).remove(owner);
    }
    drive.finish();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_share_drive_asks_for_the_bitrate_of_the_quality_that_was_picked() {
        let drive = Drive::new(
            Arc::new(Controls::default()),
            "1".into(),
            Arc::new(Mutex::new(HashMap::new())),
            Arc::new(AtomicBool::new(false)),
            None,
            true,
            true,
        );
        crate::picture::choose_quality(Some(protocol::ShareQuality::Balanced));
        assert_eq!(drive.wants().rates.share, 4_000_000);
        crate::picture::choose_quality(Some(protocol::ShareQuality::Low));
        assert_eq!(drive.wants().rates.share, 1_500_000);
        crate::picture::choose_quality(Some(protocol::ShareQuality::Best));
        assert_eq!(drive.wants().rates.share, 8_000_000);
        let cipher = Cipher::new(rtp::AES_GCM, &[7u8; 32]).unwrap();
        let camera = Drive::new_with_low(
            Arc::new(Controls::default()),
            "1".into(),
            Arc::new(Mutex::new(HashMap::new())),
            Arc::new(AtomicBool::new(false)),
            Some(Pipe::with_rid(cipher.clone(), 100, 101, "100")),
            Some(Pipe::with_rid(cipher, 200, 201, "50")),
            false,
            true,
        );
        assert_eq!(camera.wants().rates.share, 0, "a camera does not spend the share's rate");
        assert!(camera.wants().rates.high > 0 && camera.wants().rates.low > 0, "simulcast camera asks for high and low layers");
        crate::picture::choose_quality(None);
    }

    #[test]
    fn a_keyframe_request_names_the_stream_and_opens_with_the_transport_key() {
        let cipher = Cipher::new(rtp::AES_GCM, &[7u8; 32]).unwrap();
        let datagram = picture_loss(&cipher, 0x0102_0304, 0x0a0b_0c0d).unwrap();
        assert_eq!(datagram[..8], [0x81, 206, 0, 2, 1, 2, 3, 4]);
        let end = datagram.len() - 4;
        let counter = datagram[end..].try_into().unwrap();
        assert_eq!(cipher.open_aad(counter, &datagram[..8], &datagram[8..end]).unwrap(), [0x0a, 0x0b, 0x0c, 0x0d]);
    }

    #[test]
    fn a_keyframe_request_never_reuses_a_nonce_of_the_sending_side() {
        // The session hands the receiving side a clone of the sending cipher.
        let seal = Cipher::new(rtp::AES_GCM, &[7u8; 32]).unwrap();
        let opener = seal.clone();
        let sent = seal.seal_aad(&[0u8; 8], b"media").unwrap();
        let asked = picture_loss(&opener, 1, 2).unwrap();
        assert_ne!(sent[sent.len() - 4..], asked[asked.len() - 4..]);
    }

    #[test]
    fn keyframe_requests_for_one_picture_are_spaced() {
        let now = Instant::now();
        assert!(pli_due(None, now));
        assert!(!pli_due(Some(now), now + Duration::from_millis(100)));
        assert!(pli_due(Some(now), now + PLI_EVERY));
    }

    #[test]
    fn a_nack_names_the_stream_and_opens_with_the_transport_key() {
        let cipher = Cipher::new(rtp::AES_GCM, &[7u8; 32]).unwrap();
        let datagram =
            lost_packets(&cipher, 0x0102_0304, 0x0a0b_0c0d, &[11, 14, 16, 18, 40]).unwrap();
        // Two pairs, so the length is two words more than the header's own two.
        assert_eq!(&datagram[..8], [0x81, 205, 0, 4, 1, 2, 3, 4]);
        let end = datagram.len() - 4;
        let counter = datagram[end..].try_into().unwrap();
        let plain = cipher
            .open_aad(counter, &datagram[..8], &datagram[8..end])
            .unwrap();
        assert_eq!(plain, [0x0a, 0x0b, 0x0c, 0x0d, 0, 11, 0, 0x54, 0, 40, 0, 0]);
    }

    #[test]
    fn missing_packets_are_packed_as_pid_and_blp() {
        assert!(missing_packets(&[]).is_empty());
        assert_eq!(missing_packets(&[11]), [(11, 0)]);
        assert_eq!(missing_packets(&[11, 12, 13]), [(11, 0b11)]);
        // Bit i of the blp is pid + i + 1: 14, 16 and 18 under 11.
        assert_eq!(missing_packets(&[11, 14, 16, 18]), [(11, 0x54)]);
        assert_eq!(missing_packets(&[11, 27]), [(11, 1 << 15)]);
        // Seventeen past the pid is a pid of its own.
        assert_eq!(missing_packets(&[11, 28]), [(11, 0), (28, 0)]);
    }

    /// The far end of a watched stream: the voice server's socket, the transport key, and a
    /// drive that receives, as a Go Live watcher does.
    struct Watched {
        drive: Drive,
        /// Ours: what the drive sends on.
        near: UdpSocket,
        /// The voice server's: what it reads the drive's requests from.
        far: UdpSocket,
        cipher: Cipher,
        dave: Arc<Mutex<Dave>>,
        /// Our SSRC, which signs an RTCP message.
        ours: u32,
    }

    /// The remote member's video SSRC.
    const MEDIA: u32 = 5001;
    /// The RTX SSRC op 12 names for it.
    const REPAIR: u32 = 5002;
    /// The member's other simulcast layer, on the same call.
    const OTHER_LAYER: u32 = 5003;
    /// The user behind `MEDIA`.
    const THEM: &str = "333";

    fn watched(can_send: bool) -> Watched {
        let (near, far) = (
            UdpSocket::bind("127.0.0.1:0").unwrap(),
            UdpSocket::bind("127.0.0.1:0").unwrap(),
        );
        near.connect(far.local_addr().unwrap()).unwrap();
        far.connect(near.local_addr().unwrap()).unwrap();
        let cipher = Cipher::new(rtp::AES_GCM, &[7u8; 32]).unwrap();
        let ours = 0x0102_0304;
        let remote = |_ssrc: u32, repair_of: Option<u32>, rid: &str| Remote {
            user_id: THEM.into(),
            repair_of,
            rid: rid.into(),
            quality: 100,
            active: true,
        };
        let videos = HashMap::from([
            (MEDIA, remote(MEDIA, None, "100")),
            (REPAIR, remote(REPAIR, Some(MEDIA), "100")),
            (OTHER_LAYER, remote(OTHER_LAYER, None, "50")),
        ]);
        let drive = Drive::new(
            Arc::new(Controls::default()),
            "222".into(),
            Arc::new(Mutex::new(videos)),
            Arc::new(AtomicBool::new(false)),
            Some(Pipe::with_rid(cipher.clone(), ours, ours + 1, "100")),
            true,
            can_send,
        );
        Watched {
            drive,
            near,
            far,
            cipher,
            dave: Arc::new(Mutex::new(Dave::new(222, 900))),
            ours,
        }
    }

    /// One VP8 packet of `ssrc` arrived at `now`, with a payload descriptor that is cut short: the
    /// assembler takes the packet and makes no frame of it, so nothing is decoded or painted
    /// here, and no keyframe request mixes with the requests under test. Gives what the
    /// assembler took.
    fn arrived(w: &mut Watched, ssrc: u32, sequence: u16, now: Instant) -> Vec<u16> {
        w.drive.receive(
            ssrc,
            THEM,
            VideoCodec::Vp8,
            sequence,
            90_000,
            true,
            &[0x90],
            &w.dave,
            now,
        )
    }

    /// One packet of `MEDIA`.
    fn fed(w: &mut Watched, sequence: u16, now: Instant) -> Vec<u16> {
        arrived(w, MEDIA, sequence, now)
    }

    /// What a tick does about missing packets, at `at`.
    fn ask(w: &mut Watched, at: Instant) {
        w.drive.ask_missing(&w.cipher, &w.dave, &w.near, at);
    }

    /// One RTCP message as the parser in `Drive::rtcp` reads it: who signed it, the stream it is
    /// about, and its (pid, blp) pairs. `None` when nothing was written within `wait`.
    fn asked_within(w: &Watched, wait: Duration) -> Option<(u32, u32, Vec<(u16, u16)>)> {
        w.far.set_read_timeout(Some(wait)).unwrap();
        let mut datagram = [0u8; 2048];
        let len = w.far.recv(&mut datagram).ok()?;
        let datagram = &datagram[..len];
        assert_eq!(
            &datagram[..2],
            [0x81, 205],
            "a Generic NACK: version 2, FMT 1, PT 205"
        );
        let words = u16::from_be_bytes([datagram[2], datagram[3]]);
        // The length counts the header and the sealed body; the tag and the counter follow.
        assert_eq!(
            datagram.len(),
            4 * (usize::from(words) + 1) + 16 + 4,
            "the length counts the whole packet, less one word"
        );
        let end = datagram.len() - 4;
        let counter = datagram[end..].try_into().unwrap();
        let plain = w
            .cipher
            .open_aad(counter, &datagram[..8], &datagram[8..end])
            .expect("sealed with the transport key");
        let from = u32::from_be_bytes([datagram[4], datagram[5], datagram[6], datagram[7]]);
        let media = u32::from_be_bytes([plain[0], plain[1], plain[2], plain[3]]);
        let pairs = plain[4..]
            .chunks_exact(4)
            .map(|pair| {
                (
                    u16::from_be_bytes([pair[0], pair[1]]),
                    u16::from_be_bytes([pair[2], pair[3]]),
                )
            })
            .collect();
        Some((from, media, pairs))
    }

    /// The next request the drive wrote, if it wrote one.
    fn asked(w: &Watched) -> Option<(u32, u32, Vec<(u16, u16)>)> {
        asked_within(w, Duration::from_millis(100))
    }

    /// Every request the drive has written so far, without waiting for another: what a tick wrote
    /// is in the socket before it returns. The read waits a few milliseconds to hear that there
    /// is no more; a wait of zero is not one the socket accepts.
    fn every_ask(w: &Watched) -> Vec<(u32, u32, Vec<(u16, u16)>)> {
        std::iter::from_fn(|| asked_within(w, Duration::from_millis(5))).collect()
    }

    #[test]
    fn a_hole_that_outlives_the_reorder_window_is_asked_for_with_one_nack() {
        let mut w = watched(false);
        let now = Instant::now();
        fed(&mut w, 10, now);
        fed(&mut w, 12, now);
        ask(&mut w, now);
        assert!(
            asked(&w).is_none(),
            "nothing is asked inside the reorder window"
        );
        ask(&mut w, now + REORDER_WINDOW - Duration::from_millis(1));
        assert!(every_ask(&w).is_empty(), "nor in its last millisecond");
        ask(&mut w, now + REORDER_WINDOW);
        let (from, media, pairs) =
            asked(&w).expect("the lost packet is asked for once the window has passed");
        assert_eq!(
            (from, media),
            (w.ours, MEDIA),
            "signed by our SSRC, about the primary SSRC"
        );
        assert_eq!(pairs, [(11, 0)]);
        assert!(every_ask(&w).is_empty(), "one NACK, not one per tick");
    }

    #[test]
    fn several_holes_travel_in_one_nack_as_pid_and_blp() {
        let mut w = watched(false);
        let now = Instant::now();
        for n in [10u16, 12, 30, 32] {
            fed(&mut w, n, now);
        }
        ask(&mut w, now + REORDER_WINDOW);
        let (_, media, pairs) = asked(&w).expect("one NACK for the stream");
        assert_eq!(media, MEDIA);
        assert_eq!(
            pairs,
            [(11, 0xfffe), (28, 0b0101)],
            "11 with 13 to 27 under it, then 28 with 29 and 31"
        );
        assert!(every_ask(&w).is_empty(), "one NACK, not one per hole");
    }

    #[test]
    fn a_packet_that_arrives_reordered_inside_the_window_is_no_loss() {
        let mut w = watched(false);
        let now = Instant::now();
        assert_eq!(
            fed(&mut w, 10, now),
            [10],
            "a packet in order goes on at once"
        );
        assert!(fed(&mut w, 12, now).is_empty(), "12 waits for 11");
        assert_eq!(w.drive.held(MEDIA), 1);
        assert_eq!(
            fed(&mut w, 11, now + Duration::from_millis(20)),
            [11, 12],
            "the hole filled: both go on, in order"
        );
        assert_eq!(w.drive.held(MEDIA), 0);
        assert!(w.drive.holes(MEDIA).is_empty());
        ask(&mut w, now + REORDER_WINDOW);
        assert!(
            asked(&w).is_none(),
            "a packet that was only reordered is not asked for"
        );
    }

    #[test]
    fn sequence_numbers_wrap_from_65535_to_0() {
        let mut w = watched(false);
        let now = Instant::now();
        for n in [65_534u16, 0, 1] {
            fed(&mut w, n, now);
        }
        ask(&mut w, now + REORDER_WINDOW);
        let (_, _, pairs) = asked(&w).expect("65_535 is asked for across the wrap");
        assert_eq!(pairs, [(65_535, 0)]);
        assert!(every_ask(&w).is_empty(), "and not 0 or 1, which arrived");
    }

    #[test]
    fn a_jump_that_is_a_new_stream_asks_for_nothing() {
        let mut w = watched(false);
        let now = Instant::now();
        fed(&mut w, 10, now);
        fed(&mut w, 12, now);
        assert_eq!(w.drive.held(MEDIA), 1, "a hole, and a packet waiting on it");
        fed(&mut w, 30_000, now + Duration::from_millis(20));
        assert_eq!(
            (w.drive.held(MEDIA), w.drive.holes(MEDIA).len()),
            (0, 0),
            "nothing of the old stream is kept"
        );
        fed(&mut w, 30_002, now + Duration::from_millis(20));
        ask(&mut w, now + REORDER_WINDOW + Duration::from_millis(20));
        let (_, _, pairs) = asked(&w).expect("the new stream's own hole is asked for");
        assert_eq!(pairs, [(30_001, 0)], "and nothing between 10 and 30_000");
        assert!(asked(&w).is_none());
    }

    #[test]
    fn the_same_hole_is_asked_for_again_only_after_the_retry_interval_and_not_past_the_maximum() {
        let mut w = watched(false);
        let now = Instant::now();
        fed(&mut w, 10, now);
        fed(&mut w, 12, now);
        let first = now + REORDER_WINDOW;
        ask(&mut w, first);
        assert_eq!(
            asked(&w).map(|sent| sent.2),
            Some(vec![(11, 0)]),
            "the first ask"
        );
        ask(&mut w, first + RETRY_EVERY - Duration::from_millis(1));
        assert!(every_ask(&w).is_empty(), "not again before the retry interval");
        for n in 1..MAX_ASKS {
            ask(&mut w, first + RETRY_EVERY * u32::from(n));
            assert_eq!(
                asked(&w).map(|sent| sent.2),
                Some(vec![(11, 0)]),
                "ask {}",
                n + 1
            );
        }
        ask(&mut w, first + RETRY_EVERY * u32::from(MAX_ASKS));
        assert!(every_ask(&w).is_empty(), "not past the maximum");
        assert!(w.drive.holes(MEDIA).is_empty(), "and the hole is given up");
    }

    #[test]
    fn a_hole_further_back_than_a_sender_keeps_is_not_asked_for() {
        let mut w = watched(false);
        let now = Instant::now();
        fed(&mut w, 10, now);
        // The stream goes on in order, and every packet of it waits behind the hole.
        for n in 12..11 + ASK_BACK as u16 {
            fed(&mut w, n, now + Duration::from_millis(1));
        }
        // The hole was noticed when 12 came, a millisecond after `now`: its window ends then too.
        ask(&mut w, now + Duration::from_millis(1) + REORDER_WINDOW);
        assert_eq!(
            asked(&w).map(|sent| sent.2),
            Some(vec![(11, 0)]),
            "one packet less is still inside what a sender keeps"
        );
        fed(&mut w, 11 + ASK_BACK as u16, now + Duration::from_millis(1));
        // Past what a sender keeps. The hole's second ask would be due now as well, so that it
        // is not sent is the bound's doing and not the clock's.
        ask(&mut w, now + Duration::from_millis(1) + REORDER_WINDOW + RETRY_EVERY);
        assert!(
            asked(&w).is_none(),
            "this far back, the sender can no longer have it"
        );
        assert_eq!(
            (w.drive.holes(MEDIA), w.drive.held(MEDIA)),
            (vec![11], 128),
            "what came after is still held, up to the buffer's bound"
        );
    }

    #[test]
    fn the_oldest_hole_gives_way_when_the_buffer_is_full() {
        let mut w = watched(false);
        let now = Instant::now();
        fed(&mut w, 10, now);
        let full = 12 + HOLD_PACKETS as u16;
        let mut let_go = None;
        for n in 12..=full + 2 {
            let taken = fed(&mut w, n, now + Duration::from_millis(1));
            assert!(
                w.drive.held(MEDIA) <= HOLD_PACKETS,
                "never more than {HOLD_PACKETS} packets: {}",
                w.drive.held(MEDIA)
            );
            assert!(
                taken.windows(2).all(|pair| pair[1] == pair[0] + 1),
                "released in order: {taken:?}"
            );
            if taken.len() > 1 {
                let_go = Some((n, taken));
            }
        }
        let (n, taken) = let_go.expect("the buffer let go once it was full");
        assert_eq!(n, full, "at the packet past the bound");
        assert_eq!(
            (taken.first(), taken.last()),
            (Some(&12), Some(&full)),
            "everything that waited, from the packet after the hole"
        );
        assert!(
            w.drive.holes(MEDIA).is_empty(),
            "the hole was given up, not the packets behind it"
        );
    }

    #[test]
    fn the_buffer_gives_way_by_bytes_before_a_few_big_packets_fill_memory() {
        let mut w = watched(false);
        let now = Instant::now();
        fed(&mut w, 10, now);
        // Far larger than a real packet, so the bound is reached in a handful of them.
        let payload = vec![0x10u8; 60_000];
        let mut most = 0;
        for n in 12..=20u16 {
            w.drive.receive(
                MEDIA,
                THEM,
                VideoCodec::Vp8,
                n,
                90_000,
                true,
                &payload,
                &w.dave,
                now + Duration::from_millis(1),
            );
            most = most.max(w.drive.held(MEDIA));
            assert!(
                w.drive.held_bytes(MEDIA) <= HOLD_BYTES,
                "never more than {HOLD_BYTES} bytes: {}",
                w.drive.held_bytes(MEDIA)
            );
        }
        // Four such packets are under the bound in bytes, and the fifth is what gives way: the
        // count never came near HOLD_PACKETS.
        assert_eq!(most, 4, "bytes gave way first, four packets in");
        assert!(w.drive.holes(MEDIA).is_empty());
    }

    #[test]
    fn an_rtx_repair_that_arrives_fills_the_hole() {
        let mut w = watched(false);
        let now = Instant::now();
        fed(&mut w, 10, now);
        fed(&mut w, 12, now);
        ask(&mut w, now + REORDER_WINDOW);
        assert!(asked(&w).is_some(), "asked once");
        // The repair on the RTX SSRC: the original sequence number, then the packet.
        let mut rtx = VideoSender::new(w.cipher.clone(), REPAIR);
        let (datagram, _) = rtx
            .seal(
                rtp::VP8_RTX,
                false,
                90_000,
                &[0x00, 0x0b, 0x10, 0x00, 0x10],
                &[],
            )
            .unwrap();
        assert!(
            w.drive.take(&datagram, &w.cipher, &w.dave, &w.near),
            "an RTX packet is video"
        );
        assert!(w.drive.holes(MEDIA).is_empty(), "the hole is filled");
        assert_eq!(
            fed(&mut w, 13, now + Duration::from_millis(10)),
            [13],
            "and what follows goes on"
        );
        ask(&mut w, now + REORDER_WINDOW + RETRY_EVERY);
        assert!(every_ask(&w).is_empty(), "nothing more is asked for it");
    }

    #[test]
    fn a_late_packet_after_the_hole_was_given_up_harms_nothing() {
        let mut w = watched(false);
        let now = Instant::now();
        fed(&mut w, 10, now);
        fed(&mut w, 12, now);
        assert_eq!(w.drive.holes(MEDIA), [11]);
        for n in 0..=u32::from(MAX_ASKS) {
            ask(&mut w, now + REORDER_WINDOW + RETRY_EVERY * n);
        }
        assert_eq!(
            every_ask(&w).len(),
            usize::from(MAX_ASKS),
            "asked as often as the maximum, and no more"
        );
        assert!(
            w.drive.holes(MEDIA).is_empty(),
            "given up once the last ask had time to come back"
        );
        assert_eq!(w.drive.held(MEDIA), 0, "and what waited on it went on");
        assert!(
            fed(&mut w, 11, now + Duration::from_secs(2)).is_empty(),
            "the late packet is no second gap"
        );
        assert!(w.drive.holes(MEDIA).is_empty());
        assert_eq!(
            fed(&mut w, 13, now + Duration::from_secs(2)),
            [13],
            "the stream goes on"
        );
        ask(&mut w, now + Duration::from_secs(3));
        assert!(every_ask(&w).is_empty(), "and nothing is asked after it");
    }

    #[test]
    fn a_nack_never_reuses_a_nonce_of_the_sending_side() {
        let mut w = watched(false);
        // The session hands the receiving side a clone of the sending cipher, which has sealed already.
        let sent = w.cipher.seal_aad(&[0u8; 8], b"media").unwrap();
        let now = Instant::now();
        fed(&mut w, 10, now);
        fed(&mut w, 12, now);
        ask(&mut w, now + REORDER_WINDOW);
        w.far
            .set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        let mut datagram = [0u8; 2048];
        let len = w.far.recv(&mut datagram).expect("a NACK");
        assert_ne!(
            sent[sent.len() - 4..],
            datagram[len - 4..len],
            "a nonce of its own"
        );
    }

    #[test]
    fn a_stream_that_vanishes_leaves_no_state_behind() {
        let mut w = watched(false);
        let now = Instant::now();
        fed(&mut w, 10, now);
        fed(&mut w, 12, now);
        assert_eq!(w.drive.holes(MEDIA), [11]);
        lock(&w.drive.videos).clear();
        w.drive.last_prune -= Duration::from_secs(1);
        w.drive.prune_vanished();
        assert!(w.drive.holes(MEDIA).is_empty(), "its holes went with it");
        assert_eq!(w.drive.held(MEDIA), 0);
        ask(&mut w, now + REORDER_WINDOW);
        assert!(
            asked(&w).is_none(),
            "and nothing is asked for a video that left"
        );
    }

    #[test]
    fn a_layer_switch_drops_the_old_streams_holes() {
        let mut w = watched(false);
        let now = Instant::now();
        fed(&mut w, 10, now);
        // The picture's slot, on the layer being left.
        w.drive
            .paint(MEDIA, THEM, VideoCodec::Vp8, vec![0x00, 0x10]);
        fed(&mut w, 12, now);
        assert_eq!(w.drive.holes(MEDIA), [11], "a hole on the layer being left");
        // The same person's picture arrives on another SSRC: the server switched layer.
        w.drive
            .paint(OTHER_LAYER, THEM, VideoCodec::Vp8, vec![0x00, 0x10]);
        assert!(
            w.drive.holes(MEDIA).is_empty(),
            "the old SSRC's holes must not reach the new one"
        );
        assert_eq!(w.drive.held(MEDIA), 0);
        ask(&mut w, now + REORDER_WINDOW + Duration::from_millis(20));
        assert!(
            asked(&w).is_none(),
            "and nothing is asked for the layer that was left"
        );
        // The paint above started this leg's decode thread: end it.
        w.drive.finish();
    }

    #[test]
    fn a_watch_only_connection_asks_for_lost_packets_too() {
        let mut w = watched(false);
        assert!(!w.drive.can_send);
        let now = Instant::now();
        fed(&mut w, 10, now);
        fed(&mut w, 12, now);
        // What the loop runs, at the first tick past the window.
        w.drive.tick_at(
            &w.cipher,
            &w.dave,
            &w.near,
            &std::sync::mpsc::channel().0,
            now + REORDER_WINDOW,
        );
        let (from, media, pairs) = asked(&w)
            .expect("a watcher asks too: on the same side of the send check as a keyframe request");
        assert_eq!((from, media, pairs), (w.ours, MEDIA, vec![(11, 0)]));
    }

    #[test]
    fn a_packet_that_waited_between_two_holes_goes_on_when_they_are_given_up() {
        let mut w = watched(false);
        let now = Instant::now();
        fed(&mut w, 10, now);
        // 12 came early and waits on 11; 14 found 11 and 13 missing.
        assert!(fed(&mut w, 12, now).is_empty());
        assert!(fed(&mut w, 14, now).is_empty());
        assert_eq!((w.drive.holes(MEDIA), w.drive.held(MEDIA)), (vec![11, 13], 2));
        assert!(fed(&mut w, 15, now).is_empty());
        // Nothing repairs them: both are given up, and all that waited goes on, in order.
        let at = now + REORDER_WINDOW + RETRY_EVERY * u32::from(MAX_ASKS);
        ask(&mut w, at);
        assert!(w.drive.holes(MEDIA).is_empty(), "both holes are given up");
        assert_eq!(w.drive.held(MEDIA), 0, "and nothing waits on them any more");
        assert_eq!(fed(&mut w, 16, at), [16], "the stream goes on");
        ask(&mut w, at + RETRY_EVERY);
        assert!(every_ask(&w).is_empty(), "and a given-up hole is not asked for again");
    }

    /// Three losses in a row, each asked for as often as a hole is asked for and never repaired:
    /// what makes a stream stop waiting for repairs. Leaves `now` at the last give-up and `at`
    /// at the last packet that came.
    fn stops_waiting(w: &mut Watched, now: &mut Instant, at: &mut u16) {
        for _ in 0..UNANSWERED {
            *at += 2;
            assert!(fed(w, *at, *now).is_empty(), "a hole, and what came after it waits");
            for n in 0..MAX_ASKS {
                ask(w, *now + REORDER_WINDOW + RETRY_EVERY * u32::from(n));
            }
            assert_eq!(
                every_ask(w).len(),
                usize::from(MAX_ASKS),
                "asked for in full while the stream still asks"
            );
            *now += REORDER_WINDOW + RETRY_EVERY * u32::from(MAX_ASKS);
            ask(w, *now);
        }
        assert_eq!(
            (w.drive.held(MEDIA), w.drive.holes(MEDIA).len()),
            (0, 0),
            "every hole was given up, and none was repaired"
        );
    }

    #[test]
    fn a_stream_whose_losses_are_never_repaired_stops_waiting_for_them() {
        let mut w = watched(false);
        let (mut now, mut at) = (Instant::now(), 10u16);
        fed(&mut w, at, now);
        stops_waiting(&mut w, &mut now, &mut at);
        // The stream has stopped waiting for repairs. The first hole after that is the probe:
        // asked for once, and held as long as a hole asked for in full is, so that its one ask
        // has the time such a hole gives its first.
        let life = REORDER_WINDOW + RETRY_EVERY * u32::from(MAX_ASKS);
        at += 2;
        assert!(fed(&mut w, at, now).is_empty());
        ask(&mut w, now + REORDER_WINDOW);
        assert!(asked(&w).is_some(), "one ask, to find out whether the server answers again");
        assert_eq!(w.drive.held(MEDIA), 1, "held for its ask");
        ask(&mut w, now + REORDER_WINDOW + RETRY_EVERY);
        assert_eq!(
            w.drive.held(MEDIA),
            1,
            "and past one retry interval: its ask has the time a first ask has"
        );
        ask(&mut w, now + life);
        assert_eq!(w.drive.held(MEDIA), 0, "and no longer than the life of a hole asked for in full");
        assert!(every_ask(&w).is_empty(), "nothing more is asked of it");
        // A hole inside the interval of that probe is held for the reorder window alone, and
        // nothing is asked for it.
        now += life;
        at += 2;
        assert!(fed(&mut w, at, now).is_empty());
        ask(&mut w, now + REORDER_WINDOW - Duration::from_millis(1));
        assert_eq!(w.drive.held(MEDIA), 1, "inside the window");
        ask(&mut w, now + REORDER_WINDOW);
        assert_eq!(w.drive.held(MEDIA), 0, "and no longer than the window");
        assert!(every_ask(&w).is_empty(), "nothing is asked of a server that never answers");
    }

    #[test]
    fn a_packet_that_was_only_reordered_is_no_repair_and_does_not_restart_the_asking() {
        let mut w = watched(false);
        let mut now = Instant::now();
        let mut at = 10u16;
        fed(&mut w, at, now);
        for _ in 0..UNANSWERED {
            // A packet out of order inside the window leaves no hole, and no one was asked for
            // it. It says nothing of the server, whatever holes were given up before it.
            at += 2;
            assert!(fed(&mut w, at, now).is_empty(), "what came after it waits");
            assert_eq!(
                fed(&mut w, at - 1, now + Duration::from_millis(10)),
                [at - 1, at],
                "reordered inside the window, and so no loss"
            );
            // A loss, asked for as often as a hole is asked for, and never repaired.
            now += Duration::from_millis(10);
            at += 2;
            assert!(fed(&mut w, at, now).is_empty(), "a hole");
            for n in 0..MAX_ASKS {
                ask(&mut w, now + REORDER_WINDOW + RETRY_EVERY * u32::from(n));
            }
            assert_eq!(every_ask(&w).len(), usize::from(MAX_ASKS), "asked for in full");
            now += REORDER_WINDOW + RETRY_EVERY * u32::from(MAX_ASKS);
            ask(&mut w, now);
        }
        assert!(w.drive.holes(MEDIA).is_empty(), "the holes are given up");
        // Three holes the server never answered, and no repair among them: the stream has
        // stopped waiting, and its first hole after that is asked for once, and no more. A
        // packet that was only reordered is no repair, and did not start the asking again.
        at += 2;
        assert!(fed(&mut w, at, now).is_empty());
        ask(&mut w, now + REORDER_WINDOW);
        assert!(asked(&w).is_some(), "one ask, and no more than one");
        ask(&mut w, now + REORDER_WINDOW + RETRY_EVERY);
        assert!(
            asked(&w).is_none(),
            "a packet that was only reordered is no repair: the asking does not start again on it"
        );
    }

    #[test]
    fn a_stream_whose_server_answers_again_is_asked_for_in_full_again() {
        let mut w = watched(false);
        let (mut now, mut at) = (Instant::now(), 10u16);
        fed(&mut w, at, now);
        stops_waiting(&mut w, &mut now, &mut at);
        // The first hole after that is the probe, asked for once. The server takes 200 ms to
        // answer: the probe is held until its life is over, and still open when that comes.
        at += 2;
        assert!(fed(&mut w, at, now).is_empty());
        ask(&mut w, now + REORDER_WINDOW);
        assert_eq!(asked(&w).map(|sent| sent.2), Some(vec![(at - 1, 0)]), "the one ask");
        ask(&mut w, now + REORDER_WINDOW + RETRY_EVERY);
        now += REORDER_WINDOW + 2 * RETRY_EVERY;
        assert_eq!(w.drive.holes(MEDIA), [at - 1], "the probe is open until its life is over");
        assert_eq!(fed(&mut w, at - 1, now), [at - 1, at], "and its repair, 200 ms after the ask, fills it");
        // A repair after an ask: the next loss is asked for in full again.
        let lost = at + 1;
        at += 2;
        assert!(fed(&mut w, at, now).is_empty());
        for n in 0..MAX_ASKS {
            ask(&mut w, now + REORDER_WINDOW + RETRY_EVERY * u32::from(n));
            assert_eq!(asked(&w).map(|sent| sent.2), Some(vec![(lost, 0)]), "ask {}", n + 1);
        }
    }

    #[test]
    fn a_stream_that_asks_for_nothing_asks_again_once_every_probe_interval() {
        let mut w = watched(false);
        let (mut now, mut at) = (Instant::now(), 10u16);
        fed(&mut w, at, now);
        stops_waiting(&mut w, &mut now, &mut at);
        // The first hole after that is the probe, and its repair is lost.
        at += 2;
        assert!(fed(&mut w, at, now).is_empty());
        ask(&mut w, now + REORDER_WINDOW);
        assert_eq!(asked(&w).map(|sent| sent.2), Some(vec![(at - 1, 0)]), "the probe");
        let probed = now;
        // No hole inside the interval is asked for: each is held for the reorder window alone.
        let life = REORDER_WINDOW + RETRY_EVERY * u32::from(MAX_ASKS);
        for _ in 0..3 {
            now += life;
            at += 2;
            assert!(fed(&mut w, at, now).is_empty());
            ask(&mut w, now + REORDER_WINDOW);
            assert_eq!(w.drive.held(MEDIA), 0, "held for the reorder window alone");
            assert!(every_ask(&w).is_empty(), "no probe inside the interval");
        }
        // One interval since the probe: the next hole is a probe again.
        now = probed + PROBE_EVERY;
        at += 2;
        assert!(fed(&mut w, at, now).is_empty());
        ask(&mut w, now + REORDER_WINDOW);
        assert_eq!(
            asked(&w).map(|sent| sent.2),
            Some(vec![(at - 1, 0)]),
            "a probe again, one interval after the last"
        );
        assert_eq!(w.drive.held(MEDIA), 1, "held for its one ask");
    }

    #[test]
    fn the_first_hole_after_a_stream_stops_is_a_probe_however_recent_the_last_one_was() {
        let mut w = watched(false);
        let (mut now, mut at) = (Instant::now(), 10u16);
        fed(&mut w, at, now);
        // It stops, and the probe is answered at once.
        stops_waiting(&mut w, &mut now, &mut at);
        at += 2;
        assert!(fed(&mut w, at, now).is_empty());
        ask(&mut w, now + REORDER_WINDOW);
        assert!(asked(&w).is_some(), "the probe");
        let probed = now;
        now += REORDER_WINDOW + Duration::from_millis(20);
        assert_eq!(fed(&mut w, at - 1, now), [at - 1, at], "answered");
        // It stops again inside the interval of that probe.
        stops_waiting(&mut w, &mut now, &mut at);
        assert!(now.duration_since(probed) < PROBE_EVERY, "inside the interval");
        at += 2;
        assert!(fed(&mut w, at, now).is_empty());
        ask(&mut w, now + REORDER_WINDOW);
        assert!(
            asked(&w).is_some(),
            "and the first hole after it stopped again is a probe at once"
        );
    }

    #[test]
    fn a_hole_that_no_tick_asked_for_says_nothing_of_the_server() {
        let mut w = watched(false);
        let mut now = Instant::now();
        let mut at = 10u16;
        fed(&mut w, at, now);
        for _ in 0..UNANSWERED {
            // The ticks were so far apart that the life of the hole ended before any of them.
            at += 2;
            assert!(fed(&mut w, at, now).is_empty());
            now += REORDER_WINDOW + RETRY_EVERY * u32::from(MAX_ASKS);
            ask(&mut w, now);
            assert!(every_ask(&w).is_empty(), "asked for at no tick");
        }
        // Nobody was asked, so nobody failed to answer: the next hole is asked for in full.
        at += 2;
        assert!(fed(&mut w, at, now).is_empty());
        for n in 0..MAX_ASKS {
            ask(&mut w, now + REORDER_WINDOW + RETRY_EVERY * u32::from(n));
            assert_eq!(asked(&w).map(|sent| sent.2), Some(vec![(at - 1, 0)]), "ask {}", n + 1);
        }
    }

    #[test]
    fn a_hole_made_while_the_stream_still_asked_keeps_its_full_life_though_the_stream_stops() {
        let mut w = watched(false);
        let now = Instant::now();
        fed(&mut w, 10, now);
        // Three losses at one moment, asked for as often as a hole is asked for and never
        // repaired: the stream stops waiting when they are given up.
        assert!(fed(&mut w, 14, now).is_empty());
        assert_eq!(w.drive.holes(MEDIA), [11, 12, 13]);
        for n in 0..MAX_ASKS {
            ask(&mut w, now + REORDER_WINDOW + RETRY_EVERY * u32::from(n));
        }
        assert_eq!(every_ask(&w).len(), usize::from(MAX_ASKS));
        // A fourth loss while the stream still asks, and so for its whole life.
        let fourth = now + Duration::from_millis(200);
        assert!(fed(&mut w, 16, fourth).is_empty());
        assert_eq!(w.drive.holes(MEDIA), [11, 12, 13, 15]);
        let stopped = now + REORDER_WINDOW + RETRY_EVERY * u32::from(MAX_ASKS);
        ask(&mut w, stopped);
        assert_eq!(w.drive.holes(MEDIA), [15], "the fourth is open still");
        assert_eq!(every_ask(&w).len(), 1, "and it is asked for");
        // It is asked for twice more, though the stream has stopped, and given up only at the
        // end of its own life.
        ask(&mut w, stopped + RETRY_EVERY);
        assert_eq!(every_ask(&w).len(), 1, "the second ask");
        ask(&mut w, stopped + 2 * RETRY_EVERY - Duration::from_millis(20));
        assert_eq!(every_ask(&w).len(), 1, "the third ask, still inside its life");
        ask(&mut w, fourth + REORDER_WINDOW + RETRY_EVERY * u32::from(MAX_ASKS));
        assert!(w.drive.holes(MEDIA).is_empty(), "given up at the end of its life");
        assert_eq!(w.drive.held(MEDIA), 0);
        assert!(every_ask(&w).is_empty(), "and not past the maximum");
    }

    #[test]
    fn a_hole_that_ends_before_an_older_one_leaves_no_packet_waiting_above_it() {
        // Each hole keeps the life it was made with, so a younger one can end first. The stream
        // has stopped: its first hole is the probe and lives longest, and a hole made after it
        // is never asked for and ends with the reorder window.
        for probe_is_filled in [true, false] {
            let mut w = watched(false);
            let (mut now, mut at) = (Instant::now(), 10u16);
            fed(&mut w, at, now);
            stops_waiting(&mut w, &mut now, &mut at);
            let (probe, younger) = (at + 1, at + 3);
            at += 2;
            assert!(fed(&mut w, at, now).is_empty());
            at += 2;
            assert!(fed(&mut w, at, now + Duration::from_millis(30)).is_empty());
            assert_eq!((w.drive.holes(MEDIA), w.drive.held(MEDIA)), (vec![probe, younger], 2));
            // The younger hole is given up while the probe is open, and the probe is asked for.
            ask(&mut w, now + Duration::from_millis(100));
            assert_eq!(every_ask(&w).len(), 1, "the probe is asked for once");
            assert_eq!(
                (w.drive.holes(MEDIA), w.drive.held(MEDIA)),
                (vec![probe], 2),
                "the younger hole is gone, and both packets wait on the probe"
            );
            let life = REORDER_WINDOW + RETRY_EVERY * u32::from(MAX_ASKS);
            if probe_is_filled {
                assert_eq!(
                    fed(&mut w, probe, now + Duration::from_millis(120)),
                    [probe, probe + 1, younger + 1],
                    "the probe is filled, and all that waited goes on"
                );
            } else {
                ask(&mut w, now + life);
                assert_eq!(
                    (w.drive.holes(MEDIA).len(), w.drive.held(MEDIA)),
                    (0, 0),
                    "the probe is given up, and all that waited goes on"
                );
            }
            assert_eq!(w.drive.held(MEDIA), 0, "nothing is left waiting (probe filled: {probe_is_filled})");
            assert_eq!(
                fed(&mut w, at + 1, now + Duration::from_secs(1)),
                [at + 1],
                "and the next packet goes straight on (probe filled: {probe_is_filled})"
            );
        }
    }

    #[test]
    fn a_hole_the_buffers_bound_gives_up_is_not_held_against_the_server() {
        let mut w = watched(false);
        let mut now = Instant::now();
        let mut at = 10u16;
        fed(&mut w, at, now);
        for _ in 0..UNANSWERED {
            // A hole, asked for once. Then more packets than the buffer holds behind one hole
            // arrive before any repair could, and the bound gives the hole up.
            at += 2;
            assert!(fed(&mut w, at, now).is_empty());
            ask(&mut w, now + REORDER_WINDOW);
            assert_eq!(every_ask(&w).len(), 1, "asked once");
            now += Duration::from_millis(10);
            for _ in 0..=HOLD_PACKETS {
                at += 1;
                fed(&mut w, at, now);
            }
            assert_eq!(
                (w.drive.holes(MEDIA).len(), w.drive.held(MEDIA)),
                (0, 0),
                "the bound gave the hole up, and everything that waited went on"
            );
            now += Duration::from_millis(100);
        }
        // The server was never given the time to answer: none of this counts against it, and the
        // next hole is asked for in full.
        at += 2;
        assert!(fed(&mut w, at, now).is_empty());
        for n in 0..MAX_ASKS {
            ask(&mut w, now + REORDER_WINDOW + RETRY_EVERY * u32::from(n));
            assert_eq!(asked(&w).map(|sent| sent.2), Some(vec![(at - 1, 0)]), "ask {}", n + 1);
        }
    }

    #[test]
    fn the_probe_is_a_hole_the_sender_can_still_have() {
        let mut w = watched(false);
        let (mut now, mut at) = (Instant::now(), 10u16);
        fed(&mut w, at, now);
        stops_waiting(&mut w, &mut now, &mut at);
        // A gap longer than a sender keeps to retransmit, noticed at once. Only its newest holes
        // can be asked for, so the probe goes to one of them.
        at += ASK_BACK as u16 + 2;
        assert!(fed(&mut w, at, now).is_empty());
        ask(&mut w, now + REORDER_WINDOW);
        assert_eq!(
            asked(&w).map(|sent| sent.2),
            Some(vec![(at - 1, 0)]),
            "the newest hole of the gap is the probe, and it is asked for"
        );
    }

    #[test]
    fn a_hole_that_was_given_up_behind_an_older_one_is_not_made_again_by_a_later_packet() {
        let mut w = watched(false);
        let (mut now, mut at) = (Instant::now(), 10u16);
        fed(&mut w, at, now);
        stops_waiting(&mut w, &mut now, &mut at);
        // The stream has stopped: the probe is open and lives longest. A hole made after it is
        // never asked for and ends with the reorder window, while the probe is still open.
        let (probe, gone) = (at + 1, at + 3);
        at += 2;
        assert!(fed(&mut w, at, now).is_empty());
        at += 2;
        assert!(fed(&mut w, at, now + Duration::from_millis(70)).is_empty());
        ask(&mut w, now + Duration::from_millis(130));
        every_ask(&w);
        assert_eq!((w.drive.holes(MEDIA), w.drive.held(MEDIA)), (vec![probe], 2), "{gone} is given up behind the probe");
        // A later packet notices the gap again: a hole that was given up is not made a second
        // time, with a new life and, if the stream asked in full again by then, a new ask and a
        // new count against the server.
        at += 2;
        assert!(fed(&mut w, at, now + Duration::from_millis(150)).is_empty());
        assert_eq!(
            (w.drive.holes(MEDIA), w.drive.held(MEDIA)),
            (vec![probe, at - 1], 3),
            "only the hole in front of the new packet"
        );
        // The packet for the number that was given up arrives late: it waits for its turn.
        assert!(fed(&mut w, gone, now + Duration::from_millis(160)).is_empty());
        let life = REORDER_WINDOW + RETRY_EVERY * u32::from(MAX_ASKS);
        ask(&mut w, now + life);
        assert_eq!((w.drive.holes(MEDIA).len(), w.drive.held(MEDIA)), (0, 0), "and everything that waited goes on");
        assert!(
            w.drive.taken().ends_with(&[probe + 1, gone, gone + 1, at]),
            "in order: {:?}",
            w.drive.taken()
        );
    }

    #[test]
    fn the_first_hole_after_a_stream_stops_again_is_a_probe_though_no_hole_was_made_in_full_in_between() {
        let mut w = watched(false);
        let now = Instant::now();
        let life = REORDER_WINDOW + RETRY_EVERY * u32::from(MAX_ASKS);
        fed(&mut w, 10, now);
        // Three holes asked for in full and never repaired: the stream stops when they are given
        // up. Three more are made before that, and outlive them.
        assert!(fed(&mut w, 14, now).is_empty());
        for n in 0..MAX_ASKS {
            ask(&mut w, now + REORDER_WINDOW + RETRY_EVERY * u32::from(n));
        }
        assert_eq!(every_ask(&w).len(), usize::from(MAX_ASKS));
        let late = now + Duration::from_millis(300);
        assert!(fed(&mut w, 18, late).is_empty());
        let stopped = now + life;
        ask(&mut w, stopped);
        every_ask(&w);
        // The stream has stopped: the next hole is the probe. A hole made after it is never asked
        // for, and ends with the reorder window.
        let probed = stopped + Duration::from_millis(10);
        assert!(fed(&mut w, 20, probed).is_empty());
        assert!(fed(&mut w, 22, probed + Duration::from_millis(10)).is_empty());
        ask(&mut w, probed + Duration::from_millis(80));
        assert_eq!(every_ask(&w).len(), 1, "the probe is asked for once, and nothing else");
        assert_eq!(w.drive.holes(MEDIA), [15, 16, 17, 19], "21 ended with its window; the three older holes and the probe are open");
        // The probe is answered. No hole is made while the stream asks in full again, and the
        // three older holes are given up unfilled: it stops a second time.
        assert!(fed(&mut w, 19, probed + Duration::from_millis(140)).is_empty(), "the probe is filled; what waits still waits on 15");
        ask(&mut w, late + life);
        every_ask(&w);
        assert_eq!((w.drive.holes(MEDIA).len(), w.drive.held(MEDIA)), (0, 0), "the three older holes are given up");
        // The first hole after that is a probe at once.
        let again = late + life + Duration::from_millis(20);
        assert!(fed(&mut w, 24, again).is_empty());
        ask(&mut w, again + REORDER_WINDOW);
        assert!(asked(&w).is_some(), "a probe at once, and not one interval after the last one");
    }

    #[test]
    fn three_holes_with_packets_between_them_all_go_on_however_each_one_ends() {
        // Holes 11, 13 and 15, made 50 ms apart, with 12, 14 and 16 waiting between and behind
        // them, and one tick at the end of the life of each. 11 is filled before the first tick
        // or given up at it; 13 before the first tick, between the first and the second, or
        // given up; 15 before the first tick, between the ticks, after the second, or given up.
        // Each of the twenty-four roads must end with the assembler holding what came, in
        // order, and nothing held.
        let life = REORDER_WINDOW + RETRY_EVERY * u32::from(MAX_ASKS);
        for road in 0..24usize {
            let mut w = watched(false);
            let now = Instant::now();
            // Before which tick each hole is filled, counted from the first: 11 before the first
            // or never (1); 13 before the first or the second, or never (2); 15 before any of
            // the three, or never (3).
            let fill15 = road % 4;
            let fill13 = (road / 4) % 3;
            let fill11 = (road / 12) % 2;
            let tick = [
                now + life,
                now + Duration::from_millis(50) + life,
                now + Duration::from_millis(100) + life,
            ];
            fed(&mut w, 10, now);
            assert!(fed(&mut w, 12, now).is_empty());
            assert!(fed(&mut w, 14, now + Duration::from_millis(50)).is_empty());
            assert!(fed(&mut w, 16, now + Duration::from_millis(100)).is_empty());
            assert_eq!(
                (w.drive.holes(MEDIA), w.drive.held(MEDIA)),
                (vec![11, 13, 15], 3),
                "road {road}"
            );
            let mut expected = vec![10, 12, 14, 16];
            for (stage, at) in tick.into_iter().enumerate() {
                // A hole is filled only while it is open: 11 is given up at the first tick, and
                // 13 at the second.
                if stage == 0 && fill11 == 0 {
                    fed(&mut w, 11, at);
                    expected.push(11);
                }
                if stage < 2 && fill13 == stage {
                    fed(&mut w, 13, at);
                    expected.push(13);
                }
                if fill15 == stage {
                    fed(&mut w, 15, at);
                    expected.push(15);
                }
                ask(&mut w, at);
                every_ask(&w);
            }
            expected.sort_unstable();
            assert_eq!(
                (w.drive.taken(), w.drive.held(MEDIA), w.drive.holes(MEDIA).len()),
                (expected, 0, 0),
                "road {road}: what came reaches the assembler in order, and nothing is held"
            );
        }
    }

    #[test]
    fn a_hole_that_is_filled_after_an_older_one_was_given_up_lets_the_stream_go_on() {
        let mut w = watched(false);
        let now = Instant::now();
        fed(&mut w, 10, now);
        assert!(fed(&mut w, 12, now).is_empty(), "12 waits on 11");
        // A second loss a moment later: 13 is missing, and 14 waits on it.
        let later = now + Duration::from_millis(300);
        assert!(fed(&mut w, 14, later).is_empty());
        // The first hole has outlived its life and is given up; the second is asked for. What
        // waited on the first goes on.
        ask(&mut w, later + Duration::from_millis(60));
        assert_eq!(w.drive.holes(MEDIA), [13], "11 is given up and 13 is open");
        assert_eq!(w.drive.held(MEDIA), 1, "14 waits on 13; 12 went on with the rest of 11");
        // 13 is repaired: it and what waited behind it go on at once.
        assert_eq!(
            fed(&mut w, 13, later + Duration::from_millis(100)),
            [13, 14],
            "the repair releases what waited on it"
        );
        assert_eq!((w.drive.held(MEDIA), w.drive.holes(MEDIA).len()), (0, 0));
        // And the stream is not stuck: the next packet goes straight on.
        assert_eq!(fed(&mut w, 15, later + Duration::from_millis(120)), [15]);
    }
}
