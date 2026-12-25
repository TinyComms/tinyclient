//! Desktop capture and H.264. Hardware codecs are tried first, with Cisco's
//! runtime-loaded OpenH264 as the fallback.

use super::*;
use crate::{h264, rt, video::Track};
use crate::platform::VideoFrame;
use crate::reel::{into_ring, Raw};
#[cfg(any(target_os = "macos", all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64"))))]
use crate::platform::EncoderConfig as PlatformEncoderConfig;
#[cfg(target_os = "macos")]
use crate::platform::H264Encoder;
#[cfg(any(target_os = "macos", all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64"))))]
use crate::platform::H264Decoder;
#[cfg(windows)]
use crate::mf_encoder;
use openh264::decoder::{Decoder, DecoderConfig};
use openh264::encoder::{BitRate, Complexity, Encoder, EncoderConfig, FrameRate, FrameType, Level, Profile, RateControlMode, UsageType};
use openh264::formats::YUVSource;
use openh264::{OpenH264API, Timestamp};
use openh264_sys2::{SBitrateInfo, ENCODER_OPTION_BITRATE, ENCODER_OPTION_FRAME_RATE, SPATIAL_LAYER_ALL};
use std::io::Read;
use std::path::Path;
use protocol::CameraSource;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};


impl YUVSource for Planes {
    fn dimensions(&self) -> (usize, usize) {
        (self.width, self.height)
    }

    fn strides(&self) -> (usize, usize, usize) {
        (self.width, self.width / 2, self.width / 2)
    }

    fn y(&self) -> &[u8] {
        &self.y
    }

    fn u(&self) -> &[u8] {
        &self.u
    }

    fn v(&self) -> &[u8] {
        &self.v
    }
}

struct Coded {
    backend: Backend,
    width: u32,
    height: u32,
    /// What the track asked at open: used to detect quality/FPS changes and for mid-share failover.
    bps: u32,
    fps: f32,
    screen: bool,
    /// The software encoder on its way after the hardware failed mid-share: loaded and
    /// opened on a thread of its own, and only looked for here.
    takeover: Option<Takeover>,
}

/// OpenH264 taking a track over from hardware that failed mid-share. The load is a
/// worker's whole job: the binary's file, the download when it is not on the disk yet,
/// the wait for it, and the encoder's open. The capture thread only looks at the channel,
/// which never waits, so no frame touches the disk or the network for the swap.
struct Takeover(Receiver<Result<Backend, String>>);

/// How long the takeover's worker waits for the download before it gives the track up.
const TAKEOVER_WAIT: Duration = Duration::from_secs(30);

impl Takeover {
    /// Starts the worker and returns at once. `open` runs there, again while its answer is
    /// [`CODEC_LATER`], and never on the thread that asked.
    fn begin(mut open: impl FnMut() -> Result<Backend, String> + Send + 'static) -> Result<Takeover, String> {
        let (found, arrival) = channel();
        std::thread::Builder::new()
            .name("openh264-takeover".into())
            .spawn(move || {
                let began = Instant::now();
                let opened = loop {
                    match open() {
                        Err(words) if words == CODEC_LATER && began.elapsed() < TAKEOVER_WAIT => std::thread::sleep(Duration::from_millis(50)),
                        Err(words) if words == CODEC_LATER => break Err(DOWNLOAD_FAILED.to_owned()),
                        answer => break answer,
                    }
                };
                // The track may have ended while this loaded; then nobody is asking.
                let _ = found.send(opened);
            })
            .map_err(|err| format!("OpenH264 could not be started to take over from the hardware encoder: {err}"))?;
        Ok(Takeover(arrival))
    }

    /// What has arrived, without waiting: nothing while it loads, then the encoder, or
    /// why it will not come.
    fn look(&self) -> Option<Result<Backend, String>> {
        match self.0.try_recv() {
            Ok(answer) => Some(answer),
            Err(std::sync::mpsc::TryRecvError::Empty) => None,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => Some(Err("OpenH264 could not take over from the hardware encoder.".to_owned())),
        }
    }
}

/// One of the two encoders behind [`Coded`]: the machine's own hardware, or Cisco's
/// OpenH264 when that could not be set up.
enum Backend {
    /// Windows Media Foundation's hardware encoders (NVIDIA, Intel, AMD), which take no
    /// download and hardly any CPU.
    #[cfg(windows)]
    MediaFoundation(mf_encoder::Beside),
    #[cfg(target_os = "macos")]
    VideoToolbox(crate::vt_codec::Encoder),
    #[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))]
    Ffmpeg(crate::ffmpeg_codec::Encoder),
    /// The downloaded Cisco binary. It sets up on its first frame, and takes no options
    /// before that.
    OpenH264 { encoder: Encoder, begun: bool, bps: u32, fps: f32 },
    OpeningOpenH264 { bps: u32, fps: f32, screen: bool },
}

impl Backend {
    fn name(&self) -> &'static str {
        match self {
            #[cfg(windows)]
            Self::MediaFoundation(_) => "Media Foundation",
            #[cfg(target_os = "macos")]
            Self::VideoToolbox(_) => "VideoToolbox",
            #[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))]
            Self::Ffmpeg(encoder) => encoder.name(),
            Self::OpenH264 { .. } | Self::OpeningOpenH264 { .. } => "OpenH264",
        }
    }

    fn hardware(width: u32, height: u32, bps: u32, fps: f32, screen: bool) -> Result<Self, String> {
        if software_only() {
            return Err("Hardware H.264 is disabled for this lab run.".into());
        }
        #[cfg(windows)]
        {
            let available = mf_encoder::available();
            if mf_encoder::choose(&available) != mf_encoder::Choice::MediaFoundation {
                return Err(available.unwrap_err());
            }
            mf_encoder::Beside::open(width, height, bps, fps, screen).map(Self::MediaFoundation)
        }
        #[cfg(any(target_os = "macos", all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64"))))]
        {
            let config = PlatformEncoderConfig { width, height, bitrate_bps: bps, fps: fps.round().max(1.) as u32, screen };
            #[cfg(target_os = "macos")]
            return crate::vt_codec::Encoder::new(config).map(Self::VideoToolbox);
            #[cfg(target_os = "linux")]
            return crate::ffmpeg_codec::Encoder::open(config).map(Self::Ffmpeg);
        }
        #[cfg(not(any(windows, target_os = "macos", all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))))]
        {
            let _ = (width, height, bps, fps, screen);
            Err("No hardware H.264 encoder for this desktop.".into())
        }
    }

    /// The OpenH264 fallback, opened the way it always was: `bps` is also the most this
    /// encoder ever spends: [`Backend::encode`] only tunes under it, and so is `fps`. A
    /// share's encoder is level 5.1, which holds 1440p at 60, and spreads its work over
    /// threads: one thread could not encode 1080p inside a frame at 60. The size itself is
    /// the first frame's, not the opener's.
    fn open_h264(bps: u32, fps: f32, screen: bool) -> Result<Backend, String> {
        let api = load_api()?;
        let threads = if screen {
            std::thread::available_parallelism().map_or(1, |n| n.get()).clamp(1, 8) as u16
        } else if fps > 15. {
            std::thread::available_parallelism().map_or(1, |n| n.get()).clamp(1, 4) as u16
        } else {
            1
        };
        let config = EncoderConfig::new()
            .bitrate(BitRate::from_bps(bps))
            .rate_control_mode(RateControlMode::Bitrate)
            .max_frame_rate(FrameRate::from_hz(fps))
            .usage_type(if screen { UsageType::ScreenContentRealTime } else { UsageType::CameraVideoRealTime })
            .profile(Profile::Baseline)
            .level(if screen { Level::Level_5_1 } else { Level::Level_3_1 })
            // Above 30 a share trades some compression for the time: at medium complexity
            // eight threads took 14 ms on a 1080p frame, inside a frame at 30 but not at 60.
            .complexity(if screen && fps > 30. { Complexity::Low } else { Complexity::Medium })
            .num_threads(threads);
        let encoder = Encoder::with_api_config(api, config).map_err(|err| err.to_string())?;
        Ok(Backend::OpenH264 { encoder, begun: false, bps, fps })
    }

    /// One frame in, one out. The rate and frame rate asked for, if they moved and the
    /// encoder can take them. A keyframe is asked for when `ask` says so: with the
    /// hardware, ahead of the frame, through the codec properties; with OpenH264, on the
    /// encoder it holds.
    fn encode(&mut self, planes: &Arc<Planes>, ask: &Ask) -> Result<Encoded, String> {
        match self {
            Self::OpeningOpenH264 { bps, fps, screen } => {
                *self = Self::open_h264(*bps, *fps, *screen)?;
                self.encode(planes, ask)
            }
            #[cfg(windows)]
            Backend::MediaFoundation(encoder) => encoder.encode(planes, ask),
            #[cfg(target_os = "macos")]
            Backend::VideoToolbox(encoder) => {
                encoder.tune(ask.bps, ask.fps.round() as u32)?;
                let bytes = encoder.encode(&super::convert::nv12(planes), ask.key)?;
                Ok(Encoded { key: h264::is_key(&bytes), bytes, at: None })
            }
            #[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))]
            Backend::Ffmpeg(encoder) => {
                let bytes = encoder.encode(&super::convert::nv12(planes), ask.key, ask.bps, ask.fps.round() as u32)?;
                Ok(Encoded { key: h264::is_key(&bytes), bytes, at: None })
            }
            Backend::OpenH264 { encoder, begun, bps, fps } => {
                if *begun {
                    if ask.bps != *bps && ask.bps > 0 {
                        let mut info = SBitrateInfo { iLayer: SPATIAL_LAYER_ALL, iBitrate: ask.bps as i32 };
                        // SAFETY: OpenH264 reads this option as an `SBitrateInfo`, which outlives the call,
                        // and copies it. The encoder set up on its first frame.
                        let refused = unsafe { encoder.raw_api().set_option(ENCODER_OPTION_BITRATE, (&raw mut info).cast()) };
                        if refused == 0 {
                            *bps = ask.bps;
                        } else {
                            tracing::warn!("mediad: the encoder refused a bitrate of {}: {refused}", ask.bps);
                        }
                    }
                    if ask.fps != *fps && ask.fps > 0. {
                        let mut rate = ask.fps;
                        // SAFETY: as above, with a float, which is what this option is read as.
                        let refused = unsafe { encoder.raw_api().set_option(ENCODER_OPTION_FRAME_RATE, (&raw mut rate).cast()) };
                        if refused == 0 {
                            *fps = ask.fps;
                        }
                    }
                }
                if ask.key && *begun {
                    encoder.force_intra_frame();
                }
                let stamp = Timestamp::from_millis(ask.at.as_millis() as u64);
                let encoded = encoder.encode_at(&**planes, stamp).map_err(|err| err.to_string())?;
                let key = matches!(encoded.frame_type(), FrameType::IDR | FrameType::I);
                let bytes = encoded.to_vec();
                *begun = true;
                Ok(Encoded { bytes, key, at: None })
            }
        }
    }
}

impl Coded {
    fn open(width: u32, height: u32, bps: u32, fps: f32, screen: bool) -> Result<Coded, String> {
        let backend = settle(Backend::hardware(width, height, bps, fps, screen), || Ok(Backend::OpeningOpenH264 { bps, fps, screen }))?;
        Ok(Coded::with(backend, width, height, bps, fps, screen))
    }

    fn with(backend: Backend, width: u32, height: u32, bps: u32, fps: f32, screen: bool) -> Coded {
        Coded { backend, width, height, bps, fps, screen, takeover: None }
    }

    fn encode(&mut self, planes: &Arc<Planes>, ask: &Ask) -> Result<Encoded, String> {
        let (bps, fps, screen) = (self.bps, self.fps, self.screen);
        self.encode_or(planes, ask, move || Backend::open_h264(bps, fps, screen))
    }

