#!/usr/bin/env python3
"""While tinyclient is locked, a due reminder's notification says "New message" and nothing else.

Starts this build's chatd with the scripted Signal wire (TINYCLIENT_SIGNAL_FAKE) and with
notifications on, and over it this build's window on the same isolated directory. The window's own
saved choices turn the lock on, so the window starts covered and writes the file chatd reads
(`shell-lock`). The driver steers the wire over its control file the way tests/signal.rs does and
speaks chatd's real socket: `chat.sock` on Unix, and on Windows the named pipe chatd makes from
that path. Grace's message arrives, and a reminder set on it falls due. What the system shows for
each is read back from the system itself: on Windows each toast's own text, out of the
notification history (`toasts.ps1`); on Linux the Notify calls chatd makes on the session bus,
which `dbus-monitor` copies into a file from before chatd starts. Each has to say only "New
message", with no sender and no text, and to offer no reply. A build from before the fix posts the
reminder with Grace's name and what she wrote, so this driver fails there.

Env from the lab: E2E_OUT, E2E_T0, E2E_APP_DIR.
"""

import hashlib
import json
import os
import re
import socket
import struct
import subprocess
import sys
import time
import xml.etree.ElementTree as ElementTree

OUT = os.environ.get("E2E_OUT", "")
T0 = float(os.environ.get("E2E_T0") or time.time())
APP = os.environ.get("E2E_APP_DIR", "")

ME = "a1a1a1a1-0000-4000-8000-000000000001"
GRACE = "b2b2b2b2-0000-4000-8000-000000000002"
CLUB = "g.5a175a175a175a175a175a175a175a175a175a175a175a175a175a175a175a17"
SESSION = json.dumps({"aci": ME, "name": "Ada Quill", "vault": "00"})
# A release build posts its notifications under this id (chatd's notify::app).
APP_ID = "dev.tinyclient.app"
TEXT = "the door code is 4711"
# How far ahead the reminder is set, in seconds.
AHEAD = 4

FAILED = False
STEPS = ""
# dbus-monitor, on Linux. None on Windows, where the toast history is asked instead.
MONITOR = None
MONITOR_LOG = ""
TOASTS = ""

# What dbus-monitor writes before each message on the bus, and the one chatd makes to notify.
BUS_HEADER = re.compile(r"(?m)^(?=method call |method return |signal |error )")
BUS_NOTIFY = "interface='org.freedesktop.Notifications',member='Notify'"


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


def arm_lock(data):
    """Turns the lock on the way Settings does, in the window's own saved choices: after a
    minute away, which covers the window from its start. Linux arms the lock only once a
    passphrase is set, so the hash of one is saved with it (`gui::lock::Policy::write_lines`)."""
    salt = "0123456789abcdef"
    digest = hashlib.sha256(salt.encode() + b"\0" + b"lab-lock").hexdigest()
    with open(os.path.join(data, "shell.prefs"), "a", encoding="utf-8") as handle:
        handle.write("lock_away\t1m\nlock_salt\t%s\nlock_hash\t%s\n" % (salt, digest))


def session_bus(env):
    """Makes sure chatd and the driver speak the desktop's own session bus. The lab's shell over
    ssh has no DBUS_SESSION_BUS_ADDRESS, so when the variable is missing the user's bus socket
    is named when that file is there. False when there is no bus to reach."""
    if env.get("DBUS_SESSION_BUS_ADDRESS"):
        return True
    runtime = env.get("XDG_RUNTIME_DIR")
    if not runtime:
        if not hasattr(os, "getuid"):
            return False
        runtime = os.path.join("/run", "user", str(os.getuid()))
    bus = os.path.join(runtime, "bus")
    if not os.path.exists(bus):
        return False
    env["DBUS_SESSION_BUS_ADDRESS"] = "unix:path=" + bus
    return True


def start_monitor(env):
    """Watches the session bus for the notifications chatd asks the desktop for. Started before
    chatd: one posted before this runs is a step that fails, not one that was missed."""
    global MONITOR, MONITOR_LOG
    MONITOR_LOG = os.path.join(OUT, "dbus-monitor.log")
    with open(MONITOR_LOG, "w", encoding="utf-8") as out:
        MONITOR = subprocess.Popen(["dbus-monitor", BUS_NOTIFY], stdout=out, stderr=subprocess.DEVNULL, stdin=subprocess.DEVNULL, env=env)
    time.sleep(0.5)
    return MONITOR.poll() is None


def read(path):
    """What a program has written to the file so far, empty until there is one."""
    try:
        with open(path, encoding="utf-8", errors="replace") as handle:
            return handle.read()
    except (OSError, ValueError):
        return ""


