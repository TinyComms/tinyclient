//! The microphone and the speaker. Everything above this file sees 48 kHz stereo `i16`; a device
//! that runs at another rate or channel count is converted here, without touching its settings.
//!
//! The device callbacks run on the system's audio threads ([`crate::rt`] gives them real-time
//! scheduling on Windows) and do nothing that can wait: each moves samples through a lock-free
//! ring ([`crate::ring`]) and counts what went wrong. Everything else (resampling, processing,
//! codecs) is the call's tick's, which reads the microphone's ring and fills the speaker's once
//! every 20 ms. The devices' clocks are not ours: each side resamples by a hair more or less
//! than its nominal ratio ([`Drift`]) to keep its ring at a steady level, so neither ever runs
//! dry or over and nothing is spliced.
//!
//! A device glitch the system reports (WASAPI's "buffer underrun or overrun") is counted, not
//! acted on: the stream plays on. Only a device that stopped, went away or never started is
//! reopened, and only on its own side: a microphone's trouble never touches the speaker.
//! Which device each side opens is [`crate::pick`]'s: the one the user chose, by its id, or a
//! stand-in said in words.
//!
//! `TINYCLIENT_MEDIAD_AUDIO` replaces the devices for tests: `null` hears silence, `tone` hears a
//! 440 Hz tone (`tone:550` another pitch, so two tones in one mix cannot cancel), `onset` hears that tone once a second, each time led in by 40 ms too quiet to
//! count as speech, `unplugged` is a machine with no microphone at all, and none of them opens a
//! device. `TINYCLIENT_MEDIAD_SINK` names a file that then takes
//! what would have been played, as raw 48 kHz stereo `i16`. `TINYCLIENT_MEDIAD_DEVICES` names a
//! file that lists devices in the system's place, for a test that needs one no machine has.

use crate::pick::{self, Backoff, Endpoint, Host, Pick};
use crate::ring::{ring, Consumer, Producer};
use crate::{rt, CHANNELS, FRAME_SAMPLES, RATE};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{DeviceType, InterfaceType};
use protocol::settings::DeviceChoice;
use protocol::AudioDevice;
use serde::Deserialize;
use std::fs::File;
use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Seconds either ring holds at most. Far more than the tick's lateness on a busy machine.
const RING: f32 = 0.5;
/// Seconds held before the speaker is given anything, when a call starts and after it ran dry.
/// The same depth as the playout low point, so the start is not drier than the target.
const PREBUFFER: f32 = 0.06;
/// Seconds over which playing fades in when it starts, and out before the cushion runs dry or
/// a backlog is skipped.
const FADE: f32 = 0.005;
/// The speaker's ring, in seconds, past which the backlog is skipped at once (with a fade out
/// and in) rather than worked off slowly: what a stalled tick leaves behind.
const PLAYOUT_MAX: f32 = 0.25;
/// The microphone's, at 48 kHz, past which the oldest is dropped (with a crossfade).
const CAPTURE_MAX: usize = FRAME_SAMPLES * 10;
/// What each side's drift control keeps at the lowest point of each second, in ms: the
/// microphone's before a frame is taken (a frame and 30 ms), the speaker's before one is added.
/// Three 20 ms ticks, so one late tick cannot run the speaker dry. The microphone's is also
/// what its ring fills to before the first frame goes, and again after it ran dry.
///
/// At 50 a device callback 30 ms late still finds its frame, with 10 ms over for the drift
/// control's own wander; 40 would leave nothing over. At 30, as it was, a callback more than
/// 10 ms late was a hole in what is sent, which no FEC rebuilds. It costs 20 ms of delay.
const CAPTURE_LOW_MS: f64 = 50.;
/// The same in interleaved samples at 48 kHz.
const CAPTURE_FILL: usize = (RATE as f64 * CAPTURE_LOW_MS / 1000.) as usize * CHANNELS;
const PLAYOUT_LOW_MS: f64 = 60.;
/// The deepest the speaker's cushion grows, what each underrun adds to it, and the ticks without
/// one (a minute) after which it gives that back.
const CUSHION_MOST_MS: u32 = 80;
const CUSHION_STEP_MS: u32 = 10;
const CUSHION_CLEAN: u32 = 3_000;

/// What went wrong on a pair of devices, counted by their callbacks.
#[derive(Debug, Default)]
pub struct Health {
    /// The system said the microphone or the speaker glitched (WASAPI's data discontinuity).
    pub mic_glitches: AtomicU64,
    pub speaker_glitches: AtomicU64,
    /// The microphone's ring was full: the tick fell half a second behind.
    pub overruns: AtomicU64,
    /// The speaker's ring ran dry while playing.
    pub underruns: AtomicU64,
}

/// One stream's own signs of life: whether its device stopped, and how far it has run, so a
/// stream that opened and never started can be told from one that works. Glitches are not
/// here: they are the call's [`Health`], counted whichever device is open.
#[derive(Debug, Clone, Default)]
pub(crate) struct Life {
    /// The device went away or the stream must be rebuilt. A glitch is not this.
    broken: Arc<AtomicBool>,
    /// Frames delivered (a microphone) or callbacks run (a speaker).
    count: Arc<AtomicU64>,
}

/// A call's audio troubles so far, over every device it has had.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Troubles {
    pub mic_glitches: u64,
    pub speaker_glitches: u64,
    pub overruns: u64,
    pub underruns: u64,
    /// Ticks after the microphone started that found no frame from it.
    pub gaps: u64,
    /// A backlog skipped at once, on either side.
    pub skips: u64,
}

impl Troubles {
    fn of(health: &Health) -> Troubles {
        Troubles {
            mic_glitches: health.mic_glitches.load(Ordering::Relaxed),
            speaker_glitches: health.speaker_glitches.load(Ordering::Relaxed),
            overruns: health.overruns.load(Ordering::Relaxed),
            underruns: health.underruns.load(Ordering::Relaxed),
            ..Troubles::default()
        }
    }
}

/// Keeps a ring at a steady level against a device clock that is not ours. Once a second it
/// looks at the lowest the ring was at a tick, smoothed, and sets how much faster or slower than
/// nominal to resample: 0.01 % for every ms off, at most 0.5 %, which no one hears as pitch.
#[derive(Debug)]
pub(crate) struct Drift {
    target_ms: f64,
    low: f64,
    seen: u32,
    smooth: Option<f64>,
    /// Resample by `1 + adjust` times the nominal step.
    pub(crate) adjust: f64,
}

const DRIFT_GAIN: f64 = 1e-4;
const DRIFT_MAX: f64 = 0.005;

impl Drift {
    pub(crate) fn new(target_ms: f64) -> Drift {
        Drift { target_ms, low: f64::MAX, seen: 0, smooth: None, adjust: 0. }
    }

    /// The ring held `ms` at a tick. Gives a new adjustment once a second.
    /// An empty ring is the speaker refilling after it ran dry, not a clock that ran fast,
    /// so that tick is not counted.
    pub(crate) fn observe(&mut self, ms: f64) -> Option<f64> {
        if ms <= 0. {
            return None;
        }
        self.low = self.low.min(ms);
        self.seen += 1;
        if self.seen < 50 {
            return None;
        }
        let low = std::mem::replace(&mut self.low, f64::MAX);
        self.seen = 0;
        let smooth = self.smooth.map_or(low, |smooth| smooth * 0.7 + low * 0.3);
        self.smooth = Some(smooth);
        self.adjust = ((smooth - self.target_ms) * DRIFT_GAIN).clamp(-DRIFT_MAX, DRIFT_MAX);
        Some(self.adjust)
    }

    /// The device clock against ours, in parts per million, as the control has found it.
    pub(crate) fn ppm(&self) -> i32 {
        (self.adjust * 1e6).round() as i32
    }

    /// Keeps `ms` from now on.
    fn aim(&mut self, ms: f64) {
        self.target_ms = ms;
    }

    fn restart(&mut self) {
        *self = Drift::new(self.target_ms);
    }
}

/// An empty ring is the speaker refilling, not a fast clock. One empty tick must not move the drift.
pub fn prove_drift_empty() -> Result<(), &'static str> {
    let mut drift = Drift::new(60.);
    for _ in 0..49 {
        if drift.observe(60.).is_some() {
            return Err("a held tick adjusted before the second was up");
        }
    }
    if drift.observe(0.).is_some() {
        return Err("an empty ring counted as the second's low");
    }
    match drift.observe(60.) {
        Some(adjust) if adjust.abs() < 1e-6 => Ok(()),
        Some(_) => Err("an empty ring moved the drift"),
        None => Err("the fiftieth held tick did not adjust"),
    }
}

/// How much the speaker's ring keeps, in ms: both what a refill waits for and what the drift
/// control holds at its low point, so the two never disagree about what is normal. An underrun
/// is a machine that kept the tick waiting, and it may do so again; a minute without one and it
/// is not worth the delay any more.
#[derive(Debug)]
struct Cushion {
    ms: u32,
    /// Ticks since the last underrun, or the last step back.
    clean: u32,
}

impl Cushion {
    fn new() -> Cushion {
        Cushion { ms: PLAYOUT_LOW_MS as u32, clean: 0 }
    }

    fn underran(&mut self) {
        self.ms = (self.ms + CUSHION_STEP_MS).min(CUSHION_MOST_MS);
        self.clean = 0;
    }

    /// One tick with no underrun. True when that was the one that made it shallower.
    fn tick(&mut self) -> bool {
        self.clean += 1;
        if self.clean < CUSHION_CLEAN || self.ms <= PLAYOUT_LOW_MS as u32 {
            return false;
        }
        self.clean = 0;
        self.ms -= CUSHION_STEP_MS;
        true
    }

    /// In samples of the ring, at a device's `rate`.
    fn samples(&self, rate: u32) -> usize {
        rate as usize * self.ms as usize / 1000 * CHANNELS
    }
}

/// Requests the tick makes of the speaker's callback.
#[derive(Debug, Default)]
struct Control {
    /// Drop everything held (a seek in a file).
    clear: AtomicBool,
    /// Play what is held even when it is less than the cushion: a file's last moments.
    flush: AtomicBool,
    /// Skip ahead until this many samples are held. 0 asks nothing.
    trim_to: AtomicUsize,
    /// Samples held before playing (re)starts. Raised each time the speaker runs dry, so a
    /// machine that keeps the tick waiting gets a deeper cushion. 0 until set.
    fill: AtomicUsize,
}

/// Frames the microphone's callback converts at a time, without allocating.
const CHUNK: usize = 1024;

/// The microphone's callback: the device's frames, as stereo, onto the ring.
pub(crate) struct CaptureEnd {
    ring: Producer,
    channels: usize,
    health: Arc<Health>,
    /// Frames delivered, for the self-check.
    delivered: Arc<AtomicU64>,
    stereo: [f32; CHUNK * CHANNELS],
}

impl CaptureEnd {
    fn new(ring: Producer, channels: usize, health: Arc<Health>, delivered: Arc<AtomicU64>) -> CaptureEnd {
        CaptureEnd { ring, channels: channels.max(1), health, delivered, stereo: [0.; CHUNK * CHANNELS] }
    }

