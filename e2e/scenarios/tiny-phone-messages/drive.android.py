"""A Tiny server's direct messages on a phone, on the lab's portrait Pixel demo.

Messages tab, a conversation, Back to Messages, Back to Channels. Then People, a member, Message:
the conversation must be on screen, not left behind the People page.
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


def main():
    rail.OUT.mkdir(parents=True, exist_ok=True)
    rail.step("Only the isolated demo is in use", not shell("run-as", rail.PACKAGE, "find", ".", "-name", "sessions.json"))
    shell("am", "start", "-W", "-n", f"{rail.PACKAGE}/dev.tinyclient.app.TinyActivity")
    density = int(re.findall(r"\d+", shell("wm", "density"))[-1]) / 160
    width, _ = map(int, re.findall(r"(\d+)x(\d+)", shell("wm", "size"))[-1])

    def tap(x, y):
        shell("input", "tap", str(round(x)), str(round(y)))

    def back():
        shell("input", "keyevent", "KEYCODE_BACK")

    def keyboard_away():
        # Back closes the keyboard first, where the emulator shows one.
        if re.search(r"\btype=ime\b[^\n]*\bvisible=true\b", shell("dumpsys", "window", "displays")):
            back()

    inbox = screen("01-inbox.png", "The demo inbox has drawn", lambda f: max(f) - min(f) > 55)
    tap(32 * density, 331 * density)
    channels = screen("02-channels.png", "Open Premier on its channels", lambda f: difference(inbox, f) > 5)

    tap(215 * density, 120 * density)
    messages = screen("03-messages.png", "Messages lists the server's direct messages", lambda f: difference(channels, f) > 4)
    tap(238 * density, 292 * density)
    screen("04-chat.png", "A tap opens the conversation", lambda f: difference(messages, f) > 6)
    keyboard_away()
    chat = screen("05-chat.png", "The conversation with Halvard is on screen", lambda f: difference(messages, f) > 6)
    back()
    screen("06-messages.png", "Back returns to Messages", lambda f: difference(messages, f) < 2.5)
    back()
    screen("07-channels.png", "Back again returns to Channels", lambda f: difference(channels, f) < 2.5)

    tap(width - 26 * density, 70 * density)
    people = screen("08-people.png", "Open People from the header", lambda f: difference(channels, f) > 4)
    tap(130 * density, 662 * density)
    profile = screen("09-profile.png", "A tap on Halvard opens the profile", lambda f: difference(people, f) > 6)
    tap(201 * density, 592 * density)
    screen("10-message.png", "Message opens the conversation, not the People page behind it", lambda f: difference(people, f) > 6 and difference(profile, f) > 6)
    keyboard_away()
    screen("11-same-chat.png", "It is the same conversation", lambda f: difference(chat, f) < 2.5)
    back()
    screen("12-channels.png", "Back returns to the server, with People closed", lambda f: difference(channels, f) < 2.5)


if __name__ == "__main__":
    main()
