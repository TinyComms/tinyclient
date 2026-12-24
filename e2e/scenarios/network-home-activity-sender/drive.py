#!/usr/bin/env python3
"""A network's home activity names who sent each channel's newest message.

Seeds the demo into a scratch profile, opens Discord's home through shell.prefs, and waits for the
app to log that its activity rows name who spoke. Then it opens Slack's home the same way. The
base build draws the preview without its sender and never logs the line, so it fails there.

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
# Logged once the home is on show: the rows the filter shows and how many name their sender.
NAMED = re.compile(rb"network home: (discord|slack) under personalized names who spoke on (\d+) of (\d+) rows")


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


def latest_named(network):
    """The newest (named, shown) observation for `network` across log blobs, so an initial
    empty render never hides a later populated one."""
    newest = None
    for blob in logs():
        for found in NAMED.finditer(blob):
            if found.group(1).decode() == network:
                newest = (int(found.group(2)), int(found.group(3)))
    return newest


def names_sender(network):
    pair = latest_named(network)
    # The first draw can precede chatd's data: 0 of 0 proves nothing.
    return pair is not None and pair[1] > 0 and pair[0] > 0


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
            for network, words in [
                ("discord", "Discord's activity names who sent each channel's newest message"),
                ("slack", "Slack's activity names who sent each channel's newest message"),
            ]:
                if window:
                    stop(window)
                # The network's home, as a click on its rail icon leaves the window.
                (data / "shell.prefs").write_text(f"mode\tnetwork\t{network}\n", encoding="utf-8")
                window = subprocess.Popen([str(tinyclient)], cwd=data, env=env, stdout=log, stderr=log,
                                          stdin=subprocess.DEVNULL, creationflags=hidden)
                (OUT / "app.pid").write_text(str(window.pid), encoding="utf-8")
                step(words, until(lambda network=network: names_sender(network), seconds=45))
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
