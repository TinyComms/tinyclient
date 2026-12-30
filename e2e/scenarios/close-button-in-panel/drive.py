#!/usr/bin/env python3
"""Point at the window's close button and read where its red fill lies.

chatd serves its invented accounts (`--seed-demo`). The driver opens a channel, puts the pointer on
the close button and reads the window's own pixels: the red has to lie inside the main panel, as
far from its right edge as from its top. A build that places the button by the window's edge draws
the red over the panel's edge and onto the ground beside it. Then it presses the window's very
corner, which has to be the close button still.

Env from the lab: E2E_OUT, E2E_T0, E2E_APP_DIR.
"""

import ctypes
import importlib.util
import os
import subprocess
import tempfile
import time
from ctypes import wintypes
from pathlib import Path

ROOT = Path(os.environ.get("E2E_SRC_DIR") or Path(__file__).resolve().parents[3])
spec = importlib.util.spec_from_file_location("one_sheet", ROOT / "e2e/scenarios/one-sheet/drive.py")
sheet = importlib.util.module_from_spec(spec)
spec.loader.exec_module(sheet)
APP, GAP, NO_WINDOW, OUT, user32, window = sheet.APP, sheet.GAP, sheet.NO_WINDOW, sheet.OUT, sheet.user32, sheet.window
click, settled, step, stop, until = sheet.click, sheet.settled, sheet.step, sheet.stop, sheet.until

RED = (0xC4, 0x2B, 0x1C)
HTCLOSE = 20
WM_NCHITTEST, WM_NCMOUSEMOVE = 0x0084, 0x00A0


def point_at(hwnd, x, y):
    """Posted, as the clicks are, so the pointer stays with whoever is at the desk."""
    at = wintypes.POINT(x, y)
    user32.ClientToScreen(hwnd, ctypes.byref(at))
    place = wintypes.LPARAM((at.y & 0xFFFF) << 16 | at.x & 0xFFFF)
    user32.PostMessageW(hwnd, WM_NCMOUSEMOVE, HTCLOSE, place)
    return place


def red_box(img):
    """The red fill's left, top, right and bottom, in pixels."""
    found = [
        (x, y)
        for y in range(img.height // 6)
        for x in range(img.width * 3 // 4, img.width)
        if sum(abs(a - b) for a, b in zip(img.getpixel((x, y)), RED)) < 24
    ]
    if not found:
        return None
    xs, ys = [x for x, _ in found], [y for _, y in found]
    return min(xs), min(ys), max(xs) + 1, max(ys) + 1


def main():
    OUT.mkdir(parents=True, exist_ok=True)
    (OUT / "steps.jsonl").write_text("", encoding="utf-8")
    user32.SetProcessDPIAware()
    chatd = app = None
    with tempfile.TemporaryDirectory(prefix="close-button-", ignore_cleanup_errors=True) as folder:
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
            hwnd = wintypes.HWND(window(app.pid))
            user32.SetWindowPos(hwnd, None, 0, 0, 1300, 900, 0x0016)
            click(app.pid, "Tiny server")
            click(app.pid, "general")

            rest = sheet.Panel(app.pid, "at-rest")
            step("no red shows before the pointer comes", red_box(rest.img) is None)
            point_at(hwnd, rest.w - rest.px(GAP + 20), rest.px(GAP + 26))
            time.sleep(0.5)
            lit = sheet.Panel(app.pid, "pointed-at")
            box = red_box(lit.img)
            step("the close button turns red under the pointer", box)
            right = (lit.w - box[2]) / lit.scale - GAP
            top = box[1] / lit.scale - GAP
            print(f"red box {box}: {right:.1f} points from the panel's right edge, {top:.1f} from its top", flush=True)
            step(f"the red stays inside the panel ({right:.0f} points from its edge)", right > 0)
            step("it is as far from the panel's right edge as from its top", abs(right - top) <= 1)

            corner = point_at(hwnd, lit.w - lit.px(3), lit.px(12))
            time.sleep(0.5)
            hit = user32.SendMessageW(hwnd, WM_NCHITTEST, 0, corner)
            step("beside the panel, by the window's corner, is still the close button", hit == HTCLOSE)
        finally:
            stop(app)
            stop(chatd)
            for log in logs:
                log.close()


if __name__ == "__main__":
    main()
