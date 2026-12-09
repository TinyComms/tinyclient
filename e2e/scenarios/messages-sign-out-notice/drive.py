#!/usr/bin/env python3
"""Signing out of Google Messages says when the phone may still list this computer.

Starts this build's chatd with the scripted Messages phone (TINYCLIENT_MESSAGES_FAKE), steers it
over its control files the way tests/messages.rs does, and speaks chatd's real socket: `chat.sock`
on Unix, and on Windows the named pipe chatd makes from that path, found by the process that
serves it. This build's window is open once, on the same isolated directory, for the whole run:
the Mac's recorder films the one process `app.pid` names and no other. The sentence this
scenario decides rides on the sign-out's answer alone and is in no list the window draws when
the sign-out is asked over the socket, so it is read from chatd; the window is open beside it
for the recording.

One chatd, signed out of and signed in again over chatd's socket, the way the window's sheet
does it. Paired through the Google account, the phone takes the unpair and the sign-out carries
nothing. Paired by QR code, there is no pairing attempt to revoke, so the sign-out carries the
sentence that tells the person to remove this computer under Device pairing on the phone.
Paired through the Google account again, with a phone that stopped answering, the request is
never taken, and the sentence is there again. Then chatd is stopped and the window starts it
again, as it does when chatd dies: that chatd cannot reach Messages, nothing is sent, and its
sign-out carries the sentence too. A build from before the fix drops what the adapter answered,
so none of its sign-outs carries the sentence and this driver fails there.

Env from the lab: E2E_OUT, E2E_T0, E2E_APP_DIR. E2E_NO_WINDOW=1 skips the window, for a run with
no display; the driver then starts the second chatd itself.

The window goes before chatd does: a shell that outlives its chatd starts another.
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
ACCOUNT = {"network": "messages", "account": ME}
# Paired through the Google account: the saved session names the pairing attempt a sign-out
# revokes. A QR pairing, which the scripted phone offers over chatd's socket, names none.
GOOGLE_SESSION = json.dumps({"account": ME, "name": "Ada Quill", "pairing_id": "attempt-1"})
STILL_LISTED = "This computer may still be listed under Device pairing on your phone. Remove it there."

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


def socket_of(data, pid, seen):
    """chatd's chat socket, opened the way the window opens it. On Unix it is `chat.sock` under
    the scratch directory. On Windows it is a named pipe chatd names after that path: every
    chatd on this directory makes the same one. Given the `pid` of a chatd just started, the
    driver lists the machine's chat pipes before chatd starts (`seen`) and again now, opens each
    one that appeared since, and keeps the one served by that chatd: it never writes to another
    tinyclient. Without a pid it is the pipe found that way before (`Chat.pipe`). Raises OSError
    while chatd's pipe is not open yet."""
    if sys.platform != "win32":
        stream = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        stream.settimeout(5)
        stream.connect(os.path.join(data, "chat.sock"))
        return stream
    names = chat_pipes() - seen if pid is not None else {Chat.pipe}
    for name in names:
        try:
            stream = open("\\\\.\\pipe\\" + name, "r+b", buffering=0)
        except OSError:
            # Busy this instant, or gone. It is looked at again on the next pass.
            continue
        if pid is None or served_by(stream) == pid:
            Chat.pipe = name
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
    """This build's window on chatd's own directory, the way a person opens it. Its pid goes to
    `app.pid` once: the Mac's recorder films that process's window and no other. The window is
    given the environment of the chatd it will have to start itself when the first one ends, one
    that cannot reach Messages."""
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
    """A connection to chatd's chat socket. `pipe` is the name of the Windows pipe chatd makes
    on this run's directory, found once by the process that served it."""

    pipe = None

    def __init__(self, data, pid=None, seen=None):
        self.stream = socket_of(data, pid, seen)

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


def environment(data, unreachable):
    """chatd's environment on `data`: the scripted phone, and the account paired through its
    Google account. `unreachable`: Messages cannot be reached, as when there is no connection."""
    env = os.environ.copy()
    env.update(TINYCLIENT_DIR=data, TINYCLIENT_MESSAGES_FAKE="1", TINYCLIENT_SESSION_MESSAGES=GOOGLE_SESSION)
    for name in ("TINYCLIENT_MESSAGES_OFFLINE", "TINYCLIENT_MESSAGES_RELAY", "TINYCLIENT_MESSAGES_QR_TTL_MS", "TINYCLIENT_SESSION_DISCORD",
                 "TINYCLIENT_SESSION_SLACK", "TINYCLIENT_SESSION_TELEGRAM", "TINYCLIENT_SESSION_TEAMS", "TINYCLIENT_SESSION_SIGNAL"):
        env.pop(name, None)
    if unreachable:
        env["TINYCLIENT_MESSAGES_OFFLINE"] = "1"
    return env


