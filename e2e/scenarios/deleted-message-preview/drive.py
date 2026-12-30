#!/usr/bin/env python3
"""Delete the newest message of a chat, and watch its row in the list, in the real window.

chatd serves its invented accounts (`--seed-demo`). The driver opens a Telegram chat with two
messages, and deletes the newest from its menu. The chat's row has to show the message before it,
and the row has to move down the list to that message's time. A build that leaves the preview to the
next message keeps the deleted words on the row, and the row where it was.

Env from the lab: E2E_OUT, E2E_T0, E2E_APP_DIR.
"""

import ctypes
import os
import subprocess
import sys
import tempfile
import time
from ctypes import wintypes
from pathlib import Path

ROOT = Path(os.environ.get("E2E_SRC_DIR") or Path(__file__).resolve().parents[3])
sys.path.insert(0, str(ROOT / "e2e/scenarios/forms-take-return"))
from drive import APP, NO_WINDOW, OUT, click, nodes, settled, step, stop, store, until, user32, window  # noqa: E402

CHAT, BELOW = "Lena Brandt", "Grandma Rosa"
NEWEST, BEFORE = "The 18:40, carriage 4.", "Which train are you on?"


def preview(data):
    found = store(data, "SELECT preview FROM conversation WHERE network = 'telegram' AND title = ?", (CHAT,))
    return found[0][0] if found else None


def above(pid):
    """The chat's row is higher in the list than the one that starts below it."""
    rows = [node["name"].split(",")[0] for node in nodes(pid) if node["role"] == "ListItem" and node["name"].endswith(", Telegram")]
    return BELOW in rows and CHAT in rows[: rows.index(BELOW)]


def right_click(pid, words):
    node = until(lambda: next((node for node in nodes(pid) if node["role"] == "ListItem" and node["name"].endswith(words)), None), 20)
    step(f"“{words}” is on screen", node)
    hwnd, at = wintypes.HWND(window(pid)), wintypes.POINT(node["x"], node["y"])
    user32.ScreenToClient(hwnd, ctypes.byref(at))
    for message, held in ((0x0200, 0), (0x0204, 2), (0x0205, 0)):
        user32.PostMessageW(hwnd, message, held, wintypes.LPARAM(at.y << 16 | at.x))
        time.sleep(0.08)
    time.sleep(1)


def main():
    OUT.mkdir(parents=True, exist_ok=True)
    (OUT / "steps.jsonl").write_text("", encoding="utf-8")
    user32.SetProcessDPIAware()
    chatd = app = None
    with tempfile.TemporaryDirectory(prefix="deleted-preview-", ignore_cleanup_errors=True) as folder:
        data = Path(folder)
        env = dict(os.environ, TINYCLIENT_DIR=folder, TINYCLIENT_LOG_LEVEL="info")
        logs = [(OUT / (name + ".log")).open("w", encoding="utf-8") for name in ("chatd", "tinyclient")]
        try:
            chatd = subprocess.Popen(
                [str(APP / "chatd.exe"), "--seed-demo"], cwd=folder, env=env, stdin=subprocess.DEVNULL, stdout=logs[0], stderr=subprocess.STDOUT, creationflags=NO_WINDOW
            )
            step("chatd serves its invented accounts", until(lambda: settled(data), 60))
            app = subprocess.Popen([str(APP / "tinyclient.exe")], cwd=folder, env=env, stdin=subprocess.DEVNULL, stdout=logs[1], stderr=subprocess.STDOUT, creationflags=NO_WINDOW)
            step("the window opens", until(lambda: app.poll() is None and window(app.pid), 60))
            time.sleep(4)
            click(app.pid, "Telegram", "Button")
            click(app.pid, CHAT, "ListItem")
            step("the row shows the newest message", preview(data) == NEWEST)
            step(f"the chat is above {BELOW}", until(lambda: above(app.pid), 10))
            right_click(app.pid, NEWEST)
            click(app.pid, "Delete", "MenuItem")
            click(app.pid, "Delete", "Button")
            step("the message is gone from the chat", until(lambda: not any(node["name"].endswith(NEWEST) for node in nodes(app.pid)), 10))
            step("the row shows the message before it", until(lambda: preview(data) == BEFORE, 10))
            step("and the list has moved the chat to that message's time", until(lambda: not above(app.pid), 10))
            time.sleep(1)
        finally:
            stop(app)
            stop(chatd)
            for log in logs:
                log.close()


if __name__ == "__main__":
    main()
