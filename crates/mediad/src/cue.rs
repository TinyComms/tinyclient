//! Every sound tinyclient makes (`docs/design/09-settings.md` §8): 48 kHz stereo Vorbis rendered by
//! `packaging/sounds/synth_ui.py`, embedded from `assets/sounds/` and decoded in memory.
//!
//! They are played as mastered. The script levels them by loudness and lets every one ring out to
//! silence, so nothing here scales, filters or trims them.

use protocol::Cue;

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

}

/// No sound peaks above this, in dBFS: room for IMA4 to lift a peak, and for voices under a cue.
pub const PEAK_DB: f64 = -6.;

/// The level of `samples` in dBFS, by their root mean square.
pub fn rms_db(samples: &[f32]) -> f64 {
    let sum: f64 = samples.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
    10. * (sum / samples.len().max(1) as f64).log10()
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
        // The test is what a join will sound like.
        Cue::Joined | Cue::Test => include_bytes!("../assets/sounds/cue_joined.ogg"),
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
    }
}

/// A notification, ring, or call-lifecycle sound at `rate`, interleaved stereo (`[L, R, ...]`).
pub fn sound_stereo(sound: Sound, rate: u32) -> Vec<f32> {
    // Every asset is compiled in and a test decodes each one.
    decode_embedded_stereo(embedded_sound_bytes(sound), rate, "ogg").unwrap_or_default()
}

/// A notification, ring, or call-lifecycle sound at `rate`, mono.
/// Used for macOS `.caf` bundling (`Sound::BUNDLED`) and mono WAV export.
pub fn sound(sound: Sound, rate: u32) -> Vec<f32> {
    sound_stereo(sound, rate).chunks_exact(2).map(|lr| (lr[0] + lr[1]) * 0.5).collect()
}

/// An in-call cue at `rate`, interleaved stereo (`[L, R, ...]`).
pub fn cue_stereo(cue: Cue, rate: u32) -> Vec<f32> {
    decode_embedded_stereo(embedded_cue_bytes(cue), rate, "ogg").unwrap_or_default()
}

/// A cue or a soundboard clip: 48 kHz interleaved stereo, mixed at `gain` (0 to 1) into the call.
pub struct Clip {
    samples: Vec<f32>,
    at: usize,
    gain: f32,
}

impl Clip {
    pub fn new(samples: Vec<f32>, gain: f32) -> Clip {
        Clip { samples, at: 0, gain }
    }

