#!/usr/bin/env python3
"""After a restart chatd asks neither the phone nor the pages again for what a Messages chat already has.

Starts this build's chatd with the scripted phone (TINYCLIENT_MESSAGES_FAKE) on an isolated
TINYCLIENT_DIR, steers it over its control file the way tests/messages.rs does, and speaks
chatd's real socket. The phone scripts Grace's chat with a hundred lines, and a page server on
loopback counts what chatd asks it for.

The first run reads the chat back to its first line and shows two links from Grace: a page with
no preview to show and a page with one. chatd is then stopped and started again on the same
directory. The fixed build asks the phone for no page of the unchanged chat, fetches neither
link again, and looks six links up one at a time. A build from before the fix asks for the
newest page again, fetches the link without a preview again, and fetches the six at once, so
this driver fails there.

Env from the lab: E2E_OUT, E2E_T0, E2E_APP_DIR.
"""

from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
import shutil
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time

OUT = os.environ.get("E2E_OUT", "")
T0 = float(os.environ.get("E2E_T0") or time.time())
APP = os.environ.get("E2E_APP_DIR", "")

ME = "phone-ada"
GRACE = "phone-grace"
CLUB = "phone-club"
SESSION = json.dumps({"account": ME, "name": "Ada Quill"})
SLOW = 6
HOLD = 1.0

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


def sip13(data):
    """Rust's `DefaultHasher`: SipHash-1-3 with both keys zero."""
    mask = (1 << 64) - 1
    v0, v1, v2, v3 = 0x736F6D6570736575, 0x646F72616E646F6D, 0x6C7967656E657261, 0x7465646279746573

    def turn():
        nonlocal v0, v1, v2, v3
        v0 = (v0 + v1) & mask
        v1 = ((v1 << 13) | (v1 >> 51)) & mask
        v1 ^= v0
        v0 = ((v0 << 32) | (v0 >> 32)) & mask
        v2 = (v2 + v3) & mask
        v3 = ((v3 << 16) | (v3 >> 48)) & mask
        v3 ^= v2
        v0 = (v0 + v3) & mask
        v3 = ((v3 << 21) | (v3 >> 43)) & mask
        v3 ^= v0
        v2 = (v2 + v1) & mask
        v1 = ((v1 << 17) | (v1 >> 47)) & mask
        v1 ^= v2
        v2 = ((v2 << 32) | (v2 >> 32)) & mask

    whole = len(data) - len(data) % 8
    for at in range(0, whole, 8):
        word = int.from_bytes(data[at:at + 8], "little")
        v3 ^= word
        turn()
        v0 ^= word
    last = ((len(data) & 0xFF) << 56) | int.from_bytes(data[whole:], "little")
    v3 ^= last
    turn()
    v0 ^= last
    v2 ^= 0xFF
    for _ in range(3):
        turn()
    return (v0 ^ v1 ^ v2 ^ v3) & mask


def connect(sock_path):
    """chatd's socket: a file on Unix, a named pipe on Windows. The pipe is named with the
    hasher's hash of that path (crates/protocol/src/ipc.rs)."""
    if sys.platform == "win32":
        path = os.fsencode(sock_path)
        return open("\\\\.\\pipe\\tinyclient-%016x" % sip13(len(path).to_bytes(8, "little") + path), "r+b", buffering=0)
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


def keep(profile):
    """What the run leaves behind for a reader: the phone's record of what chatd asked for,
    and chatd's own log."""
    for name, kept in (("messages.calls", "messages.calls"), (os.path.join("logs", "chatd.log"), "chatd.log")):
        source = os.path.join(profile, name)
        if os.path.isfile(source):
            shutil.copy(source, os.path.join(OUT, kept))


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

    server, base = pages()
    try:
        # A profile of this run alone, empty at the start. chatd's socket lives in it, and a
        # socket's path may not be long: so under /tmp on a Mac or a Linux machine.
        with tempfile.TemporaryDirectory(prefix="tiny-msg-", dir=None if sys.platform == "win32" else "/tmp") as temp:
            profile = os.path.join(temp, "data")
            os.makedirs(profile)
            drive(binary, profile, base)
            keep(profile)
    finally:
        server.shutdown()
        server.server_close()
    return 1 if FAILED else 0


def key(id):
    return {"network": "messages", "account": ME, "id": id}


