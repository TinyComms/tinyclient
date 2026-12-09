#!/usr/bin/env python3
"""Open the real app with a sign-in link, as the OS does for a passkey page's Open Tiny button."""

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
# A made-up server: nothing is sent to it until the user confirms the address step.
LINK = "tinyclient://signin#https://signin-link.invalid"
OFFERED = b"sign-in link: a new server, offered on the address step"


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
        process.kill()
        process.wait(timeout=5)


def run(data, log):
    folder = APP / "Contents" / "MacOS" if APP.suffix == ".app" else APP
    suffix = ".exe" if WINDOWS else ""
    chatd, tinyclient = (folder / (name + suffix) for name in ("chatd", "tinyclient"))
    env = {k: v for k, v in os.environ.items() if not k.startswith("TINYCLIENT_SESSION_")}
    env.update(TINYCLIENT_DIR=str(data), TINYCLIENT_LOG_LEVEL="info")

    def spawn(*args, console=False):
        return subprocess.Popen([str(a) for a in args], cwd=data, env=env, stdout=log, stderr=log,
                                creationflags=0x08000000 if WINDOWS and console else 0)

    def logged(words):
        return any(words in path.read_bytes() for path in (data / "logs").glob("tinyclient.log*"))

    def status():
        result = subprocess.run([str(tinyclient), "--text"], cwd=data, env=env, capture_output=True, text=True,
                                timeout=8, creationflags=0x08000000 if WINDOWS else 0)
        return result.returncode == 0

    daemon = spawn(chatd, console=True)
    window = None
    try:
        step("chatd answers on a fresh profile", until(status))
        # The OS starts the app with the link as its argument (Windows `"%1"`, the desktop
        # file's %u, macOS's open-URL event), and no server is on this device yet.
        window = spawn(tinyclient, LINK)
        (OUT / "app.pid").write_text(str(window.pid), encoding="utf-8")
        step("The app takes the sign-in link and offers its server on the address step", until(lambda: logged(OFFERED)))
        step("The app stays open on that step for the user to confirm", window.poll() is None)
        time.sleep(3)  # Give the lab time to record the filled-in address step.
    finally:
        if window:
            stop(window)
        stop(daemon)


def main():
    OUT.mkdir(parents=True, exist_ok=True)
    (OUT / "steps.jsonl").write_text("", encoding="utf-8")
    with tempfile.TemporaryDirectory(prefix="tiny-signin-", dir=None if WINDOWS else "/tmp") as temp:
        with (OUT / "app.log").open("wb") as log:
            run(Path(temp), log)


if __name__ == "__main__":
    try:
        main()
    except (RuntimeError, OSError, subprocess.TimeoutExpired) as error:
        print(error, file=sys.stderr)
        sys.exit(1)
