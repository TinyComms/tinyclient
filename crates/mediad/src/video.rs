//! The picture's two threads, so that nothing a picture costs lands on the call's tick. One
//! captures and encodes on a fixed schedule; the other opens, decodes and paints. The tick keeps
//! `Rtc` and only moves bytes: what it hears from str0m goes on [`Video::picture`], what it sends
//! comes off [`Video::next`]. Both threads start the first time a picture is wanted, live until
//! the call ends and carry over a reconnect, so a resume starts nothing new. They run below the
//! tick (`rt::worker_thread`).
//!
//! A compressed frame cannot be skipped the way a sample of the screen can: the next one is
//! built on it. So capture is latest by construction (a late round captures now, not what was
//! missed), and it is the painted picture in, not the frames, that is limited, by the painters.
//! Every received frame is decoded, through a bounded queue; a queue that overflows is thrown out
//! whole and restarts from a keyframe. Likewise an encoded frame that cannot be sealed asks for
//! a keyframe, and a stalled tick holds the encoder back rather than losing a frame.

use crate::picture::{
    self, camera_fps, camera_high_bps, share_quality, Ask, Encoded, Incoming, Outgoing, Painted, Tag, CAMERA_LOW_BPS,
};
use crate::session::{lock, wait as cv_wait, wait_timeout as cv_wait_timeout, Controls};
use crate::{out, rt};
use protocol::{MediaResponse, PictureKind, WatchSize, WatchSource};
use std::collections::{HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, sync_channel, Receiver, RecvTimeoutError, Sender, SyncSender, TryRecvError};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// A camera's frames a second, when encoding keeps up. A share goes at what the sharer chose
/// ([`picture::share_fps`]), and a camera on beside it at no more than this many times two.
const FPS: u32 = 15;
/// Divide the rate by at most this: 15, 7.5, 5, 3.75 for a camera; 60, 30, 20, 15 for a share.
const SLOWEST: u32 = 4;
/// Rounds in a row over their deadline before the rate halves.
const OVERRUN: u32 = 5;
/// Rounds in a row well inside their deadline before it doubles again.
const RELAXED: u32 = 45;
/// Forced keyframes on one layer, at most this often. A keyframe costs ten or more frames' worth
/// of bits, and every watcher's trouble asks for one.
const KEY_EVERY: Duration = Duration::from_secs(1);
/// Encoded frames waiting for the call's loop, which is woken for each.
const ENCODED: usize = 4;
/// Received frames waiting to be decoded: a second and a half at 60. Decoding through a burst this
/// long takes a fraction of it; starting again takes a keyframe.
const RECEIVED: usize = 90;
/// Pictures are painted at least this far apart. Half a frame at 60, since frames sent evenly do
/// not come evenly, and one skipped for coming early is a stutter. When every painter is busy the
/// frame is decoded and not painted.
const PAINT_EVERY: Duration = Duration::from_millis(8);
/// The same while more than `BEHIND` frames wait: after a stall they come all at once, and the
/// newest is the one to paint.
const PAINT_EVERY_BEHIND: Duration = Duration::from_millis(50);
/// Frames sent evenly still come two and three together.
const BEHIND: usize = 5;
/// Small multi-stream tiles paint at up to 30 fps.
const PAINT_EVERY_SMALL: Duration = Duration::from_millis(33);
/// How long the decode thread waits for a frame before it looks whether a painter finished: while
/// one is at work, and otherwise. A picture in flight longer than `PAINT_WITHIN` is not waited for.
const LOOK_EVERY: Duration = Duration::from_millis(2);
const LULL: Duration = Duration::from_millis(16);
const PAINT_WITHIN: Duration = Duration::from_millis(50);
/// How long a hang-up waits for each thread to finish what it is doing. A camera read is the
/// longest of it. The process is exiting anyway: this is so a file is not left behind.
const STOP_WITHIN: Duration = Duration::from_millis(300);

/// Default concurrent decode budget `(max_large, max_small)`: 1 large + 4 small on desktop,
/// 1 large + 2 small on phones.
pub const fn default_budget() -> (usize, usize) {
    #[cfg(any(target_os = "android", target_os = "ios"))]
    {
        (1, 2)
    }
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        (1, 4)
    }
}

/// Applies the hard decode budget `(max_large, max_small)` to a requested watch list.
/// Returns `(accepted, refused)` with duplicates removed and excess sources named in `refused`.
pub fn apply_watch_budget(
    sources: &[WatchSource],
    max_large: usize,
    max_small: usize,
) -> (Vec<WatchSource>, Vec<(String, PictureKind)>) {
    let mut seen = HashSet::new();
    let mut accepted = Vec::new();
    let mut refused = Vec::new();
    let mut large = 0usize;
    let mut small = 0usize;
    for source in sources {
        if source.user_id.is_empty() {
            continue;
        }
        let key = (source.user_id.clone(), source.kind);
        if !seen.insert(key.clone()) {
            continue;
        }
        match source.size {
            WatchSize::Large if large < max_large => {
                large += 1;
                accepted.push(source.clone());
            }
            WatchSize::Small if small < max_small => {
                small += 1;
                accepted.push(source.clone());
            }
            _ => refused.push(key),
        }
    }
    (accepted, refused)
}

/// The three things that can be sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Track {
    Share,
    High,
    Low,
}

/// What each track may spend, in bits a second. 0 stops it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rates {
    pub share: u32,
    pub high: u32,
    pub low: u32,
}

impl Default for Rates {
    fn default() -> Self {
        Rates {
            share: share_quality().bps,
            high: camera_high_bps(),
            low: CAMERA_LOW_BPS,
        }
    }
}

/// Kept for the voice and the packets' headers out of what the estimate says the path can take.
const VOICE_BPS: u64 = 96_000;
/// The share of the estimate that is spent. The estimate lags a path that is getting worse.
const SPEND_PERCENT: u64 = 85;
/// Below these a track says more by stopping: a smear of text or of a face helps nobody.
const SHARE_FLOOR: u64 = 250_000;
const HIGH_FLOOR: u64 = 200_000;
const LOW_FLOOR: u64 = 60_000;
/// What a stopped track needs over its floor to start again, so a path sitting on the line does
/// not switch it on and off.
const RESTART_PERCENT: u64 = 125;
/// A rate moves in steps of this, so a wandering estimate does not reconfigure encoders.
const STEP: u64 = 10_000;

/// What each track may spend on a path good for `estimate` bits a second. The voice comes first
/// and is never asked to give way, then the camera's low layer, which a watcher can always fall
/// back on, then a share, because text matters more than a face, as the server's own plan has
/// it; the high layer gets what is left. So it is the high layer and then the share that stop.
pub fn allocate(estimate: u64, share: bool, camera: bool, was: Rates) -> Rates {
    let mut left = (estimate * SPEND_PERCENT / 100).saturating_sub(VOICE_BPS);
    let mut take = |wanted: bool, most: u32, floor: u64, was: u32| -> u32 {
        let needs = if was > 0 {
            floor
        } else {
            floor * RESTART_PERCENT / 100
        };
        if !wanted || left < needs {
            return 0;
        }
        let got = left.min(u64::from(most)) / STEP * STEP;
        left -= got;
        got as u32
    };
    let low = if camera {
        take(true, CAMERA_LOW_BPS, 0, 1).max(LOW_FLOOR as u32)
    } else {
        0
    };
    let share = take(share, share_quality().bps, SHARE_FLOOR, was.share);
    let high = take(camera, camera_high_bps(), HIGH_FLOOR, was.high);
    Rates { share, high, low }
}

/// How much of the estimate must have gone out for it to say anything about the path.
const BUSY_PERCENT: u64 = 80;
/// The loss that shows a link is full. Less is what a lossy link does at any rate.
const FULL_LOSS: f32 = 0.10;
/// The round trip above its lowest that shows a queue building. Jitter alone stays under it.
const FULL_QUEUE: Duration = Duration::from_millis(200);
/// The least video worth blaming, in bits a second. The voice is never given up, so a voice that
/// fills a lossy link's low estimate says nothing about what stopping video would do.
const VIDEO_LEAST: u64 = 50_000;
/// How long the estimate is obeyed once the link showed it is full, and the most that grows to
/// while each try at more finds it full again.
const OBEY_FIRST: Duration = Duration::from_secs(5);
const OBEY_MOST: Duration = Duration::from_secs(60);

/// What one second of stats said about what we sent.
#[derive(Debug, Clone, Copy, Default)]
pub struct Sent {
    /// Media bytes out so far, not counting padding, and how many of those were video.
    pub media: u64,
    pub video: u64,
    /// The estimate now, in bits a second.
    pub estimate: Option<u64>,
    pub loss: Option<f32>,
    pub rtt: Option<Duration>,
}

/// Whether the estimate is news of the path, or only of how little we sent. It follows what is
/// sent, so a still screen falls from megabits to next to nothing on a perfect link, and a share
/// held to that would stop itself. So video gives way only to a link that is plainly full, as the
/// server's own rule has it (`congested` in its `video.rs`): most of the estimate sent, some of
/// it video, and loss or a queue to show for it, two seconds running. It is then tried again,
/// sooner or later, so what was taken always comes back.
#[derive(Debug, Default)]
pub struct Uplink {
    /// Bytes as of the last second, and when that was.
    last: Option<(u64, u64, Instant)>,
    least_rtt: Option<Duration>,
    /// The last second showed a full link.
    full: bool,
    obey_until: Option<Instant>,
    obey_for: Duration,
}

impl Uplink {
    /// The bits a second that `bytes` of a counter's growth come to.
    fn rate(bytes: u64, over: Duration) -> u64 {
        bytes.saturating_mul(8_000_000) / over.as_micros().max(1) as u64
    }

    /// One second's stats.
    pub fn heard(&mut self, sent: Sent, now: Instant) {
        let was = self.last.replace((sent.media, sent.video, now));
        if let Some(rtt) = sent.rtt {
            self.least_rtt = Some(self.least_rtt.map_or(rtt, |least| least.min(rtt)));
        }
        let Some((media, video, at)) = was else {
            return;
        };
        let over = now.saturating_duration_since(at);
        let media = Uplink::rate(sent.media.saturating_sub(media), over);
        let video = Uplink::rate(sent.video.saturating_sub(video), over);
        let queue = sent.rtt.zip(self.least_rtt).map(|(rtt, least)| rtt.saturating_sub(least));
        let busy = video >= VIDEO_LEAST && sent.estimate.is_some_and(|estimate| media * 100 >= estimate * BUSY_PERCENT);
        let shows = sent.loss.is_some_and(|loss| loss >= FULL_LOSS) || queue.is_some_and(|queue| queue >= FULL_QUEUE);
        tracing::debug!(media, video, estimate = ?sent.estimate, loss = ?sent.loss, ?queue, busy, shows, "uplink");
        let full = busy && shows;
        let twice = full && self.full;
        self.full = full;
        if twice && !self.obeying(now) {
            // Full again soon after the last try: this link needs longer.
            let again = self.obey_until.is_some_and(|until| now.saturating_duration_since(until) < self.obey_for * 2);
            self.obey_for = if again { (self.obey_for * 2).min(OBEY_MOST) } else { OBEY_FIRST };
            self.obey_until = Some(now + self.obey_for);
        }
    }

    fn obeying(&self, now: Instant) -> bool {
        self.obey_until.is_some_and(|until| now < until)
    }

    /// The estimate to spend by, for tracks that would spend `desired`.
    pub fn usable(&self, estimate: u64, desired: u64, now: Instant) -> u64 {
        if self.obeying(now) {
            estimate
        } else {
            estimate.max(desired)
        }
    }
}

