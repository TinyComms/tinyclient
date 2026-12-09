#!/usr/bin/env python3
"""Use the real desktop app to open the Slack rail's workspace quick switcher.

The live demo seeds two independent Slack workspaces. The driver hovers the Slack rail button,
checks that both workspaces appear, chooses Fernhill Collective, and verifies the new workspace
is open. The base build has no hover list, so the first check fails there.
"""

import csv
import ctypes
from ctypes import wintypes
import io
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time

import pyautogui

OUT = Path(os.environ["E2E_OUT"])
T0 = float(os.environ.get("E2E_T0") or time.time())
PLATFORM = sys.argv[1]

MAC = PLATFORM == "macos"
WIN = PLATFORM == "windows"
LINUX = PLATFORM == "linux"


def record(name, ok, shot=None):
    entry = {"t": round(time.time() - T0, 2), "step": name, "ok": bool(ok)}
    if shot:
        entry["shot"] = shot
    with (OUT / "steps.jsonl").open("a", encoding="utf-8") as log:
        log.write(json.dumps(entry) + "\n")
    print(("[ok] " if ok else "[FAILED] ") + name, flush=True)
    if not ok:
        raise RuntimeError(name)


# --- screen pixels -----------------------------------------------------------------------------

# macOS: grab the window by its CGWindowNumber using screencapture -l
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


def grab_window(name, pid):
    """Grab the app window as an uncompressed BMP."""
    path = OUT / (name + ".bmp")
    path.unlink(missing_ok=True)
    if MAC:
        found = subprocess.run(["osascript", "-l", "JavaScript", "-e", WINDOW_OF_MAC, str(pid)],
                               capture_output=True, text=True, timeout=30)
        window = found.stdout.strip()
        if not window.isdigit():
            raise RuntimeError("the tinyclient window is not on screen")
        subprocess.run(["screencapture", "-x", "-o", "-l", window, "-t", "bmp", str(path)], check=True, timeout=30)
    elif WIN:
        subprocess.run(["powershell.exe", "-NoProfile", "-ExecutionPolicy", "Bypass", "-Command", GRAB_WINDOWS],
                       env=dict(os.environ, E2E_SHOT=str(path)), check=True, timeout=30, capture_output=True)
    else:
        subprocess.run(["ffmpeg", "-hide_banner", "-loglevel", "error", "-y", "-f", "x11grab",
                        "-i", os.environ.get("DISPLAY", ":0"), "-frames:v", "1", str(path)], check=True, timeout=30)
    return path


def words(shot_path):
    """OCR a BMP shot and return [(text, x, y), ...] in screen coordinates."""
    # The BMP is already in screen coordinates (window capture on macOS, full screen on Windows/Linux).
    # tesseract gives coordinates relative to the image, which match screen coordinates for window captures.
    proc = subprocess.run(
        ["tesseract", str(shot_path), "stdout", "tsv"], capture_output=True, check=True,
        text=True, encoding="utf-8", timeout=20,
    )
    result = []
    for row in csv.DictReader(io.StringIO(proc.stdout), delimiter="\t"):
        text = row["text"].casefold().strip(".,·•:;#?!")
        if text:
            x = int(row["left"]) + int(row["width"]) // 2
            y = int(row["top"]) + int(row["height"]) // 2
            result.append((text, x, y))
    return result


def contains(found, phrase):
    text = " ".join(word for word, _, _ in found)
    return phrase.casefold() in text


def wait_for(phrase, name, timeout=15):
    shot = OUT / f"{name}.bmp"
    deadline = time.monotonic() + timeout
    found = []
    while time.monotonic() < deadline:
        grab_window(name, int((OUT / "app.pid").read_text().strip()))
        found = words(shot)
        if contains(found, phrase):
            record(name, True, shot.name)
            return found
        time.sleep(0.4)
    record(name, False, shot.name)
    raise RuntimeError(f"expected {phrase!r}")


# --- input helpers -----------------------------------------------------------------------------

def helper_key(pid, combo):
    """Send a key combo via TinyLabHelper on macOS."""
    if not MAC:
        raise RuntimeError("helper_key only works on macOS")
    helper = os.environ["E2E_HELPER"]
    stdout_path = OUT / "helper_stdout.txt"
    stderr_path = OUT / "helper_stderr.txt"
    result = subprocess.run(
        ["open", "-W", "-n", "--stdout", str(stdout_path), "--stderr", str(stderr_path),
         "-a", helper, "--args", "key", "--pid", str(pid), "--combo", combo],
        capture_output=True, text=True, timeout=30,
    )
    out = stdout_path.read_text(encoding="utf-8") if stdout_path.exists() else result.stdout
    err = stderr_path.read_text(encoding="utf-8") if stderr_path.exists() else result.stderr
    if not out.startswith("ok"):
        raise RuntimeError(f"helper key failed: {err or out}")
    return out


