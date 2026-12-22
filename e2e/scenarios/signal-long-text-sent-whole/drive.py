#!/usr/bin/env python3
"""A Signal text too long for one message is sent whole, the way Signal sends it.

Starts this build's chatd with the scripted Signal wire (TINYCLIENT_SIGNAL_FAKE), opens this
build's window on Grace's conversation, and speaks chatd's real socket: a 5,000-character
message goes out as one send, and Signal hears its first 2,048 bytes in the body with the whole
of it as Signal's own long-text attachment. Never as one body the official apps drop, and never
as a message.txt file. The row here is the whole text, a message with no file. A long edit and a
long caption under a picture travel the same way, and a text past the 64 KB Signal sends at all
is refused in words.

A build from before the change puts all 5,000 characters in one body, puts a long edit and a
long caption in one body too, and sends the 64 KB and one byte to be dropped on the phone
without a word. So five steps are red on that build: "Signal hears a long text as Signal sends
it", "nothing puts the 5,000 characters in one body", "a long edit travels the same way", "a
long caption travels the same way" and "text past 64 KB is refused in words". The steps before
and between them pass on that build too.

Env from the lab: E2E_OUT, E2E_T0, E2E_APP_DIR. E2E_NO_WINDOW=1 skips opening the window, for
a run with no display.

This build's window is open on Grace's conversation while the message is sent, so the recording
shows it. What this scenario decides (what Signal hears of a long text) is in no text the app
prints, so it is read from the scripted wire's own record, `signal.calls`, and from chatd over
its socket: `chat.sock` on Unix, and on Windows the named pipe chatd makes from that path.
"""

import json
import os
import re
import socket
import struct
import subprocess
import sys
import time

OUT = os.environ.get("E2E_OUT", "")
T0 = float(os.environ.get("E2E_T0") or time.time())
APP = os.environ.get("E2E_APP_DIR", "")
NO_WINDOW = os.environ.get("E2E_NO_WINDOW") == "1"

ME = "a1a1a1a1-0000-4000-8000-000000000001"
SESSION = json.dumps({"aci": ME, "name": "Ada Quill", "vault": "00"})
GRACE = "b2b2b2b2-0000-4000-8000-000000000002"
# 2026-10-13 12:00 UTC in milliseconds, outside every window a message can be changed in.
GRACE_AT = 1791892800000 + 5000
# What Signal keeps of a long text in the body, and the message this scenario sends.
HEAD = "y" * 2048
LONG = "y" * 5000
REASON = "Signal does not send text longer than 64 KB. Send it as a file."
# One pixel, so the caption has a real picture to go under.
PNG = "89504e470d0a1a0a0000000d4948445200000001000000010802000000907753de0000000c4944415408d763f8cfc0000000020001e221bc330000000049454e44ae426082"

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


def binaries(app_dir):
    if sys.platform == "win32":
        return os.path.join(app_dir, "chatd.exe"), os.path.join(app_dir, "tinyclient.exe")
    if sys.platform == "darwin" and app_dir.endswith(".app"):
        mac = os.path.join(app_dir, "Contents", "MacOS")
        return os.path.join(mac, "chatd"), os.path.join(mac, "tinyclient")
    return os.path.join(app_dir, "chatd"), os.path.join(app_dir, "tinyclient")


def chat_pipes():
    """The chat pipes open on this Windows machine right now: `tinyclient-` and sixteen hex
    digits, the name chatd hashes out of its `chat.sock` path (`protocol::ipc::socket_path`).
    The invite pipe has a word between, and is another program's."""
    chat_pipe = re.compile(r"tinyclient-[0-9a-f]{16}$")
    return {name for name in os.listdir("\\\\.\\pipe\\") if chat_pipe.match(name)}


def served_by(stream):
    """The process id of the program serving a named pipe, None when Windows will not say."""
    import ctypes
    import msvcrt
    from ctypes import wintypes

    kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
    kernel32.GetNamedPipeServerProcessId.argtypes = [wintypes.HANDLE, ctypes.POINTER(wintypes.ULONG)]
    kernel32.GetNamedPipeServerProcessId.restype = wintypes.BOOL
    server = wintypes.ULONG()
    if not kernel32.GetNamedPipeServerProcessId(msvcrt.get_osfhandle(stream.fileno()), ctypes.byref(server)):
        return None
    return server.value


