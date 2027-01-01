#!/usr/bin/env python3
"""Read the People list beside an open channel and a private one, in the real window.

chatd serves its invented accounts (`--seed-demo`). On its Tiny server everyone can see #general,
and only the owner, the admin and the raid crew can see #raid-plans. Leila, a moderator, is not in
the crew; Theo is; Ines is too, and is offline. The driver opens one channel, then the other, then
the server's home, and reads who People lists.

A build that lists the whole server beside every channel lists Leila beside #raid-plans too.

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

EVERYONE = {"Mara Okafor", "Robin Vale", "Dev Patel", "Leila Haddad", "Theo Marchetti", "Sam Achterberg", "Lena Brandt", "Kofi Asante", "Ines Marchetti", "Priya Raman", "Pavel Orlov"}
CREW = {"Mara Okafor", "Robin Vale", "Dev Patel", "Theo Marchetti", "Sam Achterberg", "Ines Marchetti"}


def listed(pid):
    """Who People lists. A message's row says more than a name, so it is not one of these."""
    return {node["name"] for node in nodes(pid) if node["role"] == "ListItem"} & EVERYONE


def main():
    OUT.mkdir(parents=True, exist_ok=True)
    (OUT / "steps.jsonl").write_text("", encoding="utf-8")
    user32.SetProcessDPIAware()
    chatd = app = None
    with tempfile.TemporaryDirectory(prefix="tiny-people-", ignore_cleanup_errors=True) as folder:
        env = dict(os.environ, TINYCLIENT_DIR=folder, TINYCLIENT_LOG_LEVEL="info")
        logs = [(OUT / (name + ".log")).open("w", encoding="utf-8") for name in ("chatd", "tinyclient")]
        try:
            chatd = subprocess.Popen(
                [str(APP / "chatd.exe"), "--seed-demo"], cwd=folder, env=env, stdin=subprocess.DEVNULL, stdout=logs[0], stderr=subprocess.STDOUT, creationflags=NO_WINDOW
            )
            step("chatd serves its invented accounts", until(lambda: settled(Path(folder)), 60))
            # Wide and tall enough for People beside the channel, with every row in view.
            (Path(folder) / "shell.prefs").write_text("frame\t40\t20\t1400\t1000\n", encoding="utf-8")
            app = subprocess.Popen([str(APP / "tinyclient.exe")], cwd=folder, env=env, stdin=subprocess.DEVNULL, stdout=logs[1], stderr=subprocess.STDOUT, creationflags=NO_WINDOW)
            step("the window opens", until(lambda: app.poll() is None and window(app.pid), 60))
            time.sleep(4)
            click(app.pid, "Tiny server")
            step("the server's home lists everyone", until(lambda: listed(app.pid) == EVERYONE, 15))
            click(app.pid, "raid-plans")
            step("#raid-plans lists only who can see it, offline or not", until(lambda: listed(app.pid) == CREW, 15))
            time.sleep(2)
            # The home's list names the channels; the column beside it does not.
            click(app.pid, "Tiny server")
            click(app.pid, "general")
            step("#general lists everyone", until(lambda: listed(app.pid) == EVERYONE, 15))
            time.sleep(1)
        finally:
            stop(app)
            stop(chatd)
            for log in logs:
                log.close()


if __name__ == "__main__":
    main()
