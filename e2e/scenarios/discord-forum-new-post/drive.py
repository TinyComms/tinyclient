#!/usr/bin/env python3
"""Create a post in a Discord forum through the real app's New Post form.

Starts the real chatd and window on a scratch profile pointed at a loopback Discord server with
one forum channel and one existing post. The app opens on the forum board. The driver clicks New
Post, fills the title and message, clicks Post, returns to the forum board, and expects the new
post to be listed beside the existing one. The loopback server records the create request.

Env from the lab: E2E_OUT, E2E_T0, E2E_APP_DIR, E2E_HELPER (macOS).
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

from fixture import ACCOUNT, FORUM, TOKEN, discord_fixture

PLATFORM = sys.argv[1] if len(sys.argv) > 1 else sys.platform
if PLATFORM == "win32":
    PLATFORM = "windows"
elif PLATFORM == "darwin":
    PLATFORM = "macos"
WINDOWS = PLATFORM == "windows"
MACOS = PLATFORM == "macos"
if not MACOS:
    import pyautogui
    pyautogui.FAILSAFE = False

OUT = Path(os.environ["E2E_OUT"]).resolve()
APP = Path(os.environ["E2E_APP_DIR"]).resolve()
T0 = float(os.environ.get("E2E_T0") or time.time())
WIDE, TALL = 1100, 760
APP_PID = None


def step(words, ok, shot=None):
    print(("[ok] " if ok else "[FAILED] ") + words, flush=True)
    row = {"t": round(time.time() - T0, 2), "step": words, "ok": bool(ok)}
    if shot is not None:
        row["shot"] = Path(shot).name
    with (OUT / "steps.jsonl").open("a", encoding="utf-8") as out:
        out.write(json.dumps(row) + "\n")
    if not ok:
        raise RuntimeError(words)


def until(predicate, seconds=30):
    end = time.monotonic() + seconds
    while time.monotonic() < end:
        value = predicate()
        if value:
            return value
        time.sleep(0.2)
    return None


def stop(process):
    if process is not None and process.poll() is None:
        process.terminate()
        try:
            process.wait(timeout=5)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait(timeout=5)


def helper(*args):
    path = OUT / "tiny-lab-helper.log"
    result = subprocess.run(
        ["open", "-W", "-n", "--stdout", str(path), "--stderr", str(path), "-a", os.environ["E2E_HELPER"], "--args",
         *map(str, args)],
        capture_output=True, text=True, check=False, timeout=60,
    )
    output = path.read_text(encoding="utf-8", errors="replace") if path.exists() else result.stderr
    if result.returncode:
        raise RuntimeError("TinyLabHelper failed: " + output[-500:])
    return output


def screenshot_path():
    return OUT / "current.png"


def screen_words(shot):
    """OCR words, with their positions in the coordinate space click() uses."""
    if MACOS:
        helper("shot", "--pid", str(APP_PID), "--out", str(shot))
        blob = shot.read_bytes()
        raw_w = int.from_bytes(blob[16:20], "big")
        raw_h = int.from_bytes(blob[20:24], "big")
        zoom = raw_w / float(WIDE)
        top = max(0, raw_h - TALL * zoom)
        def point(px, py):
            return round(px / zoom), round(py / zoom + top / zoom)
    else:
        image = pyautogui.screenshot()
        image.save(shot)
        width, height = pyautogui.size()
        scale_x, scale_y = width / image.width, height / image.height
        def point(px, py):
            return round(px * scale_x), round(py * scale_y)
    result = subprocess.run(
        ["tesseract", str(shot), "stdout", "tsv", "--psm", "6"],
        capture_output=True, check=True, text=True, encoding="utf-8",
    )
    lines = {}
    for word in csv.DictReader(io.StringIO(result.stdout), delimiter="\t"):
        text = (word.get("text") or "").casefold().strip(".,·•:;#?!“”\"'")
        if not text:
            continue
        key = (word["block_num"], word["par_num"], word["line_num"])
        x = int(word["left"]) + int(word["width"]) / 2
        y = int(word["top"]) + int(word["height"]) / 2
        lines.setdefault(key, []).append((text, *point(x, y)))
    return list(lines.values())


def occurrences(lines, phrase):
    wanted = phrase.casefold().split()
    for line in lines:
        for start in range(len(line) - len(wanted) + 1):
            span = line[start:start + len(wanted)]
            if [word[0] for word in span] == wanted:
                yield ((span[0][1] + span[-1][1]) // 2, (span[0][2] + span[-1][2]) // 2)


def locate(lines, phrase, pick="first"):
    found = list(occurrences(lines, phrase))
    if not found:
        return None
    if pick == "left":
        return min(found, key=lambda point: point[0])
    if pick == "right":
        return max(found, key=lambda point: point[0])
    if pick == "bottom":
        return max(found, key=lambda point: point[1])
    return found[0]


def expect(words, present=(), absent=(), seconds=30):
    shot = screenshot_path()
    deadline = time.monotonic() + seconds
    while True:
        lines = screen_words(shot)
        if all(locate(lines, phrase) for phrase in present) and not any(locate(lines, phrase) for phrase in absent):
            step(words, True, shot)
            return lines
        if time.monotonic() >= deadline:
            step(words + ": expected " + ", ".join(present) + ("; absent " + ", ".join(absent) if absent else ""),
                 False, shot)
        time.sleep(0.4)


def click(pid, point):
    x, y = round(point[0]), round(point[1])
    if MACOS:
        helper("click", "--pid", str(pid), "--x", x, "--y", y)
    else:
        pyautogui.click(x, y)
    time.sleep(0.4)


def press(pid, mac_combo, *parts):
    if MACOS:
        helper("key", "--pid", str(pid), "--combo", mac_combo)
    elif len(parts) == 1:
        pyautogui.press(parts[0])
    else:
        pyautogui.hotkey(*parts)
    time.sleep(0.35)


def type_text(text):
    if MACOS:
        subprocess.run(["pbcopy"], input=text, text=True, check=True)
        helper("key", "--pid", str(APP_PID), "--combo", "cmd-v")
    else:
        pyautogui.write(text, interval=0.05)
    time.sleep(0.5)


def start_visible(binary, env, log, cwd):
    stream = (OUT / log).open("wb")
    flags = 0x08000000 if WINDOWS else 0
    process = subprocess.Popen([str(binary), "--size", f"{WIDE}x{TALL}"], cwd=cwd, env=env,
                               stdout=stream, stderr=stream, stdin=subprocess.DEVNULL,
                               creationflags=flags)
    return process, stream


def main():
    global APP_PID
    OUT.mkdir(parents=True, exist_ok=True)
    (OUT / "steps.jsonl").write_text("", encoding="utf-8")
    folder = APP / "Contents" / "MacOS" if APP.suffix == ".app" else APP
    suffix = ".exe" if WINDOWS else ""
    chatd_bin, tinyclient_bin = (folder / (name + suffix) for name in ("chatd", "tinyclient"))
    if MACOS and not os.environ.get("E2E_HELPER"):
        raise RuntimeError("TinyLabHelper is needed to read the window on macOS (E2E_HELPER)")

    with discord_fixture() as server, tempfile.TemporaryDirectory(
        prefix="discord-forum-new-post-", dir="/tmp" if MACOS else None
    ) as directory:
        data = Path(directory)
        (data / "shell.prefs").write_text(
            f"frame\t80\t60\t{WIDE}\t{TALL}\n"
            "appearance\tlight\n"
            f"mode\tspace\tdiscord\t{ACCOUNT}\t4000\n"
            f"open\tdiscord\t{ACCOUNT}\t{FORUM}\thelp\n",
            encoding="utf-8",
        )
        env = {k: v for k, v in os.environ.items() if not k.startswith("TINYCLIENT_")}
        env.update(
            TINYCLIENT_DIR=str(data),
            TINYCLIENT_LOG_LEVEL="info",
            TINYCLIENT_SESSION_DISCORD=json.dumps({"token": TOKEN}),
            TINYCLIENT_DISCORD_API=f"http://127.0.0.1:{server.server_port}",
            TINYCLIENT_DISCORD_GATEWAY=f"ws://127.0.0.1:{server.server_port}/?encoding=json&v=9",
            TINYCLIENT_DISCORD_CDN=f"http://127.0.0.1:{server.server_port}/media",
        )
        chatd_log = (OUT / "chatd.log").open("wb")
        flags = 0x08000000 if WINDOWS else 0
        daemon = subprocess.Popen([str(chatd_bin)], cwd=data, env=env, stdout=chatd_log, stderr=chatd_log,
                                  stdin=subprocess.DEVNULL, creationflags=flags)
        window = None
        app_log = None
        try:
            step("chatd opens its socket", until(lambda: (data / "chat.sock").exists() or WINDOWS, 30))
            window, app_log = start_visible(tinyclient_bin, env, "app.log", data)
            APP_PID = window.pid
            (OUT / "app.pid").write_text(str(window.pid), encoding="utf-8")

            board = expect("the Discord forum board opens with its existing post",
                           ["New Post", "Existing post"], seconds=45)
            step("the window stays open", window.poll() is None)

            click(APP_PID, locate(board, "New Post"))
            modal = expect("the New Post form opens", ["New post", "Post"], seconds=10)
            type_text("Fresh post")
            message = locate(modal, "Message")
            if message is not None:
                click(APP_PID, message)
            else:
                press(APP_PID, "tab", "tab")
            type_text("Written for the forum")
            lines = screen_words(screenshot_path())
            post_button = locate(lines, "Post", pick="right")
            click(APP_PID, post_button)

            step("Discord receives the new forum thread",
                 until(lambda: server.created.is_set(), 20) is not None)
            body = server.created_body or {}
            step("the request carries the title and first message",
                 body.get("name") == "Fresh post" and (body.get("message") or {}).get("content") == "Written for the forum")

            expect("the created post opens", ["Fresh post"], seconds=15)

            # Return to the forum board through its sidebar row and see both posts listed.
            shot = screenshot_path()
            lines = screen_words(shot)
            sidebar_help = locate(lines, "help", pick="left")
            step("the forum row is visible in the sidebar", sidebar_help is not None, shot)
            click(APP_PID, sidebar_help)
            expect("the new post is listed beside the existing one at once",
                   ["Fresh post", "Existing post", "New Post"], seconds=10)
            step("the window stays open after returning to the board", window.poll() is None)
            time.sleep(2)  # Give the lab time to record the post list.
        finally:
            if window is not None:
                stop(window)
            stop(daemon)
            chatd_log.close()
            if app_log is not None:
                app_log.close()


if __name__ == "__main__":
    try:
        main()
    except (OSError, RuntimeError, ValueError, subprocess.SubprocessError) as error:
        print(error, file=sys.stderr)
        sys.exit(1)
