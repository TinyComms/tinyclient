//! Every sound tinyclient makes (`docs/design/09-settings.md` §8): full-spectrum 48 kHz stereo
//! digital UI audio synthesized by `packaging/sounds/synth_ui.py`, embedded as compact Ogg Vorbis
//! assets in `assets/sounds/` and decoded natively in memory via `symphonia` (with studio-voiced
//! acoustic DSP synthesis as an offline fallback).
//!
//! All sounds are peak- and loudness-matched, loop seamlessly across bar boundaries (rings), and
//! have zero boundary clicks.

use protocol::Cue;
use std::f64::consts::TAU;

/// The notification, ring, and call-feedback sounds `mediad --sound` can play.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Sound {
    Pebble,
    Drop,
    Tap,
    Chime,
    Glass,
    Marimba,
    Bell,
    Felt,
    Grove,
    Mist,
    SoftRing,
    ClassicRing,
    Ripple,
    /// Dedicated outgoing calling tone (played while waiting for the other person to answer).
    Ringback,
    /// Immediate tactile chime when accepting an incoming call.
    CallAccept,
    /// Clean descending chime when declining or cancelling a call.
    CallDecline,
}

impl Sound {
    pub const ALL: [Sound; 16] = [
        Sound::Pebble,
        Sound::Drop,
        Sound::Tap,
        Sound::Chime,
        Sound::Glass,
        Sound::Marimba,
        Sound::Bell,
        Sound::Felt,
        Sound::Grove,
        Sound::Mist,
        Sound::SoftRing,
        Sound::ClassicRing,
        Sound::Ripple,
        Sound::Ringback,
        Sound::CallAccept,
        Sound::CallDecline,
    ];

    /// The seven sounds shipped as CAF files in the macOS app bundle. The rest are played by
    /// chatd through `mediad --sound` on every platform.
    pub const BUNDLED: [Sound; 7] = [
        Sound::Pebble,
        Sound::Drop,
        Sound::Tap,
        Sound::Chime,
        Sound::Glass,
        Sound::SoftRing,
        Sound::ClassicRing,
    ];

    /// The file stem: `tinyclient-<name>.caf`, prefixed so it cannot meet a system sound.
    /// `None` for a sound with no bundled macOS CAF file.
    pub fn file(self) -> Option<&'static str> {
        Some(match self {
            Sound::Pebble => "tinyclient-pebble",
            Sound::Drop => "tinyclient-drop",
            Sound::Tap => "tinyclient-tap",
            Sound::Chime => "tinyclient-chime",
            Sound::Glass => "tinyclient-glass",
            Sound::SoftRing => "tinyclient-soft-ring",
            Sound::ClassicRing => "tinyclient-classic-ring",
            Sound::Marimba
            | Sound::Bell
            | Sound::Felt
            | Sound::Grove
            | Sound::Mist
            | Sound::Ripple
            | Sound::Ringback
            | Sound::CallAccept
            | Sound::CallDecline => return None,
        })
    }

    /// The sound a settings or call-lifecycle word names.
    pub fn from_word(word: &str) -> Option<Sound> {
        Some(match word {
            "pebble" => Sound::Pebble,
            "drop" => Sound::Drop,
            "tap" => Sound::Tap,
            "chime" => Sound::Chime,
            "glass" => Sound::Glass,
            "marimba" => Sound::Marimba,
            "bell" => Sound::Bell,
            "felt" => Sound::Felt,
            "grove" => Sound::Grove,
            "mist" => Sound::Mist,
            "soft_ring" => Sound::SoftRing,
            "classic_ring" => Sound::ClassicRing,
            "ripple" => Sound::Ripple,
            "ringback" => Sound::Ringback,
            "call_accept" => Sound::CallAccept,
            "call_decline" => Sound::CallDecline,
            _ => return None,
        })
    }

    pub fn ring(self) -> bool {
        matches!(
            self,
            Sound::SoftRing | Sound::ClassicRing | Sound::Ripple | Sound::Ringback
        )
    }

    /// Nominal length in seconds and peak ceiling in dBFS. Half a decibel under the design's limits
    /// (-14 and -10) so IMA4 encoding cannot lift a peak past the ceiling.
    pub fn shape(self) -> (f64, f64) {
        match self {
            Sound::Pebble => (0.24, -14.5),
            Sound::Drop => (0.26, -14.5),
            Sound::Tap => (0.14, -14.5),
            Sound::Chime => (0.46, -14.5),
            Sound::Glass => (0.44, -14.5),
            Sound::Marimba => (0.38, -14.5),
            Sound::Bell => (0.48, -14.5),
            Sound::Felt => (0.30, -14.5),
            Sound::Grove => (0.37, -14.5),
            Sound::Mist => (0.52, -14.5),
            Sound::SoftRing => (3.25, -10.5),
            Sound::ClassicRing => (3.20, -10.5),
            Sound::Ripple => (3.25, -10.5),
            Sound::Ringback => (3.00, -10.5),
            Sound::CallAccept => (0.32, -14.5),
            Sound::CallDecline => (0.30, -14.5),
        }
    }
}

/// The message sounds' average level, whole file, in dBFS, so picking another sound does not
/// make notifications suddenly louder or quieter.
pub const MESSAGE_RMS_DB: f64 = -32.;

/// The level of `samples` in dBFS, by their root mean square.
pub fn rms_db(samples: &[f32]) -> f64 {
    let sum: f64 = samples.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
    10. * (sum / samples.len().max(1) as f64).log10()
}

/// The peak of an in-call cue at 100 % of its volume: sits cleanly under speech.
pub const CUE_PEAK_DB: f64 = -20.;

/// An exponential decay that reaches -60 dB `over` seconds after `from`.
fn decay(t: f64, from: f64, over: f64) -> f64 {
    if t < from {
        return 1.;
    }
    (0.001f64.ln() * (t - from) / over.max(1e-4)).exp()
}

/// A smooth S-curve attack over `attack` seconds (no sharp slope click).
fn rise(t: f64, attack: f64) -> f64 {
    if attack <= 0. {
        return 1.;
    }
    let u = (t / attack).clamp(0., 1.);
    0.5 - 0.5 * (std::f64::consts::PI * u).cos()
}

/// A raised-cosine window over `length` with `fade` edges.
fn edges(t: f64, length: f64, fade: f64) -> f64 {
    if t < 0. || t > length {
        return 0.;
    }
    let ramp = |x: f64| 0.5 - 0.5 * (std::f64::consts::PI * (x / fade).min(1.)).cos();
    ramp(t) * ramp(length - t)
}

/// Soft analog-style saturation that adds subtle even/odd warmth without harsh clipping.
fn warm_drive(x: f64, drive: f64) -> f64 {
    (x * drive).tanh() / drive.tanh().max(1e-6)
}

/// A 2-pole (biquad) Butterworth filter, the RBJ cookbook's.
struct Biquad {
    b: [f64; 3],
    a: [f64; 2],
    x: [f64; 2],
    y: [f64; 2],
}

impl Biquad {
    fn new(hertz: f64, rate: f64, high: bool) -> Biquad {
        let w = TAU * hertz.min(rate * 0.45) / rate;
        let (sin, cos) = w.sin_cos();
        let alpha = sin / (2. * std::f64::consts::FRAC_1_SQRT_2);
        let a0 = 1. + alpha;
        let b = if high {
            [(1. + cos) / 2., -(1. + cos), (1. + cos) / 2.]
        } else {
            [(1. - cos) / 2., 1. - cos, (1. - cos) / 2.]
        };
        Biquad {
            b: b.map(|b| b / a0),
            a: [-2. * cos / a0, (1. - alpha) / a0],
            x: [0.; 2],
            y: [0.; 2],
        }
    }

    fn run(&mut self, x: f64) -> f64 {
        let y = self.b[0] * x + self.b[1] * self.x[0] + self.b[2] * self.x[1]
            - self.a[0] * self.y[0]
            - self.a[1] * self.y[1];
        self.x = [x, self.x[0]];
        self.y = [y, self.y[0]];
        y
    }
}

