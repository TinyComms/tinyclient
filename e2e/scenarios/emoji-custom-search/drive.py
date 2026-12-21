#!/usr/bin/env python3
"""Searching the emoji picker finds a custom emoji by token order and subsequence.

Drives the real app against a loopback Slack workspace (see fixture.py) whose
catalog answers a custom ``party_parrot``. Opens the fixture channel, opens the
emoji picker with the composer's picker key, searches ``parrot party`` (the
tokens in the other order) and then ``pp`` (a subsequence), and reads the
picker footer: on the fixed build the selected result names ``:party_parrot:``;
on the build before the fix both searches match nothing and the picker shows
``No emoji match`` instead.

Env from the lab: E2E_OUT, E2E_T0, E2E_APP_DIR, E2E_HELPER (macOS). The lab
passes the platform as the first argument.
"""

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
PLATFORM = sys.argv[1] if len(sys.argv) > 1 else sys.platform
if PLATFORM == "win32":
    PLATFORM = "windows"
elif PLATFORM == "darwin":
    PLATFORM = "macos"
if PLATFORM != "macos":
    import pyautogui

APP_PID = None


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


def screen_words(shot):
    if PLATFORM == "macos":
        helper("shot", "--pid", str(APP_PID), "--out", str(shot))
        scale_x = scale_y = 1.0
    else:
        image = pyautogui.screenshot()
        image.save(shot)
        width, height = pyautogui.size()
        scale_x, scale_y = width / image.width, height / image.height
    result = subprocess.run(
        ["tesseract", str(shot), "stdout", "tsv", "--psm", "6"], capture_output=True, check=True, text=True, encoding="utf-8",
    )
    lines = {}
    for word in csv.DictReader(io.StringIO(result.stdout), delimiter="\t"):
        text = (word.get("text") or "").casefold().strip(".,·•:;#?!“”\"")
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
    print(("[ok] " if ok else "[FAILED] ") + step, flush=True)
    if not ok:
        raise RuntimeError(step)


def expect(step, present=(), absent=(), seconds=20):
    shot = OUT / f"{step}.png"
    deadline = time.monotonic() + seconds
    while True:
        lines = screen_words(shot)
        if all(next(matches(lines, phrase), None) for phrase in present) and not any(
            next(matches(lines, phrase), None) for phrase in absent
        ):
            record(step, True, shot)
            return lines
        if time.monotonic() >= deadline:
            record(step + ": expected " + ", ".join(present) + ("; absent " + ", ".join(absent) if absent else ""), False, shot)
        time.sleep(0.4)


def key(combo, *parts):
    """One keystroke. `combo` is the mac helper's name; `parts` are pyautogui's."""
    if PLATFORM == "macos":
        helper("key", "--pid", str(APP_PID), "--combo", combo)
    elif len(parts) == 1:
        pyautogui.press(parts[0])
    else:
        pyautogui.hotkey(*parts)
    time.sleep(0.35)


def type_text(text):
    if PLATFORM == "macos":
        for char in text:
            helper("key", "--pid", str(APP_PID), "--combo", "space" if char == " " else char)
            time.sleep(0.05)
    else:
        pyautogui.write(text, interval=0.05)
    time.sleep(0.5)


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

    lines = expect("01-slack-workspace", [WORKSPACE])
    if not next(matches(lines, channel), None):
        pyautogui.click(*next(matches(lines, WORKSPACE)))
    lines = expect("02-slack-channel", [channel])
    pyautogui.click(*next(matches(lines, channel)))


def main():
    global APP_PID
    OUT.mkdir(parents=True, exist_ok=True)
    (OUT / "steps.jsonl").write_text("", encoding="utf-8")
    app_dir = Path(os.environ["E2E_APP_DIR"]).resolve()
    if PLATFORM == "macos":
        app_dir = app_dir / "Contents" / "MacOS"
    suffix = ".exe" if PLATFORM == "windows" else ""
    scratch = "/tmp" if PLATFORM == "macos" else None
    with slack_fixture() as (port, catalog_requested), tempfile.TemporaryDirectory(prefix="emoji-search-", dir=scratch) as data:
        env = dict(os.environ, TINYCLIENT_DIR=data, **environment(port))
        chatd, chatd_log = start(app_dir / ("chatd" + suffix), env, "chatd.log", hidden=True, cwd=data)
        try:
            app, app_log = start(app_dir / ("tinyclient" + suffix), env, "app.log", cwd=data)
            APP_PID = app.pid
            try:
                (OUT / "app.pid").write_text(str(app.pid), encoding="utf-8")
                open_message(app, "emoji-fixture")
                expect("03-message-text", ["Custom emoji"], absent=["party_parrot"])
                # The composer's picker key (secondary-e) opens the emoji picker on its
                # search field; its placeholder proves the picker is up and focused.
                key("cmd-e", "command" if PLATFORM == "macos" else "ctrl", "e")
                expect("04-emoji-picker-open", ["Search emoji"])
                # The picker asks the workspace for its emoji catalog when it opens.
                record("the picker asked the workspace for its emoji catalog", catalog_requested.wait(timeout=20))
                time.sleep(2)
                for step, query in (
                    ("05-tokens-in-any-order-find-the-custom", "parrot party"),
                    ("06-subsequence-finds-the-custom", "pp"),
                ):
                    type_text(query)
                    # Down into the grid: the footer names the selected (first) result.
                    key("down", "down")
                    expect(step, ["party_parrot"], absent=["No emoji match"])
                    # Back up off the grid to the search field, then clear it.
                    key("up", "up")
                    key("cmd-a", "command" if PLATFORM == "macos" else "ctrl", "a")
                    key("backspace", "backspace")
                    time.sleep(0.8)
                key("esc", "esc")
                record("the window stays open", app.poll() is None)
                time.sleep(2)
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
