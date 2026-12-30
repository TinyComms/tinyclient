#!/usr/bin/env python3
"""Change the password rules of a Tiny server as its owner, in the real window.

chatd serves its invented accounts (`--seed-demo=role=owner`). Its Tiny server takes a username and
password and asks for 12 characters. The driver opens Server Settings, Privacy, asks for 13 and a
number, saves, and reads the row back. A build from before the setting has no rules there.

Env from the lab: E2E_OUT, E2E_T0, E2E_APP_DIR.
"""

import os
import subprocess
import sys
import tempfile
import time
from pathlib import Path

ROOT = Path(os.environ.get("E2E_SRC_DIR") or Path(__file__).resolve().parents[3])
sys.path.insert(0, str(ROOT / "e2e/scenarios/forms-take-return"))
from drive import APP, NO_WINDOW, OUT, click, nodes, settled, step, stop, until, user32, window  # noqa: E402


def says(pid, words):
    return any(words in (seen["name"] or "") for seen in nodes(pid))


def main():
    OUT.mkdir(parents=True, exist_ok=True)
    (OUT / "steps.jsonl").write_text("", encoding="utf-8")
    user32.SetProcessDPIAware()
    chatd = app = None
    with tempfile.TemporaryDirectory(prefix="tiny-rules-", ignore_cleanup_errors=True) as folder:
        env = dict(os.environ, TINYCLIENT_DIR=folder, TINYCLIENT_LOG_LEVEL="info")
        logs = [(OUT / (name + ".log")).open("w", encoding="utf-8") for name in ("chatd", "tinyclient")]
        try:
            chatd = subprocess.Popen(
                [str(APP / "chatd.exe"), "--seed-demo=role=owner"], cwd=folder, env=env, stdin=subprocess.DEVNULL, stdout=logs[0], stderr=subprocess.STDOUT, creationflags=NO_WINDOW
            )
            step("chatd serves its invented accounts", until(lambda: settled(Path(folder)), 60))
            app = subprocess.Popen([str(APP / "tinyclient.exe")], cwd=folder, env=env, stdin=subprocess.DEVNULL, stdout=logs[1], stderr=subprocess.STDOUT, creationflags=NO_WINDOW)
            step("the window opens", until(lambda: app.poll() is None and window(app.pid), 60))
            time.sleep(4)
            click(app.pid, "Tiny server")
            click(app.pid, "Server settings")
            click(app.pid, "Privacy")
            step("Privacy says what a new password needs", until(lambda: says(app.pid, "12 or more characters"), 15))
            click(app.pid, "Change")
            click(app.pid, "Longer", "Button")
            step("the form says 13", until(lambda: says(app.pid, "13 characters"), 10))
            click(app.pid, "A number")
            click(app.pid, "Save changes")
            step("the new rules are what the server keeps", until(lambda: says(app.pid, "13 or more characters, with a number"), 15))
            time.sleep(1)
        finally:
            stop(app)
            stop(chatd)
            for log in logs:
                log.close()


if __name__ == "__main__":
    main()
