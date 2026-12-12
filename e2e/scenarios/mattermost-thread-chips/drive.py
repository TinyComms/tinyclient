#!/usr/bin/env python3
"""A thread chip on a Mattermost server whose channel page does not count replies.

Stands a fixture Mattermost server up on a local port: its channel page carries no reply_count,
which is how the reporter's server answers. The session is handed over in the environment, the
channel is opened through shell.prefs, and the driver waits for chatd to log the thread it kept
from the thread itself. A build from before the change has no such log line, so it fails there.

Env from the lab: E2E_OUT, E2E_T0, E2E_APP_DIR.
"""

import base64
import hashlib
import json
import os
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import threading
import time

OUT = Path(os.environ["E2E_OUT"]).resolve()
APP = Path(os.environ["E2E_APP_DIR"]).resolve()
T0 = float(os.environ.get("E2E_T0") or time.time())
WINDOWS = sys.platform == "win32"
KEPT = re.compile(rb"a thread the page did not count: c1:r(\d) holds (\d+) replies")
MS = int(time.time() * 1000)


def post(id, user, message, root="", at=MS):
    one = {"id": id, "channel_id": "c1", "user_id": user, "message": message, "create_at": at, "delete_at": 0}
    if root:
        one["root_id"] = root
    return one


ROOTS = [post("r1", "u2", "Planning the field visit", at=MS - 600_000), post("r2", "u3", "South gate", at=MS - 300_000)]
THREADS = {
    "r1": [ROOTS[0], post("r1a", "u2", "Route notes in this thread", root="r1", at=MS - 400_000),
           post("r1b", "u3", "I checked the aliases", root="r1", at=MS - 200_000)],
    "r2": [ROOTS[1]],
}


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def send_json(self, body, status=200):
        blob = json.dumps(body).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(blob)))
        self.end_headers()
        self.wfile.write(blob)

    def do_GET(self):
        path = self.path.split("?")[0]
        if path == "/api/v4/users/me":
            self.send_json({"id": "u1", "username": "sam"})
        elif path == "/api/v4/users/me/teams":
            self.send_json([{"id": "t1", "title": "Field Team", "delete_at": 0}])
        elif path == "/api/v4/users/me/channels":
            self.send_json([{"id": "c1", "team_id": "t1", "type": "O", "name": "town-square",
                             "display_name": "Town Square", "delete_at": 0, "total_msg_count": 2,
                             "last_post_at": MS - 200_000}])
        elif path == "/api/v4/users/me/teams/t1/channels/members":
            self.send_json([{"channel_id": "c1", "msg_count": 0, "mention_count": 0, "notify_props": {}}])
        elif path == "/api/v4/channels/c1/posts":
            # The page of a server that does not count replies: no reply_count at all.
            self.send_json({"order": [one["id"] for one in ROOTS], "posts": {one["id"]: one for one in ROOTS}})
        elif path.startswith("/api/v4/posts/") and path.endswith("/thread"):
            root = path[len("/api/v4/posts/"):-len("/thread")]
            self.send_json({"order": [one["id"] for one in THREADS[root]], "posts": {one["id"]: one for one in THREADS[root]}})
        elif path == "/api/v4/users/u2/image":
            self.send_response(404)
            self.end_headers()
        elif path == "/websocket":
            accept = base64.b64encode(hashlib.sha1((self.headers.get("Sec-WebSocket-Key", "") + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11").encode()).digest()).decode()
            self.send_response(101)
            self.send_header("Upgrade", "websocket")
            self.send_header("Connection", "Upgrade")
            self.send_header("Sec-WebSocket-Accept", accept)
            self.end_headers()
            while True:
                try:
                    if not self.rfile.read(1):
                        break
                except OSError:
                    break
        else:
            self.send_json({"id": "not_found", "message": "Not found."}, 404)

    def do_POST(self):
        if self.path.split("?")[0] == "/api/v4/users/ids":
            self.send_json([{"id": "u2", "username": "mara"}, {"id": "u3", "username": "dev"}])
        else:
            self.send_json({"id": "not_found", "message": "Not found."}, 404)


def step(words, ok):
    print(("[ok] " if ok else "[FAILED] ") + words, flush=True)
    with (OUT / "steps.jsonl").open("a", encoding="utf-8") as out:
        out.write(json.dumps({"t": round(time.time() - T0, 2), "step": words, "ok": bool(ok)}) + "\n")
    if not ok:
        raise RuntimeError(words)


def until(predicate, seconds=30):
    end = time.monotonic() + seconds
    while time.monotonic() < end:
        if predicate():
            return True
        time.sleep(0.3)
    return False


def stop(process):
    if process.poll() is None:
        process.kill()
        process.wait(timeout=5)


def main():
    OUT.mkdir(parents=True, exist_ok=True)
    (OUT / "steps.jsonl").write_text("", encoding="utf-8")
    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    port = server.server_address[1]
    with tempfile.TemporaryDirectory(prefix="mm-chips-") as data:
        folder = APP / "Contents" / "MacOS" if APP.suffix == ".app" else APP
        suffix = ".exe" if WINDOWS else ""
        chatd, tinyclient = (folder / (name + suffix) for name in ("chatd", "tinyclient"))
        env = {k: v for k, v in os.environ.items() if not k.startswith("TINYCLIENT_SESSION_")}
        env.update(
            TINYCLIENT_DIR=data,
            TINYCLIENT_LOG_LEVEL="info",
            TINYCLIENT_SESSION_MATTERMOST=json.dumps({"url": f"http://127.0.0.1:{port}", "token": "tok", "user_id": "u1"}),
        )
        hidden = 0x08000000 if WINDOWS else 0
        (Path(data) / "shell.prefs").write_text(f"open\tmattermost\t127.0.0.1_{port}-u1\tc1\tTown Square\n", encoding="utf-8")

        def kept():
            for path in [OUT / "app.log", *Path(data).glob("logs/*.log*")]:
                if path.is_file():
                    found = KEPT.search(path.read_bytes())
                    if found:
                        return found
            return None

        with (OUT / "app.log").open("wb") as log:
            daemon = subprocess.Popen([str(chatd)], cwd=data, env=env, stdout=log, stderr=log,
                                      stdin=subprocess.DEVNULL, creationflags=hidden)
            window = None
            try:
                step("the fixture server answers", port > 0)
                window = subprocess.Popen([str(tinyclient)], cwd=data, env=env, stdout=log, stderr=log,
                                          stdin=subprocess.DEVNULL, creationflags=hidden)
                (OUT / "app.pid").write_text(str(window.pid), encoding="utf-8")
                step("the thread the page did not count is kept", until(lambda: kept() is not None, seconds=45))
                step("the window stays open", window.poll() is None)
                time.sleep(3)  # Give the lab time to record the channel.
            finally:
                if window:
                    stop(window)
                stop(daemon)
    server.shutdown()


if __name__ == "__main__":
    try:
        main()
    except (RuntimeError, OSError, subprocess.TimeoutExpired) as error:
        print(error, file=sys.stderr)
        sys.exit(1)