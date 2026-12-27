#!/usr/bin/env python3
"""Work through Catch up from the keyboard and read chatd's store after each key.

chatd serves its invented accounts (`--seed-demo`), which have unread conversations on every
network, and the real window opens on the Inbox with nothing open. The driver sends it keys as a
person would: E, then J three times and E, then K, R, a line of text and Enter. After each one it
reads what chatd holds. E has to mark one conversation read and move on, J has to pass some by, K
has to come back to the last of those, and the reply has to be stored there and mark it read. The reply is made of
letters that are Catch up's own keys (E, R, H, K), so it also fails if they act while the field
has the focus.

A build without Catch up shows "Pick a conversation" there and ignores E.

Env from the lab: E2E_OUT, E2E_T0, E2E_APP_DIR, on macOS E2E_HELPER.
"""

import json
import os
import sqlite3
import subprocess
import sys
import tempfile
import time
from pathlib import Path

OUT = Path(os.environ["E2E_OUT"]).resolve()
APP = Path(os.environ["E2E_APP_DIR"]).resolve()
T0 = float(os.environ.get("E2E_T0") or time.time())
WINDOWS = sys.platform == "win32"
MAC = sys.platform == "darwin"
NO_WINDOW = 0x08000000 if WINDOWS else 0
# TinyLabHelper has no key code for every letter: these it has.
REPLY = "heard that thread"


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


def binary(name):
    folder = APP / "Contents" / "MacOS" if MAC and APP.suffix == ".app" else APP
    return folder / (name + (".exe" if WINDOWS else ""))


def stop(process):
    if process is not None and process.poll() is None:
        process.terminate()
        try:
            process.wait(timeout=5)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait(timeout=5)


# --- the window --------------------------------------------------------------------------------

def windows_window(pid):
    """The process's largest visible window."""
    import ctypes
    from ctypes import wintypes

    user32 = ctypes.WinDLL("user32", use_last_error=True)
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


def x11_window(pid):
    done = subprocess.run(["xdotool", "search", "--onlyvisible", "--pid", str(pid)], capture_output=True, text=True, timeout=10)
    return (done.stdout.split() or [None])[-1]


def helper(*args):
    with tempfile.TemporaryDirectory() as folder:
        said = Path(folder) / "helper.txt"
        done = subprocess.run(
            ["open", "-W", "-n", "--stdout", str(said), "--stderr", str(said), "-a", os.environ["E2E_HELPER"], "--args", *args],
            capture_output=True, text=True, timeout=30,
        )
        words = said.read_text(encoding="utf-8", errors="replace") if said.exists() else done.stderr
    return None if done.returncode or "error:" in words else words.strip()


def window(pid):
    if WINDOWS:
        return windows_window(pid)
    if MAC:
        # One window a line, or a list of them; nothing until there is one.
        return helper("windows", "--pid", str(pid)) not in (None, "", "[]")
    return x11_window(pid)


def press(pid, *keys):
    """One key after another to the app's window, and to no other."""
    for key in keys:
        if WINDOWS:
            import ctypes
            from ctypes import wintypes

            user32 = ctypes.WinDLL("user32", use_last_error=True)
            hwnd = wintypes.HWND(windows_window(pid))
            code = {"enter": 0x0D, "space": 0x20}.get(key) or ord(key.upper())
            scan = user32.MapVirtualKeyW(code, 0)
            # Posted, so the keys reach this window whoever is in front.
            user32.PostMessageW(hwnd, 0x0100, code, 1 | scan << 16)
            time.sleep(0.03)
            user32.PostMessageW(hwnd, 0x0101, code, wintypes.LPARAM(1 | scan << 16 | 0xC0000000))
        elif MAC:
            # The helper knows no J. The down arrow is the same step.
            helper("key", "--pid", str(pid), "--combo", "down" if key == "j" else key)
        else:
            subprocess.run(["xdotool", "windowactivate", "--sync", x11_window(pid)], check=False, timeout=10, capture_output=True)
            subprocess.run(["xdotool", "key", {"enter": "Return"}.get(key, key)], check=True, timeout=10)
        time.sleep(0.12)


