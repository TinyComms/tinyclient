#!/usr/bin/env python3
"""Renders every sound tinyclient makes to `crates/mediad/assets/sounds` (48 kHz stereo Vorbis).

One family: soft mallets on tuned bars, in one small room, in D pentatonic. Something arriving
rises a fourth or a fifth, something leaving falls, and a switch is a short damped tap.

What makes them pleasant, and what `check` holds each file to:
  - each note rings out to silence by itself; nothing is cut off while it is still loud
  - warm: the fundamentals carry it, with next to nothing above 3 kHz
  - levelled by loudness (BS.1770, loudest 100 ms), not by peak, so none jumps out

    uv run --with numpy --with scipy --with soundfile packaging/sounds/synth_ui.py
    cargo run -p mediad --example sounds -- bundle packaging/sounds    # then the macOS files

Felt, Grove and Mist are recordings (`notification-presets.md`) and are not rendered here.
"""

import argparse
import re
from pathlib import Path

import numpy as np
import soundfile as sf
from scipy import signal

SR = 48_000
OUT = Path(__file__).resolve().parents[2] / "crates/mediad/assets/sounds"

# Loudness of the loudest 100 ms, in LUFS, at 100 % of the volume that applies.
MESSAGE, RING, CUE, SWITCH, KEY = -17.0, -17.0, -16.0, -18.0, -24.0
# No sample above this, in dBFS: headroom for Vorbis and IMA4, and for the voices under a cue.
PEAK = -7.0


def hz(note: str) -> float:
    name, octave = re.fullmatch(r"([A-G]#?)(\d)", note).groups()
    step = ["C", "C#", "D", "D#", "E", "F", "F#", "G", "G#", "A", "A#", "B"].index(name)
    return 440.0 * 2 ** ((step - 9) / 12 + int(octave) - 4)


def clock(seconds: float) -> np.ndarray:
    return np.arange(int(seconds * SR)) / SR


def struck(freq, partials, ring: float, attack: float) -> np.ndarray:
    """A struck object: every partial (ratio, gain, share of `ring`) decays at its own rate."""
    t = clock(ring * 14 + attack)
    out = np.zeros_like(t)
    phase = 2 * np.pi * np.cumsum(np.broadcast_to(freq, t.shape)) / SR
    for ratio, gain, share in partials:
        tau = ring * share
        # Struck things lose most of their sound at once and the rest slowly.
        out += gain * np.sin(ratio * phase) * (0.75 * np.exp(-t / tau) + 0.25 * np.exp(-t / (tau * 1.8)))
    rise = np.clip(t / attack, 0, 1)
    return out * (0.5 - 0.5 * np.cos(np.pi * rise))


def touch(sound: np.ndarray, low: int, high: int, gain: float) -> np.ndarray:
    """What strikes it: a few milliseconds of soft noise, felt more than heard. Without it a
    decaying sine is a test tone."""
    noise = np.random.default_rng(7).standard_normal(len(sound)) * np.exp(-np.arange(len(sound)) / SR / 0.005)
    return sound + gain * signal.sosfilt(signal.butter(2, [low, high], btype="band", fs=SR, output="sos"), noise)


def mallet(note: str, ring=0.11, bright=1.0) -> np.ndarray:
    """A soft mallet on a wooden bar: the bar's own tuned fourth harmonic is gone in a moment."""
    wood = [(0.5, 0.16, 0.6), (1, 1, 1), (2, 0.13, 0.5), (3, 0.03, 0.3), (3.98, 0.12 * bright, 0.14), (9.1, 0.02 * bright, 0.05)]
    return touch(struck(hz(note), wood, ring, 0.004), 180, 1_100, 0.16 * bright)


def glass(note: str, ring=0.16) -> np.ndarray:
    partials = [(0.5, 0.12, 0.7), (1, 1, 1), (2, 0.08, 0.5), (2.76, 0.07, 0.3), (5.4, 0.025, 0.12)]
    return touch(struck(hz(note), partials, ring, 0.004), 900, 3_500, 0.07)


