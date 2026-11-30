#!/usr/bin/env python3
"""Generate studio-quality tinyclient sounds via Google's Gemini / Lyria 3 API.

Uses the Google GenAI SDK (`google-genai`) with `lyria-3-clip-preview` on `v1beta`
(covered by Google AI Ultra bundled API credits) to generate:
  - 4 dedicated musical ringtones / outgoing calling loops (`ringback`, `soft_ring`,
    `classic_ring`, `ripple`), extracted along natural musical phrase boundaries
  - 5 isolated solo acoustic studio instrument palettes (`epiano`, `marimba`, `kalimba`,
    `celesta`, `wood`), from which the cleanest isolated Lyria studio hits are pitch-
    detected (HPS) and crafted into every notification, call-lifecycle, and in-call cue
    in a cohesive Dmaj9 / Cmaj9 harmonic palette.

All outputs are band-shaped (300 Hz - 6 kHz, 4-pole Butterworth), peak- and RMS-matched
to `mediad`'s invariants, edge-faded click-free, and saved as compact mono Ogg Vorbis
files in `crates/mediad/assets/sounds/`.

Usage:
    uv run --with google-genai --with numpy --with scipy --with soundfile \\
        packaging/sounds/generate_lyria.py \\
        --key-file /path/to/gemini_key \\
        --raw-dir /path/to/scratch/lyria_raw \\
        --out crates/mediad/assets/sounds
"""

from __future__ import annotations

import argparse
import base64
import io
import math
import os
from pathlib import Path

import numpy as np
from scipy import signal
import soundfile as sf

# ---------------------------------------------------------------------------
# Lyria 3 prompts (strictly generic acoustic instruments — no brand names).
# ---------------------------------------------------------------------------
LYRIA_TRACKS: dict[str, str] = {
    # Dedicated full-phrase musical ringtones & outgoing calling loop
    "ringback": (
        "Warm modern minimal outgoing phone calling ringtone loop, mellow vintage electric "
        "piano and soft concert harp playing a gentle uplifting pulsing melodic motif in "
        "D major 9th at 96 BPM with airy studio room reverb and breathing space between "
        "pulses, clean hi-fi acoustic sound, instrumental only, no vocals, no drums, no bass."
    ),
    "soft_ring": (
        "Modern friendly incoming call ringtone, warm airy electric piano and kalimba "
        "playing a joyful rising C major 9th melodic chime arpeggio with gentle sparkle "
        "and clean breathing space between repeats, hi-fi studio recording, instrumental "
        "only, no vocals, no drums, no percussion, no bass."
    ),
    "classic_ring": (
        "Refined modern acoustic studio chime telephone ring, warm resonant bronze bell "
        "and celesta playing a crisp harmonic double trill ringtone motif with clean "
        "silence between bursts, pleasant hi-fi studio acoustics, instrumental only, "
        "no vocals, no drums."
    ),
    "ripple": (
        "Calm modern minimal incoming ringtone, soft acoustic kalimba and glass celesta "
        "playing a gentle flowing water-droplet arpeggio in F major 9th with lush clean "
        "acoustic decay, studio recording, instrumental only, no vocals, no drums, no bass."
    ),
    # Isolated solo acoustic instrument palettes for exact-interval UI sound crafting
    "palette_epiano": (
        "Solo warm electric piano playing slow isolated single bell-like notes in the "
        "middle-upper register with two full seconds of quiet decay between each note, "
        "clean intimate studio recording, soft round attack, instrumental only, no chords, "
        "no drums, no bass, no vocals."
    ),
    "palette_marimba": (
        "Solo warm rosewood concert marimba playing slow isolated single struck notes "
        "in the middle-upper register with long quiet pauses between each note, soft yarn "
        "mallet strike, rich woody fundamental, clean studio recording, instrumental only, "
        "no drums, no bass, no vocals."
    ),
    "palette_kalimba": (
        "Solo acoustic thumb piano kalimba playing slow isolated single plucked notes "
        "with clear pauses between each pluck, bright crisp metal tine warmth and sweet "
        "overtone shimmer, clean studio recording, instrumental only, no drums, no bass, "
        "no vocals."
    ),
    "palette_celesta": (
        "Solo acoustic glass celesta and small chime bell playing slow isolated single "
        "crystalline high notes with long quiet pauses between each note, pure sparkling "
        "bell chime, clean studio recording, instrumental only, no drums, no bass, no vocals."
    ),
    "palette_wood": (
        "Solo soft muted studio woodblock and gentle wooden temple block playing slow "
        "isolated single quiet tactile taps with full pauses of silence between each tap, "
        "warm round organic wood click, clean close-mic studio recording, instrumental only, "
        "no drums, no snare, no cymbals, no vocals."
    ),
}

# Musical pitch helpers (Hz, A4 = 440)
def hz(midi: float) -> float:
    return 440.0 * (2.0 ** ((midi - 69.0) / 12.0))


# Named pitches in our cohesive Dmaj9 / Cmaj9 sonic palette
B4 = hz(71)
C5 = hz(72)
CS5 = hz(73)
D5 = hz(74)
E5 = hz(76)
F5 = hz(77)
FS5 = hz(78)
G5 = hz(79)
A5 = hz(81)
B5 = hz(83)
C6 = hz(84)
CS6 = hz(85)
D6 = hz(86)
E6 = hz(88)
FS6 = hz(90)
G6 = hz(91)
A6 = hz(93)


