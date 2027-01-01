#!/usr/bin/env python3
"""Two call streams float side by side, go full screen, and remember their own frames.

Starts this build's real `--shot` window on a made-up Tiny call carrying a screen share and two
cameras, then presses the call's own pop-out, resize, full-screen and Escape paths through the
shot harness. The assertions read what the running app logs about its real OS windows, exact
stream placeholders and per-kind saved frames; the base build has one pop-out and no full screen
on them, so the independent-window, per-kind-frame and full-screen steps all fail there.
"""

import json
import os
from pathlib import Path
import subprocess
import sys
import time

OUT = Path(os.environ["E2E_OUT"]).resolve()
APP = Path(os.environ["E2E_APP_DIR"]).resolve()
T0 = float(os.environ.get("E2E_T0") or time.time())
WINDOWS = sys.platform == "win32"
FLAGS = 0x08000000 if WINDOWS else 0

STEPS = ";".join([
    "wait:2500",
    "popout:halvard-eide:share",
    "state",
    "resize-popout:halvard-eide:share:480x270",
    "state",
    "popout:ines-marchetti:camera",
    "state",
    "resize-popout:ines-marchetti:camera:320x180",
    "state",
    "popout-full:ines-marchetti:camera",
    "state",
    "popout-escape:ines-marchetti:camera",
    "state",
    "popout-escape:ines-marchetti:camera",
    "state",
    "full:halvard-eide:share",
    "state",
    "unfull",
    "state",
    "popout:halvard-eide:share",
    "state",
])


def step(words, ok):
    print(("[ok] " if ok else "[FAILED] ") + words, flush=True)
    with (OUT / "steps.jsonl").open("a", encoding="utf-8") as out:
        out.write(json.dumps({"t": round(time.time() - T0, 2), "step": words, "ok": bool(ok)}) + "\n")
    if not ok:
        raise RuntimeError(words)


def folder(app):
    return app / "Contents" / "MacOS" if app.suffix == ".app" else app


def stop(process):
    if process is not None and process.poll() is None:
        process.terminate()
        try:
            process.wait(timeout=5)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait(timeout=5)


def state_line(text, index):
    """Join the two short log lines the app writes after each `state` step."""
    entries = []
    for line in text.splitlines():
        line = line.split(" session=", 1)[0]
        if "shot: stream-state after state: " in line:
            entries.append(line.split("shot: stream-state after state: ", 1)[1])
        elif "shot: stream-frames after state: " in line and entries:
            entries[-1] += " " + line.split("shot: stream-frames after state: ", 1)[1]
    return entries[index] if index < len(entries) else ""


def has_frame(text, which, width, height):
    needle = f"{which}_frame=Some(("
    at = text.find(needle)
    if at < 0:
        return False
    numbers = text[at + len(needle):].split(")", 1)[0]
    fields = [n.strip().rstrip(",") for n in numbers.split(",")]
    return (
        len(fields) == 4
        and abs(float(fields[2]) - width) < 0.5
        and abs(float(fields[3]) - height) < 0.5
    )


def corner(text, which):
    """The top left of a saved pop-out frame."""
    return text.split(f"{which}_frame=Some((", 1)[1].split(")", 1)[0].split(",")[:2]


def popouts_in(text):
    if "windows=[" not in text:
        return []
    items = [w.strip('"') for w in text.split("windows=[", 1)[1].split("]", 1)[0].split(", ")]
    return [w for w in items if w.startswith("popout:")]


