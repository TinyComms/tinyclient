#!/usr/bin/env python3
"""A Teams channel is renamed where the person may, deleted where the team lets them, and kept where not.

Starts this build's chatd on a loopback Teams (fixture.py, shaped like the payloads
crates/chatd/tests/fixtures/teams/ hold), and over it this build's window on the same isolated
directory; then speaks chatd's real socket: `chat.sock` on Unix, and on Windows the named pipe
chatd makes from that path. What the window's Details pane offers follows the channel row's
`rights`, so those are read from chatd's tree. A channel of a team whose members may delete
channels carries the right; General and a channel of a team whose members may not carry none.
A rename reaches Teams as the channel's new topic and the tree shows the new name, while General
keeps its name, and a channel of an archived team keeps its name and its description, with
Teams asked for neither. A delete where the person may takes the channel out of the tree and the store. A
delete where they may not is refused in words and Teams is not asked; the channel stays. What
Teams itself refuses is said in its own words, and that channel stays too. Ben mentioned me in
both channels, which puts them in the window's Inbox: the new name and the gone channel are read
back there as well, since that is what the camera sees.

A build from before the change gives no channel the right to be deleted and answers a delete with
"Teams cannot do this yet", so the steps that look for the right, for the delete and for its
refusal are red there, and so are the steps that ask Teams for nothing about the archived
channel: the other rename steps pass on that build too.

Env from the lab: E2E_OUT, E2E_T0, E2E_APP_DIR. E2E_NO_WINDOW=1 skips opening the window, for
a run with no display.

This build's window is open on chatd's own directory while the driver runs, so the recording
shows the app. What this scenario decides is in no text the app prints, so it is read from chatd
over its socket.
"""

import json
import os
import re
import socket
import struct
import subprocess
import sys
import time

from fixture import DEPLOYS, LOCKED, NOTES, PLANS, PLATFORM, RETIRED, TENANT, asked, teams_fixture

OUT = os.environ.get("E2E_OUT", "")
T0 = float(os.environ.get("E2E_T0") or time.time())
APP = os.environ.get("E2E_APP_DIR", "")
NO_WINDOW = os.environ.get("E2E_NO_WINDOW") == "1"

RENAMED = "Deploy Ops"
SANDBOX = "Sandbox"
KEPT = "Only team owners or members permitted by your organization's policy"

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
    # The chat pipes open before chatd starts are another program's, or another chatd's.
    seen = chat_pipes() if sys.platform == "win32" else set()
    with teams_fixture() as fixture:
        env = os.environ.copy()
        env["TINYCLIENT_DIR"] = data
        env.update(fixture["env"])
        for other in ("DISCORD", "SLACK", "TELEGRAM", "SIGNAL", "MESSAGES", "MATTERMOST"):
            env.pop("TINYCLIENT_SESSION_" + other, None)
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
                drive(chat, fixture)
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
    return {"network": "teams", "account": TENANT, "id": id}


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


def ask(chat, request):
    try:
        return chat.ask(request)
    except Exception:
        return None


def account(chat):
    """The Teams account's row of chatd's status."""
    answer = ask(chat, {"op": "status"}) or {}
    return next((row for row in answer.get("accounts", []) if row.get("key", {}).get("network") == "teams"), None)


def tree(chat, team):
    """The channels chatd keeps under a team, or None while chatd does not answer a tree. `peek`
    reads what is stored and brings nothing up to date."""
    answer = ask(chat, {"op": "tree", "space": key(team), "offset": 0, "limit": 500, "peek": True}) or {}
    return answer.get("conversations") if answer.get("op") == "tree" else None


def listed(chat, team, title):
    """The row of `title` under a team, or None while the tree has no such row."""
    return next((row for row in tree(chat, team) or [] if row.get("title") == title), None)


def in_inbox(chat, title):
    """The row of `title` in the Inbox, as chatd answers the window, or None while it is not there.
    The request is the window's own: every network, the "all" order, the first page."""
    answer = ask(chat, {"op": "inbox", "network": None, "filter": "all", "offset": 0, "limit": 100}) or {}
    rows = answer.get("conversations") or [] if answer.get("op") == "conversations" else []
    return next((row for row in rows if row.get("title") == title), None)


def mentioned_in_inbox(chat, title):
    """The Inbox row of `title` once it carries a mention, which is what puts a channel there."""
    row = in_inbox(chat, title)
    return row if row is not None and row.get("mentions") else None


def may_delete(row):
    """A right that is false is left off chatd's answer, so "not there" reads as "may not"."""
    return bool((row or {}).get("rights", {}).get("delete_channel"))


def refused(answer, code, words):
    return (answer or {}).get("op") == "error" and answer.get("code") == code and words in answer.get("detail", "")


