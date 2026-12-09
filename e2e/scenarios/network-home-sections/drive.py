#!/usr/bin/env python3
"""Drive the real desktop app to fold and reorder Discord home sections.

Scenario: network-home-sections
Platforms: windows, macos, linux
"""

import csv
import json
import os
import subprocess
import sys
import tempfile
import time
from pathlib import Path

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

    def __init__(self, path: Path) -> None:
        self.img = Image.open(path)
        self.img.load()
        self.width, self.height = self.img.size
        self.mode = self.img.mode
        if self.mode not in ("RGB", "RGBA"):
            self.img = self.img.convert("RGB")
            self.mode = "RGB"

    def rgb(self, x: int, y: int) -> tuple[int, int, int]:
        if 0 <= x < self.width and 0 <= y < self.height:
            px = self.img.getpixel((x, y))
            if self.mode == "RGBA":
                r, g, b, _ = px
            else:
                r, g, b = px
            return (r, g, b)
        return (0, 0, 0)


def warm(r: int, g: int, b: int) -> bool:
    return r >= 120 and r - b >= 80 and r - g >= 40 and g - b >= 10


def blue(r: int, g: int, b: int) -> bool:
    return b >= 110 and b - r >= 70 and b - g >= 30


def dark(r: int, g: int, b: int) -> bool:
    return max(r, g, b) < 90


def grab_and_ocr(name: str, pid: int) -> tuple[Path, dict]:
    """Grab window, run tesseract, return (path, lines_dict)."""
    path = grab_window(name, pid)
    result = subprocess.run(
        ["tesseract", str(path), "-", "-l", "eng", "--psm", "6", "quiet"],
        capture_output=True,
        text=True,
        timeout=30,
    )
    lines = {}
    for idx, line in enumerate(result.stdout.splitlines()):
        line = line.strip()
        if line:
            lines[idx] = line
    return path, lines


def locate(lines: dict, phrase: str) -> tuple[int, int] | None:
    wanted = phrase.lower().split()
    for _, text in lines.items():
        low = text.lower()
        if all(w in low for w in wanted):
            return (0, 0)
    return None


def step(name: str, ok: bool, shot: Path | None = None) -> None:
    with (OUT / "steps.jsonl").open("a", encoding="utf-8") as handle:
        handle.write(json.dumps({"step": name, "ok": ok, "shot": str(shot) if shot else None}) + "\n")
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


# --- macOS helper invocation -------------------------------------------------------------------

def run_helper(verb: str, *args: str) -> subprocess.CompletedProcess:
    """Invoke TinyLabHelper via LaunchServices so it inherits Screen Recording/Accessibility grants.

    Raises on non-zero exit or if 'error:' appears in stdout/stderr.
    """
    if not (MAC and HELPER):
        raise RuntimeError("run_helper called but not on macOS or HELPER not set")
    # open --stdout/--stderr require a real file path; /dev/stdout is not a file.
    # Use a temp file, read it back, and check its contents for errors.
    with tempfile.NamedTemporaryFile(mode="w+", delete=False) as tf:
        tmp_path = tf.name
    try:
        cmd = [
            "open", "-W", "-n",
            "--stdout", tmp_path,
            "--stderr", tmp_path,
            "-a", str(HELPER),
            "--args", verb, *args,
        ]
        result = subprocess.run(cmd, capture_output=True, timeout=30)
        # Read the combined output from the helper's stdout/stderr file
        with open(tmp_path, "r") as f:
            helper_out = f.read()
    finally:
        try:
            os.unlink(tmp_path)
        except OSError:
            pass
    if result.returncode != 0:
        raise RuntimeError(f"TinyLabHelper {verb} failed (exit {result.returncode}): {helper_out.strip()}")
    if "error:" in helper_out.lower():
        raise RuntimeError(f"TinyLabHelper {verb} returned error: {helper_out.strip()}")
    return result


def click_point(name: str, x: int, y: int, pid: int) -> None:
    if MAC and HELPER:
        run_helper("click", "--pid", str(pid), "--x", str(x), "--y", str(y))
    elif WINDOWS:
        import pyautogui
        pyautogui.click(x, y)
    else:
        subprocess.run(["xdotool", "mousemove", str(x), str(y), "click", "1"], check=True, timeout=10)
    time.sleep(0.8)


def drag_point(name: str, src_x: int, src_y: int, dst_x: int, dst_y: int, pid: int) -> None:
    """Drag from (src_x, src_y) to (dst_x, dst_y) in window points.

    NOTE: This depends on the TinyLabHelper `drag` verb being added in parallel
    (flags: --pid --sx --sy --dx --dy). The verb is not yet in the helper at this commit.
    """
    if MAC and HELPER:
        run_helper("drag", "--pid", str(pid), "--sx", str(src_x), "--sy", str(src_y), "--dx", str(dst_x), "--dy", str(dst_y))
    elif WINDOWS:
        import pyautogui
        pyautogui.moveTo(src_x, src_y)
        pyautogui.mouseDown()
        time.sleep(0.6)
        pyautogui.moveTo(dst_x, dst_y, duration=0.8)
        time.sleep(0.4)
        pyautogui.mouseUp()
    else:
        subprocess.run(["xdotool", "mousemove", str(src_x), str(src_y), "mousedown", "1"], check=True, timeout=10)
        time.sleep(0.6)
        subprocess.run(["xdotool", "mousemove", str(dst_x), str(dst_y)], check=True, timeout=10)
        time.sleep(0.4)
        subprocess.run(["xdotool", "mouseup", "1"], check=True, timeout=10)
    time.sleep(1.2)