/// Compact damped Schroeder room reverb: 4 comb filters into 2 allpass diffusers.
/// Gives studio air and natural acoustic depth without muddying short cues.
fn room_reverb(samples: &mut [f64], rate: f64, wet: f64, decay_gain: f64) {
    if wet <= 0. || samples.is_empty() {
        return;
    }
    let scale = rate / 48_000.;
    let comb_lens = [1_116, 1_188, 1_277, 1_356].map(|n| ((n as f64 * scale).round() as usize).max(16));
    let ap_lens = [225, 341].map(|n| ((n as f64 * scale).round() as usize).max(8));

    let mut combs: Vec<(Vec<f64>, usize, f64)> = comb_lens.into_iter().map(|n| (vec![0.; n], 0, 0.)).collect();
    let mut aps: Vec<(Vec<f64>, usize)> = ap_lens.into_iter().map(|n| (vec![0.; n], 0)).collect();
    let damp = 0.32;

    for sample in samples.iter_mut() {
        let dry = *sample;
        let mut acc = 0.;
        for (buf, idx, lp) in &mut combs {
            let out = buf[*idx];
            *lp = out * (1. - damp) + *lp * damp;
            buf[*idx] = dry + *lp * decay_gain;
            *idx = (*idx + 1) % buf.len();
            acc += out;
        }
        let mut diffused = acc * 0.25;
        for (buf, idx) in &mut aps {
            let delayed = buf[*idx];
            let v = diffused + delayed * 0.5;
            buf[*idx] = v;
            *idx = (*idx + 1) % buf.len();
            diffused = delayed - 0.5 * v;
        }
        *sample = dry * (1. - wet) + diffused * wet;
    }
}

/// Keeps a laptop speaker's clean band: nothing muddy under 300 Hz, nothing shrill over 6 kHz.
/// Two 2-pole sections per edge (4-pole, 24 dB/octave).
fn band(samples: &mut [f64], rate: f64) {
    let mut filters = [
        Biquad::new(300., rate, true),
        Biquad::new(300., rate, true),
        Biquad::new(6_000., rate, false),
        Biquad::new(6_000., rate, false),
    ];
    for sample in samples.iter_mut() {
        *sample = filters.iter_mut().fold(*sample, |x, filter| filter.run(x));
    }
}

/// Scales so the loudest sample sits at `db` dBFS.
fn normalise(samples: &mut [f64], db: f64) {
    let peak = samples.iter().fold(0f64, |peak, s| peak.max(s.abs()));
    if peak > 0. {
        let gain = 10f64.powf(db / 20.) / peak;
        samples.iter_mut().for_each(|s| *s *= gain);
    }
}

/// Soft-fades the start and end of `samples` so nothing ever clicks.
fn polish_edges(samples: &mut [f64], rate: f64, head_s: f64, tail_s: f64) {
    let count = samples.len();
    let head = ((head_s * rate) as usize).min(count);
    for (k, s) in samples[..head].iter_mut().enumerate() {
        let u = (k + 1) as f64 / head.max(1) as f64;
        *s *= 0.5 - 0.5 * (std::f64::consts::PI * u).cos();
    }
    let tail = ((tail_s * rate) as usize).min(count);
    for (k, s) in samples[count - tail..].iter_mut().enumerate() {
        let u = 1. - (k + 1) as f64 / tail.max(1) as f64;
        *s *= 0.5 - 0.5 * (std::f64::consts::PI * u).cos();
    }
}

/// Acoustic instrument timbres for layered note synthesis.
#[derive(Clone, Copy)]
enum Timbre {
    /// Warm electric piano / Rhodes tine: round fundamental, soft chorus, quick bell bark.
    Rhodes,
    /// Struck rosewood marimba bar: woody 4th-harmonic knock, pure warm fundamental.
    Marimba,
    /// Kalimba / thumb piano: crisp plucked attack, sparkling 2nd + 2.95x metal tine overtone.
    Kalimba,
    /// Crystalline glass / celesta: clear pure tone with delicate airy shimmer partials.
    Glass,
    /// Warm bronze bell: resonant hum + shimmering inharmonic partials closing over time.
    Bell,
    /// Tactile damped woodblock / soft switch click (mute, unmute, PTT).
    WoodPop,
}

/// Adds one rich acoustic note into `out` starting at `start` seconds.
fn add_note(
    out: &mut [f64],
    rate: f64,
    start: f64,
    freq: f64,
    dur: f64,
    amp: f64,
    timbre: Timbre,
    pitch_end: Option<(f64, f64)>,
) {
    let start_idx = (start * rate).round().max(0.) as usize;
    let end_idx = ((start + dur) * rate).round().min(out.len() as f64) as usize;
    if start_idx >= end_idx {
        return;
    }
    let mut phase_a = 0.0f64;
    let mut phase_b = 0.0f64;
    for (i, slot) in out[start_idx..end_idx].iter_mut().enumerate() {
        let t = i as f64 / rate;
        let f = match pitch_end {
            Some((to, glide_s)) => freq + (to - freq) * (t / glide_s.max(1e-4)).clamp(0., 1.),
            None => freq,
        };
        phase_a = (phase_a + TAU * f / rate) % TAU;
        // Twin chorus voice detuned slightly (+0.22%) for lush stereo-like warmth in mono.
        phase_b = (phase_b + TAU * f * 1.0022 / rate) % TAU;

        let val = match timbre {
            Timbre::Rhodes => {
                let env = rise(t, 0.005) * decay(t, 0.005, dur * 0.92);
                let body = 0.68 * phase_a.sin() + 0.32 * phase_b.sin();
                let second = 0.24 * (2. * phase_a).sin() * decay(t, 0., (dur * 0.35).min(0.22));
                let tine = 0.14 * (TAU * f * 3.01 * t).sin() * decay(t, 0., 0.055);
                let knock = 0.08 * (TAU * f * 5.0 * t).sin() * decay(t, 0., 0.018);
                warm_drive(body + second + tine + knock, 1.35) * env
            }
            Timbre::Marimba => {
                let env = rise(t, 0.0025) * decay(t, 0.0025, dur * 0.85);
                let body = 0.80 * phase_a.sin() + 0.20 * phase_b.sin();
                // Rosewood bar's signature 4th-harmonic woody strike that vanishes quickly.
                let wood = 0.30 * (TAU * f * 4.0 * t).sin() * decay(t, 0., 0.042);
                let warmth = 0.14 * (2. * phase_a).sin() * decay(t, 0., 0.09);
                warm_drive(body + wood + warmth, 1.25) * env
            }
            Timbre::Kalimba => {
                let env = rise(t, 0.002) * decay(t, 0.002, dur * 0.88);
                let body = 0.72 * phase_a.sin() + 0.28 * phase_b.sin();
                let tine = 0.26 * (TAU * f * 2.93 * t).sin() * decay(t, 0., 0.085);
                let pluck = 0.18 * (2. * phase_a).sin() * decay(t, 0., 0.035);
                warm_drive(body + tine + pluck, 1.2) * env
            }
            Timbre::Glass => {
                let env = rise(t, 0.003) * decay(t, 0.003, dur * 0.95);
                let body = 0.74 * phase_a.sin() + 0.26 * phase_b.sin();
                let shimmer = 0.22 * (TAU * f * 2.756 * t).sin() * decay(t, 0., dur * 0.45);
                let air = 0.08 * (TAU * f * 2.0 * t).sin() * decay(t, 0., dur * 0.55);
                (body + shimmer + air) * env
            }
            Timbre::Bell => {
                let env = rise(t, 0.004) * decay(t, 0.004, dur * 0.96);
                let idx = 1.45 * decay(t, 0., dur * 0.55) + 0.08;
                let fm_bell = (phase_a + idx * (TAU * f * 1.414 * t).sin()).sin();
                let hum = 0.26 * (TAU * f * 0.5 * t).sin() * decay(t, 0., dur);
                let third = 0.12 * (TAU * f * 1.5 * t).sin() * decay(t, 0., dur * 0.4);
                (0.75 * fm_bell + hum + third) * env
            }
            Timbre::WoodPop => {
                let env = rise(t, 0.0018) * decay(t, 0.0018, dur * 0.85);
                let idx = 1.1 * decay(t, 0., 0.022);
                let pop = (phase_a + idx * (TAU * f * 1.48 * t).sin()).sin();
                let sub = 0.25 * (2. * phase_a).sin() * decay(t, 0., 0.025);
                warm_drive(pop + sub, 1.4) * env
            }
        };
        let tail_cut = edges(t, dur, 0.004);
        *slot += val * amp * tail_cut;
    }
}

/// Resamples one channel from `src_rate` to `dst_rate` using 4-point Catmull-Rom interpolation.
fn resample_channel(mono: &[f32], src_rate: u32, dst_rate: u32) -> Vec<f32> {
    if src_rate == dst_rate || mono.is_empty() {
        return mono.to_vec();
    }
    let out_len = ((mono.len() as f64) * f64::from(dst_rate) / f64::from(src_rate)).round().max(1.) as usize;
    let last = mono.len() - 1;
    let mut resampled = Vec::with_capacity(out_len);
    for i in 0..out_len {
        let pos = (i as f64) * f64::from(src_rate) / f64::from(dst_rate);
        let idx = pos.floor() as isize;
        let t = (pos - idx as f64) as f32;
        let sample = |k: isize| mono[k.clamp(0, last as isize) as usize];
        let (y0, y1, y2, y3) = (sample(idx - 1), sample(idx), sample(idx + 1), sample(idx + 2));
        let a0 = -0.5 * y0 + 1.5 * y1 - 1.5 * y2 + 0.5 * y3;
        let a1 = y0 - 2.5 * y1 + 2.0 * y2 - 0.5 * y3;
        let a2 = -0.5 * y0 + 0.5 * y2;
        let a3 = y1;
        resampled.push(((a0 * t + a1) * t + a2) * t + a3);
    }
    resampled
}

