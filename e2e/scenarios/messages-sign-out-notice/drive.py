#!/usr/bin/env python3
"""Signing out of Google Messages says when the phone may still list this computer.

Starts this build's chatd with the scripted Messages phone (TINYCLIENT_MESSAGES_FAKE), steers it
over its control file the way tests/messages.rs does, and speaks chatd's real socket. A QR
pairing has no pairing attempt to revoke, a phone that stopped answering never takes the
request, and with Messages unreachable nothing is sent: each of those sign-outs has to carry the
sentence that tells the person to remove this computer under Device pairing on the phone. A
sign-out the phone answers carries nothing. A build from before the fix drops what the adapter
answered, so none of its sign-outs carries the sentence and this driver fails there.

Env from the lab: E2E_OUT, E2E_T0, E2E_APP_DIR.
"""

import json
import os
import socket
import struct
import subprocess
import sys
import time

OUT = os.environ.get("E2E_OUT", "")
T0 = float(os.environ.get("E2E_T0") or time.time())
APP = os.environ.get("E2E_APP_DIR", "")

ME = "phone-ada"
ACCOUNT = {"network": "messages", "account": ME}
# Paired by QR code: no Google account, so no pairing attempt to revoke.
QR_SESSION = json.dumps({"account": ME, "name": "Ada Quill"})
# Paired through the Google account: the saved session names the pairing attempt.
GOOGLE_SESSION = json.dumps({"account": ME, "name": "Ada Quill", "pairing_id": "attempt-1"})
STILL_LISTED = "This computer may still be listed under Device pairing on your phone. Remove it there."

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


def connect(sock_path):
    """chatd's socket: a file on Unix, the matching named pipe on Windows."""
    if sys.platform == "win32":
        return open("\\\\.\\pipe\\" + sock_path, "r+b", buffering=0)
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

    # One sign-out forgets the whole saved session, so every case starts its own chatd.
    said = sign_out(binary, "qr-pairing", QR_SESSION)
    step("a QR pairing is signed out and told the phone may still list this computer", said == STILL_LISTED)
    said = sign_out(binary, "phone-quiet", GOOGLE_SESSION, quiet=True)
    step("a phone that does not answer leaves the sign-out told the phone may still list this computer", said == STILL_LISTED)
    said = sign_out(binary, "messages-offline", QR_SESSION, offline=True)
    step("Messages unreachable leaves the sign-out told the phone may still list this computer", said == STILL_LISTED)
    said = sign_out(binary, "phone-answered", GOOGLE_SESSION)
    step("a phone that takes the unpair leaves nothing to tell", said == "")
    return 1 if FAILED else 0


def sign_out(binary, case, session, quiet=False, offline=False):
    """One chatd on a fresh directory, one sign-out. Answers what the sign-out told the person,
    or None when chatd never got that far."""
    data = os.path.join(OUT, case)
    os.makedirs(data, exist_ok=True)
    env = os.environ.copy()
    env["TINYCLIENT_DIR"] = data
    env["TINYCLIENT_MESSAGES_FAKE"] = "1"
    env["TINYCLIENT_SESSION_MESSAGES"] = session
    env.pop("TINYCLIENT_MESSAGES_OFFLINE", None)
    env.pop("TINYCLIENT_MESSAGES_RELAY", None)
    env.pop("TINYCLIENT_MESSAGES_QR_TTL_MS", None)
    if offline:
        env["TINYCLIENT_MESSAGES_OFFLINE"] = "1"
    for other in ("DISCORD", "SLACK", "TELEGRAM", "TEAMS", "SIGNAL"):
        env.pop("TINYCLIENT_SESSION_" + other, None)
    kwargs = {"cwd": data, "env": env, "stdin": subprocess.DEVNULL}
    if sys.platform == "win32":
        kwargs["creationflags"] = 0x08000000
    with open(os.path.join(OUT, case + "-chatd.out.log"), "w", encoding="utf-8") as out, open(
        os.path.join(OUT, case + "-chatd.err.log"), "w", encoding="utf-8"
    ) as err:
        kwargs["stdout"] = out
        kwargs["stderr"] = err
        proc = subprocess.Popen([binary], **kwargs)
        chat = None
        try:
            deadline = time.time() + 15
            while chat is None:
                if proc.poll() is not None:
                    step("chatd stays up for the driver", False)
                    return None
                if time.time() > deadline:
                    step("chatd opens its socket", False)
                    return None
                try:
                    chat = Chat(os.path.join(data, "chat.sock"))
                except OSError:
                    time.sleep(0.1)
            return drive(chat, data, quiet, offline)
        finally:
            if chat:
                chat.close()
            proc.kill()
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                pass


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


def read(path):
    """What chatd has written to the file so far, empty until there is one."""
    try:
        with open(path, encoding="utf-8") as handle:
            return handle.read()
    except OSError:
        return ""


def ask(chat, request):
    try:
        return chat.ask(request)
    except Exception:
        return None


def connected(chat):
    answer = ask(chat, {"op": "status"}) or {}
    return True if any(account.get("key") == ACCOUNT and account.get("link") == "connected" for account in answer.get("accounts", [])) else None


def drive(chat, data, quiet, offline):
    """Gets the account into the state the case needs, signs out, and answers what chatd said."""
    if wait("chatd answers its status", chat, lambda: ask(chat, {"op": "status"})) is None:
        return None
    calls = os.path.join(data, "messages.calls")
    if offline:
        # The socket answers before the account's adapter is in chatd's list, and the first
        # attempt to reach the phone is logged from a thread that starts before that. The second
        # comes a second later, after the adapter is in the list to be asked.
        if wait("Messages is unreachable", chat, lambda: read(calls).count("offline") >= 2 or None) is None:
            return None
    elif wait("Messages is connected", chat, lambda: connected(chat)) is None:
        return None
    if quiet:
        control = os.path.join(data, "messages.ctl")
        if wait("the scripted phone listens", chat, lambda: os.path.isfile(control) or None) is None:
            return None
        steer(control, "silent")
        if wait("the phone stops answering", chat, lambda: "silent" in read(calls) or None) is None:
            return None

    answer = ask(chat, {"op": "sign_out", "account": ACCOUNT, "erase": False})
    if not isinstance(answer, dict) or answer.get("op") != "status":
        step("chatd answers a sign-out with its status", False)
        return None
    accounts = answer.get("accounts", [])
    step("the account is signed out", all(account.get("key") != ACCOUNT or account.get("link") != "connected" for account in accounts))
    return answer.get("notice", "")


if __name__ == "__main__":
    sys.exit(main())