/// What to have the estimator look for: what these tracks would spend, with the voice.
pub fn desired(share: bool, camera: bool) -> u64 {
    let share = if share { u64::from(share_quality().bps) } else { 0 };
    let camera = if camera {
        u64::from(camera_high_bps() + CAMERA_LOW_BPS)
    } else {
        0
    };
    let video = share + camera;
    if video == 0 {
        return 0;
    }
    ((video + VOICE_BPS) * 100).div_ceil(SPEND_PERCENT)
}

/// What the tick wants sent.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Wants {
    pub share: bool,
    pub camera: bool,
    /// Capture the camera for local `SelfView` preview only, sending no encoded frames.
    pub preview_camera: bool,
    /// The camera stays open: it is only waiting for a renegotiation. Off, it is closed.
    pub keep_camera: bool,
    pub rates: Rates,
    /// Bumped whenever the share source, resolution, FPS, quality, or cursor changes mid-share.
    pub share_version: u64,
}

impl Wants {
    fn any(&self) -> bool {
        self.share || self.camera || self.preview_camera
    }
}

/// What the capture thread hands the tick.
#[derive(Debug, PartialEq)]
pub enum Word {
    /// One frame, sealed for the room. `h` and `l` of one capture have the same `rtp` and `at`.
    Frame {
        track: Track,
        payload: Vec<u8>,
        rtp: u64,
        at: Instant,
    },
    /// The share or the camera cannot go on, in words.
    Failed { share: bool, words: String },
    /// My own camera, or with `share` my own share, painted for my tile; `None` when it went off.
    SelfView { share: bool, painted: Option<Painted> },
}

/// The RTP time at 90 kHz of a capture `since` the first one.
fn rtp_time(since: Duration) -> u64 {
    (since.as_micros() * 9 / 100) as u64
}

/// When the next capture is due. A fixed deadline: the period does not stretch by what the work
/// cost. Work that takes a quarter longer than its round slows the rate a step (the full rate over
/// two, then three, then four), and gets it back a step at a time once it plainly could.
struct Schedule {
    next: Instant,
    /// Frames a second when encoding keeps up: what is wanted now runs at.
    full: u32,
    /// What the full rate is divided by now.
    slower: u32,
    over: u32,
    easy: u32,
}

impl Schedule {
    fn new(now: Instant) -> Schedule {
        Schedule {
            next: now,
            full: FPS,
            slower: 1,
            over: 0,
            easy: 0,
        }
    }

    /// The rate for what `wants` now: the share's own, a camera's, or for both the share's
    /// held to twice a camera's, which is as fast as a webcam gives frames.
    fn rate(&mut self, wants: &Wants) {
        let cam = camera_fps();
        let full = match (wants.share, wants.camera) {
            (true, false) => picture::share_fps(),
            (true, true) => picture::share_fps().min((cam * 2).min(picture::SHARE_FPS_MOST)),
            (false, true) => cam,
            (false, false) => if wants.preview_camera { cam } else { FPS },
        };
        if full != self.full {
            self.full = full;
            self.slower = 1;
            self.over = 0;
            self.easy = 0;
        }
    }

    fn period(&self) -> Duration {
        Duration::from_secs(1) * self.slower / self.full.max(1)
    }

    fn fps(&self) -> f32 {
        self.full as f32 / self.slower as f32
    }

    /// Starts again from now, after nothing was wanted for a while.
    fn restart(&mut self, now: Instant) {
        self.next = now;
        self.over = 0;
        self.easy = 0;
    }

    /// A round that began at `began` ended at `ended`.
    #[cfg(test)]
    fn done(&mut self, began: Instant, ended: Instant) {
        self.done_with_wait(began, ended, Duration::ZERO);
    }

    /// A round that began at `began` ended at `ended`, with `waited` spent blocked on the camera
    /// hardware's own frame cadence rather than CPU/encoder work.
    fn done_with_wait(&mut self, began: Instant, ended: Instant, waited: Duration) {
        let work = ended.saturating_duration_since(began).saturating_sub(waited);
        let period = self.period();
        // A quarter over still gives more frames, back to back, than a step down would.
        self.over = if work * 4 > period * 5 { self.over + 1 } else { 0 };
        // The work fits the next rate up, with a fifth of that round to spare.
        let faster = Duration::from_secs(1) * (self.slower - 1).max(1) / self.full.max(1);
        self.easy = if work * 5 < faster * 4 { self.easy + 1 } else { 0 };
        if self.over >= OVERRUN && self.slower < SLOWEST {
            self.slower += 1;
            self.over = 0;
            self.easy = 0;
        } else if self.easy >= RELAXED && self.slower > 1 {
            self.slower -= 1;
            self.easy = 0;
        }
        self.next += self.period();
        // Missed rounds are gone. The next one goes now, and from now on the clock again.
        if self.next < ended {
            self.next = ended;
        }
    }
}

/// When a track may next be made to send a keyframe. A request is never forgotten, only held
/// until the track may: whoever asked still gets its picture within [`KEY_EVERY`].
#[derive(Default)]
struct KeyGate {
    asked: bool,
    last: Option<Instant>,
}

impl KeyGate {
    fn ask(&mut self) {
        self.asked = true;
    }

    /// The track starts, or the keyframe it was told to make did not come: no waiting.
    fn force(&mut self) {
        self.asked = true;
        self.last = None;
    }

    fn take(&mut self, now: Instant) -> bool {
        let due = self.asked
            && self
                .last
                .is_none_or(|last| now.saturating_duration_since(last) >= KEY_EVERY);
        if due {
            self.asked = false;
            self.last = Some(now);
        }
        due
    }
}

/// The most a share may run over its rate before frames wait.
const DEBT_MOST_MS: u64 = 250;

/// What the share has sent over its rate. A keyframe costs many frames' worth, and a picture the
/// encoder may blur no further costs what it costs: frames sent on top would only queue in the
/// network, so they wait, and the share loses frames rather than falling behind.
#[derive(Default)]
struct Debt {
    bits: u64,
    at: Option<Instant>,
}

impl Debt {
    fn room(&mut self, bps: u32, now: Instant) -> bool {
        let bps = u64::from(bps);
        let passed = self.at.replace(now).map_or(Duration::ZERO, |at| now.saturating_duration_since(at));
        // A fifth over the rate, which is itself short of the estimate (`SPEND_PERCENT`): an
        // encoder holding its rate exactly still pays a keyframe off.
        self.bits = self.bits.saturating_sub((passed.as_secs_f64() * bps as f64 * 1.2) as u64);
        self.bits <= bps * DEBT_MOST_MS / 1000
    }
}

/// Encoders and their capture. `Outgoing`, or a stand-in for a test.
pub trait Source {
    fn encoder_backend(&self, _track: Track) -> Option<&'static str> { None }
    /// Whether an encoder works beside this thread, and hands its frames over in its own time.
    fn owes(&self) -> bool { false }
    /// The next frame such an encoder has out, for this track.
    fn next_out(&mut self, _track: Track) -> Option<Encoded> { None }
    fn share(&mut self, ask: Ask) -> Result<Encoded, String>;
    /// High then low. A layer with no `Ask` is stopped, and comes back empty.
    fn camera(&mut self, high: Option<Ask>, low: Option<Ask>)
        -> Result<(Encoded, Encoded), String>;
    fn close_camera(&mut self);
    /// The share went off. A desktop closes its portal session here; a phone stops its capture.
    fn close_share(&mut self) {}
    /// My own camera painted for me since last asked, where the source does that.
    fn self_view(&mut self) -> Option<Painted> {
        None
    }
    /// My own share painted for me since last asked, on the same terms.
    fn share_view(&mut self) -> Option<Painted> {
        None
    }
    /// Time spent blocked waiting on camera hardware during the last round.
    fn camera_wait(&mut self) -> Duration {
        Duration::ZERO
    }
}

impl Source for Outgoing {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    fn encoder_backend(&self, track: Track) -> Option<&'static str> {
        self.backend_name(track)
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    fn owes(&self) -> bool {
        Outgoing::owes(self)
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    fn next_out(&mut self, track: Track) -> Option<Encoded> {
        Outgoing::next_out(self, track)
    }

    fn self_view(&mut self) -> Option<Painted> {
        Outgoing::self_view(self)
    }

    fn share_view(&mut self) -> Option<Painted> {
        Outgoing::share_view(self)
    }

    fn camera_wait(&mut self) -> Duration {
        Outgoing::take_camera_wait(self)
    }

    fn share(&mut self, ask: Ask) -> Result<Encoded, String> {
        Outgoing::share(self, ask)
    }

    fn camera(
        &mut self,
        high: Option<Ask>,
        low: Option<Ask>,
    ) -> Result<(Encoded, Encoded), String> {
        Outgoing::camera(self, high, low)
    }

    fn close_camera(&mut self) {
        Outgoing::close_camera(self);
    }

    fn close_share(&mut self) {
        Outgoing::close_share(self);
    }
}

#[derive(Default)]
struct Order {
    wants: Wants,
    keys: [bool; 3],
    stop: bool,
}

#[derive(Default)]
struct Orders {
    order: Mutex<Order>,
    changed: Condvar,
}

/// What one track's encoder made of a second.
#[derive(Default)]
struct Tally {
    since: Option<Instant>,
    asked: u32,
    frames: u32,
    bytes: u64,
}

impl Tally {
    fn note(&mut self, track: Track, asked: Option<Ask>, bytes: usize, at: Instant) {
        let since = *self.since.get_or_insert(at);
        self.asked += u32::from(asked.is_some());
        self.frames += u32::from(bytes > 0);
        self.bytes += bytes as u64;
        if let Some(ask) = asked.filter(|_| at.saturating_duration_since(since) >= Duration::from_secs(1)) {
            tracing::debug!(?track, bps = ask.bps, asked = self.asked, frames = self.frames, kbps = self.bytes * 8 / 1000, "encoded");
            *self = Tally::default();
        }
    }
}

/// The capture thread's own state.
struct Capture<S> {
    source: S,
    controls: Arc<Controls>,
    tell: SyncSender<Word>,
    /// Share, high, low.
    gates: [KeyGate; 3],
    tallies: [Tally; 3],
    debt: Debt,
    epoch: Option<Instant>,
}

impl<S: Source> Capture<S> {
    fn gate(&mut self, track: Track) -> &mut KeyGate {
        &mut self.gates[track as usize]
    }

    /// `Ask` for a track at `bps`, if it runs.
    fn ask(&mut self, track: Track, bps: u32, at: Duration, now: Instant, fps: f32) -> Option<Ask> {
        (bps > 0).then(|| Ask {
            key: self.gate(track).take(now),
            bps,
            at,
            fps,
        })
    }

    /// Hands the tick one layer, and whatever its encoder has out behind it. False once the tick
    /// is gone.
    fn hand(&mut self, track: Track, asked: Option<Ask>, coded: Encoded, rtp: u64, at: Instant) -> bool {
        let mut alive = self.hand_one(track, asked, coded, rtp, at);
        while alive {
            let Some(behind) = self.source.next_out(track) else { break };
            alive = self.hand_one(track, None, behind, rtp, at);
        }
        alive
    }

