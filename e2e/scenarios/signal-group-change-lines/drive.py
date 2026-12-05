#!/usr/bin/env python3
"""A Signal group change says who did what, and a group this account is out of says so.

Starts this build's chatd with the scripted Signal wire (TINYCLIENT_SIGNAL_FAKE), and over it
this build's window on the same isolated directory; steers the wire over its control file the
way tests/signal.rs does; and speaks chatd's real socket: `chat.sock` on Unix, and on Windows
the named pipe chatd makes from that path. Every line and every row is read back from the
store, and the Inbox is read as well, with `tinyclient --text` as the window lists it: the
rename is the group row's title, and a change is its last line. Out of the group, the row is read-only and says "You are no longer in this
group"; a rename, and a later snapshot of the group, keep that; being added back clears it. A
change then says who removed someone, who added them, who got in through the link, and who
left by themselves. Last, the stored group is told with every change: once everyone else has
left, the only admin left is allowed to leave. A build from before the fix leaves the reason
empty, writes none of those lines, and still refuses the leave, so this driver fails there.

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

ME = "a1a1a1a1-0000-4000-8000-000000000001"
SESSION = json.dumps({"aci": ME, "name": "Ada Quill", "vault": "00"})
GROUP = "g.5a175a175a175a175a175a175a175a175a175a175a175a175a175a175a175a17"
OUT_OF = "You are no longer in this group"
RENAMED = "The group name is now Thursday club"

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


def text_inbox(tinyclient, env, data):
    """The Inbox as the window lists it: `tinyclient --text`, asked on chatd's own directory and
    environment. None when the app did not answer."""
    kwargs = {"cwd": data, "env": env, "capture_output": True, "text": True, "timeout": 15}
    if sys.platform == "win32":
        kwargs["creationflags"] = 0x08000000
    try:
        done = subprocess.run([tinyclient, "--text"], **kwargs)
    except (OSError, subprocess.TimeoutExpired):
        return None
    return done.stdout if done.returncode == 0 else None


def inbox_row(text, title):
    """The last line of the Signal Inbox row titled `title` in what `tinyclient --text` printed,
    None when there is no such row.

    `--text` prints `"{:<8} {:<24} {:>3} {:>4}  {}"`: the network's label, the title, the
    unread count, the age, the newest message. A label or an age wider than its column is not
    cut, so the row is found by its label and its whole title, and the last line is what
    follows the age.
    """
    prefix = "Signal".ljust(8) + " " + title.ljust(24) + " "
    for line in (text or "").splitlines():
        if line.startswith(prefix):
            unread, age, last = line[len(prefix) + 4:].lstrip().partition("  ")
            return last
    return None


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
            drive(chat, control, tiny_bin, env, data)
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
    # No page: chatd's default is the newest, and a page is named `{"at": ...}`, never a bare word.
    answer = ask(chat, {"op": "messages", "conversation": key(id), "limit": 100})
    return (answer or {}).get("messages", [])


def inbox_has(what, tiny_bin, env, data, title):
    """A step: the Inbox lists a row titled `title`, as the window lists it."""
    if not NO_WINDOW:
        step(what, wait_until(20, lambda: inbox_row(text_inbox(tiny_bin, env, data), title) is not None))


def inbox_shows(what, tiny_bin, env, data, title, needle):
    """A step: the Inbox row titled `title` shows `needle` as its last line, as the window lists it."""
    if not NO_WINDOW:
        step(what, wait_until(20, lambda: needle in (inbox_row(text_inbox(tiny_bin, env, data), title) or "")))



def read_only(chat):
    row = conversation(chat, GROUP)
    return row if row and row.get("read_only") else None


def writable(chat):
    row = conversation(chat, GROUP)
    return row if row and not row.get("read_only") else None


def titled(chat, title):
    row = conversation(chat, GROUP)
    return row if row and row.get("title") == title else None


def system_line(chat, text):
    """A line read back from the store through chatd's socket, as the shell gets it."""
    return next((m for m in messages(chat, GROUP) if m.get("text") == text), None)


