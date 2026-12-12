"""Observe two short Discord demo histories and hide and restore navigation in #general.

Run on Windows or X11 with E2E_APP_DIR, E2E_OUT and the lab's ffmpeg. The lab
copies just this scenario, so resolve its existing native capture and OCR helpers
from the build tree. No live accounts, network backfill or phone proof here.
"""

from contextlib import contextmanager
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import threading
import time


WINDOWS = sys.platform == "win32"
ROOT = Path(os.environ["E2E_SRC_DIR"]) if os.environ.get("E2E_SRC_DIR") else Path(__file__).resolve().parents[3]
sys.path.insert(0, str(ROOT / "e2e/scenarios/opened-history-cache-commit"))
if WINDOWS:
    import native_windows as native
else:
    import native_linux as native

WIDTH, HEIGHT = 1160, 700
FFMPEG = os.environ.get("E2E_FFMPEG") or "ffmpeg"
T0 = float(os.environ.get("E2E_T0") or time.time())


def step(out, words, ok, shot=None):
    print("[ok]" if ok else "[FAILED]", words, flush=True)
    data = {"t": round(time.time() - T0, 2), "step": words, "ok": ok}
    if shot:
        data["shot"] = shot.name
    with (out / "steps.jsonl").open("a", encoding="utf-8") as log:
        log.write(json.dumps(data) + "\n")
    return ok


def panel_button(frame, left, canvas):
    # The sidebar icon is the first control in the conversation header. Find its
    # visible ink relative to the measured pane edge, including window borders.
    ink = [(x, y) for y in range(6, 50) for x in range(left + 8, left + 48)
           if abs(frame[y * WIDTH + x] - canvas) >= 48]
    if not ink:
        return None
    xs, ys = zip(*ink)
    return (min(xs) + max(xs)) // 2, (min(ys) + max(ys)) // 2


def observe(shot, empty, hidden=False):
    # Normalize device scale, and enlarge for OCR so the small day label and
    # message copy can be distinguished from the same words in the sidebar.
    enlarged = shot.with_suffix(".ocr.png")
    frame = subprocess.run([
        FFMPEG, "-v", "error", "-y", "-i", str(shot),
        "-vf", f"scale={2 * WIDTH}:{2 * HEIGHT}", "-frames:v", "1", str(enlarged),
        "-vf", f"scale={WIDTH}:{HEIGHT}", "-frames:v", "1", "-pix_fmt", "gray", "-f", "rawvideo", "-"
    ], check=True, capture_output=True, timeout=25).stdout
    words = native.windows_ocr(enlarged)["words"] if WINDOWS else native.ocr_words(enlarged)
    # This band is blank in both fixtures. Walk left across the canvas to the
    # sidebar separator instead of assuming the user has a particular rail width.
    scan = frame[160 * WIDTH:161 * WIDTH]
    canvas = scan[840]
    left = next((x for x in range(840, 0, -1) if abs(scan[x] - canvas) > 3), 0)
    # With both the rail and list hidden, only a window border can remain.
    if not (left < 40 if hidden else 200 < left < 800):
        return False, f"Unexpected message pane boundary at {left}", None
    center = (left + WIDTH) // 2
    # Ignore hairlines, the header, the scrollbar and the composer. Keep the
    # bottom-left strip where the old floating loading arc used to appear.
    ink = [(x, y) for y in range(100, 590) for x in range(left + 9, WIDTH - 22)
           if abs(frame[y * WIDTH + x] - canvas) >= 56]
    if not ink:
        return False, "No visible history or status", None
    top = ink[0][1]
    first = [x for x, y in ink if y < top + 19]
    span = max(first) - min(first)
    offset = (max(first) + min(first)) // 2 - center
    text = "".join(w["text"].casefold() for w in words
                   if w["x"] / 2 > left and 100 < w["y"] / 2 < 590)
    detail = f"first row at {top}, width {span}, center offset {offset}"
    if empty:
        single = ink[-1][1] - top <= 26 and 280 <= top <= 370 and 65 <= span <= 220
        status = "nomessagestoshow" in text
        return single and abs(offset) <= 24 and status, "One centered empty status in #welcome, " + detail, None
    # Check the short centered date label geometrically. OCR often misses this
    # small text between two rules. Require the seed's first message below it.
    history = "quietweek" in text and "thisisthestart" not in text
    compact = 16 <= span <= 110 and abs(offset) <= 24 and ink[-1][1] - top < 225
    return history and compact, "Date leads the short #general history, " + detail, panel_button(frame, left, canvas)


