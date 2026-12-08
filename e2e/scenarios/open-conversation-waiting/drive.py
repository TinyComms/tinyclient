#!/usr/bin/env python3
"""The real window: a conversation whose page is on its way shows the waiting mark.

Everything chatd serves here is invented and scripted (crates/chatd/src/adapters/telegram/
fake.rs); the window reads it through the real chatd, as a person's would.

Three pictures of the same window say it:

1. **A loaded conversation has no mark.** Field Notes (9001) is posted by the scripted wire at
   sign-on and stored before the window opens, so chatd answers its page at once. The strip is
   read from its own frame alone: the window's canvas never gets ink below `PALE` there, and
   the strip has no message row in its left part.
2. **A conversation waiting on its page does.** A group that is not part of the dialogs seed
   ("Weather desk", 9006) has no page on this device: opening it sends `GetHistory`, and the
   script holds the answer at the wire (`TINYCLIENT_TELEGRAM_HOLD`, let go by `dialogs-go`).
   While that hold lasts, the same strip of the same window gains the ink of the mark, and it
   does not come back once `dialogs-go` lands the page: the strip has ink only while the page
   is held, and not after.

So a build that draws no mark fails at step 2; one that never takes it away fails at step 3.

What it does not prove: the 400 ms delay and the 600 ms hold themselves (the timing rules'
`#[test]`s in `conversation/busy.rs`), Reduce Motion (a still window cannot tell a still arc
from a turning one), the file-wait half of the same mark (a hold of a `Fetch`, its own
scenario), and any other network.

The pixels: Windows reads the largest window of the app's process via `scripts/e2e/
win-window.ps1 -Action shot` (PrintWindow, so a covered window is read too); Linux grabs the
window's size on the X display; macOS films the window alone through TinyLabHelper
(`E2E_HELPER`), which the lab's Mac grants Screen Recording to and never to sshd.

Env from the lab: E2E_OUT, E2E_T0, E2E_APP_DIR, and on macOS E2E_HELPER.
"""

import json
import os
from pathlib import Path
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
ROOT = Path(__file__).resolve().parents[3]
WIN_WINDOW = ROOT / "scripts" / "e2e" / "win-window.ps1"

# The window this driver opens, in points (`--size`).
SIZE = "1120x720"
WIDE, TALL = 1120, 720

# The strip the mark sits in, in window points: under the message list and above the composer
# card. The conversation starts at the rail (72) plus the sidebar (about 300); its rows draw
# from PANE_PAD (16) in. The last 60 pt of the pane, 60 to 16 from its bottom, hold the strip
# and none of the last message's rows (they wrap above it), and the mark's 24 pt arc is the one
# thing drawn at 16 from the conversation's left in that band. `PALE` is what separates it from
# the canvas, whose brightest channel never falls this low.
PALE = 140
LEAST = 20


def plain():
    return {name: value for name, value in os.environ.items() if not name.startswith("TINYCLIENT_SESSION_")}


def app_folder():
    return APP / "Contents" / "MacOS" if PLATFORM == "macos" and APP.suffix == ".app" else APP


def program(name):
    return app_folder() / (name + (".exe" if PLATFORM == "windows" else ""))


def step(words, ok, shot=None):
    print(("[ok] " if ok else "[FAILED] ") + words, flush=True)
    line = {"t": round(time.time() - T0, 2), "step": words, "ok": bool(ok)}
    if shot:
        line["shot"] = shot
    with (OUT / "steps.jsonl").open("a", encoding="utf-8") as steps:
        steps.write(json.dumps(line) + "\n")
    if not ok:
        raise RuntimeError(words)


def until(look, seconds=20, every=0.25):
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


# --- the window's pixels ---------------------------------------------------------------------

