#!/usr/bin/env python3
"""A sticker pack the phone keeps in Signal's storage service is in the picker of a freshly linked
device, and a removal there takes it out.

Starts this build's chatd with the scripted Signal wire (TINYCLIENT_SIGNAL_FAKE) on an isolated
TINYCLIENT_DIR, steers it over its control file the way tests/signal.rs does, and speaks chatd's
real socket, opened the way the window opens it: `chat.sock` under the directory on Unix, and on
Windows the named pipe chatd names after that path.

Once chatd answers, this build's tinyclient opens on the same directory and with chatd's
environment; its pid goes to app.pid for the lab's recorder, and the Inbox stays on camera
while the drive runs. What the window shows is read as well, as lines from `tinyclient --text`:
Signal connected. The picker's catalog is in no text the app prints, so it is read from chatd's
answers.

The storage file the scripted wire reads as the account's storage service names one pack this
device never heard a sync message about; the picker's Stickers catalog must list that pack's two
stickers, fetched as for any install. A later storage read that marks the pack removed must
empty the catalog. A build from before the fix lists no sticker at all, because it does not
read sticker pack records from the storage service, so this driver fails there.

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
SESSION = json.dumps({"aci": ME, "name": "Ada Quill", "vault": "00"})
# A 16-byte pack id and a 32-byte pack key, as the storage service keeps them.
PACK = "0123456789abcdef0123456789abcdef"
PACK_KEY = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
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
    directory on Unix. Windows has no file there: chatd listens at a named pipe it names after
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
    """The window's states as lines: `tinyclient --text`, asked on the directory with chatd's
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


def says_connected(network, tiny_bin, env, data):
    """True when `tinyclient --text` says `network` is connected, as the window's list of
    accounts does."""
    code, text = inbox(tiny_bin, env, data)
    return code == 0 and "%s Connected" % network in text.splitlines()


def window_log(data):
    """What the window has written to its log under the directory, as it stands."""
    try:
        with open(os.path.join(data, "logs", "tinyclient.log"), "rb") as handle:
            return handle.read()
    except OSError:
        return b""


def open_window(tiny_bin, env, data):
    """This build's window on chatd's directory and environment, its pid in app.pid for the
    lab's recorder. The process, once the window says in its log that it is open or 20 s pass.
    None when the run has no display (E2E_NO_WINDOW)."""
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


def account():
    return {"network": "signal", "account": ME}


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


def stickers(chat):
    answer = ask(chat, {"op": "catalog", "account": account(), "kind": "stickers"})
    return (answer or {}).get("items") or []


def drive(chat, control, data, tiny_bin, env):
    status = wait("chatd answers its status", chat, lambda: ask(chat, {"op": "status"}))
    if status is None:
        return
    wait("Signal is connected", chat, lambda: (any(a["link"] == "connected" for a in ask(chat, {"op": "status"})["accounts"]) or None))
    wait("the Inbox says Signal is connected", chat, lambda: says_connected("Signal", tiny_bin, env, data) or None, 10)

    # The pack's manifest is fetched as for any install, so the picker holds the pack's stickers.
    items = wait("the picker lists the stickers of the pack the storage service holds", chat, lambda: stickers(chat) or None)
    if items is not None:
        step("they are the pack's two stickers, named after it", sorted(item.get("id") for item in items) == [PACK + ":0", PACK + ":1"] and all(item.get("pack") == "Signal Cats" for item in items))

    # Removed on the phone: the next read of the storage service takes the pack out of the picker.
    steer(control, 'storage-manifest {"sticker_packs":[{"id":"%s","removed":true}]}' % PACK)
    wait("a pack removed on the phone leaves the picker", chat, lambda: (not stickers(chat)) or None)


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
    # What the storage service holds: one pack installed on the phone before this device was linked.
    with open(os.path.join(data, "signal.storage.json"), "w", encoding="utf-8") as handle:
        handle.write(json.dumps({"sticker_packs": [{"id": PACK, "key": PACK_KEY}]}))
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

    window = None
    proc, chat, logs = launch(chatd_bin, kwargs, "chatd", sock_path)
    try:
        if chat is not None:
            window = open_window(tiny_bin, env, data)
            drive(chat, control, data, tiny_bin, env)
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
