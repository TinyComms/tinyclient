#!/usr/bin/env python3
"""Drive chatd against fixture.py and read the badge back from the app.

Tiny message ids are UUIDs, so their text is no clock. Bea writes three messages in one direct
over the live socket: the oldest has the id that sorts last, the one in the middle the id that
sorts first. The person reads the chat, then picks "Mark unread from here" on the middle message,
which the window asks chatd for over the chat pipe; this driver sends the same two requests. The
Inbox must then count that message and the newer one, and the read marker must sit on the
message above it, the oldest one. Compared as text, nothing sorted before the middle message
and all three sorted after it.

Env from the lab: E2E_OUT, E2E_T0, E2E_APP_DIR, E2E_SABOTAGE=1 (no session, so the badge step
fails). E2E_NO_WINDOW=1 skips opening the window, for a run with no display.
"""

import json
import os
import re
import socket
import sqlite3
import struct
import subprocess
import sys
import tempfile
import time

import fixture

OUT = os.environ.get("E2E_OUT", "")
T0 = float(os.environ.get("E2E_T0") or time.time())
APP = os.environ.get("E2E_APP_DIR", "")
SABOTAGE = os.environ.get("E2E_SABOTAGE") == "1"
NO_WINDOW = os.environ.get("E2E_NO_WINDOW") == "1"
ME = fixture.ME
TOKEN = fixture.TOKEN
BEA = {"network": "tiny", "account": ME, "id": fixture.DIRECT}
UNREAD_AFTER_MARK = "2"
CHECK = "Bea shows 2 unread and the marker is on the message above the one marked"

FAILED = False
STEPS = ""


def now():
    return time.time() - T0


def step(words, ok):
    global FAILED
    if not ok:
        FAILED = True
    line = json.dumps({"t": round(now(), 1), "step": words, "ok": bool(ok)}, ensure_ascii=True)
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


def scratch_dir():
    if sys.platform == "win32":
        path = os.path.join(OUT, "data")
        os.makedirs(path, exist_ok=True)
        return path
    return tempfile.mkdtemp(prefix="tmuo-")


def session(port):
    return json.dumps({
        "base_url": "http://127.0.0.1:%d" % port,
        "token": TOKEN,
        "user_id": ME,
        "email": "ada@example.com",
        "display_name": "Ada",
        "role": "member",
    })


def child_env(data, port):
    env = os.environ.copy()
    for key in list(env):
        if key.startswith("TINYCLIENT_SESSION_"):
            del env[key]
    env["TINYCLIENT_DIR"] = data
    env["TINYCLIENT_LOG_LEVEL"] = "info"
    if not SABOTAGE:
        # The label is "Tiny server", so the scratch session name keeps the space.
        env["TINYCLIENT_SESSION_TINY SERVER"] = session(port)
    return env


def popen(args, **kwargs):
    if sys.platform == "win32":
        kwargs["creationflags"] = kwargs.get("creationflags", 0x08000000)
    return subprocess.Popen(args, **kwargs)


def stop(proc):
    if proc is None or proc.poll() is not None:
        return
    proc.terminate()
    try:
        proc.wait(timeout=5)
    except subprocess.TimeoutExpired:
        proc.kill()


def wait_until(limit, predicate):
    deadline = time.time() + limit
    while time.time() < deadline:
        if predicate():
            return True
        time.sleep(0.1)
    return False


def inbox(tinyclient, env, data):
    kwargs = {"cwd": data, "env": env, "capture_output": True, "text": True, "timeout": 30}
    if sys.platform == "win32":
        kwargs["creationflags"] = 0x08000000
    done = subprocess.run([tinyclient, "--text"], **kwargs)
    return done.returncode, done.stdout or ""


def badge_of(text, title):
    """The unread column of one inbox row, "" when nothing is unread. None when that title is
    not listed.

    `--text` prints `"{:<8} {:<24} {:>3} {:>4}  {}"`. The network label is wider than 8, so the
    title starts after that whole label and the following space. One more space separates the
    title from the 3-column unread.
    """
    prefix = "Tiny server "
    for line in text.splitlines():
        if not line.startswith(prefix):
            continue
        rest = line[len(prefix):]
        if len(rest) < 28 or rest[:24].rstrip() != title:
            continue
        return rest[25:28].strip()
    return None