def bell(note: str, ring=0.22) -> np.ndarray:
    partials = [(0.5, 0.40, 1.1), (1, 1, 1), (1.25, 0.14, 0.6), (1.5, 0.20, 0.7), (2, 0.30, 0.5), (3, 0.10, 0.3), (4.2, 0.07, 0.2), (6.8, 0.03, 0.1)]
    return touch(struck(hz(note), partials, ring, 0.004), 600, 2_500, 0.08)


def drop(note: str, ring=0.10, fall=5.0) -> np.ndarray:
    """A round tone that starts `fall` semitones high and settles."""
    f = hz(note) * 2 ** (fall / 12 * np.exp(-clock(ring * 14 + 0.004) / 0.028))
    return touch(struck(f, [(1, 1, 1), (2, 0.14, 0.5), (3, 0.05, 0.3), (5, 0.02, 0.15)], ring, 0.004), 400, 1_800, 0.06)


def pad(note: str, ring=0.20) -> np.ndarray:
    """A breath of warmth under a chord: no strike at all."""
    return struck(hz(note), [(1, 1, 1), (2, 0.08, 0.6)], ring, 0.035)


def room(dry: np.ndarray, wet_db: float, size: float) -> np.ndarray:
    """The one small room: a decaying, darkening, decorrelated tail. `size` is its RT60."""
    t = clock(size * 1.1)
    noise = np.random.default_rng(23).standard_normal((len(t), 2))
    tail = np.zeros_like(noise)
    for low, high, share in [(220, 700, 1.0), (700, 1_800, 0.8), (1_800, 4_500, 0.45)]:
        sos = signal.butter(2, [low, high], btype="band", fs=SR, output="sos")
        tail += signal.sosfilt(sos, noise, axis=0) * np.exp(-6.91 * t / (size * share))[:, None]
    # It fills in over a few milliseconds, so it never reads as a second strike.
    tail *= (np.clip((t - 0.006) / 0.018, 0, 1) ** 2)[:, None]
    tail /= np.sqrt((tail**2).sum(0))
    wet = np.stack([signal.fftconvolve(dry.mean(1), tail[:, side]) for side in (0, 1)], 1)
    wet[: len(dry)] += dry / 10 ** (wet_db / 20)
    return wet * 10 ** (wet_db / 20)


def play(notes, wet_db=-15.0, size=0.45, length=None) -> np.ndarray:
    """Places (seconds, sound, dB, pan) and puts them in the room. `length` is a loop's bar."""
    end = max(int(at * SR) + len(sound) for at, sound, _, _ in notes)
    dry = np.zeros((end, 2))
    for at, sound, db, pan in notes:
        start = int(at * SR)
        angle = (pan + 1) * np.pi / 4
        dry[start : start + len(sound)] += np.outer(sound, [np.cos(angle), np.sin(angle)]) * 10 ** (db / 20) * 2**0.5
    out = room(dry, wet_db, size)
    if length:
        out = out[: int(length * SR)] if len(out) > length * SR else np.pad(out, ((0, int(length * SR) - len(out)), (0, 0)))
    return out


def loudness(x: np.ndarray, window=0.1) -> float:
    """BS.1770 loudness of the loudest `window` seconds."""
    k = signal.lfilter([1.53512485958697, -2.69169618940638, 1.19839281085285], [1, -1.69065929318241, 0.73248077421585], x, axis=0)
    k = signal.lfilter([1, -2, 1], [1, -1.99004745483398, 0.99007225036621], k, axis=0)
    power = np.concatenate([[0], np.cumsum((k**2).sum(1))])
    n = int(window * SR)
    if len(x) < n:
        return -0.691 + 10 * np.log10(power[-1] / n)
    return -0.691 + 10 * np.log10(((power[n:] - power[:-n]) / n).max())