    /// One frame through the track's encoder. The hardware failing mid-share does not end
    /// the share: its first error hands the track to OpenH264, and `software` is how that
    /// is opened. Opening it can mean loading Cisco's binary and, on a machine that never
    /// fetched it, downloading it, so `software` never runs here, on the capture thread:
    /// it is handed to a [`Takeover`] worker once, and every frame until its encoder
    /// arrives is skipped without asking the failed hardware again. The frame that finds
    /// the encoder swaps it in and is forced to a keyframe. A software encoder that cannot
    /// come fails the track in its own words, as it does when a share starts.
    fn encode_or(&mut self, planes: &Arc<Planes>, ask: &Ask, software: impl FnMut() -> Result<Backend, String> + Send + 'static) -> Result<Encoded, String> {
        if self.takeover.is_none() {
            if matches!(self.backend, Backend::OpenH264 { .. } | Backend::OpeningOpenH264 { .. }) {
                return self.backend.encode(planes, ask);
            }
            match self.backend.encode(planes, ask) {
                Ok(encoded) => return Ok(encoded),
                Err(why) => {
                    // Said once: the frames after this one find the takeover, not the hardware.
                    tracing::warn!(backend = self.backend.name(), %why, "hardware encoder failed; OpenH264 takes over with a keyframe");
                    self.takeover = Some(Takeover::begin(software)?);
                    self.backend = Backend::OpeningOpenH264 { bps: self.bps, fps: self.fps, screen: self.screen };
                }
            }
        }
        let Some(takeover) = &self.takeover else {
            return Ok(Encoded::default());
        };
        match takeover.look() {
            None => Ok(Encoded::default()),
            Some(Ok(fresh)) => {
                self.backend = fresh;
                self.takeover = None;
                // The fresh encoder's first frame is a keyframe of its own; the ask is
                // forced besides, so one that was due is not lost to the swap.
                let forced = Ask { key: true, ..*ask };
                self.backend.encode(planes, &forced)
            }
            Some(Err(why)) => Err(why),
        }
    }
}

/// The encoder the hardware gave, else the software one, with the refusal's words said in
/// the log. The one place an open of the hardware becomes the fallback, whatever the
/// refusal was: no encoder, a refused type, or a driver that would put a profile other
/// than the baseline on the wire.
fn settle(first: Result<Backend, String>, software: impl FnOnce() -> Result<Backend, String>) -> Result<Backend, String> {
    match first {
        Ok(encoder) => Ok(encoder),
        Err(why) => {
            tracing::debug!(%why, "hardware encoder could not be set up; using OpenH264");
            software()
        }
    }
}

fn software_only() -> bool {
    crate::out::var_os("TINYCLIENT_DIR").is_some()
        && crate::out::var("TINYCLIENT_MEDIAD_VIDEO_CODEC").as_deref() == Some("software")
}

pub(super) fn hardware_encoder_available() -> bool {
    if software_only() {
        return false;
    }
    #[cfg(windows)]
    { mf_encoder::available().is_ok() }
    #[cfg(not(windows))]
    {
        // Try the actual HD camera configuration. Do it off the call tick the first time
        // a capture worker starts. Until then Auto can start at its software-safe profile.
        static PROBE: OnceLock<Option<std::thread::JoinHandle<()>>> = OnceLock::new();
        static AVAILABLE: AtomicBool = AtomicBool::new(false);
        PROBE.get_or_init(|| std::thread::Builder::new().name("mediad-h264-probe".into()).spawn(|| {
            AVAILABLE.store(Backend::hardware(CAMERA_HD.0, CAMERA_HD.1, CAMERA_HD_BPS, CAMERA_HD_FPS as f32, false).is_ok(), Ordering::Release);
        }).ok());
        AVAILABLE.load(Ordering::Acquire)
    }
}

/// The encoder for one track at this size, bitrate, and frame rate: the one it has, or a new
/// one, which starts with a keyframe.
fn coded(slot: &mut Option<Coded>, width: u32, height: u32, nominal: u32, fps: f32, screen: bool) -> Result<&mut Coded, String> {
    if !slot.as_ref().is_some_and(|coded| coded.width == width && coded.height == height && coded.bps == nominal && (coded.fps - fps).abs() < 0.5) {
        *slot = Some(Coded::open(width, height, nominal, fps, screen)?);
    }
    slot.as_mut().ok_or_else(|| "No encoder.".to_owned())
}

/// The encoders and the capture of what a call sends. Built on the first picture, not at join.
#[derive(Default)]
pub struct Outgoing {
    share: Option<Coded>,
    high: Option<Coded>,
    low: Option<Coded>,
    camera: Camera,
    cost: Cost,
    camera_cost: GrabCost,
    /// Time spent blocked inside `camera.frame()` waiting for the webcam hardware on the last
    /// capture round, so the frame scheduler does not mistake hardware cadence for encoder lag.
    camera_wait: Duration,
    /// My own camera, painted for me.
    selfie: Selfie,
    /// My own share, painted for me. Apart from the camera's: both can be on at once.
    screen_selfie: Selfie,
}

enum SelfieJob {
    Paint { grabbed: Rgba, mirror: bool, generation: u64, epoch: u64 },
    Forget(Sender<()>),
    #[cfg(test)]
    Flush(Sender<()>),
}

struct SelfieWorker {
    jobs: Option<Sender<SelfieJob>>,
    done: Receiver<(u64, Painted)>,
    busy: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl Drop for SelfieWorker {
    fn drop(&mut self) {
        self.jobs.take();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// One of my own pictures shrunk and written as a JPEG on a background worker thread, so local
/// preview stays smooth (up to 60 fps) without ever stalling capture or H.264 encoding.
#[derive(Default)]
struct Selfie {
    worker: Option<SelfieWorker>,
    at: Option<Instant>,
    generation: u64,
    epoch: u64,
    painted: Option<Painted>,
}

impl Selfie {
    fn start(&mut self) -> Option<&mut SelfieWorker> {
        if self.worker.is_none() {
            let (jobs_tx, jobs_rx) = channel::<SelfieJob>();
            let (done_tx, done_rx) = channel::<(u64, Painted)>();
            let busy = Arc::new(AtomicBool::new(false));
            let busy_worker = busy.clone();
            let handle = std::thread::Builder::new()
                .name("mediad-selfie".into())
                .spawn(move || {
                    rt::worker_thread();
                    let mut canvas = Canvas::default();
                    for job in jobs_rx {
                        match job {
                            SelfieJob::Paint { grabbed, mirror, generation, epoch } => {
                                let (width, height) = fit(grabbed.width, grabbed.height, super::SELF_VIEW.0, super::SELF_VIEW.1);
                                let mut rgb = super::screens::shrink_smooth(&grabbed, width, height);
                                if mirror {
                                    super::mirror_rgb_horizontal(&mut rgb, width, height);
                                }
                                if let Some(painted) = canvas.paint(&rgb, width, height, generation) {
                                    let _ = done_tx.send((epoch, painted));
                                }
                                busy_worker.store(false, Ordering::Release);
                            }
                            SelfieJob::Forget(ack) => {
                                canvas.forget();
                                let _ = ack.send(());
                            }
                            #[cfg(test)]
                            SelfieJob::Flush(ack) => {
                                let _ = ack.send(());
                            }
                        }
                    }
                    canvas.forget();
                })
                .ok()?;
            self.worker = Some(SelfieWorker {
                jobs: Some(jobs_tx),
                done: done_rx,
                busy,
                handle: Some(handle),
            });
        }
        self.worker.as_mut()
    }

    /// Paints this grab of my share, unless one was painted less than
    /// [`super::SHARE_VIEW_EVERY`] ago.
    fn shoot(&mut self, grabbed: Rgba) {
        if self.at.is_some_and(|at| at.elapsed() < super::SHARE_VIEW_EVERY) {
            return super::done_with(grabbed.pixels);
        }
        self.shoot_mirrored(grabbed, false, Instant::now());
    }

    /// Paints this grab, unless the last was painted less than [`super::SELF_VIEW_EVERY`] ago or
    /// the worker is still finishing the previous JPEG. Mirrored for the local camera self-view.
    fn shoot_mirrored(&mut self, grabbed: Rgba, mirror: bool, now: Instant) {
        if self.at.is_some_and(|at| now.saturating_duration_since(at) < super::SELF_VIEW_EVERY) {
            return;
        }
        let Some(worker) = self.start() else {
            return;
        };
        if worker.busy.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire).is_err() {
            return;
        }
        self.at = Some(now);
        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;
        let epoch = self.epoch;
        if let Some(worker) = self.worker.as_ref() {
            let sent = worker
                .jobs
                .as_ref()
                .is_some_and(|tx| tx.send(SelfieJob::Paint { grabbed, mirror, generation, epoch }).is_ok());
            if !sent {
                worker.busy.store(false, Ordering::Release);
            }
        }
    }

    /// The last picture painted and not yet taken.
    fn take(&mut self) -> Option<Painted> {
        if let Some(worker) = &self.worker {
            for (epoch, painted) in worker.done.try_iter() {
                if epoch == self.epoch {
                    self.painted = Some(painted);
                }
            }
        }
        self.painted.take()
    }

    /// The picture's file goes, and the next shot is due at once.
    fn forget(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
        self.painted = None;
        self.at = None;
        if let Some(worker) = &self.worker {
            if let Some(tx) = &worker.jobs {
                let (ack_tx, ack_rx) = channel();
                if tx.send(SelfieJob::Forget(ack_tx)).is_ok() {
                    let _ = ack_rx.recv();
                }
            }
            for _ in worker.done.try_iter() {}
        }
    }

    #[cfg(test)]
    fn flush(&mut self) {
        if let Some(worker) = &self.worker {
            if let Some(tx) = &worker.jobs {
                let (ack_tx, ack_rx) = channel();
                if tx.send(SelfieJob::Flush(ack_tx)).is_ok() {
                    let _ = ack_rx.recv();
                }
            }
        }
    }
}

/// What a camera frame costs to read, in the log once a second or so, with the rate the camera
/// gave them at: `camera.frame()` waits for the next one, so its time is the camera's period.
#[derive(Default)]
struct GrabCost {
    frames: u32,
    waited: Duration,
    since: Option<Instant>,
}

impl GrabCost {
    fn note(&mut self, waited: Duration, size: (u32, u32)) {
        self.frames += 1;
        self.waited += waited;
        let now = Instant::now();
        let since = *self.since.get_or_insert(now);
        if now - since >= Duration::from_secs(1) {
            let seconds = (now - since).as_secs_f32();
            tracing::debug!(frames = self.frames, fps = self.frames as f32 / seconds, wait_ms = self.waited.as_secs_f32() * 1000. / self.frames as f32, ?size, "camera frames");
            *self = GrabCost { since: Some(now), ..GrabCost::default() };
        }
    }
}

/// What a share frame costs, in the log once a second or so: where the time goes when the rate
/// cannot be kept.
#[derive(Default)]
struct Cost {
    frames: u32,
    capture: Duration,
    convert: Duration,
    encode: Duration,
    since: Option<Instant>,
}

impl Cost {
    fn note(&mut self, began: Instant, captured: Instant, converted: Instant, encoded: Instant, grabbed: (u32, u32), sent: (u32, u32)) {
        self.frames += 1;
        self.capture += captured - began;
        self.convert += converted - captured;
        self.encode += encoded - converted;
        let since = *self.since.get_or_insert(began);
        if encoded - since >= Duration::from_secs(1) {
            let each = |total: Duration| total.as_secs_f32() * 1000. / self.frames as f32;
            tracing::debug!(
                frames = self.frames,
                capture_ms = each(self.capture),
                convert_ms = each(self.convert),
                encode_ms = each(self.encode),
                grabbed = ?grabbed,
                sent = ?sent,
                "share frame cost"
            );
            *self = Cost { since: Some(encoded), ..Cost::default() };
        }
    }
}

impl Outgoing {
    /// One share frame, or why the screen could not be read.
    pub fn share(&mut self, ask: Ask) -> Result<Encoded, String> {
        let quality = super::share_quality();
        let began = Instant::now();
        let grabbed = match capture_screen() {
            Ok(grabbed) => grabbed,
            #[cfg(windows)]
            Err(words) if words == super::screens::WINDOW_MINIMIZED => return Ok(Encoded::default()),
            Err(words) => return Err(words),
        };
        let captured = Instant::now();
        let (width, height) = fit(grabbed.width, grabbed.height, quality.max.0, quality.max.1);
        let planes = Arc::new(i420(&grabbed.pixels, grabbed.width, grabbed.height, width, height, grabbed.bgra));
        let converted = Instant::now();
        let grabbed_size = (grabbed.width, grabbed.height);
        self.screen_selfie.shoot(grabbed);
        let target_fps = super::share_fps();
        let encoder = coded(&mut self.share, width, height, quality.bps, target_fps as f32, true)?;
        let encoded = encoder.encode(&planes, &ask);
        super::set_outbound_info(width, height, target_fps, encoder.backend.name());
        self.cost.note(began, captured, converted, Instant::now(), grabbed_size, (width, height));
        encoded
    }

    /// My own camera as painted for me since last asked: a few times a second, the camera's
    /// grab shrunk and written as a JPEG.
    pub fn self_view(&mut self) -> Option<Painted> {
        self.selfie.take()
    }

    /// My own share as painted for me since last asked, on the same terms as [`Outgoing::self_view`].
    pub fn share_view(&mut self) -> Option<Painted> {
        self.screen_selfie.take()
    }

    /// Time spent waiting for the webcam hardware on the last capture round.
    pub fn take_camera_wait(&mut self) -> Duration {
        std::mem::take(&mut self.camera_wait)
    }

    /// The camera's two layers, high then low, or why the camera could not be read. A layer with
    /// no `Ask` is stopped: nothing is spent on it and it comes back empty.
    pub fn camera(&mut self, high: Option<Ask>, low: Option<Ask>) -> Result<(Encoded, Encoded), String> {
        let began = Instant::now();
        let mut grabbed = self.camera.frame()?;
        let waited = began.elapsed();
        self.camera_wait = waited;
        self.camera_cost.note(waited, (grabbed.width, grabbed.height));
        if super::camera_blur() {
            super::apply_background_blur(&mut grabbed);
        }
        let profile = super::camera_profile();
        let layer = |slot: &mut Option<Coded>, ask: Option<Ask>, most: (u32, u32), nominal: u32, fps: f32| match ask {
            Some(ask) => {
                let (width, height) = fit(grabbed.width, grabbed.height, most.0, most.1);
                let planes = Arc::new(i420(&grabbed.pixels, grabbed.width, grabbed.height, width, height, grabbed.bgra));
                coded(slot, width, height, nominal, fps, false)?.encode(&planes, &ask)
            }
            None => Ok(Encoded::default()),
        };
        let low_profile = profile.low_layer();
        let high = layer(&mut self.high, high, profile.max, profile.bps, profile.fps as f32);
        let low = if high.is_ok() { layer(&mut self.low, low, low_profile.max, low_profile.bps, low_profile.fps as f32) } else { Ok(Encoded::default()) };
        // Last, so the grab is given away and not copied, and whether or not it could be encoded.
        self.selfie.shoot_mirrored(grabbed, super::camera_mirror(), Instant::now());
        Ok((high?, low?))
    }

    /// Whether an encoder works beside this thread, and hands its frames over in its own time.
    pub(crate) fn owes(&self) -> bool {
        [&self.share, &self.high, &self.low].into_iter().flatten().any(|coded| match &coded.backend {
            #[cfg(windows)]
            Backend::MediaFoundation(_) => true,
            _ => false,
        })
    }

    /// The next frame such an encoder has out, if any.
    pub(crate) fn next_out(&mut self, track: Track) -> Option<Encoded> {
        let slot = match track {
            Track::Share => &mut self.share,
            Track::High => &mut self.high,
            Track::Low => &mut self.low,
        };
        match &mut slot.as_mut()?.backend {
            #[cfg(windows)]
            Backend::MediaFoundation(encoder) => encoder.next_out(),
            _ => None,
        }
    }

    pub(crate) fn backend_name(&self, track: Track) -> Option<&'static str> {
        let slot = match track {
            Track::Share => &self.share,
            Track::High => &self.high,
            Track::Low => &self.low,
        };
        slot.as_ref().map(|coded| coded.backend.name())
    }

    pub fn close_camera(&mut self) {
        self.high = None;
        self.low = None;
        self.camera.close();
        self.selfie.forget();
    }

    /// The share is off. Drop the encoder, release Desktop Duplication, and on Linux close the portal session.
    pub fn close_share(&mut self) {
        self.share = None;
        self.screen_selfie.forget();
        super::clear_outbound_info();
        super::screens::close_capture();
        #[cfg(all(target_os = "linux", not(target_env = "ohos")))]
        super::portal::stop_screen();
        #[cfg(all(target_os = "linux", not(target_env = "ohos")))]
        super::x11::stop();
        #[cfg(target_os = "macos")]
        super::mac_screen::stop();
    }
}

enum HardwareDecoder {
    #[cfg(test)]
    Refuses,
    #[cfg(windows)]
    MediaFoundation(crate::mf_decoder::Decoder),
    #[cfg(target_os = "macos")]
    VideoToolbox(crate::vt_codec::Decoder),
    #[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))]
    Ffmpeg(crate::ffmpeg_codec::Decoder),
}

impl HardwareDecoder {
    fn open() -> Result<Self, String> {
        if software_only() {
            return Err("Hardware H.264 is disabled for this lab run.".into());
        }
        #[cfg(windows)]
        return crate::mf_decoder::Decoder::open().map(Self::MediaFoundation);
        #[cfg(target_os = "macos")]
        return crate::vt_codec::Decoder::new().map(Self::VideoToolbox);
        #[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))]
        return crate::ffmpeg_codec::Decoder::open().map(Self::Ffmpeg);
        #[cfg(not(any(windows, target_os = "macos", all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))))]
        Err("No hardware H.264 decoder for this desktop.".into())
    }

