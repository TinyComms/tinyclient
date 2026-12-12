#!/usr/bin/env python3
"""A Tiny server in a phone-sized window opens on its channel list; a row pushes a page over it.

Starts the real chatd with the seeded demo (its Tiny server "Night Shift": text and voice channels
with people seated in them) and the real window at 400x800 points, under `layout::PHONE`, so the
window takes its phone layout. `shell.prefs` leaves it on the Tiny server, dark.

1. **The server opens on its list, not its Home.** The Home page logs what its Activity shows
   the first time it draws (`tiny home: ... activity shows`). Before the change a phone drew the
   Home where the sidebar goes, so that line is in the log as the window opens; now it is not.
2. **"Server home" is the list's first row, and tapping it pushes the Home.** A click on that row
   makes the Home draw (the line appears) and the window's picture changes.
3. **Back returns to the same list.** Escape is back on a phone: the picture is the list's again.
4. **Tapping a voice channel pushes its page**, and back returns to the list again.

The window is read and driven in its own pixels: on Windows through `window.ps1` (PrintWindow of
the client area, clicks and Escape posted as window messages, so nothing at the desk moves);
Linux through ffmpeg x11grab and xdotool; macOS through TinyLabHelper (`E2E_HELPER`).

Env from the lab: E2E_OUT, E2E_T0, E2E_APP_DIR, and on macOS E2E_HELPER.
"""

import json
import os
from pathlib import Path
import re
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
# Logged by the Tiny server's Home the first time its Activity list draws.
HOME_DRAWN = re.compile(rb"tiny home: \S+ activity shows")
# Rows of the seeded list, in window points: "Server home" is the first row under the server's
# header; "Music room" is the second voice channel (one person seated, a Join pill).
SERVER_HOME_ROW = (150, 78)
MUSIC_ROOM_ROW = (150, 454)
# The sidebar's area right of the rail, above the account bar: what a pushed page replaces.
LIST_BOX = (80, 60, 392, 740)
# A sampled point counts as changed when a channel moves more than this.
NOISE = 24
# At most this share of the list may differ for "the same list" (a ring or a badge redrawn),
# at least this share for "another page". The list back again measured 0%; a pushed Home or voice
# page 16-19% (most of a dark window is the same near-black either way).
SAME, OTHER = 0.03, 0.06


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

    def home_drawn():
        return any(HOME_DRAWN.search(path.read_bytes()) for path in (data / "logs").glob("tinyclient.log*"))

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

            # 1. The server opens on its channel list. Before the change the Home took the
            #    sidebar's place, so it had drawn by now.
            listed = settled("01-list")
            step("A %dx%d window opens on the Tiny server and settles" % (WIDE, TALL), bool(listed), "01-list.bmp")
            step("It shows the server's channel list, not its Home (the Home has not drawn)", not home_drawn(),
                 "01-list.bmp")

            # 2. "Server home" is the list's first row: tapping it pushes the Home.
            click(pid, listed, SERVER_HOME_ROW)
            step("Tapping the list's Server home row draws the server's Home", bool(until(home_drawn, 15)))
            home = settled("02-home")
            share = home.changed(listed) if home else 0
            step("The Home is pushed over the list (%.0f%% of it changed)" % (share * 100), share > OTHER, "02-home.bmp")

            # 3. Back returns to the same list.
            back(pid)
            again = until(lambda: (lambda f: f.changed(listed) < SAME and f)(grab("03-back", pid)), 15, 0.5)
            step("Back returns to the channel list", bool(again), "03-back.bmp")

            # 4. A voice channel pushes its page; back returns to the list again.
            click(pid, listed, MUSIC_ROOM_ROW)
            page = until(lambda: (lambda f: f.changed(listed) > OTHER and f)(grab("04-voice", pid)), 15, 0.5)
            step("Tapping the Music room voice channel pushes its page over the list", bool(page), "04-voice.bmp")
            back(pid)
            again = until(lambda: (lambda f: f.changed(listed) < SAME and f)(grab("05-back", pid)), 15, 0.5)
            step("Back from the voice channel returns to the channel list", bool(again), "05-back.bmp")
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
    if PLATFORM == "windows":
        # A scratch profile under E2E_OUT; chatd's pipe is named, so the path's length is free.
        data = OUT / "data"
        shutil.rmtree(data, ignore_errors=True)
        data.mkdir()
        run(data)
        return
    # A short path: chatd's socket lives in the profile, and a socket path has a length limit.
    with tempfile.TemporaryDirectory(prefix="tpc-") as directory:
        run(Path(directory))


if __name__ == "__main__":
    try:
        main()
    except (RuntimeError, OSError, subprocess.SubprocessError) as error:
        print(error, file=sys.stderr)
        sys.exit(1)