def wait(what, chat, look, seconds=15):
    deadline = time.time() + seconds
    while time.time() < deadline:
        found = look()
        if found is not None:
            step(what, True)
            return found
        time.sleep(0.2)
    step(what, False)
    return None


def ask(chat, request):
    try:
        return chat.ask(request)
    except Exception:
        return None


def connected(chat):
    answer = ask(chat, {"op": "status"}) or {}
    return any(account.get("link") == "connected" for account in answer.get("accounts", [])) or None


def messages(chat, id):
    answer = ask(chat, {"op": "messages", "conversation": key(id), "page": {"at": "newest"}, "limit": 100})
    return (answer or {}).get("messages", [])


def lines(chat):
    return [message for message in messages(chat, GRACE) if message.get("text", "").startswith("line ")]


def preview(chat, needle):
    """The first preview on a message of Grace's that links to `needle`, once it has one."""
    for message in messages(chat, GRACE):
        if needle in message.get("text", "") and message.get("previews"):
            return message["previews"][0]
    return None


def asked(calls, what):
    """How many times the phone wrote a line that starts with `what` to its record."""
    try:
        with open(calls, encoding="utf-8") as handle:
            return sum(1 for line in handle if line.startswith(what))
    except OSError:
        return 0


def start(binary, data, run):
    """chatd on `data`, started the way a person starts it."""
    env = os.environ.copy()
    env.update(TINYCLIENT_DIR=data, TINYCLIENT_MESSAGES_FAKE="1", TINYCLIENT_MESSAGES_MANY="100",
               TINYCLIENT_SESSION_MESSAGES=SESSION)
    for name in ("TINYCLIENT_MESSAGES_OFFLINE", "TINYCLIENT_MESSAGES_RELAY", "TINYCLIENT_SESSION_DISCORD",
                 "TINYCLIENT_SESSION_SLACK", "TINYCLIENT_SESSION_TELEGRAM", "TINYCLIENT_SESSION_TEAMS",
                 "TINYCLIENT_SESSION_SIGNAL"):
        env.pop(name, None)
    kwargs = {"cwd": data, "env": env, "stdin": subprocess.DEVNULL}
    if sys.platform == "win32":
        kwargs["creationflags"] = 0x08000000
    logs = [open(os.path.join(OUT, "chatd-%d.%s.log" % (run, kind)), "w", encoding="utf-8") for kind in ("out", "err")]
    kwargs["stdout"], kwargs["stderr"] = logs
    return subprocess.Popen([binary], **kwargs), logs


def stop(process):
    if process.poll() is None:
        process.terminate()
        try:
            process.wait(timeout=5)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait(timeout=5)


def running(process, sock_path, what):
    """A connection to chatd's socket, once chatd is up and listening."""
    deadline = time.time() + 15
    while time.time() < deadline:
        if process.poll() is not None:
            step(what, False)
            return None
        try:
            chat = Chat(sock_path)
            step(what, True)
            return chat
        except OSError:
            time.sleep(0.1)
    step(what, False)
    return None


def steer(control, line):
    """Appends a line to the phone's control file and waits until the phone has taken it."""
    deadline = time.time() + 10
    while not os.path.exists(control) and time.time() < deadline:
        time.sleep(0.05)
    if not os.path.exists(control):
        return False
    with open(control, "a", encoding="utf-8", newline="\n") as handle:
        handle.write(line + "\n")
    end = os.path.getsize(control)
    while time.time() < deadline:
        try:
            with open(control + ".taken", encoding="utf-8") as handle:
                at = int(handle.read().strip() or 0)
        except (OSError, ValueError):
            # The phone rewrites how far it has read; an empty or half-written count waits.
            at = 0
        if at >= end:
            return True
        time.sleep(0.05)
    return False


HITS = {}
COUNT = [0, 0]
LOCK = threading.Lock()

PAGE = (b'<!doctype html><html><head><meta property="og:title" content="Kept page">'
        b'<meta property="og:site_name" content="Club News">'
        b'<meta property="og:description" content="Tuesday at seven."></head><body>ok</body></html>')