/// Decodes an embedded audio asset (OGG, MP3, WAV, FLAC) into interleaved stereo `f32` samples
/// (`[L0, R0, L1, R1, ...]`) at `rate`. Mono assets are duplicated cleanly across L and R.
pub fn decode_embedded_stereo(bytes: &[u8], rate: u32, hint_ext: &str) -> Option<Vec<f32>> {
    use std::io::Cursor;
    use symphonia::core::audio::SampleBuffer;
    use symphonia::core::codecs::{DecoderOptions, CODEC_TYPE_NULL};
    use symphonia::core::formats::FormatOptions;
    use symphonia::core::io::MediaSourceStream;
    use symphonia::core::meta::MetadataOptions;
    use symphonia::core::probe::Hint;

    let mut hint = Hint::new();
    if !hint_ext.is_empty() {
        hint.with_extension(hint_ext);
    }
    let mss = MediaSourceStream::new(Box::new(Cursor::new(bytes.to_vec())), Default::default());
    let probed = symphonia::default::get_probe()
        .format(&hint, mss, &FormatOptions { enable_gapless: true, ..Default::default() }, &MetadataOptions::default())
        .ok()?;
    let mut format = probed.format;
    let track = format
        .tracks()
        .iter()
        .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)?;
    let track_id = track.id;
    let src_rate = track.codec_params.sample_rate.unwrap_or(rate);
    let mut decoder = symphonia::default::get_codecs()
        .make(&track.codec_params, &DecoderOptions::default())
        .ok()?;

    let mut left = Vec::new();
    let mut right = Vec::new();
    while let Ok(packet) = format.next_packet() {
        if packet.track_id() != track_id {
            continue;
        }
        let Ok(decoded) = decoder.decode(&packet) else {
            continue;
        };
        let spec = *decoded.spec();
        let channels = spec.channels.count().max(1);
        let mut buf = SampleBuffer::<f32>::new(decoded.capacity() as u64, spec);
        buf.copy_interleaved_ref(decoded);
        for frame in buf.samples().chunks(channels) {
            if channels == 1 {
                left.push(frame[0]);
                right.push(frame[0]);
            } else {
                left.push(frame[0]);
                right.push(frame[1]);
            }
        }
    }
    if left.is_empty() {
        return None;
    }
    let (l, r) = if src_rate == rate {
        (left, right)
    } else {
        (resample_channel(&left, src_rate, rate), resample_channel(&right, src_rate, rate))
    };
    let n = l.len().min(r.len());
    let mut interleaved = Vec::with_capacity(n * 2);
    for i in 0..n {
        interleaved.push(l[i]);
        interleaved.push(r[i]);
    }
    Some(interleaved)
}

/// Decodes an embedded audio asset (OGG, MP3, WAV, FLAC) into mono `f32` samples at `rate`.
pub fn decode_embedded(bytes: &[u8], rate: u32, hint_ext: &str) -> Option<Vec<f32>> {
    let stereo = decode_embedded_stereo(bytes, rate, hint_ext)?;
    Some(stereo.chunks_exact(2).map(|lr| (lr[0] + lr[1]) * 0.5).collect())
}

fn embedded_sound_bytes(sound: Sound) -> &'static [u8] {
    match sound {
        Sound::Pebble => include_bytes!("../assets/sounds/pebble.ogg"),
        Sound::Drop => include_bytes!("../assets/sounds/drop.ogg"),
        Sound::Tap => include_bytes!("../assets/sounds/tap.ogg"),
        Sound::Chime => include_bytes!("../assets/sounds/chime.ogg"),
        Sound::Glass => include_bytes!("../assets/sounds/glass.ogg"),
        Sound::Marimba => include_bytes!("../assets/sounds/marimba.ogg"),
        Sound::Bell => include_bytes!("../assets/sounds/bell.ogg"),
        Sound::Felt => include_bytes!("../assets/sounds/felt.ogg"),
        Sound::Grove => include_bytes!("../assets/sounds/grove.ogg"),
        Sound::Mist => include_bytes!("../assets/sounds/mist.ogg"),
        Sound::SoftRing => include_bytes!("../assets/sounds/soft_ring.ogg"),
        Sound::ClassicRing => include_bytes!("../assets/sounds/classic_ring.ogg"),
        Sound::Ripple => include_bytes!("../assets/sounds/ripple.ogg"),
        Sound::Ringback => include_bytes!("../assets/sounds/ringback.ogg"),
        Sound::CallAccept => include_bytes!("../assets/sounds/call_accept.ogg"),
        Sound::CallDecline => include_bytes!("../assets/sounds/call_decline.ogg"),
    }
}

fn embedded_cue_bytes(cue: Cue) -> &'static [u8] {
    match cue {
        Cue::Joined => include_bytes!("../assets/sounds/cue_joined.ogg"),
        Cue::Left => include_bytes!("../assets/sounds/cue_left.ogg"),
        Cue::Muted => include_bytes!("../assets/sounds/cue_muted.ogg"),
        Cue::Unmuted => include_bytes!("../assets/sounds/cue_unmuted.ogg"),
        Cue::Deafened => include_bytes!("../assets/sounds/cue_deafened.ogg"),
        Cue::Undeafened => include_bytes!("../assets/sounds/cue_undeafened.ogg"),
        Cue::Lost => include_bytes!("../assets/sounds/cue_lost.ogg"),
        Cue::Back => include_bytes!("../assets/sounds/cue_back.ogg"),
        Cue::Moved => include_bytes!("../assets/sounds/cue_moved.ogg"),
        Cue::Disconnected => include_bytes!("../assets/sounds/cue_disconnected.ogg"),
        Cue::ShareStarted => include_bytes!("../assets/sounds/cue_share_started.ogg"),
        Cue::ShareStopped => include_bytes!("../assets/sounds/cue_share_stopped.ogg"),
        Cue::VideoStarted => include_bytes!("../assets/sounds/cue_video_started.ogg"),
        Cue::VideoStopped => include_bytes!("../assets/sounds/cue_video_stopped.ogg"),
        Cue::ViewerJoined => include_bytes!("../assets/sounds/cue_viewer_joined.ogg"),
        Cue::ViewerLeft => include_bytes!("../assets/sounds/cue_viewer_left.ogg"),
        Cue::PttOn => include_bytes!("../assets/sounds/cue_ptt_on.ogg"),
        Cue::PttOff => include_bytes!("../assets/sounds/cue_ptt_off.ogg"),
        Cue::RecordingStarted => include_bytes!("../assets/sounds/cue_recording_started.ogg"),
        Cue::Test => include_bytes!("../assets/sounds/cue_test.ogg"),
    }
}

/// Soft-fades the start and end of an interleaved stereo buffer so nothing clicks.
fn polish_stereo_edges(samples: &mut [f32], rate: f64, head_s: f64, tail_s: f64) {
    let frames = samples.len() / 2;
    if frames == 0 {
        return;
    }
    let head = ((head_s * rate) as usize).min(frames);
    for k in 0..head {
        let u = (k + 1) as f64 / head.max(1) as f64;
        let g = (0.5 - 0.5 * (std::f64::consts::PI * u).cos()) as f32;
        samples[k * 2] *= g;
        samples[k * 2 + 1] *= g;
    }
    let tail = ((tail_s * rate) as usize).min(frames);
    for k in 0..tail {
        let u = 1. - (k + 1) as f64 / tail.max(1) as f64;
        let g = (0.5 - 0.5 * (std::f64::consts::PI * u).cos()) as f32;
        let idx = (frames - tail + k) * 2;
        samples[idx] *= g;
        samples[idx + 1] *= g;
    }
}

/// Scales an interleaved stereo (or mono) `f32` buffer so its peak sits at `db` dBFS.
fn normalise_f32(samples: &mut [f32], db: f64) {
    let peak = samples.iter().fold(0f64, |m, &s| m.max(f64::from(s.abs())));
    if peak > 0. {
        let gain = (10f64.powf(db / 20.) / peak) as f32;
        for s in samples.iter_mut() {
            *s *= gain;
        }
    }
}

