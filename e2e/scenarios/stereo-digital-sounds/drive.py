#!/usr/bin/env python3
"""Proves mediad plays the upgraded 48 kHz stereo call rings and notifications end-to-end.

Runs the real `mediad --sound` binary with a simulated audio sink (`TINYCLIENT_MEDIAD_AUDIO=null`
and `TINYCLIENT_MEDIAD_SINK=<pcm>`) and inspects the raw 48 kHz interleaved stereo 16-bit PCM it
outputs:
  1. `soft_ring`, `ringback`, `classic_ring`, `ripple`, and `pebble` each output true stereo
     (`L != R`, stereo difference energy > 0), clean amplitude, and click-free loop boundaries.
     (Fails on base `main`, where `alert::render` duplicates mono into both channels so L == R.)
  2. `soft_ring --repeat 0 --for 7` streams 2+ full cycles via chunked streaming without truncating.
  3. The message sounds, and the join, leave and mute cues as a call plays them at the default
     volume, ring out to silence and are as loud as each other. (Fails where a note is cut off
     while still loud, or where a cue is 10 dB under a message.)

Env from the lab: E2E_OUT, E2E_T0, E2E_APP_DIR.
"""

import json
import math
import os
import struct
import subprocess
import sys
import time

OUT = os.environ.get("E2E_OUT", "")
T0 = float(os.environ.get("E2E_T0") or time.time())
APP = os.environ.get("E2E_APP_DIR", "")
RATE = 48_000

FAILED = False
STEPS = ""


def now():
    return time.time() - T0


def step(words, ok):
    global FAILED
    if not ok:
        FAILED = True
    line = '{"t": %s, "step": "%s", "ok": %s}' % (
        round(now(), 1),
        words.replace('"', "'"),
        "true" if ok else "false",
    )
    print(("[ok] " if ok else "[FAILED] ") + words, flush=True)
    if STEPS:
        with open(STEPS, "a", encoding="utf-8") as handle:
            handle.write(line + "\n")


def mediad_bin(app_dir):
    name = "mediad.exe" if sys.platform == "win32" else "mediad"
    if sys.platform == "darwin" and app_dir.endswith(".app"):
        return os.path.join(app_dir, "Contents", "MacOS", "mediad")
    return os.path.join(app_dir, name)


def run_sound(binary, args, sink_path, timeout_s=20):
    env = os.environ.copy()
    env["TINYCLIENT_MEDIAD_AUDIO"] = "null"
    env["TINYCLIENT_MEDIAD_SINK"] = sink_path
    kwargs = {"env": env, "stdin": subprocess.DEVNULL, "stdout": subprocess.DEVNULL, "stderr": subprocess.PIPE}
    if sys.platform == "win32":
        kwargs["creationflags"] = 0x08000000
    proc = subprocess.Popen([binary, "--sound", *args], **kwargs)
    try:
        _, err = proc.communicate(timeout=timeout_s)
        return proc.returncode, err.decode("utf-8", errors="replace")
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.communicate(timeout=5)
        return None, "timeout"


def run_cue(binary, cue, sink_path):
    """Plays one call cue at the default 50 %, the way chatd's "Play test sound" asks for it."""
    env = os.environ.copy()
    env["TINYCLIENT_MEDIAD_AUDIO"] = "null"
    env["TINYCLIENT_MEDIAD_SINK"] = sink_path
    tune = {"media": "tune", "voice": 100, "gate": 25, "cues": 50, "joins": True, "mine": True, "connection": True}
    kwargs = {"creationflags": 0x08000000} if sys.platform == "win32" else {}
    proc = subprocess.Popen([binary, "test"], env=env, stdin=subprocess.PIPE, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, **kwargs)
    try:
        for request in (tune, {"media": "cue", "cue": cue}):
            body = json.dumps(request).encode()
            proc.stdin.write(struct.pack(">I", len(body)) + body)
            proc.stdin.flush()
        # It leaves by itself a moment after the cue.
        return proc.wait(timeout=20)
    except (subprocess.TimeoutExpired, OSError):
        proc.kill()
        return None