    fn name(&self) -> &'static str {
        match *self {
            #[cfg(test)]
            Self::Refuses => "test hardware decoder",
            #[cfg(windows)]
            Self::MediaFoundation(_) => "Media Foundation (D3D11)",
            #[cfg(target_os = "macos")]
            Self::VideoToolbox(_) => "VideoToolbox",
            #[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))]
            Self::Ffmpeg(ref decoder) => decoder.name(),
        }
    }

    /// The picture has no pixels to rely on unless `read`.
    fn decode(&mut self, annex_b: &[u8], read: bool) -> Result<Option<VideoFrame>, String> {
        #[cfg(not(windows))]
        let _ = read;
        match *self {
            #[cfg(test)]
            Self::Refuses => Err("test device stopped responding".into()),
            #[cfg(windows)]
            Self::MediaFoundation(ref mut decoder) => decoder.decode(annex_b, read),
            #[cfg(target_os = "macos")]
            Self::VideoToolbox(ref mut decoder) => decoder.decode(annex_b),
            #[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))]
            Self::Ffmpeg(ref mut decoder) => decoder.decode(annex_b),
        }
    }
}

/// The decoder and painters for one receive worker. Once hardware fails, it is retired
/// for that worker, even across stream resets. Software starts with a fresh IDR.
#[derive(Default)]
pub struct Incoming {
    decoder: Option<Decoder>,
    hardware: Option<HardwareDecoder>,
    vp8: Option<crate::vp8::Vp8Decoder>,
    av1: Option<crate::av1::Av1Decoder>,
    software_only: bool,
    waiting_for_key: bool,
    pending: u8,
    sps: Vec<u8>,
    pps: Vec<u8>,
    last_backend: Option<&'static str>,
    painters: Painters,
}

impl Incoming {
    /// Drops a decoder whose sender changed, so the next frame starts from a keyframe.
    pub fn reset(&mut self) {
        self.decoder = None;
        // Opening one takes 300 ms and more, in which a share stands still.
        #[cfg(windows)]
        if let Some(HardwareDecoder::MediaFoundation(ref mut decoder)) = self.hardware {
            decoder.flush();
        }
        #[cfg(not(windows))]
        {
            self.hardware = None;
        }
        self.vp8 = None;
        self.av1 = None;
        self.waiting_for_key = true;
        self.pending = 0;
        self.sps.clear();
        self.pps.clear();
        self.last_backend = None;
    }

    pub(crate) fn backend_name(&self) -> Option<&'static str> {
        self.last_backend
    }

    /// Decode every access unit (`H264`, `Vp8`, or `Av1`) so the decoder's reference frames stay
    /// current. The colours are the painter's work, so this thread only decodes.
    #[allow(clippy::result_unit_err)]
    pub fn decode(&mut self, codec: crate::video::VideoCodec, data: &[u8], paint: Option<Tag>) -> Result<(), ()> {
        self.last_backend = None;
        match codec {
            crate::video::VideoCodec::H264 => self.decode_h264(data, paint),
            crate::video::VideoCodec::Vp8 => {
                let decoder = self.vp8.get_or_insert_with(crate::vp8::Vp8Decoder::new);
                let Some(planes) = decoder.decode(data)? else {
                    return Ok(());
                };
                self.last_backend = Some("VP8");
                if let Some(tag) = paint {
                    self.painters.paint(Raw::Planes(planes), tag);
                }
                Ok(())
            }
            crate::video::VideoCodec::Av1 => {
                if self.av1.is_none() {
                    self.av1 = crate::av1::Av1Decoder::new().ok();
                }
                let decoder = self.av1.as_mut().ok_or(())?;
                let Some(planes) = decoder.decode(data)? else {
                    return Ok(());
                };
                self.last_backend = Some("AV1");
                if let Some(tag) = paint {
                    self.painters.paint(Raw::Planes(planes), tag);
                }
                Ok(())
            }
        }
    }

    #[allow(clippy::result_unit_err)]
    fn decode_h264(&mut self, annex_b: &[u8], paint: Option<Tag>) -> Result<(), ()> {
        let (mut idr, mut has_sps, mut has_pps) = (false, false, false);
        for unit in h264::split(annex_b) {
            match unit[0] & 31 {
                5 => idr = true,
                7 => {
                    has_sps = true;
                    self.sps = unit.to_vec();
                }
                8 => {
                    has_pps = true;
                    self.pps = unit.to_vec();
                }
                _ => {}
            }
        }

        if self.hardware.is_none() && self.decoder.is_none() && !self.software_only {
            match HardwareDecoder::open() {
                Ok(hardware) => self.hardware = Some(hardware),
                Err(why) => {
                    tracing::debug!(%why, "hardware decoder could not be set up; using OpenH264");
                    self.software_only = true;
                }
            }
            self.waiting_for_key = true;
        }
        let mut headers = Vec::new();
        if idr && !(has_sps && has_pps) && !self.sps.is_empty() && !self.pps.is_empty() {
            for set in [&self.sps, &self.pps] {
                headers.extend_from_slice(&[0, 0, 0, 1]);
                headers.extend_from_slice(set);
            }
            headers.extend_from_slice(annex_b);
        }
        let access_unit = if headers.is_empty() { annex_b } else { &headers };
        if let Some(hardware) = &mut self.hardware {
            if self.waiting_for_key && !idr {
                return Ok(());
            }
            self.waiting_for_key = false;
            let result = match hardware.decode(access_unit, paint.is_some()) {
                Ok(Some(frame)) => {
                    self.pending = 0;
                    self.last_backend = Some(hardware.name());
                    if let Some(tag) = paint {
                        self.painters.paint(Raw::Frame(frame), tag);
                    }
                    return Ok(());
                }
                Ok(None) if self.pending < 32 => {
                    self.pending += 1;
                    return Ok(());
                }
                Ok(None) => "no frames produced after 32 access units".into(),
                Err(why) => why,
            };
            tracing::warn!(backend = hardware.name(), why = %result, "hardware decoder failed; switching to OpenH264");
            self.hardware = None;
            self.software_only = true;
            self.waiting_for_key = true;
        }
        if self.waiting_for_key && !idr {
            return Err(()); // Request a keyframe through the existing receive worker.
        }
        if self.decoder.is_none() {
            let api = load_api().map_err(|_| ())?;
            self.decoder = Decoder::with_api_config(api, DecoderConfig::new()).ok();
        }
        let decoder = self.decoder.as_mut().ok_or(())?;
        let Some(decoded) = decoder.decode(access_unit).map_err(|_| ())? else {
            return if self.waiting_for_key { Err(()) } else { Ok(()) };
        };
        self.waiting_for_key = false;
        self.last_backend = Some("OpenH264");
        if let Some(tag) = paint {
            let (width, height) = decoded.dimensions();
            let raw = Raw::Planar { width, height, y: decoded.y().to_vec(), u: decoded.u().to_vec(), v: decoded.v().to_vec(), strides: decoded.strides() };
            self.painters.paint(raw, tag);
        }
        Ok(())
    }

    /// The pictures painted since this was last asked.
    pub fn painted(&mut self) -> Vec<(Tag, Painted)> {
        self.painters.painted()
    }

    /// The files on disk go, and so does anything still being painted.
    pub fn forget(&mut self) {
        self.painters.forget();
    }
}