/// A notification, ring, or call-lifecycle sound at `rate`, interleaved stereo (`[L, R, ...]`),
/// full studio bandwidth, mastered to its peak ceiling.
pub fn sound_stereo(sound: Sound, rate: u32) -> Vec<f32> {
    let (length, peak) = sound.shape();
    let r = f64::from(rate);
    if let Some(mut stereo) = decode_embedded_stereo(embedded_sound_bytes(sound), rate, "ogg") {
        if !sound.ring() {
            polish_stereo_edges(&mut stereo, r, 0.002, 0.006);
        }
        normalise_f32(&mut stereo, peak);
        return stereo;
    }
    // Offline synthetic fallback (mono duplicated to stereo).
    let count = (length * r).round() as usize;
    let mut samples = synth_sound(sound, r, count);
    band(&mut samples, r);
    normalise(&mut samples, peak);
    polish_edges(&mut samples, r, 0.002, 0.006);
    samples.into_iter().flat_map(|s| [s as f32, s as f32]).collect()
}

/// A notification, ring, or call-lifecycle sound at `rate`, mono, mastered to its peak ceiling.
/// Used for macOS `.caf` bundling (`Sound::BUNDLED`) and mono WAV export.
pub fn sound(sound: Sound, rate: u32) -> Vec<f32> {
    let (_, peak) = sound.shape();
    let stereo = sound_stereo(sound, rate);
    let mut mono: Vec<f32> = stereo.chunks_exact(2).map(|lr| (lr[0] + lr[1]) * 0.5).collect();
    normalise_f32(&mut mono, peak);
    mono
}

fn synth_sound(sound: Sound, r: f64, count: usize) -> Vec<f64> {
    let mut samples = vec![0f64; count];
    match sound {
        Sound::Pebble => {
            // Warm tactile water-smoothed marimba + Rhodes glow with subtle pitch settle.
            add_note(&mut samples, r, 0.0, 698.46, 0.24, 0.72, Timbre::Marimba, Some((659.25, 0.05)));
            add_note(&mut samples, r, 0.065, 987.77, 0.29, 0.90, Timbre::Rhodes, Some((976.0, 0.14)));
            room_reverb(&mut samples, r, 0.16, 0.52);
        }
        Sound::Drop => {
            // Smooth liquid kalimba droplet: round descending glide + airy harmonic halo.
            add_note(&mut samples, r, 0.0, 1_174.66, 0.26, 0.95, Timbre::Kalimba, Some((659.25, 0.055)));
            add_note(&mut samples, r, 0.025, 1_318.51, 0.22, 0.35, Timbre::Glass, None);
            room_reverb(&mut samples, r, 0.14, 0.48);
        }
        Sound::Tap => {
            // Crisp, ultra-clean studio woodblock double-tap (zero harshness).
            add_note(&mut samples, r, 0.0, 987.77, 0.085, 0.92, Timbre::WoodPop, Some((880.0, 0.025)));
            add_note(&mut samples, r, 0.032, 1_318.51, 0.10, 0.45, Timbre::Marimba, None);
        }
        Sound::Chime => {
            // Bright uplifting celesta-Rhodes two-note sparkle (G5 → D6 with B5 glow).
            add_note(&mut samples, r, 0.0, 783.99, 0.36, 0.80, Timbre::Rhodes, None);
            add_note(&mut samples, r, 0.085, 1_174.66, 0.39, 0.95, Timbre::Glass, None);
            add_note(&mut samples, r, 0.095, 987.77, 0.34, 0.40, Timbre::Rhodes, None);
            room_reverb(&mut samples, r, 0.22, 0.58);
        }
        Sound::Glass => {
            // Crystalline studio celesta strike with gentle harmonic shimmer.
            add_note(&mut samples, r, 0.0, 1_318.51, 0.42, 0.85, Timbre::Glass, None);
            add_note(&mut samples, r, 0.045, 1_760.0, 0.39, 0.55, Timbre::Glass, None);
            room_reverb(&mut samples, r, 0.20, 0.58);
        }
        Sound::Marimba => {
            // Warm rosewood fifths: E5 → B5 → E6 gentle mallet cadence.
            add_note(&mut samples, r, 0.0, 659.25, 0.28, 0.85, Timbre::Marimba, None);
            add_note(&mut samples, r, 0.095, 987.77, 0.33, 0.95, Timbre::Marimba, None);
            add_note(&mut samples, r, 0.18, 1_318.51, 0.25, 0.48, Timbre::Kalimba, None);
            room_reverb(&mut samples, r, 0.18, 0.54);
        }
        Sound::Bell => {
            // Resonant warm studio bronze bell with octave body.
            add_note(&mut samples, r, 0.0, 880.0, 0.49, 0.92, Timbre::Bell, None);
            add_note(&mut samples, r, 0.012, 1_318.51, 0.40, 0.32, Timbre::Glass, None);
            room_reverb(&mut samples, r, 0.22, 0.60);
        }
        Sound::Felt => {
            // One soft D5 with a damped attack and a little soundboard resonance.
            add_note(&mut samples, r, 0.0, 587.33, 0.30, 0.90, Timbre::Rhodes, None);
            for (i, sample) in samples.iter_mut().enumerate() {
                *sample *= rise(i as f64 / r, 0.012);
            }
            room_reverb(&mut samples, r, 0.10, 0.40);
        }
        Sound::Grove => {
            // Two hollow bamboo taps, A5 down to E5.
            for (at, note) in [(0.0, 880.0), (0.120, 659.25)] {
                add_note(&mut samples, r, at, note, 0.24, 0.85, Timbre::Marimba, None);
                add_note(&mut samples, r, at, note, 0.09, 0.18, Timbre::WoodPop, None);
            }
            room_reverb(&mut samples, r, 0.08, 0.36);
        }
        Sound::Mist => {
            // An E5 bell with a soft B5 shimmer.
            add_note(&mut samples, r, 0.0, 659.25, 0.52, 0.64, Timbre::Bell, None);
            add_note(&mut samples, r, 0.055, 987.77, 0.46, 0.55, Timbre::Glass, None);
            room_reverb(&mut samples, r, 0.26, 0.60);
        }
        Sound::SoftRing => {
            // Rich, joyful Discord-inspired modern incoming ringtone (4.0s):
            // Two airy Rhodes + kalimba rising add9 phrases with sparkling harmonic resolve.
            for phrase in [0.0, 1.95] {
                let notes = [
                    (0.00, 523.25, 0.70, 0.72, Timbre::Rhodes),   // C5
                    (0.12, 659.25, 0.72, 0.78, Timbre::Rhodes),   // E5
                    (0.24, 783.99, 0.78, 0.84, Timbre::Kalimba),  // G5
                    (0.36, 987.77, 0.88, 0.88, Timbre::Rhodes),   // B5
                    (0.50, 1_174.66, 1.05, 0.75, Timbre::Glass),  // D6 (Cmaj9 sparkle)
                    (0.76, 987.77, 0.80, 0.62, Timbre::Rhodes),   // B5 resolve
                    (0.92, 1_046.50, 0.95, 0.80, Timbre::Kalimba),// C6
                ];
                for (dt, hz, dur, amp, timbre) in notes {
                    add_note(&mut samples, r, phrase + dt, hz, dur, amp, timbre, None);
                }
            }
            room_reverb(&mut samples, r, 0.26, 0.66);
        }
        Sound::ClassicRing => {
            // Refined modern studio acoustic phone ring (4.0s): warm dual-bell trill with harmonic body.
            for burst_at in [0.0, 2.0] {
                for n in 0..count {
                    let t = n as f64 / r - burst_at;
                    if !(0. ..1.05).contains(&t) {
                        continue;
                    }
                    let env = edges(t, 1.05, 0.025);
                    let trill = 1. - 0.55 * (0.5 + 0.5 * (TAU * 18. * t).cos());
                    let bell = 0.55 * (TAU * 523.25 * t).sin()
                        + 0.45 * (TAU * 659.25 * t).sin()
                        + 0.25 * (TAU * 1_046.5 * t).sin()
                        + 0.14 * (TAU * 1_567.98 * t).sin();
                    samples[n] += warm_drive(bell, 1.2) * trill * env * 0.7;
                }
                add_note(&mut samples, r, burst_at, 1_046.5, 0.45, 0.35, Timbre::Bell, None);
                add_note(&mut samples, r, burst_at + 0.5, 1_318.51, 0.45, 0.28, Timbre::Bell, None);
            }
            room_reverb(&mut samples, r, 0.20, 0.58);
        }
        Sound::Ripple => {
            // Lush cascading kalimba + glass water-ripple ringtone (4.0s).
            let drops = [
                (0.00, 880.00, 1.4, 0.82, Timbre::Kalimba),
                (0.28, 1_174.66, 1.3, 0.68, Timbre::Glass),
                (0.56, 783.99, 1.5, 0.80, Timbre::Rhodes),
                (0.88, 659.25, 1.6, 0.78, Timbre::Kalimba),
                (1.90, 987.77, 1.3, 0.78, Timbre::Kalimba),
                (2.18, 1_318.51, 1.2, 0.62, Timbre::Glass),
                (2.46, 880.00, 1.4, 0.82, Timbre::Rhodes),
            ];
            for (dt, hz, dur, amp, timbre) in drops {
                add_note(&mut samples, r, dt, hz, dur, amp, timbre, None);
            }
            room_reverb(&mut samples, r, 0.30, 0.68);
        }
        Sound::Ringback => {
            // Signature outgoing calling sound (3.2s): warm, modern, melodic pulsing cadence
            // inspired by Discord's outgoing call ring — calm, unmistakable, never shrill.
            // Two-bar gentle Rhodes + marimba pulse (D5 → F#5 → A5 → E5 → A5) with soft shimmer.
            let notes = [
                (0.00, 587.33, 0.65, 0.76, Timbre::Rhodes),   // D5
                (0.18, 739.99, 0.65, 0.80, Timbre::Rhodes),   // F#5
                (0.36, 880.00, 0.90, 0.86, Timbre::Marimba),  // A5
                (0.38, 1_174.66, 0.85, 0.35, Timbre::Glass),  // D6 soft shimmer
                (0.95, 659.25, 0.60, 0.70, Timbre::Rhodes),   // E5
                (1.13, 880.00, 0.85, 0.82, Timbre::Rhodes),   // A5
                (1.32, 1_108.73, 1.15, 0.78, Timbre::Kalimba),// C#6 warm maj7 lift
                (1.34, 587.33, 1.10, 0.42, Timbre::Rhodes),   // D5 warm bed
            ];
            for (dt, hz, dur, amp, timbre) in notes {
                add_note(&mut samples, r, dt, hz, dur, amp, timbre, None);
            }
            room_reverb(&mut samples, r, 0.28, 0.66);
        }
        Sound::CallAccept => {
            // Crisp, joyful, immediate ascending triad pop (C5 → E5 → G5 → C6).
            add_note(&mut samples, r, 0.00, 523.25, 0.14, 0.72, Timbre::Marimba, None);
            add_note(&mut samples, r, 0.05, 659.25, 0.16, 0.80, Timbre::Rhodes, None);
            add_note(&mut samples, r, 0.10, 783.99, 0.18, 0.86, Timbre::Rhodes, None);
            add_note(&mut samples, r, 0.145, 1_046.50, 0.15, 0.92, Timbre::Kalimba, None);
            room_reverb(&mut samples, r, 0.16, 0.50);
        }
        Sound::CallDecline => {
            // Clean, decisive descending warm wood/Rhodes cadence (G5 → Eb5 → C5).
            add_note(&mut samples, r, 0.00, 783.99, 0.14, 0.80, Timbre::Marimba, None);
            add_note(&mut samples, r, 0.075, 622.25, 0.16, 0.82, Timbre::Rhodes, None);
            add_note(&mut samples, r, 0.15, 523.25, 0.17, 0.88, Timbre::Marimba, Some((493.88, 0.09)));
            room_reverb(&mut samples, r, 0.15, 0.48);
        }
    }
    samples
}