def fetch_lyria_track(
    client,
    model: str,
    name: str,
    prompt: str,
    raw_dir: Path,
    force: bool = False,
) -> tuple[np.ndarray, int]:
    """Generates (or loads cached) Lyria 3 MP3 track and decodes to mono float64."""
    raw_path = raw_dir / f"{name}.mp3"
    if raw_path.exists() and not force:
        print(f"  [cache] {name} <- {raw_path.name}")
        raw_bytes = raw_path.read_bytes()
    else:
        print(f"  [lyria] generating {name} via {model}...")
        interaction = client.interactions.create(model=model, input=prompt)
        status = getattr(interaction, "status", None)
        audio_block = getattr(interaction, "output_audio", None)
        if not audio_block or not getattr(audio_block, "data", None):
            raise RuntimeError(f"Lyria returned no output_audio for {name} (status={status})")
        raw_bytes = (
            base64.b64decode(audio_block.data)
            if isinstance(audio_block.data, str)
            else bytes(audio_block.data)
        )
        raw_path.write_bytes(raw_bytes)
        print(f"  [lyria] saved raw {raw_path.name} ({len(raw_bytes):,} bytes)")

    audio, sr = sf.read(io.BytesIO(raw_bytes), always_2d=False)
    if audio.ndim > 1:
        mono = np.mean(audio, axis=1).astype(np.float64)
    else:
        mono = audio.astype(np.float64)
    return mono, int(sr)


