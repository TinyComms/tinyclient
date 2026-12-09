#!/usr/bin/env python3
"""A Tiny server's Home leads with what people did; passkey and setup rows stay under Admin.

Seeds the demo into a scratch profile (its Tiny server's audit log starts with passkeys added,
claimed and linked), leaves the window on that server with nothing open, starts the real app and
waits for it to log that the Home's All activity has rows and none of them is sign-in or setup
chatter. A build from before the change shows those rows under All and logs no such line, so
this fails there.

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
# Logged once the Home's activity is drawn: rows under All, none of them passkeys or setup.
SHOWN = re.compile(rb"tiny home: All activity shows [1-9][0-9]* rows, 0 of them sign-in or setup")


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
            # Where a click on the Tiny server's rail icon leaves the window: on it, nothing open.
            (data / "shell.prefs").write_text("mode\tnetwork\ttiny\n", encoding="utf-8")
            window = subprocess.Popen([str(tinyclient)], cwd=data, env=env, stdout=log, stderr=log,
                                      stdin=subprocess.DEVNULL)
            (OUT / "app.pid").write_text(str(window.pid), encoding="utf-8")
            step("the Tiny server's Home shows people's activity with no passkey rows under All",
                 until(lambda: logged(SHOWN), 45))
            step("the window stays open on it", window.poll() is None)
            time.sleep(3)  # Give the lab time to record the Home.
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
