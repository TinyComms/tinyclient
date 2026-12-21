"""Measure the selected row and track in the real Settings window."""
import os
from pathlib import Path
import subprocess
import sys
import tempfile

sys.dont_write_bytecode = True
sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "context-menu-overflow"))
from menu import post, ui, windows


def exercise(pid):
    def listed():
        try:
            shot = ui.grab("inbox", pid)
        except (OSError, RuntimeError, subprocess.SubprocessError):
            return None
        if sum(shot.at(380, 175)) > sum(shot.at(385, 175)) + 40:
            return shot

    inbox = ui.until(listed, 30)
    ui.step("The isolated inbox is visible", bool(inbox), "inbox.bmp")
    before = windows(pid)
    ui.click(pid, inbox, (35, ui.TALL - 24))
    handle = ui.until(lambda: next((h for h in windows(pid) if h not in before), None), 10)
    ui.step("The rail opens a separate Settings window", bool(handle))
    ui.WIDE, ui.TALL = 820, 620
    path = ui.OUT / "accounts.bmp"
    x, y = inbox.pixel(80, 112)
    ui.powershell(pid, "-WindowHandle", handle, "-Action", "click", "-X", x, "-Y", y)
    ui.powershell(pid, "-WindowHandle", handle, "-Action", "shot", "-Path", path)
    shot = ui.Frame(path.read_bytes())
    background = shot.at(200, 112)
    selected = sum(shot.at(155, 112))
    ui.step("Accounts has a selected fill and focus ring",
            selected > sum(background) + 35 and sum(shot.at(11, 112)) > selected + 150, path.name)
    # Find the thumb in blank space next to three different sections. It is
    # translucent, so a selected fill beneath it also changes the thumb colour.
    thumb = [x for x in range(174, 202)
             if all(sum(shot.at(x, y)) > sum(background) + 55 for y in (175, 270, 410))]
    ui.step("A vertical thumb runs alongside the navigation list", 5 <= len(thumb) <= 9, path.name)
    center = (thumb[0] + thumb[-1]) // 2
    print("Thumb spans", thumb[0], "through", thumb[-1], flush=True)
    x, y = inbox.pixel(80, 148)
    post(handle, 0x200, 0, (y << 16) | x)  # WM_MOUSEMOVE over General
    hover_path = ui.OUT / "hover.bmp"
    ui.powershell(pid, "-WindowHandle", handle, "-Action", "shot", "-Path", hover_path)
    hover = ui.Frame(hover_path.read_bytes())
    ui.step("General is hovered", hover.at(155, 148) != background, hover_path.name)

    def clear(frame, row):
        return all(frame.at(center + dx, row + dy) == background
                   for dx in (-5, 6) for dy in (-6, 0, 6))

    ui.step("Accounts focus and General hover leave both thumb margins clear",
            clear(shot, 112) and clear(hover, 148), hover_path.name)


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
        (data / "shell.prefs").write_text("appearance\tdark\ntext\t3\n", encoding="utf-8")
        ui.WIDE, ui.TALL = 1000, 540
        window = subprocess.Popen([ui.program("tinyclient"), "--size", "1000x540"], cwd=data, env=env)
        (ui.OUT / "app.pid").write_text(str(window.pid), encoding="utf-8")
        exercise(window.pid)
    finally:
        ui.stop(window)
        ui.stop(daemon)


if __name__ == "__main__":
    ui.OUT.mkdir(exist_ok=True, parents=True)
    with tempfile.TemporaryDirectory(prefix="settings-") as directory:
        run(Path(directory))