def drive(chat, fixture):
    status = wait("chatd answers its status", chat, lambda: ask(chat, {"op": "status"}))
    if status is None:
        return
    wait("Teams is connected", chat, lambda: ((account(chat) or {}).get("link") == "connected" or None))
    deploys = wait("the channel the team lets be deleted is listed", chat, lambda: listed(chat, PLATFORM, "Deploys"))
    general = wait("General is listed", chat, lambda: listed(chat, PLATFORM, "General"))
    plans = wait("the channel of the team that lets nobody delete is listed", chat, lambda: listed(chat, LOCKED, "Plans"))
    step("only the channel the team lets be deleted carries the right", may_delete(deploys) and not may_delete(general) and not may_delete(plans))
    # The mentions were counted at connect, a moment after the channels were listed.
    wait("Deploys stands in the window's Inbox with its mention", chat, lambda: mentioned_in_inbox(chat, "Deploys"))
    wait("Plans stands in the window's Inbox with its mention", chat, lambda: mentioned_in_inbox(chat, "Plans"))

    # A rename goes to Teams as the channel's topic, and the row follows, in the tree and in the Inbox.
    answer = ask(chat, {"op": "conversation_update", "conversation": key(DEPLOYS), "title": RENAMED}) or {}
    step("the channel is renamed", answer.get("op") == "ok")
    wait("the tree shows the new name", chat, lambda: listed(chat, PLATFORM, RENAMED))
    step("the Inbox shows the new name", in_inbox(chat, RENAMED) is not None and in_inbox(chat, "Deploys") is None)
    sent = asked(fixture, "PUT", "/threads/" + DEPLOYS + "/properties?name=topic")
    step("Teams was asked for the new name", any(json.loads(body).get("topic") == RENAMED for _, _, body in sent))
    answer = ask(chat, {"op": "conversation_update", "conversation": key(PLATFORM), "title": "Main"}) or {}
    step("General keeps its name", refused(answer, "refused", "General channel cannot be renamed") and listed(chat, PLATFORM, "General") is not None)
    step("nothing was sent to rename General", not asked(fixture, "PUT", "/threads/" + PLATFORM + "/properties?name=topic"))

    # A channel of an archived team is read-only: its name and its description stay, and Teams is not asked.
    notes = wait("the channel of the archived team is listed", chat, lambda: listed(chat, RETIRED, "Notes"))
    step("the channel of an archived team carries no right to be renamed", notes is not None and not (notes.get("rights") or {}).get("rename"))
    answer = ask(chat, {"op": "conversation_update", "conversation": key(NOTES), "title": "Old notes"}) or {}
    step("renaming it is refused in words", refused(answer, "refused", "This channel is archived"))
    answer = ask(chat, {"op": "conversation_update", "conversation": key(NOTES), "topic": "What was left"}) or {}
    step("so is changing its description", refused(answer, "refused", "This channel is archived"))
    step("nothing was sent to Teams about it", not asked(fixture, "PUT", "/threads/" + NOTES + "/properties?name=topic") and not asked(fixture, "PUT", "/threads/" + NOTES + "/properties?name=description"))
    step("and it keeps its name", listed(chat, RETIRED, "Notes") is not None)

    # A delete where the person may: the middle tier is asked, and the channel is gone.
    answer = ask(chat, {"op": "delete_channel", "conversation": key(DEPLOYS)}) or {}
    step("the channel I may delete is deleted", answer.get("op") == "ok")
    step("Teams was asked to delete it", len(asked(fixture, "DELETE", "/beta/teams/" + PLATFORM + "/channels/" + DEPLOYS)) == 1)
    step("the channel is gone from the tree", listed(chat, PLATFORM, RENAMED) is None)
    step("and from the Inbox", in_inbox(chat, RENAMED) is None)
    answer = ask(chat, {"op": "conversation", "conversation": key(DEPLOYS)}) or {}
    step("and from the store", refused(answer, "not_found", "no such conversation"))

    # A delete where the team's settings say no: refused in words, Teams is not asked, it stays.
    answer = ask(chat, {"op": "delete_channel", "conversation": key(PLANS)}) or {}
    step("a channel my team keeps is refused in words", refused(answer, "refused", "Only team owners"))
    step("Teams was not asked to delete it", not asked(fixture, "DELETE", "/channels/" + PLANS))
    step("that channel stayed", listed(chat, LOCKED, "Plans") is not None and in_inbox(chat, "Plans") is not None)

    # General is never deleted.
    answer = ask(chat, {"op": "delete_channel", "conversation": key(PLATFORM)}) or {}
    step("General is kept", refused(answer, "refused", "General channel cannot be deleted") and listed(chat, PLATFORM, "General") is not None)
    step("Teams was not asked to delete General", not asked(fixture, "DELETE", "/channels/" + PLATFORM))

    # What Teams itself refuses is said in its words, and that channel stays too.
    answer = ask(chat, {"op": "create_channel", "space": key(PLATFORM), "name": SANDBOX, "kind": "channel", "private": False}) or {}
    sandbox = ((answer or {}).get("conversation") or {}).get("key", {}).get("id")
    step("a channel is made for Teams to keep", answer.get("op") == "conversation" and bool(sandbox))
    if sandbox:
        fixture["refuse"](sandbox)
        answer = ask(chat, {"op": "delete_channel", "conversation": key(sandbox)}) or {}
        step("a delete Teams refuses is said in its words", refused(answer, "refused", KEPT))
        step("and that channel stayed", listed(chat, PLATFORM, SANDBOX) is not None)


if __name__ == "__main__":
    sys.exit(main())
