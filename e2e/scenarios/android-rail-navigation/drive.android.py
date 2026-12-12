"""Run against the lab's portrait Pixel demo. Compare the actual surfaces before and after Back."""
import json
import os
from pathlib import Path
import re
import subprocess
import time

OUT = Path(os.environ["E2E_OUT"])
START = float(os.environ.get("E2E_T0") or time.time())
SERIAL = os.environ["E2E_SERIAL"]
PACKAGE = os.environ["E2E_PACKAGE"]
GRID = (54, 120)


def adb(*args):
    return subprocess.check_output(
        [os.environ["E2E_ADB"], "-s", SERIAL, *args], timeout=40
    )


def shell(*args):
    return adb("shell", *args).decode("utf-8", "replace").strip()


def step(words, ok, **facts):
    record = {"t": round(time.time() - START, 2), "step": words, "ok": ok, **facts}
    with (OUT / "steps.jsonl").open("a", encoding="utf-8") as log:
        log.write(json.dumps(record) + "\n")
    print(record, flush=True)
    if not ok:
        raise SystemExit(1)


def capture():
    png = adb("exec-out", "screencap", "-p")
    width, height = GRID
    pixels = subprocess.run([
        os.environ["E2E_FFMPEG_BIN"], "-v", "error", "-i", "-",
        "-vf", f"scale={width}:{height}:flags=area", "-pix_fmt", "gray", "-f", "rawvideo", "-"
    ], input=png, capture_output=True, timeout=20, check=True).stdout
    if len(pixels) != width * height:
        raise RuntimeError("No frame")
    # Ignore Android's clock, camera and gesture area.
    return png, pixels[9 * width:-7 * width]


def difference(a, b):
    return sum(abs(x - y) for x, y in zip(a, b)) / len(a)


def screen(name, words, matches, moving=False):
    # Draws can trail the input event. Require consecutive matching, settled frames.
    previous = None
    matched = False
    deadline = time.monotonic() + 20
    while time.monotonic() < deadline:
        png, frame = capture()
        # The animated GIF moves even when the chat is settled. The video
        # poster and the composer below it are still until playback starts.
        stationary = frame[len(frame) // 2:] if moving else frame
        if previous and difference(previous, stationary) < 0.9 and matches(frame):
            matched = True
            break
        previous = stationary
    focused = shell("dumpsys", "window", "displays")
    ours = any("mCurrentFocus" in line and PACKAGE in line for line in focused.splitlines())
    if ours:
        (OUT / name).write_bytes(png)
    step(words, matched and ours, **({"shot": name} if ours else {}))
    return frame


def main():
    OUT.mkdir(parents=True, exist_ok=True)
    # The lab clears the package before launch, so files/ may not exist yet.
    sessions = shell("run-as", PACKAGE, "find", ".", "-name", "sessions.json")
    step("Only the isolated demo is in use", not sessions)
    shell("am", "start", "-W", "-n", f"{PACKAGE}/dev.tinyclient.app.TinyActivity")
    density = int(re.findall(r"\d+", shell("wm", "density"))[-1]) / 160
    width, height = map(int, re.findall(r"(\d+)x(\d+)", shell("wm", "size"))[-1])

    def tap(x, y):
        shell("input", "tap", str(round(x)), str(round(y)))

    inbox = screen("01-inbox.png", "The demo inbox has drawn", lambda f: max(f) - min(f) > 55)
    tap(32 * density, height - 54 * density)
    # A tap on the old avatar opens the account sheet. Unlike the Settings
    # index it leaves Inbox dimmed behind it. Check the body and its brightness.
    top = len(inbox) // 3
    def full_page(frame):
        return difference(inbox, frame) > 4 and abs(sum(inbox[:top]) - sum(frame[:top])) / top < 22

    index = screen("02-settings.png", "Open Settings from the bottom rail", full_page)
    tap(width / 2, 458 * density)
    sounds = screen("03-sounds.png", "Open Sounds from Preferences", lambda f: full_page(f) and difference(index, f) > 3)
    tap(width / 2, 276 * density)
    # The phone picker dims the controls behind the sheet across the upper third.
    screen("04-choices.png", "Message sound opens a sheet", lambda f: difference(sounds[:top], f[:top]) > 7)
    for i, (label, expected) in enumerate([("Sounds", sounds), ("Settings", index), ("Inbox", inbox)], start=5):
        shell("input", "keyevent", "KEYCODE_BACK")
        screen(f"{i:02d}-back.png", f"System Back returns to {label}", lambda f: difference(expected, f) < 2.5)

    # Tiny is the last network in the demo. The first text channel should be
    # reachable directly from the directory without going through server activity.
    tap(32 * density, 331 * density)
    channels = screen("08-premier.png", "Open Premier from the network rail", lambda f: difference(inbox, f) > 5)
    tap(145 * density, 221 * density)
    chat = screen("09-lobby.png", "Open the lobby text channel", lambda f: difference(channels, f) > 6)
    # With a hardware keyboard attached Android can report mInputShown=true
    # even though the IME has no visible window. Back would close the chat.
    if re.search(r"\btype=ime\b[^\n]*\bvisible=true\b", shell("dumpsys", "window", "displays")):
        shell("input", "keyevent", "KEYCODE_BACK")
        chat = screen("09-lobby.png", "Dismiss the keyboard", lambda f: difference(channels, f) > 6)
    tap(width - 28 * density, 70 * density)
    screen("10-details.png", "Open lobby details", lambda f: difference(chat, f) > 5 and difference(channels, f) > 4)
    shell("input", "keyevent", "KEYCODE_BACK")
    screen("11-chat.png", "Back returns to the same conversation", lambda f: difference(chat, f) < 2.5)
    shell("input", "keyevent", "KEYCODE_BACK")
    screen("12-directory.png", "Back returns to the channel list", lambda f: difference(channels, f) < 2.5)

    # Collapse the network rail, then ask Android to bring it back. The
    # channel list must stay on the same server throughout.
    tap(32 * density, height - 205 * density)
    screen("13-full-list.png", "Expand Channels across the phone", lambda f: difference(channels, f) > 2)
    shell("input", "keyevent", "KEYCODE_BACK")
    screen("14-rail.png", "Back restores the network rail", lambda f: difference(channels, f) < 2.5)

    # Open an actual MP4 in the demo. Closing it used to update Shell from
    # inside Shell's Back handler, aborting the process on Android.
    tap(32 * density, 184 * density)
    discord = screen("15-discord.png", "Open Discord", lambda f: difference(channels, f) > 4)
    tap(153 * density, 400 * density)
    server = screen("16-server.png", "Open Moss & Lichen", lambda f: difference(discord, f) > 4)
    tap(150 * density, 436 * density)
    feed = screen("17-media.png", "Open #trail-cams", lambda f: difference(server, f) > 15, moving=True)
    # The photo, GIF and video are bottom-aligned above the composer. Tap the
    # video away from the separate muted preview button.
    tap(width * 0.56, height - 350 * density)
    screen("18-viewer.png", "Open the video viewer", lambda f: difference(feed, f) > 25)
    shell("input", "keyevent", "KEYCODE_BACK")
    screen("19-return.png", "System Back closes the viewer and keeps the same chat", lambda f: difference(feed, f) < 5, moving=True)


if __name__ == "__main__":
    main()