def main():
    OUT.mkdir(parents=True, exist_ok=True)
    (OUT / "steps.jsonl").write_text("", encoding="utf-8")
    data = OUT / "data"
    data.mkdir(parents=True, exist_ok=True)
    binary = folder(APP) / ("tinyclient.exe" if WINDOWS else "tinyclient")
    if not binary.is_file():
        step("tinyclient is in E2E_APP_DIR", False)
        return 1

    env = {
        k: v
        for k, v in os.environ.items()
        if not k.startswith(("TINYCLIENT_SHOT_", "TINYCLIENT_DIR"))
    }
    env.update(
        TINYCLIENT_DIR=str(data),
        TINYCLIENT_SHOT_CALL="view_tiny_share",
        TINYCLIENT_SHOT_STEPS=STEPS,
        TINYCLIENT_LOG_LEVEL="info",
    )
    popen = {"cwd": data, "env": env, "stdin": subprocess.DEVNULL}
    if WINDOWS:
        popen["creationflags"] = FLAGS

    window = None
    try:
        with (OUT / "tinyclient.out.log").open("wb") as log:
            window = subprocess.Popen(
                [str(binary), "--shot", str(OUT / "stream-popouts.png"), "--demo", "--mode", "tiny", "--settle", "9000"],
                stdout=log,
                stderr=log,
                **popen,
            )
            try:
                code = window.wait(timeout=90)
            except subprocess.TimeoutExpired:
                stop(window)
                code = None
        step("the call window opens, runs every step and draws the shot", code == 0 and (OUT / "stream-popouts.png").is_file())

        log_path = data / "logs" / "tinyclient.log"
        text = log_path.read_text(encoding="utf-8", errors="replace") if log_path.is_file() else ""
        (OUT / "tinyclient.log").write_text(text, encoding="utf-8")
        step("the app logged no unknown step or panic", "shot: unknown step" not in text and "panicked" not in text)

        s0 = state_line(text, 0)
        step(
            "the screen share opens in one pop-out and its place shows the exact-stream placeholder",
            'targets=["halvard-eide:share:false"]' in s0
            and len(popouts_in(s0)) == 1
            and "shot: stream placeholder for halvard-eide:share" in text,
        )
        s1 = state_line(text, 1)
        step(
            "the share pop-out keeps its own 480x270 frame",
            has_frame(s1, "share", 480, 270) and "camera_frame=None" in s1,
        )
        s2 = state_line(text, 2)
        step(
            "a camera opens in a second, independent pop-out beside the share",
            'targets=["halvard-eide:share:false", "ines-marchetti:camera:false"]' in s2
            and len(popouts_in(s2)) == 2,
        )
        s3 = state_line(text, 3)
        step(
            "each kind remembers its own pop-out frame, and no legacy single frame is written",
            has_frame(s3, "share", 480, 270)
            and has_frame(s3, "camera", 320, 180)
            and "call_popout_share_frame " in s3
            and "call_popout_camera_frame " in s3
            and "call_popout_frame " not in s3,
        )
        step("the camera did not open over the share", corner(s3, "share") != corner(s3, "camera"))
        s4 = state_line(text, 4)
        step(
            "a pop-out can go full screen without taking the main window full screen",
            any("popout:full=true:" in w for w in popouts_in(s4))
            and "main:full=false:" in s4
            and len(popouts_in(s4)) == 2,
        )
        s5 = state_line(text, 5)
        step(
            "Escape leaves pop-out full screen first and keeps both pop-outs",
            not any("popout:full=true:" in w for w in popouts_in(s5))
            and len(popouts_in(s5)) == 2
            and 'targets=["halvard-eide:share:false", "ines-marchetti:camera:false"]' in s5,
        )
        s6 = state_line(text, 6)
        step(
            "a second Escape closes only the camera pop-out",
            'targets=["halvard-eide:share:false"]' in s6
            and len(popouts_in(s6)) == 1
            and any("popout:full=false:480x270" in w for w in popouts_in(s6)),
        )
        s7 = state_line(text, 7)
        step(
            "the main call window goes full screen on the share while its pop-out stays floating",
            "main:full=true:" in s7
            and "full=Some(true)" in s7
            and len(popouts_in(s7)) == 1,
        )
        s8 = state_line(text, 8)
        step(
            "the main call window leaves full screen again",
            "main:full=false:" in s8 and "full=None" in s8,
        )
        s9 = state_line(text, 9)
        step(
            "bringing the share back closes the last pop-out and keeps both saved frames",
            "targets=[]" in s9
            and not popouts_in(s9)
            and has_frame(s9, "share", 480, 270)
            and has_frame(s9, "camera", 320, 180),
        )
    finally:
        stop(window)
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (RuntimeError, OSError, subprocess.TimeoutExpired) as error:
        print(error, file=sys.stderr)
        sys.exit(1)
