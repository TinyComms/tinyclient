#!/usr/bin/env python3
"""A Mattermost channel page asks for thread reply counts so thread chips show at once.

Stands a fixture Mattermost server up on a local port. Like the real server, its channel page
carries `reply_count` only when the request asks for collapsed threads or to skip fetching them;
otherwise it sends no counts. The session is handed over in the environment and the channel is
opened through shell.prefs. The driver checks that the real app asked for counts on the page
request, stored the root's thread summary from that page, and did not need to probe the thread.
A build from before the change asks for neither and fails on the first check, then falls back to
probing the thread.

Env from the lab: E2E_OUT, E2E_T0, E2E_APP_DIR.
"""

import base64
import hashlib
import json
import os
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time
from urllib.parse import parse_qs, urlparse

OUT = Path(os.environ["E2E_OUT"]).resolve()
APP = Path(os.environ["E2E_APP_DIR"]).resolve()
T0 = float(os.environ.get("E2E_T0") or time.time())
WINDOWS = sys.platform == "win32"
MS = int(time.time() * 1000)
LOCK = threading.Lock()
PAGE_QUERIES = []
THREAD_PROBES = []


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
        parsed = urlparse(self.path)
        path = parsed.path
        query = {key: values[-1] for key, values in parse_qs(parsed.query).items()}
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
            with LOCK:
                PAGE_QUERIES.append(query)
            counted = query.get("collapsedThreads") == "true" or query.get("skipFetchThreads") == "true"
            roots = []
            for one in ROOTS:
                copy = dict(one)
                if counted:
                    repl = len(THREADS[one["id"]]) - 1
                    copy["reply_count"] = repl
                    copy["last_reply_at"] = MS - 200_000 if repl else 0
                roots.append(copy)
            self.send_json({"order": [one["id"] for one in roots], "posts": {one["id"]: one for one in roots}})
        elif path.startswith("/api/v4/posts/") and path.endswith("/thread"):
            root = path[len("/api/v4/posts/"):-len("/thread")]
            with LOCK:
                THREAD_PROBES.append(root)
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
        value = predicate()
        if value:
            return value
        time.sleep(0.2)
    return None


def stop(process):
    if process.poll() is None:
        process.kill()
        process.wait(timeout=5)


def stored_thread(data, root):
    """The thread summary the app stored on the channel root, if it is there yet."""
    path = Path(data) / "chat.sqlite"
    if not path.is_file():
        return None
    try:
        with sqlite3.connect(path, timeout=2) as store:
            row = store.execute(
                "SELECT body FROM message WHERE conversation = 'c1' AND id = ?", (root,)
            ).fetchone()
    except sqlite3.Error:
        return None
    if not row:
        return None
    try:
        return json.loads(row[0]).get("thread")
    except (TypeError, ValueError):
        return None


def main():
    OUT.mkdir(parents=True, exist_ok=True)
    (OUT / "steps.jsonl").write_text("", encoding="utf-8")
    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    port = server.server_address[1]
    with tempfile.TemporaryDirectory(prefix="mm-page-counts-") as data:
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

        with (OUT / "app.log").open("wb") as log:
            daemon = subprocess.Popen([str(chatd)], cwd=data, env=env, stdout=log, stderr=log,
                                      stdin=subprocess.DEVNULL, creationflags=hidden)
            window = None
            try:
                step("the fixture server answers", port > 0)
                window = subprocess.Popen([str(tinyclient)], cwd=data, env=env, stdout=log, stderr=log,
                                          stdin=subprocess.DEVNULL, creationflags=hidden)
                (OUT / "app.pid").write_text(str(window.pid), encoding="utf-8")
                step("the app asks for the channel page", until(lambda: bool(PAGE_QUERIES), seconds=45))
                with LOCK:
                    asked = any(
                        query.get("collapsedThreads") == "true" or query.get("skipFetchThreads") == "true"
                        for query in PAGE_QUERIES
                    )
                step("the channel page asks Mattermost for reply counts", asked)
                summary = until(lambda: stored_thread(data, "r1"), seconds=20)
                step("the root's thread chip comes from the page count", bool(summary and summary.get("replies") == 2 and summary.get("id") == "c1:r1"))
                time.sleep(1.5)
                with LOCK:
                    probes = list(THREAD_PROBES)
                step("the app did not need to probe the thread itself", probes == [])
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
    except (RuntimeError, OSError, sqlite3.Error, subprocess.TimeoutExpired) as error:
        print(error, file=sys.stderr)
        sys.exit(1)
