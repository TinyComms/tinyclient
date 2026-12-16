#!/usr/bin/env python3
"""Open a seeded Tiny channel in a phone-sized window and operate its More sheet.

The old header put Details in the last slot. Details replaces the page, whereas
More covers only its lower portion and dismisses when the scrim is tapped.

The window is read and driven in its own pixels: on Windows through `window.ps1` (PrintWindow of
the client area, clicks and Escape posted as window messages, so nothing at the desk moves);
Linux through ffmpeg x11grab and xdotool; macOS through TinyLabHelper (`E2E_HELPER`).

Env from the lab: E2E_OUT, E2E_T0, E2E_APP_DIR, and on macOS E2E_HELPER.
"""

import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time

OUT = Path(os.environ["E2E_OUT"]).resolve()
APP = Path(os.environ["E2E_APP_DIR"]).resolve()
T0 = float(os.environ.get("E2E_T0") or time.time())
PLATFORM = "windows" if sys.platform == "win32" else ("macos" if sys.platform == "darwin" else "linux")
HELPER = os.environ.get("E2E_HELPER", "")
NO_WINDOW = 0x08000000 if PLATFORM == "windows" else 0
WINDOW_PS1 = Path(__file__).resolve().parent / "window.ps1"

# The window, in points: narrower than `layout::PHONE` (600), so it is a phone.
WIDE, TALL = 400, 800
LIST_BOX = (8, 56, WIDE - 8, TALL - 8)
NOISE = 16
SAME = 0.03


def step(words, ok, shot=None):
    print(("[ok] " if ok else "[FAILED] ") + words, flush=True)
    line = {"t": round(time.time() - T0, 2), "step": words, "ok": bool(ok)}
    if shot:
        line["shot"] = shot
    with (OUT / "steps.jsonl").open("a", encoding="utf-8") as steps:
        steps.write(json.dumps(line) + "\n")
    if not ok:
        raise RuntimeError(words)


def until(look, seconds=20, every=0.4):
    end = time.monotonic() + seconds
    while True:
        found = look()
        if found or time.monotonic() >= end:
            return found
        time.sleep(every)


def stop(process):
    if process is None or process.poll() is not None:
        return
    process.terminate()
    try:
        process.wait(timeout=5)
    except subprocess.TimeoutExpired:
        process.kill()
        process.wait(timeout=5)


def program(name):
    folder = APP / "Contents" / "MacOS" if PLATFORM == "macos" and APP.suffix == ".app" else APP
    return folder / (name + (".exe" if PLATFORM == "windows" else ""))


# --- the window: its pixels and input ---------------------------------------------------------

def powershell(pid, *args):
    subprocess.run(["powershell.exe", "-NoProfile", "-ExecutionPolicy", "Bypass", "-File", str(WINDOW_PS1),
                    "-ProcessId", str(pid), *map(str, args)],
                   check=True, timeout=60, capture_output=True, creationflags=NO_WINDOW)


def helper(*args):
    log = OUT / "helper-output.txt"
    log.unlink(missing_ok=True)
    launch = ["open", "-W", "-n", "--stdout", str(log), "--stderr", str(log), "-a", HELPER, "--args"]
    subprocess.run([*launch, *map(str, args)], check=True, timeout=60)
    return log.read_text(encoding="utf-8")


def x_window(pid):
    """The window's id and geometry on the X display: X, Y, WIDTH, HEIGHT."""
    ids = subprocess.run(["xdotool", "search", "--onlyvisible", "--pid", str(pid)],
                         capture_output=True, text=True, timeout=10).stdout.split()
    if not ids:
        raise RuntimeError("the tinyclient window is not on the display")
    shell = subprocess.run(["xdotool", "getwindowgeometry", "--shell", ids[-1]],
                           capture_output=True, text=True, check=True, timeout=10).stdout
    values = dict(line.split("=", 1) for line in shell.splitlines() if "=" in line)
    return ids[-1], {key: int(values[key]) for key in ("X", "Y", "WIDTH", "HEIGHT")}


