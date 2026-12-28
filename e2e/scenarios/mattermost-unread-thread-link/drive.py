#!/usr/bin/env python3
"""An unread Mattermost thread in the sidebar opens its channel on the root and the thread beside it.

Starts chatd with its seeded Mattermost workspace, then drives the real `--shot` window to the
Mattermost network home, clicks the unread thread row under Town Square, and reads the window's
own state log: the channel opened and the thread is in the right pane. The base build has no
Mattermost unread thread row and no row click, so the driver fails there.

Env from the lab: E2E_OUT, E2E_T0, E2E_APP_DIR.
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
        if not k.startswith(("TINYCLIENT_SESSION_", "TINYCLIENT_SHOT_"))
    }
    env.update(TINYCLIENT_DIR=str(data), TINYCLIENT_LOG_LEVEL="info")
    popen = {"cwd": data, "env": env, "stdin": subprocess.DEVNULL}
    if WINDOWS:
        popen["creationflags"] = FLAGS

    daemon = None
    window = None
    try:
        (OUT / "chatd.log").write_text("", encoding="utf-8")
        with (OUT / "chatd.out.log").open("wb") as log:
            daemon = subprocess.Popen([str(chatd), "--seed-demo"], stdout=log, stderr=log, **popen)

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
            return result.returncode == 0 and "Mattermost Connected" in result.stdout

        step("chatd serves the seeded Mattermost workspace", until(connected, 30))

        shot_env = dict(env)
        shot_env["TINYCLIENT_SHOT_STEPS"] = "wait:4000;row:town-square-visit-thread;wait:5000;state"
        with (OUT / "tinyclient.out.log").open("wb") as log:
            window = subprocess.Popen(
                [
                    str(tinyclient),
                    "--shot",
                    str(OUT / "mattermost-unread-thread.png"),
                    "--mode",
                    "mattermost",
                    "--size",
                    "1300x900",
                    "--settle",
                    "15000",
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
        step("The Mattermost window opens and draws the shot", code == 0)

        log_path = data / "logs" / "tinyclient.log"
        text = log_path.read_text(encoding="utf-8", errors="replace") if log_path.is_file() else ""
        (OUT / "tinyclient.log").write_text(text, encoding="utf-8")

        def after(name):
            return [line for line in text.splitlines() if "shot: after %s:" % name in line]

        clicked = after("row:town-square-visit-thread")
        step(
            "Clicking the unread thread row opens its channel",
            any('open Some("Town Square")' in line for line in clicked),
        )
        shown = after("state")
        step(
            "The thread opens in the right pane",
            any(
                'open Some("Town Square")' in line
                and 'slot Some(Thread)' in line
                and 'thread view Some("town-square-visit-thread")' in line
                for line in shown
            ),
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