def change(chat, control, script, text):
    """One scripted change, then the line the store keeps for it. Every text comes once."""
    steer(control, script)
    line = wait("the store has the line " + repr(text), chat, lambda: system_line(chat, text), 10)
    if line is not None:
        step("that line is a system row", line.get("kind") == {"kind": "system"})


def left(chat):
    """Asks once to leave the group: the answer once chatd has done it, else None."""
    answer = ask(chat, {"op": "leave", "conversation": key(GROUP), "silent": False})
    return answer if answer and answer.get("op") == "ok" else None


def drive(chat, control, tiny_bin, env, data):
    status = wait("chatd answers its status", chat, lambda: ask(chat, {"op": "status"}))
    if status is None:
        return
    wait("Signal is connected", chat, lambda: (any(a["link"] == "connected" for a in ask(chat, {"op": "status"})["accounts"]) or None))
    wait("the fake's group is known", chat, lambda: conversation(chat, GROUP) and True)

    # Out of the group: the row is read-only and says why.
    steer(control, "group-leave")
    out = wait("the group is read-only after leaving", chat, lambda: read_only(chat))
    if out is not None:
        step("the row says why it is read-only", out.get("read_only_reason") == OUT_OF)

    # A rename while out of the group keeps both.
    steer(control, "group-title Thursday club")
    renamed = wait("the row is renamed while out of the group", chat, lambda: titled(chat, "Thursday club"))
    if renamed is not None:
        step("a rename keeps the row read-only, with its reason", renamed.get("read_only") is True and renamed.get("read_only_reason") == OUT_OF)
    # The window too: the Inbox lists the group under its new name.
    inbox_has("the Inbox lists the group under its new name", tiny_bin, env, data, "Thursday club")

    # So does a later snapshot of the group, which every change tells. This one changes nothing.
    steer(control, "group-access attributes=member")
    time.sleep(1.0)
    kept = conversation(chat, GROUP) or {}
    step("a later snapshot keeps the reason", kept.get("read_only") is True and kept.get("read_only_reason") == OUT_OF)

    # Being added back clears both. A reason that is empty is left off the answer.
    steer(control, "group-rejoin")
    back = wait("the group can be written to again", chat, lambda: writable(chat))
    if back is not None:
        step("being added back clears the reason", not back.get("read_only_reason"))

    # Who did what: removed and added by Grace, gone with nobody named, in through the link.
    change(chat, control, "group-left alan grace", "Grace Ombra removed Alan Ferro from the group")
    inbox_shows("the Inbox row's last line says who removed Alan", tiny_bin, env, data, "Thursday club", "Grace Ombra removed Alan Ferro from the group")
    change(chat, control, "group-join alan grace", "Grace Ombra added Alan Ferro to the group")
    change(chat, control, "group-left alan", "Alan Ferro is no longer in the group")
    change(chat, control, "group-join alan self", "Alan Ferro joined the group using the group link")

    # This account removed: one line, and the row says it again. Added back: writable once more.
    change(chat, control, "group-left me grace", "Grace Ombra removed you from the group")
    out = wait("the group is read-only after being removed", chat, lambda: read_only(chat))
    if out is not None:
        step("the row says why after being removed", out.get("read_only_reason") == OUT_OF)
    change(chat, control, "group-join me grace", "Grace Ombra added you to the group")
    wait("the group can be written to again after being added back", chat, lambda: writable(chat))

    # The stored group is told with every change, so what chatd knows of the group followed:
    # once everyone else has left, its only admin is allowed to leave.
    steer(control, "group-role me admin")
    change(chat, control, "group-left alan self", "Alan Ferro left the group")
    change(chat, control, "group-left grace self", "Grace Ombra left the group")
    wait("the group can be left once everyone else is gone", chat, lambda: left(chat))


if __name__ == "__main__":
    sys.exit(main())
