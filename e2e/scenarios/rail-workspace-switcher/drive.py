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


def record(name, ok, shot=None):
    entry = {"t": round(time.time() - T0, 2), "step": name, "ok": bool(ok)}
    if shot:
        entry["shot"] = shot
    with (OUT / "steps.jsonl").open("a", encoding="utf-8") as log:
        log.write(json.dumps(entry) + "\n")
    print(("[ok] " if ok else "[FAILED] ") + name, flush=True)
    if not ok:
        raise RuntimeError(name)


def words(shot):
    image = pyautogui.screenshot()
    image.save(shot)
    width, height = pyautogui.size()
    scale_x, scale_y = width / image.width, height / image.height
    result = []
    proc = subprocess.run(
        ["tesseract", str(shot), "stdout", "tsv"], capture_output=True, check=True,
        text=True, encoding="utf-8", timeout=20,
    )
    for row in csv.DictReader(io.StringIO(proc.stdout), delimiter="\t"):
        text = row["text"].casefold().strip(".,·•:;#?!")
        if text:
            x = (int(row["left"]) + int(row["width"]) / 2) * scale_x
            y = (int(row["top"]) + int(row["height"]) / 2) * scale_y
            result.append((text, round(x), round(y)))
    return result


def contains(found, phrase):
    text = " ".join(word for word, _, _ in found)
    return phrase.casefold() in text


def wait_for(phrase, name, timeout=15):
    shot = OUT / f"{name}.png"
    deadline = time.monotonic() + timeout
    found = []
    while time.monotonic() < deadline:
        found = words(shot)
        if contains(found, phrase):
            record(name, True, shot.name)
            return found
        time.sleep(0.4)
    record(name, False, shot.name)
    raise RuntimeError(f"expected {phrase!r}")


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
    if PLATFORM == "macos":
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
    if PLATFORM == "windows":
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
    if PLATFORM == "macos":
        app_dir /= "Contents" / "MacOS"
    suffix = ".exe" if PLATFORM == "windows" else ""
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
            if PLATFORM == "windows":
                pyautogui.hotkey("win", "up")
            elif PLATFORM == "macos":
                pyautogui.hotkey("ctrl", "command", "f")
            else:
                pyautogui.hotkey("alt", "f10")
            time.sleep(2)

            _, screen_height = pyautogui.size()
            left, top, _, window_height = window_bounds(app.pid)
            rail_x = left + 36
            rail_top = top + 48
            rail_bottom = min(top + window_height - 80, top + 680, screen_height - 40)
            # The shared desktop rail is a 72-point strip at the left edge of the window. Scan
            # its account slots until the Slack flyout's two fixture workspaces are visible.
            point = None
            button_point = None
            deadline = time.monotonic() + 20
            while time.monotonic() < deadline and point is None:
                for y in range(rail_top, rail_bottom, 20):
                    pyautogui.moveTo(rail_x, y, duration=0.05)
                    time.sleep(0.35)
                    found = words(OUT / "probe.png")
                    if contains(found, "Harbor Labs") and contains(found, "Fernhill Collective"):
                        point = next(((x, yy) for text, x, yy in found if text == "Fernhill"), None)
                        if point:
                            button_point = (rail_x, y)
                            break
            record("the Slack rail icon opens both workspace choices", point is not None, "probe.png")
            if not point:
                raise RuntimeError("the Slack workspace flyout did not appear")

            pyautogui.click(*point)
            wait_for("volunteers", "selected-workspace")
            time.sleep(1)

            # Keyboard path: focus the Slack rail button, open its menu with Down, then select
            # Harbor Labs with Down and Enter. This keeps switching usable without a pointer.
            pyautogui.click(*button_point)
            pyautogui.press("down")
            menu_words = wait_for("Workspaces", "keyboard-menu")
            harbor_y = next(y for text, _, y in menu_words if text == "harbor")
            fernhill_y = next(y for text, _, y in menu_words if text == "fernhill")
            pyautogui.press("down", presses=1 if harbor_y < fernhill_y else 2)
            pyautogui.press("enter")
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