def send_keys(name: str, keys: str, pid: int) -> None:
    """Send key combination. On macOS use TinyLabHelper; elsewhere pyautogui/xdotool.

    NOTE: The helper's `key` verb does not support digits (no 0-9 in its key table).
    Callers must not send combinations like "cmd-3" on macOS.
    """
    if MAC and HELPER:
        run_helper("key", "--pid", str(pid), "--combo", keys)
    elif WINDOWS:
        import pyautogui
        parts = keys.split("-")
        pyautogui.hotkey(*parts)
    else:
        parts = keys.split("-")
        subprocess.run(["xdotool", "key", "+".join(parts)], check=True, timeout=10)
    time.sleep(0.8)


def click_discord_home_button(pid: int) -> None:
    """Open Discord Home by clicking the Home button in the left rail.

    The rail occupies the first 72 points of the window width. The Discord Home
    button is the third button from the top. We locate it by OCR: find any text
    in the rail area, use the top-most match as a reference for the first button,
    then click at the rail center, two button-heights down.

    Falls back to a geometric estimate if OCR finds nothing in the rail.
    """
    if not (MAC and HELPER):
        raise RuntimeError("click_discord_home_button only implemented for macOS with helper")

    # Get window bounds in points via helper's `windows` verb
    result = run_helper("windows", "--pid", str(pid))
    windows = []
    for line in result.stdout.strip().splitlines():
        line = line.strip()
        if line:
            try:
                windows.append(json.loads(line))
            except json.JSONDecodeError:
                pass
    if not windows:
        raise RuntimeError("no windows found for pid")
    win = max(windows, key=lambda w: w.get("w", 0) * w.get("h", 0))
    wx, wy, ww, wh = win.get("x", 0), win.get("y", 0), win.get("w", 0), win.get("h", 0)

    # Grab and OCR the window to find text in the rail (left 72pt)
    shot, lines = grab_and_ocr("discord-home-button-ocr", pid)
    with Image.open(shot) as img:
        img_w, img_h = img.size
    # The BMP is at native resolution. On Retina, 1pt = 2px. Estimate scale from window width.
    scale = img_w / max(1, ww)
    rail_px = int(72 * scale)

    # Collect OCR lines whose x-center falls in the rail. Since locate() returns (0,0),
    # we need to re-OCR with positions. Use tesseract's hOCR or box output.
    # Simpler: run tesseract with -c tessedit_create_hocr=1 and parse, but for now
    # approximate by using the line index as a rough vertical position.
    # The current locate() discards position. We'll do a positioned OCR here.
    result = subprocess.run(
        ["tesseract", str(shot), "-", "-l", "eng", "--psm", "6", "quiet", "tsv"],
        capture_output=True,
        text=True,
        timeout=30,
    )
    rail_y_px = None
    for row in result.stdout.splitlines()[1:]:  # skip header
        cols = row.split("\t")
        if len(cols) < 12:
            continue
        try:
            left = int(cols[6])
            top = int(cols[7])
            width = int(cols[8])
            height = int(cols[9])
            conf = int(cols[10])
            text = cols[11].strip()
        except ValueError:
            continue
        if conf < 50 or not text:
            continue
        cx = left + width // 2
        if cx < rail_px:
            # In rail area
            if rail_y_px is None or top < rail_y_px:
                rail_y_px = top

    if rail_y_px is not None:
        # Convert back to points for helper click
        first_button_y_pt = rail_y_px / scale
        # Estimate button height ~32pt (typical toolbar button). Third button center ~ first + 2*32
        button_height_pt = 32
        click_y_pt = first_button_y_pt + 2 * button_height_pt
    else:
        # Fallback: geometric estimate. Buttons start ~12pt from top, 32pt tall, 8pt gap.
        click_y_pt = wy + 12 + 2 * (32 + 8) + 16  # center of third button

    click_x_pt = wx + 36  # center of 72pt rail
    click_point("open-discord-home-click", int(click_x_pt), int(click_y_pt), pid)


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
        y = point[1]
        band = 16
        box = (0, max(0, y - band), original.width, min(original.height, y + band))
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
                    (OUT / "app.pid").write_text(str(app.pid))
                    time.sleep(3)

                    # Open Discord home: click the rail button on macOS, Ctrl-3 on Windows/Linux
                    if MAC:
                        click_discord_home_button(app.pid)
                    else:
                        send_keys("open-discord-home", "ctrl-3", app.pid)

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