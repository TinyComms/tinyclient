#!/usr/bin/env python3
"""A Telegram account whose requests all time out, as with a clock hours off: the app says why,
keeps the chats it has, and connects again once Telegram answers."""

import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time


OUT = Path(os.environ["E2E_OUT"]).resolve()
APP = Path(os.environ["E2E_APP_DIR"]).resolve()
T0 = float(os.environ.get("E2E_T0") or time.time())
WINDOWS = sys.platform == "win32"


def step(words, ok):
    print(("[ok] " if ok else "[FAILED] ") + words, flush=True)
    with (OUT / "steps.jsonl").open("a", encoding="utf-8") as out:
        out.write(json.dumps({"t": round(time.time() - T0, 2), "step": words, "ok": bool(ok)}) + "\n")
    if not ok:
        raise RuntimeError(words)


def until(predicate, seconds=25):
    end = time.monotonic() + seconds
    while time.monotonic() < end:
        if predicate():
            return True
        time.sleep(0.2)
    return False


def stop(process):
    if process.poll() is None:
        process.terminate()
        try:
            process.wait(timeout=5)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait(timeout=5)


def run(data, log):
    folder = APP / "Contents" / "MacOS" if APP.suffix == ".app" else APP
    suffix = ".exe" if WINDOWS else ""
    chatd, tinyclient = (folder / (name + suffix) for name in ("chatd", "tinyclient"))
    env = {k: v for k, v in os.environ.items() if not k.startswith("TINYCLIENT_SESSION_")}
    env.update(TINYCLIENT_DIR=str(data), TINYCLIENT_TELEGRAM_FAKE="30", TINYCLIENT_TELEGRAM_T0=str(int(time.time())),
               TINYCLIENT_SESSION_TELEGRAM='{"user":7001,"name":"Mira Kessler","home":2,"dcs":[]}',
               TINYCLIENT_LOG_LEVEL="info")
    unanswered = data / "telegram.unanswered"

    def spawn(binary, console=False):
        return subprocess.Popen([str(binary)], cwd=data, env=env, stdout=log, stderr=log,
                                creationflags=0x08000000 if WINDOWS and console else 0)

    def text():
        result = subprocess.run([str(tinyclient), "--text"], cwd=data, env=env, capture_output=True, text=True,
                                encoding="utf-8", timeout=8, creationflags=0x08000000 if WINDOWS else 0)
        return result.stdout if result.returncode == 0 else ""

    daemon = spawn(chatd, console=True)
    try:
        step("Telegram connects with a fresh profile", until(lambda: "Telegram Connected" in text()))
        step("Its chats are listed", until(lambda: "Telegram Saved Messages" in text()))
    finally:
        stop(daemon)

    # From here every request goes unanswered, as Telegram treats one stamped hours from its time.
    unanswered.touch()
    daemon = spawn(chatd, console=True)
    window = None
    try:
        if not os.environ.get("E2E_NO_WINDOW"):
            window = spawn(tinyclient)
            (OUT / "app.pid").write_text(str(window.pid), encoding="utf-8")
            step("The window opens", until(lambda: any(
                b"tinyclient: window open" in path.read_bytes() for path in data.rglob("tinyclient.log")
            ), 15))
        step("After a few tries the account says to check the date and time",
             until(lambda: "Telegram isn't answering. Check this computer's date and time" in text(), 45))
        down = text()
        (OUT / "while-unanswered.txt").write_text(down, encoding="utf-8")
        step("The chats it already had are still listed", "Telegram Saved Messages" in down)
        if window:
            time.sleep(8)  # Give the lab time to record the banner and its Retry now.
        unanswered.unlink()
        step("Telegram connects again once it answers", until(lambda: "Telegram Connected" in text(), 60))
        step("The reason is gone", "isn't answering" not in text())
        if window:
            time.sleep(2)
    finally:
        if window:
            stop(window)
        stop(daemon)


def main():
    OUT.mkdir(parents=True, exist_ok=True)
    (OUT / "steps.jsonl").write_text("", encoding="utf-8")
    with tempfile.TemporaryDirectory(prefix="tiny-tg-", dir=None if WINDOWS else "/tmp") as temp:
        with (OUT / "app.log").open("wb") as log:
            run(Path(temp), log)


if __name__ == "__main__":
    try:
        main()
    except (RuntimeError, OSError, subprocess.TimeoutExpired) as error:
        print(error, file=sys.stderr)
        sys.exit(1)
