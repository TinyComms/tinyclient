#!/usr/bin/env python3
"""Stopping a Telegram download ends it at the piece on its way and leaves no part file behind.

Starts this build's chatd with the scripted Telegram wire (TINYCLIENT_TELEGRAM_FAKE) on an
isolated profile, steers it over its control file the way tests/telegram.rs does, and speaks
chatd's real socket. A file the user opened is asked of Telegram piece by piece; the wire holds
the first piece; the shell stops the download; the wire lets go. Then Telegram is not asked for
the rest, the part file is gone and nothing landed. Asking for the file again fetches it from
the start and it lands whole. A build from before the fix does not know the request (it answers
an error), asks Telegram for the rest of the file and keeps the part file, so this driver fails
there.

Env from the lab: E2E_OUT, E2E_T0, E2E_APP_DIR.
"""

import json
import os
import socket
import struct
import subprocess
import sys
import time

OUT = os.environ.get("E2E_OUT", "")
T0 = float(os.environ.get("E2E_T0") or time.time())
APP = os.environ.get("E2E_APP_DIR", "")

ME = "7001"
CHAT = "u7002"
SESSION = json.dumps({"user": 7001, "name": "Mira Kessler", "home": 2, "dcs": []})
# What `big-file` posts into the chat: a document Telegram serves as one piece of a megabyte
# and 64 bytes more.
FILE = "d9400"
FILE_BYTES = 1024 * 1024 + 64
# What another run of the fake, or a lab machine, may have left in the environment.
KNOBS = ("TINYCLIENT_TELEGRAM_HOLD", "TINYCLIENT_TELEGRAM_PEER_HOLD", "TINYCLIENT_TELEGRAM_MANY", "TINYCLIENT_TELEGRAM_PREMIUM")
ACCOUNT = {"network": "telegram", "account": ME}

FAILED = False
STEPS = ""


def now():
    return time.time() - T0


def step(words, ok):
    global FAILED
    if not ok:
        FAILED = True
    line = '{"t": %s, "step": "%s", "ok": %s}' % (round(now(), 1), words.replace('"', "'"), "true" if ok else "false")
    print(("[ok] " if ok else "[FAILED] ") + words, flush=True)
    if STEPS:
        with open(STEPS, "a", encoding="utf-8") as handle:
            handle.write(line + "\n")


def app_bin(app_dir):
    name = "chatd.exe" if sys.platform == "win32" else "chatd"
    if sys.platform == "darwin" and app_dir.endswith(".app"):
        return os.path.join(app_dir, "Contents", "MacOS", "chatd")
    return os.path.join(app_dir, name)


def connect(sock_path):
    """chatd's socket: a file on Unix, the matching named pipe on Windows."""
    if sys.platform == "win32":
        return open("\\\\.\\pipe\\" + sock_path, "r+b", buffering=0)
    stream = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    stream.settimeout(5)
    stream.connect(sock_path)
    return stream


def write_all(stream, data):
    view = memoryview(data)
    while view:
        written = stream.write(view)
        if not written:
            raise RuntimeError("chatd's socket took nothing")
        view = view[written:]


class Chat:
    def __init__(self, sock_path):
        self.stream = connect(sock_path)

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

    def close(self):
        try:
            self.stream.close()
        except OSError:
            pass


