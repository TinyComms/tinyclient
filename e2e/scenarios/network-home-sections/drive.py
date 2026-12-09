#!/usr/bin/env python3
"""Drive the real desktop app to fold and reorder Discord home sections.

The lab supplies a desktop build and records the display. chatd seeds invented demo data in a
scratch profile; PyAutoGUI sends mouse input and Tesseract checks the visible result.
"""

import csv
import io
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time

from PIL import Image, ImageChops

OUT = Path(os.environ["E2E_OUT"]).resolve()
APP = Path(os.environ["E2E_APP_DIR"]).resolve()
T0 = float(os.environ.get("E2E_T0") or time.time())
WINDOWS = sys.platform == "win32"
MAC = sys.platform == "darwin"
NO_WINDOW = 0x08000000 if WINDOWS else 0

# On macOS, use TinyLabHelper or screencapture -l to grab only the app window.
# The lab provides E2E_HELPER (TinyLabHelper.app) on macOS.
HELPER = Path(os.environ["E2E_HELPER"]) if MAC and "E2E_HELPER" in os.environ else None


def binary(name: str) -> Path:
    folder = APP / "Contents" / "MacOS" if MAC and APP.suffix == ".app" else APP
    return folder / (name + (".exe" if WINDOWS else ""))


# --- screen pixels -----------------------------------------------------------------------------

GRAB_WINDOWS = r"""
Add-Type -Namespace Tiny -Name Dpi -MemberDefinition '[DllImport("user32.dll")] public static extern bool SetProcessDPIAware();'
[Tiny.Dpi]::SetProcessDPIAware() | Out-Null
Add-Type -AssemblyName System.Drawing, System.Windows.Forms
$b = [System.Windows.Forms.SystemInformation]::VirtualScreen
$bmp = New-Object System.Drawing.Bitmap $b.Width, $b.Height, ([System.Drawing.Imaging.PixelFormat]::Format24bppRgb)
$g = [System.Drawing.Graphics]::FromImage($bmp)
$g.CopyFromScreen($b.Left, $b.Top, 0, 0, $bmp.Size)
$bmp.Save($env:E2E_SHOT, [System.Drawing.Imaging.ImageFormat]::Bmp)
"""

# The largest ordinary on-screen window of a process, by its number. Needs no grant.
WINDOW_OF_MAC = """
ObjC.import('CoreGraphics');
function run(argv) {
  const pid = parseInt(argv[0], 10);
  const list = ObjC.castRefToObject($.CGWindowListCopyWindowInfo(1, 0));
  let best = '', area = 0;
  for (let i = 0; i < list.count; i++) {
    const w = list.objectAtIndex(i);
    if (w.objectForKey('kCGWindowOwnerPID').intValue !== pid || w.objectForKey('kCGWindowLayer').intValue !== 0) continue;
    const b = w.objectForKey('kCGWindowBounds');
    const a = b.objectForKey('Width').doubleValue * b.objectForKey('Height').doubleValue;
    if (a > area) { area = a; best = String(w.objectForKey('kCGWindowNumber').intValue); }
  }
  return best;
}
"""


def grab_window(name: str, pid: int) -> Path:
    """Capture the window of `pid` as an uncompressed BMP."""
    path = OUT / (name + ".bmp")
    path.unlink(missing_ok=True)
    if WINDOWS:
        subprocess.run(
            ["powershell.exe", "-NoProfile", "-ExecutionPolicy", "Bypass", "-Command", GRAB_WINDOWS],
            env=dict(os.environ, E2E_SHOT=str(path)),
            check=True,
            timeout=30,
            creationflags=NO_WINDOW,
            capture_output=True,
        )
    elif MAC:
        found = subprocess.run(
            ["osascript", "-l", "JavaScript", "-e", WINDOW_OF_MAC, str(pid)],
            capture_output=True,
            text=True,
            timeout=30,
        )
        window = found.stdout.strip()
        if not window.isdigit():
            raise RuntimeError("the tinyclient window is not on screen")
        subprocess.run(
            ["screencapture", "-x", "-o", "-l", window, "-t", "bmp", str(path)],
            check=True,
            timeout=30,
        )
    else:
        subprocess.run(
            ["ffmpeg", "-hide_banner", "-loglevel", "error", "-y", "-f", "x11grab",
             "-i", os.environ.get("DISPLAY", ":0"), "-frames:v", "1", str(path)],
            check=True,
            timeout=30,
        )
    return path