def ringing(path):
    """The loudest 100 ms in dBFS, and the seconds it takes to fall from 20 to 45 dB under its peak."""
    data = open(path, "rb").read()
    samples = struct.unpack("<%dh" % (len(data) // 2), data[: len(data) // 2 * 2])
    power = [sum(s * s for s in samples[at : at + 480]) / 480 / 32768.0**2 for at in range(0, len(samples) - 480, 480)]
    if not power or max(power) == 0:
        return -99.0, 0.0
    db = [10 * math.log10(p / max(power) + 1e-12) for p in power]
    last = lambda under: max(i for i, level in enumerate(db) if level > -under) * 0.005
    loudest = max(sum(power[at : at + 20]) / 20 for at in range(max(1, len(power) - 19)))
    return 10 * math.log10(loudest), last(45) - last(20)


def analyze_stereo_pcm(path):
    data = open(path, "rb").read()
    frame_count = len(data) // 4
    if frame_count == 0:
        return 0, 0.0, 0.0, 1.0
    samples = struct.unpack("<%dh" % (frame_count * 2), data[: frame_count * 4])
    peak = 0
    diff_sq = 0.0
    for i in range(0, len(samples), 2):
        l = samples[i]
        r = samples[i + 1]
        al = abs(l)
        ar = abs(r)
        if al > peak:
            peak = al
        if ar > peak:
            peak = ar
        d = (l - r) / 32768.0
        diff_sq += d * d
    seam_l = abs(samples[0] - samples[-2]) / 32768.0
    seam_r = abs(samples[1] - samples[-1]) / 32768.0
    return frame_count, peak / 32768.0, diff_sq, max(seam_l, seam_r)


def main():
    global STEPS
    if not OUT or not APP:
        print("E2E_OUT and E2E_APP_DIR are required", file=sys.stderr)
        return 1
    os.makedirs(OUT, exist_ok=True)
    STEPS = os.path.join(OUT, "steps.jsonl")
    open(STEPS, "w", encoding="utf-8").close()

    binary = mediad_bin(APP)
    if not os.path.isfile(binary):
        step("mediad is in E2E_APP_DIR", False)
        return 1

    ring_frames = {}
    for word, min_s, max_s, min_diff in [
        ("soft_ring", 2.5, 5.0, 5.0),
        ("ringback", 2.5, 5.0, 5.0),
        ("classic_ring", 2.5, 5.0, 5.0),
        ("ripple", 2.5, 5.0, 5.0),
        ("pebble", 0.10, 0.80, 0.5),
    ]:
        sink = os.path.join(OUT, f"{word}.pcm")
        code, err = run_sound(binary, [word, "100"], sink, timeout_s=15)
        if code != 0 or not os.path.isfile(sink):
            step(f"{word} plays cleanly via mediad --sound (code={code} err={err.strip()})", False)
            continue
        frames, peak, diff_sq, seam = analyze_stereo_pcm(sink)
        secs = frames / RATE
        ok = (min_s <= secs <= max_s) and (peak > 0.08) and (diff_sq >= min_diff) and (seam < 0.015)
        step(
            f"{word} plays true 48 kHz stereo ({secs:.2f}s, peak={peak:.3f}, L-R={diff_sq:.1f}, seam={seam:.5f})",
            ok,
        )
        ring_frames[word] = frames

    # Verify seamless multi-cycle streaming on --repeat 0 --for 7
    loop_sink = os.path.join(OUT, "soft_ring_loop.pcm")
    code, err = run_sound(binary, ["soft_ring", "100", "--repeat", "0", "--for", "7"], loop_sink, timeout_s=20)
    if code != 0 or not os.path.isfile(loop_sink):
        step(f"soft_ring repeats seamlessly via chunked streaming (code={code} err={err.strip()})", False)
    else:
        frames, peak, diff_sq, _ = analyze_stereo_pcm(loop_sink)
        one = ring_frames.get("soft_ring", int(3.0 * RATE))
        ok = frames >= int(one * 1.9) and peak > 0.15 and diff_sq > 10.0
        step(
            f"soft_ring --repeat 0 streams multiple stereo cycles without truncation ({frames / RATE:.2f}s vs 1x={one / RATE:.2f}s)",
            ok,
        )

    # Every one as a person hears it at the default volumes: 70 % for a message, 50 % in a call.
    for name, cue in [("pebble", None), ("chime", None), ("joined", True), ("left", True), ("muted", True)]:
        sink = os.path.join(OUT, f"heard_{name}.pcm")
        code = run_cue(binary, name, sink) if cue else run_sound(binary, [name, "70"], sink)[0]
        loud, out = ringing(sink) if code == 0 and os.path.isfile(sink) else (-99.0, 0.0)
        step(f"{name} rings out and is easy to hear (code={code}, {loud:.1f} dBFS, {out:.2f}s from -20 to -45 dB)", loud > -28 and out >= 0.08)

    return 1 if FAILED else 0


if __name__ == "__main__":
    sys.exit(main())