def connect(data, pid, seen):
    """chatd's chat socket, opened the way the window opens it. On Unix it is `chat.sock` under
    the scratch directory. On Windows it is a named pipe chatd names after that path, so the
    driver lists the machine's chat pipes before chatd starts (`seen`) and again now, opens
    each one that appeared since, and keeps the one served by the chatd it started: it never
    writes to another tinyclient. Raises OSError while chatd's pipe is not open yet."""
    if sys.platform != "win32":
        stream = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        stream.settimeout(5)
        stream.connect(os.path.join(data, "chat.sock"))
        return stream
    for name in chat_pipes() - seen:
        try:
            stream = open("\\\\.\\pipe\\" + name, "r+b", buffering=0)
        except OSError:
            # Busy this instant. It is looked at again on the next pass.
            continue
        if served_by(stream) == pid:
            return stream
        # Another chatd's, started in the same moment.
        seen.add(name)
        stream.close()
    raise OSError("chatd has not opened its pipe yet")


def wait_until(limit, predicate):
    deadline = time.time() + limit
    while time.time() < deadline:
        if predicate():
            return True
        time.sleep(0.1)
    return False


def stop(proc):
    if proc is None or proc.poll() is not None:
        return
    proc.terminate()
    try:
        proc.wait(timeout=5)
    except subprocess.TimeoutExpired:
        proc.kill()


def open_window(tinyclient, data, env):
    """This build's window on chatd's own directory and environment, the way a person opens it,
    on Grace's conversation. Its pid goes to `app.pid`: the Mac's recorder films that process's
    window and no other."""
    with open(os.path.join(data, "shell.prefs"), "w", encoding="utf-8", newline="\n") as handle:
        handle.write("open\tsignal\t%s\t%s\tGrace Ombra\n" % (ME, GRACE))
    window = subprocess.Popen([tinyclient], cwd=data, env=env, stdin=subprocess.DEVNULL)
    with open(os.path.join(OUT, "app.pid"), "w", encoding="utf-8") as handle:
        handle.write(str(window.pid))
    return window


def window_open(window, data):
    """True once the window's own log says its window is open and the program is still up."""
    if window.poll() is not None:
        return False
    try:
        with open(os.path.join(data, "logs", "tinyclient.log"), "rb") as handle:
            return b"tinyclient: window open" in handle.read()
    except OSError:
        return False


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
    chatd_bin, tiny_bin = binaries(APP)
    if not os.path.isfile(chatd_bin) or not os.path.isfile(tiny_bin):
        step("chatd and tinyclient are in E2E_APP_DIR", False)
        return 1

    data = os.path.abspath(os.path.join(OUT, "data"))
    os.makedirs(data, exist_ok=True)
    control = os.path.join(data, "signal.ctl")
    open(control, "a", encoding="utf-8").close()
    env = os.environ.copy()
    env["TINYCLIENT_DIR"] = data
    env["TINYCLIENT_LOG_LEVEL"] = "info"
    env["TINYCLIENT_SIGNAL_FAKE"] = "1"
    env["TINYCLIENT_SESSION_SIGNAL"] = SESSION
    env.pop("TINYCLIENT_SESSION_DISCORD", None)
    env.pop("TINYCLIENT_SESSION_SLACK", None)
    env.pop("TINYCLIENT_SESSION_TELEGRAM", None)
    env.pop("TINYCLIENT_SESSION_TEAMS", None)
    # The chat pipes open before chatd starts are another program's, or another chatd's.
    seen = chat_pipes() if sys.platform == "win32" else set()
    kwargs = {"cwd": data, "env": env, "stdin": subprocess.DEVNULL}
    if sys.platform == "win32":
        kwargs["creationflags"] = 0x08000000
    with open(os.path.join(OUT, "chatd.out.log"), "w", encoding="utf-8") as out, open(os.path.join(OUT, "chatd.err.log"), "w", encoding="utf-8") as err:
        kwargs["stdout"] = out
        kwargs["stderr"] = err
        proc = subprocess.Popen([chatd_bin], **kwargs)
        chat = None
        windows = []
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
                    chat = Chat(data, proc.pid, seen)
                except OSError:
                    time.sleep(0.1)
            drive(chat, control, data, tiny_bin, env, windows)
        finally:
            if windows:
                # Let the recording hold the conversation with the message in it.
                time.sleep(1.5)
                stop(windows[0])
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


