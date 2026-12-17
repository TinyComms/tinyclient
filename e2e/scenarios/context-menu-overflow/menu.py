"""Exercise the real message context menu without moving the desktop pointer."""
import ctypes as c
from ctypes import wintypes as w
import os
from pathlib import Path
import subprocess
import sys
import tempfile

sys.dont_write_bytecode = True
sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "tiny-phone-channels"))
import drive as ui

ui.WIDE, ui.TALL = 1000, 480
user = c.WinDLL("user32", use_last_error=True)
user.SetProcessDPIAware()
callback = c.WINFUNCTYPE(w.BOOL, w.HWND, w.LPARAM)
user.EnumWindows.argtypes = [callback, w.LPARAM]
user.GetWindowThreadProcessId.argtypes = [w.HWND, c.POINTER(w.DWORD)]
user.IsWindowVisible.argtypes = [w.HWND]
user.GetWindowRect.argtypes = [w.HWND, c.POINTER(w.RECT)]
user.PostMessageW.argtypes = [w.HWND, w.UINT, w.WPARAM, w.LPARAM]


def windows(pid):
    visible = {}

    @callback
    def collect(hwnd, _):
        owner, rect = w.DWORD(), w.RECT()
        user.GetWindowThreadProcessId(hwnd, c.byref(owner))
        if owner.value == pid and user.IsWindowVisible(hwnd) and user.GetWindowRect(hwnd, c.byref(rect)):
            if rect.right > rect.left and rect.bottom > rect.top:
                visible[hwnd] = (rect.left, rect.top, rect.right, rect.bottom)
        return True

    if not user.EnumWindows(collect, 0):
        raise c.WinError(c.get_last_error())
    return visible


def post(hwnd, code, value, position):
    if not user.PostMessageW(hwnd, code, value, position):
        raise c.WinError(c.get_last_error())


def exercise(pid):
    def listed():
        try:
            shot = ui.grab("list", pid)
        except (OSError, RuntimeError, subprocess.SubprocessError):
            return None
        if sum(shot.at(380, 175)) > sum(shot.at(385, 175)) + 40:
            return shot

    shot = ui.until(listed, 30)
    ui.step("The seeded sidebar is visible", bool(shot), "list.bmp")
    ui.click(pid, shot, (173, 352))  # #general in the seeded inbox

    def loaded():
        frame = ui.grab("chat", pid)
        # Wait for text on the last message line instead of right-clicking a skeleton.
        if sum(sum(frame.at(x, y)) > 450 for x in range(550, 800, 2) for y in range(333, 345)) > 30:
            return frame

    shot = ui.until(loaded, 15)
    ui.step("The final message in #general is visible", bool(shot), "chat.bmp")
    before = windows(pid)
    parent = max(before, key=lambda h: before[h][2] - before[h][0])
    left, top, right, bottom = before[parent]
    x, y = shot.pixel(650, 338)
    point = (y << 16) | x
    post(parent, 0x200, 0, point)  # WM_MOUSEMOVE
    post(parent, 0x204, 2, point)  # WM_RBUTTONDOWN, MK_RBUTTON
    post(parent, 0x205, 0, point)  # WM_RBUTTONUP

    def menu():
        for hwnd, bounds in windows(pid).items():
            x1, y1, x2, y2 = bounds
            if hwnd not in before and x2 - x1 >= 120 * shot.zoom and y2 - y1 >= 100 * shot.zoom:
                return hwnd, bounds

    popup = ui.until(menu, 5, every=0.1)
    ui.grab("opened", pid)
    print("Parent:", before[parent], "menu:", popup, flush=True)
    ui.step("Right-click opens a separate menu window", bool(popup), "opened.bmp")
    handle, (x1, y1, x2, y2) = popup
    ui.powershell(pid, "-Action", "shot", "-WindowHandle", handle, "-Path", str(ui.OUT / "popup.bmp"))
    ui.step("The menu stays open and crosses the parent boundary",
            handle in windows(pid) and x1 < right and x2 > left and y1 < bottom and y2 > top
            and (x1 < left or x2 > right or y1 < top or y2 > bottom), "popup.bmp")
    post(handle, 0x100, 0x1B, 0x00010001)  # WM_KEYDOWN, Escape
    post(handle, 0x101, 0x1B, 0xC0010001)  # WM_KEYUP
    dismissed = ui.until(lambda: handle not in windows(pid), 5)
    ui.grab("closed", pid)
    ui.step("Escape dismisses the menu and leaves the app open",
            dismissed and parent in windows(pid), "closed.bmp")
    closed = ui.grab("before-reply", pid)
    post(parent, 0x204, 2, point)
    post(parent, 0x205, 0, point)
    reopened = ui.until(menu, 5, every=0.1)
    ui.step("Reopen the same menu", bool(reopened))
    handle, _ = reopened
    x, y = shot.pixel(54, 65)
    ui.powershell(pid, "-Action", "click", "-WindowHandle", handle, "-X", x, "-Y", y)
    dismissed = ui.until(lambda: handle not in windows(pid), 5)
    reply = ui.grab("reply", pid)
    ui.step("Reply opens in the original chat",
            dismissed and reply.changed(closed, (410, 320, 975, 410)) > 0.05, "reply.bmp")


def run(data):
    env = {k: v for k, v in os.environ.items() if not k.startswith("TINYCLIENT_SESSION_")}
    env["TINYCLIENT_DIR"] = str(data)
    window = None
    daemon = subprocess.Popen([ui.program("chatd"), "--seed-demo"], cwd=data, env=env,
                              creationflags=ui.NO_WINDOW)
    try:
        def connected():
            status = subprocess.run([ui.program("tinyclient"), "--text"], cwd=data, env=env,
                                    capture_output=True, timeout=10, creationflags=ui.NO_WINDOW)
            return b"Tiny Connected" in status.stdout

        ui.step("Load the isolated inbox", ui.until(connected, 45))
        (data / "shell.prefs").write_text("appearance\tdark\n", encoding="utf-8")
        window = subprocess.Popen([ui.program("tinyclient"), "--size", f"{ui.WIDE}x{ui.TALL}"],
                                  cwd=data, env=env)
        (ui.OUT / "app.pid").write_text(str(window.pid), encoding="utf-8")
        exercise(window.pid)
    finally:
        ui.stop(window)
        ui.stop(daemon)


if __name__ == "__main__":
    ui.OUT.mkdir(exist_ok=True, parents=True)
    with tempfile.TemporaryDirectory(prefix="menu-") as directory:
        run(Path(directory))