    /// `cue` at `percent` of its volume (S10).
    pub fn cue(cue: Cue, percent: u8) -> Clip {
        Clip::new(cue_stereo(cue, crate::RATE), f32::from(percent.min(100)) / 100.)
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

    /// Ends the clip [`FADE`] samples from here, falling to silence: cut off, it would click.
    pub fn fade(&mut self) {
        self.samples.truncate(self.at + FADE);
        let rest = &mut self.samples[self.at..];
        let last = rest.len() as f32;
        for (n, sample) in rest.iter_mut().enumerate() {
            *sample *= 1. - (n as f32 + 1.) / last;
        }
    }
}

/// 40 ms of stereo: two ticks.
const FADE: usize = crate::FRAME_SAMPLES * 2;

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
/// stays under the peak ceiling with healthy loudness, and wraps seamlessly across gapless
/// repeats with no loop-seam click on either channel.
pub fn prove_clean_ring_loops() -> Result<(), String> {
    for which in [Sound::SoftRing, Sound::ClassicRing, Sound::Ripple, Sound::Ringback] {
        let stereo = sound_stereo(which, crate::RATE);
        if stereo.is_empty() || stereo.len() % 2 != 0 {
            return Err(format!("{which:?} did not render valid interleaved stereo"));
        }
        let frames = stereo.len() / 2;
        let seconds = frames as f64 / f64::from(crate::RATE);
        if !(2.5..=15.0).contains(&seconds) {
            return Err(format!("{which:?} lasts {seconds:.3}s, expected 2.5s..=15.0s"));
        }
        let peak = stereo.iter().fold(0f64, |m, &s| m.max(f64::from(s).abs()));
        if peak <= 0.1 {
            return Err(format!("{which:?} is unexpectedly quiet (peak {peak:.4})"));
        }
        let peak_db = 20. * peak.log10();
        if peak_db > PEAK_DB {
            return Err(format!("{which:?} peaks at {peak_db:.2} dBFS, over {PEAK_DB}"));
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

    const CUES: [Cue; 20] = [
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

    /// The level of the loudest 100 ms, in dBFS: about how loud a short sound seems.
    fn loudest(stereo: &[f32]) -> f64 {
        let window = (crate::RATE as usize / 10 * 2).min(stereo.len());
        (0..=stereo.len() - window).step_by(480).map(|at| rms_db(&stereo[at..at + window])).fold(f64::MIN, f64::max)
    }

    /// Seconds a sound takes to fall from 20 dB under its loudest moment to 45 dB under it.
    fn rings_out(stereo: &[f32]) -> f64 {
        let levels: Vec<f64> = stereo.chunks(480).map(rms_db).collect();
        let top = levels.iter().copied().fold(f64::MIN, f64::max);
        let last = |under: f64| levels.iter().rposition(|level| *level > top - under).unwrap() as f64 * 0.005;
        last(45.) - last(20.)
    }

    /// The faults that made the older set sound cheap: notes cut off while still loud, a click
    /// at either end, and cues 10 dB quieter than any message.
    #[test]
    fn every_sound_rings_out_and_none_jumps_out() {
        let sounds = Sound::ALL.map(|which| (format!("{which:?}"), sound_stereo(which, crate::RATE), if which == Sound::Ringback { -22.5 } else { -19.5 }, which.ring()));
        let cues = CUES.map(|cue| {
            let level = match cue {
                Cue::PttOn | Cue::PttOff => -26.5,
                Cue::ViewerJoined | Cue::ViewerLeft => -22.,
                _ => -19.5,
            };
            (format!("{cue:?}"), cue_stereo(cue, crate::RATE), level, false)
        });
        for (name, stereo, level, ring) in sounds.into_iter().chain(cues) {
            assert!(!stereo.is_empty() && stereo.len() % 2 == 0, "{name} is not stereo");
            let seconds = stereo.len() as f64 / 2. / f64::from(crate::RATE);
            assert!(if ring { 2.5..=15. } else { 0.1..=1.8 }.contains(&seconds), "{name} lasts {seconds:.2}s");
            assert!(db(peak(&stereo)) <= PEAK_DB, "{name} peaks at {:.1} dBFS", db(peak(&stereo)));
            let loud = loudest(&stereo);
            assert!((loud - level).abs() < 2., "{name} is at {loud:.1} dBFS, not {level}");
            let out = rings_out(&stereo);
            assert!(out >= if name.starts_with("Ptt") { 0.03 } else { 0.08 }, "{name} is cut off: {out:.3}s from -20 to -45 dB");
            assert!(stereo[..2].iter().chain(&stereo[stereo.len() - 2..]).all(|s| s.abs() < 5e-3), "{name} clicks at an end");
        }
        let heard: std::collections::HashSet<_> = CUES.iter().map(|cue| embedded_cue_bytes(*cue)).collect();
        assert_eq!(heard.len(), CUES.len() - 1, "each cue is its own, but the test, which is the join");
    }

    /// One cue over another: the older one gives way within two ticks and leaves no step.
    #[test]
    fn a_cue_that_gives_way_fades_instead_of_clicking() {
        let play = |fade_at: Option<usize>| {
            let mut clip = Clip::cue(Cue::Joined, 100);
            let mut out = Vec::new();
            for tick in 0..15 {
                if fade_at == Some(tick) {
                    clip.fade();
                }
                let mut frame = [0i16; crate::FRAME_SAMPLES];
                clip.mix(&mut frame);
                out.extend(frame);
            }
            out
        };
        // The most one channel moves in one sample.
        let step = |pcm: &[i16]| pcm.windows(3).map(|w| (i32::from(w[2]) - i32::from(w[0])).abs()).max().unwrap();
        let (whole, faded) = (play(None), play(Some(7)));
        assert!(step(&faded) <= step(&whole), "{} over {}", step(&faded), step(&whole));
        let end = 9 * crate::FRAME_SAMPLES;
        assert!(whole[end..].iter().any(|s| *s != 0) && faded[end..].iter().all(|s| *s == 0));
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
            let peak = db(peak(&samples));
            assert!(peak <= PEAK_DB, "{sound:?} peaks at {peak:.2} dBFS encoded");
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
    fn a_cue_is_mixed_at_its_volume_and_none_at_zero() {
        let played = |percent| {
            let mut clip = Clip::cue(Cue::Test, percent);
            let mut loudest = 0i16;
            loop {
                let mut frame = [0i16; crate::FRAME_SAMPLES];
                let more = clip.mix(&mut frame);
                loudest = loudest.max(frame.iter().map(|s| s.saturating_abs()).max().unwrap());
                if !more {
                    return f64::from(loudest) / 32767.;
                }
            }
        };
        assert_eq!(played(0), 0.);
        assert!((played(100) - peak(&cue_stereo(Cue::Test, crate::RATE))).abs() < 1e-3);
        assert!((played(100) / 2. - played(50)).abs() < 1e-3);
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
        assert!(total < 160 * 1024, "total CAF size {total} bytes exceeds the product's 160 KB");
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