/// An in-call cue at `rate`, interleaved stereo (`[L, R, ...]`), full studio bandwidth,
/// peaking at [`CUE_PEAK_DB`] so it sits cleanly under live speech.
pub fn cue_stereo(cue: Cue, rate: u32) -> Vec<f32> {
    let r = f64::from(rate);
    if let Some(mut stereo) = decode_embedded_stereo(embedded_cue_bytes(cue), rate, "ogg") {
        polish_stereo_edges(&mut stereo, r, 0.0015, 0.004);
        normalise_f32(&mut stereo, CUE_PEAK_DB);
        return stereo;
    }
    let length = match cue {
        Cue::Joined | Cue::Test => 0.26,
        Cue::Left => 0.24,
        Cue::Muted | Cue::Unmuted => 0.14,
        Cue::Deafened | Cue::Undeafened => 0.19,
        Cue::Lost | Cue::Back => 0.26,
        Cue::Moved => 0.22,
        Cue::Disconnected => 0.30,
        Cue::ShareStarted => 0.32,
        Cue::ShareStopped => 0.26,
        Cue::VideoStarted => 0.22,
        Cue::VideoStopped => 0.20,
        Cue::ViewerJoined => 0.24,
        Cue::ViewerLeft => 0.20,
        Cue::PttOn | Cue::PttOff => 0.075,
        Cue::RecordingStarted => 0.28,
    };
    let count = (length * r).round() as usize;
    let mut samples = synth_cue(cue, r, count);
    band(&mut samples, r);
    normalise(&mut samples, CUE_PEAK_DB);
    polish_edges(&mut samples, r, 0.002, 0.005);
    samples.into_iter().flat_map(|s| [s as f32, s as f32]).collect()
}

/// An in-call cue at `rate`, mono, peaking at [`CUE_PEAK_DB`].
/// Every cue has its own distinct contour and studio timbre so you can tell what happened by ear.
pub fn cue(cue: Cue, rate: u32) -> Vec<f32> {
    let stereo = cue_stereo(cue, rate);
    let mut mono: Vec<f32> = stereo.chunks_exact(2).map(|lr| (lr[0] + lr[1]) * 0.5).collect();
    normalise_f32(&mut mono, CUE_PEAK_DB);
    mono
}

