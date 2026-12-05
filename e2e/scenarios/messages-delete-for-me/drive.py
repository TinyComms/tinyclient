#!/usr/bin/env python3
"""A Google Messages account offers "Delete for me" alone, and the phone is asked for that delete.

Starts this build's chatd with the scripted Messages phone (TINYCLIENT_MESSAGES_FAKE), and over
it this build's window on the same isolated directory; steers the phone over its control file
the way tests/messages.rs does; and speaks chatd's real socket: `chat.sock` on Unix, and on
Windows the named pipe chatd makes from that path. The window's message menu follows what the
account says it may do, so that is read from chatd's status: delete for me, and not delete,
which made the menu offer "Delete for everyone" on our own texts. A delete for me reaches the
phone and the text leaves the store. A delete for everyone is refused in words, the text stays
and the phone hears nothing of it. What decides this is the account's `can`, the phone's calls
and the store, and none of it is in the Inbox, so `tinyclient --text` cannot show it: every
check stays on chatd's socket, and the window is open beside it for the recording. A build from
before the fix reports delete as well, so this driver fails there.

Env from the lab: E2E_OUT, E2E_T0, E2E_APP_DIR. E2E_NO_WINDOW=1 skips opening the window, for
a run with no display.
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

ME = "phone-ada"
GRACE = "phone-grace"
SESSION = json.dumps({"account": ME, "name": "Ada Quill"})
OWN = "e2e-own-1"
THEIRS = "Are we still on for Tuesday?"
REFUSED = "only delete messages for you"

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
    """This build's window on chatd's own directory and environment, the way a person opens
    it. Its pid goes to `app.pid`: the Mac's recorder films that process's window and no other."""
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

    data = os.path.join(OUT, "data")
    os.makedirs(data, exist_ok=True)
    control = os.path.join(data, "messages.ctl")
    open(control, "a", encoding="utf-8").close()
    env = os.environ.copy()
    env["TINYCLIENT_DIR"] = data
    env["TINYCLIENT_MESSAGES_FAKE"] = "1"
    env["TINYCLIENT_SESSION_MESSAGES"] = SESSION
    env.pop("TINYCLIENT_SESSION_DISCORD", None)
    env.pop("TINYCLIENT_SESSION_SLACK", None)
    env.pop("TINYCLIENT_SESSION_TELEGRAM", None)
    env.pop("TINYCLIENT_SESSION_TEAMS", None)
    env.pop("TINYCLIENT_SESSION_SIGNAL", None)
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
        window = None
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
            if not NO_WINDOW:
                window = open_window(tiny_bin, data, env)
                opened = wait_until(30, lambda: window.poll() is not None or window_open(window, data))
                step("the window opens on chatd's own directory", opened and window_open(window, data))
            drive(chat, control, data)
        finally:
            stop(window)
            if chat:
                chat.close()
            proc.kill()
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                pass
    return 1 if FAILED else 0


def key(id):
    return {"network": "messages", "account": ME, "id": id}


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
    answer = ask(chat, {"op": "messages", "conversation": key(id), "page": {"at": "newest"}, "limit": 100})
    return (answer or {}).get("messages", [])


def calls(data):
    """What the scripted phone was asked, one line each."""
    try:
        with open(os.path.join(data, "messages.calls"), encoding="utf-8") as handle:
            return handle.read().splitlines()
    except OSError:
        return []


def account(chat):
    """The Messages account's row of chatd's status."""
    answer = ask(chat, {"op": "status"}) or {}
    return next((row for row in answer.get("accounts", []) if row.get("key", {}).get("network") == "messages"), None)


def stored(chat, id):
    return next((m for m in messages(chat, GRACE) if m.get("id") == id), None)


def sent(chat, id):
    row = stored(chat, id)
    return row if row is not None and row.get("state", "sent") == "sent" else None


def drive(chat, control, data):
    status = wait("chatd answers its status", chat, lambda: ask(chat, {"op": "status"}))
    if status is None:
        return
    wait("Messages is connected", chat, lambda: ((account(chat) or {}).get("link") == "connected" or None))
    wait("Grace's chat is known", chat, lambda: conversation(chat, GRACE) and True)

    # The window's message menu follows this. An SMS cannot be unsent, so the account deletes
    # for me alone: with delete set as well, the menu offered Delete for everyone on our texts.
    can = wait("the account says what it may do", chat, lambda: ((account(chat) or {}).get("can") or None))
    if can is not None:
        step("the account deletes for me only, never for everyone", can.get("delete_for_me") is True and can.get("delete") is not True)

    # Our own text. The answer to a send is only the pending row, so it is read back from the store.
    answer = ask(chat, {"op": "send", "conversation": key(GRACE), "client_id": OWN, "text": "See you at seven."})
    step("our text is taken for sending", (answer or {}).get("op") == "sent")
    row = wait("our text is in the store as sent", chat, lambda: sent(chat, OWN))
    if row is not None:
        step("the stored text is ours", row.get("outgoing") is True)
    answer = ask(chat, {"op": "delete", "conversation": key(GRACE), "message_id": OWN, "scope": "me"})
    step("delete for me is answered", (answer or {}).get("op") == "ok")
    wait("the phone is asked to delete it for me", chat, lambda: (("delete " + OWN) in calls(data) or None))
    step("our text left the store", stored(chat, OWN) is None)

    # Delete for everyone: the phone cannot unsend a text, so the delete is refused in words,
    # the text stays and the phone is asked for nothing.
    steer(control, "incoming grace " + THEIRS)
    theirs = wait("Grace's text is in the store", chat, lambda: next((m for m in messages(chat, GRACE) if m.get("text") == THEIRS), None))
    if theirs is not None:
        asked = "delete " + theirs["id"]
        answer = ask(chat, {"op": "delete", "conversation": key(GRACE), "message_id": theirs["id"], "scope": "everyone"}) or {}
        step("delete for everyone is refused in words", answer.get("op") == "error" and REFUSED in answer.get("detail", ""))
        step("the refused delete removed nothing", stored(chat, theirs["id"]) is not None)
        step("the phone was not asked to unsend it", asked not in calls(data))


if __name__ == "__main__":
    sys.exit(main())