def ask(chat, request):
    try:
        return chat.ask(request)
    except Exception:
        return None


def conversation(chat, id):
    answer = ask(chat, {"op": "conversation", "conversation": key(id)}) or {}
    return answer.get("conversation")


def messages(chat, id):
    answer = ask(chat, {"op": "messages", "conversation": key(id), "limit": 100}) or {}
    return answer.get("messages", [])


def calls(data):
    """Every request the scripted wire was sent, one line each, as the wire wrote it."""
    try:
        with open(os.path.join(data, "signal.calls"), encoding="utf-8") as handle:
            return [line.rstrip("\r\n") for line in handle]
    except OSError:
        return []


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


def heard(data, line):
    return line if line in calls(data) else None


def drive(chat, control, data, tiny_bin, env, windows):
    """The steps. The window it opens, if any, is left in `windows` for the caller to close."""

    def status():
        return ask(chat, {"op": "status"})

    def connected():
        return True if any(account["link"] == "connected" for account in (status() or {}).get("accounts") or []) else None

    if wait("chatd answers its status", chat, status) is None:
        return
    wait("Signal is connected", chat, connected)

    # A direct chat exists once someone has written in it, so Grace writes first.
    steer(control, "incoming grace %d Still on for Tuesday?" % GRACE_AT)

    def known():
        return True if conversation(chat, GRACE) else None

    wait("Grace's conversation is known", chat, known)

    if not NO_WINDOW:
        window = open_window(tiny_bin, data, env)
        windows.append(window)
        opened = wait_until(30, lambda: window.poll() is not None or window_open(window, data))
        step("the window opens on Grace's conversation", opened and window_open(window, data))

    # One send, 5,000 characters: the body keeps 2,048, the whole text is Signal's long-text
    # attachment, and nothing puts the 5,000 in one body or in a file.
    ask(chat, {"op": "send", "conversation": key(GRACE), "client_id": "long-1", "text": LONG})
    wait("Signal hears a long text as Signal sends it", chat, lambda: heard(data, "send %s longtext 5000 %s" % (GRACE, HEAD)))
    step("nothing puts the 5,000 characters in one body", heard(data, "send %s text %s" % (GRACE, LONG)) is None)

    def whole():
        for message in messages(chat, GRACE):
            if message.get("client_id") == "long-1" and message.get("id") != "long-1":
                plain = message.get("kind") in (None, {"kind": "normal"}) and not message.get("attachments")
                return message if plain and message.get("text") == LONG else None
        return None

    ours = wait("the row is the whole 5,000 characters, a message with no file", chat, whole)

    # An edit too long for a body is carried the same way.
    if ours is None:
        step("a long edit travels the same way", False)
    else:
        edited = HEAD + " edited"
        sent_at = ours["id"].split("-", 1)[0]
        ask(chat, {"op": "edit", "conversation": key(GRACE), "message_id": ours["id"], "text": edited})
        wait("a long edit travels the same way", chat, lambda: heard(data, "send %s edit %s longtext %d %s" % (GRACE, sent_at, len(edited), HEAD)))

    # A caption under a picture too: its first part in the body, beside the picture.
    card = os.path.join(data, "outbox", "card.png")
    os.makedirs(os.path.dirname(card), exist_ok=True)
    with open(card, "wb") as handle:
        handle.write(bytes.fromhex(PNG))
    caption = HEAD + " under a picture"
    asked = {"op": "send", "conversation": key(GRACE), "client_id": "long-3", "text": caption, "with": {"files": [{"path": card, "name": "card.png"}]}}
    step("the caption and its picture are taken", (ask(chat, asked) or {}).get("op") == "sent")
    wait("a long caption travels the same way", chat, lambda: heard(data, "send %s files card.png longtext %d %s" % (GRACE, len(caption), HEAD)))

    # Past the 64 KB Signal's own apps send, nothing goes: the message fails in words instead.
    ask(chat, {"op": "send", "conversation": key(GRACE), "client_id": "long-4", "text": "z" * (64 * 1024 + 1)})

    def refused():
        for message in messages(chat, GRACE):
            state = message.get("state") or {}
            if message.get("client_id") == "long-4" and state.get("state") == "failed":
                return message if state.get("reason") == REASON else None
        return None

    wait("text past 64 KB is refused in words", chat, refused)


if __name__ == "__main__":
    sys.exit(main())