def envelope(x: np.ndarray) -> np.ndarray:
    """dB under the loudest moment, over 5 ms."""
    e = np.convolve((x**2).sum(1), np.ones(240) / 240, "same")
    return 10 * np.log10(e / e.max() + 1e-12)


def master(x: np.ndarray, lufs: float, loop: bool) -> np.ndarray:
    x = signal.sosfilt(signal.butter(2, 150, btype="high", fs=SR, output="sos"), x, axis=0)
    x = signal.sosfilt(signal.butter(2, 7_000, btype="low", fs=SR, output="sos"), x, axis=0)
    if not loop:
        # Silence is not shipped: it ends where nobody could hear it any more.
        heard = np.nonzero(envelope(x) > -52)[0][-1] + int(0.04 * SR)
        x = x[: heard + 1].copy()
    x = x * 10 ** ((lufs - loudness(x)) / 20)
    peak = 20 * np.log10(np.abs(x).max())
    if peak > PEAK:
        raise SystemExit(f"peaks at {peak:.1f} dBFS at {lufs} LUFS: soften the strike")
    fade = int(0.04 * SR)
    x[-fade:] *= (0.5 + 0.5 * np.cos(np.linspace(0, np.pi, fade)))[:, None]
    return x


def sounds() -> dict[str, tuple[np.ndarray, float]]:
    m, g = mallet, glass
    made = {}

    def put(name, lufs, notes, **how):
        made[name] = (master(play(notes, **how), lufs, "length" in how), lufs)

    # ---- Messages. Each keeps the character Settings names it by. ----
    put("pebble", MESSAGE, [(0, m("A4", 0.045, 0.8), -6, -0.2), (0.062, m("D5", 0.060), 0, 0.12)], wet_db=-18, size=0.30)  # soft, low
    put("drop", MESSAGE, [(0, drop("B4", 0.075, 7), 0, -0.1), (0.115, drop("B4", 0.05, 4), -13, 0.3)], wet_db=-15, size=0.42)  # round, falling
    put("tap", MESSAGE, [(0, m("D5", 0.030), 0, 0)], wet_db=-20, size=0.22)  # dry, short
    put("chime", MESSAGE, [(0, g("A5", 0.09), -2, -0.2), (0.095, g("D6", 0.12), 0, 0.2), (0.095, pad("F#5", 0.09), -12, 0)], wet_db=-15, size=0.5)  # bright, two notes
    put("glass", MESSAGE, [(0, g("E6", 0.12), 0, 0.12), (0.004, g("A5", 0.10), -8, -0.15)], wet_db=-15, size=0.5)  # clear, high
    put("marimba", MESSAGE, [(0, m("D4", 0.10), -3, -0.25), (0.085, m("A4", 0.10), -2, 0), (0.17, m("D5", 0.13), 0, 0.25)], wet_db=-16, size=0.45)  # warm, wooden
    put("bell", MESSAGE, [(0, bell("A4", 0.19), 0, 0)], wet_db=-14, size=0.6)  # deep, ringing

    # ---- Answering and ending a call. ----
    put("call_accept", MESSAGE, [(0, m("D4", 0.10), -4, -0.2), (0.075, m("A4", 0.10), -2, 0), (0.15, m("F#5", 0.15), 0, 0.2), (0.15, pad("D5", 0.15), -9, 0)])
    put("call_decline", MESSAGE, [(0, m("A4", 0.08), 0, 0.15), (0.11, m("D4", 0.11, 0.6), -1, -0.15)])

    # ---- Rings, one bar each: they loop without a gap. ----
    warm = lambda at, note, db=0.0, pan=0.0: (at, m(note, 0.19, 0.8), db, pan)
    put("soft_ring", RING, [
        warm(0.00, "A4", -2, -0.3), warm(0.16, "D5", 0, 0.1), warm(0.32, "F#5", 0, 0.3), warm(0.64, "D5", -3, 0),
        warm(1.12, "B4", -2, -0.3), warm(1.28, "D5", 0, 0.1), warm(1.44, "A5", 0, 0.3), warm(1.76, "F#5", -3, 0),
        (0.0, pad("D4", 0.32), -9, 0), (1.12, pad("G4", 0.32), -10, 0),
    ], wet_db=-14, size=0.7, length=3.2)
    put("ringback", RING - 3, [
        warm(0.00, "D4", -1, -0.25), warm(0.20, "A4", 0, 0), warm(0.40, "E5", -2, 0.25),
        warm(1.50, "D4", -3, -0.25), warm(1.70, "A4", -2, 0), warm(1.90, "D5", -4, 0.25),
        (0.0, pad("D4", 0.4), -8, 0), (1.50, pad("B4", 0.3), -14, 0),
    ], wet_db=-13, size=0.8, length=3.6)
    trill = lambda at: [(at + n * 0.052, g("A5" if n % 2 else "E5", 0.055), -2 if n % 2 else 0, 0.2 if n % 2 else -0.2) for n in range(9)]
    put("classic_ring", RING, trill(0) + trill(0.72), wet_db=-15, size=0.6, length=3.2)
    put("ripple", RING, [(at, drop(note, 0.17, 4), db, pan) for at, note, db, pan in [
        (0, "A5", -3, -0.4), (0.13, "A5", -14, 0.4), (0.55, "E5", -1, 0.3), (0.68, "E5", -13, -0.3), (1.10, "A4", 0, -0.1), (1.23, "A4", -13, 0.3)]],
        wet_db=-10, size=1.1, length=3.2)

    # ---- In a call. People coming and going, over a breath of warmth. ----
    put("cue_joined", CUE, [(0, m("A4", 0.09), -3, -0.2), (0.088, m("D5", 0.115), 0, 0.15), (0.088, pad("F#4", 0.12), -10, 0)], wet_db=-15, size=0.5)
    put("cue_left", CUE - 1, [(0, m("D5", 0.075, 0.8), -1, 0.15), (0.088, m("A4", 0.085, 0.6), 0, -0.2)], wet_db=-16, size=0.42)
    put("cue_moved", CUE - 1, [(0, m("A4", 0.06), -2, -0.4), (0.078, m("B4", 0.06), -2, 0), (0.156, m("E5", 0.11), 0, 0.4)])
    put("cue_disconnected", CUE, [(0, m("D5", 0.08, 0.8), -1, 0.2), (0.105, m("A4", 0.09, 0.7), -1, 0), (0.21, m("D4", 0.14, 0.5), 0, -0.2)], size=0.5)

    # My own switches: damped taps, down for off and up for on.
    put("cue_muted", SWITCH, [(0, m("A4", 0.032), -3, 0.08), (0.066, m("E4", 0.048, 0.6), 0, -0.08)], wet_db=-20, size=0.25)
    put("cue_unmuted", SWITCH, [(0, m("E4", 0.032), -3, -0.08), (0.066, m("A4", 0.052), 0, 0.08)], wet_db=-20, size=0.25)
    put("cue_deafened", SWITCH, [(0, m("A4", 0.036), -2, 0.12), (0.07, m("E4", 0.036, 0.6), -1, 0), (0.14, m("B3", 0.075, 0.4), 0, -0.12)], wet_db=-19, size=0.3)
    put("cue_undeafened", SWITCH, [(0, m("B3", 0.036, 0.6), -2, -0.12), (0.07, m("E4", 0.036), -1, 0), (0.14, m("B4", 0.080), 0, 0.12)], wet_db=-19, size=0.3)
    put("cue_ptt_on", KEY, [(0, m("A4", 0.014), 0, 0)], wet_db=-30, size=0.1)
    put("cue_ptt_off", KEY, [(0, m("E4", 0.014, 0.6), 0, 0)], wet_db=-30, size=0.1)

    # The connection: outside the key while it is lost, home again when it is back.
    put("cue_lost", CUE - 1, [(0, m("A4", 0.09, 0.4), -1, 0), (0.15, m("F4", 0.13, 0.3), 0, 0)], size=0.5)
    put("cue_back", CUE - 1, [(0, m("F4", 0.07, 0.5), -3, -0.1), (0.10, m("A4", 0.08, 0.7), -1, 0), (0.20, m("D5", 0.13), 0, 0.1)], size=0.5)

    # A screen share opens wide; a camera is a small glass pair; a viewer is lighter still.
    put("cue_share_started", CUE, [(0, m("D4", 0.10), -3, -0.35), (0.08, m("A4", 0.11), -2, -0.1), (0.16, m("D5", 0.12), -1, 0.1), (0.24, m("F#5", 0.16), 0, 0.35), (0.16, pad("A4", 0.2), -10, 0)], wet_db=-14, size=0.55)
    put("cue_share_stopped", CUE - 1, [(0, m("F#5", 0.07, 0.7), -2, 0.3), (0.08, m("D5", 0.08, 0.7), -1, 0), (0.16, m("A4", 0.12, 0.5), 0, -0.3)])
    put("cue_video_started", CUE - 1, [(0, g("B4", 0.07), -2, -0.2), (0.085, g("F#5", 0.12), 0, 0.2)])
    put("cue_video_stopped", CUE - 2, [(0, g("F#5", 0.06), -2, 0.2), (0.085, g("B4", 0.10), 0, -0.2)])
    put("cue_viewer_joined", CUE - 3, [(0, g("E5", 0.06), -3, -0.2), (0.075, g("A5", 0.11), 0, 0.2)])
    put("cue_viewer_left", CUE - 4, [(0, g("A5", 0.05), -2, 0.2), (0.075, g("E5", 0.09), 0, -0.2)])
    put("cue_recording_started", CUE, [(0, bell("A4", 0.10), -1, 0), (0.19, bell("A4", 0.16), 0, 0)], size=0.55)
    return made