class Pages(BaseHTTPRequestHandler):
    """Counts every request, and how many are open at once. A slow page waits before it answers."""

    def do_GET(self):
        with LOCK:
            HITS[self.path] = HITS.get(self.path, 0) + 1
            COUNT[0] += 1
            COUNT[1] = max(COUNT[1], COUNT[0])
        if self.path.startswith("/slow/"):
            time.sleep(HOLD)
        with LOCK:
            # Counted out before the answer: a client that comes back at once is never two.
            COUNT[0] -= 1
        status, body = (404, b"gone") if self.path == "/dead" else (200, PAGE)
        self.send_response(status)
        self.send_header("Content-Type", "text/html")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *args):
        pass


def pages():
    server = ThreadingHTTPServer(("127.0.0.1", 0), Pages)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return server, "http://127.0.0.1:%d" % server.server_address[1]


def hits(path):
    return HITS.get(path, 0)


def drive(binary, data, base):
    sock_path, control, calls = (os.path.join(data, name) for name in ("chat.sock", "messages.ctl", "messages.calls"))
    dead = "See " + base + "/dead"
    good = "Look at " + base + "/good"
    read = empty = 0

    def with_chatd(run, what, act):
        """chatd on the profile for `act` to steer through its socket, and stopped after."""
        process, logs = start(binary, data, run)
        chat = running(process, sock_path, what)
        try:
            if chat is not None:
                act(chat)
        finally:
            if chat:
                chat.close()
            stop(process)
            for handle in logs:
                handle.close()

    def first(chat):
        nonlocal read, empty
        # The first run reads Grace's chat back to its first line.
        if wait("Messages is connected", chat, lambda: connected(chat)) is None:
            return
        if wait("the phone's hundred lines are read back to the first", chat, lambda: (len(lines(chat)) == 100) or None) is None:
            return
        if wait("the chat with no message is read too", chat, lambda: (asked(calls, "history " + CLUB) >= 1) or None) is None:
            return
        read, empty = asked(calls, "history " + GRACE), asked(calls, "history " + CLUB)
        step("the hundred lines came in %d pages" % read, read >= 3)

        # Links are looked up first asked first answered, so the one with no page is done
        # once the other shows its preview.
        step("Grace sends a link to a page with no preview", steer(control, "incoming grace " + dead))
        step("Grace sends a link to a page with a preview", steer(control, "incoming grace " + good))
        kept = wait("the page's preview is kept on its message", chat, lambda: preview(chat, "/good"))
        if kept is not None:
            step("the preview is the page's own", kept.get("title") == "Kept page" and kept.get("site") == "Club News")
        step("the link with no page was looked up once", hits("/dead") == 1)
        step("the page with a preview was looked up once", hits("/good") == 1)

    def shown(chat):
        return all(preview(chat, "/slow/%d" % n) for n in range(SLOW)) or None

    def second(chat):
        # The chat with no message is asked for on every connection. That ask says the
        # background read has had its turn over the chats, Grace's included.
        if wait("Messages is connected again", chat, lambda: connected(chat)) is None:
            return
        if wait("the background read has had its turn", chat, lambda: (asked(calls, "history " + CLUB) > empty) or None) is None:
            return
        time.sleep(1.0)
        step("an unchanged chat is not asked for a page again", asked(calls, "history " + GRACE) == read)

        step("Grace sends the message with the kept link again", steer(control, "incoming grace " + good))
        time.sleep(1.0)
        still = preview(chat, "/good")
        step("the kept preview is still on its message after the restart",
             still is not None and still.get("title") == "Kept page")
        step("a kept preview is not fetched again after a restart", hits("/good") == 1)

        step("Grace sends the message with the other link again", steer(control, "incoming grace " + dead))
        time.sleep(1.0)
        step("a link that had no preview is not fetched again after a restart", hits("/dead") == 1)

        # Six lines of different lengths: the scripted phone names a message after its length.
        for n in range(SLOW):
            steer(control, "incoming grace %s%d %s/slow/%d" % ("#" * (n + 1), n, base, n))
        if wait("six slow pages each show their preview", chat, lambda: shown(chat), 20) is None:
            return
        step("six links are looked up one at a time, not a thread each", COUNT[1] == 1)
        step("each slow page was looked up once", all(hits("/slow/%d" % n) == 1 for n in range(SLOW)))

    with_chatd(1, "chatd opens its socket", first)
    if not read:
        # Nothing was read, so there is nothing to compare a restart with.
        return
    # The second run finds everything the first one stored.
    with_chatd(2, "chatd opens its socket again", second)


if __name__ == "__main__":
    sys.exit(main())
