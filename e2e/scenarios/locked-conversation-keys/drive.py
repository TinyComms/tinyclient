#!/usr/bin/env python3
"""After opening a read-only conversation the quick switcher still opens on its chord.

Seeds the demo, opens its read-only Discord announcements channel the way shell.prefs does at
launch, reads the screen to see the locked bar, posts the quick switcher chord (Cmd-K, Win-K or
Super-K), and reads the screen again: with the fix the switcher opens and its placeholder is on
screen. On a build that aims the composer at a locked conversation and focuses the input that is
not drawn, the chord goes to an element outside the tree, the switcher never opens, the second
screen has no placeholder, and this driver fails there.

Env from the lab: E2E_OUT, E2E_T0, E2E_APP_DIR.
"""

import json
import os
from pathlib import Path
import re
import socket
import struct
import subprocess
import sys
import time

import pyautogui

OUT = Path(os.environ["E2E_OUT"]).resolve()
APP = Path(os.environ["E2E_APP_DIR"]).resolve()
T0 = float(os.environ.get("E2E_T0") or time.time())
DATA = OUT / "data"
STEPS = OUT / "steps.jsonl"

WINDOWS = sys.platform == "win32"
MODIFIER = {"darwin": "command", "win32": "winleft"}.get(sys.platform, "super_l")
BAR = "not post in it"
# The switcher's placeholder words; the sidebar's "Jump to..." field and the Conversation
# menu are on every screen, so neither alone says the switcher is open.
SWITCHER = "person or a server"

failed = False


def now():
    return time.time() - T0


def step(words, ok):
    global failed
    print(("[ok] " if ok else "[FAILED] ") + words, flush=True)
    with STEPS.open("a", encoding="utf-8") as out:
        out.write(json.dumps({"t": round(now(), 2), "step": words, "ok": bool(ok)}) + "\n")
    if not ok:
        failed = True


def binaries(app_dir):
    if sys.platform == "win32":
        return os.path.join(app_dir, "chatd.exe"), os.path.join(app_dir, "tinyclient.exe")
    if sys.platform == "darwin" and app_dir.endswith(".app"):
        mac = os.path.join(app_dir, "Contents", "MacOS")
        return os.path.join(mac, "chatd"), os.path.join(mac, "tinyclient")
    return os.path.join(app_dir, "chatd"), os.path.join(app_dir, "tinyclient")


def chat_pipes():
    """The chat pipes open on this Windows machine right now: `tinyclient-` and sixteen hex
    digits, the name chatd hashes out of its `chat.sock` path."""
    chat_pipe = re.compile(r"tinyclient-[0-9a-f]{16}$")
    return {name for name in os.listdir("\\\\.\\pipe\\") if chat_pipe.match(name)}


def served_by(stream):
    """The process id of the program serving a named pipe, None when Windows will not say."""
    import ctypes

    pid = ctypes.c_ulong()
    length = ctypes.c_ulong(ctypes.sizeof(pid))
    ok = ctypes.windll.kernel32.GetNamedPipeServerProcessIdW(stream._handle, ctypes.byref(pid), ctypes.byref(length))
    return pid.value if ok else None


class UnixStream:
    """The AF_UNIX socket with the read/write face the Windows pipe file already has."""

    def __init__(self, sock):
        self.sock = sock

    def write(self, data):
        return self.sock.send(data)

    def read(self, count):
        return self.sock.recv(count)


def connect(data, pid, seen):
    """chatd's own socket, the one it opened for this run and no other."""
    if not WINDOWS:
        stream = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        stream.settimeout(5)
        stream.connect(os.path.join(data, "chat.sock"))
        return UnixStream(stream)
    for name in chat_pipes() - seen:
        try:
            stream = open("\\\\.\\pipe\\" + name, "r+b", buffering=0)
        except OSError:
            continue
        if served_by(stream) == pid:
            return stream
        seen.add(name)
        stream.close()
    raise OSError("chatd has not opened its pipe yet")


def write_all(stream, data):
    view = memoryview(data)
    while view:
        written = stream.write(view)
        if not written:
            raise RuntimeError("chatd's socket took nothing")
        view = view[written:]