def helper(*args):
    log = OUT / "helper-output.txt"
    log.unlink(missing_ok=True)
    launch = ["open", "-W", "-n", "--stdout", str(log), "--stderr", str(log), "-a", HELPER, "--args"]
    subprocess.run([*launch, *map(str, args)], check=True, timeout=60)
    return log.read_text(encoding="utf-8")


def window_id(pid):
    for line in helper("windows", "--pid", pid).splitlines():
        line = line.strip()
        if line.startswith("{"):
            return json.loads(line)["id"]
    raise RuntimeError("the tinyclient window is not on screen")


def grab(name, pid):
    path = OUT / (name + ".bmp")
    path.unlink(missing_ok=True)
    if PLATFORM == "windows":
        subprocess.run(["powershell.exe", "-NoProfile", "-ExecutionPolicy", "Bypass", "-File", str(WIN_WINDOW),
                        "-ProcessId", str(pid), "-Action", "shot", "-Path", str(path)],
                       check=True, timeout=60, capture_output=True, creationflags=NO_WINDOW)
    elif PLATFORM == "macos":
        subprocess.run(["screencapture", "-x", "-o", "-l", str(window_id(pid)), "-t", "bmp", str(path)],
                       check=True, timeout=60)
    else:
        subprocess.run(["ffmpeg", "-hide_banner", "-loglevel", "error", "-y", "-f", "x11grab",
                        "-video_size", "%dx%d" % (WIDE, TALL),
                        "-i", os.environ.get("DISPLAY", ":0"), "-frames:v", "1", str(path)],
                       check=True, timeout=60)
    return path


class Frame:
    """An uncompressed 24 or 32 bit BMP in window points: `at(x, y)` from the top left."""

    def __init__(self, data):
        if data[:2] != b"BM":
            raise RuntimeError("the window grab is not a BMP")
        number = lambda at, size=4, signed=False: int.from_bytes(data[at:at + size], "little", signed=signed)
        start = number(10)
        self.width, height = number(18, signed=True), number(22, signed=True)
        bits, compression = number(28, 2), number(30)
        if bits not in (24, 32) or compression not in (0, 3):
            raise RuntimeError("a BMP of %d bits, compression %d, is not read here" % (bits, compression))
        masks = (0xFF0000, 0xFF00, 0xFF)
        if compression == 3:
            masks = tuple(number(14 + 40 + 4 * i) for i in range(3))
        if any(mask not in (0xFF, 0xFF00, 0xFF0000, 0xFF000000) for mask in masks):
            raise RuntimeError("BMP channel masks %r are not whole bytes" % (masks,))
        self.channels = tuple((0xFF, 0xFF00, 0xFF0000, 0xFF000000).index(mask) for mask in masks)
        self.size = bits // 8
        self.stride = (self.width * bits + 31) // 32 * 4
        self.height = abs(height)
        self.top_down = height < 0
        self.data, self.start = data, start
        self.zoom = self.width / float(WIDE)

    def at(self, x, y):
        px, py = int(round(x * self.zoom)), int(round(y * self.zoom))
        if not (0 <= px < self.width and 0 <= py < self.height):
            return 255, 255, 255
        row = py if self.top_down else self.height - 1 - py
        begin = self.start + row * self.stride + px * self.size
        r, g, b = self.channels
        return self.data[begin + r], self.data[begin + g], self.data[begin + b]

    def ink(self, box):
        """Pixels in the box whose brightest channel is below `PALE`."""
        left, top, right, bottom = box
        found = 0
        y = top
        while y < bottom:
            x = left
            while x < right:
                if max(self.at(x, y)) < PALE:
                    found += 1
                x += 0.5
            y += 0.5
        return found


# --- the run ---------------------------------------------------------------------------------

def steer(data, line):
    with (data / "telegram.ctl").open("a", encoding="utf-8") as control:
        control.write(line + "\n")


def calls(data):
    path = data / "telegram.calls"
    return path.read_text(encoding="utf-8") if path.exists() else ""