/// The largest picture the window is given whole; it reads no larger ring slot.
const WATCHED_MOST: (u32, u32) = (3840, 2160);

/// The threads that turn each decoded picture into the pixels the window draws, each with a ring
/// file of its own. One takes about 9 ms on a 1440p picture, so it keeps up with 60 a second and
/// the other covers a slow one; a picture that finds both busy is not painted, and the next one
/// is. Started at the first picture, not at join.
#[derive(Default)]
struct Painters {
    workers: Vec<Worker>,
    /// The painter to try first, so they take turns.
    next: usize,
    done: Option<(Sender<Done>, Receiver<Done>)>,
    /// Pictures from before the last `forget` are not shown.
    epoch: u64,
}

struct Worker {
    jobs: Sender<Job>,
    /// Painting now: a job sent to it would wait.
    busy: Arc<AtomicBool>,
}

enum Job {
    Paint { raw: Raw, generation: u64, epoch: u64, tag: Tag },
    /// The file goes.
    Forget,
}

struct Done {
    epoch: u64,
    tag: Tag,
    painted: Painted,
}

impl Painters {
    fn start(&mut self) {
        if !self.workers.is_empty() {
            return;
        }
        let (done_tx, done_rx) = channel();
        let count = std::thread::available_parallelism().map_or(1, |n| n.get()).clamp(1, 2);
        for _ in 0..count {
            let (jobs, work) = channel::<Job>();
            let busy = Arc::new(AtomicBool::new(false));
            let (done, mine) = (done_tx.clone(), busy.clone());
            // A thread that could not start takes no jobs: a send to it fails, and the picture
            // is not painted.
            let _ = std::thread::Builder::new().name("mediad-paint".into()).spawn(move || {
                rt::frame_thread();
                let mut ring = None;
                for job in work {
                    match job {
                        Job::Paint { raw, generation, epoch, tag } => {
                            let most = if tag.small { SMALL_TILE } else { WATCHED_MOST };
                            if let Some((path, width, height)) = into_ring(&mut ring, &raw, most) {
                                let _ = done.send(Done { epoch, tag, painted: Painted { path: path.into(), width, height, generation } });
                            }
                            mine.store(false, Ordering::Release);
                        }
                        Job::Forget => {
                            ring = None;
                            super::done_with(Vec::new());
                        }
                    }
                }
            });
            self.workers.push(Worker { jobs, busy });
        }
        self.done = Some((done_tx, done_rx));
    }

    /// Hands the picture to a painter that is free, if any is.
    fn paint(&mut self, raw: Raw, tag: Tag) {
        self.start();
        let count = self.workers.len();
        for turn in 0..count {
            let at = (self.next + turn) % count;
            let worker = &self.workers[at];
            if worker.busy.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire).is_err() {
                continue;
            }
            self.next = (at + 1) % count;
            let job = Job::Paint { raw, generation: super::received_generation(), epoch: self.epoch, tag };
            if worker.jobs.send(job).is_err() {
                worker.busy.store(false, Ordering::Release);
            }
            return;
        }
    }

    fn painted(&mut self) -> Vec<(Tag, Painted)> {
        let epoch = self.epoch;
        self.done.as_ref().map_or_else(Vec::new, |(_, done)| done.try_iter().filter(|done| done.epoch == epoch).map(|done| (done.tag, done.painted)).collect())
    }

    fn forget(&mut self) {
        self.epoch += 1;
        for worker in &self.workers {
            let _ = worker.jobs.send(Job::Forget);
        }
        if let Some((_, done)) = &self.done {
            for _ in done.try_iter() {}
        }
    }
}

/// One try of the screen, so a button can say no before the call claims to be sharing.
pub fn probe_screen() -> Result<(), String> {
    capture_screen().map(|_| ())
}

/// The camera, through the system's own API (Media Foundation, AVFoundation, V4L2). On Linux, one failed open is retried through the desktop portal, which is how a PipeWire-held camera is reached on every distro. A cancel or a missing portal is remembered until the camera is closed, so a dark frame does not ask again.
#[derive(Default)]
struct Camera {
    inner: Option<nokhwa::Camera>,
    /// The choice it was opened with. A new choice closes it, and the next frame opens that.
    opened: Option<String>,
    /// The portal camera is the one producing frames.
    #[cfg(all(target_os = "linux", not(target_env = "ohos")))]
    portal: bool,
    /// One portal attempt already failed or was cancelled.
    #[cfg(all(target_os = "linux", not(target_env = "ohos")))]
    portal_gave_up: bool,
}

impl Camera {
    fn frame(&mut self) -> Result<Rgba, String> {
        if let Some(pattern) = test_pattern() {
            return Ok(pattern);
        }
        let chosen = super::camera_chosen();
        #[cfg(all(target_os = "linux", not(target_env = "ohos")))]
        if self.portal {
            if self.opened != chosen {
                self.close();
            } else {
                return super::portal::capture_camera();
            }
        }
        if self.inner.is_some() && self.opened != chosen {
            self.close();
        }
        match self.open_and_read() {
            Ok(frame) => Ok(frame),
            #[cfg(all(target_os = "linux", not(target_env = "ohos")))]
            Err(words) => self.portal_once(words, chosen),
            #[cfg(not(all(target_os = "linux", not(target_env = "ohos"))))]
            Err(words) => Err(words),
        }
    }

    fn open_and_read(&mut self) -> Result<Rgba, String> {
        self.open()?;
        let camera = self.inner.as_mut().ok_or_else(|| "No camera was opened.".to_owned())?;
        let frame = camera.frame().map_err(|err| err.to_string())?;
        rgba_of(&frame)
    }

    /// V4L2 could not open. Ask the portal once. A cancel is said in the portal's words. Anything else (no bus, no PipeWire, no camera there) keeps the V4L2 words.
    #[cfg(all(target_os = "linux", not(target_env = "ohos")))]
    fn portal_once(&mut self, v4l2: String, chosen: Option<String>) -> Result<Rgba, String> {
        if self.portal_gave_up {
            return Err(v4l2);
        }
        match super::portal::open_camera() {
            Ok(()) => match super::portal::capture_camera() {
                Ok(frame) => {
                    if let Some(camera) = self.inner.as_mut() {
                        let _ = camera.stop_stream();
                    }
                    self.inner = None;
                    self.portal = true;
                    self.opened = chosen;
                    Ok(frame)
                }
                Err(words) => {
                    self.portal_gave_up = true;
                    super::portal::stop_camera();
                    Err(words)
                }
            },
            Err(err) if err.refused => {
                self.portal_gave_up = true;
                Err(err.words)
            }
            Err(_) => {
                self.portal_gave_up = true;
                Err(v4l2)
            }
        }
    }

    fn open(&mut self) -> Result<(), String> {
        if self.inner.is_some() {
            return Ok(());
        }
        let chosen = super::camera_chosen();
        let index = camera_index(chosen.as_deref())?;
        let mut camera = open_camera(index)?;
        camera.open_stream().map_err(|err| err.to_string())?;
        tracing::debug!(format = ?camera.camera_format(), "camera opened");
        self.inner = Some(camera);
        self.opened = chosen;
        Ok(())
    }

    fn close(&mut self) {
        if let Some(camera) = self.inner.as_mut() {
            let _ = camera.stop_stream();
        }
        self.inner = None;
        self.opened = None;
        #[cfg(all(target_os = "linux", not(target_env = "ohos")))]
        {
            self.portal = false;
            self.portal_gave_up = false;
            super::portal::stop_camera();
        }
    }
}

/// Every camera the system lists, by id and name, with a small picture from each in `folder`
/// when one is given: Settings shows them. Each is opened for one frame.
pub fn cameras(folder: Option<&Path>) -> Vec<CameraSource> {
    {
        use nokhwa::utils::ApiBackend;
        let Ok(listed) = nokhwa::query(ApiBackend::Auto) else {
            return Vec::new();
        };
        let folder = folder.filter(|folder| std::fs::create_dir_all(folder).is_ok());
        if let Some(folder) = folder {
            for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
                if entry.path().extension().is_some_and(|ext| ext == "jpg") {
                    let _ = std::fs::remove_file(entry.path());
                }
            }
        }
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|at| at.as_millis()).unwrap_or_default();
        listed
            .iter()
            .enumerate()
            .map(|(n, info)| {
                let mut source = CameraSource { id: camera_id(info), name: info.human_name(), thumbnail: String::new() };
                let Some(folder) = folder else {
                    return source;
                };
                let path = folder.join(format!("camera-{stamp}-{n}.jpg"));
                let picture = open_camera(info.index().clone())
                    .and_then(|mut camera| {
                        camera.open_stream().map_err(|err| err.to_string())?;
                        // The first frames of a camera that just woke are often dark.
                        let mut frame = camera.frame();
                        for _ in 0..4 {
                            frame = camera.frame();
                        }
                        let _ = camera.stop_stream();
                        frame.map_err(|err| err.to_string())
                    })
                    .and_then(|frame| rgba_of(&frame))
                    .and_then(|grabbed| super::screens::thumbnail(&grabbed, &path));
                match picture {
                    Ok(()) => source.thumbnail = path.to_string_lossy().into_owned(),
                    Err(err) => tracing::debug!("mediad: no picture of camera {}: {err}", source.name),
                }
                source
            })
            .collect()
    }
}

/// The camera `index`, at 720p at its fastest if it has 720p (more than the 640Ã—360 that is
/// sent, and far less to decode than 4K), else at whatever it runs fastest at. The format is
/// nokhwa's to pick from those two asks: a format set by hand (`Exact`) on Windows came out as
/// black frames, and the frame rate Media Foundation reports back is a range minimum, not the
/// rate, so neither is trusted here; the rate is measured instead (`Outgoing::camera`).
fn open_camera(index: nokhwa::utils::CameraIndex) -> Result<nokhwa::Camera, String> {
    use nokhwa::pixel_format::RgbFormat;
    use nokhwa::utils::{RequestedFormat, RequestedFormatType, Resolution};
    let asks = [RequestedFormatType::HighestFrameRate(60), RequestedFormatType::HighestFrameRate(30), RequestedFormatType::HighestResolution(Resolution::new(1280, 720)), RequestedFormatType::AbsoluteHighestFrameRate];
    let mut last = String::new();
    for ask in asks {
        match nokhwa::Camera::new(index.clone(), RequestedFormat::new::<RgbFormat>(ask)) {
            Ok(mut camera) => {
                if let Ok(formats) = camera.compatible_camera_formats() {
                    tracing::debug!(count = formats.len(), formats = ?formats.iter().map(|f| format!("{}x{} {:?} {}fps", f.width(), f.height(), f.format(), f.frame_rate())).collect::<Vec<_>>(), "camera formats");
                }
                return Ok(camera);
            }
            Err(err) => last = err.to_string(),
        }
    }
    Err(last)
}

