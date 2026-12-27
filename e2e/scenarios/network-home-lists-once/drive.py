#!/usr/bin/env python3
"""A network's home lists each conversation once.

Seeds the demo into a scratch profile, opens Discord's home through shell.prefs, and waits for the
app to log what it drew: the conversations under "Needs you", the rest of the timeline, and how
many are in both. The demo has unread direct messages from today, which the base build drew under
its attention section and again under Today; it never logs the line, so it fails there.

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
# Logged once the home is on show: what needs me, the rest, and how many are in both.
LISTED = re.compile(rb"network home: discord lists (\d+) that need me and (\d+) more, (\d+) of them twice")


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


def logs():
    paths = sorted(
        (OUT / "data" / "logs").glob("tinyclient.log*"),
        key=lambda p: (p.stat().st_mtime, p.name == "tinyclient.log"),
    )
    for path in paths:
        yield path.read_bytes()


def listed():
    """The newest (attention, rest, twice): the first draw can precede chatd's data."""
    newest = None
    for blob in logs():
        for found in LISTED.finditer(blob):
            newest = tuple(int(count) for count in found.groups())
    return newest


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
            # Discord's home, as a click on its rail icon leaves the window.
            (data / "shell.prefs").write_text("mode\tnetwork\tdiscord\n", encoding="utf-8")
            window = subprocess.Popen([str(tinyclient)], cwd=data, env=env, stdout=log, stderr=log,
                                      stdin=subprocess.DEVNULL, creationflags=hidden)
            (OUT / "app.pid").write_text(str(window.pid), encoding="utf-8")

            def once():
                counts = listed()
                return counts is not None and counts[0] > 0 and counts[1] > 0 and counts[2] == 0

            step("the home lists what needs me, then the rest, and nothing twice", until(once, seconds=45))
            step("the window stays open", window.poll() is None)
            time.sleep(3)  # Give the lab time to record the home.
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