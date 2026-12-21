#!/usr/bin/env python3
"""A Google Messages group is started from the window's picker, and chatd says beforehand how it
will be sent.

Starts this build's chatd with the scripted Messages phone (TINYCLIENT_MESSAGES_FAKE), and over
it this build's window, opened once, on the same isolated directory; steers the phone over its
control file the way tests/messages.rs does; and speaks chatd's real socket: `chat.sock` on Unix,
and on Windows the named pipe chatd makes from that path. The window's sheet for a new group is
the quick switcher with "+ Group" on a row, the "Group name (optional)" field and "Start group
(N)", and it sends `start_group`, the request every other network's sheet sends. The window
draws "New group" on the Messages home and "+ Group" on a row only where the account's
`can.groups` is above zero. So the driver reads that, reads two of the phone's contacts the way
the picker does (a `people` search reaches the phone's address book), asks chatd what a group of
them will be sent over (`group_transport`, the sheet's line under the chips), asks for the group
with `start_group`, and reads it back: on the update stream, from the store, with its members,
and on the Messages home list. The Inbox keeps out a conversation that has no message at all
(the written rule of its request), so the new group is in no Inbox until it has one: the driver
sends the group its first text the way the composer does, then reads the Inbox as
`tinyclient --text` prints it (the shell without a window, which asks the same `inbox` request
the window's list reads).

Red on a build without this change: the account reports no `groups`, so the window never drew
the way in; `group_transport` is answered "chatd does not understand this request"; `start_group`
is refused with "Creating group chats is not supported on this account" (main's Messages adapter
served `create_group`, which only a typed row sends, never the sheet), so the phone is not asked
and every read of the group back fails after it; and one person is refused as "not supported",
not as too few. A run of this driver against a 0.2.100 build without the change (its window
skipped) showed exactly these red, and there the reads after `start_group` pass when the group is
asked for with `create_group` instead. Green there too: status, the connection, Grace's chat,
the Inbox without the group (before it is made, and again when none was made), the contacts, and
the phone saying Grace gets texts.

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

ME = "phone-ada"
GRACE = "phone-grace"
SESSION = json.dumps({"account": ME, "name": "Ada Quill"})
ACCOUNT = {"network": "messages", "account": ME}
GRACE_PERSON = "participant-grace"
LINNEA_PERSON = "participant-linnea"
ALAN_PERSON = "participant-alan"
NAME = "Weekend trip"
# The scripted phone names a new group by how many are in it.
GROUP = "phone-group-2"
ASKED = "create +15550100002,+15550100004 " + NAME
OWN = "e2e-group-1"
FIRST = "Saturday at ten, bring the good compass."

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
    control = os.path.join(data, "messages.ctl")
    open(control, "a", encoding="utf-8").close()
    env = os.environ.copy()
    env["TINYCLIENT_DIR"] = data
    env["TINYCLIENT_MESSAGES_FAKE"] = "1"
    env["TINYCLIENT_SESSION_MESSAGES"] = SESSION
    env.pop("TINYCLIENT_SESSION_DISCORD", None)
    env.pop("TINYCLIENT_SESSION_SLACK", None)
    env.pop("TINYCLIENT_SESSION_TELEGRAM", None)
    env.pop("TINYCLIENT_SESSION_TEAMS", None)
    env.pop("TINYCLIENT_SESSION_SIGNAL", None)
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
            drive(chat, control, data, tiny_bin, env)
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
    return {"network": "messages", "account": ME, "id": id}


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


def calls(data):
    """What the scripted phone was asked, one line each."""
    try:
        with open(os.path.join(data, "messages.calls"), encoding="utf-8") as handle:
            return handle.read().splitlines()
    except OSError:
        return []


def account(chat):
    """The Messages account's row of chatd's status."""
    answer = ask(chat, {"op": "status"}) or {}
    return next((row for row in answer.get("accounts", []) if row.get("key", {}).get("network") == "messages"), None)


def inbox(tinyclient, data, env):
    """The Inbox as the window's own list reads it, printed by `tinyclient --text`: the shell
    without a window, on chatd's socket. Empty when it did not answer."""
    kwargs = {"cwd": data, "env": env, "capture_output": True, "encoding": "utf-8", "errors": "replace", "timeout": 20, "stdin": subprocess.DEVNULL}
    if sys.platform == "win32":
        kwargs["creationflags"] = 0x08000000
    try:
        done = subprocess.run([tinyclient, "--text"], **kwargs)
    except (OSError, subprocess.SubprocessError):
        return ""
    return done.stdout if done.returncode == 0 else ""


def inbox_has(text, title):
    """Whether the Inbox's text lists one Messages row under `title`. A row prints as
    `"{:<8} {:<24} {:>3} {:>4}  {}"`: the network, the title, the unread count, the age, the preview."""
    prefix = "Messages " + title.ljust(24)
    return any(line.startswith(prefix) for line in text.splitlines())


def person(chat, query, name):
    """The row chatd's `people` request answers for the contact called `name`, or None until the
    phone's address book has been searched and stored. This is the picker's own read: the store
    answers the names that start with `query`, and the search behind it reaches the phone."""
    answer = ask(chat, {"op": "people", "network": "messages", "relation": None, "query": query, "offset": 0, "limit": 20}) or {}
    return next((row for row in answer.get("people", []) if row.get("name") == name), None)


def transport(chat, members):
    """What chatd says a new group of these people will be sent over: `rcs`, `mms` or `unknown`.
    None when chatd did not answer that request."""
    answer = ask(chat, {"op": "group_transport", "account": ACCOUNT, "members": members}) or {}
    return answer.get("transport") if answer.get("op") == "group_transport" else None


