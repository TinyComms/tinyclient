#!/usr/bin/env python3
"""After a restart chatd asks the phone for no page again that a Messages chat read, and no page
again that already said it has no preview.

Starts this build's chatd with the scripted phone (TINYCLIENT_MESSAGES_FAKE) on an isolated
TINYCLIENT_DIR, steers it over its control file the way tests/messages.rs does, and speaks
chatd's real socket. The phone scripts Grace's chat with a hundred lines, and a page server on
loopback counts what chatd asks it for.

The first run reads the chat back to its first line and shows three links from Grace: a page
that says nothing about itself, a page that is down, and a page with a preview. chatd is then
stopped and started again on the same directory. The fixed build asks the phone for no page of
the unchanged chat, fetches neither the page that said nothing nor the one with a preview
again, and looks six links up one at a time. The page that was down is asked for once more: that
it could not be got says nothing about the link, and the site may be up by now. A build from
before the change asks for the newest page again, fetches the page that said nothing again, and
fetches the six at once, so this driver fails there.

Env from the lab: E2E_OUT, E2E_T0, E2E_APP_DIR. E2E_NO_WINDOW=1 skips the window, for a run with
no display.

This build's window is open once for the whole run, on chatd's own directory, so the recording
shows the app: the Mac's recorder films the one process `app.pid` names and no other. When the
first chatd is gone, the window starts the second one itself, as it does when chatd dies;
without a window the driver starts it. The pages, what chatd asked the phone for and how many it
asked at once are in no text the app prints, so they are read from the page server's count and
from chatd over its socket. Three steps are red on `main`. "a page that said it has no preview is
not fetched again after a restart" and "six links are looked up one at a time, not a thread
each" because of chatd's code. "an unchanged chat is not asked for a page again" only because
`main`'s scripted phone does not say when a chat last changed, so chatd must ask: the fix itself
is on `main` since #1028, and this change teaches the phone to say it. A kept preview is not
fetched again on `main` either, so that step shows nothing new.
"""

from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
import re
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
NO_WINDOW = os.environ.get("E2E_NO_WINDOW") == "1"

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
    chatd_bin, tiny_bin = binaries(APP)
    if not os.path.isfile(chatd_bin) or not os.path.isfile(tiny_bin):
        step("chatd and tinyclient are in E2E_APP_DIR", False)
        return 1

    server, base = pages()
    try:
        # A profile of this run alone, empty at the start. chatd's socket lives in it, and a
        # socket's path may not be long: so under /tmp on a Mac or a Linux machine.
        with tempfile.TemporaryDirectory(prefix="tiny-msg-", dir=None if sys.platform == "win32" else "/tmp") as temp:
            profile = os.path.join(temp, "data")
            os.makedirs(profile)
            drive(chatd_bin, tiny_bin, profile, base)
            keep(profile)
    finally:
        server.shutdown()
        server.server_close()
    return 1 if FAILED else 0


def key(id):
    return {"network": "messages", "account": ME, "id": id}


def wait(what, look, seconds=15):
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
    # The chat pipes open before chatd starts are another program's, or another chatd's.
    seen = chat_pipes() if sys.platform == "win32" else set()
    return subprocess.Popen([binary], **kwargs), logs, env, seen


def stop(process):
    if process.poll() is None:
        process.terminate()
        try:
            process.wait(timeout=5)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait(timeout=5)


def running(process, data, seen, what):
    """A connection to chatd's socket, once chatd is up and listening."""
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


def answering(data):
    """True while a chatd still answers on `data`."""
    try:
        chat = Chat(data)
    except OSError:
        return False
    live = ask(chat, {"op": "status"}) is not None
    chat.close()
    return live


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
# A page that answers and says nothing about itself: there is no preview to get, and that is kept.
BARE = b'<!doctype html><html><head></head><body><p>Nothing to show here.</p></body></html>'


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
        if self.path.startswith("/dead"):
            status, body = (404, b"gone")
        elif self.path.startswith("/bare/"):
            status, body = (200, BARE)
        else:
            status, body = (200, PAGE)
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


