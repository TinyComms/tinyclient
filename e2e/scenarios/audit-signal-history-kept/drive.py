#!/usr/bin/env python3
"""Let the real chatd run retention over a store holding old Signal and old Discord messages."""

from contextlib import closing
import json
import os
from pathlib import Path
import sqlite3
import subprocess
import sys
import tempfile
import time


OUT = Path(os.environ["E2E_OUT"]).resolve()
APP = Path(os.environ["E2E_APP_DIR"]).resolve()
T0 = float(os.environ.get("E2E_T0") or time.time())
WINDOWS = sys.platform == "win32"
# Older than the longest retention choice (90 days).
OLD = int(time.time()) - 400 * 86_400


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
        time.sleep(0.5)
    return False


def stop(process):
    if process.poll() is None:
        process.terminate()
        try:
            process.wait(timeout=5)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait(timeout=5)


def kept(data, network):
    # Closed at once: an open handle keeps Windows from removing the profile afterwards.
    with closing(sqlite3.connect(data / "chat.sqlite", timeout=10)) as store:
        return store.execute("SELECT COUNT(*) FROM message WHERE network = ?", (network,)).fetchone()[0]


def run(data, log):
    folder = APP / "Contents" / "MacOS" if APP.suffix == ".app" else APP
    suffix = ".exe" if WINDOWS else ""
    chatd, tinyclient = (folder / (name + suffix) for name in ("chatd", "tinyclient"))
    env = {k: v for k, v in os.environ.items() if not k.startswith("TINYCLIENT_SESSION_")}
    env.update(TINYCLIENT_DIR=str(data), TINYCLIENT_LOG_LEVEL="info")

    def spawn(binary, console=False):
        return subprocess.Popen([str(binary)], cwd=data, env=env, stdout=log, stderr=log,
                                creationflags=0x08000000 if WINDOWS and console else 0)

    def answers():
        result = subprocess.run([str(tinyclient), "--text"], cwd=data, env=env, capture_output=True, text=True,
                                timeout=8, creationflags=0x08000000 if WINDOWS else 0)
        return result.returncode == 0

    daemon = spawn(chatd, console=True)
    try:
        step("chatd starts on a fresh profile and makes its store", until(answers))
    finally:
        stop(daemon)

    # Fixture: one conversation on each network, each with one message from over a year ago.
    with closing(sqlite3.connect(data / "chat.sqlite")) as store, store:
        for network in ("signal", "discord"):
            store.execute("INSERT INTO conversation(network, account, id, kind, title) VALUES (?, 'a', 'c1', 'direct', 'Old chat')",
                          (network,))
            store.execute("INSERT INTO message(network, account, conversation, id, sent, text, body) VALUES (?, 'a', 'c1', 'm1', ?, 'kept?', '{}')",
                          (network, OLD))
    step("The store holds one old message on Signal and one on Discord", kept(data, "signal") == 1 and kept(data, "discord") == 1)

    daemon = spawn(chatd, console=True)
    window = None
    try:
        step("chatd starts again", until(answers))
        if not os.environ.get("E2E_NO_WINDOW"):
            window = spawn(tinyclient)
            (OUT / "app.pid").write_text(str(window.pid), encoding="utf-8")
        # Retention runs about a minute after the boot.
        step("Retention removed the old Discord message, which Discord serves again", until(lambda: kept(data, "discord") == 0, 100))
        step("Retention kept the old Signal message, which no server holds", kept(data, "signal") == 1)
    finally:
        if window:
            stop(window)
        stop(daemon)


def main():
    OUT.mkdir(parents=True, exist_ok=True)
    (OUT / "steps.jsonl").write_text("", encoding="utf-8")
    with tempfile.TemporaryDirectory(prefix="tiny-keep-", dir=None if WINDOWS else "/tmp") as temp:
        with (OUT / "app.log").open("wb") as log:
            run(Path(temp), log)


if __name__ == "__main__":
    try:
        main()
    except (RuntimeError, OSError, sqlite3.Error, subprocess.TimeoutExpired) as error:
        print(error, file=sys.stderr)
        sys.exit(1)
