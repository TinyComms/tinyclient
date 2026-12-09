#!/usr/bin/env python3
"""The read receipts and typing a Signal phone shared are kept over a chatd restart.

Starts this build's chatd with the scripted Signal wire (TINYCLIENT_SIGNAL_FAKE), steers it
over its control file the way tests/signal.rs does, and speaks chatd's real socket. The phone
shares its settings at the first connect (read receipts on, typing on), then is away for one
restart (an empty signal.phone-away), so it says nothing at the next connect. A read now asks
the wire for "read receipts=true", a typing signal goes out, and a message sent here does not
say "Read receipts are off". The phone's word is kept under signal/<account>.settings, and when
the phone answers later with receipts off, no receipt goes out. A build from before the fix
forgets the settings with its memory: the read goes out as "receipts=false", no typing signal
is sent, the message says the receipts are off and nothing is kept, so this driver fails there.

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
GRACE = "b2b2b2b2-0000-4000-8000-000000000002"
GROUP = "g.5a175a175a175a175a175a175a175a175a175a175a175a175a175a175a175a17"
SESSION = json.dumps({"aci": ME, "name": "Ada Quill", "vault": "00"})
T0MS = 1_791_892_800_000
FIRST = 1_000
SECOND = 2_000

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


def stored(chat):
    """What the conversation with Grace holds, as chatd pages it to the shell."""
    answer = ask(chat, {"op": "messages", "conversation": key(GRACE), "page": "newest", "limit": 100})
    return (answer or {}).get("messages", [])


def lines(path):
    """A file the scripted wire appends to, as it stands. Empty until there is one."""
    try:
        with open(path, encoding="utf-8") as handle:
            return handle.read().splitlines()
    except OSError:
        return []


def json_file(path):
    """A JSON file's content, or None until it is there and reads."""
    try:
        with open(path, encoding="utf-8") as handle:
            return json.load(handle)
    except (OSError, ValueError):
        return None


def launch(binary, kwargs, stem, sock_path):
    """chatd on the scratch directory, once its socket answers: (process, Chat, its logs)."""
    out = open(os.path.join(OUT, stem + ".out.log"), "w", encoding="utf-8")
    err = open(os.path.join(OUT, stem + ".err.log"), "w", encoding="utf-8")
    proc = subprocess.Popen([binary], stdout=out, stderr=err, **kwargs)
    chat = None
    deadline = time.time() + 15
    while chat is None:
        if proc.poll() is not None:
            step("chatd stays up for the driver", False)
            break
        if time.time() > deadline:
            step("chatd opens its socket", False)
            break
        try:
            chat = Chat(sock_path)
        except OSError:
            time.sleep(0.1)
    return proc, chat, (out, err)


def stop(proc, chat, logs, sock_path):
    """chatd off, and gone before anything starts again on its directory."""
    if chat:
        chat.close()
    proc.kill()
    try:
        proc.wait(timeout=5)
    except subprocess.TimeoutExpired:
        pass
    for log in logs:
        log.close()
    if sys.platform != "win32" and os.path.exists(sock_path):
        os.remove(sock_path)


def connected(chat, words):
    return wait(words, chat, lambda: link_is(chat, "connected") or None) is not None


def link_is(chat, state):
    """True when a Signal account's link is `state` right now."""
    return any(account["link"] == state for account in (ask(chat, {"op": "status"}) or {}).get("accounts", []))


def unread(chat, count):
    """None until Grace's row counts `count` unread messages."""
    row = conversation(chat, GRACE) or {}
    return row.get("unread") == count or None


def before_restart(chat, control, data):
    wait("chatd answers its status", chat, lambda: ask(chat, {"op": "status"}))
    if not connected(chat, "Signal is connected"):
        return
    wait("the fake's group is known", chat, lambda: conversation(chat, GROUP))

    # Grace writes. The settings came with the connect, before her message did.
    steer(control, "incoming grace %d Still on for Tuesday?" % (T0MS + FIRST))
    wait("Grace's message is stored, unread", chat, lambda: unread(chat, 1))


def after_restart(chat, control, data):
    calls = os.path.join(data, "signal.calls")
    kept = os.path.join(data, "signal", ME + ".settings")
    connected(chat, "Signal is connected again, with the phone away")

    # The phone said nothing at this connect, so the read goes out as it last said: with a receipt.
    first = "%d-%s" % (T0MS + FIRST, GRACE)
    step("marking Grace's message read is taken", ask(chat, {"op": "mark_read", "conversation": key(GRACE), "message_id": first}) == {"op": "ok"})
    heard = wait("chatd tells Signal the message is read", chat, lambda: next((c for c in lines(calls) if c.startswith("read receipts=") and c.endswith(" " + first)), None))
    step("the read carries a receipt, as the phone last said (%s)" % heard, heard == "read receipts=true " + first)

    ask(chat, {"op": "typing", "conversation": key(GRACE)})
    wait("a typing signal goes out", chat, lambda: next((c for c in lines(calls) if c == "typing %s started" % GRACE), None))

    ask(chat, {"op": "send", "conversation": key(GRACE), "client_id": "kept-1", "text": "Tuesday, then"})
    # Read back, as the shell does: the answer to the send does not carry the note.
    ours = wait("the message sent now is in the conversation", chat, lambda: next((m for m in stored(chat) if m.get("client_id") == "kept-1" and m.get("id") != "kept-1"), None))
    note = (ours or {}).get("receipt_note")
    step("a message sent now does not say the receipts are off (it says: %r)" % note, ours is not None and not note)

    said = wait("the phone's last word is kept", chat, lambda: json_file(kept), seconds=5)
    step("what is kept says receipts and typing are on (%s)" % said, bool(said) and said.get("read_receipts") is True and said.get("typing") is True)

    # The phone is back and turned the receipts off: its word wins, and none goes out.
    steer(control, "incoming grace %d Bring the score sheet" % (T0MS + SECOND))
    wait("Grace's second message is stored, unread", chat, lambda: unread(chat, 1))
    steer(control, "receipts off")
    wait("the phone's later word is kept", chat, lambda: (json_file(kept) or {}).get("read_receipts") is False or None, seconds=5)
    second = "%d-%s" % (T0MS + SECOND, GRACE)
    step("marking the second message read is taken", ask(chat, {"op": "mark_read", "conversation": key(GRACE), "message_id": second}) == {"op": "ok"})
    wait("the phone's later word is honoured: the read goes out with no receipt", chat, lambda: next((c for c in lines(calls) if c == "read receipts=false " + second), None))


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

    def run(stem, part):
        """chatd on the scratch directory for one part of the drive. False when a step failed."""
        proc, chat, logs = launch(binary, kwargs, stem, sock_path)
        try:
            if chat is not None:
                part(chat, control, data)
            return not FAILED
        finally:
            stop(proc, chat, logs, sock_path)

    if not run("chatd", before_restart):
        return 1
    # The phone is off for the next connect: it says nothing of the settings, and what chatd
    # kept of its last word is all there is.
    open(os.path.join(data, "signal.phone-away"), "a", encoding="utf-8").close()
    run("chatd-again", after_restart)
    return 1 if FAILED else 0


if __name__ == "__main__":
    sys.exit(main())
