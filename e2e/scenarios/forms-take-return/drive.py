#!/usr/bin/env python3
"""Fill in a form with the keyboard alone, in the real window.

chatd serves its invented accounts (`--seed-demo`). The driver opens a Discord server as a person
would, chooses Create channel from its menu, and then types a name and Return without touching the
mouse again. chatd has to hold the new channel. It opens the form once more, types, and presses
Escape: the form has to go, and no channel has to come of it.

A build whose forms open with no field focused, or ignore Return, stays on the form and makes no
channel.

Env from the lab: E2E_OUT, E2E_T0, E2E_APP_DIR.
"""

import ctypes
import json
import os
import sqlite3
import subprocess
import tempfile
import time
from ctypes import wintypes
from pathlib import Path

OUT = Path(os.environ["E2E_OUT"]).resolve()
APP = Path(os.environ["E2E_APP_DIR"]).resolve()
T0 = float(os.environ.get("E2E_T0") or time.time())
NO_WINDOW = 0x08000000
SERVER = "Synth DIY"
user32 = ctypes.WinDLL("user32", use_last_error=True)


def step(words, ok):
    print(("[ok] " if ok else "[FAILED] ") + words, flush=True)
    with (OUT / "steps.jsonl").open("a", encoding="utf-8") as out:
        out.write(json.dumps({"t": round(time.time() - T0, 1), "step": words, "ok": bool(ok)}) + "\n")
    if not ok:
        raise SystemExit(1)


def until(predicate, seconds):
    end = time.monotonic() + seconds
    while time.monotonic() < end:
        found = predicate()
        if found:
            return found
        time.sleep(0.2)
    return None


def stop(process):
    if process is not None and process.poll() is None:
        process.terminate()
        try:
            process.wait(timeout=5)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait(timeout=5)


def window(pid):
    """The process's largest visible window."""
    found = []

    @ctypes.WINFUNCTYPE(wintypes.BOOL, wintypes.HWND, wintypes.LPARAM)
    def each(hwnd, _):
        owner, rect = wintypes.DWORD(), wintypes.RECT()
        user32.GetWindowThreadProcessId(wintypes.HWND(hwnd), ctypes.byref(owner))
        if owner.value == pid and user32.IsWindowVisible(wintypes.HWND(hwnd)):
            user32.GetClientRect(wintypes.HWND(hwnd), ctypes.byref(rect))
            if rect.right > 400:
                found.append((rect.right * rect.bottom, hwnd))
        return True

    user32.EnumWindows(each, 0)
    return max(found)[1] if found else None


def nodes(pid):
    done = subprocess.run(
        ["powershell", "-NoProfile", "-ExecutionPolicy", "Bypass", "-File", str(Path(__file__).with_name("nodes.windows.ps1")), "-ProcessId", str(pid)],
        capture_output=True, timeout=60, creationflags=NO_WINDOW,
    )
    return [json.loads(line) for line in done.stdout.decode("utf-8", "replace").splitlines() if line.startswith("{")]


def named(pid, name, role=None):
    # The very name first: "Change" is not "Change your picture".
    found = [node for node in nodes(pid) if node["name"].startswith(name) and role in (None, node["role"])]
    return min(found, key=lambda node: node["name"] != name, default=None)


# Posted, so what is pressed and typed reaches this window whoever is in front.
def click(pid, name, role=None):
    node = until(lambda: named(pid, name, role), 20)
    if not node:
        print([seen["name"] for seen in nodes(pid)], flush=True)
    step(f"{name} is on screen", node)
    hwnd, at = wintypes.HWND(window(pid)), wintypes.POINT(node["x"], node["y"])
    user32.ScreenToClient(hwnd, ctypes.byref(at))
    place = wintypes.LPARAM(at.y << 16 | at.x)
    for message, held in ((0x0200, 0), (0x0201, 1), (0x0202, 0)):
        user32.PostMessageW(hwnd, message, held, place)
        time.sleep(0.08)
    time.sleep(1)