    /// Seals one frame and hands it to the tick. False once the tick is gone.
    fn hand_one(&mut self, track: Track, asked: Option<Ask>, coded: Encoded, rtp: u64, at: Instant) -> bool {
        let rtp = coded.at.map_or(rtp, rtp_time);
        let wanted_key = asked.is_some_and(|ask| ask.key);
        self.tallies[track as usize].note(track, asked, coded.bytes.len(), at);
        if coded.bytes.is_empty() {
            // The encoder skipped the frame, to keep to its rate. A skipped keyframe is still owed.
            if wanted_key && !coded.key {
                self.gate(track).force();
            }
            return true;
        }
        if track == Track::Share {
            self.debt.bits += coded.bytes.len() as u64 * 8;
        }
        let Some(payload) = self.controls.e2ee(|e2ee| e2ee.seal_video(&coded.bytes)) else {
            // Held back: nobody will have this frame, so whoever is watching needs a fresh start.
            tracing::debug!(?track, key = coded.key, bytes = coded.bytes.len(), "a frame was held back unsealed");
            self.gate(track).ask();
            return true;
        };
        if let Some(name) = self.source.encoder_backend(track) {
            lock(&self.controls.video_stats).encoded_with(name);
        }
        if coded.key {
            tracing::debug!(?track, wanted_key, bytes = coded.bytes.len(), "keyframe handed to the tick");
        }
        let told = self
            .tell
            .send(Word::Frame {
                track,
                payload,
                rtp,
                at,
            })
            .is_ok();
        if let Some(waker) = self.controls.frame_ready.get() {
            let _ = waker.wake();
        }
        told
    }

    /// Sends the frames still in an encoder as they come out, until the next round is due. The
    /// capture does not wait for them, so encoding beside it costs the rate nothing. False once
    /// the tick is gone.
    fn collect(&mut self, at: Instant, until: Instant) -> bool {
        let rtp = self.epoch.map_or(0, |epoch| rtp_time(at.saturating_duration_since(epoch)));
        while self.source.owes() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(1));
            for track in [Track::Share, Track::High, Track::Low] {
                while let Some(coded) = self.source.next_out(track) {
                    if !self.hand_one(track, None, coded, rtp, at) {
                        return false;
                    }
                }
            }
        }
        true
    }

    /// One round: a capture for each thing wanted, with one clock. False once the tick is gone.
    fn round(&mut self, wants: &Wants, at: Instant, fps: f32) -> bool {
        let epoch = *self.epoch.get_or_insert(at);
        let since = at.saturating_duration_since(epoch);
        let rtp = rtp_time(since);
        if wants.share {
            let room = self.debt.room(wants.rates.share, at);
            if let Some(ask) = room.then(|| self.ask(Track::Share, wants.rates.share, since, at, fps)).flatten() {
                let shared = self.source.share(ask);
                let alive = match shared {
                    Ok(coded) => self.hand(Track::Share, Some(ask), coded, rtp, at),
                    Err(words) => self.refused(Track::Share, ask, words, true),
                };
                if !alive {
                    return false;
                }
            }
            if let Some(painted) = self.source.share_view() {
                if self.tell.send(Word::SelfView { share: true, painted: Some(painted) }).is_err() {
                    return false;
                }
            }
        }
        if wants.camera {
            let high = self.ask(Track::High, wants.rates.high, since, at, fps);
            let low = self.ask(Track::Low, wants.rates.low, since, at, fps);
            match self.source.camera(high, low) {
                Ok((high_coded, low_coded)) => {
                    if !self.hand(Track::High, high, high_coded, rtp, at)
                        || !self.hand(Track::Low, low, low_coded, rtp, at)
                    {
                        return false;
                    }
                    if let Some(painted) = self.source.self_view() {
                        if self.tell.send(Word::SelfView { share: false, painted: Some(painted) }).is_err() {
                            return false;
                        }
                    }
                }
                Err(words) => {
                    if let Some(ask) = high {
                        self.refused(Track::High, ask, String::new(), false);
                    }
                    if !self.refused(Track::Low, low.unwrap_or_default(), words, false) {
                        return false;
                    }
                }
            }
        } else if wants.preview_camera {
            match self.source.camera(None, None) {
                Ok(_) => {
                    if let Some(painted) = self.source.self_view() {
                        if self.tell.send(Word::SelfView { share: false, painted: Some(painted) }).is_err() {
                            return false;
                        }
                    }
                }
                Err(words) => {
                    if !self.refused(Track::Low, Ask::default(), words, false) {
                        return false;
                    }
                }
            }
        }
        true
    }

    /// A capture that failed. The codec on its way is not a failure, and is not told.
    fn refused(&mut self, track: Track, ask: Ask, words: String, share: bool) -> bool {
        if ask.key {
            self.gate(track).force();
        }
        if words.is_empty() || words == picture::CODEC_LATER {
            return true;
        }
        self.tell.send(Word::Failed { share, words }).is_ok()
    }
}

/// Waits until the next round is due, or what is wanted changes. `None` to stop.
fn wait(
    orders: &Orders,
    seen: &Wants,
    schedule: &mut Schedule,
    gates: &mut [KeyGate; 3],
) -> Option<(Wants, bool)> {
    let mut order = lock(&orders.order);
    loop {
        if order.stop {
            return None;
        }
        for (asked, gate) in order.keys.iter_mut().zip(gates.iter_mut()) {
            if std::mem::take(asked) {
                gate.ask();
            }
        }
        if order.wants != *seen {
            return Some((order.wants, false));
        }
        if !order.wants.any() {
            order = cv_wait(&orders.changed, order);
            continue;
        }
        let now = Instant::now();
        if now >= schedule.next {
            return Some((order.wants, true));
        }
        order = cv_wait_timeout(&orders.changed, order, schedule.next - now).0;
    }
}

fn capture<S: Source>(mut work: Capture<S>, orders: &Orders) {
    rt::frame_thread();
    picture::warm();
    let mut seen = Wants::default();
    let mut schedule = Schedule::new(Instant::now());
    while let Some((wants, due)) = wait(orders, &seen, &mut schedule, &mut work.gates) {
        if !due {
            let now = Instant::now();
            if !seen.any() {
                schedule.restart(now);
            }
            let starts = |was: bool, rate_was: u32, is: bool, rate: u32| {
                is && rate > 0 && !(was && rate_was > 0)
            };
            if starts(seen.share, seen.rates.share, wants.share, wants.rates.share)
                || (wants.share && wants.rates.share > 0 && wants.share_version != seen.share_version)
            {
                work.gate(Track::Share).force();
            }
            if starts(seen.camera, seen.rates.high, wants.camera, wants.rates.high) {
                work.gate(Track::High).force();
            }
            if starts(seen.camera, seen.rates.low, wants.camera, wants.rates.low) {
                work.gate(Track::Low).force();
            }
            if seen.keep_camera && !wants.keep_camera {
                work.source.close_camera();
            }
            if (seen.camera || seen.preview_camera) && !wants.camera && !wants.preview_camera {
                let _ = work.tell.send(Word::SelfView { share: false, painted: None });
            }
            if seen.share && !wants.share {
                work.source.close_share();
                let _ = work.tell.send(Word::SelfView { share: true, painted: None });
            }
            schedule.rate(&wants);
            seen = wants;
            continue;
        }
        schedule.rate(&wants);
        let began = Instant::now();
        if !work.round(&wants, began, schedule.fps()) {
            return;
        }
        let waited = work.source.camera_wait();
        schedule.done_with_wait(began, Instant::now(), waited);
        if !work.collect(began, schedule.next) {
            return;
        }
    }
}

/// Video bitstream codec carried in a received frame.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum VideoCodec {
    #[default]
    H264,
    Vp8,
    Av1,
}

/// One received frame, not yet opened.
#[derive(Debug, Clone, PartialEq)]
pub struct Received {
    pub codec: VideoCodec,
    pub data: Arc<[u8]>,
    pub key: bool,
    pub contiguous: bool,
    pub user: String,
    pub kind: PictureKind,
}

/// What the tick hands the decode thread, in order.
#[derive(Debug, PartialEq)]
enum In {
    Frame(Received),
    /// Someone else's picture from here on, or a new connection.
    Reset,
    /// Nobody is watching: the picture comes off the screen.
    Clear,
    /// One specific source stopped on this slot: clear only that source from the GUI.
    ClearSource { user_id: String, kind: PictureKind },
}

#[derive(Default)]
struct Queue {
    frames: VecDeque<In>,
    stop: bool,
}

impl Queue {
    /// `word` in place of everything queued, but for a clear not yet done: the picture on the
    /// screen would stay there. A clear is a reset as well, except that it asks for no keyframe.
    fn replace(&mut self, word: In) {
        let clearing = self
            .frames
            .iter()
            .find(|next| matches!(next, In::Clear | In::ClearSource { .. }))
            .map(|c| match c {
                In::Clear => In::Clear,
                In::ClearSource { user_id, kind } => In::ClearSource { user_id: user_id.clone(), kind: *kind },
                _ => unreachable!(),
            });
        self.frames.clear();
        if let Some(clear) = clearing {
            if !matches!(word, In::Clear | In::ClearSource { .. }) {
                self.frames.push_back(clear);
            }
        }
        self.frames.push_back(word);
    }
}

#[derive(Default)]
struct Inbox {
    queue: Mutex<Queue>,
    arrived: Condvar,
    /// The decoder needs a keyframe. The tick owns the wire, so it asks.
    want_key: AtomicBool,
}

impl Inbox {
    /// False when the queue overflowed. It starts again from a keyframe.
    fn put(&self, frame: Received) -> bool {
        let mut queue = lock(&self.queue);
        let fits = queue.frames.len() < RECEIVED;
        if fits {
            queue.frames.push_back(In::Frame(frame));
        } else {
            tracing::debug!(waiting = queue.frames.len(), "received frames overflowed: the decoder is behind, and starts again from a keyframe");
            queue.replace(In::Reset);
        }
        self.arrived.notify_one();
        fits
    }

    /// Goes ahead of every frame: those belong to what this replaces.
    fn replace(&self, word: In) {
        lock(&self.queue).replace(word);
        self.arrived.notify_one();
    }

    /// More waits than frames that merely came together: the decoder is catching up.
    fn is_behind(&self) -> bool {
        lock(&self.queue).frames.len() > BEHIND
    }

    /// The next thing in, waiting up to `wait` for one.
    fn take(&self, wait: Duration) -> Take {
        let mut queue = lock(&self.queue);
        let deadline = Instant::now() + wait;
        loop {
            if queue.stop {
                return Take::Stop;
            }
            if let Some(next) = queue.frames.pop_front() {
                return Take::Next(next);
            }
            let now = Instant::now();
            if now >= deadline {
                return Take::Nothing;
            }
            queue = cv_wait_timeout(&self.arrived, queue, deadline - now).0;
        }
    }
}

#[derive(Debug, PartialEq)]
enum Take {
    Stop,
    Next(In),
    /// Nothing came in the time given.
    Nothing,
}

/// The decoder and what it paints. `Incoming`, or a stand-in for a test.
pub trait Screen {
    fn decoder_backend(&self) -> Option<&'static str> { None }
    /// Decodes one frame, always, and has it painted for `paint` if given. `Err` when it did
    /// not decode. What was painted comes back from [`Screen::painted`], later.
    #[allow(clippy::result_unit_err)]
    fn decode(&mut self, codec: VideoCodec, data: &[u8], paint: Option<Tag>) -> Result<(), ()>;
    /// The pictures painted since this was last asked.
    fn painted(&mut self) -> Vec<(Tag, Painted)>;
    fn reset(&mut self);
    /// The painted files go, and so does anything still being painted.
    fn forget(&mut self);
}