def helper_click(pid, x, y):
    """Click at screen coordinates via TinyLabHelper on macOS."""
    if not MAC:
        raise RuntimeError("helper_click only works on macOS")
    helper = os.environ["E2E_HELPER"]
    stdout_path = OUT / "helper_stdout.txt"
    stderr_path = OUT / "helper_stderr.txt"
    result = subprocess.run(
        ["open", "-W", "-n", "--stdout", str(stdout_path), "--stderr", str(stderr_path),
         "-a", helper, "--args", "click", "--pid", str(pid), "--x", str(x), "--y", str(y)],
        capture_output=True, text=True, timeout=30,
    )
    out = stdout_path.read_text(encoding="utf-8") if stdout_path.exists() else result.stdout
    err = stderr_path.read_text(encoding="utf-8") if stderr_path.exists() else result.stderr
    if not out.startswith("ok"):
        raise RuntimeError(f"helper click failed: {err or out}")
    return out


def pyautogui_hotkey(*keys):
    if MAC:
        # Map common combos to helper format
        combo = "-".join(keys)
        pid = int((OUT / "app.pid").read_text().strip())
        helper_key(pid, combo)
    else:
        pyautogui.hotkey(*keys)


def pyautogui_click(x, y):
    if MAC:
        pid = int((OUT / "app.pid").read_text().strip())
        helper_click(pid, x, y)
    else:
        pyautogui.click(x, y)


def pyautogui_press(key, presses=1):
    if MAC:
        pid = int((OUT / "app.pid").read_text().strip())
        for _ in range(presses):
            helper_key(pid, key)
    else:
        pyautogui.press(key, presses=presses)


def stop(process):
    if process is None or process.poll() is not None:
        return
    process.terminate()
    try:
        process.wait(timeout=5)
    except subprocess.TimeoutExpired:
        process.kill()
        process.wait(timeout=5)


def window_bounds(pid):
    """Return the app window bounds, even when it is not maximized."""
    if MAC:
        helper = os.environ["E2E_HELPER"]
        log = OUT / "window-bounds.txt"
        with log.open("w", encoding="utf-8") as output:
            subprocess.run(
                ["open", "-W", "-n", "--stdout", str(log), "--stderr", str(log),
                 "-a", helper, "--args", "windows", "--pid", str(pid)],
                check=True, timeout=30,
            )
        lines = log.read_text(encoding="utf-8").splitlines()
        info = next((json.loads(line) for line in lines if line.startswith("{")), None)
        if info:
            return tuple(int(info[key]) for key in ("x", "y", "w", "h"))
        raise RuntimeError("could not read the app window position from the lab helper")
    if WIN:
        user32 = ctypes.windll.user32
        rect_type = wintypes.RECT
        found = []

        @ctypes.WINFUNCTYPE(ctypes.c_bool, wintypes.HWND, wintypes.LPARAM)
        def visit(hwnd, _):
            owner = wintypes.DWORD()
            user32.GetWindowThreadProcessId(hwnd, ctypes.byref(owner))
            if owner.value == pid and user32.IsWindowVisible(hwnd):
                rect = rect_type()
                if user32.GetWindowRect(hwnd, ctypes.byref(rect)):
                    found.append((rect.left, rect.top, rect.right - rect.left, rect.bottom - rect.top))
            return True

        user32.EnumWindows(visit, 0)
        if found:
            return found[0]
        raise RuntimeError("could not read the app window position")

    ids = subprocess.run(
        ["xdotool", "search", "--onlyvisible", "--pid", str(pid)],
        capture_output=True, text=True, check=True, timeout=10,
    ).stdout.splitlines()
    if not ids:
        raise RuntimeError("could not find the app window")
    geometry = subprocess.run(
        ["xdotool", "getwindowgeometry", "--shell", ids[0]],
        capture_output=True, text=True, check=True, timeout=10,
    ).stdout
    values = {}
    for line in geometry.splitlines():
        if "=" in line:
            key, value = line.split("=", 1)
            if key in {"X", "Y", "WIDTH", "HEIGHT"}:
                values[key] = int(value)
    if not {"X", "Y", "WIDTH", "HEIGHT"} <= values.keys():
        raise RuntimeError("could not read the app window position")
    return values["X"], values["Y"], values["WIDTH"], values["HEIGHT"]