/// One camera frame as RGBA. An MJPEG frame is decoded here with the JPEG decoder this crate
/// already has: nokhwa's own needs a C build, which this crate does without, and without it
/// every MJPEG frame failed, which is what most webcams send at 720p and above.
fn rgba_of(frame: &nokhwa::Buffer) -> Result<Rgba, String> {
    use nokhwa::utils::FrameFormat;
    if frame.source_frame_format() == FrameFormat::MJPEG {
        let image = image::load_from_memory_with_format(frame.buffer(), image::ImageFormat::Jpeg).map_err(|err| err.to_string())?.into_rgba8();
        let (width, height) = (image.width(), image.height());
        return Ok(Rgba { width, height, pixels: image.into_raw(), bgra: false });
    }
    let image = frame.decode_image::<nokhwa::pixel_format::RgbFormat>().map_err(|err| err.to_string())?;
    let (width, height) = (image.width(), image.height());
    let mut pixels = Vec::with_capacity((width * height * 4) as usize);
    for pixel in image.pixels() {
        pixels.extend_from_slice(&[pixel[0], pixel[1], pixel[2], 255]);
    }
    Ok(Rgba { width, height, pixels, bgra: false })
}

/// The system's id of a listed camera: Media Foundation's symbolic link on Windows, else the
/// index. With the name, what `settings::CAMERA` stores.
fn camera_id(info: &nokhwa::utils::CameraInfo) -> String {
    let misc = info.misc();
    if misc.is_empty() {
        info.index().to_string()
    } else {
        misc
    }
}

/// Which camera `choice` means now: the one whose id matches, else whose name does, else the
/// first listed; with nothing listed, index 0, which says why it fails.
fn camera_index(choice: Option<&str>) -> Result<nokhwa::utils::CameraIndex, String> {
    use nokhwa::utils::{ApiBackend, CameraIndex};
    let listed = nokhwa::query(ApiBackend::Auto).map_err(|err| err.to_string())?;
    if listed.is_empty() {
        return Err("No camera was found.".to_owned());
    }
    let (name, id) = match choice.and_then(|choice| choice.split_once('\t')) {
        Some((name, id)) => (name, Some(id)),
        None => (choice.unwrap_or_default(), None),
    };
    let found = listed
        .iter()
        .find(|info| id.is_some_and(|id| camera_id(info) == id))
        .or_else(|| listed.iter().find(|info| !name.is_empty() && info.human_name() == name))
        .unwrap_or(&listed[0]);
    Ok(match found.index() {
        CameraIndex::Index(n) => CameraIndex::Index(*n),
        CameraIndex::String(s) => CameraIndex::String(s.clone()),
    })
}

/// The screen or window chosen for the share ([`super::choose_screen`]), else the primary
/// screen, as RGBA or BGRA. The whole of it, which the share then fits. On a Wayland session this
/// is what opens the desktop's picker.
pub fn capture_screen() -> Result<Rgba, String> {
    grab(super::screens::chosen().as_deref(), true)
}

/// One screen or window by its `--screens` id, for a thumbnail. This does not open a portal
/// dialog. On Wayland a thumbnail is the last frame of an active share.
pub(super) fn capture_source(id: Option<&str>) -> Result<Rgba, String> {
    grab(id, false)
}

fn grab(id: Option<&str>, allow_portal: bool) -> Result<Rgba, String> {
    if let Some(pattern) = test_pattern() {
        return Ok(pattern);
    }
    // A headless test run can supply a blank screen when running inside a scratch `TINYCLIENT_DIR`,
    // just like `TINYCLIENT_MEDIAD_AUDIO=null` replaces audio devices.
    if crate::out::var_os("TINYCLIENT_DIR").is_some()
        && crate::out::var("TINYCLIENT_MEDIAD_SCREEN").as_deref() == Some("null")
    {
        return Ok(Rgba { width: 64, height: 36, pixels: vec![0; 64 * 36 * 4], bgra: true });
    }
    #[cfg(windows)]
    {
        let _ = allow_portal;
        return super::screens::capture(id);
    }
    #[cfg(target_os = "macos")]
    {
        return super::mac_screen::capture(id, allow_portal);
    }
    #[cfg(all(target_os = "linux", not(target_env = "ohos")))]
    {
        return capture_screen_linux(id, allow_portal);
    }
    #[cfg(not(any(windows, target_os = "macos", all(target_os = "linux", not(target_env = "ohos")))))]
    {
        let _ = (id, allow_portal);
        Err("Screen sharing isn't available on this system.".to_owned())
    }
}

/// A scratch probe supplies a picture before opening any screen or camera. The wide blocks
/// survive the regular low camera layer, H.264 compression, and the viewer's paint. `pattern`
/// is small and counts its frames; `pattern-1440p` is a whole screen with text scrolling at the
/// bottom, and counts milliseconds, so a viewer on the same machine reads each picture's age.
fn test_pattern() -> Option<Rgba> {
    use std::sync::{atomic::AtomicU16, OnceLock};
    if crate::out::var_os("TINYCLIENT_DIR").is_none() || crate::out::var_os("TINYCLIENT_MEDIAD_AUDIO").is_none() {
        return None;
    }
    let whole = match crate::out::var("TINYCLIENT_MEDIAD_PICTURE").as_deref() {
        Some("pattern") => false,
        Some("pattern-1440p") => true,
        _ => return None,
    };
    static STARTED: OnceLock<Instant> = OnceLock::new();
    static FRAME: AtomicU16 = AtomicU16::new(0);
    let (counter, seconds) = if crate::out::var_os("TINY_VIDEO_FREEZE_PATTERN").is_some() {
        (0, 0)
    } else {
        let seconds = STARTED.get_or_init(Instant::now).elapsed().as_secs();
        let clock = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |now| now.as_millis() as u16);
        (if whole { clock } else { FRAME.fetch_add(1, Ordering::Relaxed) }, seconds)
    };
    let color = [[224, 48, 48, 255], [48, 80, 224, 255], [48, 192, 64, 255]][(seconds % 3) as usize];
    let (width, height) = if whole { (2560, 1440) } else { (320, 192) };
    let bits: Vec<u8> = (0..width).flat_map(|x| {
        let level = if counter & (1 << (x * 16 / width)) == 0 { 0 } else { 255 };
        [level, level, level, 255]
    }).collect();
    let plain = color.repeat(width);
    // Made once: a real screen costs a copy, not a drawing.
    static TEXT: OnceLock<Vec<u8>> = OnceLock::new();
    let (scroll, page) = (usize::from(counter) / 4 % 1024, height / 4);
    let mut pixels = Vec::with_capacity(width * height * 4);
    for y in 0..if whole { height - page } else { height } {
        pixels.extend_from_slice(if y < height / 4 { &bits } else { &plain });
    }
    if whole {
        let text = TEXT.get_or_init(|| (0..(1024 + page) * width).flat_map(|at| {
            let (x, line) = (at % width / 2, at / width / 2);
            let ink = line % 10 < 7 && x.wrapping_mul(2_654_435_761 ^ line) % 7 < 3;
            if ink { [20, 20, 20, 255] } else { [245, 245, 245, 255] }
        }).collect());
        pixels.extend_from_slice(&text[scroll * width * 4..][..page * width * 4]);
    }
    Some(Rgba { width: width as u32, height: height as u32, pixels, bgra: false })
}

/// Wayland shares only through its portal. XWayland's root is not the user's desktop.
#[cfg(all(target_os = "linux", not(target_env = "ohos")))]
fn capture_screen_linux(id: Option<&str>, live: bool) -> Result<Rgba, String> {
    if super::session::current() == super::session::Kind::Wayland {
        return if live {
            super::portal::capture_screen().map_err(|err| err.words)
        } else {
            super::portal::latest_screen().ok_or_else(|| "The screen list does not open the share dialog.".to_owned())
        };
    }
    super::x11::capture(id, live)
}

/// What the call is told when Cisco's host could not be reached. A VPN or a firewall that
/// quietly drops the host is the usual reason, and that is said, so "Connectingâ€¦" is not
/// read as a slow network.
const DOWNLOAD_FAILED: &str = "OpenH264 could not be downloaded. A VPN or firewall may be blocking ciscobinary.openh264.org. The call stays a voice call. Turn share or camera on again to retry.";
/// What the call is told when the download arrived but the disk would not take it.
const SAVE_FAILED: &str = "OpenH264 could not be written to disk. The call stays a voice call. Turn share or camera on again to retry.";
/// What the call is told when the download thread could not be started at all.
const START_FAILED: &str = "OpenH264 could not start downloading. The call stays a voice call. Turn share or camera on again to retry.";

enum Fetch {
    Idle,
    Busy,
    Failed(String),
}

fn fetch() -> &'static Mutex<Fetch> {
    static FETCH: OnceLock<Mutex<Fetch>> = OnceLock::new();
    FETCH.get_or_init(|| Mutex::new(Fetch::Idle))
}

/// A local attachment preview may use an installed decoder, never fetch one.
fn local_codecs_only() -> bool {
    crate::out::var_os("TINYCLIENT_MEDIAD_LOCAL_CODECS_ONLY").is_some()
}

/// Starts the download when the binary is not here yet, and returns at once. One already on
/// disk (a download that worked before is kept for every start after it) needs no network.
pub fn warm() {
    if local_codecs_only() {
        return;
    }
    let Ok(path) = library_path() else {
        return;
    };
    if path.exists() {
        return;
    }
    start_download(path);
}

/// A failed download may be tried again, the next time share or camera is turned on.
pub fn retry_codec() {
    let Ok(mut state) = fetch().lock() else {
        return;
    };
    if matches!(*state, Fetch::Failed(_)) {
        *state = Fetch::Idle;
    }
}

fn start_download(path: PathBuf) {
    let Ok(mut state) = fetch().lock() else {
        return;
    };
    if !matches!(*state, Fetch::Idle) {
        return;
    }
    *state = Fetch::Busy;
    drop(state);
    let started = std::thread::Builder::new().name("openh264".into()).spawn(move || {
        let result = download_with_retries(&path);
        if let Ok(mut state) = fetch().lock() {
            *state = match result {
                Ok(()) => Fetch::Idle,
                Err(words) => Fetch::Failed(words),
            };
        }
    });
    if started.is_err() {
        if let Ok(mut state) = fetch().lock() {
            *state = Fetch::Failed(START_FAILED.to_owned());
        }
    }
}

/// Cisco's OpenH264 2.6.0 for this machine. A download in progress is [`CODEC_LATER`], not a
/// failure, and this never blocks on the network. A failed download says its words, and the
/// next share or camera that is turned on starts a new download.
/// The OpenH264 decoder a round video message plays through. The same library a call loads.
pub(crate) fn open_h264() -> Result<Decoder, String> {
    let api = load_api()?;
    Decoder::with_api_config(api, DecoderConfig::new()).map_err(|err| err.to_string())
}

fn load_api() -> Result<OpenH264API, String> {
    let path = library_path()?;
    if let Some(api) = open_cached(&path) {
        return Ok(api);
    }
    // CODEC_LATER makes playback wait for a download. A poster needs an
    // immediate, final answer so the composer can keep its metadata tile.
    if local_codecs_only() {
        return Err("OpenH264 is not installed.".to_owned());
    }
    match fetch().lock() {
        Ok(state) => match &*state {
            Fetch::Busy => return Err(CODEC_LATER.to_owned()),
            Fetch::Failed(err) => return Err(err.clone()),
            Fetch::Idle => {}
        },
        Err(_) => return Err(DOWNLOAD_FAILED.to_owned()),
    }
    start_download(path);
    Err(CODEC_LATER.to_owned())
}

