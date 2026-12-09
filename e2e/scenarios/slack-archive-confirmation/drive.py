#!/usr/bin/env python3
"""Open the real app's Slack archive confirmation and check its viewport placement."""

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

from fixture import WORKSPACE, environment, slack_fixture

OUT = Path(os.environ["E2E_OUT"])
T0 = float(os.environ["E2E_T0"])
PLATFORM = sys.argv[1]


def screen_words(shot):
    image = pyautogui.screenshot()
    image.save(shot)
    width, height = pyautogui.size()
    scale_x, scale_y = width / image.width, height / image.height
    result = subprocess.run(
        ["tesseract", str(shot), "stdout", "tsv"], capture_output=True, check=True, text=True, encoding="utf-8",
    )
    lines = {}
    for word in csv.DictReader(io.StringIO(result.stdout), delimiter="\t"):
        text = word["text"].casefold().strip(".,·•:;#?!")
        if text:
            key = tuple(word[name] for name in ("block_num", "par_num", "line_num"))
            x = int(word["left"]) + int(word["width"]) / 2
            y = int(word["top"]) + int(word["height"]) / 2
            lines.setdefault(key, []).append((text, round(x * scale_x), round(y * scale_y)))
    return list(lines.values())


def matches(lines, phrase):
    wanted = phrase.casefold().split()
    for line in lines:
        for start in range(len(line) - len(wanted) + 1):
            span = line[start:start + len(wanted)]
            if [word[0] for word in span] == wanted:
                yield ((span[0][1] + span[-1][1]) // 2, span[0][2])


def expect(step, *phrases):
    shot = OUT / f"{step}.png"
    deadline = time.monotonic() + 15
    while True:
        lines = screen_words(shot)
        if all(next(matches(lines, phrase), None) for phrase in phrases):
            ok = True
            break
        if time.monotonic() >= deadline:
            ok = False
            break
        time.sleep(0.3)
    with (OUT / "steps.jsonl").open("a", encoding="utf-8") as steps:
        steps.write(json.dumps({"t": round(time.time() - T0, 2), "step": step, "ok": ok, "shot": shot.name}) + "\n")
    if not ok:
        raise RuntimeError(f"{step}: expected {', '.join(phrases)}")
    return lines


def expect_gone(step, phrase):
    shot = OUT / f"{step}.png"
    deadline = time.monotonic() + 10
    while True:
        lines = screen_words(shot)
        if not next(matches(lines, phrase), None):
            ok = True
            break
        if time.monotonic() >= deadline:
            ok = False
            break
        time.sleep(0.3)
    with (OUT / "steps.jsonl").open("a", encoding="utf-8") as steps:
        steps.write(json.dumps({"t": round(time.time() - T0, 2), "step": step, "ok": ok, "shot": shot.name}) + "\n")
    if not ok:
        raise RuntimeError(f"{step}: {phrase} is still visible")


def launch(path, env, log, hidden=False):
    flags = subprocess.CREATE_NO_WINDOW if hidden and PLATFORM == "windows" else 0
    stream = (OUT / log).open("w", encoding="utf-8")
    process = subprocess.Popen([str(path)], env=env, stdout=stream, stderr=subprocess.STDOUT, creationflags=flags)
    return process, stream


def stop(process, stream):
    if process.poll() is None:
        process.terminate()
        try:
            process.wait(timeout=5)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait(timeout=5)
    stream.close()


def drive():
    lines = expect("01-slack-workspace", WORKSPACE, "archive-fixture")
    pyautogui.rightClick(*next(matches(lines, "archive-fixture")))
    lines = expect("02-channel-menu", "Archive for everyone")
    pyautogui.click(*next(matches(lines, "Archive for everyone")))

    lines = expect("03-archive-confirmation", "archive-fixture", "Cancel", "Archive for everyone")
    title = next(matches(lines, "archive-fixture"), None)
    cancel = next(matches(lines, "Cancel"), None)
    screen_height = pyautogui.size()[1]
    centered = title is not None and cancel is not None and abs((title[1] + cancel[1]) / 2 - screen_height / 2) <= 110
    with (OUT / "steps.jsonl").open("a", encoding="utf-8") as steps:
        steps.write(json.dumps({
            "t": round(time.time() - T0, 2),
            "step": "archive confirmation is fully visible and vertically centered",
            "ok": centered,
            "shot": "03-archive-confirmation.png",
        }) + "\n")
    if cancel:
        pyautogui.click(*cancel)
    if not centered:
        raise RuntimeError("archive confirmation is not vertically centered in the app window")
    expect_gone("04-cancel-closes-confirmation", "Archive for everyone")


def main():
    OUT.mkdir(parents=True, exist_ok=True)
    (OUT / "steps.jsonl").write_text("", encoding="utf-8")
    app = Path(os.environ["E2E_APP_DIR"]).resolve()
    if PLATFORM == "macos":
        app = app / "Contents" / "MacOS"
    suffix = ".exe" if PLATFORM == "windows" else ""
    scratch = "/tmp" if PLATFORM == "macos" else None
    with slack_fixture() as port, tempfile.TemporaryDirectory(prefix="slack-archive-", dir=scratch) as data:
        env = dict(os.environ, TINYCLIENT_DIR=data, **environment(port))
        chatd, chatd_log = launch(app / ("chatd" + suffix), env, "chatd.log", hidden=True)
        try:
            tinyclient, app_log = launch(app / ("tinyclient" + suffix), env, "app.log")
            try:
                (OUT / "app.pid").write_text(str(tinyclient.pid), encoding="utf-8")
                drive()
            finally:
                stop(tinyclient, app_log)
        finally:
            stop(chatd, chatd_log)


if __name__ == "__main__":
    try:
        main()
    except (OSError, RuntimeError, ValueError, StopIteration, subprocess.SubprocessError) as error:
        print(error, file=sys.stderr)
        sys.exit(1)