impl Screen for Incoming {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    fn decoder_backend(&self) -> Option<&'static str> {
        self.backend_name()
    }

    fn decode(&mut self, codec: VideoCodec, data: &[u8], paint: Option<Tag>) -> Result<(), ()> {
        Incoming::decode(self, codec, data, paint)
    }

    fn painted(&mut self) -> Vec<(Tag, Painted)> {
        Incoming::painted(self)
    }

    fn reset(&mut self) {
        Incoming::reset(self);
    }

    fn forget(&mut self) {
        Incoming::forget(self);
    }
}

/// The decode thread's own state.
struct Decode<P, F> {
    screen: P,
    controls: Arc<Controls>,
    inbox: Arc<Inbox>,
    show: F,
    /// Small multi-stream tile: capped at 320×180 and painted at most 10 fps.
    small: bool,
    wait_key: bool,
    painted: Option<Instant>,
    /// A painter was given a picture that has not come back.
    in_flight: bool,
    cost: DecodeCost,
}

/// What received frames cost to decode and hand to a painter, in the log once a second or so.
#[derive(Default)]
struct DecodeCost {
    frames: u32,
    painted: u32,
    /// Decoding alone, over the frames that were not painted.
    decode: Duration,
    /// Decoding and the hand-over to a painter, over the frames that were. The painting
    /// itself is on the painter's thread.
    paint: Duration,
    since: Option<Instant>,
}

impl DecodeCost {
    fn note(&mut self, began: Instant, ended: Instant, painted: bool) {
        self.frames += 1;
        if painted {
            self.painted += 1;
            self.paint += ended - began;
        } else {
            self.decode += ended - began;
        }
        let since = *self.since.get_or_insert(began);
        if ended - since >= Duration::from_secs(1) {
            let each = |total: Duration, n: u32| total.as_secs_f32() * 1000. / n.max(1) as f32;
            tracing::debug!(
                frames = self.frames,
                painted = self.painted,
                decode_ms = each(self.decode, self.frames - self.painted),
                paint_ms = each(self.paint, self.painted),
                "received frame cost"
            );
            *self = DecodeCost { since: Some(ended), ..DecodeCost::default() };
        }
    }
}

impl<P: Screen, F: FnMut(MediaResponse)> Decode<P, F> {
    fn lost(&mut self, reason: &'static str, frame: &Received) {
        tracing::debug!(reason, key = frame.key, contiguous = frame.contiguous, bytes = frame.data.len(), "a received frame was not painted");
        static NOT_PAINTED: std::sync::Mutex<Option<(Instant, u64)>> = std::sync::Mutex::new(None);
        {
            let mut guard = lock(&NOT_PAINTED);
            let now = Instant::now();
            let entry = guard.get_or_insert((now, 0));
            entry.1 += 1;
            if now.saturating_duration_since(entry.0) >= Duration::from_secs(10) {
                tracing::info!(reason, count = entry.1, "frames not painted");
                *entry = (now, 0);
            }
        }
        self.wait_key = true;
        self.inbox.want_key.store(true, Ordering::Relaxed);
    }

    fn frame(&mut self, frame: Received) {
        // `contiguous` describes the gap BEFORE this access unit. An IDR is independent
        // of those missing frames and is how a late watcher or a lossy stream recovers.
        if !frame.contiguous && !frame.key {
            self.lost("gap", &frame);
            return;
        }
        if self.wait_key && !frame.key {
            self.lost("waiting for a keyframe", &frame);
            return;
        }
        let Some(opened) = self
            .controls
            .e2ee(|e2ee| e2ee.open_video(&frame.user, &frame.data))
        else {
            self.lost("not opened", &frame);
            return;
        };
        if frame.key {
            self.wait_key = false;
        }
        let interval = if self.inbox.is_behind() {
            PAINT_EVERY_BEHIND
        } else if self.small {
            PAINT_EVERY_SMALL
        } else {
            PAINT_EVERY
        };
        let paint = self
            .painted
            .is_none_or(|at| at.elapsed() >= interval)
            .then(|| Tag { user: frame.user.clone(), kind: frame.kind, small: self.small });
        let painting = paint.is_some();
        let began = Instant::now();
        let decoded = self.screen.decode(frame.codec, &opened, paint);
        if let Some(name) = self.screen.decoder_backend() {
            lock(&self.controls.video_stats).decoded_with(name);
        }
        self.cost.note(began, Instant::now(), painting && decoded.is_ok());
        match decoded {
            Ok(()) => {
                if painting {
                    self.painted = Some(began);
                    self.in_flight = true;
                }
            }
            Err(()) => self.lost("did not decode", &frame),
        }
        self.flush();
    }

    /// Every picture painted since last asked goes to the window.
    fn flush(&mut self) {
        for (tag, painted) in self.screen.painted() {
            self.in_flight = false;
            lock(&self.controls.video_stats)
                .rendered_slot(painted.width, painted.height, !self.small, Instant::now());
            (self.show)(MediaResponse::Picture {
                path: painted.path.display().to_string(),
                width: painted.width,
                height: painted.height,
                generation: painted.generation,
                user_id: tag.user,
                kind: tag.kind,
            });
        }
    }

