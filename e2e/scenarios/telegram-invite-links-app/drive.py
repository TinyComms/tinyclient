#!/usr/bin/env python3
"""Telegram invite links are made and revoked and join requests are approved and declined over
chatd's socket, and the requests that wait are the number on the group's row.

Starts this build's chatd with the scripted Telegram wire (TINYCLIENT_TELEGRAM_FAKE), opens this
build's window once on the same isolated directory, steers the wire over its control file the way
tests/telegram.rs does, and speaks chatd's real socket: `chat.sock` on Unix, and on Windows the
named pipe chatd makes from that path. An admin's new invite link is made, read back among the
group's links, revoked, and gone from them. The wire then reports a join request: the count
reaches the group's row, the Inbox prints it as the row's number, one request is approved and the
other declined, and each result is read back from chatd. A build from before the change keeps the
count to itself, so this driver fails there: the steps on the row's number are red on it. The
invite steps pass on that build too, because chatd already answered them.

What the window draws in Details (each link with Copy and Revoke, the "Requests (N)" row with
Approve and Deny) is in no text the app prints. The window sends the same requests this driver
sends, and what it lists and when it offers them is held by the unit tests next to the code. The
number is read from `tinyclient --text`, which prints each row's badge by the same rule the window
draws it with. That is the text output and opens no window, so `app.pid` names the one window.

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

ME = "7001"
SESSION = json.dumps({"user": 7001, "name": "Mira Kessler", "home": 2, "dcs": []})
CREW = "g8001"
TITLE = "Trail crew"
DAY = 86_400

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
    control = os.path.join(data, "telegram.ctl")
    open(control, "a", encoding="utf-8").close()
    env = os.environ.copy()
    env["TINYCLIENT_DIR"] = data
    env["TINYCLIENT_TELEGRAM_FAKE"] = "30"
    # The fake's clock starts at yesterday's midnight UTC, as tests/telegram.rs starts it: its
    # chats are then recent enough for the Inbox, which leaves out what nobody touched for 30 days.
    env["TINYCLIENT_TELEGRAM_T0"] = str(int(time.time()) // DAY * DAY - DAY)
    env["TINYCLIENT_SESSION_TELEGRAM"] = SESSION
    for network in ("DISCORD", "SLACK", "TEAMS", "SIGNAL", "MESSAGES"):
        env.pop("TINYCLIENT_SESSION_" + network, None)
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
            drive(chat, control, tiny_bin, data, env)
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
    return {"network": "telegram", "account": ME, "id": id}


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


def account(chat):
    """The Telegram account's row of chatd's status."""
    answer = ask(chat, {"op": "status"}) or {}
    return next((row for row in answer.get("accounts", []) if row.get("key", {}).get("network") == "telegram"), None)


def conversation(chat, id):
    answer = ask(chat, {"op": "conversation", "conversation": key(id)})
    return (answer or {}).get("conversation")


def links(chat, revoked):
    """The links chatd answers for the group: the revoked ones when `revoked`, else the live ones."""
    answer = ask(chat, {"op": "chat_invites", "conversation": key(CREW), "revoked": revoked}) or {}
    return [one.get("link") for one in answer.get("invites", [])]


def requests(chat):
    answer = ask(chat, {"op": "join_requests", "conversation": key(CREW), "limit": 50}) or {}
    return sorted(one.get("user_id") for one in answer.get("requests", []))


def decide(chat, user, approved):
    return ask(chat, {"op": "handle_join_request", "conversation": key(CREW), "user_id": user, "approved": approved}) or {}


def waiting(chat):
    """How many join requests the group's row says are waiting; 0 where it says nothing."""
    return (conversation(chat, CREW) or {}).get("pending_requests", 0)


def inbox(tinyclient, data, env):
    """What `tinyclient --text` prints: the status and the Inbox, each row with its badge."""
    try:
        run = subprocess.run([tinyclient, "--text"], cwd=data, env=env, capture_output=True, timeout=20,
                             creationflags=0x08000000 if sys.platform == "win32" else 0)
    except (OSError, subprocess.TimeoutExpired):
        return ""
    return run.stdout.decode("utf-8", "replace") if run.returncode == 0 else ""


def badge(text, title):
    """The number the Inbox prints beside a row: "" where the row has none, None where it is not."""
    prefix = "Telegram " + title.ljust(24) + " "
    return next((line[len(prefix):len(prefix) + 3].strip() for line in text.splitlines() if line.startswith(prefix)), None)


def drive(chat, control, tinyclient, data, env):
    status = wait("chatd answers its status", chat, lambda: ask(chat, {"op": "status"}))
    if status is None:
        return
    wait("Telegram is connected", chat, lambda: ((account(chat) or {}).get("link") == "connected" or None))
    wait("the fake's group is known", chat, lambda: conversation(chat, CREW) and True)

    # An admin's new invite link: made, read back among the group's links, revoked, gone from them.
    answer = ask(chat, {"op": "create_invite", "conversation": key(CREW), "title": "Ridge guests"}) or {}
    made = answer.get("invite") if answer.get("op") == "chat_invite" else None
    step("an invite link is made for the group",
         bool(made) and str(made.get("link", "")).startswith("https://t.me/+") and not made.get("revoked", False))
    link = (made or {}).get("link")
    if link:
        wait("the new link is among the group's links", chat, lambda: (link in links(chat, False)) or None)
        answer = ask(chat, {"op": "revoke_invite", "conversation": key(CREW), "link": link}) or {}
        revoked = answer.get("invite") if answer.get("op") == "chat_invite" else {}
        step("the link is revoked", revoked.get("revoked") is True)
        step("the revoked link is gone from the group's links", link not in links(chat, False))
        step("the revoked link is among the revoked ones", link in links(chat, True))

    # The wire reports a join request: the count reaches the group's row and is its number in the Inbox.
    step("the group's row carries no waiting request", waiting(chat) == 0 and badge(inbox(tinyclient, data, env), TITLE) == "")
    steer(control, "join-request " + CREW + " 7003")
    wait("the count the wire reports reaches the row", chat, lambda: (waiting(chat) == 2 or None))
    step("the Inbox prints the count on the group's row", badge(inbox(tinyclient, data, env), TITLE) == "2")
    step("the waiting requests are listed", requests(chat) == ["u7002", "u7003"])

    # One approved, one declined: each leaves the list, and the row counts what is left.
    step("one request is approved", decide(chat, "u7002", True).get("op") == "ok")
    wait("one request is left on the row", chat, lambda: (waiting(chat) == 1 or None))
    step("the Inbox prints one on the group's row", badge(inbox(tinyclient, data, env), TITLE) == "1")
    step("the other request is declined", decide(chat, "u7003", False).get("op") == "ok")
    wait("no request is left on the row", chat, lambda: (waiting(chat) == 0 or None))
    step("the number is gone from the group's row", badge(inbox(tinyclient, data, env), TITLE) == "")
    step("no request is listed any more", requests(chat) == [])


if __name__ == "__main__":
    sys.exit(main())