def beas_direct(data):
    """What the store keeps for Bea's direct: its unread count, its read marker and how many
    messages are stored in it. None when there is no such row.

    chatd keeps this file open under WAL. A second connection can read the committed rows; one
    that is busy is asked again.
    """
    path = os.path.join(data, "chat.sqlite")
    if not os.path.exists(path):
        return None
    for _ in range(10):
        try:
            con = sqlite3.connect(path, timeout=2)
            row = con.execute(
                "SELECT c.unread, c.last_read, (SELECT COUNT(*) FROM message m"
                " WHERE m.network = c.network AND m.account = c.account AND m.conversation = c.id)"
                " FROM conversation c WHERE c.network = 'tiny' AND c.account = ? AND c.id = ?",
                (ME, fixture.DIRECT),
            ).fetchone()
            con.close()
            if row is None:
                return None
            return int(row[0]), row[1], int(row[2])
        except sqlite3.Error:
            time.sleep(0.1)
    return None


def write_all(stream, data):
    view = memoryview(data)
    while view:
        written = stream.write(view)
        if not written:
            raise OSError("chatd's pipe took nothing")
        view = view[written:]


def read_exact(stream, count):
    chunks = b""
    while len(chunks) < count:
        got = stream.read(count - len(chunks))
        if not got:
            raise OSError("chatd closed its pipe before the answer was whole")
        chunks += got
    return chunks


def ask(stream, request):
    """One request the way the window sends it: four bytes of length, then JSON. The answer."""
    body = json.dumps(request, separators=(",", ":")).encode()
    write_all(stream, struct.pack("!I", len(body)) + body)
    length = struct.unpack("!I", read_exact(stream, 4))[0]
    if length > 1024 * 1024:
        raise OSError("chatd's answer is larger than a frame")
    return json.loads(read_exact(stream, length))