def check(name: str, x: np.ndarray, lufs: float) -> str:
    """Measures what was written, decoded again, and refuses a sound that is cut off or harsh."""
    env = envelope(np.vstack([x, np.zeros((480, 2))]))
    last = lambda db: np.nonzero(env > db)[0][-1] / SR
    power = np.abs(np.fft.rfft(x.mean(1))) ** 2
    freq = np.fft.rfftfreq(len(x), 1 / SR)
    harsh = 10 * np.log10(power[freq > 3_000].sum() / power.sum())
    centre = (freq * power).sum() / power.sum()
    got = loudness(x)
    assert abs(got - lufs) < 0.5, f"{name} is {got:.1f} LUFS, not {lufs}"
    assert last(-50) - last(-20) > (0.02 if "ptt" in name else 0.08), f"{name} is cut off, not left to ring"
    assert harsh < -25, f"{name} is harsh: {harsh:.1f} dB over 3 kHz"
    assert np.abs(x).max() < 10 ** ((PEAK + 0.7) / 20), f"{name} peaks too high"
    return f"{len(x) / SR:5.2f} s {got:6.1f} LUFS  peak {20 * np.log10(np.abs(x).max()):6.1f}  -20 dB {last(-20):.2f}  -50 dB {last(-50):.2f}  centre {centre:5.0f} Hz  >3k {harsh:6.1f}"


def main() -> None:
    args = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    args.add_argument("--out", type=Path, default=OUT)
    out = args.parse_args().out
    out.mkdir(parents=True, exist_ok=True)
    for name, (x, lufs) in sounds().items():
        path = out / f"{name}.ogg"
        sf.write(path, x.astype(np.float32), SR, format="OGG", subtype="VORBIS")
        print(f"{name:22s} {check(name, sf.read(path, always_2d=True)[0], lufs)}  {path.stat().st_size:6} B")


if __name__ == "__main__":
    main()