def start(chatd, data, env, name):
    """chatd on `data`, started the way a person starts it, with its output under `name`."""
    kwargs = {"cwd": data, "env": env, "stdin": subprocess.DEVNULL}
    if sys.platform == "win32":
        kwargs["creationflags"] = 0x08000000
    logs = [open(os.path.join(OUT, "%s.%s.log" % (name, kind)), "w", encoding="utf-8") for kind in ("out", "err")]
    kwargs["stdout"], kwargs["stderr"] = logs
    return subprocess.Popen([chatd], **kwargs), logs


def talking(process, data, seen, what):
    """A connection to the chatd `process` is, once it is up and listening. None when it is not."""
    deadline = time.time() + 15
    while time.time() < deadline:
        if process.poll() is not None:
            step(what, False)
            return None
        try:
            chat = Chat(data, process.pid, seen)
            step(what, True)
            return chat
        except OSError:
            time.sleep(0.1)
    step(what, False)
    return None


def restarted(data, before):
    """A connection to the chatd the window started in place of the one that answered `before`
    as `Status.started`: the same socket, and a chatd that began later. None while the old one
    still answers or no new one does."""
    def other():
        try:
            chat = Chat(data)
        except OSError:
            return None
        status = ask(chat, {"op": "status"})
        if not status or status.get("started") in (None, before):
            chat.close()
            return None
        return chat

    return wait("the window starts chatd again once the first one is gone", other, 30)


def wait(what, look, seconds=20):
    deadline = time.time() + seconds
    while time.time() < deadline:
        found = look()
        if found is not None:
            step(what, True)
            return found
        time.sleep(0.2)
    step(what, False)
    return None


def read(path):
    """What chatd has written to the file so far, empty until there is one."""
    try:
        with open(path, encoding="utf-8") as handle:
            return handle.read()
    except OSError:
        return ""


def steer(data, control, line):
    """Appends `line` to one of the scripted phone's control files under `data`, and waits until
    the phone has taken it. False when the phone is not there, or did not."""
    path = os.path.join(data, control)
    if not wait_until(15, lambda: os.path.isfile(path)):
        return False
    with open(path, "a", encoding="utf-8", newline="\n") as handle:
        handle.write(line + "\n")
    end = os.path.getsize(path)
    taken = path + ".taken"

    def reached():
        # The phone rewrites how far it has read; an empty or half-written count waits.
        try:
            with open(taken, encoding="utf-8") as handle:
                return int(handle.read().strip() or 0) >= end
        except (OSError, ValueError):
            return False

    return wait_until(15, reached)


def ask(chat, request):
    try:
        return chat.ask(request)
    except Exception:
        return None


def connected(chat):
    answer = ask(chat, {"op": "status"}) or {}
    return True if any(account.get("key") == ACCOUNT and account.get("link") == "connected" for account in answer.get("accounts", [])) else None


def shown(chat, kind):
    """The step chatd's Messages sign-in shows once it is `kind` and has what the person needs
    for it: the QR code's link, or the emoji to match on the phone."""
    current = (ask(chat, {"op": "sign_in_begin", "network": "messages"}) or {}).get("step") or {}
    if current.get("step") != kind or not current.get("link" if kind == "qr" else "emoji"):
        return None
    return current


def sign_in(chat, data, way):
    """Signs in to Messages over chatd's socket, the way the window's sheet does: `use_qr` scans a
    code, `open_browser` pairs through the Google account. True once the scripted phone confirmed
    the pairing and the account is connected."""
    first = (ask(chat, {"op": "sign_in_begin", "network": "messages"}) or {}).get("step") or {}
    step("chatd offers the Google account and a QR code", first.get("step") == "browser" and not first.get("waiting", True))
    # What the person did about the step, sent as the window's sheet sends it.
    ask(chat, {"op": "sign_in_answer", "network": "messages", "input": {"input": way}})
    if way == "use_qr":
        if wait("chatd shows a QR code to scan", lambda: shown(chat, "qr")) is None:
            return False
    elif wait("chatd shows the emoji to match on the phone", lambda: shown(chat, "emoji")) is None:
        return False
    # The phone confirms the pairing, as a person's phone does.
    confirmed = steer(data, "messages.signin.ctl", "confirm")
    step("the scripted phone confirms the pairing", confirmed)
    if not confirmed:
        return False
    return wait("the account is connected", lambda: connected(chat)) is not None