def grab(name, pid):
    path = OUT / (name + ".bmp")
    path.unlink(missing_ok=True)
    if PLATFORM == "windows":
        powershell(pid, "-Action", "shot", "-Path", path)
    elif PLATFORM == "macos":
        png = OUT / (name + ".png")
        if not helper("shot", "--pid", pid, "--out", png).startswith("ok"):
            raise RuntimeError("TinyLabHelper could not read the window")
        subprocess.run(["sips", "-s", "format", "bmp", str(png), "--out", str(path)],
                       check=True, timeout=60, capture_output=True)
    else:
        _, box = x_window(pid)
        subprocess.run(["ffmpeg", "-hide_banner", "-loglevel", "error", "-y", "-f", "x11grab",
                        "-video_size", "%dx%d" % (box["WIDTH"], box["HEIGHT"]),
                        "-i", "%s+%d,%d" % (os.environ.get("DISPLAY", ":0"), box["X"], box["Y"]),
                        "-frames:v", "1", "-pix_fmt", "bgr24", str(path)],
                       check=True, timeout=60)
    return Frame(path.read_bytes())


def click(pid, frame, point):
    """A click at `point` (window points) of the window `frame` was read from."""
    x, y = frame.pixel(*point)
    if PLATFORM == "windows":
        powershell(pid, "-Action", "click", "-X", x, "-Y", y)
    elif PLATFORM == "macos":
        # The helper takes points inside the window's frame, which on a Mac includes its title bar.
        if not helper("click", "--pid", pid, "--x", point[0], "--y", point[1] + frame.top / frame.zoom).startswith("ok"):
            raise RuntimeError("TinyLabHelper could not click the window")
    else:
        window, _ = x_window(pid)
        subprocess.run(["xdotool", "mousemove", "--window", window, str(x), str(y), "click", "1"],
                       check=True, timeout=10)


def back(pid):
    """Escape, which is back on a phone."""
    if PLATFORM == "windows":
        powershell(pid, "-Action", "escape")
    elif PLATFORM == "macos":
        if not helper("key", "--pid", pid, "--combo", "escape").startswith("ok"):
            raise RuntimeError("TinyLabHelper could not press Escape")
    else:
        window, _ = x_window(pid)
        subprocess.run(["xdotool", "key", "--window", window, "Escape"], check=True, timeout=10)