fn open_cached(path: &Path) -> Option<OpenH264API> {
    if !path.exists() {
        return None;
    }
    match OpenH264API::from_blob_path(path) {
        Ok(api) => Some(api),
        Err(_) => {
            let _ = std::fs::remove_file(path);
            None
        }
    }
}

fn library_path() -> Result<PathBuf, String> {
    let name = library_name().ok_or_else(|| "OpenH264 has no build for this system.".to_owned())?;
    let dir = cache_dir(
        std::env::var_os("LOCALAPPDATA"),
        std::env::var_os("HOME"),
        std::env::temp_dir(),
    );
    std::fs::create_dir_all(&dir).map_err(|err| {
        tracing::warn!("mediad: OpenH264's cache folder could not be made: {err}");
        SAVE_FAILED.to_owned()
    })?;
    Ok(dir.join(name))
}

/// Where the downloaded codec is kept. `%LOCALAPPDATA%\tinyclient` on Windows,
/// `~/.cache/tinyclient` wherever there is a home, and the temp folder last: a place that
/// survives a restart, so Cisco is asked once and every later call finds the file on disk.
fn cache_dir(
    local: Option<std::ffi::OsString>,
    home: Option<std::ffi::OsString>,
    fallback: PathBuf,
) -> PathBuf {
    if let Some(local) = local {
        PathBuf::from(local).join("tinyclient")
    } else if let Some(home) = home {
        PathBuf::from(home).join(".cache").join("tinyclient")
    } else {
        fallback.join("tinyclient")
    }
}

fn library_name() -> Option<&'static str> {
    if cfg!(all(windows, target_arch = "x86_64")) {
        Some("openh264-2.6.0-win64.dll")
    } else if cfg!(all(windows, target_arch = "aarch64")) {
        Some("openh264-2.6.0-win-arm64.dll")
    } else if cfg!(all(windows, target_arch = "x86")) {
        Some("openh264-2.6.0-win32.dll")
    } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        Some("libopenh264-2.6.0-linux64.8.so")
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        Some("libopenh264-2.6.0-linux-arm64.8.so")
    } else if cfg!(all(target_os = "linux", target_arch = "arm")) {
        Some("libopenh264-2.6.0-linux-arm.8.so")
    } else if cfg!(all(target_os = "linux", target_arch = "x86")) {
        Some("libopenh264-2.6.0-linux32.8.so")
    } else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        Some("libopenh264-2.6.0-mac-arm64.dylib")
    } else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
        Some("libopenh264-2.6.0-mac-x64.dylib")
    } else {
        None
    }
}

fn library_url(name: &str) -> String {
    format!("https://ciscobinary.openh264.org/{name}.bz2")
}

/// How many tries the download gets before it gives up and says so. Three, each with its
/// own 20 seconds: a flaky link gets its second chance, and a blocked one still ends in
/// said words inside about a minute instead of a share that waits forever.
const ATTEMPTS: u32 = 3;

/// The pause after attempt `attempt` (0 comes after the first try) grows, so a busy or
/// blocked network is not hammered: 1, 4, 16 seconds, and every later one 64.
fn retry_delay(attempt: u32) -> Duration {
    Duration::from_secs(1u64 << (attempt * 2).min(6))
}

/// The download, tried up to [`ATTEMPTS`] times with a growing pause. Every failure is
/// logged precisely and said plainly once the tries are out.
fn download_with_retries(path: &Path) -> Result<(), String> {
    let mut words = DOWNLOAD_FAILED.to_owned();
    for attempt in 0..ATTEMPTS {
        if attempt > 0 {
            std::thread::sleep(retry_delay(attempt - 1));
        }
        match download(path) {
            Ok(()) => return Ok(()),
            Err(failed) => {
                tracing::warn!("mediad: OpenH264 download attempt {} of {ATTEMPTS} failed", attempt + 1);
                words = failed.to_owned();
            }
        }
    }
    Err(words)
}

/// One try: Cisco's bz2 of this machine's library, written whole or not at all. The words of
/// a failure name the step that went wrong; the precise error is only in the log. A stalled
/// read is cut off after 20 seconds, so a VPN that takes the connection but not the bytes
/// cannot hold this thread forever.
fn download(path: &Path) -> Result<(), &'static str> {
    let name = path.file_name().and_then(|name| name.to_str()).ok_or_else(|| {
        tracing::warn!("mediad: OpenH264 has no file name to fetch");
        DOWNLOAD_FAILED
    })?;
    let url = library_url(name);
    // The 20 seconds are the whole try's deadline, body read included (`into_reader` keeps
    // it), so a VPN that takes the connection but not the bytes cannot hold this thread.
    let response = fetch_url(&url).map_err(|err| {
        tracing::warn!("mediad: OpenH264 could not be fetched from Cisco: {err}");
        DOWNLOAD_FAILED
    })?;
    let mut packed = Vec::new();
    response
        .into_reader()
        .take(64 * 1024 * 1024)
        .read_to_end(&mut packed)
        .map_err(|err| {
            tracing::warn!("mediad: OpenH264's download was cut short: {err}");
            DOWNLOAD_FAILED
        })?;
    let mut plain = Vec::new();
    bzip2_rs::DecoderReader::new(&packed[..])
        .read_to_end(&mut plain)
        .map_err(|err| {
            tracing::warn!("mediad: OpenH264's download did not uncompress: {err}");
            DOWNLOAD_FAILED
        })?;
    let tmp = path.with_extension("part");
    std::fs::write(&tmp, &plain).map_err(|err| {
        tracing::warn!("mediad: OpenH264 could not be written to disk: {err}");
        SAVE_FAILED
    })?;
    std::fs::rename(&tmp, path).map_err(|err| {
        tracing::warn!("mediad: OpenH264 could not be moved into place: {err}");
        SAVE_FAILED
    })?;
    Ok(())
}

/// Cisco's answer to one GET of `url`, or why there is none. The 20 seconds are on the whole
/// of the request.
///
/// The agent is built by hand around the system's TLS, which this crate already links for its
/// voice gateway: ureq's `tls` feature is off here, and ureq never takes `native-tls` as a
/// default, so its shortcut (`ureq::get`) refused every `https` URL with "no TLS backend is
/// configured" (#967). Everything else is what the shortcut's own agent has: five redirects,
/// 30 seconds to connect, the same headers.
///
/// The proxy is the one chosen in Settings, which chatd hands over in `TINYCLIENT_PROXY` when it
/// starts a call: `none`, a proxy's address, or nothing for the system's (the environment).
fn fetch_url(url: &str) -> Result<ureq::Response, ureq::Error> {
    fetch_url_via(url, std::env::var(protocol::settings::PROXY_ENV).ok().as_deref())
}

fn fetch_url_via(url: &str, proxy: Option<&str>) -> Result<ureq::Response, ureq::Error> {
    let tls = native_tls::TlsConnector::new().map_err(std::io::Error::other)?;
    let agent = ureq::AgentBuilder::new().timeout(Duration::from_secs(20)).tls_connector(Arc::new(tls));
    let agent = match proxy {
        None => agent.try_proxy_from_env(true),
        Some("none") => agent,
        // An address that does not parse is an error here, so nothing is asked directly.
        Some(address) => agent.proxy(ureq::Proxy::new(address)?),
    };
    agent.build().get(url).call()
}

/// What the lab's run of the download proves (`TINYCLIENT_PROVE=openh264-download`): that
/// `fetch` brings Cisco's library to `path`, by the download a call's thread runs, and that
/// the file then opens the way a call opens it. A download that did not arrive says its own
/// words. A file that does not open is no proof, and is left where it is for the lab to look
/// at, where a call takes such a file away (`open_cached`).
fn prove_download(path: &Path, fetch: impl FnOnce(&Path) -> Result<(), String>) -> Result<(), String> {
    fetch(path)?;
    OpenH264API::from_blob_path(path).map(|_| ()).map_err(|err| format!("OpenH264 was downloaded to {} but does not load: {err}", path.display()))
}

/// The lab's run of the download: Cisco's library is fetched to where a call keeps it, for
/// real, from Cisco, and it succeeds only when the library loads. Needs the network.
pub fn prove_openh264_download() -> Result<(), String> {
    let path = library_path()?;
    prove_download(&path, download_with_retries)
}