    fn run(&mut self) {
        let mut last_frame = Instant::now();
        let mut retry = Instant::now();
        loop {
            // The first PLI can precede the SFU's receive stream, or get lost. Waiting for
            // another frame to ask again leaves a late watcher stuck forever on setup.
            if self.controls.watch() && retry.elapsed() >= KEY_EVERY && (self.wait_key || last_frame.elapsed() >= KEY_EVERY) {
                self.inbox.want_key.store(true, Ordering::Relaxed);
                retry = Instant::now();
            }
            let painting = self.in_flight && self.painted.is_some_and(|at| at.elapsed() < PAINT_WITHIN);
            match self.inbox.take(if painting { LOOK_EVERY } else { LULL }) {
                Take::Stop => break,
                // The painters finish after the frame that fed them: what they finished is
                // shown as soon as there is a lull.
                Take::Nothing => self.flush(),
                Take::Next(In::Frame(frame)) => {
                    last_frame = Instant::now();
                    self.frame(frame);
                }
                Take::Next(In::Reset) => {
                    self.screen.reset();
                    self.wait_key = true;
                    self.inbox.want_key.store(true, Ordering::Relaxed);
                }
                Take::Next(In::Clear) => {
                    if !self.small {
                        lock(&self.controls.video_stats).clear();
                    }
                    self.screen.reset();
                    self.screen.forget();
                    self.wait_key = true;
                    self.painted = None;
                    (self.show)(MediaResponse::Picture {
                        path: String::new(),
                        width: 0,
                        height: 0,
                        generation: 0,
                        user_id: String::new(),
                        kind: PictureKind::Camera,
                    });
                }
                Take::Next(In::ClearSource { user_id, kind }) => {
                    if !self.small {
                        lock(&self.controls.video_stats).clear();
                    }
                    self.screen.reset();
                    self.screen.forget();
                    self.wait_key = true;
                    self.painted = None;
                    (self.show)(MediaResponse::Picture {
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
        self.screen.forget();
    }
}

/// The capture thread, seen from the tick.
struct Capturing {
    orders: Arc<Orders>,
    words: Receiver<Word>,
    /// Closes when the thread ends.
    done: Receiver<()>,
}

/// The decode thread, seen from the tick.
struct Watcher {
    inbox: Arc<Inbox>,
    done: Receiver<()>,
}

fn start_capture<S: Source>(
    make: impl FnOnce() -> S + std::marker::Send + 'static,
    controls: Arc<Controls>,
) -> std::io::Result<Capturing> {
    let orders = Arc::new(Orders::default());
    let (tell, words) = sync_channel(ENCODED);
    let (ended, done) = channel::<()>();
    let theirs = orders.clone();
    out::spawn(std::thread::Builder::new().name("video-out".to_owned()), move || {
            let _ended: Sender<()> = ended;
            let work = Capture {
                source: make(),
                controls,
                tell,
                gates: Default::default(),
                tallies: Default::default(),
                debt: Default::default(),
                epoch: None,
            };
            capture(work, &theirs);
    })?;
    Ok(Capturing {
        orders,
        words,
        done,
    })
}

fn start_decode<P: Screen>(
    make: impl FnOnce() -> P + std::marker::Send + 'static,
    controls: Arc<Controls>,
    show: impl FnMut(MediaResponse) + std::marker::Send + 'static,
) -> std::io::Result<Watcher> {
    start_decode_slot(make, controls, false, show)
}

fn start_decode_slot<P: Screen>(
    make: impl FnOnce() -> P + std::marker::Send + 'static,
    controls: Arc<Controls>,
    small: bool,
    show: impl FnMut(MediaResponse) + std::marker::Send + 'static,
) -> std::io::Result<Watcher> {
    let inbox = Arc::new(Inbox::default());
    inbox.want_key.store(true, Ordering::Relaxed);
    let (ended, done) = channel::<()>();
    let theirs = inbox.clone();
    out::spawn(std::thread::Builder::new().name("video-in".to_owned()), move || {
            let _ended: Sender<()> = ended;
            rt::frame_thread();
            picture::warm();
            Decode {
                screen: make(),
                controls,
                inbox: theirs,
                show,
                small,
                wait_key: true,
                painted: None,
                in_flight: false,
                cost: DecodeCost::default(),
            }
            .run();
    })?;
    Ok(Watcher { inbox, done })
}

/// Waits for a thread to end, up to [`STOP_WITHIN`].
fn ended(done: &Receiver<()>) {
    match done.recv_timeout(STOP_WITHIN) {
        Err(RecvTimeoutError::Timeout) => {
            tracing::warn!("mediad: a video thread was still busy when the call ended")
        }
        Ok(()) | Err(RecvTimeoutError::Disconnected) => {}
    }
}

/// The call's picture threads, as the tick drives them: one capture thread and up to N decode
/// threads (one per active receive video slot).
pub struct Video {
    controls: Arc<Controls>,
    sender: Option<Capturing>,
    watchers: Vec<Option<Watcher>>,
    wants: Wants,
    /// A thread that could not start is not tried again on every turn of the loop.
    refused: bool,
    /// What a capture thread that died still has to say.
    owed: Vec<Word>,
}

impl Video {
    pub fn new(controls: Arc<Controls>) -> Video {
        Video {
            controls,
            sender: None,
            watchers: Vec::new(),
            wants: Wants::default(),
            refused: false,
            owed: Vec::new(),
        }
    }

    fn start(&mut self, started: std::io::Result<()>) {
        if let Err(err) = started {
            self.refused = true;
            tracing::warn!("mediad: a video thread did not start: {err}");
            out::send(&MediaResponse::Notice {
                detail: "Video couldn't start on this computer.".to_owned(),
            });
        }
    }

    /// What should be sent now. Costs a lock only when it changes.
    pub fn want(&mut self, wants: Wants) {
        if wants == self.wants {
            return;
        }
        self.wants = wants;
        if self.sender.is_none() && wants.any() && !self.refused {
            let started = start_capture(Outgoing::default, self.controls.clone());
            let started = started.map(|sender| self.sender = Some(sender));
            self.start(started);
        }
        if let Some(sender) = &self.sender {
            lock(&sender.orders.order).wants = wants;
            sender.orders.changed.notify_all();
        }
    }

    /// The server asked this track for a keyframe.
    pub fn ask_key(&self, track: Track) {
        if let Some(sender) = &self.sender {
            lock(&sender.orders.order).keys[track as usize] = true;
            sender.orders.changed.notify_all();
        }
    }

    /// The next thing the capture thread has for the tick. Never waits. That thread ends before
    /// this is dropped only by panicking, and what it was sending then fails as any capture does,
    /// so nothing stays on with a frozen picture. Asking for a picture again starts a new one.
    pub fn next(&mut self) -> Option<Word> {
        if let Some(word) = self.owed.pop() {
            return Some(word);
        }
        match self.sender.as_ref()?.words.try_recv() {
            Ok(word) => Some(word),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => {
                tracing::warn!("mediad: the capture thread died");
                self.sender = None;
                let failed = |share, words: &str| Word::Failed { share, words: words.to_owned() };
                if self.wants.share {
                    self.owed.push(failed(true, "Screen sharing stopped working."));
                }
                if self.wants.camera {
                    self.owed.push(failed(false, "The camera stopped working."));
                }
                self.owed.pop()
            }
        }
    }

    /// Someone may be about to show a picture on the primary slot: the decode thread starts.
    pub fn watch(&mut self) {
        self.watch_slot(0, false);
    }

    /// Starts the decode thread for receive video `slot` if not yet running.
    pub fn watch_slot(&mut self, slot: usize, small: bool) {
        if self.refused {
            return;
        }
        if self.watchers.len() <= slot {
            self.watchers.resize_with(slot + 1, || None);
        }
        if self.watchers[slot].is_none() {
            let started = start_decode_slot(Incoming::default, self.controls.clone(), small, |frame| {
                out::send(&frame)
            });
            let started = started.map(|watcher| self.watchers[slot] = Some(watcher));
            self.start(started);
        }
    }

    /// One received frame for the primary decoder. False when the queue overflowed.
    pub fn picture(&self, frame: Received) -> bool {
        self.picture_slot(0, frame)
    }

    /// One received frame for receive video `slot`. False when that slot's queue overflowed.
    pub fn picture_slot(&self, slot: usize, frame: Received) -> bool {
        self.watchers
            .get(slot)
            .and_then(Option::as_ref)
            .is_none_or(|watcher| watcher.inbox.put(frame))
    }

    /// The primary picture changed hands, or the connection did.
    pub fn reset(&self) {
        self.reset_slot(0);
    }

    /// Receive video `slot` changed hands: reset only that decoder.
    pub fn reset_slot(&self, slot: usize) {
        if let Some(Some(watcher)) = self.watchers.get(slot) {
            watcher.inbox.replace(In::Reset);
        }
    }

    /// Reset every active decoder (e.g. after reconnect).
    pub fn reset_all(&self) {
        for watcher in self.watchers.iter().flatten() {
            watcher.inbox.replace(In::Reset);
        }
    }

    /// Nobody is watching any more.
    pub fn clear(&self) {
        for watcher in self.watchers.iter().flatten() {
            watcher.inbox.replace(In::Clear);
        }
    }

    /// One receive slot stopped carrying `(user_id, kind)`.
    pub fn clear_slot(&self, slot: usize, user_id: String, kind: PictureKind) {
        if let Some(Some(watcher)) = self.watchers.get(slot) {
            watcher.inbox.replace(In::ClearSource { user_id, kind });
        }
    }

    /// The primary decoder asked for a keyframe since this was last asked.
    pub fn key_wanted(&self) -> bool {
        self.watchers
            .first()
            .and_then(Option::as_ref)
            .is_some_and(|watcher| watcher.inbox.want_key.swap(false, Ordering::Relaxed))
    }

    /// Every slot whose decoder asked for a keyframe since this was last asked.
    pub fn keys_wanted(&self) -> Vec<usize> {
        self.watchers
            .iter()
            .enumerate()
            .filter_map(|(slot, watcher)| {
                watcher
                    .as_ref()
                    .filter(|w| w.inbox.want_key.swap(false, Ordering::Relaxed))
                    .map(|_| slot)
            })
            .collect()
    }

    /// The call is over: every thread finishes what it holds and ends.
    pub fn stop(self) {
        let sender = self.sender.map(|sender| {
            lock(&sender.orders.order).stop = true;
            sender.orders.changed.notify_all();
            // A thread waiting for room to hand a frame over is let go.
            drop(sender.words);
            sender.done
        });
        let watchers: Vec<Receiver<()>> = self
            .watchers
            .into_iter()
            .flatten()
            .map(|watcher| {
                lock(&watcher.inbox.queue).stop = true;
                watcher.inbox.arrived.notify_all();
                watcher.done
            })
            .collect();
        for done in sender.iter().chain(&watchers) {
            ended(done);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::e2ee::E2ee;
    use protocol::TinyE2ee;
    use std::path::PathBuf;

    /// One second after another on an `Uplink`, each `(kb/s sent, of it video, estimate in kb/s,
    /// loss, round trip in ms)`.
    fn seconds(uplink: &mut Uplink, start: Instant, from: u64, rows: &[(u64, u64, u64, f32, u64)], bytes: &mut (u64, u64)) -> Instant {
        let mut now = start;
        for (n, &(media, video, estimate, loss, rtt)) in rows.iter().enumerate() {
            bytes.0 += media * 1000 / 8;
            bytes.1 += video * 1000 / 8;
            now = start + Duration::from_secs(from + n as u64);
            uplink.heard(
                Sent {
                    media: bytes.0,
                    video: bytes.1,
                    estimate: Some(estimate * 1000),
                    loss: Some(loss),
                    rtt: Some(Duration::from_millis(rtt)),
                },
                now,
            );
        }
        now
    }

    /// Measured in a real call: a clean, near still share's estimate fell from 3730 to 144 kb/s
    /// with nothing lost, and the share stopped itself.
    #[test]
    fn a_still_share_keeps_going_as_its_estimate_falls() {
        let mut uplink = Uplink::default();
        let (start, wanted) = (Instant::now(), desired(true, false));
        let rows: Vec<_> = [3730, 2493, 1349, 640, 300, 144].iter().map(|&estimate| (100, 20, estimate, 0., 5)).collect();
        let now = seconds(&mut uplink, start, 0, &rows, &mut (0, 0));
        let spend = uplink.usable(144_000, wanted, now);
        assert_eq!(allocate(spend, true, false, Rates::default()).share, share_quality().bps);
    }

    #[test]
    fn a_full_link_takes_two_seconds_of_evidence_with_video_in_it() {
        let wanted = desired(true, false);
        let usable = |rows: &[(u64, u64, u64, f32, u64)]| {
            let mut uplink = Uplink::default();
            let start = Instant::now();
            let now = seconds(&mut uplink, start, 0, rows, &mut (0, 0));
            uplink.usable(300_000, wanted, now) == 300_000
        };
        let quiet = (0, 0, 1000, 0., 5);
        let full = (300, 200, 300, 0.2, 5);
        assert!(usable(&[quiet, quiet, full, full]), "lost a fifth with the estimate spent");
        let queued = (300, 200, 300, 0., 210);
        assert!(usable(&[quiet, quiet, queued, queued]), "a queue");
        assert!(!usable(&[quiet, quiet, full, (300, 200, 300, 0., 5)]), "one second can be noise");
        assert!(!usable(&[quiet, quiet, (300, 200, 300, 0.05, 150), (300, 200, 300, 0.05, 150)]), "a lossy, jittery link");
        assert!(!usable(&[quiet, quiet, (300, 200, 800, 0.2, 5), (300, 200, 800, 0.2, 5)]), "under 80% of the estimate");
        assert!(!usable(&[quiet, quiet, (100, 40, 100, 0.2, 5), (100, 40, 100, 0.2, 5)]), "voice filling a lossy link's low estimate");
    }

    #[test]
    fn a_link_that_stays_full_is_tried_again_ever_less_often_and_a_clear_one_gets_it_back() {
        let mut uplink = Uplink::default();
        let start = Instant::now();
        let wanted = desired(true, false);
        let mut bytes = (0, 0);
        let full = [(0, 0, 300, 0., 5), (300, 200, 300, 0.2, 5), (300, 200, 300, 0.2, 5)];
        let obeyed_for = |uplink: &Uplink, from: Instant| {
            (0..200).find(|n| uplink.usable(300_000, wanted, from + Duration::from_secs(*n)) != 300_000).unwrap()
        };
        let mut at = 0;
        let mut waits = Vec::new();
        for _ in 0..6 {
            let now = seconds(&mut uplink, start, at, &full, &mut bytes);
            let wait = obeyed_for(&uplink, now);
            waits.push(wait);
            at += 2 + wait;
        }
        assert_eq!(waits, [5, 10, 20, 40, 60, 60]);
        // Evidence while the estimate is being obeyed does not add to the wait.
        let mut uplink = Uplink::default();
        let now = seconds(&mut uplink, start, 0, &[(0, 0, 300, 0., 5), (300, 200, 300, 0.2, 5), (300, 200, 300, 0.2, 5), (300, 200, 300, 0.2, 5), (300, 200, 300, 0.2, 5)], &mut (0, 0));
        assert_eq!(obeyed_for(&uplink, now), 3);
    }

    #[test]
    fn a_second_with_no_round_trip_does_not_forget_the_lowest() {
        let mut uplink = Uplink::default();
        let now = Instant::now();
        uplink.heard(Sent { rtt: Some(Duration::from_millis(5)), ..Sent::default() }, now);
        uplink.heard(Sent::default(), now + Duration::from_secs(1));
        assert_eq!(uplink.least_rtt, Some(Duration::from_millis(5)));
    }

    #[test]
    fn a_good_path_gets_everything() {
        // A share at its best is 8 Mb/s; with the cameras and the voice, inside 85% of this.
        let rates = allocate(12_000_000, true, true, Rates::default());
        assert_eq!(rates, Rates::default());
        assert!(desired(true, true) > 8_000_000);
    }

    #[test]
    fn a_share_alone_follows_the_estimate_down_and_then_stops() {
        let was = Rates::default();
        let rates = allocate(1_000_000, true, false, was);
        assert_eq!(rates.share, 750_000, "85% of the estimate, less the voice");
        assert_eq!((rates.high, rates.low), (0, 0));
        assert_eq!(
            allocate(300_000, true, false, rates).share,
            0,
            "under its floor a share stops"
        );
    }

    #[test]
    fn the_high_layer_stops_first_and_the_low_layer_never_does() {
        let was = Rates::default();
        let rates = allocate(600_000, false, true, was);
        assert_eq!(rates.low, CAMERA_LOW_BPS);
        assert_eq!(rates.high, 260_000);
        let rates = allocate(400_000, false, true, rates);
        assert_eq!(
            (rates.high, rates.low),
            (0, CAMERA_LOW_BPS),
            "h gives way before l"
        );
        let rates = allocate(50_000, false, true, rates);
        assert_eq!(
            rates.low, LOW_FLOOR as u32,
            "l is what there is to fall back on"
        );
    }

    #[test]
    fn with_both_on_the_share_outranks_the_high_layer() {
        let rates = allocate(1_500_000, true, true, Rates::default());
        assert_eq!(rates.low, CAMERA_LOW_BPS);
        assert!(rates.share > rates.high, "{rates:?}");
        let rates = allocate(900_000, true, true, rates);
        assert_eq!(rates.high, 0, "{rates:?}");
        assert!(rates.share > 0, "{rates:?}");
    }

    #[test]
    fn a_stopped_track_needs_a_margin_to_start_again() {
        let stopped = Rates {
            share: 0,
            high: 0,
            low: 0,
        };
        let barely = (SHARE_FLOOR + VOICE_BPS) * 100 / SPEND_PERCENT + 10_000;
        assert_eq!(
            allocate(barely, true, false, stopped).share,
            0,
            "still stopped at its floor"
        );
        assert!(
            allocate(barely, true, false, Rates::default()).share > 0,
            "while one running stays on"
        );
    }

    #[test]
    fn nothing_to_send_looks_for_no_bandwidth() {
        assert_eq!(desired(false, false), 0, "a voice call never probes");
    }

    #[test]
    fn rtp_time_comes_from_the_clock_at_90_khz() {
        assert_eq!(rtp_time(Duration::ZERO), 0);
        assert_eq!(rtp_time(Duration::from_secs(1)), 90_000);
        assert_eq!(rtp_time(Duration::from_millis(100)), 9_000);
    }

    #[test]
    fn the_schedule_holds_its_deadlines_whatever_the_work_costs() {
        let start = Instant::now();
        let mut schedule = Schedule::new(start);
        let period = schedule.period();
        for n in 0..10 {
            let began = start + period * n;
            schedule.done(began, began + period / 2);
            assert_eq!(
                schedule.next,
                start + period * (n + 1),
                "the cost of the work is not added to the period"
            );
        }
    }

    #[test]
    fn encoding_that_overruns_slows_the_rate_a_step_at_a_time_and_it_comes_back() {
        let mut now = Instant::now();
        let mut schedule = Schedule::new(now);
        let period = schedule.period();
        for _ in 0..OVERRUN {
            let ended = now + period * 2;
            schedule.done(now, ended);
            now = ended;
        }
        assert_eq!(schedule.slower, 2);
        assert_eq!(schedule.fps(), 7.5);
        // Work longer than even the slowest period: a step each OVERRUN rounds, to the slowest.
        for _ in 0..OVERRUN * 3 {
            let ended = now + period * 5;
            schedule.done(now, ended);
            now = ended;
        }
        assert_eq!(schedule.slower, SLOWEST, "and it stops slowing");
        assert_eq!(schedule.fps(), 3.75);
        for _ in 0..RELAXED * 3 {
            schedule.done(now, now + period / 4);
            now += period * 2;
        }
        assert_eq!(schedule.slower, 1, "a step back each RELAXED rounds");
    }

    #[test]
    fn camera_hardware_wait_does_not_throttle_capture_rate() {
        let mut now = Instant::now();
        let mut schedule = Schedule::new(now);
        schedule.full = 30;
        let period = schedule.period();
        // A 30 fps webcam blocks ~period waiting for the next sensor frame, then encodes in 4 ms.
        // Elapsed wall time exceeds period, but actual work does not.
        for _ in 0..OVERRUN * 3 {
            let waited = period;
            let ended = now + waited + Duration::from_millis(4);
            schedule.done_with_wait(now, ended, waited);
            now = ended;
        }
        assert_eq!(schedule.slower, 1, "hardware frame wait is not encoder overrun");
        assert_eq!(schedule.fps(), 30.0);
    }

    #[test]
    fn a_keyframe_asked_for_early_is_held_not_forgotten() {
        let start = Instant::now();
        let mut gate = KeyGate::default();
        assert!(!gate.take(start), "nobody asked");
        gate.ask();
        assert!(gate.take(start));
        gate.ask();
        assert!(!gate.take(start + KEY_EVERY / 2), "at most one a second");
        assert!(
            gate.take(start + KEY_EVERY),
            "the one asked for still comes"
        );
        assert!(!gate.take(start + KEY_EVERY * 3), "once");
        gate.force();
        assert!(
            gate.take(start + KEY_EVERY * 3),
            "a track that starts does not wait"
        );
    }

    /// Stands in for the encoders. Every key asked for is noted.
    #[derive(Default)]
    struct Fake {
        share: Vec<Ask>,
        high: Vec<Ask>,
        low: Vec<Ask>,
        skip_next: bool,
        refuse: Option<String>,
        closed: u32,
        /// Paints a picture of my camera and of my share with every round, as a desktop does.
        painting: bool,
        /// What the share's encoder has out behind the frame it hands over.
        behind: VecDeque<Encoded>,
    }

    fn painted(name: &str) -> Painted {
        Painted { path: std::path::PathBuf::from(name), width: 4, height: 2, generation: 1 }
    }

    fn coded(ask: Ask, name: u8) -> Encoded {
        Encoded {
            bytes: vec![name, ask.key as u8],
            key: ask.key,
            at: None,
        }
    }

    impl Source for Fake {
        fn next_out(&mut self, track: Track) -> Option<Encoded> {
            if track == Track::Share { self.behind.pop_front() } else { None }
        }

        fn share(&mut self, ask: Ask) -> Result<Encoded, String> {
            self.share.push(ask);
            if let Some(words) = self.refuse.clone() {
                return Err(words);
            }
            if std::mem::take(&mut self.skip_next) {
                return Ok(Encoded::default());
            }
            Ok(coded(ask, 1))
        }

        fn camera(
            &mut self,
            high: Option<Ask>,
            low: Option<Ask>,
        ) -> Result<(Encoded, Encoded), String> {
            self.high.extend(high);
            self.low.extend(low);
            let one = |ask: Option<Ask>, name| ask.map(|ask| coded(ask, name)).unwrap_or_default();
            Ok((one(high, 2), one(low, 3)))
        }

        fn close_camera(&mut self) {
            self.closed += 1;
        }

        fn self_view(&mut self) -> Option<Painted> {
            self.painting.then(|| painted("camera.jpg"))
        }

        fn share_view(&mut self) -> Option<Painted> {
            self.painting.then(|| painted("share.jpg"))
        }
    }

    fn work(controls: Arc<Controls>) -> (Capture<Fake>, Receiver<Word>) {
        let (tell, words) = sync_channel(64);
        (
            Capture {
                source: Fake::default(),
                controls,
                tell,
                gates: Default::default(),
                tallies: Default::default(),
                debt: Default::default(),
                epoch: None,
            },
            words,
        )
    }

    fn wanting(share: bool, camera: bool) -> Wants {
        Wants {
            share,
            camera,
            preview_camera: false,
            keep_camera: camera,
            rates: Rates::default(),
            share_version: 0,
        }
    }

    #[test]
    fn a_keyframe_request_for_one_layer_leaves_the_other_alone() {
        let (mut capture, words) = work(Arc::default());
        let wants = wanting(false, true);
        let start = Instant::now();
        capture.gate(Track::Low).ask();
        assert!(capture.round(&wants, start, 15.));
        assert_eq!(capture.source.low.last().map(|ask| ask.key), Some(true));
        assert_eq!(
            capture.source.high.last().map(|ask| ask.key),
            Some(false),
            "h was not asked"
        );
        let frames: Vec<Word> = words.try_iter().collect();
        assert_eq!(frames.len(), 2);
        let (
            Word::Frame {
                rtp: high,
                at: high_at,
                ..
            },
            Word::Frame {
                rtp: low,
                at: low_at,
                ..
            },
        ) = (&frames[0], &frames[1])
        else {
            panic!("{frames:?}");
        };
        assert_eq!(
            (high, high_at),
            (low, low_at),
            "h and l of one capture share their RTP time"
        );
    }

    /// A keyframe worth 400 ms of the rate holds the frames behind it back for a moment, and
    /// an encoder that then keeps to its rate is held back no more.
    #[test]
    fn a_share_over_its_rate_loses_frames_instead_of_falling_behind() {
        let mut debt = Debt::default();
        let start = Instant::now();
        let mut sent = Vec::new();
        for n in 0..120u32 {
            if debt.room(8_000_000, start + Duration::from_micros(16_667) * n) {
                debt.bits += if n == 0 { 3_200_000 } else { 133_000 };
                sent.push(n);
            }
        }
        assert_eq!(sent[..2], [0, 8], "the keyframe is paid down first");
        assert!(sent.len() > 105, "only {} of 120 frames went", sent.len());
        // Three times the rate, for good: two frames in five, and never far behind.
        let sent = (0..600u32).filter(|n| {
            let room = debt.room(1_500_000, start + Duration::from_secs(10) + Duration::from_micros(16_667) * *n);
            debt.bits += if room { 75_000 } else { 0 };
            room
        }).count();
        assert!((220..=260).contains(&sent), "{sent} of 600 frames went");
        assert!(debt.bits < 1_500_000 / 2);
    }

    #[test]
    fn a_late_frame_is_sent_with_the_one_behind_it_each_at_its_own_time() {
        let (mut capture, words) = work(Arc::default());
        let start = Instant::now();
        assert!(capture.round(&wanting(true, false), start, 60.));
        capture.source.behind.push_back(Encoded { bytes: vec![9], key: false, at: Some(Duration::from_millis(20)) });
        assert!(capture.round(&wanting(true, false), start + Duration::from_millis(16), 60.));
        let times: Vec<u64> = words.try_iter().filter_map(|word| match word { Word::Frame { rtp, .. } => Some(rtp), _ => None }).collect();
        assert_eq!(times, [0, 1440, 1800]);
    }

    fn views(words: &Receiver<Word>) -> Vec<(bool, Option<String>)> {
        words
            .try_iter()
            .filter_map(|word| match word {
                Word::SelfView { share, painted } => Some((share, painted.map(|painted| painted.path.display().to_string()))),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn my_share_and_my_camera_are_painted_for_me_apart_when_both_are_on() {
        let (mut capture, words) = work(Arc::default());
        capture.source.painting = true;
        assert!(capture.round(&wanting(true, true), Instant::now(), 15.));
        assert_eq!(
            views(&words),
            [(true, Some("share.jpg".to_owned())), (false, Some("camera.jpg".to_owned()))],
            "one slot each, so neither clobbers the other"
        );
    }

    #[test]
    fn only_what_is_on_is_painted_for_me() {
        let (mut capture, words) = work(Arc::default());
        capture.source.painting = true;
        assert!(capture.round(&wanting(true, false), Instant::now(), 15.));
        assert_eq!(views(&words), [(true, Some("share.jpg".to_owned()))], "a share alone has no camera view");
        assert!(capture.round(&wanting(false, true), Instant::now(), 15.));
        assert_eq!(views(&words), [(false, Some("camera.jpg".to_owned()))], "a camera alone has no share view");
    }

    #[test]
    fn the_capture_thread_takes_my_share_view_down_when_the_share_stops() {
        struct Viewing(Fake);
        impl Source for Viewing {
            fn share(&mut self, ask: Ask) -> Result<Encoded, String> {
                self.0.share(ask)
            }
            fn camera(&mut self, high: Option<Ask>, low: Option<Ask>) -> Result<(Encoded, Encoded), String> {
                self.0.camera(high, low)
            }
            fn close_camera(&mut self) {}
            fn share_view(&mut self) -> Option<Painted> {
                self.0.share_view()
            }
        }
        let sender = start_capture(|| Viewing(Fake { painting: true, ..Fake::default() }), Arc::default()).unwrap();
        let tell = |wants: Wants| {
            lock(&sender.orders.order).wants = wants;
            sender.orders.changed.notify_all();
        };
        tell(wanting(true, false));
        let seen = |word: &Word| matches!(word, Word::SelfView { share: true, painted: Some(_) });
        loop {
            let word = sender.words.recv_timeout(Duration::from_secs(5)).unwrap();
            if seen(&word) {
                break;
            }
        }
        tell(Wants::default());
        let mut cleared = false;
        while let Ok(word) = sender.words.recv_timeout(Duration::from_millis(300)) {
            cleared |= matches!(word, Word::SelfView { share: true, painted: None });
        }
        assert!(cleared, "the tile is told my share is gone");
        lock(&sender.orders.order).stop = true;
        sender.orders.changed.notify_all();
    }

    #[test]
    fn a_frame_sealing_drops_asks_again_and_a_skipped_keyframe_is_still_owed() {
        let controls: Arc<Controls> = Arc::default();
        let (mut capture, words) = work(controls.clone());
        let wants = wanting(true, false);
        let start = Instant::now();

        capture.gate(Track::Share).force();
        capture.source.skip_next = true;
        capture.round(&wants, start, 15.);
        assert!(capture.source.share[0].key);
        assert_eq!(words.try_iter().count(), 0, "a skipped frame sends nothing");
        capture.round(&wants, start, 15.);
        assert!(
            capture.source.share[1].key,
            "the keyframe that was skipped comes on the next frame"
        );
        assert_eq!(words.try_iter().count(), 1);

        // The call is to be end to end and has no keys: held back, and owed.
        let mut waiting = E2ee::default();
        waiting.offer(
            "me",
            Some(&TinyE2ee {
                room_id: "room".into(),
                identity: String::new(),
                required: false,
            }),
        );
        *lock(&controls.tiny_e2ee) = waiting;
        capture.round(&wants, start + KEY_EVERY, 15.);
        assert_eq!(
            words.try_iter().count(),
            0,
            "nothing without keys, never in clear"
        );
        *lock(&controls.tiny_e2ee) = E2ee::default();
        capture.round(&wants, start + KEY_EVERY * 2, 15.);
        assert_eq!(
            capture.source.share.last().map(|ask| ask.key),
            Some(true),
            "the dropped frame's watchers get a keyframe"
        );
    }

    #[test]
    fn a_failed_capture_says_why_and_the_codec_on_its_way_says_nothing() {
        let (mut capture, words) = work(Arc::default());
        let wants = wanting(true, false);
        capture.source.refuse = Some(picture::CODEC_LATER.to_owned());
        capture.gate(Track::Share).force();
        capture.round(&wants, Instant::now(), 15.);
        assert_eq!(words.try_iter().count(), 0);
        assert!(capture.gates[0].asked, "the first keyframe is still owed");
        capture.source.refuse = Some("No screen.".to_owned());
        capture.round(&wants, Instant::now(), 15.);
        assert_eq!(
            words.try_recv(),
            Ok(Word::Failed {
                share: true,
                words: "No screen.".to_owned()
            })
        );
    }

    /// Panics on the first capture, as a broken encoder or `seal_video` would.
    struct Doomed;

    impl Source for Doomed {
        fn share(&mut self, _ask: Ask) -> Result<Encoded, String> {
            panic!("the capture thread dies here");
        }
        fn camera(&mut self, _high: Option<Ask>, _low: Option<Ask>) -> Result<(Encoded, Encoded), String> {
            panic!("the capture thread dies here");
        }
        fn close_camera(&mut self) {}
    }

    /// A video thread that died, with `wants` asked of it.
    fn died(wants: Wants) -> Video {
        let mut video = Video::new(Arc::default());
        video.sender = Some(start_capture(|| Doomed, Arc::default()).unwrap());
        video.want(wants);
        let done = &video.sender.as_ref().unwrap().done;
        assert_eq!(done.recv_timeout(Duration::from_secs(5)), Err(RecvTimeoutError::Disconnected));
        video
    }

    #[test]
    fn a_capture_thread_that_dies_turns_a_share_off_in_words() {
        let mut video = died(wanting(true, false));
        assert!(matches!(video.next(), Some(Word::Failed { share: true, .. })));
        assert_eq!(video.next(), None, "told once");
        assert!(video.sender.is_none(), "and asking again starts a new one");
    }

    #[test]
    fn a_capture_thread_that_dies_says_so_for_each_thing_it_was_sending() {
        let mut video = died(wanting(true, true));
        let words = [video.next(), video.next(), video.next()];
        assert!(words.iter().any(|word| matches!(word, Some(Word::Failed { share: true, .. }))), "{words:?}");
        assert!(words.iter().any(|word| matches!(word, Some(Word::Failed { share: false, .. }))), "{words:?}");
        assert_eq!(words[2], None);
    }

    #[test]
    fn the_capture_thread_runs_what_is_wanted_closes_the_camera_and_ends_when_told() {
        let shared = Arc::new(Mutex::new(0u32));
        struct Counted(Fake, Arc<Mutex<u32>>);
        impl Source for Counted {
            fn share(&mut self, ask: Ask) -> Result<Encoded, String> {
                self.0.share(ask)
            }
            fn camera(
                &mut self,
                high: Option<Ask>,
                low: Option<Ask>,
            ) -> Result<(Encoded, Encoded), String> {
                self.0.camera(high, low)
            }
            fn close_camera(&mut self) {
                *lock(&self.1) += 1;
            }
        }
        let closed = shared.clone();
        let sender =
            start_capture(move || Counted(Fake::default(), closed), Arc::default()).unwrap();
        let tell = |wants: Wants| {
            lock(&sender.orders.order).wants = wants;
            sender.orders.changed.notify_all();
        };
        tell(wanting(false, true));
        let first = sender.words.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(
            matches!(
                first,
                Word::Frame {
                    track: Track::High,
                    ..
                }
            ),
            "{first:?}"
        );
        tell(Wants::default());
        // What was in flight drains, and the thread goes quiet with the camera closed.
        while sender
            .words
            .recv_timeout(Duration::from_millis(200))
            .is_ok()
        {}
        assert_eq!(*lock(&shared), 1, "the camera was closed");
        lock(&sender.orders.order).stop = true;
        sender.orders.changed.notify_all();
        assert_eq!(
            sender.done.recv_timeout(Duration::from_secs(5)),
            Err(RecvTimeoutError::Disconnected),
            "the thread ended"
        );
    }

    #[test]
    fn a_camera_waiting_on_a_renegotiation_stays_open() {
        let (mut work, _words) = work(Arc::default());
        let orders = Orders::default();
        lock(&orders.order).wants = Wants {
            keep_camera: true,
            ..Wants::default()
        };
        let seen = Wants {
            camera: true,
            keep_camera: true,
            ..Wants::default()
        };
        let mut schedule = Schedule::new(Instant::now());
        let (wants, due) = wait(&orders, &seen, &mut schedule, &mut work.gates).unwrap();
        assert!(
            !due && wants.keep_camera,
            "a reconnect turns sending off, not the camera"
        );
    }

    #[test]
    fn camera_preview_paints_self_view_without_sending_any_encoded_frames() {
        let (mut work, words) = work(Arc::default());
        work.source.painting = true;
        let preview = Wants {
            preview_camera: true,
            keep_camera: true,
            ..Wants::default()
        };
        assert!(work.round(&preview, Instant::now(), 15.0));
        assert!(work.source.high.is_empty() && work.source.low.is_empty(), "preview encodes no layers");
        let mut saw_self_view = false;
        while let Ok(word) = words.try_recv() {
            match word {
                Word::SelfView { share: false, painted: Some(_) } => saw_self_view = true,
                Word::Frame { .. } => panic!("camera preview must not emit frames for peers"),
                _ => {}
            }
        }
        assert!(saw_self_view, "camera preview produces SelfView frames");
    }

    /// Stands in for the decoder. `fails` lists frames that do not decode, by first byte.
    #[derive(Default)]
    struct Glass {
        decoded: Arc<Mutex<Vec<(u8, bool)>>>,
        fails: Vec<u8>,
        resets: Arc<Mutex<u32>>,
        forgotten: Arc<Mutex<u32>>,
        /// Painted at once, taken by `painted`.
        pending: Vec<(Tag, Painted)>,
    }

    impl Screen for Glass {
        fn decode(&mut self, _codec: VideoCodec, annex_b: &[u8], paint: Option<Tag>) -> Result<(), ()> {
            lock(&self.decoded).push((annex_b[0], paint.is_some()));
            if self.fails.contains(&annex_b[0]) {
                return Err(());
            }
            if let Some(tag) = paint {
                let painted = Painted { path: PathBuf::from("frame.jpg"), width: 2, height: 2, generation: annex_b[0] as u64 };
                self.pending.push((tag, painted));
            }
            Ok(())
        }

        fn painted(&mut self) -> Vec<(Tag, Painted)> {
            std::mem::take(&mut self.pending)
        }

        fn reset(&mut self) {
            *lock(&self.resets) += 1;
        }

        fn forget(&mut self) {
            *lock(&self.forgotten) += 1;
        }
    }

    fn frame(name: u8, key: bool) -> Received {
        Received {
            codec: VideoCodec::H264,
            data: vec![name].into(),
            key,
            contiguous: true,
            user: "ada".into(),
            kind: PictureKind::Share,
        }
    }

    #[allow(clippy::type_complexity)]
    fn decode(
        glass: Glass,
    ) -> (
        Decode<Glass, impl FnMut(MediaResponse)>,
        Arc<Mutex<Vec<MediaResponse>>>,
    ) {
        let shown = Arc::new(Mutex::new(Vec::new()));
        let sink = shown.clone();
        let decode = Decode {
            screen: glass,
            controls: Arc::default(),
            inbox: Arc::default(),
            show: move |frame| lock(&sink).push(frame),
            small: false,
            wait_key: true,
            painted: None,
            in_flight: false,
            cost: DecodeCost::default(),
        };
        (decode, shown)
    }

    #[test]
    fn a_watcher_without_frames_retries_its_initial_keyframe_request() {
        let controls = Arc::new(Controls::default());
        controls.set_watch(true);
        let watcher = start_decode(Glass::default, controls.clone(), |_| {}).unwrap();
        assert!(watcher.inbox.want_key.swap(false, Ordering::Relaxed));
        let deadline = Instant::now() + Duration::from_secs(3);
        while !watcher.inbox.want_key.load(Ordering::Relaxed) && Instant::now() < deadline {
            std::thread::sleep(PAINT_EVERY);
        }
        let retried = watcher.inbox.want_key.load(Ordering::Relaxed);
        controls.set_watch(false);
        watcher.inbox.replace(In::Clear);
        watcher.inbox.want_key.store(false, Ordering::Relaxed);
        std::thread::sleep(KEY_EVERY + PAINT_EVERY * 3);
        assert!(!watcher.inbox.want_key.load(Ordering::Relaxed), "stopping watching must stop the retries");
        lock(&watcher.inbox.queue).stop = true;
        watcher.inbox.arrived.notify_all();
        ended(&watcher.done);
        assert!(retried, "a lost or premature initial PLI must be retried even without arriving frames");
    }

    #[test]
    fn a_complete_keyframe_recovers_after_an_rtp_gap() {
        let glass = Glass::default();
        let decoded = glass.decoded.clone();
        let (mut decode, _) = decode(glass);
        let mut key = frame(7, true);
        key.contiguous = false;
        decode.frame(key);
        assert_eq!(lock(&decoded).len(), 1, "a keyframe needs no preceding frame");
        assert!(!decode.wait_key);
    }

    #[test]
    fn every_frame_is_decoded_and_only_the_paint_is_held_to_ten_a_second() {
        let glass = Glass::default();
        let decoded = glass.decoded.clone();
        let (mut decode, shown) = decode(glass);
        decode.frame(frame(1, true));
        decode.frame(frame(2, false));
        decode.frame(frame(3, false));
        assert_eq!(
            *lock(&decoded),
            [(1, true), (2, false), (3, false)],
            "frames inside the gate still decode"
        );
        assert_eq!(lock(&shown).len(), 1);
        assert!(
            !decode.inbox.want_key.load(Ordering::Relaxed),
            "and nobody asked for a keyframe"
        );
    }

    #[test]
    fn a_keyframe_inside_the_paint_gate_still_ends_the_wait_for_one() {
        let (mut decode, _) = decode(Glass::default());
        decode.painted = Some(Instant::now());
        decode.frame(frame(1, true));
        assert!(!decode.wait_key);
    }

    #[test]
    fn nothing_decodes_until_a_keyframe_and_a_failure_starts_the_wait_again() {
        let glass = Glass {
            fails: vec![3],
            ..Glass::default()
        };
        let decoded = glass.decoded.clone();
        let (mut decode, _) = decode(glass);
        decode.frame(frame(1, false));
        assert!(lock(&decoded).is_empty(), "wait_key holds it back");
        assert!(
            decode.inbox.want_key.swap(false, Ordering::Relaxed),
            "and asks"
        );
        decode.frame(frame(2, true));
        decode.frame(frame(3, false));
        assert!(
            decode.wait_key,
            "a frame that did not decode breaks the chain"
        );
        assert!(decode.inbox.want_key.swap(false, Ordering::Relaxed));
        decode.frame(frame(4, false));
        assert_eq!(
            lock(&decoded).len(),
            2,
            "the next P-frame is not tried"
        );
        let mut gap = frame(5, false);
        gap.contiguous = false;
        decode.frame(gap);
        assert_eq!(lock(&decoded).len(), 2, "a gap is a loss");
    }

    #[test]
    fn a_queue_that_overflows_starts_again_from_a_keyframe() {
        let inbox = Inbox::default();
        for n in 0..RECEIVED {
            assert!(inbox.put(frame(n as u8, false)));
        }
        assert!(!inbox.put(frame(0, false)), "the tick is told");
        assert_eq!(inbox.take(Duration::ZERO), Take::Next(In::Reset), "what was queued is gone");
        lock(&inbox.queue).stop = true;
        assert_eq!(inbox.take(Duration::ZERO), Take::Stop);
    }

    /// The picture must come off the screen whatever the decoder is busy with when it is told.
    #[test]
    fn a_reset_does_not_wipe_a_clear_still_queued() {
        let inbox = Inbox::default();
        inbox.replace(In::Clear);
        inbox.replace(In::Reset);
        assert_eq!(inbox.take(Duration::ZERO), Take::Next(In::Clear));
        assert_eq!(inbox.take(Duration::ZERO), Take::Next(In::Reset), "the next picture still starts from a keyframe");
    }

    #[test]
    fn an_overflow_does_not_wipe_a_clear_still_queued() {
        let inbox = Inbox::default();
        inbox.replace(In::Clear);
        for n in 0..RECEIVED {
            inbox.put(frame(n as u8, false));
        }
        assert_eq!(inbox.take(Duration::ZERO), Take::Next(In::Clear));
        assert_eq!(inbox.take(Duration::ZERO), Take::Next(In::Reset));
    }

    #[test]
    fn a_clear_stays_one_clear() {
        let inbox = Inbox::default();
        inbox.replace(In::Clear);
        inbox.replace(In::Clear);
        assert_eq!(inbox.take(Duration::ZERO), Take::Next(In::Clear));
        assert_eq!(lock(&inbox.queue).frames.len(), 0);
    }

    #[test]
    fn a_reset_goes_ahead_of_the_frames_it_replaces() {
        let inbox = Inbox::default();
        inbox.put(frame(1, false));
        inbox.replace(In::Clear);
        assert_eq!(inbox.take(Duration::ZERO), Take::Next(In::Clear));
    }

    #[test]
    fn stopping_watching_clears_the_screen_and_the_file_and_the_thread_ends_across_resets() {
        let glass = Glass::default();
        let (forgotten, resets) = (glass.forgotten.clone(), glass.resets.clone());
        let (tell, heard) = channel();
        let watcher = start_decode(
            move || glass,
            Arc::default(),
            move |frame| tell.send(frame).unwrap(),
        )
        .unwrap();
        watcher.inbox.replace(In::Reset);
        watcher.inbox.replace(In::Clear);
        let word = heard.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(
            matches!(word, MediaResponse::Picture { ref path, .. } if path.is_empty()),
            "{word:?}"
        );
        assert_eq!(*lock(&forgotten), 1);
        assert!(*lock(&resets) >= 1);
        lock(&watcher.inbox.queue).stop = true;
        watcher.inbox.arrived.notify_all();
        assert_eq!(
            watcher.done.recv_timeout(Duration::from_secs(5)),
            Err(RecvTimeoutError::Disconnected),
            "the thread ended"
        );
        assert_eq!(
            *lock(&forgotten),
            2,
            "and took its last file with it"
        );
    }

    /// The real thing on a desktop that has a screen and the OpenH264 binary.
    #[test]
    #[ignore = "needs a screen and the OpenH264 binary"]
    fn the_capture_thread_shares_a_real_screen_through_the_real_encoder() {
        let mut video = Video::new(Arc::default());
        video.want(Wants {
            share: true,
            rates: Rates::default(),
            ..Wants::default()
        });
        let (mut frames, mut bytes, started) = (0u32, 0usize, Instant::now());
        let mut first = None;
        while started.elapsed() < Duration::from_secs(3) {
            match video.next() {
                Some(Word::Frame {
                    track,
                    payload,
                    rtp,
                    ..
                }) => {
                    assert_eq!(track, Track::Share);
                    first.get_or_insert(rtp);
                    frames += 1;
                    bytes += payload.len();
                }
                Some(Word::Failed { words, .. }) => panic!("{words}"),
                Some(Word::SelfView { .. }) => {}
                None => std::thread::yield_now(),
            }
        }
        eprintln!("{frames} frames, {bytes} bytes in 3 s");
        assert!(frames >= 30, "about 15 a second: {frames}");
        video.stop();
    }

    /// What `e2e/scenarios/share-self-view` runs: my own share, painted for me from the real
    /// screen through the real capture thread, and taken down when the share stops.
    #[test]
    #[ignore = "needs a screen and the OpenH264 binary"]
    fn the_capture_thread_paints_my_own_share_from_a_real_screen() {
        let mut video = Video::new(Arc::default());
        video.want(Wants { share: true, rates: Rates::default(), ..Wants::default() });
        let started = Instant::now();
        let mut shown = None;
        while shown.is_none() && started.elapsed() < Duration::from_secs(20) {
            match video.next() {
                Some(Word::SelfView { share: true, painted: Some(painted) }) => shown = Some(painted),
                Some(Word::SelfView { share: false, .. }) => panic!("the camera is off, so no camera view"),
                Some(Word::Failed { words, .. }) => panic!("{words}"),
                Some(_) => {}
                None => std::thread::sleep(Duration::from_millis(5)),
            }
        }
        let shown = shown.expect("my own share was never painted for me");
        let jpeg = std::fs::read(&shown.path).expect("the picture is on disk");
        let size = image::load_from_memory_with_format(&jpeg, image::ImageFormat::Jpeg).expect("a JPEG the window can read");
        assert_eq!((size.width(), size.height()), (shown.width, shown.height));
        assert!(shown.width <= picture::SELF_VIEW.0 && shown.height <= picture::SELF_VIEW.1, "{}x{}", shown.width, shown.height);
        eprintln!("share-self-view-proof: {}x{} JPEG of the real screen, {} bytes", shown.width, shown.height, jpeg.len());
        video.want(Wants::default());
        let stopped = Instant::now();
        let mut cleared = false;
        while !cleared && stopped.elapsed() < Duration::from_secs(10) {
            match video.next() {
                Some(Word::SelfView { share: true, painted: None }) => cleared = true,
                Some(_) => {}
                None => std::thread::sleep(Duration::from_millis(5)),
            }
        }
        assert!(cleared, "the window is told my share is gone");
        eprintln!("share-self-view-proof: cleared when the share stopped");
        video.stop();
    }

    /// What `e2e/scenarios/share-pointer` runs: a real share goes out with the pointer shown,
    /// which is the default, and a share that asks for none turns it off for the next one.
    #[test]
    #[ignore = "needs a screen and the OpenH264 binary"]
    fn the_capture_thread_shares_with_the_pointer_the_share_asked_for() {
        let mut video = Video::new(Arc::default());
        video.want(Wants { share: true, rates: Rates::default(), ..Wants::default() });
        assert!(picture::cursor_shown(), "the pointer is shown unless the share asks for none");
        let (mut frames, started) = (0u32, Instant::now());
        while started.elapsed() < Duration::from_secs(3) {
            match video.next() {
                Some(Word::Frame { track, .. }) if track == Track::Share => frames += 1,
                Some(Word::Failed { words, .. }) => panic!("{words}"),
                Some(_) => {}
                None => std::thread::yield_now(),
            }
        }
        assert!(frames >= 30, "about 15 a second: {frames}");
        eprintln!("share-pointer-proof: {frames} frames went out with the pointer shown");
        picture::choose_cursor(Some(false));
        assert!(!picture::cursor_shown(), "the share asked for no pointer");
        eprintln!("share-pointer-proof: a share that asks for none turns it off");
        picture::choose_cursor(None);
        video.stop();
    }

    #[test]
    fn a_resume_starts_no_new_thread_and_hang_up_ends_them_all() {
        let mut video = Video::new(Arc::default());
        // Nothing wanted: no thread at all.
        video.want(Wants::default());
        assert!(video.sender.is_none() && video.watchers.is_empty());
        video.watch();
        let first = video
            .watchers
            .first()
            .and_then(Option::as_ref)
            .map(|watcher| Arc::as_ptr(&watcher.inbox));
        // What a reconnect does.
        video.reset();
        video.watch();
        assert_eq!(
            video
                .watchers
                .first()
                .and_then(Option::as_ref)
                .map(|watcher| Arc::as_ptr(&watcher.inbox)),
            first,
            "the same thread"
        );
        let done = video
            .watchers
            .first()
            .and_then(Option::as_ref)
            .map(|watcher| Arc::clone(&watcher.inbox))
            .unwrap();
        video.stop();
        assert!(lock(&done.queue).stop);
        assert_eq!(
            Arc::strong_count(&done),
            1,
            "the thread let go of it: it ended"
        );
    }

    #[test]
    fn watch_budget_caps_large_and_small_streams_and_names_refused_sources() {
        let src = |user: &str, kind, size| WatchSource { user_id: user.into(), kind, size };
        let wanted = vec![
            src("ada", PictureKind::Share, WatchSize::Large),
            src("bea", PictureKind::Share, WatchSize::Large),
            src("ada", PictureKind::Camera, WatchSize::Small),
            src("bea", PictureKind::Camera, WatchSize::Small),
            src("cy", PictureKind::Camera, WatchSize::Small),
            src("dev", PictureKind::Camera, WatchSize::Small),
            src("eli", PictureKind::Camera, WatchSize::Small),
            // Duplicate ignored rather than refused.
            src("ada", PictureKind::Camera, WatchSize::Small),
        ];
        // Desktop: 1 large + 4 small = 5 accepted, 2 refused (2nd large + 5th small).
        let (accepted, refused) = apply_watch_budget(&wanted, 1, 4);
        assert_eq!(accepted.len(), 5);
        assert_eq!(refused, vec![("bea".into(), PictureKind::Share), ("eli".into(), PictureKind::Camera)]);
        // Phone: 1 large + 2 small = 3 accepted, 4 refused.
        let (accepted_phone, refused_phone) = apply_watch_budget(&wanted, 1, 2);
        assert_eq!(accepted_phone.len(), 3);
        assert_eq!(refused_phone.len(), 4);
    }

    #[test]
    fn multi_slot_decoders_reset_and_clear_independently() {
        let mut video = Video::new(Arc::default());
        video.watch_slot(0, false);
        video.watch_slot(1, true);
        assert_eq!(video.watchers.len(), 2);
        video.reset_slot(1);
        let slot0 = lock(&video.watchers[0].as_ref().unwrap().inbox.queue).frames.len();
        assert_eq!(slot0, 0);
        video.clear_slot(1, "bea".into(), PictureKind::Camera);
        video.stop();
    }
}