class Chat:
    def __init__(self, data, pid, seen):
        self.stream = connect(data, pid, seen)

    def ask(self, request):
        body = json.dumps(request, separators=(",", ":")).encode()
        write_all(self.stream, struct.pack("!I", len(body)) + body)
        head = b""
        while len(head) < 4:
            got = self.stream.read(4 - len(head))
            if not got:
                raise RuntimeError("chatd closed its socket")
            head += got
        length = struct.unpack("!I", head)[0]
        if length > 1024 * 1024:
            raise RuntimeError("answer exceeds the protocol size limit")
        chunks = b""
        while len(chunks) < length:
            got = self.stream.read(length - len(chunks))
            if not got:
                raise RuntimeError("chatd closed its socket mid-frame")
            chunks += got
        return json.loads(chunks)


def wait_until(limit, predicate):
    end = time.time() + limit
    while time.time() < end:
        if predicate():
            return True
        time.sleep(0.2)
    return False


def stop(proc):
    if proc is None or proc.poll() is not None:
        return
    proc.terminate()
    try:
        proc.wait(timeout=5)
    except subprocess.TimeoutExpired:
        proc.kill()


def read_screen(name):
    """The words on the screen right now, lowercased."""
    path = OUT / (name + ".png")
    pyautogui.screenshot().save(path)
    result = subprocess.run(["tesseract", str(path), "stdout"], capture_output=True, text=True, timeout=60)
    return result.stdout.lower() if result.returncode == 0 else ""


def window_open(window):
    """True once the window's own log says its window is open and the program is still up."""
    if window.poll() is not None:
        return False
    try:
        with open(DATA / "logs" / "tinyclient.log", "rb") as handle:
            return b"tinyclient: window open" in handle.read()
    except OSError:
        return False


def main():
    OUT.mkdir(parents=True, exist_ok=True)
    DATA.mkdir(parents=True, exist_ok=True)
    STEPS.write_text("", encoding="utf-8")
    chatd = window = None
    try:
        chatd_bin, tinyclient_bin = binaries(str(APP))
        env = {**os.environ, "TINYCLIENT_DIR": str(DATA)}
        kwargs = {"cwd": str(DATA), "env": env, "stdin": subprocess.DEVNULL}
        if WINDOWS:
            kwargs["creationflags"] = 0x08000000
        seen = chat_pipes() if WINDOWS else set()
        with (OUT / "chatd.log").open("wb") as log:
            kwargs["stdout"] = log
            kwargs["stderr"] = log
            chatd = subprocess.Popen([chatd_bin, "--seed-demo"], **kwargs)
            chat = None
            for _ in range(150):
                try:
                    chat = Chat(str(DATA), chatd.pid, seen)
                    break
                except OSError:
                    time.sleep(0.2)
            step("the seeded demo's chatd answers", chat is not None)
            if chat is None:
                return 1
            found = None
            for _ in range(50):
                answer = chat.ask({"op": "find", "network": "discord", "query": "announcements", "limit": 80})
                rows = (answer or {}).get("conversations", [])
                found = next((row for row in rows if row.get("title") == "announcements" and row.get("read_only")), None)
                if found is not None:
                    break
                time.sleep(0.2)
            step("the demo's Discord announcements channel is read-only", found is not None)
            if found is None:
                return 1
            key = found["key"]
            (DATA / "shell.prefs").write_text(
                "frame\t80\t60\t1400\t860\n"
                f"open\t{key['network']}\t{key['account']}\t{key['id']}\tannouncements\n",
                encoding="utf-8",
            )
            with (OUT / "app.log").open("wb") as log:
                kwargs["stdout"] = log
                kwargs["stderr"] = log
                window = subprocess.Popen([tinyclient_bin], **kwargs)
                (OUT / "app.pid").write_text(str(window.pid), encoding="utf-8")
                step("the app opens on the read-only conversation", wait_until(45, lambda: window_open(window)))
                time.sleep(2.5)
                screen = read_screen("01-locked")
                step("the screen says the conversation can be read but not posted in", BAR in screen)
                # The chord, posted twice in case the window was not yet the key window
                # when the first went out. On a build with the bug the keys are dead, so
                # neither posting opens the switcher and the step stays red.
                for _ in range(2):
                    pyautogui.hotkey(MODIFIER, "k")
                    time.sleep(1.5)
                    screen = read_screen("02-switcher")
                    if SWITCHER in screen:
                        break
                step("the quick switcher opens over the read-only conversation", SWITCHER in screen)
                step("the window stays open", window.poll() is None)
    finally:
        stop(window)
        stop(chatd)
    return 1 if failed else 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except Exception as err:
        print(f"driver failed: {err}", file=sys.stderr)
        sys.exit(1)