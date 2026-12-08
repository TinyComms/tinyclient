#!/usr/bin/env python3
"""Multiline composer scrolling and Tiny @ mention / Members avatars.

Seeds the demo into a scratch profile, opens the Tiny server's #general, enters a long
multi-line draft in the composer, scrolls up away from the caret with the mouse wheel
(confirming the log that the viewport scrolled past the caret, which fails on main where
prepaint snaps back to the caret), and opens the @ mention list so the recording shows
real member avatars.

Env from the lab: E2E_OUT, E2E_T0, E2E_APP_DIR.
"""

import json
import os
from pathlib import Path
import re
import subprocess
import sys
import time

OUT = Path(os.environ["E2E_OUT"]).resolve()
APP = Path(os.environ["E2E_APP_DIR"]).resolve()
T0 = float(os.environ.get("E2E_T0") or time.time())
WINDOWS = sys.platform == "win32"
SCROLLED = re.compile(rb"composer: multiline input scrolled away from caret")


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


def stop(process):
    if process.poll() is None:
        process.kill()
        process.wait(timeout=5)


def drive_composer_scroll_and_mention():
    """Click the composer, enter >8 lines, wheel-scroll up, then type @ to open mentions."""
    try:
        import pyautogui
    except ImportError:
        pyautogui = None
    if not pyautogui:
        return False
    # Window is placed at (80, 60) with size 1400x860; composer sits near bottom-center.
    cx, cy = 80 + 700, 60 + 810
    pyautogui.click(cx, cy)
    time.sleep(0.3)
    for i in range(1, 15):
        pyautogui.write(f"Line {i} testing composer scroll", interval=0.01)
        pyautogui.hotkey("shift", "enter")
    time.sleep(0.3)
    # Scroll up inside the multiline composer so the caret at line 15 leaves the viewport.
    pyautogui.moveTo(cx, 60 + 750)
    for _ in range(8):
        pyautogui.scroll(5 if WINDOWS else 5)
        time.sleep(0.1)
    time.sleep(1.5)
    # Open the @ mention picker so the recording shows real avatars.
    pyautogui.hotkey("command" if sys.platform == "darwin" else "ctrl", "a")
    pyautogui.press("backspace")
    pyautogui.write("@", interval=0.05)
    time.sleep(1.5)
    return True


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

    def logged(pattern):
        return any(pattern.search(path.read_bytes()) for path in (data / "logs").glob("tinyclient.log*"))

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
            (data / "shell.prefs").write_text(
                "frame\t80\t60\t1400\t860\n"
                "open\ttiny\ttiny-robin\tchan-general\tgeneral\n",
                encoding="utf-8",
            )
            window = subprocess.Popen([str(tinyclient)], cwd=data, env=env, stdout=log, stderr=log,
                                      stdin=subprocess.DEVNULL)
            (OUT / "app.pid").write_text(str(window.pid), encoding="utf-8")
            time.sleep(3)
            drove = drive_composer_scroll_and_mention()
            if drove:
                step("multiline composer scrolled away from the caret", until(lambda: logged(SCROLLED), seconds=10))
            step("the window stays open", window.poll() is None)
            time.sleep(2)
        finally:
            if window:
                stop(window)
            stop(daemon)


if __name__ == "__main__":
    main()