# --- what chatd holds --------------------------------------------------------------------------

def rows(data, sql, args=()):
    """chatd keeps this file open under WAL, where a second connection reads what is committed."""
    con = sqlite3.connect(str(data / "chat.sqlite"), timeout=5)
    try:
        return con.execute(sql, args).fetchall()
    finally:
        con.close()


def unread(data):
    """Every conversation with something unread: its key, and its title and time."""
    try:
        found = rows(data, "SELECT network, account, id, title, updated FROM conversation WHERE unread > 0 OR mentions > 0")
    except sqlite3.Error:
        return {}
    return {row[:3]: row[3:] for row in found}


def settled(data):
    """What is unread once chatd has written everything it seeds."""
    found = unread(data)
    time.sleep(2)
    return found if len(found) > 10 and set(unread(data)) == set(found) else None


def gone(data, before, seconds=12):
    """The conversations that were unread in `before` and are not any more."""
    if until(lambda: set(before) - set(unread(data)), seconds):
        # A second one would be a key that acted twice, so give it the time to show.
        time.sleep(1.5)
    return [key for key in before if key not in unread(data)]


def main():
    OUT.mkdir(parents=True, exist_ok=True)
    (OUT / "steps.jsonl").write_text("", encoding="utf-8")
    step("chatd and tinyclient are in E2E_APP_DIR", binary("chatd").is_file() and binary("tinyclient").is_file())

    chatd = app = None
    with tempfile.TemporaryDirectory(prefix="catch-up-", ignore_cleanup_errors=True) as folder:
        data = Path(folder)
        env = dict(os.environ, TINYCLIENT_DIR=folder, TINYCLIENT_LOG_LEVEL="info")
        logs = [(OUT / (name + ".log")).open("w", encoding="utf-8") for name in ("chatd", "tinyclient")]
        try:
            chatd = subprocess.Popen(
                [str(binary("chatd")), "--seed-demo"], cwd=folder, env=env, stdin=subprocess.DEVNULL, stdout=logs[0], stderr=subprocess.STDOUT, creationflags=NO_WINDOW
            )
            seeded = until(lambda: settled(data), 60)
            step("chatd serves accounts with unread conversations", seeded)
            app = subprocess.Popen([str(binary("tinyclient"))], cwd=folder, env=env, stdin=subprocess.DEVNULL, stdout=logs[1], stderr=subprocess.STDOUT, creationflags=NO_WINDOW)
            step("the window opens on the Inbox", until(lambda: app.poll() is None and window(app.pid), 60))
            # The pile is drawn once chatd has answered.
            time.sleep(6)

            before = unread(data)
            press(app.pid, "e")
            first = gone(data, before)
            step("E marks one conversation read in chatd", len(first) == 1)

            before = unread(data)
            # Past the first ones, which are a blocked person and Telegram's own notices: neither
            # can be answered.
            press(app.pid, "j", "j", "j", "e")
            third = gone(data, before)
            step("J moves on, and E marks one more read", len(third) == 1)

            before = unread(data)
            press(app.pid, "k", "r")
            time.sleep(1.5)
            press(app.pid, *("space" if letter == " " else letter for letter in REPLY))
            time.sleep(0.5)
            step("typing a reply marks nothing read", set(unread(data)) == set(before))
            press(app.pid, "enter")
            second = gone(data, before)
            step("Enter in the reply marks that one conversation read", len(second) == 1)

            times = [seeded[key][1] for key in (first[0], second[0], third[0])]
            step("J had passed that one by: its place is between the other two", times == sorted(times, reverse=True))
            stored = until(
                lambda: rows(data, "SELECT network, account, conversation FROM message WHERE lower(text) = ? AND pending != 2", (REPLY,)), 10
            )
            step("chatd stored the reply, once, in that conversation", stored == [second[0]])
        finally:
            stop(app)
            stop(chatd)
            for log in logs:
                log.close()


if __name__ == "__main__":
    main()
