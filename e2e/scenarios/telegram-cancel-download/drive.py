#!/usr/bin/env python3
"""Stopping a Telegram download ends it at the piece on its way and leaves no part file behind.

Starts this build's chatd with the scripted Telegram wire (TINYCLIENT_TELEGRAM_FAKE) on an
isolated profile, steers it over its control file the way tests/telegram.rs does, and speaks
chatd's real socket, opened the way the window opens it: `chat.sock` under the profile on Unix,
and on Windows the named pipe chatd names after that path.

Once the account is connected, this build's tinyclient opens on the same profile, with chatd's
environment and on the chat itself (`--open`), as a person clicks its row. Its pid goes to
app.pid for the lab's recorder, and the chat stays on camera while the drive runs. It is the
window that keeps the chat open, so the file that arrives in it is fetched for the window's own
watch. What the Inbox shows is read as well, as lines from `tinyclient --text`: Telegram
connected, and the chat's row naming the file once it arrives. A download and its part file are
in no text the app prints, so they are read from chatd's answers and from the wire's log.

A file the user opened is asked of Telegram piece by piece; the wire holds the first piece; the
shell stops the download; the wire lets go. Then Telegram is not asked for the rest, the part
file is gone and nothing landed. Asking for the file again fetches it from the start and it
lands whole. A build from before the fix does not know the request (it answers an error), asks
Telegram for the rest of the file and keeps the part file, so this driver fails there.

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

ME = "7001"
CHAT = "u7002"
SESSION = json.dumps({"user": 7001, "name": "Mira Kessler", "home": 2, "dcs": []})
# What `big-file` posts into the chat: a document Telegram serves as one piece of a megabyte
# and 64 bytes more.
FILE = "d9400"
FILE_BYTES = 1024 * 1024 + 64
# What the fake names that document, which is the line its row then shows.
FILE_NAME = "ridge-map.bin"
# The chat's row as the Inbox lists it: Telegram's label, then Odalys's name.
CHAT_ROW = ("Telegram", "Odalys Brandt")
# What another run of the fake, or a lab machine, may have left in the environment.
KNOBS = ("TINYCLIENT_TELEGRAM_HOLD", "TINYCLIENT_TELEGRAM_PEER_HOLD", "TINYCLIENT_TELEGRAM_MANY", "TINYCLIENT_TELEGRAM_PREMIUM")
ACCOUNT = {"network": "telegram", "account": ME}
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
    profile on Unix. Windows has no file there: chatd listens at a named pipe it names after
    that path, so the driver lists `\\.\pipe\` and opens the one `tinyclient-*` pipe that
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


def inbox(tinyclient, env, data):
    """The window's states as lines: `tinyclient --text`, asked on the profile with chatd's
    environment. Its exit code and what it printed."""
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


def shown(what, line, tiny_bin, env, data, seconds=10):
    """One step, read from the app as the window draws its rows: `tinyclient --text` lists the
    chat's row with `line` under the title. Waits for it; a step that fails says what the Inbox
    said instead."""
    deadline = time.time() + seconds
    found = None
    while time.time() < deadline:
        found = inbox_row(inbox(tiny_bin, env, data)[1], *CHAT_ROW)
        if found is not None and line in found[1]:
            step(what, True)
            return True
        time.sleep(0.2)
    said = "no row for the chat" if found is None else "%r on it" % (found[1],)
    step("%s (%s)" % (what, said), False)
    return False


def window_log(data):
    """What the window has written to its log under the profile, as it stands."""
    try:
        with open(os.path.join(data, "logs", "tinyclient.log"), "rb") as handle:
            return handle.read()
    except OSError:
        return b""


def open_window(tiny_bin, env, data, args):
    """This build's window on chatd's profile and environment, opened with `args`, its pid in
    app.pid for the lab's recorder. The process, once the window says in its log that it is open
    or 20 s pass. None when the run has no display (E2E_NO_WINDOW)."""
    if NO_WINDOW:
        return None
    window = popen([tiny_bin] + args, cwd=data, env=env, stdin=subprocess.DEVNULL, creationflags=0)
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


def stop_chatd(proc, chat, logs):
    """chatd off, and gone."""
    if chat:
        chat.close()
    proc.kill()
    try:
        proc.wait(timeout=5)
    except subprocess.TimeoutExpired:
        pass
    for log in logs:
        log.close()


def key(id):
    return {"network": "telegram", "account": ME, "id": id}


def name_of(file_id):
    """The name chatd keeps a media file under: FNV-1a of its id (blobs::name_of)."""
    value = 0xCBF29CE484222325
    for byte in file_id.encode("utf-8"):
        value = ((value ^ byte) * 0x100000001B3) & 0xFFFFFFFFFFFFFFFF
    return "%016x" % value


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


def messages(chat, id):
    answer = ask(chat, {"op": "messages", "conversation": key(id), "page": {"at": "newest"}, "limit": 100})
    return (answer or {}).get("messages", [])


def accounts_of(chat):
    return (ask(chat, {"op": "status"}) or {}).get("accounts") or []


def settled(chat):
    """True once chatd answers, Telegram is connected and the fake's chat is a row: the window
    can be opened on the chat from here."""
    if wait("chatd answers its status", chat, lambda: ask(chat, {"op": "status"})) is None:
        return False
    if wait("Telegram is connected", chat, lambda: (any(a["link"] == "connected" for a in accounts_of(chat)) or None)) is None:
        return False
    return wait("the fake's chat is known", chat, lambda: (ask(chat, {"op": "conversation", "conversation": key(CHAT)}) or {}).get("conversation")) is not None


def drive(chat, control, data, tiny_bin, env, window):
    # The scripted wire writes what it is asked there, one line per request.
    calls = os.path.join(data, "telegram.calls")
    # Where chatd keeps the file while it downloads (blobs::path_of, with the part's extension).
    part = os.path.join(data, "media", "telegram", ME, name_of(FILE) + ".part")

    def asked(start):
        try:
            with open(calls, encoding="utf-8") as handle:
                lines = [line.strip() for line in handle]
        except OSError:
            return 0
        return sum(1 for line in lines if line.startswith(start))

    def fetch():
        answer = ask(chat, {"op": "fetch", "account": ACCOUNT, "ids": [FILE]})
        files = (answer or {}).get("files") or []
        return files[0] if files else {}

    # The window was opened on the chat (`--open`), so it is the window that keeps it open, and
    # chatd fetches what the open chat shows for the window's own watch. A watch the driver
    # sends would be replaced by the window's next one, and then nothing asks for the file.
    # Without a window the driver opens the chat itself.
    if window is None:
        ask(chat, {"op": "watch", "conversation": key(CHAT)})
    wait("the Inbox says Telegram is connected", chat, lambda: says_connected("Telegram", tiny_bin, env, data) or None, 10)
    wait("the chat's history is read", chat, lambda: next((m for m in messages(chat, CHAT) if m["id"] == "12"), None))

    # The file arrives, and the user opens it: Telegram is asked for its first piece, which the
    # wire holds, so this is a download in progress.
    steer(control, "big-file")
    wait("the chat holds the file", chat, lambda: next((m for m in messages(chat, CHAT) if m["id"] == "31" and m.get("attachments") and m["attachments"][0]["file"]["id"] == FILE), None))
    shown("the Inbox names the file on the chat's row", FILE_NAME, tiny_bin, env, data)
    step("the file is not on disk when it is asked for", "path" not in fetch())
    wait("Telegram is asked for the file's first piece, which the wire holds", chat, lambda: asked("GetFile document 9400 at 0") or None)
    wait("the download keeps a part file", chat, lambda: os.path.exists(part) or None)
    pieces = asked("GetFile document 9400 at")

    # The shell stops it, as its cancel does, and the wire lets its piece go.
    answer = ask(chat, {"op": "cancel_download", "account": ACCOUNT, "id": FILE})
    step("chatd takes the request to stop the download", bool(answer) and answer.get("op") == "ok")
    steer(control, "file-go")
    wait("the part file is gone", chat, lambda: (not os.path.exists(part)) or None)
    step("Telegram is not asked for the rest of the file", asked("GetFile document 9400 at") == pieces)
    file = fetch()
    step("nothing landed and nothing failed", "path" not in file and "failed" not in file)

    # Asking for it again is a new download: it starts over and ends on disk, whole.
    def on_disk():
        return fetch().get("path") or None

    path = wait("asking for the file again lands it", chat, on_disk)
    if path is not None:
        with open(path, "rb") as handle:
            step("the file holds the bytes Telegram served", handle.read() == bytes(at % 251 for at in range(FILE_BYTES)))
    step("it was fetched from the start, as a second download", asked("GetFile document 9400 at 0") == 2)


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
    control = os.path.join(data, "telegram.ctl")
    open(control, "a", encoding="utf-8").close()
    env = os.environ.copy()
    for name in list(env):
        if name.startswith("TINYCLIENT_SESSION_") or name in KNOBS:
            del env[name]
    env["TINYCLIENT_DIR"] = data
    env["TINYCLIENT_TELEGRAM_FAKE"] = "30"
    # Yesterday's midnight UTC, as tests/telegram.rs: the Inbox leaves out a chat nobody
    # touched for thirty days.
    env["TINYCLIENT_TELEGRAM_T0"] = str(int(time.time()) // 86_400 * 86_400 - 86_400)
    # The wire holds this file's pieces until the driver says `file-go`.
    env["TINYCLIENT_TELEGRAM_FILE_HOLD"] = "1"
    # The window says in its log when it is open, on this level.
    env["TINYCLIENT_LOG_LEVEL"] = "info"
    env["TINYCLIENT_SESSION_TELEGRAM"] = SESSION
    kwargs = {"cwd": data, "env": env, "stdin": subprocess.DEVNULL}

    window = None
    proc, chat, logs = launch(chatd_bin, kwargs, "chatd", sock_path)
    try:
        if chat is not None and settled(chat):
            # Opened on the chat, as a person clicks its row: from then on the window keeps it
            # open, and the file that arrives there is fetched for the window's watch.
            window = open_window(tiny_bin, env, data, ["--open=" + json.dumps(key(CHAT))])
            drive(chat, control, data, tiny_bin, env, window)
    finally:
        # The window first: a shell that outlives its chatd starts another.
        if window is not None:
            time.sleep(2.0)  # the last state stays on camera
            stop(window)
        stop_chatd(proc, chat, logs)
    return 1 if FAILED else 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except Exception as error:
        step("driver: %s" % error, False)
        print("driver: %s" % error, file=sys.stderr)
        sys.exit(1)