def press(pid, *keys):
    hwnd = wintypes.HWND(window(pid))
    for key in keys:
        code = {"enter": 0x0D, "escape": 0x1B}.get(key) or ord(key.upper())
        scan = user32.MapVirtualKeyW(code, 0)
        user32.PostMessageW(hwnd, 0x0100, code, 1 | scan << 16)
        time.sleep(0.03)
        user32.PostMessageW(hwnd, 0x0101, code, wintypes.LPARAM(1 | scan << 16 | 0xC0000000))
        time.sleep(0.15)


def store(data, sql, args=()):
    """chatd keeps this file open under WAL, where a second connection sees what is committed."""
    con = sqlite3.connect(str(data / "chat.sqlite"), timeout=5)
    try:
        with con:
            done = con.execute(sql, args)
            return done.fetchall() or done.rowcount
    except sqlite3.Error:
        return None
    finally:
        con.close()


def settled(data):
    """How many conversations there are, once chatd has written everything it seeds."""
    count = lambda: store(data, "SELECT count(*) FROM conversation")
    before = count()
    time.sleep(2)
    return before and before[0][0] > 10 and before == count()


def channels(data, title):
    found = store(data, "SELECT id FROM conversation WHERE network = 'discord' AND title = ?", (title,))
    return found if isinstance(found, list) else []


def open_form(pid):
    click(pid, SERVER + " menu")
    click(pid, "Create channel…", "MenuItem")
    step("the form is open", until(lambda: named(pid, "Cancel", "Button"), 10))


def main():
    OUT.mkdir(parents=True, exist_ok=True)
    (OUT / "steps.jsonl").write_text("", encoding="utf-8")
    user32.SetProcessDPIAware()
    chatd = app = None
    with tempfile.TemporaryDirectory(prefix="forms-", ignore_cleanup_errors=True) as folder:
        data = Path(folder)
        env = dict(os.environ, TINYCLIENT_DIR=folder, TINYCLIENT_LOG_LEVEL="info")
        logs = [(OUT / (name + ".log")).open("w", encoding="utf-8") for name in ("chatd", "tinyclient")]
        try:
            chatd = subprocess.Popen(
                [str(APP / "chatd.exe"), "--seed-demo"], cwd=folder, env=env, stdin=subprocess.DEVNULL, stdout=logs[0], stderr=subprocess.STDOUT, creationflags=NO_WINDOW
            )
            # A write while chatd is still seeding would make its own fail.
            step("chatd serves its invented accounts", until(lambda: settled(data), 60))
            # The invented servers do not say the person may add channels: here they may.
            allowed = store(data, "UPDATE space SET can_create_channels = 1 WHERE network = 'discord' AND name = ?", (SERVER,))
            step("the person may add channels to one Discord server", allowed == 1)
            app = subprocess.Popen([str(APP / "tinyclient.exe")], cwd=folder, env=env, stdin=subprocess.DEVNULL, stdout=logs[1], stderr=subprocess.STDOUT, creationflags=NO_WINDOW)
            step("the window opens", until(lambda: app.poll() is None and window(app.pid), 60))
            time.sleep(4)
            click(app.pid, "Discord", "Button")
            click(app.pid, SERVER, "MenuItem")

            open_form(app.pid)
            time.sleep(1)
            press(app.pid, *"patch", "enter")
            step("typing a name and Return makes the channel", until(lambda: len(channels(data, "patch")) == 1, 10))
            step("the form is gone", until(lambda: not named(app.pid, "Cancel", "Button"), 10))

            open_form(app.pid)
            time.sleep(1)
            press(app.pid, *"noise", "escape")
            step("Escape closes the form", until(lambda: not named(app.pid, "Cancel", "Button"), 10))
            step("and makes no channel", not channels(data, "noise"))
            time.sleep(1)
        finally:
            stop(app)
            stop(chatd)
            for log in logs:
                log.close()


if __name__ == "__main__":
    main()