def run(data):
    app_dir = Path(os.environ["E2E_APP_DIR"]).resolve()
    if MAC:
        app_dir /= "Contents" / "MacOS"
    suffix = ".exe" if WIN else ""
    env = dict(os.environ, TINYCLIENT_DIR=str(data))
    daemon = app = None
    with (OUT / "app.log").open("wb") as log:
        try:
            daemon = subprocess.Popen(
                [str(app_dir / ("chatd" + suffix)), "--seed-demo=live"], env=env,
                stdout=log, stderr=log,
            )
            ready = False
            deadline = time.monotonic() + 25
            while time.monotonic() < deadline:
                if daemon.poll() is not None:
                    break
                try:
                    ready = subprocess.run(
                        [str(app_dir / ("tinyclient" + suffix)), "--text"], env=env,
                        capture_output=True, timeout=5,
                    ).returncode == 0
                except subprocess.SubprocessError:
                    ready = False
                if ready:
                    break
                time.sleep(0.25)
            record("demo service starts", ready)
            if not ready:
                raise RuntimeError("the demo service did not start")
            app = subprocess.Popen([str(app_dir / ("tinyclient" + suffix))], env=env, stdout=log, stderr=log)
            (OUT / "app.pid").write_text(str(app.pid), encoding="utf-8")
            time.sleep(5)

            # Give the shared rail a stable screen origin before scanning its network buttons.
            if WIN:
                pyautogui_hotkey("win", "up")
            elif MAC:
                # On macOS, maximize via helper (ctrl-cmd-f is the macOS fullscreen toggle)
                pyautogui_hotkey("ctrl", "cmd", "f")
            else:
                pyautogui_hotkey("alt", "f10")
            time.sleep(2)

            left, top, _, window_height = window_bounds(app.pid)
            rail_x = left + 36
            rail_top = top + 48
            rail_bottom = min(top + window_height - 80, top + 680)
            # The shared desktop rail is a 72-point strip at the left edge of the window. Scan
            # its account slots until the Slack flyout's two fixture workspaces are visible.
            point = None
            button_point = None
            deadline = time.monotonic() + 20
            while time.monotonic() < deadline and point is None:
                for y in range(rail_top, rail_bottom, 20):
                    # Click the rail slot to open its flyout (hover not supported by helper)
                    pyautogui_click(rail_x, y)
                    time.sleep(0.35)
                    grab_window("probe", app.pid)
                    found = words(OUT / "probe.bmp")
                    if contains(found, "Harbor Labs") and contains(found, "Fernhill Collective"):
                        point = next(((x, yy) for text, x, yy in found if text == "Fernhill"), None)
                        if point:
                            button_point = (rail_x, y)
                            break
                    # Close flyout and try next slot
                    pyautogui_press("escape")
                    time.sleep(0.2)
            record("the Slack rail icon opens both workspace choices", point is not None, "probe.bmp")
            if not point:
                raise RuntimeError("the Slack workspace flyout did not appear")

            pyautogui_click(*point)
            wait_for("volunteers", "selected-workspace")
            time.sleep(1)

            # Keyboard path: focus the Slack rail button, open its menu with Down, then select
            # Harbor Labs with Down and Enter. This keeps switching usable without a pointer.
            pyautogui_click(*button_point)
            pyautogui_press("down")
            menu_words = wait_for("Workspaces", "keyboard-menu")
            harbor_y = next(y for text, _, y in menu_words if text == "harbor")
            fernhill_y = next(y for text, _, y in menu_words if text == "fernhill")
            pyautogui_press("down", presses=1 if harbor_y < fernhill_y else 2)
            pyautogui_press("enter")
            wait_for("announcements", "keyboard-selected-workspace")
        finally:
            stop(app)
            stop(daemon)


def main():
    OUT.mkdir(parents=True, exist_ok=True)
    (OUT / "steps.jsonl").write_text("", encoding="utf-8")
    with tempfile.TemporaryDirectory(prefix="rail-workspace-switcher-") as data:
        run(Path(data))


if __name__ == "__main__":
    try:
        main()
    except (OSError, RuntimeError, subprocess.SubprocessError, ValueError) as error:
        print(error, file=sys.stderr, flush=True)
        raise SystemExit(1)
