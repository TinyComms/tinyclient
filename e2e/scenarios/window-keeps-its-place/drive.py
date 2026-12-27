#!/usr/bin/env python3
"""The window opens at the size and place it was left, on every monitor there is.

Saves a place on each monitor in turn, starts the app and measures its window, then starts it
again from what it saved itself.

Before this change a place on a second monitor opened at 1536 by the screen's height on the
primary one, and on any monitor the window came back four pixels higher.

Env from the lab: E2E_OUT, E2E_APP_DIR.
"""

import ctypes
from ctypes import wintypes
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time

OUT = Path(os.environ["E2E_OUT"])
APP = Path(os.environ["E2E_APP_DIR"])
SIZE = (900, 600)
user32 = ctypes.WinDLL("user32")
user32.SetProcessDpiAwarenessContext(ctypes.c_void_p(-4))
user32.GetDpiForWindow.argtypes = [wintypes.HWND]


def step(name, ok):
    print(f"[{'ok' if ok else 'FAILED'}] {name}", flush=True)
    with (OUT / "steps.jsonl").open("a", encoding="utf-8") as steps:
        steps.write(json.dumps({"name": name, "ok": bool(ok)}) + "\n")
    if not ok:
        raise RuntimeError(name)


def monitors():
    found = []

    @ctypes.WINFUNCTYPE(wintypes.BOOL, wintypes.HMONITOR, wintypes.HDC, ctypes.POINTER(wintypes.RECT), wintypes.LPARAM)
    def each(monitor, _dc, rect, _):
        dpi = wintypes.UINT(96)
        ctypes.WinDLL("shcore").GetDpiForMonitor(monitor, 0, ctypes.byref(dpi), ctypes.byref(wintypes.UINT()))
        found.append((rect.contents.left, rect.contents.top, dpi.value / 96))
        return True

    user32.EnumDisplayMonitors(None, None, each, 0)
    return found


def client(pid):
    """The app's drawable area in device pixels (left, top, width, height), once it is on screen."""
    found = []

    @ctypes.WINFUNCTYPE(wintypes.BOOL, wintypes.HWND, wintypes.LPARAM)
    def each(hwnd, _):
        owner, rect, origin = wintypes.DWORD(), wintypes.RECT(), wintypes.POINT()
        hwnd = wintypes.HWND(hwnd)
        user32.GetWindowThreadProcessId(hwnd, ctypes.byref(owner))
        user32.GetClientRect(hwnd, ctypes.byref(rect))
        if owner.value == pid and user32.IsWindowVisible(hwnd) and rect.right > 200:
            user32.ClientToScreen(hwnd, ctypes.byref(origin))
            found.append((origin.x, origin.y, rect.right, rect.bottom))
        return True

    user32.EnumWindows(each, 0)
    return found[0] if found else None


def open_once(data):
    env = {k: v for k, v in os.environ.items() if not k.startswith("TINYCLIENT_")}
    env["TINYCLIENT_DIR"] = str(data)
    with (OUT / "app.log").open("ab") as log:
        app = subprocess.Popen([str(APP / "tinyclient.exe")], cwd=data, env=env, stdout=log, stderr=log)
        (OUT / "app.pid").write_text(str(app.pid), encoding="utf-8")
        try:
            until = time.monotonic() + 45
            while not client(app.pid) and time.monotonic() < until:
                time.sleep(0.1)
            time.sleep(2.5)  # It writes its place half a second after it settles.
            return client(app.pid)
        finally:
            subprocess.run(["taskkill", "/PID", str(app.pid), "/T", "/F"], capture_output=True)
            app.wait(10)
            time.sleep(0.5)


def main():
    OUT.mkdir(parents=True, exist_ok=True)
    (OUT / "steps.jsonl").write_text("", encoding="utf-8")
    for number, (left, top, scale) in enumerate(monitors(), 1):
        with tempfile.TemporaryDirectory(prefix="place-", ignore_cleanup_errors=True) as folder:
            data = Path(folder)
            x, y = round(left / scale) + 120, round(top / scale) + 90
            (data / "shell.prefs").write_text(f"frame\t{x}\t{y}\t{SIZE[0]}\t{SIZE[1]}\n", encoding="utf-8")
            want = tuple(round(part * scale) for part in (x, y, *SIZE))
            for start in ("first", "second"):
                got = open_once(data)
                near = got is not None and all(abs(a - b) <= 1 for a, b in zip(got, want))
                step(f"monitor {number}, {start} start: opens at {want} (it is at {got})", near)


if __name__ == "__main__":
    try:
        main()
    except (RuntimeError, OSError, subprocess.TimeoutExpired) as error:
        print(error, file=sys.stderr)
        sys.exit(1)