fn synth_cue(cue: Cue, r: f64, count: usize) -> Vec<f64> {
    let mut samples = vec![0f64; count];

    match cue {
        Cue::Joined | Cue::Test => {
            // Warm ascending major-9th marimba + Rhodes bloom (F#5 → A5 → C#6).
            add_note(&mut samples, r, 0.00, 739.99, 0.14, 0.80, Timbre::Marimba, None);
            add_note(&mut samples, r, 0.065, 880.00, 0.15, 0.60, Timbre::Rhodes, None);
            add_note(&mut samples, r, 0.085, 1_108.73, 0.17, 0.95, Timbre::Rhodes, None);
            room_reverb(&mut samples, r, 0.18, 0.52);
        }
        Cue::Left => {
            // Gentle descending wooden double-pluck (C#6 → A5 → F#5).
            add_note(&mut samples, r, 0.00, 1_108.73, 0.12, 0.78, Timbre::Marimba, None);
            add_note(&mut samples, r, 0.075, 739.99, 0.17, 0.90, Timbre::Rhodes, Some((715.0, 0.08)));
            room_reverb(&mut samples, r, 0.16, 0.48);
        }
        Cue::Muted => {
            // Crisp tactile downward double-click: unmistakable "mic off".
            add_note(&mut samples, r, 0.00, 622.25, 0.055, 0.82, Timbre::WoodPop, Some((523.25, 0.025)));
            add_note(&mut samples, r, 0.038, 440.00, 0.070, 0.92, Timbre::WoodPop, None);
        }
        Cue::Unmuted => {
            // Crisp bright upward double-pop: unmistakable "mic live".
            add_note(&mut samples, r, 0.00, 523.25, 0.050, 0.78, Timbre::WoodPop, None);
            add_note(&mut samples, r, 0.036, 783.99, 0.072, 0.95, Timbre::Marimba, Some((880.0, 0.02)));
        }
        Cue::Deafened => {
            // Deep muffled two-step closing thud (G4 → D4 → B3).
            add_note(&mut samples, r, 0.00, 587.33, 0.075, 0.82, Timbre::WoodPop, Some((493.88, 0.035)));
            add_note(&mut samples, r, 0.068, 392.00, 0.110, 0.94, Timbre::Marimba, Some((329.63, 0.05)));
            room_reverb(&mut samples, r, 0.10, 0.40);
        }
        Cue::Undeafened => {
            // Airy rising two-step open bloom (D5 → G5 → B5).
            add_note(&mut samples, r, 0.00, 587.33, 0.075, 0.78, Timbre::Marimba, None);
            add_note(&mut samples, r, 0.062, 880.00, 0.115, 0.92, Timbre::Rhodes, None);
            add_note(&mut samples, r, 0.080, 1_174.66, 0.095, 0.45, Timbre::Glass, None);
            room_reverb(&mut samples, r, 0.14, 0.46);
        }
        Cue::Lost => {
            // Concerned soft downward minor-third pulse (A4 → F4).
            add_note(&mut samples, r, 0.00, 440.00, 0.14, 0.85, Timbre::Rhodes, None);
            add_note(&mut samples, r, 0.12, 349.23, 0.16, 0.90, Timbre::Rhodes, Some((338.0, 0.10)));
            room_reverb(&mut samples, r, 0.16, 0.48);
        }
        Cue::Back => {
            // Relieved warm major-third lift (F4 → A4 → C5).
            add_note(&mut samples, r, 0.00, 392.00, 0.12, 0.78, Timbre::Rhodes, None);
            add_note(&mut samples, r, 0.095, 523.25, 0.16, 0.88, Timbre::Rhodes, None);
            add_note(&mut samples, r, 0.125, 659.25, 0.15, 0.55, Timbre::Kalimba, None);
            room_reverb(&mut samples, r, 0.18, 0.52);
        }
        Cue::Moved => {
            // Playful three-note room hop (G5 → E5 → B5).
            add_note(&mut samples, r, 0.00, 783.99, 0.085, 0.78, Timbre::Marimba, None);
            add_note(&mut samples, r, 0.070, 659.25, 0.085, 0.72, Timbre::Marimba, None);
            add_note(&mut samples, r, 0.140, 987.77, 0.100, 0.94, Timbre::Kalimba, None);
            room_reverb(&mut samples, r, 0.16, 0.48);
        }
        Cue::Disconnected => {
            // Conclusive descending fifth down to low wood/Rhodes bed.
            add_note(&mut samples, r, 0.00, 523.25, 0.12, 0.80, Timbre::Rhodes, None);
            add_note(&mut samples, r, 0.095, 392.00, 0.14, 0.84, Timbre::Rhodes, None);
            add_note(&mut samples, r, 0.185, 329.63, 0.15, 0.92, Timbre::Marimba, Some((311.13, 0.09)));
            room_reverb(&mut samples, r, 0.18, 0.52);
        }
        Cue::ShareStarted => {
            // Distinct shimmering upward 3-note "Go Live" arpeggio (E5 → G#5 → B5 → E6).
            add_note(&mut samples, r, 0.00, 659.25, 0.14, 0.74, Timbre::Kalimba, None);
            add_note(&mut samples, r, 0.055, 830.61, 0.16, 0.80, Timbre::Rhodes, None);
            add_note(&mut samples, r, 0.110, 987.77, 0.17, 0.88, Timbre::Kalimba, None);
            add_note(&mut samples, r, 0.155, 1_318.51, 0.14, 0.65, Timbre::Glass, None);
            room_reverb(&mut samples, r, 0.22, 0.56);
        }
        Cue::ShareStopped => {
            // Smooth warm descending stream-end wind-down (B5 → G#5 → E5).
            add_note(&mut samples, r, 0.00, 987.77, 0.10, 0.78, Timbre::Kalimba, None);
            add_note(&mut samples, r, 0.065, 830.61, 0.11, 0.76, Timbre::Rhodes, None);
            add_note(&mut samples, r, 0.125, 659.25, 0.115, 0.86, Timbre::Marimba, None);
            room_reverb(&mut samples, r, 0.16, 0.48);
        }
        Cue::VideoStarted => {
            // Crisp lens-open glass chime (G5 → D6) — quick and distinct from screen share.
            add_note(&mut samples, r, 0.00, 783.99, 0.10, 0.78, Timbre::Glass, None);
            add_note(&mut samples, r, 0.060, 1_174.66, 0.15, 0.92, Timbre::Glass, None);
            add_note(&mut samples, r, 0.065, 1_567.98, 0.11, 0.30, Timbre::Kalimba, None);
            room_reverb(&mut samples, r, 0.18, 0.52);
        }
        Cue::VideoStopped => {
            // Soft damped closing glass pair (D6 → G5).
            add_note(&mut samples, r, 0.00, 1_174.66, 0.09, 0.78, Timbre::Glass, None);
            add_note(&mut samples, r, 0.060, 783.99, 0.13, 0.86, Timbre::Marimba, None);
            room_reverb(&mut samples, r, 0.14, 0.46);
        }
        Cue::ViewerJoined => {
            // Signature bright bell-pluck pop: unmistakably tells the sharer someone tuned in!
            add_note(&mut samples, r, 0.00, 987.77, 0.11, 0.82, Timbre::Kalimba, None);
            add_note(&mut samples, r, 0.055, 1_479.98, 0.18, 0.95, Timbre::Glass, None);
            add_note(&mut samples, r, 0.060, 1_975.53, 0.14, 0.35, Timbre::Bell, None);
            room_reverb(&mut samples, r, 0.22, 0.56);
        }
        Cue::ViewerLeft => {
            // Gentle unobtrusive downward bell-pluck when a viewer stops watching.
            add_note(&mut samples, r, 0.00, 1_318.51, 0.09, 0.75, Timbre::Kalimba, None);
            add_note(&mut samples, r, 0.060, 987.77, 0.135, 0.84, Timbre::Rhodes, None);
            room_reverb(&mut samples, r, 0.16, 0.48);
        }
        Cue::PttOn => {
            // Ultra-crisp subtle upward tactile radio click.
            add_note(&mut samples, r, 0.00, 1_046.50, 0.050, 0.92, Timbre::WoodPop, Some((1_318.51, 0.018)));
        }
        Cue::PttOff => {
            // Ultra-crisp subtle downward tactile radio release click.
            add_note(&mut samples, r, 0.00, 880.00, 0.050, 0.88, Timbre::WoodPop, Some((659.25, 0.020)));
        }
        Cue::RecordingStarted => {
            // Clear dignified dual-chime recording notice (A5 → E5 → A5).
            add_note(&mut samples, r, 0.00, 880.00, 0.10, 0.86, Timbre::Bell, None);
            add_note(&mut samples, r, 0.080, 659.25, 0.09, 0.72, Timbre::Rhodes, None);
            add_note(&mut samples, r, 0.145, 880.00, 0.115, 0.92, Timbre::Bell, None);
            room_reverb(&mut samples, r, 0.16, 0.50);
        }
    }
    samples
}

/// A stereo in-call cue being played into 20 ms frames, at `gain` (S10, 0 to 1).
pub struct Playing {
    samples: Vec<f32>,
    at: usize,
    gain: f32,
}

impl Playing {
    pub fn new(cue: Cue, gain: f32) -> Playing {
        Playing {
            samples: self::cue_stereo(cue, crate::RATE),
            at: 0,
            gain,
        }
    }

    /// Adds the next frame of the stereo cue to an interleaved stereo frame. False once it is over.
    pub fn mix(&mut self, frame: &mut [i16]) -> bool {
        for out in frame.iter_mut() {
            let Some(&sample) = self.samples.get(self.at) else {
                return false;
            };
            self.at += 1;
            let add = (sample * self.gain * 32767.) as i32;
            *out = (i32::from(*out) + add).clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
        }
        self.at < self.samples.len()
    }
}

/// A soundboard clip: 48 kHz interleaved stereo, mixed at `gain` (0 to 1) into the call.
pub struct Clip {
    samples: Vec<f32>,
    at: usize,
    gain: f32,
}

impl Clip {
    pub fn new(samples: Vec<f32>, gain: f32) -> Clip {
        Clip { samples, at: 0, gain }
    }

    /// Adds the next frame. False once the clip is over.
    pub fn mix(&mut self, frame: &mut [i16]) -> bool {
        for out in frame.iter_mut() {
            let Some(&sample) = self.samples.get(self.at) else {
                return false;
            };
            self.at += 1;
            let add = (sample * self.gain * 32767.) as i32;
            *out = (i32::from(*out) + add).clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
        }
        self.at < self.samples.len()
    }
}

/// A mono WAV of 16-bit samples: what `examples/sounds.rs` writes for `afconvert`.
pub fn wav(samples: &[f32], rate: u32) -> Vec<u8> {
    wav_channels(samples, rate, 1)
}

/// An interleaved stereo WAV of 16-bit samples (`[L0, R0, L1, R1, ...]`).
pub fn wav_stereo(samples: &[f32], rate: u32) -> Vec<u8> {
    wav_channels(samples, rate, 2)
}

fn wav_channels(samples: &[f32], rate: u32, channels: u16) -> Vec<u8> {
    let data = (samples.len() * 2) as u32;
    let block_align = channels * 2;
    let byte_rate = rate * u32::from(block_align);
    let mut out = Vec::with_capacity(44 + data as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data.to_le_bytes());
    for sample in samples {
        out.extend_from_slice(&((sample.clamp(-1., 1.) * 32767.).round() as i16).to_le_bytes());
    }
    out
}