def main():
    global STEPS
    if not OUT or not APP:
        print("E2E_OUT and E2E_APP_DIR are required", file=sys.stderr)
        return 1
    os.makedirs(OUT, exist_ok=True)
    STEPS = os.path.join(OUT, "steps.jsonl")
    open(STEPS, "w", encoding="utf-8").close()
    binary = app_bin(APP)
    if not os.path.isfile(binary):
        step("chatd is in E2E_APP_DIR", False)
        return 1

    data = os.path.join(OUT, "data")
    os.makedirs(data, exist_ok=True)
    sock_path = os.path.join(data, "chat.sock")
    control = os.path.join(data, "telegram.ctl")
    open(control, "a", encoding="utf-8").close()
    env = os.environ.copy()
    for name in list(env):
        if name.startswith("TINYCLIENT_SESSION_") or name in KNOBS:
            del env[name]
    env["TINYCLIENT_DIR"] = data
    env["TINYCLIENT_TELEGRAM_FAKE"] = "30"
    # Yesterday's midnight UTC, as tests/telegram.rs: the Inbox leaves out a chat nobody
    # touched for thirty days.
    env["TINYCLIENT_TELEGRAM_T0"] = str(int(time.time()) // 86_400 * 86_400 - 86_400)
    # The wire holds this file's pieces until the driver says `file-go`.
    env["TINYCLIENT_TELEGRAM_FILE_HOLD"] = "1"
    env["TINYCLIENT_SESSION_TELEGRAM"] = SESSION
    kwargs = {"cwd": data, "env": env, "stdin": subprocess.DEVNULL}
    if sys.platform == "win32":
        kwargs["creationflags"] = 0x08000000
    with open(os.path.join(OUT, "chatd.out.log"), "w", encoding="utf-8") as out, open(os.path.join(OUT, "chatd.err.log"), "w", encoding="utf-8") as err:
        kwargs["stdout"] = out
        kwargs["stderr"] = err
        proc = subprocess.Popen([binary], **kwargs)
        chat = None
        try:
            deadline = time.time() + 15
            while chat is None:
                if proc.poll() is not None:
                    step("chatd stays up for the driver", False)
                    return 1
                if time.time() > deadline:
                    step("chatd opens its socket", False)
                    return 1
                try:
                    chat = Chat(sock_path)
                except OSError:
                    time.sleep(0.1)
            drive(chat, control, data)
        finally:
            if chat:
                chat.close()
            proc.kill()
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                pass
    return 1 if FAILED else 0


def key(id):
    return {"network": "telegram", "account": ME, "id": id}


def name_of(file_id):
    """The name chatd keeps a media file under: FNV-1a of its id (blobs::name_of)."""
    value = 0xCBF29CE484222325
    for byte in file_id.encode("utf-8"):
        value = ((value ^ byte) * 0x100000001B3) & 0xFFFFFFFFFFFFFFFF
    return "%016x" % value


def wait(what, chat, look, seconds=20):
    deadline = time.time() + seconds
    while time.time() < deadline:
        found = look()
        if found is not None:
            step(what, True)
            return found
        time.sleep(0.2)
    step(what, False)
    return None


def steer(control, line):
    with open(control, "a", encoding="utf-8") as handle:
        handle.write(line + "\n")


def ask(chat, request):
    try:
        return chat.ask(request)
    except Exception:
        return None


def messages(chat, id):
    answer = ask(chat, {"op": "messages", "conversation": key(id), "page": "newest", "limit": 100})
    return (answer or {}).get("messages", [])


def drive(chat, control, data):
    # The scripted wire writes what it is asked there, one line per request.
    calls = os.path.join(data, "telegram.calls")
    # Where chatd keeps the file while it downloads (blobs::path_of, with the part's extension).
    part = os.path.join(data, "media", "telegram", ME, name_of(FILE) + ".part")

    def asked(start):
        try:
            with open(calls, encoding="utf-8") as handle:
                lines = [line.strip() for line in handle]
        except OSError:
            return 0
        return sum(1 for line in lines if line.startswith(start))

    def fetch():
        answer = ask(chat, {"op": "fetch", "account": ACCOUNT, "ids": [FILE]})
        files = (answer or {}).get("files") or []
        return files[0] if files else {}

    def accounts():
        return (ask(chat, {"op": "status"}) or {}).get("accounts") or []

    status = wait("chatd answers its status", chat, lambda: ask(chat, {"op": "status"}))
    if status is None:
        return
    wait("Telegram is connected", chat, lambda: (any(a["link"] == "connected" for a in accounts()) or None))
    wait("the fake's chat is known", chat, lambda: (ask(chat, {"op": "conversation", "conversation": key("u7003")}) or {}).get("conversation"))

    # The chat is open, as the shell opens it.
    ask(chat, {"op": "watch", "watching": {"conversation": key(CHAT)}})
    wait("the chat's history is read", chat, lambda: next((m for m in messages(chat, CHAT) if m["id"] == "12"), None))

    # The file arrives, and the user opens it: Telegram is asked for its first piece, which the
    # wire holds, so this is a download in progress.
    steer(control, "big-file")
    wait("the chat holds the file", chat, lambda: next((m for m in messages(chat, CHAT) if m["id"] == "31" and m.get("attachments") and m["attachments"][0]["file"]["id"] == FILE), None))
    step("the file is not on disk when it is asked for", "path" not in fetch())
    wait("Telegram is asked for the file's first piece, which the wire holds", chat, lambda: asked("GetFile document 9400 at 0") or None)
    wait("the download keeps a part file", chat, lambda: os.path.exists(part) or None)
    pieces = asked("GetFile document 9400 at")

    # The shell stops it, as its cancel does, and the wire lets its piece go.
    answer = ask(chat, {"op": "cancel_download", "account": ACCOUNT, "id": FILE})
    step("chatd takes the request to stop the download", bool(answer) and answer.get("op") == "ok")
    steer(control, "file-go")
    wait("the part file is gone", chat, lambda: (not os.path.exists(part)) or None)
    step("Telegram is not asked for the rest of the file", asked("GetFile document 9400 at") == pieces)
    file = fetch()
    step("nothing landed and nothing failed", "path" not in file and "failed" not in file)

    # Asking for it again is a new download: it starts over and ends on disk, whole.
    def on_disk():
        return fetch().get("path") or None

    path = wait("asking for the file again lands it", chat, on_disk)
    if path is not None:
        with open(path, "rb") as handle:
            step("the file holds the bytes Telegram served", handle.read() == bytes(at % 251 for at in range(FILE_BYTES)))
    step("it was fetched from the start, as a second download", asked("GetFile document 9400 at 0") == 2)


if __name__ == "__main__":
    sys.exit(main())
