#!/usr/bin/env python3
"""The read receipts and typing a Signal phone shared are kept over a chatd restart.

Starts this build's chatd with the scripted Signal wire (TINYCLIENT_SIGNAL_FAKE), steers it
over its control file the way tests/signal.rs does, and speaks chatd's real socket, opened the
way the window opens it: `chat.sock` under the scratch directory on Unix, and on Windows the
named pipe chatd names after that path. The phone shares its settings at the first connect
(read receipts on, typing on), then is away for one restart (an empty signal.phone-away), so it
says nothing at the next connect. A read now asks the wire for "read receipts=true", a typing
signal goes out, and a message sent here does not say "Read receipts are off". The phone's word
is kept under signal/<account>.settings, and when the phone answers later with receipts off, no
receipt goes out.

Once the second chatd answers, this build's tinyclient opens on the same scratch directory and
with chatd's environment; its pid goes to app.pid for the lab's recorder, and the Inbox these
steps change is on camera until the drive ends. What the window shows is read as well, as lines
from `tinyclient --text`: Signal connected, and Grace's row unread, read, and the lines on it.
What went over the wire, the note on the sent message and the kept file are in no text the app
prints, so they are read from chatd's answers and from the wire's log. A build from before the
fix forgets the settings with its memory: the read goes out as "receipts=false", no typing
signal is sent, the message says the receipts are off and nothing is kept, so this driver fails
there.

The window goes before chatd does: a shell that outlives its chatd starts another.

Env from the lab: E2E_OUT, E2E_T0, E2E_APP_DIR. E2E_NO_WINDOW=1 skips the window, for a run
with no display.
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
GRACE = "b2b2b2b2-0000-4000-8000-000000000002"
GROUP = "g.5a175a175a175a175a175a175a175a175a175a175a175a175a175a175a175a17"
SESSION = json.dumps({"aci": ME, "name": "Ada Quill", "vault": "00"})
# Grace's messages are dated now, as messages are. The Inbox leaves out a row that nobody touched
# for thirty days once nothing in it is unread, so a row dated from a fixed day of the past would
# leave it as soon as her message is read.
T0MS = int(time.time() * 1000)
FIRST = 1_000
SECOND = 2_000
# Grace's direct as the Inbox lists it: Signal's label, then her name.
GRACE_ROW = ("Signal", "Grace Ombra")
# A chat pipe on Windows is `tinyclient-` and sixteen hex digits (`protocol::ipc::socket_path`).
# The invite pipe has a word between, and is another program's.
CHAT_PIPE = re.compile(r"tinyclient-[0-9a-f]{16}$")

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


def app_bins(app_dir):
    """chatd and the window of this build, where the lab put them."""
    if sys.platform == "win32":
        return os.path.join(app_dir, "chatd.exe"), os.path.join(app_dir, "tinyclient.exe")
    if sys.platform == "darwin" and app_dir.endswith(".app"):
        mac = os.path.join(app_dir, "Contents", "MacOS")
        return os.path.join(mac, "chatd"), os.path.join(mac, "tinyclient")
    return os.path.join(app_dir, "chatd"), os.path.join(app_dir, "tinyclient")


def pipes():
    """The named pipes there are on Windows now, by name; nothing elsewhere. Empty when they
    cannot be listed this instant."""
    if sys.platform != "win32":
        return []
    try:
        return os.listdir("\\\\.\\pipe\\")
    except OSError:
        return []


def served_by(stream):
    """The process serving the Windows pipe `stream` is open to, as the system reports it."""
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


def chat_stream(sock_path, pid, known):
    r"""chatd's chat socket, opened the way the window opens it: the file `chat.sock` under the
    scratch directory on Unix. Windows has no file there: chatd listens at a named pipe it names
    after that path, so the driver lists `\\.\pipe\` and opens the one `tinyclient-*` pipe that
    appeared since `known` was listed, before chatd started, and that the chatd it started
    serves (asked the way tiny-mark-unread-order's driver asks). It never writes to another
    tinyclient's chatd. OSError until that pipe is there."""
    if sys.platform != "win32":
        stream = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        stream.settimeout(5)
        try:
            stream.connect(sock_path)
        except OSError:
            stream.close()
            raise
        return stream
    for name in pipes():
        if name in known or not CHAT_PIPE.match(name):
            continue
        try:
            stream = open("\\\\.\\pipe\\" + name, "r+b", buffering=0)
        except OSError:
            # Busy this instant. It is looked at again on the next pass.
            continue
        server = served_by(stream)
        if server == pid:
            return stream
        stream.close()
        if server is not None:
            # Another chatd's, or another program's: it is not opened again.
            known.add(name)
    raise OSError("chatd's pipe is not there yet")


def write_all(stream, data):
    view = memoryview(data)
    while view:
        written = stream.write(view)
        if not written:
            raise RuntimeError("chatd's socket took nothing")
        view = view[written:]


class Chat:
    def __init__(self, stream):
        self.stream = stream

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
    answer = ask(chat, {"op": "messages", "conversation": key(GRACE), "page": {"at": "newest"}, "limit": 100})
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


def inbox(tinyclient, env, data):
    """The window's states as lines: `tinyclient --text`, asked on the scratch directory with
    chatd's environment. Its exit code and what it printed."""
    done = subprocess.run(
        [tinyclient, "--text"],
        cwd=data,
        env=env,
        capture_output=True,
        encoding="utf-8",
        errors="replace",
        timeout=30,
        **({"creationflags": 0x08000000} if sys.platform == "win32" else {}),
    )
    return done.returncode, done.stdout


def inbox_row(text, label, title):
    """One Inbox row as `--text` prints it: its unread number ("" when none) and its line. None
    when no row has that title.

    A row is `"{:<8} {:<24} {:>3} {:>4}  {}"`: the network's label padded to 8, the title to 24,
    the unread number in 3, the age in 4, then the line. A label shorter than 8 is padded and a
    longer one is not cut, so the title starts after the label padded to 8 and one space.
    """
    prefix = label.ljust(8) + " "
    for line in text.splitlines():
        if not line.startswith(prefix):
            continue
        rest = line[len(prefix):]
        if len(rest) < 35 or rest[:24].rstrip() != title:
            continue
        return rest[25:28].strip(), rest[35:]
    return None


def says_connected(network, tiny_bin, env, data):
    """True when `tinyclient --text` says `network` is connected, as the window's list of
    accounts does."""
    code, text = inbox(tiny_bin, env, data)
    return code == 0 and "%s Connected" % network in text.splitlines()


def shown(what, unread, line, tiny_bin, env, data, seconds=10):
    """One step, read from the app as the window draws its rows: `tinyclient --text` lists
    Grace's with this unread number ("" for none) and, when `line` is given, that line under her
    name. Waits for it; a step that fails says what the Inbox said instead."""
    deadline = time.time() + seconds
    found = None
    while time.time() < deadline:
        found = inbox_row(inbox(tiny_bin, env, data)[1], *GRACE_ROW)
        if found is not None and found[0] == unread and (line is None or line in found[1]):
            step(what, True)
            return True
        time.sleep(0.2)
    said = "no row for Grace" if found is None else "unread %r and %r on it" % found
    step("%s (%s)" % (what, said), False)
    return False


def popen(args, **kwargs):
    """A process started with no console window of its own on Windows, unless it is given other
    flags."""
    if sys.platform == "win32":
        kwargs["creationflags"] = kwargs.get("creationflags", 0x08000000)
    return subprocess.Popen(args, **kwargs)


def stop(proc):
    """A process off, and gone: asked first, made to if it does not go."""
    if proc is None or proc.poll() is not None:
        return
    proc.terminate()
    try:
        proc.wait(timeout=5)
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait(timeout=5)


def window_log(data):
    """What the window has written to its log under the scratch directory, as it stands."""
    try:
        with open(os.path.join(data, "logs", "tinyclient.log"), "rb") as handle:
            return handle.read()
    except OSError:
        return b""


def open_window(tiny_bin, env, data):
    """This build's window on chatd's scratch directory and environment, its pid in app.pid for
    the lab's recorder. The process, once the window says in its log that it is open or 20 s
    pass. None when the run has no display (E2E_NO_WINDOW)."""
    if NO_WINDOW:
        return None
    window = popen([tiny_bin], cwd=data, env=env, stdin=subprocess.DEVNULL, creationflags=0)
    with open(os.path.join(OUT, "app.pid"), "w", encoding="utf-8") as handle:
        handle.write(str(window.pid))
    deadline = time.time() + 20
    while window.poll() is None and b"tinyclient: window open" not in window_log(data):
        if time.time() >= deadline:
            break
        time.sleep(0.1)
    step("the window opens", window.poll() is None and b"tinyclient: window open" in window_log(data))
    return window


def launch(binary, kwargs, stem, sock_path):
    """chatd, its output in OUT under `stem`, once its socket answers: (process, Chat, its logs)."""
    out = open(os.path.join(OUT, stem + ".out.log"), "w", encoding="utf-8")
    err = open(os.path.join(OUT, stem + ".err.log"), "w", encoding="utf-8")
    # Listed before chatd starts: a chat pipe that is not among these appeared since.
    known = set(pipes())
    proc = popen([binary], stdout=out, stderr=err, **kwargs)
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
            chat = Chat(chat_stream(sock_path, proc.pid, known))
        except OSError:
            time.sleep(0.1)
    return proc, chat, (out, err)


def stop_chatd(proc, chat, logs, sock_path):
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


def before_restart(chat, control, data, tiny_bin, env):
    wait("chatd answers its status", chat, lambda: ask(chat, {"op": "status"}))
    if not connected(chat, "Signal is connected"):
        return
    wait("the fake's group is known", chat, lambda: conversation(chat, GROUP))

    # Grace writes. The settings came with the connect, before her message did.
    steer(control, "incoming grace %d Still on for Tuesday?" % (T0MS + FIRST))
    wait("Grace's message is stored, unread", chat, lambda: unread(chat, 1))
    shown("the Inbox lists Grace's message unread", "1", "Still on for Tuesday?", tiny_bin, env, data)


def after_restart(chat, control, data, tiny_bin, env):
    calls = os.path.join(data, "signal.calls")
    kept = os.path.join(data, "signal", ME + ".settings")
    connected(chat, "Signal is connected again, with the phone away")
    wait("the Inbox says Signal is connected", chat, lambda: says_connected("Signal", tiny_bin, env, data) or None, 10)

    # The phone said nothing at this connect, so the read goes out as it last said: with a receipt.
    first = "%d-%s" % (T0MS + FIRST, GRACE)
    step("marking Grace's message read is taken", ask(chat, {"op": "mark_read", "conversation": key(GRACE), "message_id": first}) == {"op": "ok"})
    heard = wait("chatd tells Signal the message is read", chat, lambda: next((c for c in lines(calls) if c.startswith("read receipts=") and c.endswith(" " + first)), None))
    step("the read carries a receipt, as the phone last said (%s)" % heard, heard == "read receipts=true " + first)
    shown("the Inbox shows Grace's message read", "", "Still on for Tuesday?", tiny_bin, env, data)

    ask(chat, {"op": "typing", "conversation": key(GRACE)})
    wait("a typing signal goes out", chat, lambda: next((c for c in lines(calls) if c == "typing %s started" % GRACE), None))

    ask(chat, {"op": "send", "conversation": key(GRACE), "client_id": "kept-1", "text": "Tuesday, then"})
    # Read back, as the shell does: the answer to the send does not carry the note.
    ours = wait("the message sent now is in the conversation", chat, lambda: next((m for m in stored(chat) if m.get("client_id") == "kept-1" and m.get("id") != "kept-1"), None))
    note = (ours or {}).get("receipt_note")
    step("a message sent now does not say the receipts are off (it says: %r)" % note, ours is not None and not note)
    # Without a window the row's new line lands late: chatd learns the send's end from the
    # wire's answer alone, so this waits as long as a slow wire may take.
    shown("the Inbox shows the line sent", "", "Tuesday, then", tiny_bin, env, data, seconds=20)

    said = wait("the phone's last word is kept", chat, lambda: json_file(kept), seconds=5)
    step("what is kept says receipts and typing are on (%s)" % said, bool(said) and said.get("read_receipts") is True and said.get("typing") is True)

    # The phone is back and turned the receipts off: its word wins, and none goes out.
    # Her message carries a scripted time from before the line sent here, so the row may keep
    # that line: only its number is looked at.
    steer(control, "incoming grace %d Bring the score sheet" % (T0MS + SECOND))
    wait("Grace's second message is stored, unread", chat, lambda: unread(chat, 1))
    shown("the Inbox counts Grace's second message unread", "1", None, tiny_bin, env, data)
    steer(control, "receipts off")
    wait("the phone's later word is kept", chat, lambda: (json_file(kept) or {}).get("read_receipts") is False or None, seconds=5)
    second = "%d-%s" % (T0MS + SECOND, GRACE)
    step("marking the second message read is taken", ask(chat, {"op": "mark_read", "conversation": key(GRACE), "message_id": second}) == {"op": "ok"})
    wait("the phone's later word is honoured: the read goes out with no receipt", chat, lambda: next((c for c in lines(calls) if c == "read receipts=false " + second), None))
    shown("the Inbox shows Grace's second message read", "", None, tiny_bin, env, data)


def main():
    global STEPS
    if not OUT or not APP:
        print("E2E_OUT and E2E_APP_DIR are required", file=sys.stderr)
        return 1
    os.makedirs(OUT, exist_ok=True)
    STEPS = os.path.join(OUT, "steps.jsonl")
    open(STEPS, "w", encoding="utf-8").close()
    chatd_bin, tiny_bin = app_bins(APP)
    if not os.path.isfile(chatd_bin) or not os.path.isfile(tiny_bin):
        step("chatd and tinyclient are in E2E_APP_DIR", False)
        return 1

    data = os.path.join(OUT, "data")
    os.makedirs(data, exist_ok=True)
    sock_path = os.path.join(data, "chat.sock")
    control = os.path.join(data, "signal.ctl")
    open(control, "a", encoding="utf-8").close()
    env = os.environ.copy()
    env["TINYCLIENT_DIR"] = data
    env["TINYCLIENT_SIGNAL_FAKE"] = "1"
    # The window says in its log when it is open, on this level.
    env["TINYCLIENT_LOG_LEVEL"] = "info"
    env["TINYCLIENT_SESSION_SIGNAL"] = SESSION
    env.pop("TINYCLIENT_SESSION_DISCORD", None)
    env.pop("TINYCLIENT_SESSION_SLACK", None)
    env.pop("TINYCLIENT_SESSION_TELEGRAM", None)
    env.pop("TINYCLIENT_SESSION_TEAMS", None)
    kwargs = {"cwd": data, "env": env, "stdin": subprocess.DEVNULL}

    def run(stem, part, with_window):
        """chatd on the scratch directory for one part of the drive, the window open from the
        start when `with_window` is set. False when a step failed."""
        window = None
        proc, chat, logs = launch(chatd_bin, kwargs, stem, sock_path)
        try:
            if chat is not None:
                if with_window:
                    window = open_window(tiny_bin, env, data)
                part(chat, control, data, tiny_bin, env)
            return not FAILED
        finally:
            # The window first: a shell that outlives its chatd starts another.
            if window is not None:
                time.sleep(2.0)  # the last state stays on camera
                stop(window)
            stop_chatd(proc, chat, logs, sock_path)

    if not run("chatd", before_restart, False):
        return 1
    # The phone is off for the next connect: it says nothing of the settings, and what chatd
    # kept of its last word is all there is.
    open(os.path.join(data, "signal.phone-away"), "a", encoding="utf-8").close()
    run("chatd-again", after_restart, True)
    return 1 if FAILED else 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except Exception as error:
        step("driver: %s" % error, False)
        print("driver: %s" % error, file=sys.stderr)
        sys.exit(1)
