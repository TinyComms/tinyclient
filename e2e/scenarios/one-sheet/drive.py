#!/usr/bin/env python3
"""Read the edges of the main panel beside a channel list, with a column open at its right.

chatd serves its invented accounts (`--seed-demo`). The driver opens the Tiny server, whose people
stand in a column at the right, and reads the window's own pixels: the panel's left edge has to be
as straight at its top as lower down, its right corners round, and nothing of the window's ground may
show between the page and the people. Then it opens a channel and hides the list, so the ground is
on the left too, and the left corners have to be round. A build that draws each pane as a panel of its own
rounds the left corners against the list and leaves a gap before the people.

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

GAP = 8  # theme::SHEET_GAP
SHOT = ROOT / "e2e/scenarios/tiny-phone-channels/window.ps1"


class Panel:
    """The main panel, as the window draws it now. Lengths are in points."""

    def __init__(self, pid, name):
        path = OUT / f"{name}.bmp"
        shot = lambda: subprocess.run(
            ["powershell", "-NoProfile", "-ExecutionPolicy", "Bypass", "-File", str(SHOT), "-ProcessId", str(pid), "-Action", "shot", "-Path", str(path)],
            capture_output=True, timeout=60, creationflags=NO_WINDOW,
        )
        # A window that is still taking its new size can refuse to be read once.
        step(f"the window is read, {name}", until(lambda: shot().returncode == 0, 20))
        self.img = Image.open(path).convert("RGB")
        self.w, self.h = self.img.size
        self.scale = user32.GetDpiForWindow(wintypes.HWND(window(pid))) / 96
        self.top, self.foot = self.px(GAP), self.h - self.px(GAP) - 1
        # Both are plain fills: the strip at the window's right edge, and the panel just inside it.
        self.ground = self.img.getpixel((self.w - self.px(2), self.h // 2))
        self.fill = self.img.getpixel((self.w - self.px(GAP + 4), self.h // 2))

    def px(self, points):
        return round(points * self.scale)

    def on_panel(self, x, y):
        """Nearer the panel's fill than the ground, which its shadow tints."""
        at = self.img.getpixel((x, y))
        far = lambda colour: sum(abs(a - b) for a, b in zip(at, colour))
        return far(self.fill) < far(self.ground)

    def left_edges(self):
        """Where the panel begins just under its top edge, and well below where a corner ends."""
        x = self.w // 2
        found = []
        for y in (self.top + self.px(2), self.top + self.px(16)):
            while x > 0 and self.on_panel(x - 1, y):
                x -= 1
            found.append(x)
            # From here the line below meets no words: the panel's own margin is wider.
            x += self.px(12)
        return found

    def widest_gap(self, y):
        """The longest stretch of ground on this line from the panel's middle to its right corner."""
        longest = run = 0
        for x in range(self.w // 2, self.w - self.px(GAP + 20)):
            run = 0 if self.on_panel(x, y) else run + 1
            longest = max(longest, run)
        return longest / self.scale


def main():
    OUT.mkdir(parents=True, exist_ok=True)
    (OUT / "steps.jsonl").write_text("", encoding="utf-8")
    user32.SetProcessDPIAware()
    chatd = app = None
    with tempfile.TemporaryDirectory(prefix="one-sheet-", ignore_cleanup_errors=True) as folder:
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
            user32.SetWindowPos(wintypes.HWND(window(app.pid)), None, 0, 0, 1300, 900, 0x0016)
            click(app.pid, "Tiny server")
            time.sleep(2)

            panel = Panel(app.pid, "with-list")
            step("the panel stands out from the ground", panel.fill != panel.ground)
            top, below = panel.left_edges()
            print(f"left edge: {top} at the top, {below} below; ground {panel.ground}, panel {panel.fill}", flush=True)
            step("its left edge is straight against the channel list", abs(top - below) <= panel.px(1))
            # The sheet floats over the whole navigation surface, including the dock at the
            # sidebar's foot: its background darkens where the sheet's shadow reaches it.
            y = panel.h - panel.px(4)
            near = panel.img.getpixel((top - panel.px(3), y))
            far = panel.img.getpixel((panel.px(64 + 40), y))
            shade = sum(far) - sum(near)
            step(f"the sidebar dock sits under the sheet's shadow ({shade} darker)", shade >= 8)
            right = panel.w - panel.px(GAP) - 1
            step("its right corners are round", not panel.on_panel(right - 1, panel.top + 1) and not panel.on_panel(right - 1, panel.foot - 1))
            gap = panel.widest_gap(panel.top + panel.px(4))
            step(f"no ground shows between the page and the people ({gap:.0f} points)", gap < GAP / 2)

            click(app.pid, "general")
            step("a channel is open", until(lambda: named(app.pid, "Composer"), 20))
            click(app.pid, "Hide sidebar")
            step("the list is away", until(lambda: not named(app.pid, "Hide sidebar"), 10))
            time.sleep(1)
            panel = Panel(app.pid, "without-list")
            top, below = panel.left_edges()
            print(f"left edge: {top} at the top, {below} below", flush=True)
            step("with nothing at its left, its left corners are round", panel.px(3) <= top - below < panel.px(14))
        finally:
            stop(app)
            stop(chatd)
            for log in logs:
                log.close()


if __name__ == "__main__":
    main()