def chat_pipe(data, pid):
    """chatd's chat pipe, opened the way the window opens it to ask something: `chat.sock` under
    the scratch directory on Unix. On Windows it is a named pipe chatd names after that path.
    Rather than repeat chatd's naming, the driver asks each chat pipe which process serves it
    and keeps the one served by the chatd it started, so it never writes to another tinyclient.
    None when it did not come up in time.
    """
    deadline = time.time() + 10
    if sys.platform != "win32":
        path = os.path.join(data, "chat.sock")
        while time.time() < deadline:
            stream = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            stream.settimeout(30)
            try:
                stream.connect(path)
                return stream
            except OSError:
                stream.close()
                time.sleep(0.1)
        return None

    import ctypes
    import msvcrt
    from ctypes import wintypes

    kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
    kernel32.GetNamedPipeServerProcessId.argtypes = [wintypes.HANDLE, ctypes.POINTER(wintypes.ULONG)]
    kernel32.GetNamedPipeServerProcessId.restype = wintypes.BOOL

    def served_by(stream):
        server = wintypes.ULONG()
        if not kernel32.GetNamedPipeServerProcessId(msvcrt.get_osfhandle(stream.fileno()), ctypes.byref(server)):
            return None
        return server.value

    # A chat pipe is `tinyclient-` and sixteen hex digits. The invite pipe has a word between,
    # and is another program's.
    chat_pipes = re.compile(r"tinyclient-[0-9a-f]{16}$")
    # Each pipe is opened once to ask who serves it, never twice.
    asked = set()
    while True:
        for name in os.listdir("\\\\.\\pipe\\"):
            if not chat_pipes.match(name) or name in asked:
                continue
            try:
                stream = open("\\\\.\\pipe\\" + name, "r+b", buffering=0)
            except OSError:
                # Busy this instant. It is looked at again on the next pass.
                continue
            asked.add(name)
            if served_by(stream) == pid:
                return stream
            stream.close()
        if time.time() >= deadline:
            return None
        time.sleep(0.1)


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

    data = scratch_dir()
    httpd, state = fixture.serve()
    port = httpd.server_address[1]
    env = child_env(data, port)
    chatd = None
    chat = None
    window = None
    try:
        chatd = popen(
            [chatd_bin],
            cwd=data,
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=open(os.path.join(OUT, "chatd.out.log"), "w", encoding="utf-8"),
            stderr=open(os.path.join(OUT, "chatd.err.log"), "w", encoding="utf-8"),
        )
        answered = wait_until(45, lambda: inbox(tiny_bin, env, data)[0] == 0)
        step("chatd answers on the scratch directory", answered and chatd.poll() is None)
        if not answered:
            return 1

        if SABOTAGE:
            step("sabotage has no Tiny direct to mark unread", beas_direct(data) is None)
            # A sabotage run is supposed to fail the real check. The line above records what
            # the empty directory showed; the scenario itself did not see the direct.
            step(CHECK, False)
            return 1

        # The handshake was held until the first list was stored, so Bea's direct exists; and
        # ready went down the socket before anything the driver queues.
        ready = state.ready_sent.wait(30)
        step("the live socket is up and said ready", ready)
        if not ready:
            return 1

        chat = chat_pipe(data, chatd.pid)
        step("the driver reaches chatd's pipe, as the window does", chat is not None)
        if chat is None:
            return 1

        for frame in fixture.live_direct(state):
            state.say(frame)
        arrived = wait_until(20, lambda: (beas_direct(data) or (0, "", 0))[2] == len(fixture.POSTS))
        step("three live messages from Bea are stored, the oldest with the id that sorts last", arrived)
        if not arrived:
            return 1

        # The person read the chat: what the window asks for once the newest message is on screen.
        read = ask(chat, {"op": "mark_read", "conversation": BEA, "message_id": ""})
        cleared = wait_until(10, lambda: badge_of(inbox(tiny_bin, env, data)[1], "Bea") == "")
        step("reading the chat clears its badge", read == {"op": "ok"} and cleared)
        if read != {"op": "ok"} or not cleared:
            return 1

        # "Mark unread from here" on the middle message, the first that counts as unread again.
        marked = ask(chat, {"op": "mark_unread", "conversation": BEA, "message_id": fixture.MIDDLE})
        text = inbox(tiny_bin, env, data)[1]
        shown = badge_of(text, "Bea")
        marker = (beas_direct(data) or (None, None, 0))[1]
        right = marked == {"op": "ok"} and shown == UNREAD_AFTER_MARK and marker == fixture.FIRST
        detail = CHECK
        if not right:
            said = marked.get("op") if isinstance(marked, dict) else marked
            detail += " (Bea shows %s, the marker is %r, chatd said %s)" % (shown, marker, said)
        step(detail, right)
        if not right:
            with open(os.path.join(OUT, "inbox.txt"), "w", encoding="utf-8") as handle:
                handle.write(text)
            return 1

        if not NO_WINDOW:
            window = popen([tiny_bin], cwd=data, env=env, stdin=subprocess.DEVNULL, creationflags=0)
            opened = wait_until(20, lambda: window.poll() is None)
            step("window stays open", opened)
            if opened:
                time.sleep(2.0)
                shown = badge_of(inbox(tiny_bin, env, data)[1], "Bea")
                marker = (beas_direct(data) or (None, None, 0))[1]
                step(
                    "the badge and the marker are still there after the window's own refresh",
                    shown == UNREAD_AFTER_MARK and marker == fixture.FIRST,
                )
    finally:
        if chat is not None:
            chat.close()
        stop(window)
        stop(chatd)
        fixture.stop(httpd, state)
        with open(os.path.join(OUT, "fixture.log"), "w", encoding="utf-8") as handle:
            handle.write("\n".join(state.log) + "\n")
    return 1 if FAILED else 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except Exception as error:
        step("driver: %s" % error, False)
        print("driver: %s" % error, file=sys.stderr)
        sys.exit(1)
