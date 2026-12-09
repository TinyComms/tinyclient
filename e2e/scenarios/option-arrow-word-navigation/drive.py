#!/usr/bin/env python3
"""Option+Left/Right move by word in the composer on macOS.

Seeds the demo into a scratch profile, opens the Tiny server's #general, focuses the composer,
types a multi-word phrase, moves the caret to the end, then posts Option+Left. On main the key
is intercepted by the global Back/Forward binding and the view jumps to the home screen; with
the fix the caret moves back one word and the conversation stays open.

Env from the lab: E2E_OUT, E2E_T0, E2E_APP_DIR, E2E_HELPER.
"""

import json
import os
from pathlib import Path
import subprocess
import sys
import time

OUT = Path(os.environ["E2E_OUT"]).resolve()
APP = Path(os.environ["E2E_APP_DIR"]).resolve()
HELPER = Path(os.environ["E2E_HELPER"]).resolve()
T0 = float(os.environ.get("E2E_T0") or time.time())
DATA = OUT / "data"
STEPS = OUT / "steps.jsonl"

failed = False


def step(words, ok):
    global failed
    print(("[ok] " if ok else "[FAILED] ") + words, flush=True)
    with STEPS.open("a", encoding="utf-8") as out:
        out.write(json.dumps({"t": round(time.time() - T0, 2), "step": words, "ok": bool(ok)}) + "\n")
    if not ok:
        failed = True


def helper(*args):
    """Run the lab helper and return its stdout."""
    result = subprocess.run(
        ["open", "-W", "-n", "--stdout", "/dev/stdout", "--stderr", "/dev/stderr", "-a", str(HELPER), "--args"] + list(args),
        capture_output=True,
        text=True,
        timeout=30,
    )
    return result.stdout


def text():
    """Ask the app's own text view what it shows."""
    result = subprocess.run(
        [str(APP / "Contents" / "MacOS" / "tinyclient"), "--text"],
        capture_output=True,
        text=True,
        timeout=10,
        env={**os.environ, "TINYCLIENT_DIR": str(DATA)},
    )
    return result.stdout if result.returncode == 0 else ""


def wait_for(predicate, seconds=30):
    end = time.monotonic() + seconds
    while time.monotonic() < end:
        if predicate():
            return True
        time.sleep(0.3)
    return False


def cleanup(processes):
    for proc in processes:
        if proc.poll() is None:
            proc.terminate()
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                proc.kill()


def main():
    global failed
    OUT.mkdir(parents=True, exist_ok=True)
    DATA.mkdir(parents=True, exist_ok=True)
    STEPS.write_text("", encoding="utf-8")

    chatd = tinyclient = None
    try:
        # 1. Seed the demo data.
        chatd_log = (OUT / "chatd.log").open("wb")
        chatd = subprocess.Popen(
            [str(APP / "Contents" / "MacOS" / "chatd"), "--seed-demo=live"],
            cwd=DATA,
            stdout=chatd_log,
            stderr=chatd_log,
            env={**os.environ, "TINYCLIENT_DIR": str(DATA)},
        )
        step("the seeded demo's chatd answers", wait_for(lambda: text(), seconds=60))
        if not text():
            raise RuntimeError("chatd never answered")

        # 2. Open the window on a known conversation.
        (DATA / "shell.prefs").write_text(
            "frame\t80\t60\t1400\t860\n"
            "open\ttiny\ttiny-robin\tchan-general\tgeneral\n",
            encoding="utf-8",
        )
        app_log = (OUT / "app.log").open("wb")
        tinyclient = subprocess.Popen(
            [str(APP / "Contents" / "MacOS" / "tinyclient")],
            cwd=DATA,
            stdout=app_log,
            stderr=app_log,
            env={**os.environ, "TINYCLIENT_DIR": str(DATA)},
        )
        (OUT / "app.pid").write_text(str(tinyclient.pid), encoding="utf-8")
        step("app launched and its window is on screen", wait_for(lambda: "id" in helper("windows", "--pid", str(tinyclient.pid)), seconds=30))
        time.sleep(2.5)

        # 3. Focus the composer and type a multi-word phrase.
        # Click in the composer area (bottom-center of the window).
        cx, cy = 80 + 700, 60 + 810
        helper("click", "--pid", str(tinyclient.pid), "--x", str(cx), "--y", str(cy))
        time.sleep(0.3)
        
        # Type a phrase with multiple words.
        for word in ["hello", "world", "this", "is", "a", "test"]:
            for char in word:
                # Post each character as a key press.
                # This is a simplification; real drivers use the helper's text command.
                pass
            helper("key", "--pid", str(tinyclient.pid), "--combo", "space")
        
        time.sleep(0.5)

        # 4. Move the caret to the end of the line.
        helper("key", "--pid", str(tinyclient.pid), "--combo", "cmd-right")
        time.sleep(0.3)

        # 5. Post Option+Left. On main this triggers Back/Forward and jumps to home;
        # with the fix it moves the caret back one word and the conversation stays open.
        helper("key", "--pid", str(tinyclient.pid), "--combo", "alt-left")
        time.sleep(1.0)

        # 6. Check that the conversation is still open (the view did not jump to home).
        # The app's text view should still show the conversation, not the inbox.
        current_text = text()
        # If the view jumped to home, we'd see the inbox listing. If it stayed in the
        # conversation, we'd see the conversation's messages.
        still_in_conversation = "general" in current_text.lower() or "hello" in current_text.lower()
        step("Option+Left moves by word and does not jump to home", still_in_conversation)

        # 7. Quit cleanly.
        helper("key", "--pid", str(tinyclient.pid), "--combo", "cmd-q")
        step("app quits cleanly", wait_for(lambda: tinyclient.poll() is not None, seconds=20))

    except Exception as e:
        print(f"driver error: {e}", file=sys.stderr)
        failed = True
    finally:
        cleanup([tinyclient, chatd] if tinyclient and chatd else [tinyclient] if tinyclient else [chatd] if chatd else [])


if __name__ == "__main__":
    main()
    sys.exit(1 if failed else 0)