class Frame:
    """An uncompressed 24 or 32 bit BMP of the window, read in window points."""

    def __init__(self, data):
        if data[:2] != b"BM":
            raise RuntimeError("the window grab is not a BMP")
        number = lambda at, size=4, signed=False: int.from_bytes(data[at:at + size], "little", signed=signed)
        self.start = number(10)
        self.width, height = number(18, signed=True), number(22, signed=True)
        bits, compression = number(28, 2), number(30)
        if bits not in (24, 32) or compression not in (0, 3):
            raise RuntimeError("a BMP of %d bits, compression %d, is not read here" % (bits, compression))
        self.size = bits // 8
        self.stride = (self.width * bits + 31) // 32 * 4
        self.height = abs(height)
        self.top_down = height < 0
        self.data = data
        self.zoom = self.width / float(WIDE)
        # Whatever is above the content (a Mac's title bar) is the height left over.
        self.top = max(0, self.height - int(round(TALL * self.zoom)))

    def pixel(self, x, y):
        return int(round(x * self.zoom)), int(round(y * self.zoom)) + self.top

    def at(self, x, y):
        px, py = self.pixel(x, y)
        if not (0 <= px < self.width and 0 <= py < self.height):
            return 0, 0, 0
        row = py if self.top_down else self.height - 1 - py
        begin = self.start + row * self.stride + px * self.size
        blue, green, red = self.data[begin:begin + 3]
        return red, green, blue

    def caption(self):
        # The client draws a 52 pt caption on Windows and client-decorated Linux.
        # On Linux locate the selected Channels tab before aiming at the header.
        if PLATFORM == "linux":
            return 52 if sum(self.at(96, 126)) > sum(self.at(96, 74)) else 0
        return 52 if PLATFORM == "windows" else 0

    def has_grabber(self):
        # The bottom sheet has a 36 x 4 pt handle centered above its title.
        # Details on the old build replaces the whole page and has no handle.
        mid = WIDE // 2
        for y in range(TALL // 2, TALL - 90):
            fill = self.at(mid, y)
            if (all(self.at(mid + dx, y) == fill for dx in (-14, -7, 7, 14))
                    and all(sum(fill) - sum(self.at(mid + dx, y)) > 45 for dx in (-21, 21))
                    and sum(fill) - sum(self.at(mid, y - 6)) > 45):
                return True
        return False

    def changed(self, other, box=LIST_BOX):
        """The share of sampled points in `box` that differ between this picture and `other`."""
        left, top, right, bottom = box
        points = moved = 0
        for y in range(top, bottom, 2):
            for x in range(left, right, 2):
                points += 1
                if max(abs(a - b) for a, b in zip(self.at(x, y), other.at(x, y))) > NOISE:
                    moved += 1
        return moved / points


# --- the run ---------------------------------------------------------------------------------

def run(data):
    env = {name: value for name, value in os.environ.items() if not name.startswith("TINYCLIENT_SESSION_")}
    env.update(TINYCLIENT_DIR=str(data), TINYCLIENT_LOG_LEVEL="info")

    def connected():
        answer = subprocess.run([str(program("tinyclient")), "--text"], cwd=data, env=env,
                                capture_output=True, text=True, encoding="utf-8", errors="replace",
                                timeout=10, creationflags=NO_WINDOW)
        return "Tiny Connected" in answer.stdout

    window = None
    with (OUT / "app.log").open("wb") as log:
        daemon = subprocess.Popen([str(program("chatd")), "--seed-demo"], cwd=data, env=env, stdout=log, stderr=log,
                                  stdin=subprocess.DEVNULL, creationflags=NO_WINDOW)
        try:
            step("The seeded demo's Tiny server is connected", until(connected, 45))
            (data / "shell.prefs").write_text("mode\tnetwork\ttiny\nappearance\tdark\n", encoding="utf-8")
            window = subprocess.Popen([str(program("tinyclient")), "--size", "%dx%d" % (WIDE, TALL)],
                                      cwd=data, env=env, stdout=log, stderr=log, stdin=subprocess.DEVNULL)
            (OUT / "app.pid").write_text(str(window.pid), encoding="utf-8")
            pid = window.pid

            # The first picture once two in a row agree: the window has settled.
            last = [None]

            def settled(name):
                def look():
                    try:
                        now = grab(name, pid)
                    except (RuntimeError, OSError, subprocess.SubprocessError):
                        return None
                    before, last[0] = last[0], now
                    return now if before is not None and now.changed(before) < SAME else None
                last[0] = None
                return until(look, 30, 0.5)

            listed = settled("00-list")
            step("The server channel list settles", bool(listed), "00-list.bmp")
            top = listed.caption()
            more = (WIDE - 26, top + 24)
            click(pid, listed, (136, top + 177))
            channel = settled("01-channel")
            step("The phone-sized channel settles", bool(channel) and channel.changed(listed) > 0.05, "01-channel.bmp")
            click(pid, channel, more)
            sheet = settled("02-more")
            step("More opens a sheet over the channel", bool(sheet) and
                 sheet.has_grabber() and not channel.has_grabber(), "02-more.bmp")
            click(pid, sheet, (WIDE // 2, 112))
            closed = settled("03-dismissed")
            step("Tapping the scrim returns to the conversation", bool(closed) and
                 closed.changed(channel) < SAME, "03-dismissed.bmp")
            click(pid, closed, more)
            reopened = settled("04-reopened")
            step("The same sheet opens again", bool(reopened) and reopened.changed(sheet) < SAME, "04-reopened.bmp")
            back(pid)
            again = settled("05-back")
            step("Back dismisses More without leaving the channel", bool(again) and
                 again.changed(channel) < SAME, "05-back.bmp")
            step("The window stays open", window.poll() is None)
        finally:
            stop(window)
            stop(daemon)
            logs = data / "logs"
            if logs.is_dir():
                shutil.copytree(logs, OUT / "logs", dirs_exist_ok=True)


def main():
    OUT.mkdir(parents=True, exist_ok=True)
    (OUT / "steps.jsonl").write_text("", encoding="utf-8")
    for name in ("chatd", "tinyclient"):
        if not program(name).is_file():
            raise RuntimeError(name + " is missing from E2E_APP_DIR")
    if PLATFORM == "macos" and not HELPER:
        raise RuntimeError("TinyLabHelper is needed to read the window on macOS (E2E_HELPER)")
    with tempfile.TemporaryDirectory(prefix="tpc-", dir="/tmp" if PLATFORM == "macos" else None) as directory:
        run(Path(directory))


if __name__ == "__main__":
    try:
        main()
    except (RuntimeError, OSError, subprocess.SubprocessError) as error:
        print(error, file=sys.stderr)
        sys.exit(1)
