"""Check the actual selected fill, list background and thumb in the seeded app."""
import os
import sqlite3
from contextlib import closing
from pathlib import Path
import subprocess
import sys
import tempfile

sys.dont_write_bytecode = True
sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "tiny-phone-channels"))
import drive as ui

ui.WIDE, ui.TALL = 1000, 540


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
        window = subprocess.Popen([ui.program("tinyclient"), "--size", "1000x540"], cwd=data, env=env)
        (ui.OUT / "app.pid").write_text(str(window.pid), encoding="utf-8")

        def frame(name):
            try:
                return ui.grab(name, window.pid)
            except (OSError, RuntimeError, subprocess.SubprocessError):
                return None

        def listed():
            shot = frame("list")
            # The newest row's blue mention count, beside its white numeral.
            red, _, blue = shot.at(346, 224) if shot else (0, 0, 0)
            if blue > red + 80:
                return shot

        before = ui.until(listed, 30)
        ui.step("The newest conversation is the first row", bool(before), "list.bmp")
        def choose(shot, y, text):
            x, y = shot.pixel(173, y)
            ui.powershell(window.pid, "-Action", "click", "-X", x, "-Y", y, "-TypeAfter", text)

        choose(before, 214, "firstdraft")

        def selected():
            shot = frame("selected")
            if shot and sum(shot.at(76, 214)) > sum(shot.at(378, 214)) + 35:
                return shot

        after = ui.until(selected, 15)
        ui.step("The chosen row is highlighted", bool(after), "selected.bmp")
        # At 1000 logical pixels the list ends at x380 and the rows at x368. The pointer is over
        # the list, so its thumb shows, centred at x374 with list background either side.
        # The ground is a gradient, so two points of it may differ by a step.
        def apart(x, y):
            return max(abs(a - b) for a, b in zip(after.at(x, y), after.at(378, y)))

        clear = all(apart(370, y) <= 3 and apart(76, y) > 10 for y in (211, 214, 217))
        thumb = sum(after.at(374, 130)) > sum(after.at(378, 130)) + 40
        ui.step("A scrollbar shows while the pointer is over the list", thumb, "selected.bmp")
        # The rows between are a request and an account that takes no reply. Use #general.
        choose(after, 358, "seconddraft")
        with closing(sqlite3.connect((data / "chat.sqlite").as_uri() + "?mode=ro", uri=True)) as db:
            def drafts():
                return dict(db.execute("SELECT draft, title FROM conversation WHERE draft IN ('firstdraft','seconddraft')"))

            def landed():
                rows = drafts()
                return rows.get("firstdraft") == "showcase" and rows.get("seconddraft") == "general"

            focused = ui.until(landed, 6)
            print("Draft destinations:", drafts(), flush=True)
            second = ui.grab("second", window.pid)
            ui.step("Each click immediately routes typing to its own conversation", focused, "second.bmp")
            # Move focus to the message pane. Choosing the same row must give
            # focus back even though no new conversation needs to be loaded.
            ui.click(window.pid, second, (956, 214))
            choose(second, 358, "again")

            def refocused():
                return db.execute("SELECT count(*) FROM conversation WHERE title='general' "
                                  "AND draft='seconddraftagain'").fetchone()[0] == 1

            reselected = ui.until(refocused, 5)
            ui.grab("reselected", window.pid)
            ui.step("Reselecting the same chat restores text input", reselected, "reselected.bmp")
        ui.step("The highlight stops before the track", clear, "selected.bmp")
    finally:
        ui.stop(window)
        ui.stop(daemon)


if __name__ == "__main__":
    ui.OUT.mkdir(exist_ok=True, parents=True)
    with tempfile.TemporaryDirectory(prefix="sidebar-") as directory:
        run(Path(directory))
