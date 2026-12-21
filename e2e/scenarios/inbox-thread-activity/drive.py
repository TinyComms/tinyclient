#!/usr/bin/env python3
"""A thread reply in the Inbox Activity feed opens the thread beside its channel.

Starts chatd in a scratch directory with the scripted Slack workspace it serves on loopback,
waits for that Slack account to connect, and drives the real `--shot` window: filter the Inbox
to Activity, click its first row, then wait and ask the window to log what is on screen. The
base build has no scripted Slack and never opens the thread, so this driver fails there.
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
    if process is not None and process.poll() is None:
        process.terminate()
        try:
            process.wait(timeout=5)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait(timeout=5)


def folder(app):
    return app / "Contents" / "MacOS" if app.suffix == ".app" else app


def main():
    OUT.mkdir(parents=True, exist_ok=True)
    (OUT / "steps.jsonl").write_text("", encoding="utf-8")
    data = OUT / "data"
    data.mkdir(parents=True, exist_ok=True)
    suffix = ".exe" if WINDOWS else ""
    chatd = folder(APP) / ("chatd" + suffix)
    tinyclient = folder(APP) / ("tinyclient" + suffix)
    if not chatd.is_file() or not tinyclient.is_file():
        step("chatd and tinyclient are in E2E_APP_DIR", False)
        return 1

    env = {
        k: v
        for k, v in os.environ.items()
        if not k.startswith(("TINYCLIENT_SESSION_", "TINYCLIENT_SHOT_", "TINYCLIENT_SLACK_", "TINYCLIENT_TELEGRAM_"))
    }
    env.update(TINYCLIENT_DIR=str(data), TINYCLIENT_SLACK_FAKE="1", TINYCLIENT_LOG_LEVEL="info")
    popen = {"cwd": data, "env": env, "stdin": subprocess.DEVNULL}
    if WINDOWS:
        popen["creationflags"] = FLAGS

    daemon = None
    window = None
    try:
        with (OUT / "chatd.out.log").open("wb") as log:
            daemon = subprocess.Popen([str(chatd)], stdout=log, stderr=log, **popen)

        def scripted():
            marker = data / "slack-fake.json"
            if not marker.is_file() or (not WINDOWS and not (data / "chat.sock").exists()):
                return False
            try:
                address = json.loads(marker.read_text(encoding="utf-8"))
            except (OSError, ValueError):
                return False
            return str(address.get("api", "")).startswith("http://127.0.0.1:") and str(address.get("socket", "")).startswith("ws://127.0.0.1:")

        step("chatd serves the scripted Slack workspace", until(scripted, 15))

        def connected():
            result = subprocess.run(
                [str(tinyclient), "--text"],
                cwd=data,
                env=env,
                capture_output=True,
                text=True,
                timeout=8,
                creationflags=FLAGS if WINDOWS else 0,
            )
            return result.returncode == 0 and "Slack Connected" in result.stdout

        step("Slack connects to the scripted workspace", until(connected, 25))

        shot_env = dict(env)
        shot_env["TINYCLIENT_SHOT_STEPS"] = "wait:3000;activity:0;wait:3000;state"
        with (OUT / "tinyclient.out.log").open("wb") as log:
            window = subprocess.Popen(
                [
                    str(tinyclient),
                    "--shot",
                    str(OUT / "inbox-thread-activity.png"),
                    "--filter",
                    "activity",
                    "--settle",
                    "10000",
                ],
                stdout=log,
                stderr=log,
                **{**popen, "env": shot_env},
            )
            try:
                code = window.wait(timeout=60)
            except subprocess.TimeoutExpired:
                stop(window)
                code = None
        step("The Activity window opens and draws the shot", code == 0)

        log_path = data / "logs" / "tinyclient.log"
        text = log_path.read_text(encoding="utf-8", errors="replace") if log_path.is_file() else ""
        (OUT / "tinyclient.log").write_text(text, encoding="utf-8")

        def after(name):
            return [line for line in text.splitlines() if "shot: after %s:" % name in line]

        clicked = after("activity:0")
        step(
            "Clicking the Activity thread reply opens its channel",
            any('open Some("#inbox-proof")' in line for line in clicked),
        )
        shown = after("state")
        step(
            "The thread opens in the side pane",
            any('slot Some(Thread)' in line and 'open Some("#inbox-proof")' in line for line in shown),
        )
    finally:
        stop(window)
        stop(daemon)
        for name in ("tinyclient.log", "chatd.log"):
            source = data / "logs" / name
            if source.is_file() and not (OUT / name).is_file():
                (OUT / name).write_bytes(source.read_bytes())
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (RuntimeError, OSError, subprocess.TimeoutExpired) as error:
        print(error, file=sys.stderr)
        sys.exit(1)
