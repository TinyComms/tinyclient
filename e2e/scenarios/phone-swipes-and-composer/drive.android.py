"""A phone's swipes and its composer, on the lab's portrait Pixel demo.

A swipe left on the Inbox's first row uncovers Mute and Read; a tap elsewhere only shuts it; Mute
offers its lengths. In a conversation a vertical drag still scrolls, a swipe right on a message
starts a reply, and the emoji sheet opens with no keyboard over it and closes with Back.
"""
import importlib.util
from pathlib import Path
import re

spec = importlib.util.spec_from_file_location(
    "rail", Path(__file__).resolve().parents[1] / "android-rail-navigation" / "drive.android.py"
)
rail = importlib.util.module_from_spec(spec)
spec.loader.exec_module(rail)
difference, screen, shell = rail.difference, rail.screen, rail.shell
COLUMNS, ROWS = rail.GRID


def main():
    rail.OUT.mkdir(parents=True, exist_ok=True)
    rail.step("Only the isolated demo is in use", not shell("run-as", rail.PACKAGE, "find", ".", "-name", "sessions.json"))
    shell("am", "start", "-W", "-n", f"{rail.PACKAGE}/dev.tinyclient.app.TinyActivity")
    density = int(re.findall(r"\d+", shell("wm", "density"))[-1]) / 160
    width, height = (int(side) / density for side in re.findall(r"(\d+)x(\d+)", shell("wm", "size"))[-1])

    def tap(x, y):
        shell("input", "tap", str(round(x * density)), str(round(y * density)))

    def swipe(x1, y1, x2, y2):
        shell("input", "swipe", *(str(round(n * density)) for n in (x1, y1, x2, y2)), "500")

    def back():
        shell("input", "keyevent", "KEYCODE_BACK")

    def keyboard_up():
        return bool(re.search(r"\btype=ime\b[^\n]*\bvisible=true\b", shell("dumpsys", "window", "displays")))

    def band(frame, top, bottom, left=0.0, right=None):
        """The part of a frame between two heights, in points. `capture` leaves out its first 9 rows."""
        first, last = (max(0, round(y / height * ROWS) - 9) for y in (top, bottom))
        x1, x2 = round(left / width * COLUMNS), round((right or width) / width * COLUMNS)
        return b"".join(frame[row * COLUMNS + x1:row * COLUMNS + x2] for row in range(first, last))

    def changed(a, b, *where):
        return difference(band(a, *where), band(b, *where))

    inbox = screen("01-inbox.png", "The demo inbox has drawn", lambda f: max(f) - min(f) > 55)
    actions = (222, 250, width - 144, width - 12)
    swipe(width - 60, 236, width - 170, 236)
    screen("02-swiped.png", "A swipe left uncovers Mute and Read on that row alone",
           lambda f: changed(inbox, f, *actions) > 12 and changed(inbox, f, 300, height - 120) < 2.5)
    tap(width / 2, 440)
    screen("03-shut.png", "A tap elsewhere shuts the row and opens nothing", lambda f: difference(inbox, f) < 2.5)
    swipe(width - 60, 236, width - 170, 236)
    swiped = screen("04-swiped.png", "The row opens again", lambda f: changed(inbox, f, *actions) > 12)
    tap(width - 112, 236)
    screen("05-lengths.png", "Mute offers its lengths in a sheet", lambda f: changed(swiped, f, 60, 200) > 5)
    back()
    back()
    screen("06-inbox.png", "Back returns to the Inbox", lambda f: difference(inbox, f) < 2.5)

    tap(width / 2, 340)
    screen("07-chat.png", "A tap still opens a conversation", lambda f: difference(inbox, f) > 5)
    if keyboard_up():
        back()
    chat = screen("08-chat.png", "The conversation is on screen", lambda f: difference(inbox, f) > 5)
    swipe(width / 2, 300, width / 2, 460)
    screen("09-scrolled.png", "A vertical drag scrolls and starts no reply",
           lambda f: changed(chat, f, 120, height - 200) > 3 and changed(chat, f, height - 76, height - 36) < 4)
    swipe(width / 2, 520, width / 2, 200)
    screen("10-chat.png", "Back at the newest message", lambda f: difference(chat, f) < 2.5)

    swipe(150, height - 300, 290, height - 300)
    if keyboard_up():
        back()
    reply = screen("11-reply.png", "A swipe right on a message starts a reply over the field",
                   lambda f: changed(chat, f, height - 124, height - 84) > 3)
    tap(width - 82, height - 56)
    screen("12-emoji.png", "The emoji sheet opens over the conversation", lambda f: changed(reply, f, 120, 250) > 5)
    rail.step("No keyboard is over the emoji sheet", not keyboard_up())
    back()
    screen("13-back.png", "Back closes the sheet and keeps the reply", lambda f: difference(reply, f) < 2.5)


if __name__ == "__main__":
    main()
