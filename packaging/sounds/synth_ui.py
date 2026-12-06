#!/usr/bin/env python3
"""Flagship crystal-clear, zero-mud 48 kHz STEREO digital UI synthesizer for TinyClient.

Discord-inspired (but cleaner and sleeker): silky modern electronic synthesis
(warm-body rounded digital plucks, lush zero-buzz resonant filter envelopes,
pure crystalline FM glass chimes, tactile bubble pops, symmetric stereo unison,
and high-passed micro-shimmer delay).

ZERO acoustic instruments (no Rhodes, marimba, kalimba, bells), ZERO room-reverb
mud, ZERO 8-bit chiptune buzz, ZERO backing tracks.

Usage:
    uv run --with numpy --with scipy --with soundfile \
        packaging/sounds/synth_ui.py \
        --out crates/mediad/assets/sounds \
        --previews /path/to/previews
"""

from __future__ import annotations

import argparse
import json
import math
from pathlib import Path

import numpy as np
from scipy import signal
import soundfile as sf

SR = 48_000


def midi_hz(m: float) -> float:
    return 440.0 * (2.0 ** ((m - 69.0) / 12.0))


NOTE_NAMES = ["C", "Cs", "D", "Ds", "E", "F", "Fs", "G", "Gs", "A", "As", "B"]
N: dict[str, float] = {}
for octv in range(2, 8):
    for idx, nm in enumerate(NOTE_NAMES):
        N[f"{nm}{octv}"] = midi_hz(12 * (octv + 1) + idx)


# ---------------------------------------------------------------------------
# Core Silky Zero-Mud Digital Synthesis Primitives (48 kHz Stereo)
# ---------------------------------------------------------------------------