def open_window(data, env, log, key, name):
    window = subprocess.Popen([str(program("tinyclient")), "--open=" + json.dumps(key), "--size", SIZE],
                              cwd=data, env=env, stdout=log, stderr=log)
    (OUT / (name + ".pid")).write_text(str(window.pid), encoding="utf-8")
    return window


def mark_box(frame):
    """The mark's box: the left of the strip, 24 pt tall, its bottom 12 pt off the pane's."""
    del frame
    return (102 + 16, TALL - 22 - 24, 102 + 16 + 64, TALL - 22)


def run(data):
    env = plain()
    env.update(TINYCLIENT_DIR=str(data), TINYCLIENT_TELEGRAM_FAKE="60", TINYCLIENT_TELEGRAM_T0=str(int(time.time())),
               TINYCLIENT_SESSION_TELEGRAM='{"user":7001,"name":"Mira Kessler","home":2,"dcs":[]}',
               TINYCLIENT_TELEGRAM_HOLD="1", TINYCLIENT_LOG_LEVEL="info")
    windows = []
    with (OUT / "app.log").open("wb") as log:
        daemon = subprocess.Popen([str(program("chatd"))], cwd=data, env=env, stdout=log, stderr=log,
                                  creationflags=NO_WINDOW)
        try:
            def connected():
                answer = subprocess.run([str(program("tinyclient")), "--text"], cwd=data, env=env,
                                        capture_output=True, text=True, timeout=8, creationflags=NO_WINDOW)
                return "Telegram Connected" in answer.stdout

            step("The invented Telegram account is connected", until(connected))

            # 1. A conversation whose page is stored: Field Notes was posted by the wire at
            #    sign-on and is read from the store. There is no wait and no mark.
            loaded = open_window(data, env, log, {"network": "telegram", "account": "7001", "id": "c9001"}, "loaded")
            windows.append(loaded)
            time.sleep(3)
            quiet = Frame(grab("01-loaded", loaded.pid).read_bytes())
            box = mark_box(quiet)
            quiet_ink = quiet.ink(box)
            step("A conversation whose page is already stored shows no mark (%d px)" % quiet_ink,
                 quiet_ink <= 2, "01-loaded.bmp")
            stop(windows.pop())

            # 2. Weather desk is not in the dialogs seed: opening it asks for its history, and
            #    the wire holds that answer.
            held = open_window(data, env, log, {"network": "telegram", "account": "7001", "id": "c9006"}, "held")
            windows.append(held)
            step("Opening Weather desk asks Telegram for its history, and the wire holds the page",
                 until(lambda: "GetHistory c9006" in calls(data), 40))
            waiting = until(lambda: (lambda f: f.ink(box) > LEAST and f)(Frame(grab("02-waiting", held.pid).read_bytes())), 10, 0.25)
            step("The mark comes up while the page is on its way", bool(waiting), "02-waiting.bmp")

            # 3. Let the page through: the mark goes.
            steer(data, "dialogs-go")
            landed = until(lambda: (lambda f: f.ink(box) <= 2 and f)(Frame(grab("03-landed", held.pid).read_bytes())), 30, 0.5)
            step("The page lands and the mark goes", bool(landed), "03-landed.bmp")
            stop(windows.pop())
        finally:
            stop(daemon)
            for window in windows:
                stop(window)


if __name__ == "__main__":
    OUT.mkdir(parents=True, exist_ok=True)
    (OUT / "steps.jsonl").write_text("", encoding="utf-8")
    for name in ("chatd", "tinyclient"):
        if not program(name).is_file():
            raise RuntimeError(name + " is missing from E2E_APP_DIR")
    if PLATFORM == "macos" and not HELPER:
        raise RuntimeError("TinyLabHelper is needed to read the window on macOS (E2E_HELPER)")
    with tempfile.TemporaryDirectory(prefix="open-conversation-waiting-", dir="/tmp") as directory:
        run(Path(directory))
