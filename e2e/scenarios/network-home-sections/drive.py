#!/usr/bin/env python3
"""Drive the real desktop app to fold and reorder Discord home sections.

The lab supplies a desktop build and records the display. chatd seeds invented demo data in a
scratch profile; PyAutoGUI sends mouse input and Tesseract checks the visible result.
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

import pyautogui
from PIL import Image, ImageChops

OUT = Path(os.environ["E2E_OUT"])
T0 = float(os.environ.get("E2E_T0") or time.time())
APP_DIR = Path(os.environ["E2E_APP_DIR"])
PLATFORM = sys.argv[1]


def binary(name):
    folder = APP_DIR / "Contents" / "MacOS" if PLATFORM == "macos" and APP_DIR.suffix == ".app" else APP_DIR
    return folder / (name + (".exe" if PLATFORM == "windows" else ""))


def screen(name):
    path = OUT / (name + ".png")
    image = pyautogui.screenshot()
    image.save(path)
    width, height = pyautogui.size()
    text = subprocess.run(["tesseract", str(path), "stdout", "tsv"], check=True,
                          capture_output=True, text=True, encoding="utf-8").stdout
    lines = {}
    for word in csv.DictReader(io.StringIO(text), delimiter="\t"):
        value = word["text"].strip(" .,·…:").lower()
        if not value:
            continue
        key = (word["block_num"], word["par_num"], word["line_num"])
        x = (int(word["left"]) + int(word["width"]) / 2) * width / image.width
        y = (int(word["top"]) + int(word["height"]) / 2) * height / image.height
        lines.setdefault(key, []).append((value, round(x), round(y)))
    return path, list(lines.values())


def locate(lines, phrase):
    wanted = phrase.lower().split()
    for line in lines:
        for index in range(len(line) - len(wanted) + 1):
            run = line[index:index + len(wanted)]
            if [word[0] for word in run] == wanted:
                return (round(sum(word[1] for word in run) / len(run)), run[0][2])
    return None


def step(name, ok, shot):
    with (OUT / "steps.jsonl").open("a", encoding="utf-8") as handle:
        handle.write(json.dumps({"t": round(time.time() - T0, 2), "step": name,
                                 "ok": bool(ok), "shot": shot.name}) + "\n")
    print(("[ok] " if ok else "[FAILED] ") + name, flush=True)
    if not ok:
        raise RuntimeError(name)


def wait_for(name, phrase, present=True, timeout=12):
    deadline = time.monotonic() + timeout
    while True:
        shot, lines = screen(name)
        found = bool(locate(lines, phrase))
        if found == present or time.monotonic() >= deadline:
            step(name, found == present, shot)
            return lines
        time.sleep(0.35)


def click_phrase(name, phrase):
    shot, lines = screen(name)
    point = locate(lines, phrase)
    step(name, point is not None, shot)
    if point is None:
        raise RuntimeError("could not locate " + phrase)
    pyautogui.click(*point)
    time.sleep(0.8)


def toggle_section(name, phrase):
    before, lines = screen(name + "-before")
    point = locate(lines, phrase)
    step(name + " header is visible", point is not None, before)
    if point is None:
        raise RuntimeError("could not locate " + phrase)
    width, height = pyautogui.size()
    away = (round(width * 0.9), round(height * 0.9))
    pyautogui.moveTo(*away)
    time.sleep(0.2)
    before, _ = screen(name + "-before-clean")
    pyautogui.click(*point)
    time.sleep(0.8)
    pyautogui.moveTo(*away)
    after, lines = screen(name + "-after")
    with Image.open(before) as original, Image.open(after) as changed:
        y = point[1]
        box = (0, max(0, y - 16), min(500, original.width), min(original.height, y + 16))
        visually_changed = ImageChops.difference(original.crop(box), changed.crop(box)).getbbox() is not None
    step(name + " toggles the section", visually_changed, after)
    return lines


def main():
    OUT.mkdir(parents=True, exist_ok=True)
    (OUT / "steps.jsonl").write_text("", encoding="utf-8")
    for name in ("chatd", "tinyclient"):
        if not binary(name).is_file():
            raise RuntimeError(name + " is missing from E2E_APP_DIR")

    with tempfile.TemporaryDirectory(prefix="network-home-sections-") as data:
        env = dict(os.environ, TINYCLIENT_DIR=data, TINYCLIENT_LOG_LEVEL="info")
        with (OUT / "chatd.log").open("w", encoding="utf-8") as log:
            chatd = subprocess.Popen([str(binary("chatd")), "--seed-demo=live"], cwd=data,
                                     env=env, stdout=log, stderr=subprocess.STDOUT,
                                     creationflags=0x08000000 if PLATFORM == "windows" else 0)
            app = None
            try:
                time.sleep(2)
                with (OUT / "tinyclient.log").open("w", encoding="utf-8") as log:
                    app = subprocess.Popen([str(binary("tinyclient"))], cwd=data, env=env,
                                           stdout=log, stderr=subprocess.STDOUT,
                                           creationflags=0x08000000 if PLATFORM == "windows" else 0)
                    time.sleep(3)
                    pyautogui.hotkey("command" if PLATFORM == "macos" else "ctrl", "3")
                    deadline = time.monotonic() + 60
                    initial = None
                    shot = OUT / "01-discord-home.png"
                    while time.monotonic() < deadline and app.poll() is None:
                        shot, lines = screen("01-discord-home")
                        voice = locate(lines, "In voice")
                        servers = locate(lines, "Servers")
                        dms = locate(lines, "Direct messages")
                        if voice and servers and dms:
                            initial = (shot, lines, voice, servers, dms)
                            break
                        time.sleep(0.5)
                    step("Discord home shows In voice, Servers, then Direct messages",
                         initial is not None and initial[2][1] < initial[3][1] < initial[4][1],
                         initial[0] if initial else shot)
                    if initial is None:
                        raise RuntimeError("Discord home sections did not appear")

                    toggle_section("02-fold-in-voice", "In voice")
                    toggle_section("03-reopen-in-voice", "In voice")
                    click_phrase("04-fold-direct-messages", "Direct messages")
                    wait_for("05-direct-messages-folded", "Ines Marchetti", present=False)
                    wait_for("06-servers-remain-visible", "Moss & Lichen")
                    click_phrase("07-reopen-direct-messages", "Direct messages")
                    lines = wait_for("08-direct-messages-reopened", "Ines Marchetti")
                    source = locate(lines, "Direct messages")
                    target = locate(lines, "Servers")
                    step("both section headers are visible for reordering", source is not None and target is not None,
                         screen("09-before-reorder")[0])
                    pyautogui.moveTo(*source)
                    pyautogui.mouseDown()
                    time.sleep(0.6)
                    pyautogui.moveTo(*target, duration=0.8)
                    time.sleep(0.4)
                    pyautogui.mouseUp()
                    time.sleep(1.2)
                    shot, lines = screen("10-reordered-dms")
                    servers = locate(lines, "Servers")
                    dms = locate(lines, "Direct messages")
                    step("Direct messages now appears above Servers",
                         servers is not None and dms is not None and dms[1] < servers[1], shot)

                    source = locate(lines, "In voice")
                    target = locate(lines, "Direct messages")
                    step("In voice and Direct messages are visible for reordering",
                         source is not None and target is not None,
                         screen("11-before-reorder-voice")[0])
                    pyautogui.moveTo(*source)
                    pyautogui.mouseDown()
                    time.sleep(0.6)
                    pyautogui.moveTo(*target, duration=0.8)
                    time.sleep(0.4)
                    pyautogui.mouseUp()
                    time.sleep(1.2)
                    shot, lines = screen("12-reordered-voice")
                    dms = locate(lines, "Direct messages")
                    voice = locate(lines, "In voice")
                    servers = locate(lines, "Servers")
                    step("In voice now appears between Direct messages and Servers",
                         dms is not None and voice is not None and servers is not None
                         and dms[1] < voice[1] < servers[1], shot)

                    click_phrase("13-fold-servers", "Servers")
                    wait_for("14-servers-folded", "Moss & Lichen", present=False)
                    wait_for("15-direct-messages-remain-visible", "Ines Marchetti")
            finally:
                if app is not None and app.poll() is None:
                    app.terminate()
                    try:
                        app.wait(timeout=8)
                    except subprocess.TimeoutExpired:
                        app.kill()
                        app.wait(timeout=5)
                if chatd.poll() is None:
                    chatd.terminate()
                    try:
                        chatd.wait(timeout=5)
                    except subprocess.TimeoutExpired:
                        chatd.kill()
                        chatd.wait(timeout=5)


if __name__ == "__main__":
    main()