def signed_out(chat, data, state):
    """Waits until the account is as a case needs (`None`: connected; `quiet`: the phone stopped
    answering; `offline`: Messages cannot be reached), signs out, and answers what the sign-out
    told the person, or None when chatd never got that far."""
    calls = os.path.join(data, "messages.calls")
    if state == "offline":
        # The socket answers before the account's adapter is in chatd's list, and the first
        # attempt to reach the phone is logged from a thread that starts before that. The second
        # comes a second later, after the adapter is in the list to be asked.
        if wait("Messages is unreachable", lambda: (read(calls).count("offline") >= 2) or None) is None:
            return None
    elif wait("Messages is connected", lambda: connected(chat)) is None:
        return None
    if state == "quiet":
        # The phone stops answering, as one that is off or out of reach does.
        silent = steer(data, "messages.ctl", "silent") and wait("the phone stops answering", lambda: "silent" in read(calls) or None) is not None
        step("the scripted phone stops answering", silent)
        if not silent:
            return None

    answer = ask(chat, {"op": "sign_out", "account": ACCOUNT, "erase": False})
    if not isinstance(answer, dict) or answer.get("op") != "status":
        step("chatd answers a sign-out with its status", False)
        return None
    accounts = answer.get("accounts", [])
    step("the account is signed out", all(account.get("key") != ACCOUNT or account.get("link") != "connected" for account in accounts))
    return answer.get("notice", "")


def answering(data):
    """True while a chatd still answers on `data`."""
    try:
        chat = Chat(data)
    except OSError:
        return False
    live = ask(chat, {"op": "status"}) is not None
    chat.close()
    return live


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

    # One directory for the whole run: the window is open on it, and every chatd of the run
    # serves it. On Windows the pipe is named after it, so it is the same for each chatd.
    data = os.path.join(OUT, "data")
    os.makedirs(data, exist_ok=True)
    # The chat pipes open before chatd starts are another program's, or another chatd's.
    seen = chat_pipes() if sys.platform == "win32" else set()
    process, logs = start(chatd_bin, data, environment(data, unreachable=False), "chatd")
    chat = None
    again = None
    window = None
    try:
        chat = talking(process, data, seen, "chatd opens its socket")
        if chat is None:
            return 1
        if not NO_WINDOW:
            window = open_window(tiny_bin, data, environment(data, unreachable=True))
            opened = wait_until(30, lambda: window.poll() is not None or window_open(window, data))
            step("the window opens on chatd's own directory", opened and window_open(window, data))

        said = signed_out(chat, data, None)
        step("a phone that takes the unpair leaves the sign-out nothing to tell", said == "")

        if sign_in(chat, data, "use_qr"):
            said = signed_out(chat, data, None)
            step("a QR pairing is signed out and told the phone may still list this computer", said == STILL_LISTED)

        if sign_in(chat, data, "open_browser"):
            said = signed_out(chat, data, "quiet")
            step("a phone that does not answer leaves the sign-out told the phone may still list this computer", said == STILL_LISTED)

        # chatd ends. The window starts it again, as it does when chatd dies, and cannot reach
        # Messages this time: nothing is sent, and the sign-out still has to say so.
        before = (ask(chat, {"op": "status"}) or {}).get("started")
        chat.close()
        chat = None
        stop(process)
        if window is None:
            again, more = start(chatd_bin, data, environment(data, unreachable=True), "chatd-again")
            logs += more
            chat = talking(again, data, seen, "chatd opens its socket again")
        else:
            chat = restarted(data, before)
        if chat is not None:
            said = signed_out(chat, data, "offline")
            step("Messages unreachable leaves the sign-out told the phone may still list this computer", said == STILL_LISTED)
    finally:
        # The window first: a shell that outlives its chatd starts another.
        stop(window)
        if chat is not None:
            # Not this driver's process when the window started it: asked over its socket, as the
            # window asks at quit.
            ask(chat, {"op": "shutdown"})
            chat.close()
        stop(again)
        stop(process)
        if chat is not None:
            step("chatd is gone when the run is over", wait_until(10, lambda: not answering(data)))
        for handle in logs:
            handle.close()
    return 1 if FAILED else 0


if __name__ == "__main__":
    sys.exit(main())