def toast_note(line):
    """One line of toasts.ps1 (a toast's tag and the XML it was posted with, `notifier::toast_xml`):
    the note it is for (`m` is a message, `d` a reminder; "" when its launch argument names
    none), its title, its other lines (the text, then where it was said), and whether it has a
    reply field. The tag is its key: it is made from the note's id, so a toast posted again for
    the same note keeps it."""
    toast = json.loads(line)
    root = ElementTree.fromstring(toast["xml"])
    texts = [element.text or "" for element in root.iter("text")]
    launch = root.get("launch") or ""
    kind = launch[len("open:"):].split(":", 1)[0] if launch.startswith("open:") else ""
    return {
        "key": toast["tag"],
        "kind": kind,
        "title": texts[0] if texts else "",
        "lines": texts[1:],
        "reply": root.find(".//input") is not None or "reply:" in toast["xml"],
    }


def bus_note(lines):
    """One Notify call's argument lines, as dbus-monitor prints them each one level deeper than
    what holds it: its summary, its body, and whether its actions offer a reply. The call does
    not name chatd's note, so its kind is None. The summary and the body are its third and fourth
    string, each read off its own line (neither runs over several lines in what this scenario
    posts)."""
    depth = min((len(line) - len(line.lstrip(" \t")) for line in lines if line.strip()), default=0)
    strings = []
    for line in lines:
        word = line.strip()
        if line.strip() and len(line) - len(line.lstrip(" \t")) == depth and word.startswith('string "') and word.endswith('"'):
            strings.append(word[len('string "'):-1])
    return {"kind": None, "title": strings[2], "lines": strings[3].split("\n"), "reply": '"inline-reply"' in "\n".join(lines)}


def shown():
    """Every notification chatd has posted since it started, each with a key no other one has.
    On Windows they are the toasts still listed, the newest first, each keyed by its tag. On
    Linux they are the Notify calls dbus-monitor has copied so far, oldest first, each keyed by
    its place; a call whose lines have not all reached the file is left out until they have."""
    if MONITOR is None:
        return [toast_note(line) for line in read(TOASTS).splitlines() if line.strip()]
    notes = []
    for block in BUS_HEADER.split(read(MONITOR_LOG)):
        lines = block.splitlines()
        if not lines or "member=Notify" not in lines[0]:
            continue
        try:
            notes.append(dict(bus_note(lines[1:]), key=len(notes)))
        except IndexError:
            pass
    return notes


def windows_toasts():
    """Asks toasts.ps1 what Windows still lists for tinyclient's notifications and leaves it in
    `toasts.json`. Windows PowerShell 5.1 reads them; PowerShell 7 does not."""
    script = os.path.join(os.path.dirname(os.path.abspath(__file__)), "toasts.ps1")
    powershell = os.path.join(os.environ.get("SystemRoot", r"C:\Windows"), "System32", "WindowsPowerShell", "v1.0", "powershell.exe")
    done = subprocess.run(
        [powershell, "-NoProfile", "-ExecutionPolicy", "Bypass", "-File", script, "-AppId", APP_ID, "-Out", TOASTS],
        capture_output=True, text=True, errors="replace", timeout=30, creationflags=0x08000000,
    )
    if done.returncode != 0:
        raise RuntimeError("toasts.ps1 exited %s: %s" % (done.returncode, (done.stderr or "").strip()))


def noted():
    """The notifications posted so far, by their keys: what is not among them is new."""
    if MONITOR is None:
        windows_toasts()
    return {note["key"] for note in shown()}


def note_after(mark, kind):
    """The first notification posted after `mark` that is for `kind` (`m` a message, `d` a
    reminder), or None while there is none. Windows names a toast's note; the session bus does
    not, so there every notification after the mark is taken in its turn."""
    if MONITOR is None:
        windows_toasts()
    return next((note for note in shown() if note["key"] not in mark and note["kind"] in (None, kind)), None)


def says_only_new_message(note):
    """True when a notification says only "New message": no sender, no text, and no reply offered."""
    return note["title"] == "New message" and not any(note["lines"]) and not note["reply"]


def said(note):
    """What a notification shows, for a step's words."""
    words = [note["title"]] + [line for line in note["lines"] if line]
    return " / ".join(words) + (" (it offers a reply)" if note["reply"] else "")