def env_ad(n: int, attack_s: float, decay_s: float, hold_s: float = 0.0) -> np.ndarray:
    """Click-free smooth cosine attack, optional micro-hold, smooth exponential decay."""
    atk_n = max(2, int(round(attack_s * SR)))
    hold_n = int(round(hold_s * SR))
    env = np.ones(n, dtype=np.float64)
    if atk_n < n:
        env[:atk_n] = 0.5 - 0.5 * np.cos(np.pi * np.linspace(0.0, 1.0, atk_n))
    dec_start = min(n, atk_n + hold_n)
    if dec_start < n:
        td = np.arange(n - dec_start, dtype=np.float64) / SR
        env[dec_start:] = np.exp(-td / max(decay_s, 1e-4))
    tail_n = min(n // 4, int(0.008 * SR))
    if tail_n > 2:
        env[-tail_n:] *= 0.5 + 0.5 * np.cos(np.pi * np.linspace(0.0, 1.0, tail_n))
    return env


def svf_lowpass_env(x: np.ndarray, cutoff_hz: np.ndarray, q: float = 1.35) -> np.ndarray:
    """ZDF 2-pole resonant state-variable lowpass with time-varying cutoff."""
    n = len(x)
    y = np.empty(n, dtype=np.float64)
    ic1 = 0.0
    ic2 = 0.0
    k = 1.0 / max(q, 0.5)
    fc = np.clip(cutoff_hz, 40.0, SR * 0.40)
    g = np.tan(np.pi * fc / SR)
    a1 = 1.0 / (1.0 + g * (g + k))
    a2 = g * a1
    a3 = g * a2
    for i in range(n):
        v3 = x[i] - ic2
        v1 = a1[i] * ic1 + a2[i] * v3
        v2 = ic2 + a2[i] * ic1 + a3[i] * v3
        ic1 = 2.0 * v1 - ic1
        ic2 = 2.0 * v2 - ic2
        y[i] = v2
    return y


def silky_wave(phase: np.ndarray, warmth: float = 0.5) -> np.ndarray:
    """Modern glossy Serum-style harmonic wave (rich 1st-4th harmonics, ZERO 8-bit buzz!)."""
    # Strong fundamental + lush 2nd + smooth 3rd + delicate 4th/5th — NO harsh 7th/9th square buzz!
    return (
        0.74 * np.sin(phase)
        + (0.28 + 0.10 * warmth) * np.sin(2.0 * phase)
        + (0.14 - 0.04 * warmth) * np.sin(3.0 * phase)
        + 0.07 * np.sin(4.0 * phase)
        + 0.03 * np.sin(5.0 * phase)
    )


def pan_gains(pan: float) -> tuple[float, float]:
    ang = (np.clip(pan, -1.0, 1.0) + 1.0) * (math.pi * 0.25)
    return math.cos(ang), math.sin(ang)


def mix_stereo(buf: np.ndarray, sig: np.ndarray, start_s: float, gain: float = 1.0, pan: float = 0.0) -> None:
    i0 = max(0, int(round(start_s * SR)))
    if i0 >= len(buf):
        return
    n = min(len(sig), len(buf) - i0)
    if n <= 0:
        return
    gl, gr = pan_gains(pan)
    if sig.ndim == 1:
        buf[i0 : i0 + n, 0] += sig[:n] * (gain * gl)
        buf[i0 : i0 + n, 1] += sig[:n] * (gain * gr)
    else:
        buf[i0 : i0 + n, 0] += sig[:n, 0] * (gain * gl * math.sqrt(2.0))
        buf[i0 : i0 + n, 1] += sig[:n, 1] * (gain * gr * math.sqrt(2.0))


# ---------------------------------------------------------------------------
# Flagship Silky Modern Electronic UI Voices (ZERO mud, ZERO 8-bit buzz!)
# ---------------------------------------------------------------------------

def voice_silky_pluck(
    freq: float,
    dur_s: float,
    *,
    decay_s: float = 0.18,
    bright: float = 0.85,
    q: float = 1.35,
    pitch_pop: float = 0.025,
    pitch_pop_ms: float = 10.0,
    unison_cents: float = 7.0,
    attack_s: float = 0.003,
    sub_mix: float = 0.24,
) -> np.ndarray:
    """Silky, round, elastic modern UI synth pluck (Discord/Apple aesthetic, ZERO chiptune edge).

    Combines a pure warm sub-fundamental pillow, symmetric stereo-detuned silky harmonics
    through a smooth resonant filter sweep, and a delicate glossy attack sheen.
    """
    n = max(64, int(round(dur_s * SR)))
    t = np.arange(n, dtype=np.float64) / SR
    f_t = freq * (1.0 + pitch_pop * np.exp(-t / max(pitch_pop_ms * 0.001, 1e-4)))

    det = 2.0 ** (unison_cents / 1200.0)
    ph_c = np.cumsum(2.0 * np.pi * f_t / SR)
    ph_l = np.cumsum(2.0 * np.pi * (f_t / det) / SR) + 0.42
    ph_r = np.cumsum(2.0 * np.pi * (f_t * det) / SR) + 1.37

    raw_l = 0.56 * silky_wave(ph_c, 0.55) + 0.44 * silky_wave(ph_l, 0.45)
    raw_r = 0.56 * silky_wave(ph_c, 0.55) + 0.44 * silky_wave(ph_r, 0.45)

    # Smooth silky resonant filter sweep (NEVER screechy above 5.2 kHz!)
    fc_hi = min(5_400.0, freq * (3.8 + 3.2 * bright))
    fc_lo = min(2_200.0, max(freq * 1.35, 520.0))
    fc_env = fc_lo + (fc_hi - fc_lo) * np.exp(-t / max(0.038 + 0.040 * bright, 0.025))

    fil_l = svf_lowpass_env(raw_l, fc_env, q=q)
    fil_r = svf_lowpass_env(raw_r, fc_env, q=q)

    # Pure clean fundamental body (gives lush, punchy, expensive warmth with ZERO mud!)
    sub = np.sin(ph_c) * sub_mix * np.exp(-t / max(decay_s * 0.9, 0.04))

    # Whisper-soft glossy harmonic attack kiss (pure 2x octave sine, zero buzz)
    gloss = np.sin(2.0 * ph_c) * np.exp(-t / 0.032) * (0.14 * bright)

    amp = env_ad(n, attack_s, decay_s)
    out = np.empty((n, 2), dtype=np.float64)
    out[:, 0] = (fil_l + sub + gloss) * amp
    out[:, 1] = (fil_r + sub + gloss) * amp
    return out


def voice_velvet_synth(
    freq: float,
    dur_s: float,
    *,
    attack_s: float = 0.020,
    hold_s: float = 0.08,
    decay_s: float = 0.34,
    sheen: float = 0.45,
    unison_cents: float = 6.5,
    pulse_lfo_hz: float = 0.0,
    pulse_lfo_depth: float = 0.0,
) -> np.ndarray:
    """Ultra-clean, silky modern electronic calling tone (pure crystal warmth, ZERO mud!)."""
    n = max(64, int(round(dur_s * SR)))
    t = np.arange(n, dtype=np.float64) / SR
    det = 2.0 ** (unison_cents / 1200.0)

    ph_c = 2.0 * np.pi * freq * t
    ph_l = 2.0 * np.pi * (freq / det) * t + 0.35
    ph_r = 2.0 * np.pi * (freq * det) * t + 1.05

    # Pure fundamental + silky soft 2nd & subtle 3rd harmonic glow (NO harsh FM clang)
    h2_env = np.exp(-t / max(decay_s * 0.75, 0.06))
    h3_env = np.exp(-t / max(decay_s * 0.40, 0.04))
    idx = (0.35 * sheen) * np.exp(-t / 0.12)

    s_l = (
        0.58 * np.sin(ph_c + idx * np.sin(2.0 * ph_c))
        + 0.32 * np.sin(ph_l)
        + (0.18 * sheen) * np.sin(2.0 * ph_l) * h2_env
        + (0.06 * sheen) * np.sin(3.0 * ph_c) * h3_env
    )
    s_r = (
        0.58 * np.sin(ph_c + idx * np.sin(2.0 * ph_c))
        + 0.32 * np.sin(ph_r)
        + (0.18 * sheen) * np.sin(2.0 * ph_r) * h2_env
        + (0.06 * sheen) * np.sin(3.0 * ph_c) * h3_env
    )

    amp = env_ad(n, attack_s, decay_s, hold_s=hold_s)
    if pulse_lfo_hz > 0.0 and pulse_lfo_depth > 0.0:
        amp *= 1.0 - pulse_lfo_depth * (0.5 - 0.5 * np.cos(2.0 * np.pi * pulse_lfo_hz * t))

    out = np.empty((n, 2), dtype=np.float64)
    out[:, 0] = s_l * amp
    out[:, 1] = s_r * amp
    return out


def voice_glass_chime(
    freq: float,
    dur_s: float,
    *,
    decay_s: float = 0.28,
    attack_s: float = 0.004,
    fm_index: float = 0.75,
    unison_cents: float = 5.0,
) -> np.ndarray:
    """Silky pure crystal glass chime (smooth harmonic ratios ONLY — never metallic/screechy)."""
    n = max(64, int(round(dur_s * SR)))
    t = np.arange(n, dtype=np.float64) / SR
    det = 2.0 ** (unison_cents / 1200.0)

    ph_c = 2.0 * np.pi * freq * t
    ph_l = 2.0 * np.pi * (freq / det) * t + 0.2
    ph_r = 2.0 * np.pi * (freq * det) * t + 0.9

    idx = fm_index * np.exp(-t / 0.075) + 0.02
    s_l = 0.64 * np.sin(ph_c + idx * np.sin(2.0 * ph_c)) + 0.36 * np.sin(ph_l) + 0.10 * np.sin(3.0 * ph_c) * np.exp(-t / 0.11)
    s_r = 0.64 * np.sin(ph_c + idx * np.sin(2.0 * ph_c)) + 0.36 * np.sin(ph_r) + 0.10 * np.sin(3.0 * ph_c) * np.exp(-t / 0.11)

    amp = env_ad(n, attack_s, decay_s)
    out = np.empty((n, 2), dtype=np.float64)
    out[:, 0] = s_l * amp
    out[:, 1] = s_r * amp
    return out


def voice_bubble_pop(
    f_start: float,
    f_end: float,
    dur_s: float,
    *,
    glide_s: float = 0.032,
    decay_s: float = 0.085,
    attack_s: float = 0.002,
    harmonic: float = 0.18,
    unison_cents: float = 4.5,
) -> np.ndarray:
    """Silky, round, tactile UI bubble-pop with exponential pitch glide."""
    n = max(48, int(round(dur_s * SR)))
    t = np.arange(n, dtype=np.float64) / SR
    f_t = f_end + (f_start - f_end) * np.exp(-t / max(glide_s, 1e-4))
    det = 2.0 ** (unison_cents / 1200.0)
    ph_c = np.cumsum(2.0 * np.pi * f_t / SR)
    ph_l = np.cumsum(2.0 * np.pi * (f_t / det) / SR)
    ph_r = np.cumsum(2.0 * np.pi * (f_t * det) / SR) + 0.18

    h_env = np.exp(-t / max(decay_s * 0.45, 0.01))
    s_l = 0.68 * np.sin(ph_c) + 0.32 * np.sin(ph_l) + harmonic * np.sin(2.0 * ph_c) * h_env
    s_r = 0.68 * np.sin(ph_c) + 0.32 * np.sin(ph_r) + harmonic * np.sin(2.0 * ph_c) * h_env
    amp = env_ad(n, attack_s, decay_s)
    out = np.empty((n, 2), dtype=np.float64)
    out[:, 0] = s_l * amp
    out[:, 1] = s_r * amp
    return out


def voice_tactile_tick(
    f_start: float,
    f_end: float,
    dur_s: float,
    *,
    glide_s: float = 0.014,
    decay_s: float = 0.026,
    fm_index: float = 0.55,
) -> np.ndarray:
    """Ultra-crisp, round modern digital switch click-pop (mute, unmute, tap, PTT)."""
    n = max(32, int(round(dur_s * SR)))
    t = np.arange(n, dtype=np.float64) / SR
    f_t = f_end + (f_start - f_end) * np.exp(-t / max(glide_s, 1e-4))
    ph = np.cumsum(2.0 * np.pi * f_t / SR)
    idx = fm_index * np.exp(-t / 0.010)
    s = np.sin(ph + idx * np.sin(2.0 * ph)) + 0.18 * np.sin(2.0 * ph) * np.exp(-t / 0.012)
    amp = env_ad(n, 0.0014, decay_s)
    mono = s * amp
    return np.column_stack([mono, mono])


# ---------------------------------------------------------------------------
# Zero-Mud Spatial Shimmer & Mastering
# ---------------------------------------------------------------------------

def stereo_crystal_echo(
    buf: np.ndarray,
    delay_l_s: float = 0.145,
    delay_r_s: float = 0.225,
    feedback: float = 0.24,
    wet: float = 0.16,
    hp_hz: float = 550.0,
    lp_hz: float = 6_500.0,
) -> np.ndarray:
    """Silky, band-clean ping-pong stereo echo — ZERO low-mid mud, ZERO harsh fizz."""
    if wet <= 0.0:
        return buf.copy()
    sos_hp = signal.butter(3, hp_hz / (SR * 0.5), btype="highpass", output="sos")
    sos_lp = signal.butter(2, lp_hz / (SR * 0.5), btype="lowpass", output="sos")
    send = np.column_stack([
        signal.sosfilt(sos_lp, signal.sosfilt(sos_hp, buf[:, 0])),
        signal.sosfilt(sos_lp, signal.sosfilt(sos_hp, buf[:, 1])),
    ])

    dl = max(1, int(round(delay_l_s * SR)))
    dr = max(1, int(round(delay_r_s * SR)))
    n = len(buf)
    echo = np.zeros_like(buf)
    tap_l = send[:, 1].copy()
    tap_r = send[:, 0].copy()
    gain = 1.0
    off_l = dl
    off_r = dr
    for _ in range(5):
        if off_l < n:
            echo[off_l:, 0] += tap_l[: n - off_l] * gain
        if off_r < n:
            echo[off_r:, 1] += tap_r[: n - off_r] * gain
        gain *= feedback
        tap_l, tap_r = tap_r, tap_l
        off_l += dr
        off_r += dl

    return buf + echo * wet


def master_silky(
    buf: np.ndarray,
    peak_db: float,
    *,
    hp_hz: float = 70.0,
    lp_hz: float = 14_000.0,
    mud_cut_db: float = -1.8,
    target_rms_db: float | None = None,
    tail_zero_s: float = 0.04,
) -> np.ndarray:
    """Clean mastering: gentle HPF/LPF, subtle 320 Hz clarity dip, exact peak, zero-click edges."""
    x = buf.astype(np.float64).copy()

    hp = signal.butter(2, hp_hz / (SR * 0.5), btype="highpass", output="sos")
    lp = signal.butter(2, lp_hz / (SR * 0.5), btype="lowpass", output="sos")
    x[:, 0] = signal.sosfiltfilt(lp, signal.sosfiltfilt(hp, x[:, 0]))
    x[:, 1] = signal.sosfiltfilt(lp, signal.sosfiltfilt(hp, x[:, 1]))

    if abs(mud_cut_db) > 0.05:
        w0 = 2.0 * math.pi * 320.0 / SR
        A = 10.0 ** (mud_cut_db / 40.0)
        alpha = math.sin(w0) / (2.0 * 1.1)
        b = np.array([1.0 + alpha * A, -2.0 * math.cos(w0), 1.0 - alpha * A])
        a = np.array([1.0 + alpha / A, -2.0 * math.cos(w0), 1.0 - alpha / A])
        b /= a[0]
        a /= a[0]
        x[:, 0] = signal.lfilter(b, a, x[:, 0])
        x[:, 1] = signal.lfilter(b, a, x[:, 1])

    head = min(len(x) // 10, int(0.002 * SR))
    tail = min(len(x) // 4, int(tail_zero_s * SR))
    if head > 2:
        r = 0.5 - 0.5 * np.cos(np.pi * np.linspace(0.0, 1.0, head))
        x[:head, 0] *= r
        x[:head, 1] *= r
    if tail > 2:
        r = 0.5 + 0.5 * np.cos(np.pi * np.linspace(0.0, 1.0, tail))
        x[-tail:, 0] *= r
        x[-tail:, 1] *= r

    pk = float(np.max(np.abs(x)))
    if pk > 1e-12:
        x *= (10.0 ** (peak_db / 20.0)) / pk

    if target_rms_db is not None:
        rms = math.sqrt(float(np.mean(x * x)))
        if rms > 1e-12:
            cur_db = 20.0 * math.log10(rms)
            if cur_db > target_rms_db:
                x *= 10.0 ** ((target_rms_db - cur_db) / 20.0)

    x[0, :] = 0.0
    x[-1, :] = 0.0
    return x.astype(np.float32)


# ---------------------------------------------------------------------------
# PART 1: The 4 Call Rings — Warm-Silky Mid-Register Electronic UI Perfection!
# ---------------------------------------------------------------------------

def build_soft_ring_a() -> np.ndarray:
    """Option A — Silky Discord-Style Bouncy Synth Ring (3.25s, C4-E5 warm-modern register).

    Punchy, elastic, smooth mid-register digital synth plucks (ZERO squeaky highs,
    ZERO 8-bit buzz, ZERO muddy Rhodes/marimba!). Unmistakable modern incoming call.
    """
    dur = 3.25
    buf = np.zeros((int(round(dur * SR)), 2), dtype=np.float64)

    # Warm, bouncy, iconic 2-phrase call cadence in Fmaj9 (F4 - C5 - A4 - C5 - F5 / G4 - D5 - C5 - F5!)
    notes = [
        # Phrase 1 (0.00s - 0.85s): warm bouncy call
        (0.000, N["F4"], 0.28, 0.16, 0.82, 0.88, -0.18),
        (0.145, N["C5"], 0.30, 0.17, 0.94, 0.96, 0.18),
        (0.310, N["A4"], 0.24, 0.13, 0.72, 0.78, -0.12),
        (0.455, N["C5"], 0.44, 0.24, 1.00, 0.96, 0.10),
        # Phrase 2 (0.98s - 1.95s): brighter joyful lift & resolve
        (0.980, N["G4"], 0.26, 0.15, 0.84, 0.86, -0.20),
        (1.125, N["D5"], 0.30, 0.17, 0.96, 0.96, 0.20),
        (1.290, N["C5"], 0.24, 0.14, 0.82, 0.84, -0.10),
        (1.435, N["F5"], 0.62, 0.32, 1.05, 1.00, 0.00),
    ]
    for st, hz, d, dec, br, g, pan in notes:
        mix_stereo(buf, voice_silky_pluck(hz, d, decay_s=dec, bright=br, q=1.40, pitch_pop=0.028, unison_cents=7.5), st, gain=g, pan=pan)

    # Silky warm harmonic chord cushion on the two resting accents (0.455s and 1.435s)
    mix_stereo(buf, voice_velvet_synth(N["F4"], 0.46, attack_s=0.010, hold_s=0.03, decay_s=0.22, sheen=0.45), 0.455, gain=0.40, pan=-0.20)
    mix_stereo(buf, voice_velvet_synth(N["A4"], 0.60, attack_s=0.012, hold_s=0.04, decay_s=0.30, sheen=0.50), 1.435, gain=0.42, pan=-0.24)
    mix_stereo(buf, voice_velvet_synth(N["C5"], 0.58, attack_s=0.012, hold_s=0.04, decay_s=0.28, sheen=0.50), 1.435, gain=0.36, pan=0.24)
    mix_stereo(buf, voice_glass_chime(N["C6"], 0.42, decay_s=0.20, fm_index=0.50), 1.435, gain=0.16, pan=0.0)

    buf = stereo_crystal_echo(buf, delay_l_s=0.145, delay_r_s=0.260, feedback=0.22, wet=0.16, hp_hz=520.0, lp_hz=5_500.0)
    return master_silky(buf, -10.5, hp_hz=75.0, lp_hz=11_000.0, mud_cut_db=-1.8, tail_zero_s=0.22)


def build_soft_ring_b() -> np.ndarray:
    """Option B — Sleek Twin-Pulse Modern Synth Ring (3.20s, D4-D5 register).

    Ultra-clean, crisp, minimalist 2-burst electronic ring — right between a phone ring
    and a glossy modern UI synth sound (super punchy, zero toy/chiptune feel!).
    """
    dur = 3.20
    buf = np.zeros((int(round(dur * SR)), 2), dtype=np.float64)

    # Burst 1 (0.00s - 0.72s): tight rhythmic 3-hit pulse (D4 -> A4 -> D5)
    # Burst 2 (0.94s - 1.82s): lifted answer (E4 -> B4 -> Fs5 + D5 bloom!)
    hits = [
        (0.000, N["D4"], 0.26, 0.14, 0.80, 0.86, -0.18),
        (0.135, N["A4"], 0.28, 0.16, 0.92, 0.94, 0.16),
        (0.280, N["D5"], 0.48, 0.24, 1.00, 0.98, 0.00),

        (0.940, N["E4"], 0.26, 0.14, 0.84, 0.86, -0.20),
        (1.075, N["B4"], 0.28, 0.16, 0.94, 0.94, 0.18),
        (1.220, N["Fs5"], 0.64, 0.32, 1.05, 1.00, 0.00),
    ]
    for st, hz, d, dec, br, g, pan in hits:
        mix_stereo(buf, voice_silky_pluck(hz, d, decay_s=dec, bright=br, q=1.35, pitch_pop=0.022, unison_cents=7.0), st, gain=g, pan=pan)
        mix_stereo(buf, voice_glass_chime(hz * 2.0, d * 0.8, decay_s=dec * 0.75, fm_index=0.45), st, gain=g * 0.18, pan=-pan)

    # Clean velvet fifth bloom on each burst landing
    mix_stereo(buf, voice_velvet_synth(N["A4"], 0.46, attack_s=0.010, hold_s=0.03, decay_s=0.22, sheen=0.45), 0.280, gain=0.38, pan=-0.22)
    mix_stereo(buf, voice_velvet_synth(N["D5"], 0.62, attack_s=0.012, hold_s=0.04, decay_s=0.30, sheen=0.50), 1.220, gain=0.44, pan=-0.22)
    mix_stereo(buf, voice_velvet_synth(N["A4"], 0.58, attack_s=0.012, hold_s=0.04, decay_s=0.28, sheen=0.42), 1.220, gain=0.34, pan=0.22)

    buf = stereo_crystal_echo(buf, delay_l_s=0.135, delay_r_s=0.250, feedback=0.22, wet=0.16, hp_hz=500.0, lp_hz=5_500.0)
    return master_silky(buf, -10.5, hp_hz=70.0, lp_hz=11_000.0, mud_cut_db=-1.8, tail_zero_s=0.22)


def build_soft_ring_c() -> np.ndarray:
    """Option C — Bubbly Elastic Glass-Pop Call Ring (3.20s, C4-E5 register).

    Playful, springy, super-clean Discord-meets-Apple bubbly electronic ring — round
    tactile bubble-pops layered with glossy mid-register synth plucks!
    """
    dur = 3.20
    buf = np.zeros((int(round(dur * SR)), 2), dtype=np.float64)

    # Playful elastic syncopated ring figure (G4 -> B4 -> D5 -> B4 -> G5 / E5 -> D5 -> G5)
    hits = [
        (0.000, N["G4"], 0.22, 0.12, 0.85, 0.86, -0.22),
        (0.125, N["B4"], 0.22, 0.12, 0.90, 0.90, 0.18),
        (0.250, N["D5"], 0.34, 0.18, 1.00, 0.98, -0.10),
        (0.470, N["B4"], 0.22, 0.12, 0.82, 0.82, 0.18),
        (0.600, N["E5"], 0.44, 0.22, 1.02, 0.96, 0.00),

        (1.060, N["G4"], 0.22, 0.12, 0.85, 0.86, -0.22),
        (1.185, N["D5"], 0.24, 0.13, 0.95, 0.92, 0.20),
        (1.320, N["E5"], 0.24, 0.14, 0.98, 0.94, -0.14),
        (1.460, N["G5"], 0.58, 0.30, 1.05, 1.00, 0.00),
    ]
    for st, hz, d, dec, br, g, pan in hits:
        mix_stereo(buf, voice_silky_pluck(hz, d, decay_s=dec, bright=br, q=1.45, pitch_pop=0.038, unison_cents=7.5), st, gain=g * 0.78, pan=pan)
        mix_stereo(buf, voice_bubble_pop(hz * 0.88, hz, d * 0.85, glide_s=0.018, decay_s=dec * 0.85, harmonic=0.16), st, gain=g * 0.36, pan=-pan * 0.4)

    mix_stereo(buf, voice_velvet_synth(N["B4"], 0.56, attack_s=0.012, hold_s=0.03, decay_s=0.28, sheen=0.45), 1.460, gain=0.40, pan=-0.24)
    mix_stereo(buf, voice_velvet_synth(N["D5"], 0.56, attack_s=0.012, hold_s=0.03, decay_s=0.28, sheen=0.45), 1.460, gain=0.38, pan=0.24)

    buf = stereo_crystal_echo(buf, delay_l_s=0.130, delay_r_s=0.245, feedback=0.22, wet=0.16, hp_hz=550.0, lp_hz=5_500.0)
    return master_silky(buf, -10.5, hp_hz=80.0, lp_hz=11_000.0, mud_cut_db=-1.8, tail_zero_s=0.22)


def build_ringback_a() -> np.ndarray:
    """Option A — Silky Modern Twin-Pulse Ringback (3.00s, refined from the v4_b winner!).

    Unmistakable, ultra-clean modern electronic outgoing calling tone: two velvety,
    crystal-clear harmonic pulses (D5 + A4 warmth) breathing into 1.7s serene silence.
    ZERO mud, ZERO Rhodes, ZERO music!
    """
    dur = 3.00
    buf = np.zeros((int(round(dur * SR)), 2), dtype=np.float64)

    for st, g, pan in [(0.020, 0.88, -0.06), (0.480, 0.98, 0.06)]:
        mix_stereo(
            buf,
            voice_velvet_synth(N["D5"], 0.62, attack_s=0.022, hold_s=0.11, decay_s=0.24, sheen=0.48, unison_cents=6.0, pulse_lfo_hz=5.5, pulse_lfo_depth=0.08),
            st,
            gain=g,
            pan=pan,
        )
        mix_stereo(
            buf,
            voice_velvet_synth(N["A4"], 0.58, attack_s=0.024, hold_s=0.10, decay_s=0.22, sheen=0.30, unison_cents=5.0),
            st,
            gain=g * 0.44,
            pan=-pan,
        )
        mix_stereo(
            buf,
            voice_glass_chime(N["A5"], 0.48, attack_s=0.022, decay_s=0.18, fm_index=0.35),
            st + 0.008,
            gain=g * 0.16,
            pan=-pan * 2.0,
        )

    buf = stereo_crystal_echo(buf, delay_l_s=0.160, delay_r_s=0.275, feedback=0.20, wet=0.14, hp_hz=600.0, lp_hz=5_200.0)
    return master_silky(buf, -10.5, hp_hz=85.0, lp_hz=10_500.0, mud_cut_db=-1.6, tail_zero_s=0.26)


def build_ringback_b() -> np.ndarray:
    """Option B — Warm Ascending Electronic Dual-Pulse Ringback (3.00s).

    Silky rising fifth calling pulse (A4 -> E5) with pure glassy sheen + calm 1.65s breath.
    """
    dur = 3.00
    buf = np.zeros((int(round(dur * SR)), 2), dtype=np.float64)

    mix_stereo(buf, voice_velvet_synth(N["A4"], 0.62, attack_s=0.022, hold_s=0.07, decay_s=0.25, sheen=0.45, unison_cents=6.0), 0.020, gain=0.86, pan=-0.08)
    mix_stereo(buf, voice_velvet_synth(N["E5"], 0.92, attack_s=0.024, hold_s=0.10, decay_s=0.35, sheen=0.52, unison_cents=6.5), 0.340, gain=0.98, pan=0.08)
    mix_stereo(buf, voice_velvet_synth(N["A4"], 0.78, attack_s=0.030, hold_s=0.06, decay_s=0.30, sheen=0.25, unison_cents=5.0), 0.340, gain=0.36, pan=-0.12)
    mix_stereo(buf, voice_glass_chime(N["B5"], 0.65, attack_s=0.024, decay_s=0.26, fm_index=0.38), 0.350, gain=0.16, pan=0.18)

    buf = stereo_crystal_echo(buf, delay_l_s=0.175, delay_r_s=0.300, feedback=0.20, wet=0.15, hp_hz=600.0, lp_hz=5_200.0)
    return master_silky(buf, -10.5, hp_hz=85.0, lp_hz=10_500.0, mud_cut_db=-1.6, tail_zero_s=0.26)


def build_ringback_c() -> np.ndarray:
    """Option C — Smooth Sonar-Breath Digital Calling Tone (3.10s).

    Single cohesive, hypnotic, ultra-modern soft pulsing digital tone (E4 + B4 + E5
    gentle electronic trill-swell over 1.25s -> 1.85s clean silence). Very sleek & calm!
    """
    dur = 3.10
    buf = np.zeros((int(round(dur * SR)), 2), dtype=np.float64)

    mix_stereo(buf, voice_velvet_synth(N["E4"], 1.35, attack_s=0.050, hold_s=0.42, decay_s=0.34, sheen=0.35, unison_cents=5.5, pulse_lfo_hz=3.2, pulse_lfo_depth=0.22), 0.020, gain=0.72, pan=0.0)
    mix_stereo(buf, voice_velvet_synth(N["B4"], 1.35, attack_s=0.055, hold_s=0.42, decay_s=0.34, sheen=0.50, unison_cents=6.5, pulse_lfo_hz=3.2, pulse_lfo_depth=0.26), 0.020, gain=0.88, pan=-0.10)
    mix_stereo(buf, voice_velvet_synth(N["E5"], 1.25, attack_s=0.065, hold_s=0.36, decay_s=0.32, sheen=0.42, unison_cents=7.0, pulse_lfo_hz=3.2, pulse_lfo_depth=0.30), 0.030, gain=0.44, pan=0.12)

    buf = stereo_crystal_echo(buf, delay_l_s=0.180, delay_r_s=0.305, feedback=0.18, wet=0.12, hp_hz=600.0, lp_hz=5_000.0)
    return master_silky(buf, -10.5, hp_hz=80.0, lp_hz=10_000.0, mud_cut_db=-1.6, tail_zero_s=0.28)


def build_classic_ring() -> np.ndarray:
    """Modern Silky Digital Double-Ring (3.20s, warm A4/E5 register — ZERO shrill screech!).

    Refined, unmistakable twin phone-ring bursts rendered in silky, crystal-clear
    modern harmonic synth — classy, crisp, pleasant across a room.
    """
    dur = 3.20
    buf = np.zeros((int(round(dur * SR)), 2), dtype=np.float64)

    # Two silky harmonic ring bursts (0.00-0.62s and 0.90-1.60s) with gentle 14 Hz shimmer trill
    for burst_start, is_second in [(0.000, False), (0.900, True)]:
        d_burst = 0.72 if is_second else 0.62
        dec = 0.22 if is_second else 0.16
        # Warm silky twin harmonic ring (A4 + E5 + soft A5 shimmer, smooth 13 Hz digital ring trill)
        mix_stereo(
            buf,
            voice_velvet_synth(N["A4"], d_burst, attack_s=0.015, hold_s=0.34, decay_s=dec, sheen=0.55, unison_cents=6.0, pulse_lfo_hz=13.5, pulse_lfo_depth=0.36),
            burst_start,
            gain=0.82,
            pan=-0.10,
        )
        mix_stereo(
            buf,
            voice_velvet_synth(N["E5"], d_burst, attack_s=0.015, hold_s=0.34, decay_s=dec, sheen=0.60, unison_cents=6.5, pulse_lfo_hz=13.5, pulse_lfo_depth=0.40),
            burst_start,
            gain=0.76,
            pan=0.10,
        )
        mix_stereo(
            buf,
            voice_glass_chime(N["A5"], 0.36, attack_s=0.004, decay_s=0.16, fm_index=0.50),
            burst_start,
            gain=0.28,
            pan=0.0,
        )

    buf = stereo_crystal_echo(buf, delay_l_s=0.130, delay_r_s=0.235, feedback=0.18, wet=0.14, hp_hz=650.0, lp_hz=5_200.0)
    return master_silky(buf, -10.5, hp_hz=90.0, lp_hz=10_500.0, mud_cut_db=-1.8, tail_zero_s=0.24)


def build_ripple() -> np.ndarray:
    """Silky Liquid Crystal Bubble Ring (3.25s, warm F4-F5 register — ZERO squeaky highs!)."""
    dur = 3.25
    buf = np.zeros((int(round(dur * SR)), 2), dtype=np.float64)

    drops = [
        (0.000, N["F4"], 0.34, 0.18, 0.82, -0.28),
        (0.185, N["C5"], 0.36, 0.20, 0.90, 0.26),
        (0.380, N["A4"], 0.34, 0.18, 0.84, -0.18),
        (0.585, N["E5"], 0.50, 0.26, 0.96, 0.20),

        (1.100, N["C5"], 0.34, 0.18, 0.86, -0.24),
        (1.290, N["G5"], 0.38, 0.20, 0.92, 0.24),
        (1.490, N["F5"], 0.64, 0.32, 1.00, 0.00),
    ]
    for st, hz, d, dec, g, pan in drops:
        mix_stereo(buf, voice_bubble_pop(hz * 0.86, hz, d, glide_s=0.024, decay_s=dec, attack_s=0.003, harmonic=0.20), st, gain=g * 0.72, pan=pan)
        mix_stereo(buf, voice_glass_chime(hz, d + 0.08, decay_s=dec * 1.15, attack_s=0.004, fm_index=0.55), st, gain=g * 0.44, pan=-pan * 0.4)

    buf = stereo_crystal_echo(buf, delay_l_s=0.150, delay_r_s=0.265, feedback=0.24, wet=0.18, hp_hz=550.0, lp_hz=5_500.0)
    return master_silky(buf, -10.5, hp_hz=80.0, lp_hz=10_500.0, mud_cut_db=-1.8, tail_zero_s=0.26)


# ---------------------------------------------------------------------------
# PART 2: All 29 Silky, Zero-Mud Digital Notifications, Lifecycle & Cues
# ---------------------------------------------------------------------------

def build_short_sounds() -> dict[str, np.ndarray]:
    out: dict[str, np.ndarray] = {}

    def mk_buf(dur: float) -> np.ndarray:
        return np.zeros((int(round(dur * SR)), 2), dtype=np.float64)

    # --- 7 Notifications (warm-crisp modern UI register, peak -14.5 dBFS) ---

    # pebble: silky tactile double bubble-pop (default DM ping)
    b = mk_buf(0.24)
    mix_stereo(b, voice_bubble_pop(N["C5"] * 0.88, N["D5"], 0.13, glide_s=0.020, decay_s=0.065, harmonic=0.18), 0.002, gain=0.84, pan=-0.12)
    mix_stereo(b, voice_silky_pluck(N["A5"], 0.18, decay_s=0.088, bright=0.82, q=1.35, pitch_pop=0.025), 0.056, gain=0.96, pan=0.12)
    out["pebble"] = master_silky(b, -14.5, hp_hz=90.0, lp_hz=11_000.0, target_rms_db=-25.5, tail_zero_s=0.024)

    # drop: pure silky liquid upward droplet
    b = mk_buf(0.26)
    mix_stereo(b, voice_bubble_pop(N["C5"] * 0.68, N["A5"], 0.22, glide_s=0.032, decay_s=0.095, harmonic=0.22), 0.002, gain=0.96, pan=0.0)
    mix_stereo(b, voice_glass_chime(N["E6"], 0.15, decay_s=0.068, fm_index=0.45), 0.034, gain=0.22, pan=0.16)
    out["drop"] = master_silky(b, -14.5, hp_hz=100.0, lp_hz=11_000.0, target_rms_db=-25.5, tail_zero_s=0.024)

    # tap: crisp round tactile double-tick
    b = mk_buf(0.14)
    mix_stereo(b, voice_tactile_tick(N["A5"], N["E5"], 0.062, glide_s=0.012, decay_s=0.022, fm_index=0.55), 0.002, gain=0.90, pan=-0.08)
    mix_stereo(b, voice_tactile_tick(N["E5"], N["A5"], 0.078, glide_s=0.010, decay_s=0.028, fm_index=0.45), 0.036, gain=0.82, pan=0.08)
    out["tap"] = master_silky(b, -14.5, hp_hz=120.0, lp_hz=10_500.0, target_rms_db=-26.0, tail_zero_s=0.016)

    # chime: warm uplifting 2-note crystal synth chime (great for mentions!)
    b = mk_buf(0.46)
    mix_stereo(b, voice_silky_pluck(N["E5"], 0.30, decay_s=0.15, bright=0.88, q=1.3), 0.003, gain=0.82, pan=-0.16)
    mix_stereo(b, voice_silky_pluck(N["B5"], 0.36, decay_s=0.18, bright=0.95, q=1.3), 0.085, gain=0.78, pan=0.16)
    mix_stereo(b, voice_glass_chime(N["B5"], 0.37, decay_s=0.19, fm_index=0.65), 0.085, gain=0.56, pan=0.10)
    b = stereo_crystal_echo(b, delay_l_s=0.090, delay_r_s=0.160, feedback=0.18, wet=0.12, hp_hz=800.0, lp_hz=5_500.0)
    out["chime"] = master_silky(b, -14.5, hp_hz=100.0, lp_hz=11_000.0, target_rms_db=-25.5, tail_zero_s=0.04)

    # glass: pure silky crystalline double ping
    b = mk_buf(0.44)
    mix_stereo(b, voice_glass_chime(N["G5"], 0.38, decay_s=0.18, fm_index=0.72), 0.003, gain=0.88, pan=-0.14)
    mix_stereo(b, voice_glass_chime(N["D6"], 0.36, decay_s=0.16, fm_index=0.58), 0.070, gain=0.62, pan=0.18)
    out["glass"] = master_silky(b, -14.5, hp_hz=120.0, lp_hz=11_000.0, target_rms_db=-25.5, tail_zero_s=0.04)

    # marimba: clean warm electronic synth-triad pluck
    b = mk_buf(0.38)
    mix_stereo(b, voice_silky_pluck(N["D5"], 0.20, decay_s=0.095, bright=0.84, q=1.35), 0.003, gain=0.84, pan=-0.20)
    mix_stereo(b, voice_silky_pluck(N["Fs5"], 0.22, decay_s=0.105, bright=0.88, q=1.35), 0.068, gain=0.90, pan=0.00)
    mix_stereo(b, voice_silky_pluck(N["A5"], 0.26, decay_s=0.130, bright=0.94, q=1.40), 0.136, gain=0.98, pan=0.20)
    out["marimba"] = master_silky(b, -14.5, hp_hz=100.0, lp_hz=11_000.0, target_rms_db=-25.5, tail_zero_s=0.03)

    # bell: pure warm futuristic studio digital bell
    b = mk_buf(0.48)
    mix_stereo(b, voice_glass_chime(N["A5"], 0.44, decay_s=0.21, fm_index=0.82), 0.004, gain=0.92, pan=-0.08)
    mix_stereo(b, voice_velvet_synth(N["A4"], 0.40, attack_s=0.008, hold_s=0.02, decay_s=0.18, sheen=0.35), 0.004, gain=0.38, pan=0.08)
    mix_stereo(b, voice_glass_chime(N["E6"], 0.38, decay_s=0.17, fm_index=0.52), 0.046, gain=0.40, pan=0.14)
    out["bell"] = master_silky(b, -14.5, hp_hz=100.0, lp_hz=11_000.0, target_rms_db=-25.5, tail_zero_s=0.04)

    # --- 2 Call Lifecycle Sounds (peak -14.5 dBFS) ---

    # call_accept: warm bright rising 3-note electronic bloom (A4 -> E5 -> A5)
    b = mk_buf(0.32)
    mix_stereo(b, voice_silky_pluck(N["A4"], 0.16, decay_s=0.085, bright=0.88, q=1.4, pitch_pop=0.03), 0.002, gain=0.80, pan=-0.18)
    mix_stereo(b, voice_silky_pluck(N["E5"], 0.18, decay_s=0.095, bright=0.96, q=1.4, pitch_pop=0.03), 0.056, gain=0.90, pan=0.06)
    mix_stereo(b, voice_silky_pluck(N["A5"], 0.22, decay_s=0.120, bright=1.05, q=1.45, pitch_pop=0.03), 0.112, gain=1.00, pan=0.18)
    mix_stereo(b, voice_glass_chime(N["Cs6"], 0.20, decay_s=0.11, fm_index=0.50), 0.112, gain=0.32, pan=-0.14)
    out["call_accept"] = master_silky(b, -14.5, hp_hz=90.0, lp_hz=11_000.0, target_rms_db=-24.5, tail_zero_s=0.03)

    # call_decline: smooth polite falling 2-note digital settle (E5 -> B4)
    b = mk_buf(0.30)
    mix_stereo(b, voice_silky_pluck(N["E5"], 0.16, decay_s=0.08, bright=0.68, q=1.25), 0.002, gain=0.88, pan=0.14)
    mix_stereo(b, voice_bubble_pop(N["Cs5"], N["A4"], 0.20, glide_s=0.032, decay_s=0.095, harmonic=0.16), 0.084, gain=0.96, pan=-0.14)
    out["call_decline"] = master_silky(b, -14.5, hp_hz=85.0, lp_hz=10_000.0, target_rms_db=-25.5, tail_zero_s=0.03)

    # --- 20 In-Call Cues (peak -20.0 dBFS — silky Discord-style digital UI!) ---

    # cue_joined: iconic warm-crisp rising 2-note pop ("ba-DOOP!")
    b = mk_buf(0.24)
    mix_stereo(b, voice_bubble_pop(N["D5"] * 0.88, N["E5"], 0.11, glide_s=0.018, decay_s=0.055, harmonic=0.20), 0.002, gain=0.84, pan=-0.14)
    mix_stereo(b, voice_silky_pluck(N["A5"], 0.16, decay_s=0.082, bright=0.95, q=1.4, pitch_pop=0.04), 0.068, gain=1.00, pan=0.14)
    out["cue_joined"] = master_silky(b, -20.0, hp_hz=95.0, lp_hz=11_000.0, tail_zero_s=0.022)

    # cue_left: clean descending opposite ("DOO-bup")
    b = mk_buf(0.24)
    mix_stereo(b, voice_silky_pluck(N["A5"], 0.11, decay_s=0.055, bright=0.72, q=1.3), 0.002, gain=0.88, pan=0.14)
    mix_stereo(b, voice_bubble_pop(N["E5"] * 1.05, N["D5"], 0.16, glide_s=0.028, decay_s=0.080, harmonic=0.16), 0.070, gain=0.96, pan=-0.14)
    out["cue_left"] = master_silky(b, -20.0, hp_hz=90.0, lp_hz=10_500.0, tail_zero_s=0.022)

    # cue_muted: ultra-snappy tactile downward micro-pop
    b = mk_buf(0.125)
    mix_stereo(b, voice_tactile_tick(N["F5"], N["C5"], 0.052, glide_s=0.012, decay_s=0.020, fm_index=0.55), 0.002, gain=0.88, pan=0.08)
    mix_stereo(b, voice_bubble_pop(N["C5"] * 1.08, N["A4"], 0.076, glide_s=0.018, decay_s=0.032, harmonic=0.14), 0.040, gain=0.96, pan=-0.08)
    out["cue_muted"] = master_silky(b, -20.0, hp_hz=95.0, lp_hz=10_000.0, tail_zero_s=0.014)

    # cue_unmuted: crisp bright upward tactile pop
    b = mk_buf(0.125)
    mix_stereo(b, voice_tactile_tick(N["C5"], N["F5"], 0.050, glide_s=0.010, decay_s=0.020, fm_index=0.50), 0.002, gain=0.84, pan=-0.08)
    mix_stereo(b, voice_silky_pluck(N["A5"], 0.082, decay_s=0.040, bright=0.92, q=1.35, pitch_pop=0.04), 0.038, gain=1.00, pan=0.08)
    out["cue_unmuted"] = master_silky(b, -20.0, hp_hz=100.0, lp_hz=11_000.0, tail_zero_s=0.014)

    # cue_deafened: clean distinct 2-step downward mute-seal
    b = mk_buf(0.19)
    mix_stereo(b, voice_bubble_pop(N["E5"], N["B4"], 0.074, glide_s=0.016, decay_s=0.032, harmonic=0.14), 0.002, gain=0.86, pan=0.14)
    mix_stereo(b, voice_bubble_pop(N["B4"], N["G4"], 0.112, glide_s=0.022, decay_s=0.048, harmonic=0.12), 0.072, gain=0.96, pan=-0.14)
    out["cue_deafened"] = master_silky(b, -20.0, hp_hz=85.0, lp_hz=9_000.0, tail_zero_s=0.018)

    # cue_undeafened: bright 2-step upward open
    b = mk_buf(0.20)
    mix_stereo(b, voice_silky_pluck(N["B4"], 0.085, decay_s=0.042, bright=0.84, q=1.35, pitch_pop=0.03), 0.002, gain=0.82, pan=-0.16)
    mix_stereo(b, voice_silky_pluck(N["G5"], 0.125, decay_s=0.062, bright=1.00, q=1.40, pitch_pop=0.04), 0.068, gain=1.00, pan=0.16)
    mix_stereo(b, voice_glass_chime(N["B5"], 0.115, decay_s=0.058, fm_index=0.50), 0.068, gain=0.30, pan=0.0)
    out["cue_undeafened"] = master_silky(b, -20.0, hp_hz=95.0, lp_hz=11_000.0, tail_zero_s=0.020)

    # cue_share_started: glossy rising 3-note "Go Live!" lift (A4 -> E5 -> A5 + Cs6 shimmer)
    b = mk_buf(0.30)
    mix_stereo(b, voice_silky_pluck(N["A4"], 0.14, decay_s=0.068, bright=0.88, q=1.4, pitch_pop=0.03), 0.002, gain=0.78, pan=-0.22)
    mix_stereo(b, voice_silky_pluck(N["E5"], 0.16, decay_s=0.078, bright=0.96, q=1.4, pitch_pop=0.03), 0.058, gain=0.90, pan=0.00)
    mix_stereo(b, voice_silky_pluck(N["A5"], 0.19, decay_s=0.100, bright=1.06, q=1.45, pitch_pop=0.04), 0.116, gain=1.00, pan=0.22)
    mix_stereo(b, voice_glass_chime(N["E6"], 0.17, decay_s=0.088, fm_index=0.55), 0.116, gain=0.34, pan=-0.14)
    out["cue_share_started"] = master_silky(b, -20.0, hp_hz=95.0, lp_hz=11_000.0, tail_zero_s=0.026)

    # cue_share_stopped: clean descending 3-note soft tuck
    b = mk_buf(0.24)
    mix_stereo(b, voice_silky_pluck(N["A5"], 0.11, decay_s=0.052, bright=0.76, q=1.3), 0.002, gain=0.86, pan=0.18)
    mix_stereo(b, voice_silky_pluck(N["E5"], 0.11, decay_s=0.052, bright=0.68, q=1.25), 0.056, gain=0.84, pan=0.00)
    mix_stereo(b, voice_bubble_pop(N["Cs5"], N["A4"], 0.13, glide_s=0.024, decay_s=0.064, harmonic=0.16), 0.110, gain=0.90, pan=-0.18)
    out["cue_share_stopped"] = master_silky(b, -20.0, hp_hz=90.0, lp_hz=10_000.0, tail_zero_s=0.022)

    # cue_video_started / stopped: crisp camera-lens glass chime
    b = mk_buf(0.21)
    mix_stereo(b, voice_glass_chime(N["D5"], 0.10, decay_s=0.050, fm_index=0.70), 0.002, gain=0.84, pan=-0.14)
    mix_stereo(b, voice_glass_chime(N["A5"], 0.15, decay_s=0.075, fm_index=0.80), 0.055, gain=1.00, pan=0.14)
    out["cue_video_started"] = master_silky(b, -20.0, hp_hz=110.0, lp_hz=11_000.0, tail_zero_s=0.020)

    b = mk_buf(0.19)
    mix_stereo(b, voice_glass_chime(N["A5"], 0.09, decay_s=0.044, fm_index=0.60), 0.002, gain=0.84, pan=0.14)
    mix_stereo(b, voice_bubble_pop(N["E5"], N["D5"], 0.13, glide_s=0.020, decay_s=0.062, harmonic=0.16), 0.055, gain=0.92, pan=-0.14)
    out["cue_video_stopped"] = master_silky(b, -20.0, hp_hz=100.0, lp_hz=10_000.0, tail_zero_s=0.018)

    # cue_viewer_joined / left: friendly sparkling bubble-chime (clearly distinct from cue_joined!)
    b = mk_buf(0.22)
    mix_stereo(b, voice_bubble_pop(N["E5"] * 0.86, N["G5"], 0.10, glide_s=0.016, decay_s=0.048, harmonic=0.22), 0.002, gain=0.82, pan=-0.18)
    mix_stereo(b, voice_glass_chime(N["D6"], 0.17, decay_s=0.082, fm_index=0.70), 0.048, gain=1.00, pan=0.18)
    out["cue_viewer_joined"] = master_silky(b, -20.0, hp_hz=120.0, lp_hz=11_000.0, tail_zero_s=0.020)

    b = mk_buf(0.19)
    mix_stereo(b, voice_glass_chime(N["D6"], 0.09, decay_s=0.042, fm_index=0.55), 0.002, gain=0.78, pan=0.16)
    mix_stereo(b, voice_bubble_pop(N["A5"], N["G5"], 0.13, glide_s=0.024, decay_s=0.062, harmonic=0.16), 0.052, gain=0.90, pan=-0.16)
    out["cue_viewer_left"] = master_silky(b, -20.0, hp_hz=110.0, lp_hz=10_500.0, tail_zero_s=0.018)

    # cue_ptt_on / off: ultra-crisp subtle mic-key chirp
    b = mk_buf(0.072)
    mix_stereo(b, voice_tactile_tick(N["E5"], N["A5"], 0.062, glide_s=0.010, decay_s=0.022, fm_index=0.55), 0.002, gain=1.00, pan=0.0)
    out["cue_ptt_on"] = master_silky(b, -20.0, hp_hz=140.0, lp_hz=10_000.0, tail_zero_s=0.010)

    b = mk_buf(0.072)
    mix_stereo(b, voice_tactile_tick(N["A5"], N["E5"], 0.062, glide_s=0.012, decay_s=0.022, fm_index=0.45), 0.002, gain=1.00, pan=0.0)
    out["cue_ptt_off"] = master_silky(b, -20.0, hp_hz=130.0, lp_hz=9_500.0, tail_zero_s=0.010)

    # cue_lost / back
    b = mk_buf(0.24)
    mix_stereo(b, voice_velvet_synth(N["E5"], 0.11, attack_s=0.008, hold_s=0.01, decay_s=0.048, sheen=0.40), 0.002, gain=0.86, pan=0.12)
    mix_stereo(b, voice_bubble_pop(N["Cs5"], N["B4"], 0.15, glide_s=0.032, decay_s=0.070, harmonic=0.14), 0.088, gain=0.94, pan=-0.12)
    out["cue_lost"] = master_silky(b, -20.0, hp_hz=90.0, lp_hz=9_500.0, tail_zero_s=0.022)

    b = mk_buf(0.26)
    mix_stereo(b, voice_silky_pluck(N["B4"], 0.12, decay_s=0.055, bright=0.80, q=1.3), 0.002, gain=0.78, pan=-0.18)
    mix_stereo(b, voice_silky_pluck(N["Ds5"], 0.13, decay_s=0.062, bright=0.88, q=1.35), 0.062, gain=0.88, pan=0.00)
    mix_stereo(b, voice_silky_pluck(N["Fs5"], 0.15, decay_s=0.075, bright=0.98, q=1.4), 0.122, gain=1.00, pan=0.18)
    out["cue_back"] = master_silky(b, -20.0, hp_hz=95.0, lp_hz=10_500.0, tail_zero_s=0.024)

    # cue_moved: playful 3-note stereo hop
    b = mk_buf(0.22)
    mix_stereo(b, voice_bubble_pop(N["D5"], N["E5"], 0.09, glide_s=0.015, decay_s=0.040, harmonic=0.18), 0.002, gain=0.82, pan=-0.26)
    mix_stereo(b, voice_bubble_pop(N["Fs5"], N["G5"], 0.09, glide_s=0.015, decay_s=0.040, harmonic=0.20), 0.058, gain=0.88, pan=0.00)
    mix_stereo(b, voice_silky_pluck(N["B5"], 0.12, decay_s=0.058, bright=0.95, q=1.4), 0.114, gain=1.00, pan=0.26)
    out["cue_moved"] = master_silky(b, -20.0, hp_hz=100.0, lp_hz=11_000.0, tail_zero_s=0.020)

    # cue_disconnected: decisive 3-step digital power-down
    b = mk_buf(0.29)
    mix_stereo(b, voice_silky_pluck(N["E5"], 0.11, decay_s=0.050, bright=0.74, q=1.3), 0.002, gain=0.86, pan=0.16)
    mix_stereo(b, voice_silky_pluck(N["B4"], 0.12, decay_s=0.055, bright=0.66, q=1.25), 0.078, gain=0.90, pan=0.00)
    mix_stereo(b, voice_bubble_pop(N["A4"], N["Fs4"], 0.14, glide_s=0.030, decay_s=0.068, harmonic=0.14), 0.154, gain=0.96, pan=-0.16)
    out["cue_disconnected"] = master_silky(b, -20.0, hp_hz=85.0, lp_hz=9_500.0, tail_zero_s=0.026)

    # cue_recording_started: dignified 2-tone crystal chime
    b = mk_buf(0.26)
    mix_stereo(b, voice_glass_chime(N["D5"], 0.14, decay_s=0.068, fm_index=0.65), 0.002, gain=0.84, pan=-0.14)
    mix_stereo(b, voice_glass_chime(N["A5"], 0.19, decay_s=0.095, fm_index=0.72), 0.088, gain=1.00, pan=0.14)
    out["cue_recording_started"] = master_silky(b, -20.0, hp_hz=110.0, lp_hz=11_000.0, tail_zero_s=0.024)

    # cue_test: crisp 3-note studio check
    b = mk_buf(0.26)
    mix_stereo(b, voice_silky_pluck(N["D5"], 0.13, decay_s=0.060, bright=0.86, q=1.35), 0.002, gain=0.84, pan=-0.18)
    mix_stereo(b, voice_silky_pluck(N["A5"], 0.14, decay_s=0.068, bright=0.94, q=1.40), 0.064, gain=0.92, pan=0.00)
    mix_stereo(b, voice_glass_chime(N["D6"], 0.16, decay_s=0.080, fm_index=0.65), 0.126, gain=1.00, pan=0.18)
    out["cue_test"] = master_silky(b, -20.0, hp_hz=100.0, lp_hz=11_000.0, tail_zero_s=0.024)

    return out


def measure(x: np.ndarray) -> dict[str, float]:
    pk = float(np.max(np.abs(x))) + 1e-12
    rms = math.sqrt(float(np.mean(x.astype(np.float64) ** 2))) + 1e-12
    step_l = float(abs(x[0, 0] - x[-1, 0]))
    step_r = float(abs(x[0, 1] - x[-1, 1]))
    diff_e = float(np.sum((x[:, 0].astype(np.float64) - x[:, 1].astype(np.float64)) ** 2))
    return {
        "duration_s": round(len(x) / SR, 4),
        "peak_dbfs": round(20.0 * math.log10(pk), 2),
        "rms_dbfs": round(20.0 * math.log10(rms), 2),
        "seam_step": round(max(step_l, step_r), 8),
        "stereo_diff_energy": round(diff_e, 2),
    }


def main() -> None:
    ap = argparse.ArgumentParser(description="Generate silky zero-mud 48kHz stereo digital UI sounds.")
    ap.add_argument("--out", default="crates/mediad/assets/sounds", help="Output directory for OGG assets")
    ap.add_argument("--previews", required=True, help="Output directory for 48kHz stereo WAV previews")
    ap.add_argument("--soft-ring", choices=["a", "b", "c"], default="a", help="Active soft_ring variant")
    ap.add_argument("--ringback", choices=["a", "b", "c"], default="a", help="Active ringback variant")
    args = ap.parse_args()

    out_dir = Path(args.out)
    out_dir.mkdir(parents=True, exist_ok=True)
    prev_dir = Path(args.previews)
    prev_dir.mkdir(parents=True, exist_ok=True)

    soft_variants = {
        "a": build_soft_ring_a(),
        "b": build_soft_ring_b(),
        "c": build_soft_ring_c(),
    }
    ringback_variants = {
        "a": build_ringback_a(),
        "b": build_ringback_b(),
        "c": build_ringback_c(),
    }
    classic = build_classic_ring()
    ripple = build_ripple()

    all_sounds: dict[str, np.ndarray] = {
        "soft_ring": soft_variants[args.soft_ring],
        "ringback": ringback_variants[args.ringback],
        "classic_ring": classic,
        "ripple": ripple,
    }
    all_sounds.update(build_short_sounds())

    manifest: dict[str, dict[str, float | int]] = {}
    total_bytes = 0
    for name, stereo in sorted(all_sounds.items()):
        ogg_path = out_dir / f"{name}.ogg"
        sf.write(ogg_path, stereo, SR, format="OGG", subtype="VORBIS")
        sz = ogg_path.stat().st_size
        total_bytes += sz
        m = measure(stereo)
        m["file_bytes"] = sz
        manifest[name] = m
        print(
            f"  [ogg] {name:22s} {m['duration_s']:5.3f}s | peak={m['peak_dbfs']:6.2f} dB | "
            f"rms={m['rms_dbfs']:6.2f} dB | stereo={m['stereo_diff_energy']:7.1f} | {sz:6,} B"
        )

    for tag, audio in soft_variants.items():
        sf.write(prev_dir / f"soft_ring_{tag}_2x.wav", np.concatenate([audio, audio], axis=0), SR, subtype="PCM_16")
    for tag, audio in ringback_variants.items():
        sf.write(prev_dir / f"ringback_{tag}_2x.wav", np.concatenate([audio, audio], axis=0), SR, subtype="PCM_16")
    sf.write(prev_dir / "classic_ring_2x.wav", np.concatenate([classic, classic], axis=0), SR, subtype="PCM_16")
    sf.write(prev_dir / "ripple_2x.wav", np.concatenate([ripple, ripple], axis=0), SR, subtype="PCM_16")

    gap = np.zeros((int(0.55 * SR), 2), dtype=np.float32)
    strips = {
        "strip_1_notifications.wav": ["pebble", "drop", "tap", "chime", "glass", "marimba", "bell", "call_accept", "call_decline"],
        "strip_2_call_cues.wav": ["cue_joined", "cue_left", "cue_muted", "cue_unmuted", "cue_deafened", "cue_undeafened", "cue_lost", "cue_back", "cue_moved", "cue_disconnected"],
        "strip_3_media_cues.wav": ["cue_share_started", "cue_share_stopped", "cue_video_started", "cue_video_stopped", "cue_viewer_joined", "cue_viewer_left", "cue_ptt_on", "cue_ptt_off", "cue_recording_started", "cue_test"],
    }
    for fname, keys in strips.items():
        parts = []
        for k in keys:
            parts.append(all_sounds[k])
            parts.append(gap)
        sf.write(prev_dir / fname, np.concatenate(parts, axis=0), SR, subtype="PCM_16")

    for k in ["pebble", "chime", "call_accept", "call_decline", "cue_joined", "cue_left", "cue_muted", "cue_unmuted", "cue_share_started", "cue_viewer_joined", "cue_disconnected"]:
        sf.write(prev_dir / f"{k}.wav", all_sounds[k], SR, subtype="PCM_16")

    (prev_dir / "manifest.json").write_text(json.dumps(manifest, indent=2), encoding="utf-8")
    print(f"\nDone! Wrote {len(all_sounds)} 48 kHz STEREO OGGs ({total_bytes / 1024:.1f} KiB) + WAV previews to {prev_dir}")


if __name__ == "__main__":
    main()