def wait_for_history(pid, shot, empty=False, hidden=False):
    # Wait for actual history after both startup and layout transitions.
    deadline = time.monotonic() + 25
    while True:
        if WINDOWS:
            subprocess.run(["powershell.exe", "-NoProfile", "-ExecutionPolicy", "Bypass",
                            "-File", str(ROOT / "scripts/e2e/win-window.ps1"),
                            "-ProcessId", str(pid), "-Action", "shot", "-Path", str(shot)],
                           check=True, timeout=20, creationflags=0x08000000)
        else:
            native.shot(pid, str(shot))
        ok, words, button = observe(shot, empty, hidden)
        if ok or time.monotonic() >= deadline:
            return ok, words, button


def click_panel(pid, button):
    bounds = native.rect(pid)
    x = round(button[0] * bounds["width"] / WIDTH)
    y = round(button[1] * bounds["height"] / HEIGHT)
    if WINDOWS:
        native.click(pid, x, y)
    else:
        window = native._front(pid)
        native._run(["xdotool", "mousemove", "--window", str(window), str(x), str(y)])
        native._focused(pid, window)
        native._run(["xdotool", "click", "1"])


def check_sidebar(pid, out, button):
    original = button
    for state, hidden in (("hidden", True), ("restored", False)):
        if button is None:
            return step(out, "Find the leading sidebar control in the conversation header", False)
        click_panel(pid, button)
        shot = out / f"general-sidebar-{state}.png"
        ok, detail, button = wait_for_history(pid, shot, hidden=hidden)
        if ok and not hidden:
            ok = button is not None and abs(button[0] - original[0]) <= 16
            if not ok:
                detail = "The conversation header did not return to its original position"
        if not step(out, f"Sidebar {state}. {detail}", ok, shot):
            return False
    return True


@contextmanager
def running(command, **options):
    process = subprocess.Popen(command, stdin=subprocess.DEVNULL, **options)
    try:
        yield process
    finally:
        if process.poll() is None:
            process.kill()
        process.wait(timeout=10)


def main():
    out = Path(os.environ["E2E_OUT"]).resolve()
    app = Path(os.environ["E2E_APP_DIR"]).resolve()
    out.mkdir(exist_ok=True, parents=True)
    (out / "steps.jsonl").write_text("", encoding="utf-8")
    if not WINDOWS:
        native.require_linux()
    chatd, client = (app / (name + (".exe" if WINDOWS else "")) for name in ("chatd", "tinyclient"))
    env = {k: v for k, v in os.environ.items() if not k.upper().startswith("TINYCLIENT_")}
    with tempfile.TemporaryDirectory(prefix="tiny-history-") as profile, (out / "app.log").open("wb") as log:
        env.update(TINYCLIENT_DIR=profile, TINYCLIENT_LOG_LEVEL="info")
        # chatd writes this line after seeding, once its listener is bound.
        ready = threading.Event()

        def capture(stream):
            for line in stream:
                log.write(line)
                if b"chatd listening on" in line:
                    ready.set()

        with running([chatd, "--seed-demo"], cwd=profile, env=dict(env, JOURNAL_STREAM="1"),
                     stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                     creationflags=0x08000000 if WINDOWS else 0) as daemon:
            threading.Thread(target=capture, args=(daemon.stdout,), daemon=True).start()
            if not step(out, "Seeded demo is listening", ready.wait(40)):
                return 1
            passed = True
            for channel, identifier in (("general", "410000000000001000"), ("welcome", "400000000000000003")):
                (Path(profile) / "shell.prefs").write_text(
                    f"frame\t40\t40\t{WIDTH}\t{HEIGHT}\nmode\tnetwork\tdiscord\n"
                    f"open\tdiscord\t210000000000000000\t{identifier}\t{channel}\n", encoding="utf-8")
                shot = out / f"{channel}.png"
                with running([client], cwd=profile, env=env, stdout=log, stderr=log) as window:
                    if not step(out, f"Open #{channel}", native.wait_window(window.pid)):
                        return 1
                    ok, words, button = wait_for_history(window.pid, shot, empty=channel == "welcome")
                    passed &= step(out, words, ok, shot)
                    if ok and channel == "general":
                        passed &= check_sidebar(window.pid, out, button)
            return 0 if passed else 1


if __name__ == "__main__":
    sys.exit(main())