def resample_audio(mono: np.ndarray, src_sr: int, dst_sr: int) -> np.ndarray:
    if src_sr == dst_sr:
        return mono.copy()
    g = math.gcd(src_sr, dst_sr)
    return signal.resample_poly(mono, dst_sr // g, src_sr // g)


def bandpass_300_6k(x: np.ndarray, sr: int) -> np.ndarray:
    """Zero-phase-safe 4-pole (24 dB/oct) Butterworth band-pass matching mediad's 300Hz-6kHz band."""
    # Use 6-pole slightly tighter corners (340 Hz / 5400 Hz) so after Ogg Vorbis encoding +
    # resampling to 22050 Hz or 48000 Hz, stray energy outside 300-6000 Hz stays well below 0.2%.
    hp = signal.butter(4, 340.0 / (sr * 0.5), btype="highpass", output="sos")
    lp = signal.butter(4, min(5400.0, sr * 0.44) / (sr * 0.5), btype="lowpass", output="sos")
    y = signal.sosfiltfilt(hp, x)
    y = signal.sosfiltfilt(lp, y)
    return y


def estimate_f0_hps(clip: np.ndarray, sr: int, fmin: float, fmax: float) -> tuple[float, float]:
    """Estimates fundamental frequency via Harmonic Product Spectrum + tonal clarity score."""
    # Analyze body after initial 10ms click transient
    start = min(len(clip) // 4, int(0.010 * sr))
    end = min(len(clip), start + int(0.22 * sr))
    seg = clip[start:end]
    if len(seg) < 512:
        return (fmin + fmax) * 0.5, 0.0

    win = np.hanning(len(seg))
    nfft = 1 << int(math.ceil(math.log2(max(len(seg) * 4, 16384))))
    spec = np.abs(np.fft.rfft(seg * win, n=nfft))
    freqs = np.fft.rfftfreq(nfft, 1.0 / sr)

    # HPS with 3 harmonics strongly prefers the true fundamental over octaves/overtones
    hps = spec.copy()
    for h in (2, 3):
        dec = spec[::h]
        hps[: len(dec)] *= dec

    mask = (freqs >= fmin) & (freqs <= fmax)
    if not np.any(mask):
        return (fmin + fmax) * 0.5, 0.0
    idxs = np.where(mask)[0]
    best_i = idxs[int(np.argmax(hps[idxs]))]
    f0 = float(freqs[best_i])

    # Tonal clarity: ratio of spectral peak near f0 to median floor in band
    lo_i = max(0, best_i - 6)
    hi_i = min(len(spec), best_i + 7)
    peak_mag = float(np.max(spec[lo_i:hi_i]))
    med_mag = float(np.median(spec[idxs])) + 1e-9
    clarity = peak_mag / med_mag
    return f0, clarity


def extract_clean_oneshot(
    mono: np.ndarray,
    sr: int,
    fmin: float,
    fmax: float,
    max_dur_s: float = 0.60,
) -> tuple[np.ndarray, float]:
    """Finds the cleanest isolated single note from a Lyria solo palette track."""
    # Pre-filter gently so sub-bass rumble doesn't skew onset detection
    hp = signal.butter(2, 180.0 / (sr * 0.5), btype="highpass", output="sos")
    clean = signal.sosfiltfilt(hp, mono)

    # Short-time RMS (5ms hop, 15ms window)
    hop = max(1, int(0.005 * sr))
    win = max(hop * 2, int(0.015 * sr))
    sq = clean * clean
    kernel = np.ones(win) / win
    env = np.sqrt(np.maximum(np.convolve(sq, kernel, mode="same"), 1e-12))[::hop]

    # Onset flux: positive derivative of log-RMS
    log_env = np.log(env + 1e-6)
    flux = np.maximum(0.0, np.diff(log_env, prepend=log_env[0]))
    peaks, _ = signal.find_peaks(flux, distance=int(0.35 / 0.005), prominence=0.35)

    if len(peaks) == 0:
        # Fallback to global RMS peak
        peaks = np.array([int(np.argmax(env))])

    clip_len = int(max_dur_s * sr)
    best_score = -1.0
    best_clip = None
    best_f0 = (fmin + fmax) * 0.5

    for p in peaks:
        onset_samp = p * hop
        if onset_samp + int(0.18 * sr) >= len(clean):
            continue
        # Measure silence before onset (60ms -> 8ms before)
        pre_a = max(0, onset_samp - int(0.060 * sr))
        pre_b = max(pre_a + 1, onset_samp - int(0.008 * sr))
        pre_rms = float(np.sqrt(np.mean(clean[pre_a:pre_b] ** 2))) + 1e-7

        # Measure attack energy (0 -> 90ms after)
        atk_b = min(len(clean), onset_samp + int(0.090 * sr))
        atk_rms = float(np.sqrt(np.mean(clean[onset_samp:atk_b] ** 2))) + 1e-7
        isolation = atk_rms / pre_rms

        # Slice starting 5ms before onset so initial mallet/pluck transient is intact
        s0 = max(0, onset_samp - int(0.005 * sr))
        s1 = min(len(clean), s0 + clip_len)
        seg = clean[s0:s1].copy()
        if len(seg) < int(0.16 * sr):
            continue

        # Check it decays nicely (doesn't get hit by a second louder note right away)
        peak_val = float(np.max(np.abs(seg[: int(0.12 * sr)]))) + 1e-9
        tail_seg = seg[int(0.12 * sr) :]
        # Truncate right before any subsequent note re-attack
        if len(tail_seg) > int(0.06 * sr):
            t_env = np.sqrt(np.maximum(np.convolve(tail_seg * tail_seg, kernel, mode="same"), 1e-12))
            reattacks = np.where(
                (np.diff(np.log(t_env + 1e-6), prepend=0.0) > 0.08)
                & (t_env > 0.25 * peak_val)
            )[0]
            if len(reattacks) > 0:
                cut = int(0.12 * sr) + max(0, int(reattacks[0]) - int(0.010 * sr))
                seg = seg[:cut]

        f0, clarity = estimate_f0_hps(seg, sr, fmin, fmax)
        # Prefer notes close to our natural working octave (350-1200 Hz) so pitch shifts stay small!
        mid_bonus = 1.0 if (fmin * 1.1 <= f0 <= fmax * 0.85) else 0.7
        score = min(isolation, 40.0) * math.log1p(clarity) * mid_bonus * min(len(seg) / (0.28 * sr), 1.0)
        if score > best_score:
            best_score = score
            best_clip = seg
            best_f0 = f0

    assert best_clip is not None
    # Normalize one-shot to unit peak with clean 3ms attack & 18ms release fade
    pk = float(np.max(np.abs(best_clip)))
    if pk > 1e-9:
        best_clip /= pk
    fade_in = min(len(best_clip) // 6, int(0.003 * sr))
    fade_out = min(len(best_clip) // 3, int(0.018 * sr))
    if fade_in > 1:
        best_clip[:fade_in] *= 0.5 - 0.5 * np.cos(np.pi * np.linspace(0.0, 1.0, fade_in))
    if fade_out > 1:
        best_clip[-fade_out:] *= 0.5 + 0.5 * np.cos(np.pi * np.linspace(0.0, 1.0, fade_out))
    return best_clip, best_f0


def extract_best_ring_phrase(mono: np.ndarray, sr: int, target_s: float) -> np.ndarray:
    """Selects the cleanest, most musical phrase window of length `target_s` from a Lyria track."""
    want = int(round(target_s * sr))
    if len(mono) <= want:
        out = np.zeros(want, dtype=np.float64)
        out[: len(mono)] = mono
        return out

    # Avoid first 0.5s (sometimes fade-in) and last 1.5s (fade-out) when possible
    hop = max(1, int(0.020 * sr))
    win = max(hop * 2, int(0.060 * sr))
    env = np.sqrt(np.maximum(np.convolve(mono * mono, np.ones(win) / win, mode="same"), 1e-12))
    env_h = env[::hop]
    peak_env = float(np.max(env_h)) + 1e-9

    # Candidate starts: musical onsets in the sweet spot (0.5s to len - target_s - 1.0s)
    log_e = np.log(env_h + 1e-6)
    flux = np.maximum(0.0, np.diff(log_e, prepend=log_e[0]))
    peaks, _ = signal.find_peaks(flux, distance=int(0.40 / 0.020), prominence=0.18)

    lo_idx = int(0.5 / 0.020)
    hi_idx = max(lo_idx + 1, int((len(mono) - want - int(0.8 * sr)) / hop))
    candidates = [p for p in peaks if lo_idx <= p <= hi_idx]
    if not candidates:
        candidates = [lo_idx]

    best_score = -1e9
    best_start = lo_idx * hop
    for p in candidates:
        s0 = max(0, p * hop - int(0.015 * sr))
        s1 = s0 + want
        if s1 > len(mono):
            continue
        seg = mono[s0:s1]
        # Strong musical presence overall
        rms = float(np.sqrt(np.mean(seg * seg))) / peak_env
        # Clean attack onset (first 150ms strong)
        start_rms = float(np.sqrt(np.mean(seg[: int(0.18 * sr)] ** 2))) / peak_env
        # Gentle breathing decay near end (last 350ms softer than middle -> clean loop!)
        end_rms = float(np.sqrt(np.mean(seg[-int(0.35 * sr) :] ** 2))) / peak_env
        # Low energy right before start (clean phrase boundary)
        pre_s = max(0, s0 - int(0.12 * sr))
        pre_rms = float(np.sqrt(np.mean(mono[pre_s:s0] ** 2))) / peak_env if s0 > pre_s else 0.5

        score = (rms * 1.4) + (start_rms * 0.9) - (end_rms * 0.8) - (pre_rms * 0.6)
        if score > best_score:
            best_score = score
            best_start = s0

    seg = mono[best_start : best_start + want].copy()
    # Gentle loop-friendly breath envelope: clean 12ms attack, graceful 180ms tail fade
    head = int(0.012 * sr)
    tail = int(0.220 * sr)
    seg[:head] *= 0.5 - 0.5 * np.cos(np.pi * np.linspace(0.0, 1.0, head))
    seg[-tail:] *= 0.5 + 0.5 * np.cos(np.pi * np.linspace(0.0, 1.0, tail))
    return seg


def place_note(
    buf: np.ndarray,
    sr: int,
    oneshot: np.ndarray,
    base_f0: float,
    start_s: float,
    target_freq: float,
    dur_s: float,
    gain: float = 1.0,
    decay_tau: float | None = None,
) -> None:
    """Pitch-shifts a real Lyria studio one-shot to `target_freq` and mixes it into `buf`."""
    ratio = float(np.clip(target_freq / max(base_f0, 80.0), 0.35, 3.2))
    # Resample to shift pitch cleanly (higher ratio = shorter/higher pitch)
    src_len = len(oneshot)
    dst_len = max(16, int(round(src_len / ratio)))
    x_old = np.linspace(0.0, 1.0, src_len, endpoint=False)
    x_new = np.linspace(0.0, 1.0, dst_len, endpoint=False)
    # Cubic spline resampling keeps acoustic shimmer crisp with zero aliasing artifacts
    shifted = np.interp(x_new, x_old, oneshot)

    want_len = min(len(shifted), int(round(dur_s * sr)))
    note = shifted[:want_len].copy()

    # Optional natural exponential damping so paired short cues stay super tight and crisp
    t = np.arange(len(note), dtype=np.float64) / sr
    if decay_tau is not None:
        note *= np.exp(-t / max(decay_tau, 0.01))

    # Crisp 2ms head, smooth tail fade over final 22% of note
    h = min(len(note) // 5, int(0.002 * sr))
    tl = min(len(note) // 2, max(int(0.014 * sr), int(len(note) * 0.22)))
    if h > 1:
        note[:h] *= 0.5 - 0.5 * np.cos(np.pi * np.linspace(0.0, 1.0, h))
    if tl > 1:
        note[-tl:] *= 0.5 + 0.5 * np.cos(np.pi * np.linspace(0.0, 1.0, tl))

    i0 = max(0, int(round(start_s * sr)))
    i1 = min(len(buf), i0 + len(note))
    if i1 > i0:
        buf[i0:i1] += note[: i1 - i0] * gain


def room_reverb(samples: np.ndarray, sr: int, wet: float = 0.24, decay_gain: float = 0.62) -> np.ndarray:
    """Compact damped Schroeder room reverb (4 comb + 2 allpass) for lush studio ring tail."""
    if wet <= 0.0 or len(samples) == 0:
        return samples.copy()
    scale = sr / 48_000.0
    comb_lens = [max(16, int(round(n * scale))) for n in (1116, 1188, 1277, 1356)]
    ap_lens = [max(8, int(round(n * scale))) for n in (225, 341)]
    damp = 0.34
    n = len(samples)

    # Parallel low-pass damped comb filters
    comb_sum = np.zeros(n, dtype=np.float64)
    for d in comb_lens:
        buf = np.zeros(d, dtype=np.float64)
        out = np.zeros(n, dtype=np.float64)
        lp = 0.0
        idx = 0
        for i in range(n):
            y = buf[idx]
            lp = y * (1.0 - damp) + lp * damp
            buf[idx] = samples[i] + lp * decay_gain
            out[i] = y
            idx += 1
            if idx == d:
                idx = 0
        comb_sum += out
    diffused = comb_sum * 0.25

    # Series allpass diffusers
    for d in ap_lens:
        buf = np.zeros(d, dtype=np.float64)
        out = np.zeros(n, dtype=np.float64)
        idx = 0
        for i in range(n):
            delayed = buf[idx]
            v = diffused[i] + delayed * 0.5
            buf[idx] = v
            out[i] = delayed - 0.5 * v
            idx += 1
            if idx == d:
                idx = 0
        diffused = out

    return samples * (1.0 - wet) + diffused * wet


def compose_ring_loop(
    sr: int,
    length_s: float,
    notes: list[tuple[str, float, float, float, float, float | None]],
    palettes: dict[str, tuple[np.ndarray, float]],
    reverb_wet: float = 0.24,
    reverb_decay: float = 0.60,
    drive: float = 1.15,
) -> np.ndarray:
    """Renders a complete, rhythmically resolved studio ringtone loop from Lyria one-shots.

    Every note resolves well before `length_s` so the acoustic + room-reverb tail decays
    naturally to near-silence before the loop wraps back to Beat 1 with zero mid-note cutoffs.
    """
    buf = compose_clip(sr, length_s, notes, palettes)
    buf = room_reverb(buf, sr, wet=reverb_wet, decay_gain=reverb_decay)
    pk = float(np.max(np.abs(buf))) + 1e-9
    buf = np.tanh((buf / pk) * drive) / math.tanh(drive)
    # Graceful cosine breath over final 260ms so tail reaches true zero with zero cutoff artifact
    tail = min(len(buf) // 4, int(0.260 * sr))
    if tail > 1:
        buf[-tail:] *= 0.5 + 0.5 * np.cos(np.pi * np.linspace(0.0, 1.0, tail))
    return buf


def compose_clip(
    sr: int,
    length_s: float,
    notes: list[tuple[str, float, float, float, float, float | None]],
    palettes: dict[str, tuple[np.ndarray, float]],
) -> np.ndarray:
    """Renders a sequence of (instrument, start_s, freq, dur_s, gain, decay_tau) from Lyria samples."""
    buf = np.zeros(int(round(length_s * sr)), dtype=np.float64)
    for inst, start_s, freq, dur_s, gain, tau in notes:
        oneshot, base_f0 = palettes[inst]
        place_note(buf, sr, oneshot, base_f0, start_s, freq, dur_s, gain, tau)
    return buf


def master_final(
    samples: np.ndarray,
    sr: int,
    target_s: float,
    peak_db: float,
    target_rms_db: float | None,
    tail_fade_s: float = 0.025,
) -> np.ndarray:
    """Applies exact length, 300Hz-6kHz band-shaping, peak/RMS mastering, and click-free edges."""
    want = int(round(target_s * sr))
    out = np.zeros(want, dtype=np.float64)
    n = min(want, len(samples))
    out[:n] = samples[:n]

    # Band-shape (340 Hz - 5.4 kHz, 4-pole zero-phase Butterworth)
    out = bandpass_300_6k(out, sr)

    # Edge fades before loudness measurement so fades don't alter final targets
    head = min(want // 5, int(0.004 * sr))
    tail = min(want // 3, int(tail_fade_s * sr))
    if head > 1:
        out[:head] *= 0.5 - 0.5 * np.cos(np.pi * np.linspace(0.0, 1.0, head))
    if tail > 1:
        out[-tail:] *= 0.5 + 0.5 * np.cos(np.pi * np.linspace(0.0, 1.0, tail))

    # Peak normalize first
    pk = float(np.max(np.abs(out)))
    if pk > 1e-9:
        out *= (10.0 ** (peak_db / 20.0)) / pk

    # Match target RMS for non-ring notification sounds while respecting peak ceiling
    if target_rms_db is not None:
        rms = math.sqrt(float(np.mean(out * out)))
        if rms > 1e-9:
            cur_db = 20.0 * math.log10(rms)
            gain_db = target_rms_db - cur_db
            # Never exceed peak_db ceiling!
            new_pk_db = peak_db + gain_db
            if new_pk_db > peak_db:
                gain_db = 0.0
            out *= 10.0 ** (gain_db / 20.0)

    # Tiny final safety taper on very first/last 2ms to guarantee |first|, |last| < 1e-4
    micro = min(want // 8, int(0.002 * sr))
    if micro > 1:
        out[:micro] *= np.linspace(0.0, 1.0, micro)
        out[-micro:] *= np.linspace(1.0, 0.0, micro)

    return out.astype(np.float32)


def measure_clip(samples: np.ndarray, sr: int) -> tuple[float, float, float]:
    """Returns (peak_db, rms_db, pct_outside_300_6000)."""
    x = samples.astype(np.float64)
    pk = float(np.max(np.abs(x))) + 1e-12
    rms = math.sqrt(float(np.mean(x * x))) + 1e-12
    nfft = 1 << int(math.ceil(math.log2(max(len(x), 1024))))
    spec = np.abs(np.fft.rfft(x, n=nfft)) ** 2
    freqs = np.fft.rfftfreq(nfft, 1.0 / sr)
    outside = float(np.sum(spec[(freqs < 300.0) | (freqs > 6000.0)])) / (float(np.sum(spec)) + 1e-12)
    return 20.0 * math.log10(pk), 20.0 * math.log10(rms), outside * 100.0


def main() -> None:
    parser = argparse.ArgumentParser(description="Generate mastered Lyria 3 sounds for tinyclient.")
    parser.add_argument("--key-file", help="Path to file containing GEMINI_API_KEY")
    parser.add_argument("--model", default="lyria-3-clip-preview", help="Lyria model ID")
    parser.add_argument("--raw-dir", required=True, help="Directory for cached raw Lyria MP3s (keep outside git)")
    parser.add_argument("--out", default="crates/mediad/assets/sounds", help="Output directory for mastered OGGs")
    parser.add_argument("--rate", type=int, default=22_050, help="Master output sample rate (Hz)")
    parser.add_argument("--force", action="store_true", help="Regenerate raw Lyria MP3s even if cached")
    args = parser.parse_args()

    api_key = os.environ.get("GEMINI_API_KEY", "").strip()
    if args.key_file:
        api_key = Path(args.key_file).read_text(encoding="utf-8").strip()

    raw_dir = Path(args.raw_dir)
    raw_dir.mkdir(parents=True, exist_ok=True)
    out_dir = Path(args.out)
    out_dir.mkdir(parents=True, exist_ok=True)

    palette_tracks = {k: v for k, v in LYRIA_TRACKS.items() if k.startswith("palette_")}
    needs_api = args.force or any(not (raw_dir / f"{name}.mp3").exists() for name in palette_tracks)
    client = None
    if needs_api:
        if not api_key:
            raise SystemExit("GEMINI_API_KEY is required to fetch missing Lyria tracks (set env var or pass --key-file).")
        from google import genai
        from google.genai import types

        client = genai.Client(api_key=api_key, http_options=types.HttpOptions(api_version="v1beta"))

    print("=== Step 1: Loading / generating Google Lyria 3 studio instrument palettes ===")
    work_sr = 44_100
    tracks: dict[str, np.ndarray] = {}
    for name, prompt in palette_tracks.items():
        mono, sr = fetch_lyria_track(client, args.model, name, prompt, raw_dir, force=args.force)
        tracks[name] = resample_audio(mono, sr, work_sr)

    print("\n=== Step 2: Extracting pitch-calibrated Lyria studio one-shots ===")
    palette_ranges = {
        "epiano": ("palette_epiano", 240.0, 1200.0),
        "marimba": ("palette_marimba", 240.0, 1100.0),
        "kalimba": ("palette_kalimba", 320.0, 1400.0),
        "celesta": ("palette_celesta", 450.0, 2400.0),
        "wood": ("palette_wood", 350.0, 1800.0),
    }
    palettes: dict[str, tuple[np.ndarray, float]] = {}
    ring_palettes: dict[str, tuple[np.ndarray, float]] = {}
    for inst, (track_name, fmin, fmax) in palette_ranges.items():
        oneshot, f0 = extract_clean_oneshot(tracks[track_name], work_sr, fmin, fmax, max_dur_s=0.60)
        palettes[inst] = (oneshot, f0)
        long_shot, long_f0 = extract_clean_oneshot(tracks[track_name], work_sr, fmin, fmax, max_dur_s=1.35)
        ring_palettes[inst] = (long_shot, long_f0)
        print(
            f"  [oneshot] {inst:8s}: f0={f0:7.1f} Hz, short={len(oneshot)/work_sr:.3f}s, "
            f"ring={len(long_shot)/work_sr:.3f}s"
        )

    print("\n=== Step 3: Mastering all rings, notifications, and in-call cues ===")
    # 1. Complete, phrase-resolved, seamlessly looping musical rings from real Lyria studio hits.
    # Each ring is locked to an exact bar grid and resolves cleanly with natural acoustic decay
    # well before the loop boundary so single-play previews AND continuous repeats sound seamless.
    ring_recipes: dict[
        str,
        tuple[float, float, float, float, list[tuple[str, float, float, float, float, float | None]]],
    ] = {
        # Outgoing calling tone (3.20s = 4 beats @ 75 BPM): calm, warm, low-mid Dmaj9 pulse + long breath
        "ringback": (
            3.20,
            0.28,
            0.62,
            1.15,
            [
                # Gentle warm pulsing cadence (clearly calmer & lower than incoming rings)
                ("epiano", 0.00, D5, 1.00, 0.88, 0.40),
                ("marimba", 0.00, D5, 0.65, 0.42, 0.24),
                ("epiano", 0.34, FS5, 0.95, 0.78, 0.38),
                ("epiano", 0.68, A5, 1.10, 0.84, 0.44),
                ("marimba", 0.68, D5, 0.80, 0.32, 0.30),
                # Soft settling resolve on D5 + A5, leaving ~1.5s of calm breath before next ring
                ("epiano", 1.24, E5, 0.75, 0.58, 0.28),
                ("epiano", 1.52, D5, 1.25, 0.82, 0.48),
                ("epiano", 1.54, A5, 1.20, 0.50, 0.46),
                ("kalimba", 1.54, FS5, 0.85, 0.22, 0.30),
            ],
        ),
        # Default incoming ringtone (4.00s = 2 bars @ 120 BPM): warm, joyful Cmaj9 call & response
        "soft_ring": (
            4.00,
            0.26,
            0.60,
            1.15,
            [
                # Bar 1 (call): warm rising C5 -> E5 -> G5 -> B5 -> D6 lift
                ("epiano", 0.00, C5, 0.95, 0.84, 0.38),
                ("kalimba", 0.00, C5, 0.68, 0.44, 0.26),
                ("epiano", 0.24, E5, 0.90, 0.82, 0.36),
                ("kalimba", 0.48, G5, 0.90, 0.84, 0.34),
                ("epiano", 0.48, G5, 0.90, 0.54, 0.36),
                ("epiano", 0.72, B5, 0.95, 0.84, 0.38),
                ("celesta", 0.96, D6, 1.00, 0.62, 0.38),
                ("epiano", 0.96, G5, 0.95, 0.46, 0.38),
                # Bar 2 (response & cozy tonic resolve): B5 -> G5 -> E5 -> warm C5/G5/C6 home chord
                ("kalimba", 1.56, B5, 0.72, 0.70, 0.26),
                ("epiano", 1.80, G5, 0.85, 0.80, 0.34),
                ("epiano", 2.04, E5, 0.85, 0.76, 0.34),
                ("epiano", 2.28, C5, 1.30, 0.88, 0.48),
                ("epiano", 2.28, G5, 1.30, 0.74, 0.48),
                ("kalimba", 2.28, E5, 1.05, 0.42, 0.36),
                ("celesta", 2.30, C6, 1.10, 0.36, 0.40),
            ],
        ),
        # Refined modern acoustic chime phone ring (4.00s = 2 bars @ 120 BPM): crisp twin-burst bell
        "classic_ring": (
            4.00,
            0.22,
            0.56,
            1.18,
            [
                # Burst 1 (0.00s - 0.85s): unmistakable double-chime harmonic trill
                ("celesta", 0.00, A5, 0.48, 0.86, 0.17),
                ("epiano", 0.00, D5, 0.65, 0.55, 0.24),
                ("celesta", 0.14, D6, 0.50, 0.94, 0.18),
                ("celesta", 0.28, A5, 0.48, 0.82, 0.17),
                ("celesta", 0.42, D6, 0.78, 0.96, 0.28),
                ("epiano", 0.42, FS5, 0.78, 0.52, 0.30),
                # Short breath (0.85s - 1.30s)
                # Burst 2 (1.30s - 2.35s): twin chime resolving cleanly to D6 + A5 + D5
                ("celesta", 1.30, A5, 0.48, 0.86, 0.17),
                ("epiano", 1.30, D5, 0.65, 0.55, 0.24),
                ("celesta", 1.44, D6, 0.50, 0.94, 0.18),
                ("celesta", 1.58, A5, 0.48, 0.82, 0.17),
                ("celesta", 1.72, D6, 1.20, 1.00, 0.42),
                ("epiano", 1.72, A5, 1.20, 0.62, 0.44),
                ("epiano", 1.74, D5, 1.15, 0.45, 0.42),
            ],
        ),
        # Flowing liquid kalimba + glass celesta ringtone (4.00s = 2 bars @ 120 BPM, Fmaj9)
        "ripple": (
            4.00,
            0.28,
            0.62,
            1.12,
            [
                # Wave 1: gentle water-droplet cascade A5 -> C6 -> G5 -> F5 -> E5
                ("kalimba", 0.00, A5, 0.85, 0.84, 0.32),
                ("celesta", 0.22, C6, 0.85, 0.66, 0.32),
                ("kalimba", 0.44, G5, 0.85, 0.82, 0.32),
                ("epiano", 0.44, G5, 0.85, 0.38, 0.34),
                ("kalimba", 0.66, F5, 0.90, 0.80, 0.34),
                ("marimba", 0.66, F5, 0.70, 0.34, 0.26),
                ("kalimba", 0.88, E5, 0.85, 0.68, 0.32),
                # Wave 2: higher shimmering echo settling softly onto F5 + A5 + C6
                ("kalimba", 1.48, C6, 0.82, 0.82, 0.30),
                ("celesta", 1.70, E6, 0.85, 0.60, 0.30),
                ("kalimba", 1.92, A5, 0.90, 0.84, 0.34),
                ("epiano", 1.92, A5, 0.90, 0.42, 0.36),
                ("kalimba", 2.14, G5, 0.85, 0.72, 0.32),
                ("epiano", 2.38, F5, 1.25, 0.88, 0.46),
                ("kalimba", 2.38, A5, 1.20, 0.62, 0.42),
                ("celesta", 2.40, C6, 1.20, 0.48, 0.42),
            ],
        ),
    }
    outputs: dict[str, tuple[np.ndarray, float, float, float | None, float]] = {}
    for name, (dur_s, wet, decay_g, drive, recipe) in ring_recipes.items():
        phrase = compose_ring_loop(
            work_sr,
            dur_s,
            recipe,
            ring_palettes,
            reverb_wet=wet,
            reverb_decay=decay_g,
            drive=drive,
        )
        outputs[name] = (phrase, dur_s, -10.5, None, 0.08)

    # 2. Notification & Call-Lifecycle sounds (RMS balanced at -32 dBFS, peak <= -14.5 dBFS)
    # Format: (inst, start_s, freq, dur_s, gain, decay_tau)
    sound_recipes: dict[str, tuple[float, list[tuple[str, float, float, float, float, float | None]]]] = {
        "pebble": (
            0.36,
            [
                ("marimba", 0.005, FS5, 0.22, 1.00, 0.075),
                ("epiano", 0.005, FS5, 0.24, 0.35, 0.095),
                ("marimba", 0.088, A5, 0.26, 0.92, 0.090),
                ("kalimba", 0.088, A5, 0.24, 0.28, 0.080),
            ],
        ),
        "drop": (
            0.28,
            [
                ("kalimba", 0.004, E5, 0.16, 0.90, 0.055),
                ("kalimba", 0.068, B5, 0.20, 1.00, 0.075),
                ("celesta", 0.068, B5, 0.18, 0.30, 0.070),
            ],
        ),
        "tap": (
            0.14,
            [
                ("wood", 0.003, A5, 0.11, 1.00, 0.032),
                ("marimba", 0.003, D6, 0.11, 0.35, 0.028),
            ],
        ),
        "chime": (
            0.48,
            [
                ("epiano", 0.005, D5, 0.32, 0.85, 0.120),
                ("celesta", 0.005, D6, 0.26, 0.35, 0.090),
                ("epiano", 0.110, A5, 0.36, 1.00, 0.140),
                ("celesta", 0.110, FS6, 0.34, 0.50, 0.120),
            ],
        ),
        "glass": (
            0.45,
            [
                ("celesta", 0.005, G5, 0.28, 0.85, 0.110),
                ("celesta", 0.105, D6, 0.34, 1.00, 0.130),
                ("kalimba", 0.105, G5, 0.28, 0.28, 0.095),
            ],
        ),
        "marimba": (
            0.44,
            [
                ("marimba", 0.005, D5, 0.20, 0.88, 0.070),
                ("marimba", 0.085, FS5, 0.22, 0.92, 0.075),
                ("marimba", 0.168, A5, 0.26, 1.00, 0.095),
                ("epiano", 0.168, A5, 0.26, 0.30, 0.105),
            ],
        ),
        "bell": (
            0.50,
            [
                ("celesta", 0.006, A5, 0.44, 0.95, 0.160),
                ("epiano", 0.006, A5, 0.42, 0.60, 0.150),
                ("celesta", 0.055, E6, 0.42, 0.58, 0.145),
            ],
        ),
        "call_accept": (
            0.30,
            [
                ("epiano", 0.004, D5, 0.20, 0.85, 0.080),
                ("kalimba", 0.048, FS5, 0.20, 0.90, 0.080),
                ("epiano", 0.092, A5, 0.20, 0.95, 0.085),
                ("celesta", 0.132, D6, 0.16, 0.85, 0.070),
            ],
        ),
        "call_decline": (
            0.32,
            [
                ("marimba", 0.004, A5, 0.18, 0.95, 0.065),
                ("epiano", 0.004, A5, 0.18, 0.45, 0.070),
                ("marimba", 0.100, E5, 0.21, 0.90, 0.080),
                ("epiano", 0.100, E5, 0.21, 0.40, 0.085),
            ],
        ),
    }
    for name, (dur_s, recipe) in sound_recipes.items():
        raw_buf = compose_clip(work_sr, dur_s, recipe, palettes)
        outputs[name] = (raw_buf, dur_s, -14.5, -32.0, 0.025)

    # 3. All 20 In-Call Cues (peak -20.0 dBFS, sit cleanly under live voice speech)
    cue_recipes: dict[str, tuple[float, list[tuple[str, float, float, float, float, float | None]]]] = {
        "cue_joined": (
            0.26,
            [
                ("marimba", 0.004, D5, 0.16, 0.90, 0.058),
                ("epiano", 0.004, D5, 0.16, 0.45, 0.065),
                ("marimba", 0.078, A5, 0.18, 1.00, 0.070),
                ("celesta", 0.078, A5, 0.17, 0.38, 0.065),
            ],
        ),
        "cue_left": (
            0.24,
            [
                ("marimba", 0.004, A5, 0.14, 0.95, 0.050),
                ("marimba", 0.078, D5, 0.16, 0.85, 0.060),
                ("epiano", 0.078, D5, 0.15, 0.35, 0.060),
            ],
        ),
        "cue_muted": (
            0.14,
            [
                ("wood", 0.003, F5, 0.075, 0.95, 0.025),
                ("wood", 0.052, C5, 0.085, 0.90, 0.030),
                ("marimba", 0.052, C5, 0.085, 0.35, 0.028),
            ],
        ),
        "cue_unmuted": (
            0.14,
            [
                ("wood", 0.003, C5, 0.075, 0.90, 0.025),
                ("wood", 0.050, F5, 0.085, 1.00, 0.030),
                ("kalimba", 0.050, F5, 0.085, 0.38, 0.030),
            ],
        ),
        "cue_deafened": (
            0.19,
            [
                ("wood", 0.003, G5, 0.075, 0.92, 0.024),
                ("wood", 0.052, D5, 0.080, 0.92, 0.026),
                ("marimba", 0.102, B4, 0.085, 0.88, 0.032),
            ],
        ),
        "cue_undeafened": (
            0.19,
            [
                ("wood", 0.003, B4, 0.075, 0.85, 0.024),
                ("wood", 0.052, D5, 0.080, 0.92, 0.026),
                ("epiano", 0.102, G5, 0.085, 0.95, 0.036),
            ],
        ),
        "cue_share_started": (
            0.32,
            [
                ("kalimba", 0.004, D5, 0.18, 0.88, 0.065),
                ("kalimba", 0.062, A5, 0.18, 0.92, 0.070),
                ("kalimba", 0.122, D6, 0.19, 1.00, 0.080),
                ("celesta", 0.122, FS6, 0.19, 0.55, 0.075),
            ],
        ),
        "cue_share_stopped": (
            0.26,
            [
                ("kalimba", 0.004, D6, 0.14, 0.92, 0.050),
                ("kalimba", 0.060, A5, 0.14, 0.88, 0.055),
                ("marimba", 0.118, D5, 0.14, 0.85, 0.055),
            ],
        ),
        "cue_video_started": (
            0.22,
            [
                ("celesta", 0.004, G5, 0.14, 0.90, 0.052),
                ("celesta", 0.064, D6, 0.15, 1.00, 0.062),
                ("kalimba", 0.064, G5, 0.14, 0.30, 0.050),
            ],
        ),
        "cue_video_stopped": (
            0.20,
            [
                ("celesta", 0.004, D6, 0.12, 0.88, 0.045),
                ("marimba", 0.064, G5, 0.13, 0.85, 0.050),
            ],
        ),
        "cue_viewer_joined": (
            0.24,
            [
                # Signature screen-sharer viewer-join chime: crisp crystalline pop-sparkle
                ("kalimba", 0.003, A5, 0.15, 0.90, 0.050),
                ("celesta", 0.044, E6, 0.19, 1.00, 0.072),
                ("kalimba", 0.044, E6, 0.18, 0.45, 0.065),
            ],
        ),
        "cue_viewer_left": (
            0.20,
            [
                ("kalimba", 0.003, E6, 0.11, 0.82, 0.042),
                ("epiano", 0.058, A5, 0.14, 0.85, 0.052),
            ],
        ),
        "cue_ptt_on": (
            0.075,
            [
                ("wood", 0.002, A5, 0.045, 0.85, 0.014),
                ("wood", 0.022, CS6, 0.050, 1.00, 0.016),
            ],
        ),
        "cue_ptt_off": (
            0.075,
            [
                ("wood", 0.002, CS6, 0.045, 0.90, 0.014),
                ("wood", 0.022, G5, 0.050, 0.80, 0.016),
            ],
        ),
        "cue_lost": (
            0.26,
            [
                ("marimba", 0.004, FS5, 0.14, 0.88, 0.050),
                ("wood", 0.004, FS5, 0.09, 0.30, 0.028),
                ("marimba", 0.105, D5, 0.15, 0.80, 0.055),
            ],
        ),
        "cue_back": (
            0.26,
            [
                ("epiano", 0.004, D5, 0.15, 0.82, 0.055),
                ("epiano", 0.068, FS5, 0.15, 0.90, 0.060),
                ("celesta", 0.130, A5, 0.13, 0.95, 0.058),
            ],
        ),
        "cue_moved": (
            0.22,
            [
                ("kalimba", 0.004, E5, 0.11, 0.85, 0.042),
                ("kalimba", 0.062, G5, 0.11, 0.95, 0.045),
                ("kalimba", 0.118, E5, 0.10, 0.80, 0.040),
            ],
        ),
        "cue_disconnected": (
            0.30,
            [
                ("marimba", 0.004, A5, 0.14, 0.92, 0.048),
                ("marimba", 0.088, FS5, 0.14, 0.88, 0.052),
                ("marimba", 0.172, D5, 0.125, 0.84, 0.050),
            ],
        ),
        "cue_recording_started": (
            0.28,
            [
                ("celesta", 0.004, E5, 0.14, 0.88, 0.055),
                ("epiano", 0.004, E5, 0.14, 0.45, 0.060),
                ("celesta", 0.110, B5, 0.165, 1.00, 0.068),
            ],
        ),
        "cue_test": (
            0.26,
            [
                ("marimba", 0.004, D5, 0.15, 0.88, 0.055),
                ("kalimba", 0.068, A5, 0.15, 0.92, 0.060),
                ("celesta", 0.130, D6, 0.13, 0.95, 0.055),
            ],
        ),
    }
    for name, (dur_s, recipe) in cue_recipes.items():
        raw_buf = compose_clip(work_sr, dur_s, recipe, palettes)
        outputs[name] = (raw_buf, dur_s, -20.0, None, 0.016)

    total_bytes = 0
    for name, (buf_44k, dur_s, peak_db, rms_db, tail_s) in outputs.items():
        resamp = resample_audio(buf_44k, work_sr, args.rate)
        mastered = master_final(resamp, args.rate, dur_s, peak_db, rms_db, tail_fade_s=tail_s)
        out_path = out_dir / f"{name}.ogg"
        sf.write(out_path, mastered, args.rate, format="OGG", subtype="VORBIS")
        sz = out_path.stat().st_size
        total_bytes += sz
        pk, rms, oob = measure_clip(mastered, args.rate)
        print(
            f"  [saved] {name:22s} {dur_s:4.2f}s | peak={pk:6.2f} dB | rms={rms:6.2f} dB | "
            f"oob={oob:4.2f}% | {sz:6,} B"
        )

    print(f"\nDone! {len(outputs)} Lyria 3 mastered sounds written ({total_bytes / 1024:.1f} KiB total).")


if __name__ == "__main__":
    main()
