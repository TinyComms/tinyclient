#!/usr/bin/env python3
"""A Discord GIF search result downloads from Klipy and reaches the picker's media cache.

Starts the real chatd and window on a scratch profile pointed at a loopback Discord. The
fixture's GIF search answer names a public Klipy GIF. The driver asks chatd for the GIF catalog,
then fetches the returned media and expects a real GIF file on disk. On the old host allowlist
chatd refuses the address and reports why instead. Never signs in to Discord.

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

from fixture import ACCOUNT, CONVERSATION, GIF_PAGE, TOKEN, discord_fixture

OUT = Path(os.environ["E2E_OUT"]).resolve()
APP = Path(os.environ["E2E_APP_DIR"]).resolve()
T0 = float(os.environ.get("E2E_T0") or time.time())
WINDOWS = sys.platform == "win32"


def step(words, ok):
    print(("[ok] " if ok else "[FAILED] ") + words, flush=True)
    with (OUT / "steps.jsonl").open("a", encoding="utf-8") as out:
        out.write(json.dumps({"t": round(time.time() - T0, 2), "step": words, "ok": bool(ok)}) + "\n")
    if not ok:
        raise RuntimeError(words)


def until(predicate, seconds=30):
    end = time.monotonic() + seconds
    while time.monotonic() < end:
        value = predicate()
        if value:
            return value
        time.sleep(0.3)
    return None


def stop(process):
    if process is not None and process.poll() is None:
        process.terminate()
        try:
            process.wait(timeout=5)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait(timeout=5)


def chat_pipes():
    chat_pipe = re.compile(r"tinyclient-[0-9a-f]{16}$")
    return {name for name in os.listdir("\\\\.\\pipe\\") if chat_pipe.match(name)}


def served_by(stream):
    import ctypes
    pid = ctypes.c_ulong()
    length = ctypes.c_ulong(ctypes.sizeof(pid))
    ok = ctypes.windll.kernel32.GetNamedPipeServerProcessIdW(stream._handle, ctypes.byref(pid), ctypes.byref(length))
    return pid.value if ok else None


class UnixStream:
    def __init__(self, sock):
        self.sock = sock

    def write(self, data):
        return self.sock.send(data)

    def read(self, count):
        return self.sock.recv(count)


def connect(data, pid, seen):
    if not WINDOWS:
        stream = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        stream.settimeout(10)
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


def window_open(window, data):
    if window.poll() is not None:
        return False
    try:
        with open(data / "logs" / "tinyclient.log", "rb") as handle:
            return b"tinyclient: window open" in handle.read()
    except OSError:
        return False


def main():
    OUT.mkdir(parents=True, exist_ok=True)
    (OUT / "steps.jsonl").write_text("", encoding="utf-8")
    data = OUT / "data"
    data.mkdir(parents=True, exist_ok=True)
    (data / "shell.prefs").write_text(
        "frame\t80\t60\t1100\t720\n"
        f"open\tdiscord\t{ACCOUNT}\t{CONVERSATION}\tWave Chat\n",
        encoding="utf-8",
    )
    folder = APP / "Contents" / "MacOS" if APP.suffix == ".app" else APP
    suffix = ".exe" if WINDOWS else ""
    chatd_bin, tinyclient_bin = (folder / (name + suffix) for name in ("chatd", "tinyclient"))
    env = {k: v for k, v in os.environ.items() if not k.startswith("TINYCLIENT_")}
    hidden = 0x08000000 if WINDOWS else 0

    with discord_fixture() as port:
        env.update(
            TINYCLIENT_DIR=str(data),
            TINYCLIENT_LOG_LEVEL="info",
            TINYCLIENT_SESSION_DISCORD=json.dumps({"token": TOKEN}),
            TINYCLIENT_DISCORD_API=f"http://127.0.0.1:{port}",
            TINYCLIENT_DISCORD_GATEWAY=f"ws://127.0.0.1:{port}/?encoding=json&v=9",
            TINYCLIENT_DISCORD_CDN=f"http://127.0.0.1:{port}/media",
        )
        with (OUT / "chatd.log").open("wb") as chatd_log, (OUT / "app.log").open("wb") as app_log:
            seen = chat_pipes() if WINDOWS else set()
            daemon = subprocess.Popen([str(chatd_bin)], cwd=data, env=env, stdout=chatd_log, stderr=chatd_log,
                                      stdin=subprocess.DEVNULL, creationflags=hidden)
            window = None
            try:
                chat = False
                for _ in range(150):
                    if daemon.poll() is not None:
                        break
                    try:
                        chat = Chat(str(data), daemon.pid, seen)
                        break
                    except OSError:
                        time.sleep(0.2)
                step("the loopback Discord's chatd answers", chat is not False)
                if chat is False:
                    return

                window = subprocess.Popen([str(tinyclient_bin)], cwd=data, env=env, stdout=app_log, stderr=app_log,
                                          stdin=subprocess.DEVNULL, creationflags=hidden)
                (OUT / "app.pid").write_text(str(window.pid), encoding="utf-8")
                step("the window opens on the Discord conversation", until(lambda: window_open(window, data), seconds=45))
                step("the window stays open", window.poll() is None)

                account = {"network": "discord", "account": ACCOUNT}

                def catalog_item():
                    answer = chat.ask({"op": "catalog", "account": account, "kind": "gifs",
                                       "query": "both", "refresh": False})
                    if answer.get("op") != "catalog":
                        return None
                    for item in answer.get("items") or []:
                        if item.get("id") == GIF_PAGE and item.get("file"):
                            return item
                    return None

                item = until(catalog_item, seconds=30)
                step("the GIF search offers the Klipy result", item is not None)
                if item is None:
                    return
                file_id = item["file"]["id"]

                def media():
                    answer = chat.ask({"op": "fetch", "account": account, "ids": [file_id]})
                    files = (answer or {}).get("files") or []
                    if not files:
                        return None
                    file = files[0]
                    return file if file.get("path") or file.get("failed") else None

                landed = until(media, seconds=30)
                step("chatd fetches the GIF from Klipy instead of refusing its host",
                     landed is not None and bool(landed.get("path")) and not landed.get("failed"))
                if landed is None or not landed.get("path"):
                    return
                gif = Path(landed["path"])
                header = gif.read_bytes()[:6] if gif.exists() else b""
                step("the cached file is a GIF", header in (b"GIF87a", b"GIF89a"))
                time.sleep(3)  # Give the lab time to record the conversation.
            finally:
                stop(window)
                stop(daemon)
    time.sleep(1)


if __name__ == "__main__":
    try:
        main()
    except Exception as error:
        print(f"[FAILED] {error}", flush=True)
        sys.exit(1)
