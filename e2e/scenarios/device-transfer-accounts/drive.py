"""Round-trip two synthetic Slack workspaces through the real transfer-file API.

The receiver already has the first workspace under a different sign-in. It
must keep that account and identify the second workspace as needing sign-in.
Neither profile can use the system account store or reach a live service.
"""

from contextlib import ExitStack
import json
import os
from pathlib import Path
import re
import secrets
import socket
import struct
import subprocess
import sys
import tempfile
import time

OUT = Path(os.environ["E2E_OUT"]).resolve()
T0 = float(os.environ.get("E2E_T0") or time.time())
WINDOWS = sys.platform == "win32"
WORKSPACES = {"T01NORTH": "North", "T02SOUTH": "South"}


def check(name, ok):
    with (OUT / "steps.jsonl").open("a", encoding="utf-8") as steps:
        print(json.dumps({"step": name, "ok": bool(ok), "t": round(time.time() - T0, 2)}), file=steps)
    if not ok:
        raise RuntimeError(name)
    print("[ok]", name)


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
        stream.settimeout(60)
        stream.connect(os.path.join(data, "chat.sock"))
        return stream.makefile("rwb", buffering=0)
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


def stop(proc):
    if proc is None or proc.poll() is not None:
        return
    proc.terminate()
    try:
        proc.wait(timeout=5)
    except subprocess.TimeoutExpired:
        proc.kill()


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



def device(stack, data, chatd, cookie, ids):
    data.mkdir()
    local = "http://127.0.0.1:1/"
    teams = [{"id": k, "name": WORKSPACES[k], "token": "fixture-" + k, "url": local} for k in ids]
    env = {k: v for k, v in os.environ.items() if not k.startswith("TINYCLIENT_")}
    env.update(TINYCLIENT_DIR=str(data), TINYCLIENT_SLACK_API=local,
               TINYCLIENT_SLACK_SOCKET="ws://127.0.0.1:1/",
               TINYCLIENT_SESSION_SLACK=json.dumps({"cookie": cookie, "teams": teams, "user_agent": "Fixture"}))
    seen = chat_pipes() if WINDOWS else set()
    log = stack.enter_context((OUT / (data.name + ".log")).open("wb"))
    proc = subprocess.Popen([chatd], cwd=data, env=env, stdout=log, stderr=subprocess.STDOUT,
                            creationflags=subprocess.CREATE_NO_WINDOW if WINDOWS else 0)
    stack.callback(stop, proc)
    deadline = time.monotonic() + 45
    while proc.poll() is None:
        try:
            chat = Chat(str(data), proc.pid, seen)
            stack.callback(chat.close)
            return chat, env
        except OSError:
            if time.monotonic() >= deadline:
                break
            time.sleep(0.1)
    raise RuntimeError(data.name + " chatd did not open its socket")


def main():
    OUT.mkdir(parents=True, exist_ok=True)
    (OUT / "steps.jsonl").write_text("", encoding="utf8")
    chatd, tinyclient = binaries(str(Path(os.environ["E2E_APP_DIR"]).resolve()))
    with tempfile.TemporaryDirectory(dir="/tmp" if sys.platform == "darwin" else None) as tmp, ExitStack() as stack:
        root = Path(tmp)
        source, _ = device(stack, root / "source", chatd, "fixture-old", WORKSPACES)
        target, env = device(stack, root / "target", chatd, "fixture-other", ["T01NORTH"])
        if os.environ.get("E2E_NO_WINDOW") != "1":
            app = subprocess.Popen([tinyclient], env=env, cwd=root / "target")
            stack.callback(stop, app)
            (OUT / "app.pid").write_text(str(app.pid))
        file = {"path": str(root / "accounts.tnyt1"), "passphrase": secrets.token_hex(16)}
        selection = {"networks": [{"network": "slack", "account": k} for k in WORKSPACES]}
        sent = source.ask({"op": "transfer_export_file", "mode": "move", "selection": selection, **file})
        check("Both workspaces were written", sent.get("phase") == "done" and
              {o["account"] for o in sent.get("outcomes", []) if o["network"] == "slack" and o.get("ok")} == set(WORKSPACES))
        answer = target.ask({"op": "transfer_import_file", **file})
        rows = [o for o in answer.get("outcomes", []) if o["network"] == "slack"]
        check("One named result per workspace", answer.get("op") == "transfer_applied" and len(rows) == 2 and
              {o["account"]: o.get("label") for o in rows} == WORKSPACES)
        north, south = sorted(rows, key=lambda row: row["account"])
        check("North was kept", north.get("ok") and not north.get("follow_up"))
        check("South needs a separate sign-in", not south.get("ok") and south.get("follow_up") == "sign_in")
        if os.environ.get("E2E_NO_WINDOW") != "1":
            check("The receiving window stays open", app.poll() is None)


if __name__ == "__main__":
    main()