    fn on_data(&mut self, data: &[f32]) {
        rt::device_thread();
        let channels = self.channels;
        self.delivered.fetch_add((data.len() / channels) as u64, Ordering::Relaxed);
        for piece in data.chunks(CHUNK * channels) {
            let frames = piece.len() / channels;
            for (pair, frame) in self.stereo.as_chunks_mut::<CHANNELS>().0.iter_mut().zip(piece.chunks_exact(channels)) {
                // Mono is heard in both ears; of more than two channels the first two count.
                *pair = [frame[0], frame[if channels > 1 { 1 } else { 0 }]];
            }
            let wanted = frames * CHANNELS;
            if self.ring.push(&self.stereo[..wanted]) < wanted {
                self.health.overruns.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

/// The speaker's callback: what is held, faded in when it starts and out before it runs dry,
/// or silence while filling.
pub(crate) struct PlayEnd {
    ring: Consumer,
    control: Arc<Control>,
    health: Arc<Health>,
    /// Callbacks run, for the self-check.
    ran: Arc<AtomicU64>,
    channels: usize,
    /// Samples held before playing (re)starts, and frames each fade lasts.
    fill: usize,
    fade: usize,
    playing: bool,
    /// Frames still to fade in.
    fade_in: usize,
    /// The gain held while the ring is nearly dry: it follows the ring down at once and comes
    /// back up a fade's length later, so a refill just in time is a dip, not a step.
    nearly: f32,
    /// A skip asked for: frames still to fade out before it, and samples to skip then.
    dip: Option<(usize, usize)>,
}

impl PlayEnd {
    fn new(ring: Consumer, control: Arc<Control>, health: Arc<Health>, ran: Arc<AtomicU64>, channels: usize, fill: usize, fade: usize) -> PlayEnd {
        control.fill.store(fill, Ordering::Relaxed);
        PlayEnd { ring, control, health, ran, channels: channels.max(1), fill, fade: fade.max(1), playing: false, fade_in: 0, nearly: 1., dip: None }
    }

    fn on_data(&mut self, data: &mut [f32]) {
        rt::device_thread();
        self.ran.fetch_add(1, Ordering::Relaxed);
        if self.control.clear.swap(false, Ordering::Relaxed) {
            self.ring.skip(usize::MAX);
            self.playing = false;
            self.dip = None;
        }
        let trim = self.control.trim_to.swap(0, Ordering::Relaxed);
        if trim > 0 && self.dip.is_none() && self.playing {
            let over = self.ring.len().saturating_sub(trim) / CHANNELS;
            if over > 2 * self.fade {
                self.dip = Some((self.fade, (over - self.fade) * CHANNELS));
            }
        }
        let flush = self.control.flush.load(Ordering::Relaxed);
        self.fill = self.control.fill.load(Ordering::Relaxed).max(CHANNELS);
        let channels = self.channels;
        for frame in data.chunks_exact_mut(channels) {
            let (left, right) = self.next(flush);
            frame.fill(0.);
            if channels > 1 {
                frame[0] = left;
                frame[1] = right;
            } else {
                frame[0] = (left + right) / 2.;
            }
        }
    }

    /// One stereo frame for the device.
    fn next(&mut self, flush: bool) -> (f32, f32) {
        if !self.playing {
            let held = self.ring.len();
            if held < self.fill && !(flush && held > 0) {
                return (0., 0.);
            }
            self.playing = true;
            self.fade_in = self.fade;
            self.nearly = 1.;
        }
        let mut pair = [0f32; CHANNELS];
        if self.ring.pop(&mut pair) < CHANNELS {
            // Ran dry: we fell behind the device. Fill again before playing on. A file's end
            // is not a fault.
            self.playing = false;
            if !flush {
                self.health.underruns.fetch_add(1, Ordering::Relaxed);
            }
            return (0., 0.);
        }
        let fade = self.fade as f32;
        let mut gain = 1.;
        if self.fade_in > 0 {
            gain *= 1. - self.fade_in as f32 / fade;
            self.fade_in -= 1;
        }
        // Fade the last frames before running dry down to silence: a step from a loud sample to
        // zero is the click both ends hear when the cushion runs out.
        let near = (self.ring.len() / CHANNELS) as f32 / fade;
        self.nearly = if near < self.nearly { near } else { (self.nearly + 1. / fade).min(near).min(1.) };
        gain *= self.nearly;
        if let Some((out, skip)) = &mut self.dip {
            *out -= 1;
            gain *= *out as f32 / fade;
            if *out == 0 {
                self.ring.skip(*skip);
                self.fade_in = self.fade;
                self.dip = None;
            }
        }
        (pair[0] * gain, pair[1] * gain)
    }
}

/// A device reported trouble. A glitch is counted and the stream plays on (WASAPI reports a
/// data discontinuity and carries on); only a device that stopped is reopened. Runs on the
/// device's thread: a glitch is one atomic add.
fn on_error(side: &str, err: &cpal::Error, glitches: &AtomicU64, broken: &AtomicBool) {
    match err.kind() {
        cpal::ErrorKind::Xrun => {
            glitches.fetch_add(1, Ordering::Relaxed);
        }
        // Rerouted by the system and still playing, or a scheduling refusal: neither stops it.
        cpal::ErrorKind::DeviceChanged | cpal::ErrorKind::RealtimeDenied => tracing::warn!("mediad: {side}: {err}"),
        _ => {
            tracing::warn!("mediad: {side}: {err}; opening it again");
            broken.store(true, Ordering::Relaxed);
        }
    }
}

#[derive(Debug)]
pub enum AudioError {
    NoMicrophone,
    NoSpeaker,
    /// The microphone exists and would not open. The system's own words, for the log only.
    Microphone(String),
    Speaker(String),
}

/// Every device, and the system's defaults.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Listing {
    pub inputs: Vec<AudioDevice>,
    pub outputs: Vec<AudioDevice>,
    pub default_input: String,
    pub default_output: String,
}

/// The system's devices, through cpal: WASAPI, CoreAudio, ALSA.
pub(crate) struct System {
    host: cpal::Host,
}

impl System {
    pub(crate) fn new() -> System {
        System { host: cpal::default_host() }
    }

    fn devices(&self, input: bool) -> Vec<cpal::Device> {
        let devices = if input {
            self.host.input_devices().map(Iterator::collect)
        } else {
            self.host.output_devices().map(Iterator::collect)
        };
        devices.unwrap_or_default()
    }

    /// The device listed under `id`, to open.
    fn device(&self, id: &str, input: bool) -> Option<cpal::Device> {
        self.devices(input).into_iter().find(|device| endpoint(device).is_some_and(|e| e.id == id))
    }

    /// One side as the system lists it right now, devices and all, read once: choosing a device
    /// and opening it then ask the system a single time instead of twice.
    fn snapshot(&self, input: bool) -> Snapshot {
        let mut listed: Vec<(Endpoint, cpal::Device)> = Vec::new();
        for device in self.devices(input) {
            if let Some(endpoint) = endpoint(&device) {
                if !listed.iter().any(|(known, _)| known.id == endpoint.id) {
                    listed.push((endpoint, device));
                }
            }
        }
        let default = if input { self.host.default_input_device() } else { self.host.default_output_device() };
        Snapshot { listed, default: default.as_ref().and_then(endpoint).map(|e| e.id) }
    }
}

/// What [`System::snapshot`] read: the endpoints to choose from, with the device behind each.
struct Snapshot {
    listed: Vec<(Endpoint, cpal::Device)>,
    default: Option<String>,
}

impl Snapshot {
    fn device(&self, id: &str) -> Option<&cpal::Device> {
        self.listed.iter().find(|(endpoint, _)| endpoint.id == id).map(|(_, device)| device)
    }
}

impl Host for Snapshot {
    fn endpoints(&self, _input: bool) -> Vec<Endpoint> {
        self.listed.iter().map(|(endpoint, _)| endpoint.clone()).collect()
    }

    fn default_id(&self, _input: bool) -> Option<String> {
        self.default.clone()
    }
}

/// What a device is, for choosing it, from what the system says of it: its name, its driver,
/// its form factor (`kind`) and how it connects (`via`).
fn described(id: String, name: String, driver: Option<&str>, kind: DeviceType, via: InterfaceType) -> Endpoint {
    let is_virtual = kind == DeviceType::Virtual || pick::is_virtual(&name) || driver.is_some_and(pick::is_virtual);
    let rank = match (kind, via) {
        // A monitor's or receiver's digital input: often nothing is plugged into it.
        (_, InterfaceType::Hdmi | InterfaceType::DisplayPort | InterfaceType::Spdif) => 8,
        (DeviceType::Headset, _) => 0,
        (DeviceType::Headphones | DeviceType::Handset | DeviceType::Earpiece, _) => 1,
        (DeviceType::Speaker | DeviceType::Microphone, _) => 2,
        _ => 5,
    };
    Endpoint { id, name, is_virtual, rank }
}

/// What a device is, for choosing it. `None` for one that went while it was being read.
fn endpoint(device: &cpal::Device) -> Option<Endpoint> {
    let description = device.description().ok()?;
    let name = description.name().to_owned();
    // Without an id (a backend that has none) the name stands in, as it did before ids.
    let id = device.id().map(|id| id.to_string()).unwrap_or_else(|_| name.clone());
    Some(described(id, name, description.driver(), description.device_type(), description.interface_type()))
}

impl Host for System {
    fn endpoints(&self, input: bool) -> Vec<Endpoint> {
        let mut endpoints: Vec<Endpoint> = Vec::new();
        for endpoint in self.devices(input).iter().filter_map(endpoint) {
            if !endpoints.iter().any(|e| e.id == endpoint.id) {
                endpoints.push(endpoint);
            }
        }
        endpoints
    }

    fn default_id(&self, input: bool) -> Option<String> {
        let device = if input { self.host.default_input_device() } else { self.host.default_output_device() };
        device.as_ref().and_then(endpoint).map(|e| e.id)
    }
}

/// The devices a test lists in the system's place, from the file `TINYCLIENT_MEDIAD_DEVICES`
/// names: `inputs` and `outputs`, each device by its `id` and `name` and, as Windows gives one
/// in brackets, its `driver`; then the ids of `default_input` and `default_output`. No lab
/// machine has a headset whose name says "virtual", and a test's file has one. The device menu
/// and the automatic choice are made over it as over the system's own list. It says nothing of
/// form factors, as ALSA says nothing of them, and a call's streams are not its: they are the
/// system's devices, or what `TINYCLIENT_MEDIAD_AUDIO` stands in for them.
#[derive(Deserialize)]
struct StandIn {
    #[serde(default)]
    inputs: Vec<StandInDevice>,
    #[serde(default)]
    outputs: Vec<StandInDevice>,
    #[serde(default)]
    default_input: String,
    #[serde(default)]
    default_output: String,
}

#[derive(Deserialize)]
struct StandInDevice {
    id: String,
    name: String,
    #[serde(default)]
    driver: Option<String>,
}

/// A [`StandIn`] from the text of its file. `Err` says what is wrong with the text, for the log.
fn stand_in_file(text: &str) -> Result<StandIn, String> {
    serde_json::from_str(text).map_err(|e| e.to_string())
}

impl Host for StandIn {
    fn endpoints(&self, input: bool) -> Vec<Endpoint> {
        let devices = if input { &self.inputs } else { &self.outputs };
        devices
            .iter()
            .map(|device| described(device.id.clone(), device.name.clone(), device.driver.as_deref(), DeviceType::Unknown, InterfaceType::Unknown))
            .collect()
    }

    fn default_id(&self, input: bool) -> Option<String> {
        let id = if input { &self.default_input } else { &self.default_output };
        (!id.is_empty()).then(|| id.clone())
    }
}

/// The listing of the file `TINYCLIENT_MEDIAD_DEVICES` names; `None` when it names none. A file
/// that cannot be read or understood lists nothing and the log says why: the system's devices
/// are never put in its place.
fn stand_in_listing() -> Option<Listing> {
    let path = crate::out::var_os("TINYCLIENT_MEDIAD_DEVICES")?;
    Some(match std::fs::read_to_string(path).map_err(|e| e.to_string()).and_then(|text| stand_in_file(&text)) {
        Ok(listed) => {
            let (inputs, default_input) = devices_of(&listed, true);
            let (outputs, default_output) = devices_of(&listed, false);
            Listing { inputs, outputs, default_input, default_output }
        }
        Err(why) => {
            tracing::warn!("mediad: the file TINYCLIENT_MEDIAD_DEVICES names lists no device: {why}");
            Listing::default()
        }
    })
}

/// One kind of device for the menu: what is listed, which is the default, which a call left to
/// choose by itself would use.
fn devices_of(system: &dyn Host, input: bool) -> (Vec<AudioDevice>, String) {
    let endpoints = system.endpoints(input);
    let default = system.default_id(input);
    let auto = pick::automatic(&endpoints, default.as_deref(), &[]).map(|e| e.id.clone());
    let default_name = endpoints.iter().find(|e| Some(&e.id) == default.as_ref()).map(|e| e.name.clone()).unwrap_or_default();
    let listed = endpoints
        .into_iter()
        .map(|e| AudioDevice {
            default: Some(&e.id) == default.as_ref(),
            auto: Some(&e.id) == auto.as_ref(),
            id: e.id,
            name: e.name,
            is_virtual: e.is_virtual,
        })
        .collect();
    (listed, default_name)
}

/// Asks the system what exists. Opens nothing.
pub fn listing() -> Listing {
    if let Some(listing) = stand_in_listing() {
        return listing;
    }
    if let Ok(kind) = crate::out::var("TINYCLIENT_MEDIAD_AUDIO").ok_or(()) {
        let stand_in = |name: &str| AudioDevice { id: name.to_owned(), name: name.to_owned(), default: true, auto: true, ..AudioDevice::default() };
        let unplugged = kind == "unplugged";
        return Listing {
            inputs: if unplugged { Vec::new() } else { vec![stand_in(&kind)] },
            outputs: vec![stand_in("null")],
            default_input: if unplugged { String::new() } else { kind },
            default_output: "null".to_owned(),
        };
    }
    let system = System::new();
    let (inputs, default_input) = devices_of(&system, true);
    let (outputs, default_output) = devices_of(&system, false);
    Listing { inputs, outputs, default_input, default_output }
}

/// Input frames each output sample is weighed from.
const TAPS: usize = 32;
/// Positions between two input frames the filter is tabulated at; between those it is
/// interpolated.
const PHASES: usize = 128;
/// The filter's centre, in frames from its first tap.
const CENTRE: usize = TAPS / 2 - 1;

fn bessel_i0(x: f64) -> f64 {
    let (mut sum, mut term, mut n) = (1., 1., 1.);
    while term > sum * 1e-12 {
        term *= (x / (2. * n)).powi(2);
        sum += term;
        n += 1.;
    }
    sum
}

/// A windowed-sinc low-pass (Kaiser, about 80 dB down) as a polyphase table: row `p` is the
/// filter for an output that falls `p / PHASES` of the way from one input frame to the next.
/// `cutoff` is a fraction of the input's Nyquist frequency.
fn table(cutoff: f64) -> Vec<[f32; TAPS]> {
    const BETA: f64 = 8.;
    let half = TAPS as f64 / 2.;
    (0..=PHASES)
        .map(|phase| {
            let offset = phase as f64 / PHASES as f64;
            let mut row = [0f64; TAPS];
            for (tap, weight) in row.iter_mut().enumerate() {
                let x = tap as f64 - CENTRE as f64 - offset;
                let sinc = if x.abs() < 1e-9 {
                    1.
                } else {
                    (std::f64::consts::PI * cutoff * x).sin() / (std::f64::consts::PI * cutoff * x)
                };
                let across = (x / half).clamp(-1., 1.);
                let window = bessel_i0(BETA * (1. - across * across).sqrt()) / bessel_i0(BETA);
                *weight = cutoff * sinc * window;
            }
            // Unity gain at every phase, so a steady level does not ripple.
            let sum: f64 = row.iter().sum();
            row.map(|weight| (weight / sum) as f32)
        })
        .collect()
}

/// Band-limited conversion between two rates, one stereo stream: a polyphase windowed sinc. A
/// device at 48 kHz bypasses it unless it is [`Resampler::adaptive`], which follows a device
/// clock that is a hair off ours. Output sample `n` is the input at time `n * step`; it becomes
/// available `TAPS - CENTRE` input frames later (under half a millisecond).
pub(crate) struct Resampler {
    /// Input frames per output frame, nominal and as adjusted for drift.
    nominal: f64,
    step: f64,
    /// Where the next output falls, in frames from the start of `held`.
    position: f64,
    /// Input not yet done with, interleaved. Starts with `CENTRE` frames of silence.
    held: Vec<f32>,
    /// Empty when the rates are equal and the ratio fixed.
    table: Vec<[f32; TAPS]>,
}

impl Resampler {
    pub(crate) fn new(from: u32, to: u32) -> Resampler {
        if from == to {
            let step = 1.;
            return Resampler { nominal: step, step, position: 0., held: Vec::new(), table: Vec::new() };
        }
        Resampler::adaptive(from, to)
    }

    /// Always filtered, so its ratio can be moved by [`Resampler::adjust`].
    pub(crate) fn adaptive(from: u32, to: u32) -> Resampler {
        let step = f64::from(from) / f64::from(to);
        // Going down, everything above the new Nyquist frequency has to go first.
        let cutoff = 0.95 * (f64::from(to) / f64::from(from)).min(1.);
        Resampler { nominal: step, step, position: 0., held: vec![0.; CENTRE * CHANNELS], table: table(cutoff) }
    }

    /// Takes `1 + adjust` input frames for every nominal one: positive drains the input faster.
    pub(crate) fn adjust(&mut self, adjust: f64) {
        if !self.table.is_empty() {
            self.step = self.nominal * (1. + adjust);
        }
    }

    pub(crate) fn push(&mut self, input: &[f32], output: &mut Vec<f32>) {
        if self.table.is_empty() {
            output.extend_from_slice(input);
            return;
        }
        self.held.extend_from_slice(&input[..input.len() - input.len() % CHANNELS]);
        let frames = self.held.len() / CHANNELS;
        while self.position as usize + TAPS <= frames {
            let first = self.position as usize;
            let between = (self.position - first as f64) * PHASES as f64;
            let phase = between as usize;
            let blend = (between - phase as f64) as f32;
            let (near, far) = (&self.table[phase], &self.table[phase + 1]);
            let mut sums = [0f32; CHANNELS];
            let taps = self.held[first * CHANNELS..(first + TAPS) * CHANNELS].as_chunks::<CHANNELS>().0;
            for (frame, (near, far)) in taps.iter().zip(near.iter().zip(far)) {
                let weight = near + (far - near) * blend;
                for (sum, sample) in sums.iter_mut().zip(frame) {
                    *sum += sample * weight;
                }
            }
            output.extend_from_slice(&sums);
            self.position += self.step;
        }
        let done = (self.position as usize).min(frames);
        self.held.drain(..done * CHANNELS);
        self.position -= done as f64;
    }

    /// Input frames per output frame, nominally.
    pub(crate) fn nominal(&self) -> f64 {
        self.nominal
    }
}

/// The level of a frame, 0 to 100, on a scale where speech sits in the middle. 0 is under
/// -60 dBFS.
pub fn level(pcm: &[i16]) -> u8 {
    if pcm.is_empty() {
        return 0;
    }
    let mean = pcm.iter().map(|&s| f64::from(s).powi(2)).sum::<f64>() / pcm.len() as f64;
    let db = 10. * (mean / (32768f64 * 32768.)).max(1e-12).log10();
    ((db + 60.) / 60. * 100.).clamp(0., 100.) as u8
}

struct Input {
    /// `None` for a harness's virtual device, driven by a test instead of the system.
    stream: Option<cpal::Stream>,
    ring: Consumer,
    resampler: Resampler,
    drift: Drift,
    running: bool,
    /// A frame has come out since the microphone (re)started: a tick without one is a gap.
    started: bool,
    /// The ring is filling to its low point: at the start, and after a tick found it dry.
    /// Taking the next frame the moment there is one would leave nothing for a late callback.
    filling: bool,
    /// 48 kHz frames still to fade in after (re)starting, so the first word does not click.
    fade_in: usize,
    life: Life,
}

struct Output {
    _stream: Option<cpal::Stream>,
    ring: Producer,
    control: Arc<Control>,
    resampler: Resampler,
    drift: Drift,
    /// The device's rate, and the samples held past which the backlog is skipped.
    rate: u32,
    most: usize,
    fill: usize,
    cushion: Cushion,
    resampled: Vec<f32>,
    /// Underruns already answered with a deeper cushion.
    answered: u64,
    life: Life,
}

impl Output {
    /// What is held, in ms of the device's time.
    fn held_ms(&self) -> f64 {
        (self.ring.len() / CHANNELS) as f64 * 1000. / f64::from(self.rate)
    }
}

enum Source {
    Silence,
    Tone {
        phase: f64,
        /// How far the phase moves each sample.
        step: f64,
    },
    /// A word a second: half a second of nothing, 40 ms of a faint tone, then the tone.
    Onset {
        at: u32,
    },
    Device(Option<Input>),
}

enum Sink {
    Null,
    File(File),
    Device(Option<Output>),
}

/// The device in use on one side, as the menu and the dock are told.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InUse {
    pub name: String,
    pub id: String,
    /// Why it is not the device chosen, in words. `None` when it is.
    pub notice: Option<String>,
}

/// What a call says while it has no microphone: it goes on, hearing and unheard.
pub const UNHEARD: &str =
    "No microphone is connected, so nobody can hear you. Plug one in, or choose another in Microphone and speaker.";
pub const UNHEARD_FAULT: &str =
    "The microphone didn't start, so nobody can hear you. Reconnect it or choose another in Microphone and speaker.";

impl InUse {
    fn of(pick: &Pick) -> InUse {
        InUse { name: pick.endpoint.name.clone(), id: pick.endpoint.id.clone(), notice: pick::notice(pick) }
    }

    /// No microphone at all: none is listed, or none would open. `err` is which.
    fn unheard(err: &AudioError) -> InUse {
        let words = if matches!(err, AudioError::NoMicrophone) { UNHEARD } else { UNHEARD_FAULT };
        InUse { name: String::new(), id: String::new(), notice: Some(words.to_owned()) }
    }
}

pub struct Audio {
    source: Source,
    sink: Sink,
    /// 48 kHz samples captured and not yet taken as a frame.
    captured: Vec<f32>,
    scratch: Vec<f32>,
    /// What the devices' callbacks count, for the whole call: every device it opens counts here.
    health: Arc<Health>,
    gaps: u64,
    skips: u64,
    /// The microphone glitches already logged, and when; the log gets a line a minute at most.
    logged: (u64, Option<Instant>),
    /// The devices asked for, as V1 and V2 store them (`DeviceChoice`). `None` is automatic.
    pub want_input: Option<String>,
    pub want_output: Option<String>,
    pub input: InUse,
    pub output: InUse,
    /// A side that stayed silent after it was rebuilt: the user is asked to switch device.
    pub stuck: (bool, bool),
    /// Devices that would not open, and when each is tried again.
    pub(crate) backoff: Backoff,
    /// Which of the two are opened. A call opens both; a test opens only what it tries.
    sides: (bool, bool),
}

/// Devices opened away from the call thread, ready to take over. A side not reopened is `None`.
pub struct Fresh {
    source: Option<Source>,
    sink: Option<Sink>,
    input: Option<InUse>,
    output: Option<InUse>,
    pub(crate) backoff: Backoff,
}

impl Fresh {
    /// Which sides this replaces.
    pub(crate) fn sides(&self) -> (bool, bool) {
        (self.source.is_some(), self.sink.is_some())
    }

    /// Drops a stream that is the device already open, unless `keep` says it must be replaced
    /// (it broke, never ran, or was asked for): a retry of a device that failed again lands on
    /// the same stand-in, and swapping it for itself would only click. What is said about the
    /// side is kept.
    pub(crate) fn unless_same(mut self, open: (&str, &str), keep: (bool, bool)) -> Fresh {
        if !keep.0 && self.input.as_ref().is_some_and(|input| input.id == open.0) {
            self.source = None;
        }
        if !keep.1 && self.output.as_ref().is_some_and(|output| output.id == open.1) {
            self.sink = None;
        }
        self
    }

    /// The microphone's side with nothing on it, said in words: `err` is why.
    fn unheard(&mut self, err: &AudioError) {
        self.source = Some(Source::Device(None));
        self.input = Some(InUse::unheard(err));
    }
}

/// Streams a call has stopped using. Drop this away from the 20 ms thread: stopping a device
/// is the slow half of a reopen. The fields exist so that drop runs here, not on the tick.
#[allow(dead_code)]
pub struct Retired {
    source: Option<Source>,
    sink: Option<Sink>,
}

/// Which sides should be opened again because the device a choice means is no longer the one
/// open: the chosen device came back, the system default moved, or a device went away.
pub(crate) fn route_moved(
    want: (Option<&str>, Option<&str>),
    open: (&str, &str),
    sides: (bool, bool),
    backoff: &Backoff,
) -> (bool, bool) {
    let system = System::new();
    let avoid = backoff.avoid(Instant::now());
    let moved = |want: Option<&str>, open: &str, input: bool| {
        let pick = pick::resolve_on(&system, &DeviceChoice::parse(want), input, &avoid);
        pick.is_some_and(|pick| pick.endpoint.id != open)
    };
    (sides.0 && moved(want.0, open.0, true), sides.1 && moved(want.1, open.1, false))
}

/// Opens the device `choice` means on one side, standing in for it when it is missing or will
/// not open. A device that fails is noted in `backoff` and the next best is tried.
fn open_side<T>(
    system: &System,
    choice: &DeviceChoice,
    input: bool,
    backoff: &mut Backoff,
    open: impl Fn(&cpal::Device) -> Result<T, AudioError>,
) -> Result<(T, Pick), AudioError> {
    let now = Instant::now();
    let mut avoid = backoff.avoid(now);
    let mut last = None;
    let listing = system.snapshot(input);
    // A few tries: the chosen device, then stand-ins, each failure crossed off.
    for _ in 0..4 {
        let Some(pick) = pick::resolve_on(&listing, choice, input, &avoid) else {
            break;
        };
        let id = pick.endpoint.id.clone();
        let opened = match listing.device(&id) {
            Some(device) => open(device),
            None => Err(if input { AudioError::NoMicrophone } else { AudioError::NoSpeaker }),
        };
        match opened {
            Ok(stream) => {
                backoff.opened(&id);
                return Ok((stream, pick));
            }
            Err(err) => {
                tracing::warn!("mediad: {:?} would not open: {err:?}", pick.endpoint.name);
                backoff.failed(&id, now);
                avoid.push(id);
                last = Some(err);
            }
        }
    }
    Err(last.unwrap_or(if input { AudioError::NoMicrophone } else { AudioError::NoSpeaker }))
}

/// Opens the wanted devices without touching a call that is already playing. `which` are the
/// sides to open; the others stay as they are. What goes wrong on them is counted in `health`,
/// the call's.
pub(crate) fn open_fresh(
    want_input: Option<&str>,
    want_output: Option<&str>,
    which: (bool, bool),
    mic_running: bool,
    backoff: &mut Backoff,
    health: &Arc<Health>,
) -> Result<Fresh, AudioError> {
    let system = System::new();
    let mut fresh = Fresh { source: None, sink: None, input: None, output: None, backoff: Backoff::default() };
    if which.0 {
        let choice = DeviceChoice::parse(want_input);
        let (mut input, pick) = open_side(&system, &choice, true, backoff, |device| open_input(device, health))?;
        if !mic_running {
            if let Some(stream) = &input.stream {
                let _ = stream.pause();
            }
            input.running = false;
        }
        fresh.input = Some(InUse::of(&pick));
        fresh.source = Some(Source::Device(Some(input)));
    }
    if which.1 {
        let choice = DeviceChoice::parse(want_output);
        let (output, pick) = open_side(&system, &choice, false, backoff, |device| open_output(device, health, true))?;
        fresh.output = Some(InUse::of(&pick));
        fresh.sink = Some(Sink::Device(Some(output)));
    }
    fresh.backoff = backoff.clone();
    Ok(fresh)
}

/// As [`open_fresh`], for a call whose microphone is gone or was never there: a microphone that
/// is not listed or will not open, with nothing to stand in for it, does not stop the call. It
/// goes on without one, heard by nobody and saying so, and the route check opens the next
/// microphone that turns up. A speaker that will not open is still an error.
pub(crate) fn open_call(
    want_input: Option<&str>,
    want_output: Option<&str>,
    which: (bool, bool),
    mic_running: bool,
    backoff: &mut Backoff,
    health: &Arc<Health>,
) -> Result<Fresh, AudioError> {
    let input = which.0.then(|| open_fresh(want_input, None, (true, false), mic_running, backoff, health));
    let mut fresh = open_fresh(None, want_output, (false, which.1), mic_running, backoff, health)?;
    match input {
        Some(Ok(input)) => {
            fresh.source = input.source;
            fresh.input = input.input;
        }
        Some(Err(err)) => {
            tracing::warn!("mediad: no microphone ({err:?}); the call goes on without one");
            fresh.unheard(&err);
        }
        None => {}
    }
    Ok(fresh)
}

/// The microphone's side of a device, at its rate: the callback's end and the tick's.
fn input_path(rate: u32, channels: usize, health: &Arc<Health>) -> (CaptureEnd, Input) {
    let (producer, consumer) = ring((rate as f32 * RING) as usize * CHANNELS);
    let life = Life::default();
    let end = CaptureEnd::new(producer, channels, health.clone(), life.count.clone());
    let input = Input {
        stream: None,
        ring: consumer,
        resampler: Resampler::adaptive(rate, RATE),
        drift: Drift::new(CAPTURE_LOW_MS),
        running: true,
        started: false,
        filling: true,
        fade_in: fade_frames(RATE),
        life,
    };
    (end, input)
}

/// The speaker's side of a device, at its rate. `adaptive` follows its clock (a call); a file's
/// player paces itself by what is queued instead.
fn output_path(rate: u32, channels: usize, health: &Arc<Health>, adaptive: bool) -> (PlayEnd, Output) {
    let (producer, consumer) = ring((rate as f32 * RING * if adaptive { 1. } else { 4. }) as usize * CHANNELS);
    let control: Arc<Control> = Arc::default();
    let fill = (rate as f32 * PREBUFFER) as usize * CHANNELS;
    let life = Life::default();
    let end = PlayEnd::new(consumer, control.clone(), health.clone(), life.count.clone(), channels, fill, fade_frames(rate));
    let output = Output {
        _stream: None,
        ring: producer,
        control,
        resampler: if adaptive { Resampler::adaptive(RATE, rate) } else { Resampler::new(RATE, rate) },
        drift: Drift::new(PLAYOUT_LOW_MS),
        rate,
        most: (rate as f32 * PLAYOUT_MAX) as usize * CHANNELS,
        fill,
        cushion: Cushion::new(),
        resampled: Vec::with_capacity(FRAME_SAMPLES * 4),
        answered: 0,
        life,
    };
    (end, output)
}

fn fade_frames(rate: u32) -> usize {
    ((rate as f32 * FADE) as usize).max(1)
}

fn open_input(device: &cpal::Device, health: &Arc<Health>) -> Result<Input, AudioError> {
    let supported = device.default_input_config().map_err(|e| AudioError::Microphone(e.to_string()))?;
    let config = supported.config();
    let (channels, rate) = (usize::from(config.channels), config.sample_rate);
    let (mut end, mut input) = input_path(rate, channels, health);
    let (flag, counts) = (input.life.broken.clone(), health.clone());
    let stream = device
        .build_input_stream(
            config,
            move |data: &[f32], _: &cpal::InputCallbackInfo| end.on_data(data),
            move |err| on_error("microphone", &err, &counts.mic_glitches, &flag),
            None,
        )
        .map_err(|e| AudioError::Microphone(e.to_string()))?;
    stream.play().map_err(|e| AudioError::Microphone(e.to_string()))?;
    input.stream = Some(stream);
    Ok(input)
}

fn open_output(device: &cpal::Device, health: &Arc<Health>, adaptive: bool) -> Result<Output, AudioError> {
    let supported = device.default_output_config().map_err(|e| AudioError::Speaker(e.to_string()))?;
    let config = supported.config();
    let (channels, rate) = (usize::from(config.channels), config.sample_rate);
    let (mut end, mut output) = output_path(rate, channels, health, adaptive);
    let (flag, counts) = (output.life.broken.clone(), health.clone());
    let stream = device
        .build_output_stream(
            config,
            move |data: &mut [f32], _: &cpal::OutputCallbackInfo| end.on_data(data),
            move |err| on_error("speaker", &err, &counts.speaker_glitches, &flag),
            None,
        )
        .map_err(|e| AudioError::Speaker(e.to_string()))?;
    stream.play().map_err(|e| AudioError::Speaker(e.to_string()))?;
    output._stream = Some(stream);
    Ok(output)
}

/// Drops `samples.len() - keep` samples off the front, crossfading what was about to come into
/// what comes after the cut so it is a ramp and not a splice.
fn trim_front(samples: &mut Vec<f32>, keep: usize, fade: usize) {
    let len = samples.len();
    if len <= keep {
        return;
    }
    let mut drop = len - keep;
    drop -= drop % CHANNELS;
    let fade = fade.min(drop / CHANNELS).min((len - drop) / CHANNELS);
    for i in 0..fade {
        let toward = (i + 1) as f32 / (fade as f32 + 1.);
        for channel in 0..CHANNELS {
            let at = i * CHANNELS + channel;
            samples[drop + at] = samples[at] * (1. - toward) + samples[drop + at] * toward;
        }
    }
    samples.drain(..drop);
}

impl Audio {
    /// True when the environment replaced the devices, so no permission applies.
    pub fn simulated() -> bool {
        crate::out::var_os("TINYCLIENT_MEDIAD_AUDIO").is_some()
    }

    /// Opens the microphone and speaker, or their stand-ins.
    pub fn open(want_input: Option<String>, want_output: Option<String>) -> Result<Audio, AudioError> {
        Audio::open_sides(want_input, want_output, (true, true))
    }

    fn empty(want_input: Option<String>, want_output: Option<String>, sides: (bool, bool)) -> Audio {
        Audio {
            source: Source::Device(None),
            sink: Sink::Device(None),
            captured: Vec::with_capacity(CAPTURE_MAX + FRAME_SAMPLES * 4),
            scratch: vec![0.; 4096],
            health: Arc::default(),
            gaps: 0,
            skips: 0,
            logged: (0, None),
            want_input,
            want_output,
            input: InUse::default(),
            output: InUse::default(),
            stuck: (false, false),
            backoff: Backoff::default(),
            sides,
        }
    }

    /// Opens the microphone and speaker for a call that is about to connect: the microphone is
    /// opened and held stopped (no capture, no recording indicator) until the call's loop turns
    /// it on, so nothing is heard before the call is up. The stand-ins a test asks for are as
    /// [`Audio::open`] makes them.
    pub fn open_waiting(want_input: Option<String>, want_output: Option<String>) -> Result<Audio, AudioError> {
        if Audio::simulated() {
            return Audio::open(want_input, want_output);
        }
        let mut audio = Audio::empty(want_input, want_output, (true, true));
        let fresh = open_fresh(audio.want_input.as_deref(), audio.want_output.as_deref(), audio.sides, false, &mut audio.backoff, &audio.health)?;
        drop(audio.install(fresh));
        Ok(audio)
    }

    /// Opens only the microphone (`sides.0`) or only the speaker (`sides.1`), for a test.
    pub fn open_sides(want_input: Option<String>, want_output: Option<String>, sides: (bool, bool)) -> Result<Audio, AudioError> {
        let mut audio = Audio::empty(want_input, want_output, sides);
        if let Ok(kind) = crate::out::var("TINYCLIENT_MEDIAD_AUDIO").ok_or(()) {
            let tone = |hz: f64| Source::Tone { phase: 0., step: hz * std::f64::consts::TAU / f64::from(RATE) };
            let pitch = kind.strip_prefix("tone:").and_then(|hz| hz.parse().ok());
            audio.source = match (kind.as_str(), pitch) {
                ("tone", _) => tone(440.),
                (_, Some(hz)) => tone(hz),
                ("onset", _) => Source::Onset { at: 0 },
                // Only a call does without a microphone: a voice note or a test of one has nothing to hear.
                ("unplugged", _) if sides == (true, false) => return Err(AudioError::NoMicrophone),
                ("unplugged", _) => Source::Device(None),
                _ => Source::Silence,
            };
            audio.sink = match crate::out::var_os("TINYCLIENT_MEDIAD_SINK") {
                Some(path) => Sink::File(File::create(path).map_err(|e| AudioError::Speaker(e.to_string()))?),
                None => Sink::Null,
            };
            audio.input = match audio.source {
                Source::Device(_) => InUse::unheard(&AudioError::NoMicrophone),
                _ => {
                    let notice = match DeviceChoice::parse(audio.want_input.as_deref()) {
                        DeviceChoice::Device { name, id }
                            if name != kind && id.as_deref() != Some(kind.as_str()) =>
                        {
                            Some(format!("{name} isn't connected. Using {kind} until it's back."))
                        }
                        _ => None,
                    };
                    InUse { name: kind.clone(), id: kind, notice }
                }
            };
            audio.output = InUse { name: "null".to_owned(), id: "null".to_owned(), notice: None };
            return Ok(audio);
        }
        audio.reopen()?;
        Ok(audio)
    }

    /// Real devices, not the stand-ins a test asks for.
    pub(crate) fn on_devices(&self) -> bool {
        matches!(self.sink, Sink::Device(_))
    }

    /// A call with no microphone: nothing is captured and nobody hears us, until one turns up.
    pub(crate) fn unheard(&self) -> bool {
        self.sides.0 && matches!(self.source, Source::Device(None))
    }

    pub(crate) fn mic_running(&self) -> bool {
        match &self.source {
            Source::Device(Some(input)) => input.running,
            // No microphone: one that turns up is opened paused, and the next tick starts it
            // if it is wanted.
            Source::Device(None) => false,
            _ => true,
        }
    }

    fn lives(&self) -> (Option<&Life>, Option<&Life>) {
        let input = match &self.source {
            Source::Device(Some(input)) => Some(&input.life),
            _ => None,
        };
        let output = match &self.sink {
            Sink::Device(Some(output)) => Some(&output.life),
            _ => None,
        };
        (input, output)
    }

    /// Which side's device stopped or went away. A glitch is never this.
    pub(crate) fn device_broken(&self) -> (bool, bool) {
        let broken = |life: Option<&Life>| life.is_some_and(|life| life.broken.load(Ordering::Relaxed));
        let (input, output) = self.lives();
        (broken(input), broken(output))
    }

    /// Frames the microphone delivered and callbacks the speaker ran, since each was opened.
    pub(crate) fn counts(&self) -> (u64, u64) {
        let count = |life: Option<&Life>| life.map_or(0, |life| life.count.load(Ordering::Relaxed));
        let (input, output) = self.lives();
        (count(input), count(output))
    }

    pub(crate) fn sides(&self) -> (bool, bool) {
        self.sides
    }

    /// The call's counters, which every device it opens counts into.
    pub(crate) fn health(&self) -> Arc<Health> {
        self.health.clone()
    }

    /// Opens the wanted devices again: at start, before the 20 ms loop is running.
    pub fn reopen(&mut self) -> Result<(), AudioError> {
        if !self.on_devices() {
            return Ok(());
        }
        // A call starts without a microphone if it has to; a test of one side wants that side.
        let open = if self.sides == (true, true) { open_call } else { open_fresh };
        let fresh = open(
            self.want_input.as_deref(),
            self.want_output.as_deref(),
            self.sides,
            self.mic_running(),
            &mut self.backoff,
            &self.health,
        )?;
        drop(self.install(fresh));
        Ok(())
    }

    /// Takes devices that were opened off the call thread, a side at a time. The returned
    /// streams are the ones just replaced; drop them off the 20 ms thread.
    pub(crate) fn install(&mut self, fresh: Fresh) -> Retired {
        let mut retired = Retired { source: None, sink: None };
        if let Some(source) = fresh.source {
            retired.source = Some(std::mem::replace(&mut self.source, source));
            self.captured.clear();
            self.stuck.0 = false;
        }
        if let Some(sink) = fresh.sink {
            retired.sink = Some(std::mem::replace(&mut self.sink, sink));
            self.stuck.1 = false;
        }
        if let Some(input) = fresh.input {
            self.input = input;
        }
        if let Some(output) = fresh.output {
            self.output = output;
        }
        self.backoff = fresh.backoff;
        retired
    }

    /// The words for what is not as chosen, and whether a device is stuck silent.
    pub fn notice(&self) -> (Option<String>, bool) {
        let mut words: Vec<String> = Vec::new();
        words.extend(self.input.notice.clone());
        words.extend(self.output.notice.clone());
        if self.stuck.0 {
            words.push(format!("{} isn't sending any sound. Switch device to fix it.", self.input.name));
        }
        if self.stuck.1 {
            words.push(format!("{} isn't playing any sound. Switch device to fix it.", self.output.name));
        }
        // No microphone is said for as long as it lasts, as a silent one is.
        let stuck = self.stuck.0 || self.stuck.1 || self.unheard();
        ((!words.is_empty()).then(|| words.join(" ")), stuck)
    }

    /// Stops or starts the microphone itself, so a muted call shows no recording indicator.
    pub fn listen(&mut self, on: bool) {
        if let Source::Device(Some(input)) = &mut self.source {
            if input.running != on {
                if let Some(stream) = &input.stream {
                    let changed = if on { stream.play() } else { stream.pause() };
                    if let Err(err) = changed {
                        tracing::warn!("mediad: microphone: {err}");
                    }
                }
                input.running = on;
                input.ring.skip(usize::MAX);
                input.started = false;
                input.filling = true;
                input.fade_in = fade_frames(RATE);
                input.drift.restart();
                self.captured.clear();
            }
        }
    }

    /// The next 20 ms from the microphone, if that much has arrived. Called once a tick.
    pub fn capture(&mut self, frame: &mut [i16; FRAME_SAMPLES]) -> bool {
        match &mut self.source {
            Source::Silence => {
                frame.fill(0);
                true
            }
            Source::Tone { phase, step } => {
                for pair in frame.as_chunks_mut::<CHANNELS>().0 {
                    pair.fill((phase.sin() * 8000.) as i16);
                    *phase = (*phase + *step) % std::f64::consts::TAU;
                }
                true
            }
            Source::Onset { at } => {
                for pair in frame.as_chunks_mut::<CHANNELS>().0 {
                    let peak = match *at % RATE {
                        0..24_000 => 0.,
                        24_000..25_920 => 100.,
                        _ => 8000.,
                    };
                    let angle = f64::from(*at) * 440. * std::f64::consts::TAU / f64::from(RATE);
                    pair.fill((angle.sin() * peak) as i16);
                    *at = at.wrapping_add(1);
                }
                true
            }
            Source::Device(None) => false,
            Source::Device(Some(input)) => {
                if !input.running {
                    return false;
                }
                loop {
                    let n = input.ring.pop(&mut self.scratch);
                    input.resampler.push(&self.scratch[..n], &mut self.captured);
                    if n < self.scratch.len() {
                        break;
                    }
                }
                if self.captured.len() > CAPTURE_MAX {
                    // The tick stalled for a long while: what is older is delay nobody wants.
                    trim_front(&mut self.captured, CAPTURE_FILL + FRAME_SAMPLES, fade_frames(RATE));
                    self.skips += 1;
                }
                let wanted = if input.filling { CAPTURE_FILL } else { FRAME_SAMPLES };
                if self.captured.len() < wanted {
                    // A dry ring is a hole now, and it fills back to its low point before the
                    // next frame goes: one hole, not one for every late callback after it.
                    self.gaps += u64::from(input.started);
                    input.filling = true;
                    return false;
                }
                // A tick that waits on a refill says nothing about the device's clock.
                if input.started {
                    let held = (self.captured.len() / CHANNELS) as f64 * 1000. / f64::from(RATE);
                    if let Some(adjust) = input.drift.observe(held) {
                        input.resampler.adjust(adjust);
                    }
                }
                input.filling = false;
                input.started = true;
                // The first frame after (re)starting fades in.
                let fade = input.fade_in.max(1) as f32;
                for (n, (pair, samples)) in frame.as_chunks_mut::<CHANNELS>().0.iter_mut().zip(self.captured[..FRAME_SAMPLES].as_chunks::<CHANNELS>().0).enumerate() {
                    let gain = if input.fade_in > 0 { (n as f32 / fade).min(1.) } else { 1. };
                    for (out, &sample) in pair.iter_mut().zip(samples) {
                        *out = ((sample * gain).clamp(-1., 1.) * 32767.) as i16;
                    }
                }
                input.fade_in = 0;
                self.captured.drain(..FRAME_SAMPLES);
                true
            }
        }
    }

    /// 20 ms of the mix, to the speaker.
    pub fn play(&mut self, frame: &[i16; FRAME_SAMPLES]) {
        // A share's loopback hears this. It is subtracted there, so the call is not sent back.
        crate::share_audio::note_played(frame);
        match &mut self.sink {
            Sink::Null | Sink::Device(None) => {}
            Sink::File(file) => {
                let bytes: Vec<u8> = frame.iter().flat_map(|s| s.to_le_bytes()).collect();
                let _ = file.write_all(&bytes);
            }
            Sink::Device(Some(output)) => {
                let underruns = self.health.underruns.load(Ordering::Relaxed);
                let underran = underruns > output.answered;
                if underran {
                    // The tick came later than the cushion could cover: keep more from now on.
                    output.answered = underruns;
                    output.cushion.underran();
                }
                if underran || output.cushion.tick() {
                    output.drift.aim(f64::from(output.cushion.ms));
                    output.fill = output.cushion.samples(output.rate);
                    output.control.fill.store(output.fill, Ordering::Relaxed);
                }
                let held = output.held_ms();
                if let Some(adjust) = output.drift.observe(held) {
                    // Held more than wanted: the device plays slower than we make. Make fewer.
                    output.resampler.adjust(adjust);
                }
                let mut pcm = [0f32; FRAME_SAMPLES];
                for (out, &sample) in pcm.iter_mut().zip(frame) {
                    *out = f32::from(sample) / 32768.;
                }
                output.resampled.clear();
                output.resampler.push(&pcm, &mut output.resampled);
                output.ring.push(&output.resampled);
                if output.ring.len() > output.most {
                    // The tick stalled and caught up: skip to the cushion, with a fade, rather
                    // than keep the delay.
                    output.control.trim_to.store(output.fill, Ordering::Relaxed);
                    self.skips += 1;
                }
            }
        }
    }

    /// The call's troubles so far, over every device it has had.
    pub fn troubles(&self) -> Troubles {
        let mut troubles = Troubles::of(&self.health);
        troubles.gaps = self.gaps;
        troubles.skips = self.skips;
        troubles
    }

    /// How far each device's clock is from ours as the drift control has found it, in ppm.
    pub fn drift_ppm(&self) -> (i32, i32) {
        let mic = match &self.source {
            Source::Device(Some(input)) => input.drift.ppm(),
            _ => 0,
        };
        let speaker = match &self.sink {
            Sink::Device(Some(output)) => -output.drift.ppm(),
            _ => 0,
        };
        (mic, speaker)
    }

    /// Once a second: a line in the log for device glitches, at most one a minute, instead of a
    /// line for each.
    pub fn log_glitches(&mut self) {
        let troubles = self.troubles();
        let glitches = troubles.mic_glitches + troubles.speaker_glitches;
        let (logged, at) = self.logged;
        if glitches > logged && at.is_none_or(|at| at.elapsed() >= Duration::from_secs(60)) {
            tracing::warn!(
                "mediad: {} device glitches (buffer underrun or overrun) since {} (microphone {}, speaker {} in all)",
                glitches - logged,
                if at.is_some() { "the last report" } else { "the call began" },
                troubles.mic_glitches,
                troubles.speaker_glitches
            );
            self.logged = (glitches, Some(Instant::now()));
        }
    }
}

/// The speaker alone, for playing a file (`mediad --play`): no microphone is opened, so no
/// permission is asked and no recording indicator shows. Unlike a call it never drops what it
/// is given; the player waits on [`Speaker::queued`] instead.
pub struct Speaker {
    sink: Sink,
    /// For a stand-in sink, which has no device to drain it: when it began draining and how
    /// much it was given since, so it drains at the pace a device would.
    began: Instant,
    given: u64,
    scratch: Vec<f32>,
    pub name: String,
}

impl Speaker {
    /// The speaker `want` chooses (V2, as `DeviceChoice` reads it), or what stands in for it as
    /// for a call. `TINYCLIENT_MEDIAD_AUDIO` replaces it with nothing, or with
    /// `TINYCLIENT_MEDIAD_SINK`'s file, as for a call.
    pub fn open(want: Option<&str>) -> Result<Speaker, AudioError> {
        let mut speaker = Speaker { sink: Sink::Null, began: Instant::now(), given: 0, scratch: Vec::new(), name: "null".to_owned() };
        if Audio::simulated() {
            if let Some(path) = crate::out::var_os("TINYCLIENT_MEDIAD_SINK") {
                speaker.sink = Sink::File(File::create(path).map_err(|e| AudioError::Speaker(e.to_string()))?);
            }
            return Ok(speaker);
        }
        let mut backoff = Backoff::default();
        let health: Arc<Health> = Arc::default();
        let (output, pick) = open_side(&System::new(), &DeviceChoice::parse(want), false, &mut backoff, |device| open_output(device, &health, false))?;
        speaker.sink = Sink::Device(Some(output));
        speaker.name = pick.endpoint.name;
        Ok(speaker)
    }

    /// 48 kHz frames given and not yet played.
    pub fn queued(&self) -> usize {
        match &self.sink {
            Sink::Device(Some(output)) => {
                let held = output.ring.len() / CHANNELS;
                // The ring is at the device's rate; the player counts at ours.
                (held as f64 / output.resampler.nominal()) as usize
            }
            _ => {
                let drained = (self.began.elapsed().as_secs_f64() * f64::from(RATE)) as u64;
                self.given.saturating_sub(drained) as usize
            }
        }
    }

    /// Interleaved 48 kHz stereo, played after what is already queued.
    pub fn push(&mut self, pcm: &[f32]) {
        if self.queued() == 0 {
            // A stand-in starts draining when it is given something, as a device would.
            self.began = Instant::now();
            self.given = 0;
        }
        self.given += (pcm.len() / CHANNELS) as u64;
        match &mut self.sink {
            Sink::Null | Sink::Device(None) => {}
            Sink::File(file) => {
                let bytes: Vec<u8> = pcm.iter().flat_map(|s| ((s.clamp(-1., 1.) * 32767.) as i16).to_le_bytes()).collect();
                let _ = file.write_all(&bytes);
            }
            Sink::Device(Some(output)) => {
                self.scratch.clear();
                output.resampler.push(pcm, &mut self.scratch);
                output.control.flush.store(false, Ordering::Relaxed);
                // Never dropped: wait for the device to make room, as a player waits anyway.
                let mut rest = &self.scratch[..];
                let until = Instant::now() + Duration::from_secs(2);
                while !rest.is_empty() && Instant::now() < until {
                    let n = output.ring.push(rest);
                    rest = &rest[n..];
                    if !rest.is_empty() {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                }
            }
        }
    }

    /// Nothing more is coming: what is held plays even if it is shorter than the cushion.
    pub fn finish(&mut self) {
        if let Sink::Device(Some(output)) = &mut self.sink {
            output.control.flush.store(true, Ordering::Relaxed);
        }
    }

    /// Drops what is queued, so a seek or a new speed is heard at once.
    pub fn clear(&mut self) {
        if let Sink::Device(Some(output)) = &mut self.sink {
            output.control.clear.store(true, Ordering::Relaxed);
            // The callback empties the ring on its next call; until then nothing new goes in
            // behind what it is about to drop.
            let until = Instant::now() + Duration::from_millis(200);
            while output.control.clear.load(Ordering::Relaxed) && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        self.given = 0;
    }

    /// The device stopped or went away.
    pub fn broken(&self) -> bool {
        match &self.sink {
            Sink::Device(Some(output)) => output.life.broken.load(Ordering::Relaxed),
            _ => false,
        }
    }
}

/// A harness's stand-ins for the system's devices: the same callbacks a device stream runs,
/// driven by a test at a device's rate and period, with its clock off by as much as it likes.
#[cfg(test)]
pub(crate) struct VirtualMic {
    end: CaptureEnd,
    health: Arc<Health>,
    broken: Arc<AtomicBool>,
}

#[cfg(test)]
impl VirtualMic {
    /// One device period of interleaved samples, as the system's callback hands them over.
    pub(crate) fn deliver(&mut self, data: &[f32]) {
        self.end.on_data(data);
    }

    /// The system flagged a glitch (WASAPI's data discontinuity).
    pub(crate) fn xrun(&mut self) {
        on_error("microphone", &cpal::Error::new(cpal::ErrorKind::Xrun), &self.health.mic_glitches, &self.broken);
    }

    /// The device went away: the headset dropped, or was pulled out.
    pub(crate) fn unplug(&mut self) {
        on_error("microphone", &cpal::Error::new(cpal::ErrorKind::DeviceNotAvailable), &self.health.mic_glitches, &self.broken);
    }
}

#[cfg(test)]
impl Fresh {
    /// What a reopen hands a call when no microphone is listed.
    pub(crate) fn without_microphone() -> Fresh {
        let mut fresh = Fresh { source: None, sink: None, input: None, output: None, backoff: Backoff::default() };
        fresh.unheard(&AudioError::NoMicrophone);
        fresh
    }

    /// A microphone that turned up, as a reopen opens it while none is running: paused.
    pub(crate) fn virtual_mic(mic: (u32, usize), health: &Arc<Health>) -> (Fresh, VirtualMic) {
        let (capture, mut input) = input_path(mic.0, mic.1, health);
        input.running = false;
        let broken = input.life.broken.clone();
        let named = InUse { name: "virtual".to_owned(), id: "virtual".to_owned(), notice: None };
        let fresh = Fresh { source: Some(Source::Device(Some(input))), sink: None, input: Some(named), output: None, backoff: Backoff::default() };
        (fresh, VirtualMic { end: capture, health: health.clone(), broken })
    }
}

#[cfg(test)]
pub(crate) struct VirtualSpeaker {
    end: PlayEnd,
    health: Arc<Health>,
}

#[cfg(test)]
impl VirtualSpeaker {
    pub(crate) fn render(&mut self, data: &mut [f32]) {
        self.end.on_data(data);
    }

    pub(crate) fn underruns(&self) -> u64 {
        self.health.underruns.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
impl Audio {
    /// A call's audio on virtual devices: `(rate, channels)` of the microphone and the speaker.
    pub(crate) fn virtual_devices(mic: (u32, usize), speaker: (u32, usize)) -> (Audio, VirtualMic, VirtualSpeaker) {
        let mut audio = Audio::empty(None, None, (true, true));
        let health = audio.health.clone();
        let (capture, input) = input_path(mic.0, mic.1, &health);
        let (play, output) = output_path(speaker.0, speaker.1, &health, true);
        let broken = input.life.broken.clone();
        audio.source = Source::Device(Some(input));
        audio.sink = Sink::Device(Some(output));
        audio.input = InUse { name: "virtual".to_owned(), id: "virtual".to_owned(), notice: None };
        audio.output = audio.input.clone();
        (audio, VirtualMic { end: capture, health: health.clone(), broken }, VirtualSpeaker { end: play, health })
    }

    /// Frames held now between the microphone and the tick (at 48 kHz), and between the tick and
    /// the speaker (at its rate).
    pub(crate) fn backlog(&self) -> (usize, usize) {
        let capture = match &self.source {
            Source::Device(Some(input)) => self.captured.len() / CHANNELS + ((input.ring.len() / CHANNELS) as f64 / input.resampler.nominal()) as usize,
            _ => 0,
        };
        let playout = match &self.sink {
            Sink::Device(Some(output)) => output.ring.len() / CHANNELS,
            _ => 0,
        };
        (capture, playout)
    }

    /// Takes the device's report of trouble, as a reopen would.
    pub(crate) fn take_broken(&mut self) -> bool {
        let (input, output) = self.lives();
        let take = |life: Option<&Life>| life.is_some_and(|life| life.broken.swap(false, Ordering::Relaxed));
        // Both are taken: `|`, not `||`.
        take(input) | take(output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(rate: u32, hertz: f32, frames: usize) -> Vec<f32> {
        (0..frames)
            .flat_map(|n| [(n as f32 * hertz * std::f32::consts::TAU / rate as f32).sin(); 2])
            .collect()
    }

    /// Resamples in uneven pieces, as a device delivers them.
    fn resampled(from: u32, to: u32, input: &[f32]) -> Vec<f32> {
        let mut resampler = Resampler::new(from, to);
        let mut output = Vec::new();
        for piece in input.chunks(2 * 441 + 2) {
            resampler.push(piece, &mut output);
        }
        output
    }

    /// The largest distance between `output` and a tone of `hertz` at `rate`, past the start.
    fn worst(output: &[f32], rate: u32, hertz: f32) -> f32 {
        let frames = output.len() / 2;
        (200..frames)
            .map(|n| {
                (output[2 * n] - (n as f32 * hertz * std::f32::consts::TAU / rate as f32).sin())
                    .abs()
            })
            .fold(0f32, f32::max)
    }

    #[test]
    fn resampling_keeps_the_duration_and_the_shape() {
        // 100 ms of a 440 Hz tone at 44.1 kHz becomes 100 ms at 48 kHz, less the filter's reach.
        let output = resampled(44_100, 48_000, &tone(44_100, 440., 4410));
        let frames = output.len() / 2;
        assert!((4775..=4800).contains(&frames), "{frames} frames");
        // Each output sample is the tone at its own time: no delay to account for.
        let off = worst(&output, 48_000, 440.);
        assert!(off < 0.002, "off by {off}");
    }

    #[test]
    fn resampling_keeps_high_frequencies_that_a_straight_line_would_bend() {
        // 9 kHz is where consonants live; linear interpolation is off by a quarter there.
        for (from, to) in [
            (44_100, 48_000),
            (48_000, 44_100),
            (16_000, 48_000),
            (96_000, 48_000),
        ] {
            let hertz = if from == 16_000 { 5_000. } else { 9_000. };
            let output = resampled(from, to, &tone(from, hertz, from as usize / 10));
            let off = worst(&output, to, hertz);
            assert!(off < 0.01, "{from} to {to}: off by {off}");
        }
    }

    #[test]
    fn going_down_removes_what_the_new_rate_cannot_carry() {
        // 30 kHz at 96 kHz would fold to 18 kHz at 48 kHz. It has to be gone instead.
        let output = resampled(96_000, 48_000, &tone(96_000, 30_000., 9_600));
        let loudest = output[400..].iter().fold(0f32, |max, s| max.max(s.abs()));
        assert!(loudest < 0.003, "an alias at {loudest}");
    }

    #[test]
    fn a_steady_level_stays_steady_at_every_phase() {
        let output = resampled(44_100, 48_000, &vec![0.5; 2 * 4410]);
        let (low, high) = output[200..]
            .iter()
            .fold((1f32, 0f32), |(low, high), &s| (low.min(s), high.max(s)));
        assert!(low > 0.4999 && high < 0.5001, "{low} to {high}");
    }

    /// A speaker's end on a ring of its own: `fill` samples before playing, fades of `fade`.
    fn speaker(fill: usize, fade: usize) -> (Producer, PlayEnd, Arc<Control>, Arc<Health>) {
        let (producer, consumer) = ring(256);
        let (control, health): (Arc<Control>, Arc<Health>) = Default::default();
        (producer, PlayEnd::new(consumer, control.clone(), health.clone(), Arc::default(), 2, fill, fade), control, health)
    }

    #[test]
    fn the_speaker_is_given_nothing_until_the_cushion_is_held_and_refills_after_running_dry() {
        let (mut ring, mut end, _, health) = speaker(8, 2);
        ring.push(&[0.5; 6]);
        assert_eq!(end.next(false), (0., 0.), "three frames held, four wanted");
        assert_eq!(end.ring.len(), 6, "and nothing was taken");
        ring.push(&[0.5; 2]);
        // Playing starts faded in, so even a loud first sample does not click.
        assert_eq!(end.next(false), (0., 0.));
        assert_eq!(end.next(false), (0.25, 0.25));
        // The last two frames ramp down, so the underrun that follows is already silence.
        assert_eq!(end.next(false), (0.25, 0.25));
        assert_eq!(end.next(false), (0., 0.));
        // Dry: silence, and the cushion is built again before anything plays.
        assert_eq!(end.next(false), (0., 0.));
        assert_eq!(health.underruns.load(Ordering::Relaxed), 1);
        ring.push(&[0.5; 4]);
        assert_eq!(end.next(false), (0., 0.));
        assert_eq!(end.ring.len(), 4);
    }

    /// The biggest jump between one played sample and the next.
    fn steepest(played: &[(f32, f32)]) -> f32 {
        played.windows(2).fold(0f32, |steepest, pair| {
            let step = (pair[1].0 - pair[0].0).abs().max((pair[1].1 - pair[0].1).abs());
            steepest.max(step)
        })
    }

    #[test]
    fn running_dry_ramps_to_silence_instead_of_stepping() {
        let (fill, fade) = (4, 8);
        let (mut ring, mut end, _, health) = speaker(fill, fade);
        ring.push(&[1.; 40]);
        let played: Vec<(f32, f32)> = (0..24).map(|_| end.next(false)).collect();
        assert_eq!(health.underruns.load(Ordering::Relaxed), 1);
        assert!(played.last() == Some(&(0., 0.)));
        let step = steepest(&played);
        assert!(step <= 1. / fade as f32 + 1e-4, "a step of {step}");
    }

    #[test]
    fn the_end_of_a_file_plays_out_and_is_not_an_underrun() {
        let (mut ring, mut end, control, health) = speaker(100, 2);
        ring.push(&[0.5; 6]);
        assert_eq!(end.next(false), (0., 0.), "short of the cushion");
        control.flush.store(true, Ordering::Relaxed);
        let played: Vec<(f32, f32)> = (0..5).map(|_| end.next(true)).collect();
        assert!(played.iter().any(|&(left, _)| left > 0.), "{played:?}");
        assert_eq!(health.underruns.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn skipping_a_backlog_fades_out_and_back_in() {
        let (mut ring, mut end, control, _) = speaker(4, 4);
        ring.push(&[1.; 200]);
        let mut played = vec![end.next(false), end.next(false), end.next(false), end.next(false)];
        control.trim_to.store(20, Ordering::Relaxed);
        let mut data = [0f32; 2 * 30];
        end.on_data(&mut data);
        played.extend(data.as_chunks::<2>().0.iter().map(|pair| (pair[0], pair[1])));
        assert!(end.ring.len() < 40, "skipped to about the cushion: {}", end.ring.len());
        let step = steepest(&played);
        assert!(step <= 0.25 + 1e-4, "a step of {step}: {played:?}");
    }

    #[test]
    fn a_dropped_backlog_is_crossfaded() {
        let mut samples = vec![0.; 20];
        samples.extend([1.; 8]);
        trim_front(&mut samples, 8, 4);
        assert_eq!(samples.len(), 8);
        let played: Vec<(f32, f32)> = samples.chunks(2).map(|frame| (frame[0], frame[1])).collect();
        let step = steepest(&played);
        assert!(step < 0.25, "a splice of {step}: {played:?}");
        assert!(played[0].0 < 0.3 && played[3].0 > 0.7, "{played:?}");
    }

    /// The user's call logged 1361 glitches, and before this each one reopened both devices.
    #[test]
    fn a_glitch_is_counted_and_only_a_lost_device_is_reopened() {
        let (glitches, broken) = (AtomicU64::new(0), AtomicBool::new(false));
        for _ in 0..1361 {
            on_error("microphone", &cpal::Error::new(cpal::ErrorKind::Xrun), &glitches, &broken);
        }
        on_error("microphone", &cpal::Error::new(cpal::ErrorKind::DeviceChanged), &glitches, &broken);
        assert_eq!(glitches.load(Ordering::Relaxed), 1361);
        assert!(!broken.load(Ordering::Relaxed), "the stream plays on");
        on_error("microphone", &cpal::Error::new(cpal::ErrorKind::DeviceNotAvailable), &glitches, &broken);
        assert!(broken.load(Ordering::Relaxed));
    }

    #[test]
    fn the_speaker_keeps_three_ticks_of_slack() {
        assert!(PLAYOUT_LOW_MS >= 60., "{PLAYOUT_LOW_MS}");
        assert!(PREBUFFER * 1000. >= PLAYOUT_LOW_MS as f32, "prebuffer {PREBUFFER} is under the target");
    }

    #[test]
    fn each_underrun_deepens_the_cushion_up_to_a_limit_both_sides_share() {
        let mut cushion = Cushion::new();
        assert_eq!(cushion.ms, 60);
        cushion.underran();
        assert_eq!(cushion.ms, 70);
        for _ in 0..50 {
            cushion.underran();
        }
        assert_eq!(cushion.ms, CUSHION_MOST_MS);
        // In both channels, and under where a backlog is skipped at any rate.
        assert_eq!(cushion.samples(48_000), 7_680);
        assert!(cushion.samples(192_000) < (192_000. * PLAYOUT_MAX) as usize * CHANNELS);
    }

    #[test]
    fn a_clean_minute_gives_a_step_of_the_cushion_back() {
        let mut cushion = Cushion::new();
        cushion.underran();
        cushion.underran();
        assert_eq!(cushion.ms, 80);
        assert!(!(0..CUSHION_CLEAN - 1).any(|_| cushion.tick()), "not yet");
        cushion.underran();
        assert!(!(0..CUSHION_CLEAN - 1).any(|_| cushion.tick()), "an underrun starts the minute again");
        assert!(cushion.tick());
        assert_eq!(cushion.ms, 70);
        assert!(!(0..CUSHION_CLEAN - 1).any(|_| cushion.tick()));
        assert!(cushion.tick());
        assert_eq!(cushion.ms, 60);
        assert!(!(0..CUSHION_CLEAN * 3).any(|_| cushion.tick()), "and no shallower than it began");
    }

    #[test]
    fn an_empty_ring_does_not_move_the_drift() {
        let mut drift = Drift::new(60.);
        for _ in 0..49 {
            assert!(drift.observe(60.).is_none());
        }
        assert!(drift.observe(0.).is_none(), "an empty ring counted as the second's low");
        let adjust = drift.observe(60.).expect("the fiftieth held tick");
        assert!(adjust.abs() < 1e-6, "an empty ring moved the drift: {adjust}");
    }

    #[test]
    fn drift_control_leans_the_way_the_ring_is_off_and_no_further_than_half_a_percent() {
        let mut drift = Drift::new(20.);
        let mut last = None;
        for _ in 0..50 {
            last = drift.observe(30.);
        }
        assert!(last.is_some_and(|adjust| (adjust - 0.001).abs() < 1e-9), "{last:?}");
        for _ in 0..500 {
            drift.observe(10_000.);
        }
        assert_eq!(drift.adjust, DRIFT_MAX);
        let mut drift = Drift::new(20.);
        for _ in 0..50 {
            drift.observe(5.);
        }
        assert!(drift.adjust < 0.);
    }

    #[test]
    fn a_microphone_frame_fades_in_after_starting() {
        let (mut audio, mut mic, _) = Audio::virtual_devices((48_000, 1), (48_000, 2));
        mic.deliver(&[0.5; 3000]);
        let mut frame = [0i16; FRAME_SAMPLES];
        assert!(audio.capture(&mut frame));
        assert!(frame[2].abs() < 100 && frame[2] < frame[200] && frame[200] < frame[600], "{:?}", &frame[..8]);
        assert!((16_000..16_500).contains(&frame[FRAME_SAMPLES - 1]), "{}", frame[FRAME_SAMPLES - 1]);
        assert!(audio.capture(&mut frame));
        assert!(frame[0] > 16_000, "only the first: {}", frame[0]);
    }

    /// The tick against a microphone that calls back every 10 ms, each time just after the
    /// tick looked, so the ring is at its lowest when it does. `stalls` are (from, for,
    /// lost), in ms: the device's thread is held up, and what was due in that time comes at
    /// once when it is let go, or never if the device dropped it. Gives when each tick that
    /// found no frame was, in ms.
    fn late(seconds: u32, stalls: &[(u32, u32, bool)]) -> Vec<u32> {
        let (mut audio, mut mic, _) = Audio::virtual_devices((48_000, 2), (48_000, 2));
        let period = [0.1f32; 960];
        let mut frame = [0i16; FRAME_SAMPLES];
        let (mut gaps, mut started, mut owed) = (Vec::new(), false, 0);
        for now in 0..seconds * 1000 {
            if now % 20 == 0 {
                if audio.capture(&mut frame) {
                    started = true;
                } else if started {
                    gaps.push(now);
                }
            }
            if now % 10 == 1 {
                match stalls.iter().find(|(from, len, _)| (*from..from + len).contains(&now)) {
                    Some((_, _, true)) => {}
                    Some(_) => owed += 1,
                    None => {
                        for _ in 0..=std::mem::take(&mut owed) {
                            mic.deliver(&period);
                        }
                    }
                }
            }
        }
        assert_eq!(audio.troubles().gaps, gaps.len() as u64);
        gaps
    }

    /// A device callback 30 ms late is an ordinary thing on a busy machine. It leaves no
    /// hole in what is sent: a second into the call, and once the drift control has settled.
    /// (Before, the ring kept a frame and 10 ms, and each of these was a hole.)
    #[test]
    fn a_callback_30_ms_late_leaves_no_gap() {
        let gaps = late(23, &[(1_001, 30, false), (20_001, 30, false), (21_001, 30, false), (22_001, 30, false)]);
        assert_eq!(gaps, [0u32; 0]);
    }

    /// A stall too long for the ring is a hole, once: the ring fills back to its low point
    /// before the next frame goes, so within a second the stream is whole and takes a late
    /// callback again, whether what the device held up came late or was lost.
    #[test]
    fn after_a_long_stall_the_microphone_is_whole_again_within_a_second() {
        for (stalled, lost) in [(60, false), (60, true), (40, true)] {
            let gaps = late(23, &[(20_001, stalled, lost), (21_001, 30, false), (22_001, 30, false)]);
            assert!(
                gaps.len() <= 5 && gaps.iter().all(|at| (20_000..20_200).contains(at)),
                "{stalled} ms, lost {lost}: {gaps:?}"
            );
        }
    }

    /// The same after the microphone is stopped and started (mute and unmute).
    #[test]
    fn a_microphone_started_again_waits_for_its_cushion() {
        let (mut audio, mut mic, _) = Audio::virtual_devices((48_000, 2), (48_000, 2));
        let mut frame = [0i16; FRAME_SAMPLES];
        mic.deliver(&[0.1; 9600]);
        assert!(audio.capture(&mut frame));
        audio.listen(false);
        audio.listen(true);
        mic.deliver(&[0.1; 2880]);
        assert!(!audio.capture(&mut frame), "30 ms is under the low point");
        mic.deliver(&[0.1; 2880]);
        assert!(audio.capture(&mut frame));
        assert_eq!(audio.troubles().gaps, 0, "waiting to start is not a gap");
    }

    #[test]
    fn a_stream_counts_what_it_runs_and_a_broken_side_is_its_own() {
        let (audio, mut mic, mut speaker) = Audio::virtual_devices((48_000, 2), (44_100, 2));
        assert_eq!(audio.counts(), (0, 0));
        mic.deliver(&[0.; 960]);
        speaker.render(&mut [0.; 882]);
        assert_eq!(audio.counts(), (480, 1));
        mic.xrun();
        assert_eq!(audio.device_broken(), (false, false), "a glitch is not a broken device");
        on_error("microphone", &cpal::Error::new(cpal::ErrorKind::DeviceNotAvailable), &AtomicU64::new(0), &mic.broken);
        assert_eq!(audio.device_broken(), (true, false), "only the microphone's side");
    }

    /// The only microphone drops out of a call (a headset that lost its link). Before, nothing
    /// could stand in, and that ended the call with "Plug in a microphone".
    #[test]
    fn a_call_that_loses_its_only_microphone_goes_on_unheard_and_says_so() {
        let (mut audio, mut mic, mut speaker) = Audio::virtual_devices((48_000, 2), (48_000, 2));
        mic.deliver(&[0.5; 7200]);
        let mut frame = [0i16; FRAME_SAMPLES];
        assert!(audio.capture(&mut frame));
        assert_eq!(audio.notice(), (None, false));
        mic.unplug();
        assert_eq!(audio.device_broken(), (true, false));
        // What the reopen hands over when no microphone is listed.
        let fresh = Fresh::without_microphone();
        assert_eq!(fresh.sides(), (true, false), "the speaker is not touched");
        drop(audio.install(fresh));
        assert!(audio.unheard());
        assert_eq!(audio.device_broken(), (false, false), "nothing is left to reopen every tick");
        assert!(!audio.mic_running(), "and nothing to judge as a stream that never ran");
        assert!(!audio.capture(&mut frame), "nothing is captured, so nothing is sent");
        assert_eq!(audio.notice(), (Some(UNHEARD.to_owned()), true), "said for as long as it lasts");
        assert_eq!((audio.input.name.as_str(), audio.input.id.as_str()), ("", ""), "no device is named as in use");
        // The call still plays what the others say.
        for _ in 0..5 {
            audio.play(&[8_000; FRAME_SAMPLES]);
        }
        let mut heard = [0f32; 960];
        speaker.render(&mut heard);
        assert!(heard.iter().any(|sample| sample.abs() > 0.1), "the speaker went quiet with the microphone");
    }

    /// The microphone comes back (the route check finds a device where there was none): it is
    /// swapped in, and what it hears goes out again with no rejoin.
    #[test]
    fn a_microphone_that_comes_back_is_heard_again_without_a_rejoin() {
        let (mut audio, _gone, _speaker) = Audio::virtual_devices((48_000, 2), (48_000, 2));
        drop(audio.install(Fresh::without_microphone()));
        let mut frame = [0i16; FRAME_SAMPLES];
        assert!(!audio.capture(&mut frame));
        let (fresh, mut mic) = Fresh::virtual_mic((44_100, 1), &audio.health());
        // It is not the device open now (none is), so it is not dropped as the same one.
        let fresh = fresh.unless_same((&audio.input.id, &audio.output.id), (false, false));
        assert_eq!(fresh.sides(), (true, false));
        drop(audio.install(fresh));
        assert!(!audio.unheard());
        assert_eq!(audio.notice(), (None, false), "the notice goes with the trouble");
        // Opened paused; the next tick starts it, unless the call is muted.
        assert!(!audio.mic_running());
        audio.listen(true);
        assert!(audio.mic_running());
        mic.deliver(&[0.5; 3308]);
        assert!(audio.capture(&mut frame), "the returned microphone is not captured");
        assert!(frame[FRAME_SAMPLES - 1] > 16_000, "{}", frame[FRAME_SAMPLES - 1]);
    }

    /// A voice note or a microphone test wants the microphone itself: only a call goes on
    /// without one.
    #[test]
    fn only_a_call_does_without_a_microphone() {
        let call = Audio::empty(None, None, (true, true));
        assert!(call.unheard());
        let speaker_only = Audio::empty(None, None, (false, true));
        assert!(!speaker_only.unheard(), "a side that was never opened is not a missing one");
        assert_eq!(speaker_only.notice(), (None, false));
    }

    /// On a real machine: the automatic choice opens hardware, and both streams are seen
    /// running within the grace time. Plays silence. `cargo test -p mediad -- --ignored`.
    #[test]
    #[ignore = "opens this machine's microphone and speaker"]
    fn the_real_devices_open_and_are_seen_running() {
        if Audio::simulated() {
            return;
        }
        let audio = Audio::open(None, None).expect("the devices open");
        assert!(!audio.input.id.is_empty() && !audio.output.id.is_empty());
        tracing::warn!("in: {:?}\nout: {:?}", audio.input, audio.output);
        let started = Instant::now();
        while audio.counts().0 == 0 || audio.counts().1 == 0 {
            assert!(started.elapsed() < crate::pick::GRACE, "not running: {:?}", audio.counts());
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(audio.device_broken(), (false, false));
    }

    #[test]
    fn level_is_zero_for_silence_and_rises_with_loudness() {
        assert_eq!(level(&[0; 1920]), 0);
        let quiet = level(&[33; 1920]);
        let speech = level(&[3000; 1920]);
        let full = level(&[32767; 1920]);
        assert!(quiet < 5, "{quiet}");
        assert!((55..75).contains(&speech), "{speech}");
        assert_eq!(full, 99);
    }

    /// A USB sound adapter with a headset on it is hardware, whatever its name and its driver
    /// say: Linux lists one as "Virtual 7.1 Ch Sound". Before, "virtual" in either made it
    /// software.
    #[test]
    fn a_device_is_software_by_its_driver_as_by_its_name_and_virtual_alone_is_not() {
        let adapter = described("hw:CARD=1,DEV=0".into(), "Virtual 7.1 Ch Sound, USB Audio".into(), Some("hw:CARD=1,DEV=0"), DeviceType::Unknown, InterfaceType::Unknown);
        assert!(!adapter.is_virtual, "{adapter:?}");
        // A cable its person renamed: nothing in the name, the software in its driver.
        let cable = described("cable".into(), "Microphone".into(), Some("VB-Audio Virtual Cable"), DeviceType::Unknown, InterfaceType::Unknown);
        assert!(cable.is_virtual, "{cable:?}");
        // What the system says a device is comes before any name.
        assert!(described(String::new(), "Anything".into(), None, DeviceType::Virtual, InterfaceType::Virtual).is_virtual);
    }

    /// The stand-in file gives each side's devices by id, name and driver, and the default of
    /// each side. The driver is read as the name is. Text that is not such a file is refused.
    #[test]
    fn a_stand_in_file_gives_the_devices_and_the_default_of_each_side() {
        let file = r#"{
            "inputs": [{"id": "cable-in", "name": "Microphone", "driver": "VB-Audio Virtual Cable"}],
            "outputs": [{"id": "adapter", "name": "Virtual 7.1 Ch Sound, USB Audio"}],
            "default_input": "cable-in"
        }"#;
        let listed = stand_in_file(file).unwrap();
        assert!(listed.endpoints(true)[0].is_virtual, "by its driver, as by its name");
        assert!(!listed.endpoints(false)[0].is_virtual, "a headset whose name says virtual");
        assert_eq!(listed.default_id(true).as_deref(), Some("cable-in"));
        assert_eq!(listed.default_id(false), None, "nothing is named");
        // A device is at least an id and a name.
        assert!(stand_in_file(r#"{"inputs": [{"id": "in"}]}"#).is_err());
        assert!(stand_in_file("{").is_err());
    }
}
