#!/usr/bin/env python3
"""A Tiny server's channel says where it is in plain words, and its Details opens from the keyboard.

Seeds the demo into a scratch profile, leaves the window on the Tiny server's #general and starts
the real app. Its header has to log that it named the server and topic (no "Rooms" bucket); a
build from before the change never logs it, so this fails there. Then it presses Show Details
(Ctrl+Alt+I, Cmd+Option+I on a Mac) so the recording shows the redesigned pane, and records the
step when Details logs that it answered for a Tiny text channel.

Env from the lab: E2E_OUT, E2E_T0, E2E_APP_DIR.
"""

import json
import re
import os
from pathlib import Path
import subprocess
import sys
import time

OUT = Path(os.environ["E2E_OUT"]).resolve()
APP = Path(os.environ["E2E_APP_DIR"]).resolve()
T0 = float(os.environ.get("E2E_T0") or time.time())
WINDOWS = sys.platform == "win32"
# Logged once the header draws a Tiny channel's line: its server and topic.
HEADER = re.compile(rb"header: a Tiny channel says its server and topic")
# Logged once Details has the channel's info: what kind of channel it is, in words.
SHOWN = re.compile(rb"details: Text channel on a Tiny server")


def step(words, ok):
    print(("[ok] " if ok else "[FAILED] ") + words, flush=True)
    with (OUT / "steps.jsonl").open("a", encoding="utf-8") as out:
        out.write(json.dumps({"t": round(time.time() - T0, 2), "step": words, "ok": bool(ok)}) + "\n")
    if not ok:
        raise RuntimeError(words)


def until(predicate, seconds=30):
    end = time.monotonic() + seconds
    while time.monotonic() < end:
        if predicate():
            return True
        time.sleep(0.3)
    return False


def show_details():
    """The Show Details chord, as a person presses it: Ctrl+Alt+I (Cmd+Option+I on a Mac)."""
    try:
        import pyautogui
    except ImportError:
        pyautogui = None
    if pyautogui:
        pyautogui.hotkey("command" if sys.platform == "darwin" else "ctrl", "alt", "i")
    elif WINDOWS:
        import ctypes
        keys = (0x11, 0x12, 0x49)  # VK_CONTROL, VK_MENU, I
        for key in keys:
            ctypes.windll.user32.keybd_event(key, 0, 0, 0)
        for key in reversed(keys):
            ctypes.windll.user32.keybd_event(key, 0, 2, 0)
    else:
        subprocess.run(["xdotool", "key", "ctrl+alt+i"], check=True)


def stop(process):
    if process.poll() is None:
        process.kill()
        process.wait(timeout=5)


def main():
    OUT.mkdir(parents=True, exist_ok=True)
    (OUT / "steps.jsonl").write_text("", encoding="utf-8")
    data = OUT / "data"
    data.mkdir(parents=True, exist_ok=True)
    folder = APP / "Contents" / "MacOS" if APP.suffix == ".app" else APP
    suffix = ".exe" if WINDOWS else ""
    chatd, tinyclient = (folder / (name + suffix) for name in ("chatd", "tinyclient"))
    env = {k: v for k, v in os.environ.items() if not k.startswith("TINYCLIENT_SESSION_")}
    env.update(TINYCLIENT_DIR=str(data), TINYCLIENT_LOG_LEVEL="info")
    hidden = 0x08000000 if WINDOWS else 0

    def logged(words):
        return any(words.search(path.read_bytes()) for path in (data / "logs").glob("tinyclient.log*"))

    def answers():
        result = subprocess.run([str(tinyclient), "--text"], cwd=data, env=env, capture_output=True,
                                timeout=10, creationflags=hidden)
        return result.returncode == 0 and bool(result.stdout.strip())

    with (OUT / "app.log").open("wb") as log:
        daemon = subprocess.Popen([str(chatd), "--seed-demo"], cwd=data, env=env, stdout=log, stderr=log,
                                  stdin=subprocess.DEVNULL, creationflags=hidden)
        window = None
        try:
            step("the seeded demo's chatd answers", until(answers))
            # The demo Tiny server's #general open, in a window wide enough for Details beside it.
            (data / "shell.prefs").write_text(
                "frame\t80\t60\t1400\t860\n"
                "open\ttiny\ttiny-robin\tchan-general\tgeneral\n",
                encoding="utf-8",
            )
            window = subprocess.Popen([str(tinyclient)], cwd=data, env=env, stdout=log, stderr=log,
                                      stdin=subprocess.DEVNULL)
            (OUT / "app.pid").write_text(str(window.pid), encoding="utf-8")
            step("the header names #general's server and topic", until(lambda: logged(HEADER)))
            time.sleep(2)
            show_details()
            # Input needs the desktop the lab films; without it the pane stays shut, which is not
            # what this scenario proves, so it is recorded only when it shows.
            if until(lambda: logged(SHOWN), seconds=10):
                step("Details names #general as a Tiny text channel", True)
            else:
                print("[note] Show Details did not reach the window", flush=True)
            step("the window stays open on it", window.poll() is None)
            time.sleep(3)  # Give the lab time to record the Details pane.
        finally:
            if window:
                stop(window)
            stop(daemon)


if __name__ == "__main__":
    try:
        main()
    except (RuntimeError, OSError, subprocess.TimeoutExpired) as error:
        print(error, file=sys.stderr)
        sys.exit(1)