/// Encodes mono `samples` at `rate` into a stripped Apple IMA4 CAF file (matching `afconvert -f caff -d ima4 -c 1`).
pub fn caf_ima4(samples: &[f32], rate: u32) -> Vec<u8> {
    const STEP_TABLE: [i32; 89] = [
        7, 8, 9, 10, 11, 12, 13, 14, 16, 17, 19, 21, 23, 25, 28, 31, 34, 37, 41, 45, 50, 55, 60,
        66, 73, 80, 88, 97, 107, 118, 130, 143, 157, 173, 190, 209, 230, 253, 279, 307, 337, 371,
        408, 449, 494, 544, 598, 658, 724, 796, 876, 963, 1060, 1166, 1282, 1411, 1552, 1707, 1878,
        2066, 2272, 2499, 2749, 3024, 3327, 3660, 4026, 4428, 4871, 5358, 5894, 6484, 7132, 7845,
        8630, 9493, 10442, 11487, 12635, 13899, 15289, 16818, 18500, 20350, 22385, 24623, 27086,
        29794, 32767,
    ];
    const INDEX_TABLE: [i32; 16] = [-1, -1, -1, -1, 2, 4, 6, 8, -1, -1, -1, -1, 2, 4, 6, 8];

    let pcm: Vec<i16> = samples
        .iter()
        .map(|s| (s.clamp(-1., 1.) * 32767.).round() as i16)
        .collect();
    let total_frames = pcm.len();
    let packet_count = total_frames.div_ceil(64).max(1);
    let remainder = (packet_count * 64 - total_frames) as i32;

    let mut data_payload = Vec::with_capacity(4 + packet_count * 34);
    data_payload.extend_from_slice(&0u32.to_be_bytes()); // edit count

    let mut predictor: i32 = 0;
    let mut step_index: i32 = 0;

    for pkt in 0..packet_count {
        // Apple IMA4 packet header: high 9 bits = predictor & ~0x7f, low 7 bits = step_index.
        let header = ((predictor & !0x7f) as u16) | ((step_index as u16) & 0x7f);
        predictor = (header & !0x7f) as i16 as i32;
        data_payload.extend_from_slice(&header.to_be_bytes());

        let base = pkt * 64;
        for pair in 0..32 {
            let mut byte = 0u8;
            for shift in [0u8, 4u8] {
                let idx = base + pair * 2 + usize::from(shift != 0);
                let sample = i32::from(pcm.get(idx).copied().unwrap_or(0));
                let step = STEP_TABLE[step_index as usize];
                let mut diff = sample - predictor;
                let mut nibble: i32 = 0;
                if diff < 0 {
                    nibble = 8;
                    diff = -diff;
                }
                let mut vpdiff = step >> 3;
                if diff >= step {
                    nibble |= 4;
                    diff -= step;
                    vpdiff += step;
                }
                if diff >= (step >> 1) {
                    nibble |= 2;
                    diff -= step >> 1;
                    vpdiff += step >> 1;
                }
                if diff >= (step >> 2) {
                    nibble |= 1;
                    vpdiff += step >> 2;
                }
                if (nibble & 8) != 0 {
                    predictor = (predictor - vpdiff).clamp(-32768, 32767);
                } else {
                    predictor = (predictor + vpdiff).clamp(-32768, 32767);
                }
                step_index = (step_index + INDEX_TABLE[nibble as usize]).clamp(0, 88);
                byte |= ((nibble as u8) & 0x0f) << shift;
            }
            data_payload.push(byte);
        }
    }

    let mut out = Vec::with_capacity(120 + data_payload.len());
    // File header: 'caff', version 1, flags 0
    out.extend_from_slice(b"caff");
    out.extend_from_slice(&1u16.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());

    // 'desc' chunk (32 bytes)
    out.extend_from_slice(b"desc");
    out.extend_from_slice(&32i64.to_be_bytes());
    out.extend_from_slice(&f64::from(rate).to_be_bytes());
    out.extend_from_slice(b"ima4");
    out.extend_from_slice(&0u32.to_be_bytes()); // format flags
    out.extend_from_slice(&34u32.to_be_bytes()); // bytes per packet
    out.extend_from_slice(&64u32.to_be_bytes()); // frames per packet
    out.extend_from_slice(&1u32.to_be_bytes()); // channels per frame
    out.extend_from_slice(&0u32.to_be_bytes()); // bits per channel

    // 'chan' chunk (12 bytes): kAudioChannelLayoutTag_Mono (100 << 16 | 1)
    out.extend_from_slice(b"chan");
    out.extend_from_slice(&12i64.to_be_bytes());
    out.extend_from_slice(&((100u32 << 16) | 1).to_be_bytes());
    out.extend_from_slice(&0u32.to_be_bytes());
    out.extend_from_slice(&0u32.to_be_bytes());

    // 'pakt' chunk (24 bytes)
    out.extend_from_slice(b"pakt");
    out.extend_from_slice(&24i64.to_be_bytes());
    out.extend_from_slice(&0i64.to_be_bytes()); // constant-size packets -> 0
    out.extend_from_slice(&(total_frames as i64).to_be_bytes());
    out.extend_from_slice(&0i32.to_be_bytes()); // priming frames
    out.extend_from_slice(&remainder.to_be_bytes());

    // 'data' chunk
    out.extend_from_slice(b"data");
    out.extend_from_slice(&(data_payload.len() as i64).to_be_bytes());
    out.extend_from_slice(&data_payload);
    out
}

/// The rate the bundled files are rendered at: nothing in them is above 6 kHz.
pub const FILE_RATE: u32 = 22_050;

