#!/usr/bin/env python3
"""Open a real Slack message and prove its unfetched custom emoji is requested."""

import csv
import io
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time

from fixture import WORKSPACE, environment, slack_fixture

OUT = Path(os.environ["E2E_OUT"])
T0 = float(os.environ["E2E_T0"])
PLATFORM = sys.argv[1]
if PLATFORM != "macos":
    import pyautogui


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


def record(step, ok, shot=None):
    row = {"t": round(time.time() - T0, 2), "step": step, "ok": bool(ok)}
    if shot is not None:
        row["shot"] = Path(shot).name
    with (OUT / "steps.jsonl").open("a", encoding="utf-8") as steps:
        steps.write(json.dumps(row) + "\n")
    if not ok:
        raise RuntimeError(step)


def expect(step, *phrases):
    shot = OUT / f"{step}.png"
    deadline = time.monotonic() + 15
    while True:
        lines = screen_words(shot)
        if all(next(matches(lines, phrase), None) for phrase in phrases):
            record(step, True, shot)
            return lines
        if time.monotonic() >= deadline:
            record(step + ": expected " + ", ".join(phrases), False, shot)
        time.sleep(0.3)


def helper(*args):
    path = OUT / "tiny-lab-helper.log"
    result = subprocess.run(
        ["open", "-W", "-n", "--stdout", str(path), "--stderr", str(path), "-a", os.environ["E2E_HELPER"], "--args", *args],
        capture_output=True, text=True, check=False,
    )
    output = path.read_text(encoding="utf-8", errors="replace") if path.exists() else result.stderr
    if result.returncode:
        raise RuntimeError("TinyLabHelper failed: " + output[-500:])
    return output


def start(path, env, log, hidden=False, cwd=None):
    flags = subprocess.CREATE_NO_WINDOW if hidden and PLATFORM == "windows" else 0
    stream = (OUT / log).open("w", encoding="utf-8")
    process = subprocess.Popen([str(path)], env=env, stdout=stream, stderr=subprocess.STDOUT, creationflags=flags, cwd=cwd)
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


def open_message(app, channel):
    if PLATFORM == "macos":
        visible = False
        for _ in range(100):
            if app.poll() is not None:
                break
            if '"id"' in helper("windows", "--pid", str(app.pid)):
                visible = True
                break
            time.sleep(0.2)
        record("app window is visible to TinyLabHelper", visible)
        # The fixture has exactly one channel, so the first inbox row is the intended message.
        helper("key", "--pid", str(app.pid), "--combo", "alt-down")
        return

    lines = expect("01-slack-workspace", WORKSPACE)
    if not next(matches(lines, channel), None):
        pyautogui.click(*next(matches(lines, WORKSPACE)))
    lines = expect("02-slack-channel", channel)
    pyautogui.click(*next(matches(lines, channel)))


def await_emoji_fetch(requested):
    shot = OUT / "03-custom-emoji-requested.png"
    deadline = time.monotonic() + 20
    while time.monotonic() < deadline:
        if PLATFORM == "macos":
            if requested.is_set():
                record("message view requested the not-yet-fetched emoji image", True)
                return
        else:
            lines = screen_words(shot)
            placeholder = any(word[0] == "prfix" for line in lines for word in line)
            if requested.is_set() and not placeholder:
                record("message view fetched the emoji and replaced its :name: placeholder", True, shot)
                return
        time.sleep(0.3)
    if PLATFORM == "macos":
        record("message view requested the not-yet-fetched emoji image", False)
    record("message view fetched the emoji and replaced its :name: placeholder", False, shot if PLATFORM != "macos" else None)


def main():
    OUT.mkdir(parents=True, exist_ok=True)
    (OUT / "steps.jsonl").write_text("", encoding="utf-8")
    app_dir = Path(os.environ["E2E_APP_DIR"]).resolve()
    if PLATFORM == "macos":
        app_dir = app_dir / "Contents" / "MacOS"
    suffix = ".exe" if PLATFORM == "windows" else ""
    scratch = "/tmp" if PLATFORM == "macos" else None
    with slack_fixture() as (port, emoji_requested), tempfile.TemporaryDirectory(prefix="slack-emoji-", dir=scratch) as data:
        env = dict(os.environ, TINYCLIENT_DIR=data, **environment(port))
        chatd, chatd_log = start(app_dir / ("chatd" + suffix), env, "chatd.log", hidden=True, cwd=data)
        try:
            app, app_log = start(app_dir / ("tinyclient" + suffix), env, "app.log", cwd=data)
            try:
                (OUT / "app.pid").write_text(str(app.pid), encoding="utf-8")
                open_message(app, "emoji-fixture")
                if PLATFORM != "macos":
                    expect("02-message-text", "Custom emoji")
                await_emoji_fetch(emoji_requested)
            finally:
                stop(app, app_log)
        finally:
            stop(chatd, chatd_log)


if __name__ == "__main__":
    try:
        main()
    except (OSError, RuntimeError, ValueError, StopIteration, subprocess.SubprocessError) as error:
        print(error, file=sys.stderr)
        sys.exit(1)
