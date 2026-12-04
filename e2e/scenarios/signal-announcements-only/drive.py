#!/usr/bin/env python3
"""A Signal group where only admins send is read-only for everyone who is not an admin.

Starts this build's chatd with the scripted Signal wire (TINYCLIENT_SIGNAL_FAKE), steers it
over its control file the way tests/signal.rs does, and speaks chatd's real socket: a member
who is not an admin gets a read-only row that says "Only admins can send messages", a send is
refused in those words, and being taken out and added back leaves the row read-only until they
are made an admin. A build from before the fix opens the composer again when the member is
added back, so this driver fails there.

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

ME = "a1a1a1a1-0000-4000-8000-000000000001"
SESSION = json.dumps({"aci": ME, "name": "Ada Quill", "vault": "00"})
CLUB = "g." + "5a175a175a175a175a175a175a175a175a175a175a175a175a175a175a175a17"
REASON = "Only admins can send messages"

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
    control = os.path.join(data, "signal.ctl")
    open(control, "a", encoding="utf-8").close()
    env = os.environ.copy()
    env["TINYCLIENT_DIR"] = data
    env["TINYCLIENT_SIGNAL_FAKE"] = "1"
    env["TINYCLIENT_SESSION_SIGNAL"] = SESSION
    env.pop("TINYCLIENT_SESSION_DISCORD", None)
    env.pop("TINYCLIENT_SESSION_SLACK", None)
    env.pop("TINYCLIENT_SESSION_TELEGRAM", None)
    env.pop("TINYCLIENT_SESSION_TEAMS", None)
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
            drive(chat, control)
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
    return {"network": "signal", "account": ME, "id": id}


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


def conversation(chat, id):
    answer = ask(chat, {"op": "conversation", "conversation": key(id)})
    return (answer or {}).get("conversation")


def messages(chat, id):
    answer = ask(chat, {"op": "messages", "conversation": key(id), "page": "newest", "limit": 100})
    return (answer or {}).get("messages", [])


def drive(chat, control):
    status = wait("chatd answers its status", chat, lambda: ask(chat, {"op": "status"}))
    if status is None:
        return
    wait("Signal is connected", chat, lambda: (any(a["link"] == "connected" for a in ask(chat, {"op": "status"})["accounts"]) or None))
    wait("the fake's group is known", chat, lambda: conversation(chat, CLUB) and True)

    def locked():
        row = conversation(chat, CLUB)
        return row if row and row.get("read_only") else None

    def line(text):
        return next((m for m in messages(chat, CLUB) if m.get("kind") == {"kind": "system"} and m.get("text") == text), None)

    def refuses(client_id):
        answer = ask(chat, {"op": "send", "conversation": key(CLUB), "client_id": client_id, "text": "Hello?"}) or {}
        return answer.get("op") == "error" and answer.get("code") == "refused" and answer.get("detail") == REASON

    # No longer an admin: the rights to manage the group go with the role.
    steer(control, "group-role me member")
    wait("the member is no admin", chat, lambda: (not (conversation(chat, CLUB) or {}).get("rights", {}).get("manage_members")) or None)

    # Only admins may send: the row says so, and a send is refused in the same words.
    steer(control, "group-access announcements=on")
    wait("the group is read-only for a member who is not an admin", chat, locked)
    row = conversation(chat, CLUB) or {}
    step("the row says only admins can send", row.get("read_only_reason") == REASON)
    step("a send is refused in those words", refuses("ann-1"))

    # Taken out, then added back by an admin: the group is as it was, and so is the row.
    steer(control, "group-leave")
    wait("the line that says the member is out", chat, lambda: line("You are no longer in this group"))
    steer(control, "group-rejoin")
    wait("the line that says the member is back", chat, lambda: line("You joined the group"))
    row = conversation(chat, CLUB) or {}
    step("being added back leaves the group read-only", bool(row.get("read_only")))
    step("the row still says only admins can send", row.get("read_only_reason") == REASON)
    step("a send is still refused", refuses("ann-2"))

    # An admin may send.
    steer(control, "group-role me admin")
    wait("an admin may send again", chat, lambda: ((conversation(chat, CLUB) or {}).get("read_only") in (None, False)) or None)
    answer = ask(chat, {"op": "send", "conversation": key(CLUB), "client_id": "ann-3", "text": "Admin announcement"}) or {}
    step("an admin's send is taken", answer.get("op") == "sent")


if __name__ == "__main__":
    sys.exit(main())