class Frame:
    """An uncompressed 24 or 32 bit BMP: `rgb(x, y)` from the top left."""

    def __init__(self, data: bytes):
        self.data = data
        # BMP header: 14 bytes file header + 40/108/124 bytes info header
        # We only handle the common 40-byte BITMAPINFOHEADER (BI_RGB, 24 or 32 bpp).
        if len(data) < 54 or data[:2] != b"BM":
            raise ValueError("not a BMP")
        self.width = int.from_bytes(data[18:22], "little", signed=True)
        self.height = int.from_bytes(data[22:26], "little", signed=True)
        self.bpp = int.from_bytes(data[28:30], "little")
        if self.bpp not in (24, 32):
            raise ValueError(f"unsupported bpp {self.bpp}")
        self.row_stride = ((self.width * self.bpp + 31) // 32) * 4
        self.start = int.from_bytes(data[10:14], "little")
        # BMP rows are bottom-up; flip to top-down for easier indexing.
        self.rows = []
        for y in range(self.height):
            row_start = self.start + (self.height - 1 - y) * self.row_stride
            row_end = row_start + self.width * (self.bpp // 8)
            self.rows.append(data[row_start:row_end])

    def rgb(self, x: int, y: int) -> tuple[int, int, int]:
        if not (0 <= x < self.width and 0 <= y < self.height):
            return (0, 0, 0)
        row = self.rows[y]
        px = x * (self.bpp // 8)
        b, g, r = row[px], row[px + 1], row[px + 2]
        return (r, g, b)


def warm(r: int, g: int, b: int) -> bool:
    return r >= 120 and r - b >= 80 and r - g >= 40 and g - b >= 10


def blue(r: int, g: int, b: int) -> bool:
    return b >= 110 and b - r >= 70 and b - g >= 30


def dark(r: int, g: int, b: int) -> bool:
    return max(r, g, b) < 90


def grab_and_ocr(name: str, pid: int) -> tuple[Path, dict]:
    """Grab window, run tesseract, return (path, lines_dict)."""
    path = grab_window(name, pid)
    with open(path, "rb") as f:
        img_data = f.read()
    frame = Frame(img_data)
    # Save a PNG for tesseract (it reads PNG fine).
    png_path = path.with_suffix(".png")
    Image.frombytes("RGB", (frame.width, frame.height), bytes().join(
        bytes([r, g, b]) for y in range(frame.height) for x in range(frame.width) for r, g, b in [frame.rgb(x, y)]
    )).save(png_path)
    text = subprocess.run(
        ["tesseract", str(png_path), "stdout", "tsv"],
        check=True,
        capture_output=True,
        text=True,
        encoding="utf-8",
    ).stdout
    lines = {}
    for word in csv.DictReader(io.StringIO(text), delimiter="\t"):
        value = word["text"].strip(" .,·…:").lower()
        if not value:
            continue
        key = (word["block_num"], word["par_num"], word["line_num"])
        # Coordinates are already in image pixels (from the BMP).
        x = int(word["left"]) + int(word["width"]) // 2
        y = int(word["top"]) + int(word["height"]) // 2
        lines.setdefault(key, []).append((value, x, y))
    return path, lines


def locate(lines: dict, phrase: str) -> tuple[int, int] | None:
    wanted = phrase.lower().split()
    for line in lines.values():
        for index in range(len(line) - len(wanted) + 1):
            run = line[index:index + len(wanted)]
            if [word[0] for word in run] == wanted:
                return (round(sum(word[1] for word in run) / len(run)), round(sum(word[2] for word in run) / len(run)))
    return None


def step(name: str, ok: bool, shot: Path | None = None) -> None:
    with (OUT / "steps.jsonl").open("a", encoding="utf-8") as handle:
        handle.write(json.dumps({"t": round(time.time() - T0, 2), "step": name, "ok": bool(ok), "shot": str(shot) if shot else ""}) + "\n")
    print(("[ok] " if ok else "[FAILED] ") + name, flush=True)
    if not ok:
        raise RuntimeError(name)


def wait_for(name: str, phrase: str, pid: int, present: bool = True, timeout: float = 12) -> dict:
    deadline = time.monotonic() + timeout
    while True:
        shot, lines = grab_and_ocr(name, pid)
        found = locate(lines, phrase) is not None
        if found == present or time.monotonic() >= deadline:
            step(name, found == present, shot)
            return lines
        time.sleep(0.35)


def click_point(name: str, x: int, y: int, pid: int) -> None:
    if MAC and HELPER:
        subprocess.run([str(HELPER / "Contents" / "MacOS" / "TinyLabHelper"), "click", "--pid", str(pid), "--x", str(x), "--y", str(y)], check=True, timeout=10)
    elif WINDOWS:
        import pyautogui
        pyautogui.click(x, y)
    else:
        # Linux: use xdotool
        subprocess.run(["xdotool", "mousemove", str(x), str(y), "click", "1"], check=True, timeout=10)
    time.sleep(0.8)


def drag_point(name: str, src_x: int, src_y: int, dst_x: int, dst_y: int, pid: int) -> None:
    if MAC and HELPER:
        subprocess.run([str(HELPER / "Contents" / "MacOS" / "TinyLabHelper"), "drag", "--pid", str(pid), "--sx", str(src_x), "--sy", str(src_y), "--dx", str(dst_x), "--dy", str(dst_y)], check=True, timeout=15)
    elif WINDOWS:
        import pyautogui
        pyautogui.moveTo(src_x, src_y)
        pyautogui.mouseDown()
        time.sleep(0.6)
        pyautogui.moveTo(dst_x, dst_y, duration=0.8)
        time.sleep(0.4)
        pyautogui.mouseUp()
    else:
        # Linux: use xdotool
        subprocess.run(["xdotool", "mousemove", str(src_x), str(src_y), "mousedown", "1"], check=True, timeout=10)
        time.sleep(0.6)
        subprocess.run(["xdotool", "mousemove", str(dst_x), str(dst_y)], check=True, timeout=10)
        time.sleep(0.4)
        subprocess.run(["xdotool", "mouseup", "1"], check=True, timeout=10)
    time.sleep(1.2)


def send_keys(name: str, keys: str, pid: int) -> None:
    """Send key combination. On macOS use TinyLabHelper; elsewhere pyautogui/xdotool."""
    if MAC and HELPER:
        # keys format: "cmd-3", "ctrl-a", etc.
        subprocess.run([str(HELPER / "Contents" / "MacOS" / "TinyLabHelper"), "key", "--pid", str(pid), "--combo", keys], check=True, timeout=10)
    elif WINDOWS:
        import pyautogui
        # Convert "ctrl-3" to ("ctrl", "3")
        parts = keys.split("-")
        pyautogui.hotkey(*parts)
    else:
        # Linux: use xdotool
        parts = keys.split("-")
        subprocess.run(["xdotool", "key", "+".join(parts)], check=True, timeout=10)
    time.sleep(0.8)


def screen_diff_before_after(name: str, phrase: str, pid: int) -> dict:
    """Click a section header and verify the content below changes (fold/unfold)."""
    before_shot, before_lines = grab_and_ocr(name + "-before", pid)
    point = locate(before_lines, phrase)
    step(name + " header is visible", point is not None, before_shot)
    if point is None:
        raise RuntimeError("could not locate " + phrase)

    # Click the header
    click_point(name + "-click", point[0], point[1], pid)

    after_shot, after_lines = grab_and_ocr(name + "-after", pid)

    # Compare a region around the click point (in image pixels).
    with Image.open(before_shot) as original, Image.open(after_shot) as changed:
        # The click point is in image pixels already.
        y = point[1]
        box = (0, max(0, y - 16), min(500, original.width), min(original.height, y + 16))
        visually_changed = ImageChops.difference(original.crop(box), changed.crop(box)).getbbox() is not None
    step(name + " toggles the section", visually_changed, after_shot)
    return after_lines


def main() -> None:
    OUT.mkdir(parents=True, exist_ok=True)
    (OUT / "steps.jsonl").write_text("", encoding="utf-8")

    for name in ("chatd", "tinyclient"):
        if not binary(name).is_file():
            raise RuntimeError(name + " is missing from E2E_APP_DIR")

    with tempfile.TemporaryDirectory(prefix="network-home-sections-") as data:
        env = dict(os.environ, TINYCLIENT_DIR=data, TINYCLIENT_LOG_LEVEL="info")
        with (OUT / "chatd.log").open("w", encoding="utf-8") as log:
            chatd = subprocess.Popen(
                [str(binary("chatd")), "--seed-demo=live"],
                cwd=data,
                env=env,
                stdout=log,
                stderr=subprocess.STDOUT,
                creationflags=NO_WINDOW,
            )
            app = None
            try:
                time.sleep(2)
                with (OUT / "tinyclient.log").open("w", encoding="utf-8") as log:
                    app = subprocess.Popen(
                        [str(binary("tinyclient"))],
                        cwd=data,
                        env=env,
                        stdout=log,
                        stderr=subprocess.STDOUT,
                        creationflags=NO_WINDOW,
                    )
                    # Write app.pid for the lab recorder
                    (OUT / "app.pid").write_text(str(app.pid))
                    time.sleep(3)

                    # Open Discord home: Cmd-3 on macOS, Ctrl-3 on Windows/Linux
                    send_keys("open-discord-home", "cmd-3" if MAC else "ctrl-3", app.pid)

                    deadline = time.monotonic() + 60
                    initial = None
                    while time.monotonic() < deadline and app.poll() is None:
                        shot, lines = grab_and_ocr("01-discord-home", app.pid)
                        voice = locate(lines, "In voice")
                        servers = locate(lines, "Servers")
                        dms = locate(lines, "Direct messages")
                        if voice and servers and dms:
                            initial = (shot, lines, voice, servers, dms)
                            break
                        time.sleep(0.5)
                    step(
                        "Discord home shows In voice, Servers, then Direct messages",
                        initial is not None and initial[2][1] < initial[3][1] < initial[4][1],
                        initial[0] if initial else shot,
                    )
                    if initial is None:
                        raise RuntimeError("Discord home sections did not appear")

                    # Fold and reopen "In voice"
                    screen_diff_before_after("02-fold-in-voice", "In voice", app.pid)
                    screen_diff_before_after("03-reopen-in-voice", "In voice", app.pid)

                    # Fold "Direct messages"
                    lines = screen_diff_before_after("04-fold-direct-messages", "Direct messages", app.pid)
                    wait_for("05-direct-messages-folded", "Ines Marchetti", app.pid, present=False)
                    wait_for("06-servers-remain-visible", "Moss & Lichen", app.pid, present=True)

                    # Reopen "Direct messages"
                    screen_diff_before_after("07-reopen-direct-messages", "Direct messages", app.pid)
                    lines = wait_for("08-direct-messages-reopened", "Ines Marchetti", app.pid, present=True)

                    # Reorder: drag "Direct messages" onto "Servers"
                    source = locate(lines, "Direct messages")
                    target = locate(lines, "Servers")
                    step(
                        "both section headers are visible for reordering",
                        source is not None and target is not None,
                        grab_and_ocr("09-before-reorder", app.pid)[0],
                    )
                    drag_point("10-reordered-dms", source[0], source[1], target[0], target[1], app.pid)
                    shot, lines = grab_and_ocr("10-reordered-dms", app.pid)
                    servers = locate(lines, "Servers")
                    dms = locate(lines, "Direct messages")
                    step(
                        "Direct messages now appears above Servers",
                        servers is not None and dms is not None and dms[1] < servers[1],
                        shot,
                    )

                    # Reorder: drag "In voice" onto "Direct messages"
                    source = locate(lines, "In voice")
                    target = locate(lines, "Direct messages")
                    step(
                        "In voice and Direct messages are visible for reordering",
                        source is not None and target is not None,
                        grab_and_ocr("11-before-reorder-voice", app.pid)[0],
                    )
                    drag_point("12-reordered-voice", source[0], source[1], target[0], target[1], app.pid)
                    shot, lines = grab_and_ocr("12-reordered-voice", app.pid)
                    dms = locate(lines, "Direct messages")
                    voice = locate(lines, "In voice")
                    servers = locate(lines, "Servers")
                    step(
                        "In voice now appears between Direct messages and Servers",
                        dms is not None and voice is not None and servers is not None
                        and dms[1] < voice[1] < servers[1],
                        shot,
                    )

                    # Fold "Servers"
                    screen_diff_before_after("13-fold-servers", "Servers", app.pid)
                    wait_for("14-servers-folded", "Moss & Lichen", app.pid, present=False)
                    wait_for("15-direct-messages-remain-visible", "Ines Marchetti", app.pid, present=True)

            finally:
                if app is not None and app.poll() is None:
                    app.terminate()
                    try:
                        app.wait(timeout=8)
                    except subprocess.TimeoutExpired:
                        app.kill()
                        app.wait(timeout=5)
                if chatd.poll() is None:
                    chatd.terminate()
                    try:
                        chatd.wait(timeout=5)
                    except subprocess.TimeoutExpired:
                        chatd.kill()
                        chatd.wait(timeout=5)


if __name__ == "__main__":
    main()