def announced(chat, since, id):
    """Whether the update stream, read from `since`, names the new row. Asked once, right after
    the group is made, while that change is waiting: an empty stream would wait on chatd."""
    answer = ask(chat, {"op": "wait", "since": since}) or {}
    return any(change.get("what") == "conversation" and change.get("conversation", {}).get("id") == id for change in answer.get("changes", []))


def member_ids(chat, id):
    answer = ask(chat, {"op": "members", "conversation": key(id), "offset": 0, "limit": 20}) or {}
    return [str(row.get("key", {}).get("id")) for row in answer.get("members", [])]


def home(chat):
    """The Messages home list: the network's own list of its chats, as the window's home shows it."""
    answer = ask(chat, {"op": "home", "network": "messages", "account": ACCOUNT, "folder": None, "offset": 0, "limit": 200}) or {}
    return answer.get("conversations") or []


def drive(chat, control, data, tinyclient, env):
    status = wait("chatd answers its status", chat, lambda: ask(chat, {"op": "status"}))
    if status is None:
        return
    wait("Messages is connected", chat, lambda: ((account(chat) or {}).get("link") == "connected" or None))
    wait("Grace's chat is known", chat, lambda: conversation(chat, GRACE) and True)

    # The window draws "New group" on the Messages home and "+ Group" on a row only where this
    # is above zero.
    can = wait("the account says what it may do", chat, lambda: ((account(chat) or {}).get("can") or None))
    step("the account may start a group, so the window offers the way in", (can or {}).get("groups", 0) > 0)

    step("the Inbox does not list the group yet", not inbox_has(inbox(tinyclient, data, env), NAME))

    # The picker's own read: typing the start of a contact's name asks the phone's address book
    # (a `people` search), and the row that comes back carries the id the sheet sends. Linnea has
    # no chat, so she is in the store only once the phone has been asked.
    grace = wait("Grace is among the phone's contacts", chat, lambda: person(chat, "Grace", "Grace Ombra"))
    linnea = wait("Linnea is among the phone's contacts", chat, lambda: person(chat, "Linnea", "Linnea Sol"))
    step("the phone's address book was read for the picker", "contacts" in calls(data))
    if grace is not None and linnea is not None:
        step("each contact carries the id the sheet sends", (grace.get("key", {}).get("id"), linnea.get("key", {}).get("id")) == (GRACE_PERSON, LINNEA_PERSON))

    # The phone says Grace gets texts, not RCS. The sheet's line under the chips asks chatd what
    # the picked group will be sent over, and chatd answers from the chats it has read.
    steer(control, "sms grace")
    wait("the phone says Grace's chat is a text chat", chat, lambda: ((conversation(chat, GRACE) or {}).get("topic") == "Text message" or None))
    step("chatd says a group with Grace will be sent as MMS", transport(chat, [GRACE_PERSON, LINNEA_PERSON]) == "mms")
    step("chatd cannot say yet for two people it has read no chat with", transport(chat, [LINNEA_PERSON, ALAN_PERSON]) == "unknown")

    # The sheet's request: the people picked, and the name typed under them. The phone is asked
    # before chatd answers, so the call is in the phone's log by the time the answer is here.
    seq = (ask(chat, {"op": "status"}) or {}).get("seq")
    made = ask(chat, {"op": "start_group", "account": ACCOUNT, "people": [key(GRACE_PERSON), key(LINNEA_PERSON)], "title": NAME}) or {}
    row = made.get("conversation") or {}
    made_it = row.get("kind") == "group" and row.get("title") == NAME and row.get("key", {}).get("id") == GROUP
    step("the sheet's request makes the group with that name", made.get("op") == "conversation" and made_it)
    step("the phone is asked for a group of the two, by that name", made_it and ASKED in calls(data))
    # With no group made there is nothing waiting on the stream, and chatd would keep `wait` open.
    step("the new group arrives through the update stream", made_it and isinstance(seq, int) and announced(chat, seq, GROUP))

    # Read back: the store, the people in it, and the Messages home list.
    stored = conversation(chat, GROUP) if made_it else {}
    step("the store has the group under that name", stored.get("title") == NAME and stored.get("kind") == "group")
    ids = member_ids(chat, GROUP) if made_it else []
    step("the group has those two people in it", GRACE_PERSON in ids and LINNEA_PERSON in ids and ME in ids)
    step("the Messages home lists the group", made_it and any((one.get("key") or {}).get("id") == GROUP for one in home(chat)))

    # The Inbox keeps out a conversation with no message at all (the written rule of its
    # request), so the new group is in no Inbox until it has one. The composer sends it this way.
    step("the empty group is in no Inbox yet", not inbox_has(inbox(tinyclient, data, env), NAME))
    first = ask(chat, {"op": "send", "conversation": key(GROUP), "client_id": OWN, "text": FIRST}) or {}
    sent = made_it and first.get("op") == "sent"
    step("a first text is taken for the group", sent)
    if sent:
        wait("the Inbox lists the group once it has a message", chat, lambda: (inbox_has(inbox(tinyclient, data, env), NAME) or None), 10)
    else:
        step("the Inbox lists the group once it has a message", False)

    # One person is not a group: refused in words, before the phone hears of it.
    answer = ask(chat, {"op": "start_group", "account": ACCOUNT, "people": [key(GRACE_PERSON)], "title": None}) or {}
    step("one person is refused as too few for a group", answer.get("op") == "error" and "two" in answer.get("detail", ""))


if __name__ == "__main__":
    sys.exit(main())