/// Lab proof helper (`TINYCLIENT_PROVE=clean-ring-loops`): checks that every built-in ring
/// sound (`SoftRing`, `ClassicRing`, `Ripple`, `Ringback`) decodes cleanly in 48 kHz stereo,
/// hits its mastering peak ceiling with healthy loudness, and wraps seamlessly across gapless
/// repeats with no loop-seam click on either channel.
pub fn prove_clean_ring_loops() -> Result<(), String> {
    for which in [Sound::SoftRing, Sound::ClassicRing, Sound::Ripple, Sound::Ringback] {
        let stereo = sound_stereo(which, crate::RATE);
        if stereo.is_empty() || stereo.len() % 2 != 0 {
            return Err(format!("{which:?} did not render valid interleaved stereo"));
        }
        let frames = stereo.len() / 2;
        let (_, target_db) = which.shape();
        let seconds = frames as f64 / f64::from(crate::RATE);
        if !(2.5..=15.0).contains(&seconds) {
            return Err(format!("{which:?} lasts {seconds:.3}s, expected 2.5s..=15.0s"));
        }
        let peak = stereo.iter().fold(0f64, |m, &s| m.max(f64::from(s).abs()));
        if peak <= 0.1 {
            return Err(format!("{which:?} is unexpectedly quiet (peak {peak:.4})"));
        }
        let peak_db = 20. * peak.log10();
        if (peak_db - target_db).abs() >= 0.2 {
            return Err(format!("{which:?} peaks at {peak_db:.2} dBFS, expected {target_db:.2}"));
        }
        let level = rms_db(&stereo);
        if level < -34.0 {
            return Err(format!("{which:?} RMS {level:.1} dBFS is too quiet"));
        }
        let step_l = (f64::from(stereo[0]) - f64::from(stereo[stereo.len() - 2])).abs();
        let step_r = (f64::from(stereo[1]) - f64::from(stereo[stereo.len() - 1])).abs();
        let step = step_l.max(step_r);
        if step >= 0.015 {
            return Err(format!("{which:?} clicks at the loop seam (step {step:.6})"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db(x: f64) -> f64 {
        20. * x.log10()
    }

    fn peak(samples: &[f32]) -> f64 {
        samples.iter().fold(0f64, |peak, s| peak.max(f64::from(s.abs())))
    }

    #[test]
    fn new_alerts_have_distinct_embedded_audio_and_a_short_offline_fallback() {
        let mut seen = std::collections::HashSet::new();
        for (word, which, length) in [("felt", Sound::Felt, 0.30_f64), ("grove", Sound::Grove, 0.37), ("mist", Sound::Mist, 0.52)] {
            assert_eq!(Sound::from_word(word), Some(which));
            assert!(Sound::ALL.contains(&which) && !which.ring() && which.file().is_none());
            assert_eq!(which.shape(), (length, -14.5));
            let bytes = embedded_sound_bytes(which);
            assert!(bytes.starts_with(b"OggS") && seen.insert(bytes), "{word}");
            let fallback = synth_sound(which, 48_000., (length * 48_000.).round() as usize);
            assert!(fallback.iter().all(|x| x.is_finite()) && fallback.iter().any(|x| x.abs() > 0.01), "{word}");
        }
    }

    #[test]
    fn every_bundled_sound_keeps_its_length_and_peak() {
        for sound in Sound::ALL {
            let stereo = sound_stereo(sound, crate::RATE);
            assert!(!stereo.is_empty() && stereo.len() % 2 == 0, "{sound:?} not stereo");
            let seconds = (stereo.len() / 2) as f64 / f64::from(crate::RATE);
            let (_, target) = sound.shape();
            if sound.ring() {
                assert!((2.5..=15.0).contains(&seconds), "{sound:?} lasts {seconds:.2}s");
            } else {
                assert!((0.08..=0.80).contains(&seconds), "{sound:?} lasts {seconds:.2}s");
                assert!(
                    stereo[0].abs() < 5e-3
                        && stereo[1].abs() < 5e-3
                        && stereo[stereo.len() - 2].abs() < 5e-3
                        && stereo[stereo.len() - 1].abs() < 5e-3,
                    "{sound:?} ends on a click"
                );
            }
            let pk = db(peak(&stereo));
            assert!((pk - target).abs() < 0.2, "{sound:?} peaks at {pk:.2} dBFS, expected {target:.2}");
        }
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn the_encoded_files_keep_the_peak_limits() {
        let dir = std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../../packaging/sounds"));
        let scratch = std::env::temp_dir().join(format!("tinyclient-sounds-{}", std::process::id()));
        std::fs::create_dir_all(&scratch).unwrap();
        for sound in Sound::BUNDLED {
            let stem = sound.file().expect("a bundled sound has a file");
            let wav = scratch.join(format!("{stem}.wav"));
            let decoded = std::process::Command::new("afconvert")
                .args(["-f", "WAVE", "-d", "LEI16"])
                .arg(dir.join(format!("{stem}.caf")))
                .arg(&wav)
                .status()
                .expect("afconvert runs");
            assert!(decoded.success(), "{sound:?} does not decode");
            let bytes = std::fs::read(&wav).unwrap();
            let data = bytes.windows(4).position(|w| w == b"data").expect("a data chunk") + 8;
            let samples: Vec<f32> = bytes[data..]
                .chunks_exact(2)
                .map(|b| f32::from(i16::from_le_bytes([b[0], b[1]])) / 32768.)
                .collect();
            let limit = if sound.ring() { -10. } else { -14. };
            let peak = db(peak(&samples));
            assert!(peak <= limit, "{sound:?} peaks at {peak:.2} dBFS encoded");
        }
        let _ = std::fs::remove_dir_all(&scratch);
    }

    #[test]
    fn the_sounds_are_the_same_every_time_they_are_rendered() {
        for sound in Sound::ALL {
            assert_eq!(sound_stereo(sound, crate::RATE), sound_stereo(sound, crate::RATE), "{sound:?}");
        }
    }

    #[test]
    fn a_cue_sits_under_speech_and_is_as_long_as_designed() {
        let all = [
            Cue::Joined,
            Cue::Left,
            Cue::Muted,
            Cue::Unmuted,
            Cue::Deafened,
            Cue::Undeafened,
            Cue::Lost,
            Cue::Back,
            Cue::Moved,
            Cue::Disconnected,
            Cue::ShareStarted,
            Cue::ShareStopped,
            Cue::VideoStarted,
            Cue::VideoStopped,
            Cue::ViewerJoined,
            Cue::ViewerLeft,
            Cue::PttOn,
            Cue::PttOff,
            Cue::RecordingStarted,
            Cue::Test,
        ];
        for cue in all {
            let samples = cue_stereo(cue, crate::RATE);
            assert!(samples.len() % 2 == 0, "{cue:?} not stereo");
            let seconds = (samples.len() / 2) as f64 / f64::from(crate::RATE);
            assert!((0.04..=0.50).contains(&seconds), "{cue:?} lasts {seconds}s");
            let pk = db(peak(&samples));
            assert!((pk - CUE_PEAK_DB).abs() < 0.2, "{cue:?} peaks at {pk}");
            assert!(
                samples[0].abs() < 5e-3
                    && samples[1].abs() < 5e-3
                    && samples[samples.len() - 2].abs() < 5e-3
                    && samples[samples.len() - 1].abs() < 5e-3,
                "{cue:?} clicks"
            );
        }
        // Joined and ShareStarted should now be genuinely distinct cues.
        assert_ne!(cue_stereo(Cue::Joined, crate::RATE), cue_stereo(Cue::ShareStarted, crate::RATE));
        assert_ne!(cue_stereo(Cue::ViewerJoined, crate::RATE), cue_stereo(Cue::Joined, crate::RATE));
    }

    #[test]
    fn a_cue_is_mixed_at_its_volume_and_none_at_zero() {
        let mut silent = Playing::new(Cue::Test, 0.);
        let mut frame = [0i16; crate::FRAME_SAMPLES];
        while silent.mix(&mut frame) {}
        assert!(frame.iter().all(|&s| s == 0));

        let mut full = Playing::new(Cue::Test, 1.);
        let mut loudest = 0i16;
        loop {
            let mut frame = [0i16; crate::FRAME_SAMPLES];
            let more = full.mix(&mut frame);
            loudest = loudest.max(frame.iter().map(|s| s.saturating_abs()).max().unwrap());
            if !more {
                break;
            }
        }
        let peak = db(f64::from(loudest) / 32767.);
        assert!((peak - CUE_PEAK_DB).abs() < 1., "at 100 % a cue peaks at {peak} dBFS");
    }

    #[test]
    fn a_wav_has_the_header_afconvert_reads() {
        let bytes = wav(&[0., 0.5, -0.5], 22_050);
        assert_eq!(&bytes[..4], b"RIFF");
        assert_eq!(bytes.len(), 44 + 6);
        assert_eq!(u32::from_le_bytes(bytes[24..28].try_into().unwrap()), 22_050);
        assert_eq!(i16::from_le_bytes([bytes[46], bytes[47]]), 16_384);
    }

    #[test]
    fn decode_embedded_reads_rendered_wav_and_resamples() {
        let orig = self::sound(Sound::Pebble, FILE_RATE);
        let bytes = wav(&orig, FILE_RATE);
        let decoded = decode_embedded(&bytes, crate::RATE, "wav").expect("decodes wav");
        let expected_len = ((orig.len() as f64) * f64::from(crate::RATE) / f64::from(FILE_RATE)).round() as usize;
        assert!((decoded.len() as isize - expected_len as isize).abs() <= 4);
    }

    #[test]
    fn every_embedded_lyria_asset_decodes_cleanly() {
        for which in Sound::ALL {
            let decoded = decode_embedded_stereo(embedded_sound_bytes(which), crate::RATE, "ogg")
                .unwrap_or_else(|| panic!("{which:?} embedded OGG failed to decode"));
            assert!(!decoded.is_empty() && decoded.len() % 2 == 0, "{which:?} decoded invalid stereo");
        }
        let cues = [
            Cue::Joined,
            Cue::Left,
            Cue::Muted,
            Cue::Unmuted,
            Cue::Deafened,
            Cue::Undeafened,
            Cue::Lost,
            Cue::Back,
            Cue::Moved,
            Cue::Disconnected,
            Cue::ShareStarted,
            Cue::ShareStopped,
            Cue::VideoStarted,
            Cue::VideoStopped,
            Cue::ViewerJoined,
            Cue::ViewerLeft,
            Cue::PttOn,
            Cue::PttOff,
            Cue::RecordingStarted,
            Cue::Test,
        ];
        for which in cues {
            let decoded = decode_embedded_stereo(embedded_cue_bytes(which), crate::RATE, "ogg")
                .unwrap_or_else(|| panic!("{which:?} embedded OGG failed to decode"));
            assert!(!decoded.is_empty() && decoded.len() % 2 == 0, "{which:?} decoded invalid stereo");
        }
    }

    #[test]
    fn caf_ima4_writes_valid_stripped_apple_caf_within_budget() {
        let mut total = 0usize;
        for which in Sound::BUNDLED {
            let samples = self::sound(which, FILE_RATE);
            let caf = caf_ima4(&samples, FILE_RATE);
            assert_eq!(&caf[..4], b"caff");
            assert!(caf.windows(4).any(|w| w == b"ima4"));
            assert!(caf.windows(4).any(|w| w == b"pakt"));
            assert!(caf.windows(4).any(|w| w == b"data"));
            total += caf.len();
        }
        assert!(total < 120 * 1024, "total CAF size {total} bytes exceeds 120 KB");
    }

    #[test]
    fn every_ring_loops_seamlessly_without_clicks() {
        prove_clean_ring_loops().unwrap();
        // Verify true stereo width (L != R) on every looping ring.
        for which in [Sound::SoftRing, Sound::ClassicRing, Sound::Ripple, Sound::Ringback] {
            let stereo = sound_stereo(which, crate::RATE);
            let diff_energy: f64 = stereo
                .chunks_exact(2)
                .map(|lr| {
                    let d = f64::from(lr[0] - lr[1]);
                    d * d
                })
                .sum();
            assert!(diff_energy > 1.0, "{which:?} collapsed to mono (L-R energy {diff_energy:.4})");
        }
    }
}
