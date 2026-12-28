#!/usr/bin/env python3
"""Find Change password on a Tiny server's Sign-in page, in the real window.

chatd serves its invented accounts (`--seed-demo`). Its Tiny server takes a passkey or a username
and password, and the person has both. The driver opens the server's settings as they would and
goes to Sign-in. A build from before passwords has no Change password there.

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
from drive import APP, NO_WINDOW, OUT, click, named, settled, step, stop, until, user32, window  # noqa: E402


def main():
    OUT.mkdir(parents=True, exist_ok=True)
    (OUT / "steps.jsonl").write_text("", encoding="utf-8")
    user32.SetProcessDPIAware()
    chatd = app = None
    with tempfile.TemporaryDirectory(prefix="tiny-password-", ignore_cleanup_errors=True) as folder:
        env = dict(os.environ, TINYCLIENT_DIR=folder, TINYCLIENT_LOG_LEVEL="info")
        logs = [(OUT / (name + ".log")).open("w", encoding="utf-8") for name in ("chatd", "tinyclient")]
        try:
            chatd = subprocess.Popen(
                [str(APP / "chatd.exe"), "--seed-demo"], cwd=folder, env=env, stdin=subprocess.DEVNULL, stdout=logs[0], stderr=subprocess.STDOUT, creationflags=NO_WINDOW
            )
            step("chatd serves its invented accounts", until(lambda: settled(Path(folder)), 60))
            app = subprocess.Popen([str(APP / "tinyclient.exe")], cwd=folder, env=env, stdin=subprocess.DEVNULL, stdout=logs[1], stderr=subprocess.STDOUT, creationflags=NO_WINDOW)
            step("the window opens", until(lambda: app.poll() is None and window(app.pid), 60))
            time.sleep(4)
            click(app.pid, "Tiny server")
            click(app.pid, "Server settings")
            click(app.pid, "Sign-in & account")
            step("Change password is there for someone who has one", until(lambda: named(app.pid, "Change password", "Button"), 15))
            step("and a passkey can still be added", named(app.pid, "Add a passkey", "Button"))
            time.sleep(1)
        finally:
            stop(app)
            stop(chatd)
            for log in logs:
                log.close()


if __name__ == "__main__":
    main()