def check(what, note):
    """A step: the notification `note` says only "New message". When it does not, the step's
    words say what was shown instead."""
    if says_only_new_message(note):
        step(what, True)
        return True
    step(what + " (it showed: %s)" % said(note), False)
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
    global STEPS, TOASTS
    if not OUT or not APP:
        print("E2E_OUT and E2E_APP_DIR are required", file=sys.stderr)
        return 1
    os.makedirs(OUT, exist_ok=True)
    STEPS = os.path.join(OUT, "steps.jsonl")
    open(STEPS, "w", encoding="utf-8").close()
    TOASTS = os.path.join(OUT, "toasts.json")
    chatd_bin, tiny_bin = binaries(APP)
    if not os.path.isfile(chatd_bin) or not os.path.isfile(tiny_bin):
        step("chatd and tinyclient are in E2E_APP_DIR", False)
        return 1
    if sys.platform not in ("win32", "linux"):
        step("this driver reads notifications back on Windows and Linux only", False)
        return 1

    data = os.path.join(OUT, "data")
    os.makedirs(data, exist_ok=True)
    control = os.path.join(data, "signal.ctl")
    open(control, "a", encoding="utf-8").close()
    arm_lock(data)
    env = os.environ.copy()
    env["TINYCLIENT_DIR"] = data
    env["TINYCLIENT_SIGNAL_FAKE"] = "1"
    env["TINYCLIENT_SESSION_SIGNAL"] = SESSION
    # A scratch directory posts no notifications unless this says so (chatd's notify::enabled).
    env["TINYCLIENT_NOTIFY"] = "on"
    env["TINYCLIENT_LOG_LEVEL"] = "info"
    for other in ("DISCORD", "SLACK", "TELEGRAM", "TEAMS"):
        env.pop("TINYCLIENT_SESSION_" + other, None)
    if sys.platform == "linux":
        reachable = session_bus(env)
        step("the session's bus is reachable", reachable)
        if not reachable:
            return 1
        watching = start_monitor(env)
        step("dbus-monitor watches the notifications chatd asks the desktop for", watching)
        if not watching:
            return 1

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
            window = open_window(tiny_bin, data, env)
            opened = wait_until(30, lambda: window.poll() is not None or window_open(window, data))
            step("the window opens on chatd's own directory", opened and window_open(window, data))
            held = wait_until(20, lambda: os.path.isfile(os.path.join(data, "shell-lock")))
            step("the window starts with the lock held and writes the file chatd reads", held)
            if held:
                drive(chat, control)
        finally:
            stop(window)
            if chat:
                chat.close()
            proc.kill()
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                pass
            stop(MONITOR)

    return 1 if FAILED else 0


def key(id):
    return {"network": "signal", "account": ME, "id": id}


def steer(control, line):
    with open(control, "a", encoding="utf-8") as handle:
        handle.write(line + "\n")


def ask(chat, request):
    try:
        return chat.ask(request)
    except Exception:
        return None


def accounts(chat):
    answer = ask(chat, {"op": "status"}) or {}
    return answer.get("accounts") or []


def conversation(chat, id):
    answer = ask(chat, {"op": "conversation", "conversation": key(id)})
    return (answer or {}).get("conversation")


def messages(chat, id):
    # No page: chatd's default is the newest, and a page is named `{"at": ...}`, never a bare word.
    answer = ask(chat, {"op": "messages", "conversation": key(id), "limit": 100})
    return (answer or {}).get("messages", [])


def reminders(chat):
    answer = ask(chat, {"op": "reminders", "conversation": key(GRACE)}) or {}
    return answer.get("reminders") or []


def wait_note(mark, kind, seconds=20):
    """A step: a notification for `kind` (`m` a message, `d` a reminder) was posted after `mark`.
    The note, or None when none came in time."""
    what = "a notification for the reminder is posted" if kind == "d" else "a notification for the message is posted"
    return wait(what, lambda: note_after(mark, kind), seconds)


def drive(chat, control):
    wait("chatd answers its status", lambda: ask(chat, {"op": "status"}))
    wait("Signal is connected", lambda: any(account.get("link") == "connected" for account in accounts(chat)) or None)
    wait("the fake's group is known", lambda: conversation(chat, CLUB))

    # Grace writes. Her message is stored, and chatd asks the system to show it.
    sent = int(time.time() * 1000)
    message_id = "%d-%s" % (sent, GRACE)
    mark = noted()
    steer(control, "incoming grace %d %s" % (sent, TEXT))
    line = wait("Grace's message is stored", lambda: next((m for m in messages(chat, GRACE) if m.get("id") == message_id), None))
    note = None if line is None else wait_note(mark, "m")
    # Without this notification seen, the next one seen cannot be told from it.
    if note is None:
        return
    check("Grace's message is notified with only New message and no reply", note)

    # A reminder on it falls due while the window is still covered.
    mark = noted()
    answer = ask(chat, {"op": "remind", "conversation": key(GRACE), "message_id": message_id, "remind_at": int(time.time()) + AHEAD})
    step("a reminder is set on the message, %d seconds ahead" % AHEAD, answer == {"op": "ok"})
    step("the reminder waits in the store", [one.get("message_id") for one in reminders(chat)] == [message_id])
    note = wait_note(mark, "d", 30)
    if note is not None:
        check("the reminder's notification says only New message, with no sender and no text", note)
        wait("the reminder is taken out of the store once it has fired", lambda: reminders(chat) == [] or None)


if __name__ == "__main__":
    try:
        sys.exit(main())
    except Exception as error:
        step("driver: %s" % error, False)
        print("driver: %s" % error, file=sys.stderr)
        sys.exit(1)
