#!/usr/bin/env python3
"""Read the speaking rings in a Tiny server's voice rooms.

chatd serves its invented accounts (`--seed-demo`), where both people in Squad 2 talk at once. The
driver opens the Tiny server and reads the window's own pixels: each ring under the rooms has to be
one circle no larger than the face it is on, apart from the next. A build that draws the ring
around the face makes it taller than its row, so neighbours' rings touch.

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

from PIL import Image

ROOT = Path(os.environ.get("E2E_SRC_DIR") or Path(__file__).resolve().parents[3])
sys.path.insert(0, str(ROOT / "e2e/scenarios/forms-take-return"))
from drive import APP, NO_WINDOW, OUT, click, named, settled, step, stop, until, user32, window  # noqa: E402

FACE = 24  # tiny/column.rs seat_face()
COLUMN = 300  # wider than the channel list, short of the page's own faces
GREENS = ((0x46, 0xC4, 0x84), (0x1A, 0x7F, 0x49))  # theme::positive(), dark and light
SHOT = ROOT / "e2e/scenarios/tiny-phone-channels/window.ps1"


def rings(pid):
    """Every ring-sized patch of the speaking green in the channel list: (top, width, height) in points."""
    path = OUT / "rooms.bmp"
    shot = lambda: subprocess.run(
        ["powershell", "-NoProfile", "-ExecutionPolicy", "Bypass", "-File", str(SHOT), "-ProcessId", str(pid), "-Action", "shot", "-Path", str(path)],
        capture_output=True, timeout=60, creationflags=NO_WINDOW,
    )
    step("the window is read", until(lambda: shot().returncode == 0, 20))
    scale = user32.GetDpiForWindow(wintypes.HWND(window(pid))) / 96
    img = Image.open(path).convert("RGB")
    img = img.crop((0, 0, round(COLUMN * scale), img.height))
    pixels = img.load()
    near = lambda at: any(max(abs(a - b) for a, b in zip(at, green)) < 24 for green in GREENS)
    left = {(x, y) for y in range(img.height) for x in range(img.width) if near(pixels[x, y])}
    found = []
    while left:
        edge = [left.pop()]
        patch = list(edge)
        while edge:
            x, y = edge.pop()
            for at in ((x + dx, y + dy) for dx in (-1, 0, 1) for dy in (-1, 0, 1)):
                if at in left:
                    left.remove(at)
                    edge.append(at)
                    patch.append(at)
        xs, ys = [x for x, _ in patch], [y for _, y in patch]
        wide, tall = ((max(side) - min(side) + 1) / scale for side in (xs, ys))
        # Smaller ones are glyphs.
        if wide >= FACE - 4 and tall >= FACE - 4:
            found.append((min(ys) / scale, wide, tall))
    return sorted(found)


def main():
    OUT.mkdir(parents=True, exist_ok=True)
    (OUT / "steps.jsonl").write_text("", encoding="utf-8")
    user32.SetProcessDPIAware()
    chatd = app = None
    with tempfile.TemporaryDirectory(prefix="speaking-rings-", ignore_cleanup_errors=True) as folder:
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
            user32.SetWindowPos(wintypes.HWND(window(app.pid)), None, 0, 0, 1300, 1300, 0x0016)
            click(app.pid, "Tiny server")
            step("the server is open", until(lambda: named(app.pid, "general"), 20))
            time.sleep(2)

            found = rings(app.pid)
            for top, wide, tall in found:
                print(f"ring at {top:.0f}: {wide:.1f} x {tall:.1f} points", flush=True)
            step("people are talking in the rooms", found)
            step("each ring is no larger than its face, and touches no other", all(wide <= FACE + 1 and tall <= FACE + 1 for _, wide, tall in found))
            # Squad 2's two neighbours, and one talker in each of two other rooms.
            step(f"every talker has a ring of their own ({len(found)})", len(found) == 4)
        finally:
            stop(app)
            stop(chatd)
            for log in logs:
                log.close()


if __name__ == "__main__":
    main()