/// Whether a camera can be opened, said before the button claims it is on.
pub fn probe_camera() -> Result<(), String> {
    let mut camera = Camera::default();
    camera.frame().map(|_| ())?;
    camera.close();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pinned_feed_gets_a_newer_generation_even_on_a_less_busy_slot() {
        // Hold the paint jobs so the last frame on the old slot can finish after the move.
        fn slot() -> (Painters, Receiver<Job>) {
            let (jobs, rx) = channel();
            let worker = Worker { jobs, busy: Arc::new(AtomicBool::new(false)) };
            (Painters { workers: vec![worker], ..Default::default() }, rx)
        }
        fn submit((painters, rx): &mut (Painters, Receiver<Job>), small: bool) -> u64 {
            let tag = Tag { user: "ada".into(), kind: protocol::PictureKind::Camera, small };
            painters.paint(Raw::Planes(i420(&[0; 16], 2, 2, 2, 2, true)), tag);
            let Job::Paint { generation, .. } = rx.try_recv().unwrap() else { panic!("missing paint job") };
            painters.workers[0].busy.store(false, Ordering::Release);
            generation
        }
        let (mut tile, mut stage) = (slot(), slot());
        for _ in 0..20 {
            submit(&mut tile, true);
        }
        let last_tile = submit(&mut tile, true);
        let first_stage = submit(&mut stage, false);
        assert!(first_stage > last_tile);
        assert!(submit(&mut tile, true) > first_stage);
    }

    /// A refusal of the hardware settles on the software encoder, and the software
    /// encoder's own answer is what the track gets: the hardware's words are said in the
    /// log, and what comes back from the fallback is passed on whole, a refusal included.
    /// The hardware opening is the one-line arm above it.
    #[test]
    fn a_refused_hardware_encoder_settles_on_the_software_one() {
        let refused = Err("the hardware encoder encodes H.264 profile 100, not the baseline the SFU takes.".to_owned());
        let Err(why) = settle(refused, || Err("OpenH264 could not be downloaded. The call stays a voice call.".to_owned())) else {
            panic!("the software answer is the track's");
        };
        assert!(why.contains("OpenH264"), "{why}");
    }

    #[test]
    fn a_failed_hardware_decoder_is_retired_and_waits_for_an_idr() {
        let mut incoming = Incoming { hardware: Some(HardwareDecoder::Refuses), ..Incoming::default() };
        let delta = [0, 0, 0, 1, 0x41, 0xae];
        assert_eq!(incoming.decode(crate::video::VideoCodec::H264, &delta, None), Err(()));
        assert!(incoming.hardware.is_none());
        assert!(incoming.software_only);
        assert!(incoming.waiting_for_key);
        assert_eq!(incoming.backend_name(), None);
        incoming.reset();
        assert_eq!(incoming.decode(crate::video::VideoCodec::H264, &delta, None), Err(()));
        assert!(incoming.hardware.is_none());
        assert!(incoming.decoder.is_none());
    }

    /// A frame's bits, waited for as a share never does.
    fn coded_now(backend: &mut Backend, planes: Planes, ask: &Ask) -> Vec<Encoded> {
        let mut all = vec![backend.encode(&Arc::new(planes), ask).expect("encode")];
        #[cfg(windows)]
        if let Backend::MediaFoundation(encoder) = backend {
            let until = Instant::now() + Duration::from_millis(120);
            while all.last().is_none_or(|coded| coded.at != Some(ask.at)) && Instant::now() < until {
                std::thread::sleep(Duration::from_micros(500));
                all.extend(encoder.next_out());
            }
        }
        all.retain(|coded| !coded.bytes.is_empty());
        all
    }

    #[test]
    #[ignore = "native smoke test requires both H.264 GPU codecs"]
    fn desktop_hardware_round_trip_emits_prompt_idrs() {
        let (width, height, bps, fps) = (320, 192, 800_000, 30.);
        let mut encoder = Backend::hardware(width, height, bps, fps, false).expect("hardware encoder");
        let mut decoder = HardwareDecoder::open().expect("hardware decoder");
        let mut painted = 0;
        let mut keyframes = 0;
        let mut requested = None;
        for n in 0..60 {
            let planes = Planes {
                width: width as usize,
                height: height as usize,
                y: vec![40 + n as u8; (width * height) as usize],
                u: vec![128; (width * height / 4) as usize],
                v: vec![128; (width * height / 4) as usize],
            };
            let key = n == 0 || n == 30;
            if key {
                requested = Some(n);
            }
            let ask = Ask { key, bps, fps, at: Duration::from_millis(n * 33) };
            for encoded in coded_now(&mut encoder, planes, &ask) {
                if h264::split(&encoded.bytes).iter().any(|unit| unit[0] & 31 == 5) {
                    if let Some(since) = requested.take() {
                        assert!(n - since <= 8, "keyframe was late");
                        keyframes += 1;
                    }
                }
                if let Some(frame) = decoder.decode(&encoded.bytes, true).expect("decode with hardware") {
                    assert_eq!((frame.width, frame.height), (width, height));
                    assert!(frame.is_whole());
                    painted += 1;
                }
            }
        }
        assert_eq!(keyframes, 2);
        assert!(painted > 30, "only {painted} frames decoded");
    }

    /// A viewer that starts over, or turns to another share, keeps its open decoder: the next
    /// picture is there at once and whole, whatever its size.
    #[cfg(windows)]
    #[test]
    #[ignore = "native smoke test requires both H.264 GPU codecs"]
    fn a_reset_viewer_decodes_another_size_at_once() {
        let mut incoming = Incoming::default();
        for (turn, (width, height)) in [(2560u32, 1440u32), (1280, 720), (2560, 1440)].into_iter().enumerate() {
            let shade = 60 + 50 * turn as u8;
            let mut encoder = Backend::hardware(width, height, 4_000_000, 60., true).expect("hardware encoder");
            let mut seen = Vec::new();
            let mut slowest = Duration::ZERO;
            for n in 0..10 {
                let (y, c) = ((width * height) as usize, (width * height / 4) as usize);
                let planes = Planes { width: width as usize, height: height as usize, y: vec![shade; y], u: vec![128; c], v: vec![128; c] };
                let ask = Ask { key: n == 0, bps: 4_000_000, fps: 60., at: Duration::from_millis(n * 17) };
                for coded in coded_now(&mut encoder, planes, &ask) {
                    let began = Instant::now();
                    incoming.decode_h264(&coded.bytes, None).expect("decodes");
                    slowest = slowest.max(began.elapsed());
                    let Some(HardwareDecoder::MediaFoundation(decoder)) = &incoming.hardware else { panic!("fell back to software") };
                    seen.push(decoder.showing());
                }
            }
            eprintln!("{width}x{height}: {} frames, slowest {slowest:?}, {seen:?}", seen.len());
            assert_eq!(seen.last(), Some(&(width, height)));
            incoming.reset();
        }
    }

    /// A tall page of text-like strokes, colour and photo-like noise, 2560 wide, scrolled eight
    /// rows a frame: what a share at its hardest looks like, without touching a real screen.
    fn scrolling_page(frames: usize) -> (Vec<u8>, usize) {
        const STEP: usize = 8 * 2560 * 4;
        let rows = 1440 + frames * 8;
        let mut page = vec![255u8; 2560 * rows * 4];
        let mut seed = 0x2545_f491u32;
        for (at, pixel) in page.chunks_exact_mut(4).enumerate() {
            let (x, y) = (at % 2560, at / 2560);
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            if x > 1700 {
                let shade = ((x / 3 + y / 2) % 256) as u8;
                pixel.copy_from_slice(&[shade.wrapping_add((seed % 24) as u8), 255 - shade, shade / 2, 255]);
            } else if y % 20 < 13 && (x / 2).wrapping_mul(2_654_435_761 ^ (y / 2)) % 7 < 3 {
                pixel.copy_from_slice(&[40, 30, if y % 60 < 20 { 200 } else { 30 }, 255]);
            }
        }
        (page, STEP)
    }

    /// Where a 1440p frame's time goes, sender and viewer, and how close to the screen it looks.
    /// `cargo test --release -p mediad --lib a_1440p_share_fits -- --ignored --nocapture`.
    #[test]
    #[ignore = "a benchmark; needs both H.264 GPU codecs and a release build"]
    fn a_1440p_share_fits_inside_a_frame_at_60() {
        let frames = 240;
        let (page, step) = scrolling_page(frames);
        let size = 2560 * 1440 * 4;
        let bps = Quality::of(protocol::ShareQuality::Best).bps;
        let mut backend = Backend::hardware(2560, 1440, bps, 60., true).expect("hardware encoder");
        let mut decoder = HardwareDecoder::open().expect("hardware decoder");
        let mut ring = None;
        let mut spent: std::collections::BTreeMap<&str, Vec<f32>> = Default::default();
        let mut time = |name: &'static str, began: Instant| spent.entry(name).or_default().push(began.elapsed().as_secs_f32() * 1000.);
        let (mut bytes, mut out, mut late, mut keys, mut psnr) = (0, 0, 0, Vec::new(), Vec::new());
        let mut lumas = std::collections::HashMap::new();
        for n in 0..frames {
            let grabbed = page[n * step..n * step + size].to_vec();
            let began = Instant::now();
            let planes = i420(&grabbed, 2560, 1440, 2560, 1440, true);
            time("send: to I420", began);
            let began = Instant::now();
            let ask = Ask { key: n == 0 || n == 150, bps, fps: 60., at: Duration::from_micros(n as u64 * 16_667) };
            lumas.insert(ask.at, planes.y.clone());
            let encoded = coded_now(&mut backend, planes, &ask);
            time("send: encode", began);
            for coded in encoded {
                out += 1;
                bytes += coded.bytes.len();
                if coded.key {
                    keys.push((n, coded.bytes.len() / 1000));
                }
                late += usize::from(coded.at != Some(ask.at));
                let began = Instant::now();
                let frame = decoder.decode(&coded.bytes, true).expect("decode");
                time("view: decode", began);
                if let Some(frame) = frame {
                    let luma: Vec<u8> = lumas.remove(&coded.at.unwrap_or(ask.at)).expect("a capture of its time");
                    let wrong: u64 = luma.iter().zip(&frame.data).map(|(a, b)| u64::from(a.abs_diff(*b)).pow(2)).sum();
                    psnr.push((10. * (255. * 255. * luma.len() as f64 / wrong.max(1) as f64).log10()) as u32);
                    let began = Instant::now();
                    into_ring(&mut ring, &Raw::Frame(frame), WATCHED_MOST).expect("painted");
                    time("view: painted", began);
                }
            }
        }
        eprintln!("{out} of {frames} frames out, {late} late, {:.1} Mb/s at 60, keyframes (KB) {keys:?}", bytes as f32 * 8. * 60. / frames as f32 / 1e6);
        eprintln!("luma PSNR every 100 ms, dB {:?}", psnr.iter().step_by(6).collect::<Vec<_>>());
        for (name, mut each) in spent {
            each.sort_by(f32::total_cmp);
            eprintln!("{name:<34} median {:>6.1} ms   p95 {:>6.1} ms", each[each.len() / 2], each[each.len() * 95 / 100]);
        }
    }

    /// The hardware failing mid-share hands the load of OpenH264 to a worker: the frame
    /// that met the failure, and every frame after it, comes back at once as a skip while
    /// the load (here held shut, as a download in progress is) has not answered, the load
    /// is asked for once and never runs on the thread the frames are on, and the failed
    /// hardware is not asked again. When the load answers that the codec cannot come, the
    /// track fails in those words.
    #[cfg(windows)]
    #[test]
    fn a_hardware_failure_mid_share_never_loads_openh264_on_the_frame_thread() {
        use std::sync::atomic::AtomicUsize;

        let (hardware, given) = mf_encoder::tests::hung();
        let mut coded = Coded::with(Backend::MediaFoundation(hardware), 4, 4, SHARE_BPS, 30., true);
        let planes = Arc::new(i420(&[255u8; 4 * 4 * 4], 4, 4, 4, 4, false));

        let frames = std::thread::current().id();
        let loads = Arc::new(AtomicUsize::new(0));
        let loader = Arc::new(Mutex::new(None));
        let (release, held) = channel::<()>();
        let software = {
            let (loads, loader) = (loads.clone(), loader.clone());
            move || {
                *loader.lock().unwrap() = Some(std::thread::current().id());
                loads.fetch_add(1, Ordering::SeqCst);
                // The download, for as long as the test holds it.
                let _ = held.recv();
                Err(DOWNLOAD_FAILED.to_owned())
            }
        };

        let first = coded.encode_or(&planes, &Ask::default(), software).expect("the failing frame is a skip, not the end of the share");
        assert!(first.bytes.is_empty() && !first.key);
        let offered = given();
        for _ in 0..5 {
            let skipped = coded.encode_or(&planes, &Ask::default(), || panic!("the load is handed over once")).expect("a frame during the load is a skip");
            assert!(skipped.bytes.is_empty());
        }
        assert_eq!(given(), offered, "the failed hardware is not offered another frame");

        let deadline = Instant::now() + Duration::from_secs(5);
        while loads.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
            std::thread::yield_now();
        }
        assert_eq!(loads.load(Ordering::SeqCst), 1, "the load ran once");
        let loader = loader.lock().unwrap().expect("the load said where it ran");
        assert_ne!(loader, frames, "and not on the thread the frames are on");

        // The load answers: this one could not get the codec.
        release.send(()).unwrap();
        let why = loop {
            match coded.encode_or(&planes, &Ask::default(), || panic!("the load is handed over once")) {
                Ok(skipped) => assert!(skipped.bytes.is_empty()),
                Err(why) => break why,
            }
            assert!(Instant::now() < deadline, "the load's answer reaches the track");
            std::thread::yield_now();
        };
        assert_eq!(why, DOWNLOAD_FAILED);
    }

    fn screen() -> Rgba {
        Rgba { width: 1920, height: 1080, pixels: vec![200; 1920 * 1080 * 4], bgra: true }
    }

    #[test]
    fn a_self_view_is_shrunk_to_the_corner_size_painted_at_a_steady_rate_and_let_go() {
        let mut outgoing = Outgoing::default();
        let now = Instant::now();
        outgoing.screen_selfie.shoot_mirrored(screen(), false, now);
        outgoing.screen_selfie.flush();
        let first = outgoing.share_view().expect("the first grab is painted at once");
        assert_eq!((first.width, first.height), super::super::SELF_VIEW);
        assert!(first.path.exists());
        assert!(outgoing.share_view().is_none(), "taken once");
        assert!(outgoing.self_view().is_none(), "the camera's slot is a different one");

        outgoing.screen_selfie.shoot_mirrored(screen(), false, now);
        outgoing.screen_selfie.flush();
        assert!(outgoing.share_view().is_none(), "a grab inside the interval is not painted");

        let mut next = first.clone();
        let mut tick = now;
        for _ in 0..super::CANVAS_RING {
            tick += SELF_VIEW_EVERY;
            outgoing.screen_selfie.shoot_mirrored(screen(), false, tick);
            outgoing.screen_selfie.flush();
            next = outgoing.share_view().unwrap();
        }
        assert_ne!(next.generation, first.generation);
        assert!(!first.path.exists(), "the oldest file beyond the ring is gone");

        outgoing.screen_selfie.forget();
        assert!(!next.path.exists(), "and so is the last one when the share stops");
    }

    #[test]
    fn a_call_that_ends_while_sharing_leaves_no_picture_of_the_screen_behind() {
        let mut outgoing = Outgoing::default();
        outgoing.screen_selfie.shoot(screen());
        outgoing.selfie.shoot(screen());
        outgoing.screen_selfie.flush();
        outgoing.selfie.flush();
        let files = [outgoing.share_view().unwrap().path, outgoing.self_view().unwrap().path];
        assert!(files.iter().all(|file| file.exists()));
        // `Video::stop` ends the capture thread without turning the share off first.
        drop(outgoing);
        assert!(files.iter().all(|file| !file.exists()), "{files:?}");
    }

    #[test]
    fn openh264_is_fetched_from_cisco() {
        let name = library_name().unwrap_or("openh264-2.6.0-win64.dll");
        let url = library_url(name);
        assert!(url.starts_with("https://ciscobinary.openh264.org/"), "{url}");
        assert!(url.ends_with(".bz2"), "{url}");
        assert!(url.contains(name), "{url}");
        assert!(!url.contains("github.com"), "{url}");
    }

    #[test]
    fn the_download_is_tried_again_before_it_gives_up() {
        assert_eq!(ATTEMPTS, 3, "a flaky link gets another try, a blocked one does not wait all day");
        assert_eq!(retry_delay(0), Duration::from_secs(1));
        assert_eq!(retry_delay(1), Duration::from_secs(4));
        assert_eq!(retry_delay(2), Duration::from_secs(16));
        assert!(retry_delay(9) == retry_delay(10), "the pause stops growing");
        assert!(retry_delay(10) <= Duration::from_secs(64));
    }

    #[test]
    fn the_words_say_what_failed_and_how_to_retry() {
        for words in [DOWNLOAD_FAILED, SAVE_FAILED, START_FAILED] {
            assert!(words.contains("OpenH264"), "{words}");
            assert!(words.contains("voice call"), "{words}");
            assert!(words.contains("retry"), "{words}");
        }
        assert!(DOWNLOAD_FAILED.contains("ciscobinary.openh264.org"), "{DOWNLOAD_FAILED}");
        assert!(!SAVE_FAILED.contains("downloaded"), "{SAVE_FAILED}");
    }

    #[test]
    fn the_codec_is_cached_where_a_restart_finds_it() {
        let tmp = std::env::temp_dir();
        let local = cache_dir(Some("C:\\Users\\ada".into()), None, tmp.clone());
        assert_eq!(local, PathBuf::from("C:\\Users\\ada").join("tinyclient"));
        let home = cache_dir(None, Some("/home/ada".into()), tmp.clone());
        assert_eq!(home, PathBuf::from("/home/ada").join(".cache").join("tinyclient"));
        assert_eq!(cache_dir(None, None, tmp.clone()), tmp.join("tinyclient"), "the temp folder is the last resort");
    }

    /// A file that is not Cisco's cannot be loaded (the loader checks the hash), so it is
    /// taken away and downloaded again: nothing broken is ever kept.
    #[test]
    fn a_broken_cached_file_is_taken_away() {
        let path = std::env::temp_dir().join("tinyclient-test-not-a-codec.dll");
        std::fs::write(&path, b"not a codec").unwrap();
        assert!(open_cached(&path).is_none());
        assert!(!path.exists(), "the broken file is gone");
    }

    /// The request to Cisco speaks TLS. ureq does not take `native-tls` by itself: with only
    /// that feature the shortcut call refused every `https` URL ("no TLS backend is
    /// configured", #967) and the codec folder stayed empty. A listener that takes the
    /// connection and hangs up at once makes a real handshake fail, so the error must be
    /// that failure and not the missing backend.
    #[test]
    fn the_download_request_has_a_tls_backend() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a listener on this machine");
        let port = listener.local_addr().expect("the listener is bound").port();
        let (taken, arrived) = channel::<std::io::Result<()>>();
        std::thread::spawn(move || {
            // Nothing there speaks TLS: the one connection is taken and hung up at once.
            let _ = taken.send(listener.accept().map(|(stream, _)| drop(stream)));
        });
        let Err(err) = fetch_url(&format!("https://127.0.0.1:{port}/")) else {
            panic!("nothing there speaks TLS, so the request cannot succeed");
        };
        // The connection was taken, so the failure came after the socket: at the handshake.
        assert!(matches!(arrived.recv_timeout(Duration::from_secs(10)), Ok(Ok(()))), "the request never reached the listener: {err}");
        let said = err.to_string();
        assert!(!said.contains("no TLS backend is configured"), "{said}");
    }

    #[test]
    fn the_download_goes_through_the_chosen_proxy_and_never_around_it() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a listener on this machine");
        let port = listener.local_addr().expect("the listener is bound").port();
        let (taken, arrived) = channel::<std::io::Result<()>>();
        std::thread::spawn(move || {
            let _ = taken.send(listener.accept().map(|(stream, _)| drop(stream)));
        });
        // The address asked for is one nothing answers at, so only the proxy can be reached.
        assert!(fetch_url_via("https://192.0.2.1/", Some(&format!("http://127.0.0.1:{port}"))).is_err());
        assert!(matches!(arrived.recv_timeout(Duration::from_secs(10)), Ok(Ok(()))), "the proxy was never asked");
        assert!(fetch_url_via("https://192.0.2.1/", Some("not a proxy")).is_err());
    }

    /// The lab's run of the download (`TINYCLIENT_PROVE=openh264-download`) is proved by a
    /// library that opens and by nothing else: a download that did not arrive is its own
    /// failure, in its own words.
    #[test]
    fn a_download_that_did_not_arrive_is_not_proved() {
        let path = std::env::temp_dir().join("tinyclient-test-prove-nothing-arrived.dll");
        let _ = std::fs::remove_file(&path);
        let Err(why) = prove_download(&path, |_| Err(DOWNLOAD_FAILED.to_owned())) else {
            panic!("nothing was downloaded, so there is nothing to prove");
        };
        assert_eq!(why, DOWNLOAD_FAILED);
    }

    /// ...and a file that does not open is no proof either: the loader takes Cisco's hash
    /// alone. It stays where it is, for the lab to look at.
    #[test]
    fn a_file_that_does_not_open_is_not_a_proved_download() {
        let path = std::env::temp_dir().join("tinyclient-test-prove-not-a-codec.dll");
        std::fs::write(&path, b"not a codec").unwrap();
        let proved = prove_download(&path, |_| Ok(()));
        let kept = path.exists();
        let _ = std::fs::remove_file(&path);
        let Err(why) = proved else {
            panic!("a file that is not Cisco's library does not open, so it proves nothing");
        };
        assert!(why.contains("does not load"), "{why}");
        assert!(kept, "the file stays, for the lab to look at");
    }

    /// A camera, or a screen, through real OpenH264: `cargo test -p mediad --lib -- --ignored`
    /// on a machine that has the binary. The software backend is opened by name, so a machine
    /// with a hardware encoder still tests OpenH264 here.
    #[test]
    #[ignore = "needs the OpenH264 binary, which is not in the tree"]
    fn frames_survive_the_real_codec_in_bitrate_mode_and_the_rate_moves() {
        let (width, height) = (640usize, 360usize);
        let mut outgoing = Backend::open_h264(CAMERA_HIGH_BPS, FULL_FPS, false).unwrap();
        let mut incoming = Incoming::default();
        let (mut key, mut bytes_high, mut bytes_low) = (false, 0usize, 0usize);
        for n in 0..90usize {
            // Noise that moves, so the encoder has to work for its bits.
            let mut rgba = vec![0u8; width * height * 4];
            for (at, pixel) in rgba.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                let value = ((at * 2654435761 + n * 40503) >> 7) as u8;
                pixel.copy_from_slice(&[value, value / 2, 255 - value, 255]);
            }
            let planes = Arc::new(i420(&rgba, width as u32, height as u32, width as u32, height as u32, false));
            let bps = if n < 45 { CAMERA_HIGH_BPS } else { CAMERA_LOW_BPS };
            let ask = Ask { key: n == 30, bps, at: Duration::from_millis(n as u64 * 66), fps: FULL_FPS };
            let encoded = outgoing.encode(&planes, &ask).unwrap();
            if n == 0 || n == 30 {
                assert!(encoded.key, "frame {n} was asked to be a keyframe");
                key = true;
            }
            if n > 0 && n != 30 {
                assert!(!encoded.key, "uiIntraPeriod 0 makes no keyframe of its own at {n}");
            }
            if (5..45).contains(&n) && n != 30 {
                bytes_high += encoded.bytes.len();
            }
            if n >= 55 {
                bytes_low += encoded.bytes.len();
            }
            if !encoded.bytes.is_empty() {
                let tag = (n == 0).then(|| Tag { user: "ada".into(), kind: protocol::PictureKind::Share, small: false });
                incoming.decode(crate::video::VideoCodec::H264, &encoded.bytes, tag).expect("every frame decodes");
                let deadline = std::time::Instant::now() + Duration::from_secs(5);
                let mut painted = incoming.painted();
                while n == 0 && painted.is_empty() && std::time::Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(10));
                    painted = incoming.painted();
                }
                assert_eq!(!painted.is_empty(), n == 0, "only what was asked is painted, at frame {n}");
            }
        }
        incoming.forget();
        assert!(key);
        assert!(bytes_low * 45 / 35 < bytes_high, "the rate moved: {bytes_high} then {bytes_low}");
    }
}