def drive(chatd_bin, tiny_bin, data, base):
    control, calls = (os.path.join(data, name) for name in ("messages.ctl", "messages.calls"))
    bare = "See " + base + "/bare/kept"
    dead = "See " + base + "/dead"
    good = "Look at " + base + "/good"
    read = empty = 0

    def first(chat):
        nonlocal read, empty
        # The first run reads Grace's chat back to its first line.
        if wait("Messages is connected", lambda: connected(chat)) is None:
            return
        if wait("the phone's hundred lines are read back to the first", lambda: (len(lines(chat)) == 100) or None) is None:
            return
        if wait("the chat with no message is read too", lambda: (asked(calls, "history " + CLUB) >= 1) or None) is None:
            return
        read, empty = asked(calls, "history " + GRACE), asked(calls, "history " + CLUB)
        step("the hundred lines came in %d pages" % read, read >= 3)

        # Links are looked up one after another, first asked first answered, so all three are
        # done once the last shows its preview.
        step("Grace sends a link to a page that says nothing about itself", steer(control, "incoming grace " + bare))
        step("Grace sends a link to a page that is down", steer(control, "incoming grace " + dead))
        step("Grace sends a link to a page with a preview", steer(control, "incoming grace " + good))
        kept = wait("the page's preview is kept on its message", lambda: preview(chat, "/good"))
        if kept is not None:
            step("the preview is the page's own", kept.get("title") == "Kept page" and kept.get("site") == "Club News")
        step("the page that says nothing was looked up once", hits("/bare/kept") == 1)
        step("the page that is down was looked up once", hits("/dead") == 1)
        step("the page with a preview was looked up once", hits("/good") == 1)

    def shown(chat):
        return all(preview(chat, "/slow/%d" % n) for n in range(SLOW)) or None

    def second(chat):
        # The chat with no message is asked for on every connection. That ask says the
        # background read has had its turn over the chats, Grace's included.
        if wait("Messages is connected again", lambda: connected(chat)) is None:
            return
        if wait("the background read has had its turn", lambda: (asked(calls, "history " + CLUB) > empty) or None) is None:
            return
        time.sleep(1.0)
        step("an unchanged chat is not asked for a page again", asked(calls, "history " + GRACE) == read)

        step("Grace sends the message with the kept link again", steer(control, "incoming grace " + good))
        time.sleep(1.0)
        still = preview(chat, "/good")
        step("the kept preview is still on its message after the restart",
             still is not None and still.get("title") == "Kept page")
        step("a kept preview is not fetched again after a restart", hits("/good") == 1)

        step("Grace sends the message with the silent link again", steer(control, "incoming grace " + bare))
        time.sleep(1.0)
        step("a page that said it has no preview is not fetched again after a restart", hits("/bare/kept") == 1)

        # That the page could not be got says nothing about the link, and the site may be up by
        # now: it is asked for again.
        step("Grace sends the message with the link that was down again", steer(control, "incoming grace " + dead))
        step("a page that could not be got is asked for again", wait_until(5, lambda: hits("/dead") == 2))

        # Six lines of different lengths: the scripted phone names a message after its length.
        for n in range(SLOW):
            steer(control, "incoming grace %s%d %s/slow/%d" % ("#" * (n + 1), n, base, n))
        if wait("six slow pages each show their preview", lambda: shown(chat), 20) is None:
            return
        step("six links are looked up one at a time, not a thread each", COUNT[1] == 1)
        step("each slow page was looked up once", all(hits("/slow/%d" % n) == 1 for n in range(SLOW)))

    # One chatd on the profile for each run, steered through its socket, and the window open on
    # it from the first to the last step.
    process, logs, env, seen = start(chatd_bin, data, 1)
    chat = None
    window = None
    try:
        chat = running(process, data, seen, "chatd opens its socket")
        if chat is not None:
            if not NO_WINDOW:
                window = open_window(tiny_bin, data, env)
                opened = wait_until(30, lambda: window.poll() is not None or window_open(window, data))
                step("the window opens on chatd's own directory", opened and window_open(window, data))
            first(chat)
        if not read:
            # Nothing was read, so there is nothing to compare a restart with.
            return
        # The second run finds everything the first one stored. The first chatd is asked to
        # stop, and the window starts the next one itself, as it does when chatd dies.
        before = (ask(chat, {"op": "status"}) or {}).get("started")
        step("chatd stops when it is asked", ask(chat, {"op": "shutdown"}) is not None)
        chat.close()
        chat = None
        if window is None:
            stop(process)
            for handle in logs:
                handle.close()
            process, logs, env, seen = start(chatd_bin, data, 2)
            chat = running(process, data, seen, "chatd opens its socket again")
        else:
            chat = restarted(data, before)
        if chat is not None:
            second(chat)
    finally:
        # The window first: a shell that outlives its chatd starts another.
        stop(window)
        if chat is not None:
            # Not this driver's process when the window started it: asked over its socket, as
            # the window asks at quit.
            ask(chat, {"op": "shutdown"})
            chat.close()
        stop(process)
        for handle in logs:
            handle.close()
        if chat is not None:
            step("chatd is gone when the run is over", wait_until(10, lambda: not answering(data)))


if __name__ == "__main__":
    sys.exit(main())
