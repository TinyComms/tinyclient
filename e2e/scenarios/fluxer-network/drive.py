#!/usr/bin/env python3
"""Drive the real desktop app against an invented Fluxer instance: open its server and channel,
send a message, and read the answer that arrives live.

Env from the lab: E2E_OUT, E2E_T0, E2E_APP_DIR. The drivers use PyAutoGUI and Tesseract.
"""

from contextlib import contextmanager
import csv
import io
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time

import pyautogui

from fixture import LIVE, ROOM, SERVER, WAITING, fluxer_instance


OUT = Path(os.environ["E2E_OUT"])
T0 = float(os.environ["E2E_T0"])
PLATFORM = sys.argv[1]
SENT = "Bringing two lanterns"


def words_at_screen(shot):
    image = pyautogui.screenshot()
    image.save(shot)
    width, height = pyautogui.size()
    scale_x, scale_y = width / image.width, height / image.height
    response = subprocess.run(
        ["tesseract", str(shot), "stdout", "tsv"], capture_output=True, check=True, text=True, encoding="utf-8",
    )
    lines = {}
    for word in csv.DictReader(io.StringIO(response.stdout), delimiter="\t"):
        text = word["text"].casefold().strip(".,·•:;#?!")
        if text:
            line = tuple(word[key] for key in ("block_num", "par_num", "line_num"))
            x = int(word["left"]) + int(word["width"]) / 2
            y = int(word["top"]) + int(word["height"]) / 2
            lines.setdefault(line, []).append((text, round(x * scale_x), round(y * scale_y)))
    return list(lines.values())


def matches(lines, phrase):
    wanted = phrase.casefold().split()
    for line in lines:
        for start in range(len(line) - len(wanted) + 1):
            span = line[start:start + len(wanted)]
            if [word[0] for word in span] == wanted:
                yield ((span[0][1] + span[-1][1]) // 2, span[0][2])


def record(step, ok, shot):
    with (OUT / "steps.jsonl").open("a", encoding="utf-8") as steps:
        steps.write(json.dumps({"t": round(time.time() - T0, 2), "step": step, "ok": ok, "shot": shot}) + "\n")


def expect(step, *phrases):
    shot = OUT / f"{step}.png"
    deadline = time.monotonic() + 15
    while True:
        lines = words_at_screen(shot)
        if all(next(matches(lines, phrase), None) for phrase in phrases):
            ok = True
            break
        if time.monotonic() >= deadline:
            ok = False
            break
        time.sleep(0.3)
    record(step, ok, shot.name)
    if not ok:
        raise RuntimeError(f"{step}: expected {', '.join(phrases)}")
    return lines


@contextmanager
def launch(path, env, log, hidden=False):
    flags = subprocess.CREATE_NO_WINDOW if hidden and PLATFORM == "windows" else 0
    with (OUT / log).open("w", encoding="utf-8") as stream:
        process = subprocess.Popen([str(path)], env=env, stdout=stream, stderr=subprocess.STDOUT, creationflags=flags)
        try:
            yield process
        finally:
            if process.poll() is None:
                process.terminate()
                try:
                    process.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait(timeout=5)


def drive(server):
    # The window opens on the inbox. The switcher finds the channel by its name.
    expect("01-the-app-is-open", "Inbox")
    pyautogui.hotkey("command" if PLATFORM == "macos" else "ctrl", "k")
    time.sleep(0.5)
    pyautogui.write(ROOM, interval=0.04)
    expect("02-the-instances-channel-is-found", ROOM, SERVER)
    pyautogui.press("enter")
    expect("03-the-channels-history-is-read", WAITING)

    # The composer takes the keyboard when a conversation opens.
    pyautogui.write(SENT, interval=0.04)
    # The caret stands right after the last word, and is read as a part of it.
    expect("04-the-message-is-typed", SENT.rsplit(" ", 1)[0])
    pyautogui.press("enter")
    deadline = time.monotonic() + 15
    while not server.sent and time.monotonic() < deadline:
        time.sleep(0.1)
    shot = "05-the-instance-got-the-message.png"
    pyautogui.screenshot().save(OUT / shot)
    record("05-the-instance-got-the-message", server.sent == [SENT], shot)
    if server.sent != [SENT]:
        raise RuntimeError(f"the instance was sent {server.sent!r}")
    expect("06-the-answer-arrives-live", LIVE)


def main():
    OUT.mkdir(parents=True, exist_ok=True)
    (OUT / "steps.jsonl").write_text("", encoding="utf-8")
    app = Path(os.environ["E2E_APP_DIR"]).resolve()
    if PLATFORM == "macos":
        app = app / "Contents" / "MacOS"
    suffix = ".exe" if PLATFORM == "windows" else ""
    scratch = "/tmp" if PLATFORM == "macos" else None
    with fluxer_instance() as server, tempfile.TemporaryDirectory(prefix="fluxer-", dir=scratch) as data:
        env = dict(os.environ, TINYCLIENT_DIR=data, **server.environment())
        with launch(app / ("chatd" + suffix), env, "chatd.log", hidden=True):
            with launch(app / ("tinyclient" + suffix), env, "app.log") as process:
                (OUT / "app.pid").write_text(str(process.pid), encoding="utf-8")
                drive(server)


if __name__ == "__main__":
    try:
        main()
    except (OSError, RuntimeError, ValueError, StopIteration, subprocess.SubprocessError) as error:
        print(error, file=sys.stderr)
        sys.exit(1)
