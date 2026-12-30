#!/usr/bin/env python3
"""Open the app just after an update, while GitHub cannot say what the newest version is.

The update folder says what it did before the restart: the version this build is now was available.
GitHub is out of reach, which leaves the app what a Mac has while the newest release has no Mac
files yet: a check that says nothing. The window must not offer the version it is. Then the folder
says a later version is available, which the window has to offer, so the first answer is not silence
for some other reason. A build that takes the folder at its word offers itself.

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
from drive import APP, NO_WINDOW, OUT, nodes, settled, step, stop, until, user32, window  # noqa: E402

LATER = "99.0.0"


def offers(pid, version):
    return any(f"Version {version} is available" in (seen["name"] or "") for seen in nodes(pid))


def main():
    OUT.mkdir(parents=True, exist_ok=True)
    (OUT / "steps.jsonl").write_text("", encoding="utf-8")
    user32.SetProcessDPIAware()
    said = subprocess.run([str(APP / "chatd.exe"), "--version"], capture_output=True, text=True, creationflags=NO_WINDOW).stdout
    mine = said.split()[-1]
    chatd = app = None
    with tempfile.TemporaryDirectory(prefix="update-notice-", ignore_cleanup_errors=True) as folder:
        # curl takes the proxy from here; nothing listens on that port.
        env = dict(os.environ, TINYCLIENT_DIR=folder, TINYCLIENT_LOG_LEVEL="info", HTTPS_PROXY="http://127.0.0.1:9", https_proxy="http://127.0.0.1:9")
        logs = [(OUT / (name + ".log")).open("w", encoding="utf-8") for name in ("chatd", "tinyclient")]
        try:
            chatd = subprocess.Popen(
                [str(APP / "chatd.exe"), "--seed-demo"], cwd=folder, env=env, stdin=subprocess.DEVNULL, stdout=logs[0], stderr=subprocess.STDOUT, creationflags=NO_WINDOW
            )
            step("chatd serves its invented accounts", until(lambda: settled(Path(folder)), 60))
            state = Path(folder) / "update" / "state"
            state.parent.mkdir(exist_ok=True)

            def open_after(version):
                state.write_bytes(f"checked\t1\nshown\tavailable\nversion\t{version}\npage\thttps://github.com/TinyComms/tinyclient/releases\n".encode())
                opened = subprocess.Popen([str(APP / "tinyclient.exe")], cwd=folder, env=env, stdin=subprocess.DEVNULL, stdout=logs[1], stderr=subprocess.STDOUT, creationflags=NO_WINDOW)
                step("the window opens", until(lambda: opened.poll() is None and window(opened.pid), 60))
                return opened

            app = open_after(LATER)
            step(f"a later version, {LATER}, is offered", until(lambda: offers(app.pid, LATER), 20))
            stop(app)
            app = open_after(mine)
            seen = until(lambda: offers(app.pid, mine), 12)
            step(f"{mine} does not offer {mine}", not seen)
            time.sleep(1)
        finally:
            stop(app)
            stop(chatd)
            for log in logs:
                log.close()


if __name__ == "__main__":
    main()
