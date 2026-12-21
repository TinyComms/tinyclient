#!/usr/bin/env python3
"""Verify that --profile / TINYCLIENT_PROFILE runs chatd and tinyclient in an isolated profile directory."""

import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time


OUT = Path(os.environ["E2E_OUT"]).resolve()
APP = Path(os.environ["E2E_APP_DIR"]).resolve()
T0 = float(os.environ.get("E2E_T0") or time.time())
WINDOWS = sys.platform == "win32"
MACOS = sys.platform == "darwin"


def step(words, ok):
    print(("[ok] " if ok else "[FAILED] ") + words, flush=True)
    with (OUT / "steps.jsonl").open("a", encoding="utf-8") as out:
        out.write(json.dumps({"t": round(time.time() - T0, 2), "step": words, "ok": bool(ok)}) + "\n")
    if not ok:
        raise RuntimeError(words)


def until(predicate, seconds=25):
    end = time.monotonic() + seconds
    while time.monotonic() < end:
        if predicate():
            return True
        time.sleep(0.2)
    return False


def stop(process):
    if process.poll() is None:
        process.terminate()
        try:
            process.wait(timeout=5)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait(timeout=5)


def profile_root(base):
    if MACOS:
        return base / "Library" / "Application Support"
    return base


def run(temp_root, log):
    folder = APP / "Contents" / "MacOS" if APP.suffix == ".app" else APP
    suffix = ".exe" if WINDOWS else ""
    chatd, tinyclient = (folder / (name + suffix) for name in ("chatd", "tinyclient"))

    env = {
        k: v for k, v in os.environ.items()
        if k not in ("TINYCLIENT_DIR", "TINYCLIENT_PROFILE") and not k.startswith("TINYCLIENT_SESSION_")
    }
    env["TINYCLIENT_LOG_LEVEL"] = "info"
    env["TINYCLIENT_NOTIFY"] = "off"
    if WINDOWS:
        env["APPDATA"] = str(temp_root)
    elif MACOS:
        env["HOME"] = str(temp_root)
    else:
        env["XDG_DATA_HOME"] = str(temp_root)

    root = profile_root(temp_root)
    default_dir = root / "tinyclient"
    named_dir = root / "tinyclient-labcheck"

    bad = subprocess.run(
        [str(tinyclient), "--profile", "../bad", "--text"],
        cwd=temp_root,
        env=env,
        capture_output=True,
        text=True,
        timeout=10,
        creationflags=0x08000000 if WINDOWS else 0,
    )
    step("An invalid profile name is rejected before launch", bad.returncode != 0)

    def spawn(binary, extra_args, console=False):
        return subprocess.Popen(
            [str(binary), *extra_args],
            cwd=temp_root,
            env=env,
            stdout=log,
            stderr=log,
            creationflags=0x08000000 if WINDOWS and console else 0,
        )

    def status_text():
        result = subprocess.run(
            [str(tinyclient), "--profile", "labcheck", "--text"],
            cwd=temp_root,
            env=env,
            capture_output=True,
            text=True,
            timeout=8,
            creationflags=0x08000000 if WINDOWS else 0,
        )
        return result.stdout if result.returncode == 0 else ""

    daemon = spawn(chatd, ["--profile", "labcheck"], console=True)
    window = None
    try:
        step(
            "chatd creates the isolated profile database without touching the default folder",
            until(lambda: (named_dir / "chat.sqlite").is_file()) and not (default_dir / "chat.sqlite").exists(),
        )
        step(
            "tinyclient --profile connects to the named profile daemon",
            until(lambda: "media " in status_text()),
        )
        (OUT / "profile-status.txt").write_text(status_text(), encoding="utf-8")

        if not os.environ.get("E2E_NO_WINDOW"):
            window = spawn(tinyclient, ["--profile", "labcheck"])
            (OUT / "app.pid").write_text(str(window.pid), encoding="utf-8")
            step(
                "The named profile window opens and writes logs in its own folder",
                until(lambda: any(
                    b"tinyclient: window open" in path.read_bytes()
                    for path in named_dir.rglob("tinyclient.log")
                ), 15) and not default_dir.exists(),
            )
            time.sleep(2)
    finally:
        if window:
            stop(window)
        stop(daemon)


def main():
    OUT.mkdir(parents=True, exist_ok=True)
    (OUT / "steps.jsonl").write_text("", encoding="utf-8")
    with tempfile.TemporaryDirectory(prefix="tiny-prof-", dir=None if WINDOWS else "/tmp") as temp:
        with (OUT / "app.log").open("wb") as log:
            run(Path(temp), log)


if __name__ == "__main__":
    try:
        main()
    except (RuntimeError, OSError, subprocess.TimeoutExpired) as error:
        print(error, file=sys.stderr)
        sys.exit(1)