/// The camera a round video message records from. Dropped when the take ends, which stops
/// the stream.
pub(crate) struct RoundCam {
    camera: nokhwa::Camera,
    name: String,
}

impl RoundCam {
    pub(crate) fn open(choice: Option<&str>) -> Result<Self, String> {
        let (index, name) = chosen_camera(choice)?;
        let mut camera = open_camera(index)?;
        camera.open_stream().map_err(|err| err.to_string())?;
        Ok(Self { camera, name })
    }

    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    pub(crate) fn grab(&mut self) -> Result<Rgba, String> {
        let frame = self.camera.frame().map_err(|err| err.to_string())?;
        rgba_of(&frame)
    }
}

impl Drop for RoundCam {
    fn drop(&mut self) {
        let _ = self.camera.stop_stream();
    }
}

/// H.264 for a round video message: baseline, level 3.1, camera use, a few hundred kb/s.
/// The same opener a call uses. Annex B out.
pub(crate) struct RoundEncoder {
    backend: Backend,
}

impl RoundEncoder {
    pub(crate) fn open() -> Result<Self, String> {
        Ok(Self { backend: Backend::open_h264(400_000, protocol::ROUND_FPS as f32, false)? })
    }

    pub(crate) fn encode(&mut self, planes: &Arc<Planes>, at: Duration, key: bool) -> Result<Encoded, String> {
        let ask = Ask { key, bps: 400_000, at, fps: protocol::ROUND_FPS as f32 };
        self.backend.encode(planes, &ask)
    }
}

fn chosen_camera(choice: Option<&str>) -> Result<(nokhwa::utils::CameraIndex, String), String> {
    use nokhwa::utils::{ApiBackend, CameraIndex};
    let listed = nokhwa::query(ApiBackend::Auto).map_err(|err| err.to_string())?;
    if listed.is_empty() {
        return Err("No camera was found.".to_owned());
    }
    let (name, id) = match choice.and_then(|choice| choice.split_once('\t')) {
        Some((name, id)) => (name, Some(id)),
        None => (choice.unwrap_or_default(), None),
    };
    let found = listed
        .iter()
        .find(|info| id.is_some_and(|id| camera_id(info) == id))
        .or_else(|| listed.iter().find(|info| !name.is_empty() && info.human_name() == name))
        .unwrap_or(&listed[0]);
    let index = match found.index() {
        CameraIndex::Index(n) => CameraIndex::Index(*n),
        CameraIndex::String(s) => CameraIndex::String(s.clone()),
    };
    Ok((index, found.human_name()))
}
