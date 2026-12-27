#!/usr/bin/env python3
"""The open conversation shows whether its newest messages are being checked.

Runs a tiny invented Mattermost server over loopback (HTTP plus the websocket chatd opens), starts
the real shipped chatd and tinyclient from E2E_APP_DIR on a fresh TINYCLIENT_DIR under E2E_OUT,
and observes the pane's three info log lines (which reflect what is drawn after the 400 ms delay):

1. Channel A's old messages are cached first, chatd is restarted on the same directory so no
   freshness cache can answer, and the server then holds A's posts answer. A window on A shows the
   old messages with the thin checking line up.
2. The server answers with one new message: the line goes and A is current.
3. Channel B's posts answer with 500: the failure note is up.

The server then recovers, but the Retry click is not automated here; no existing helper in this
repository clicks a button on all three desktop platforms.

Env from the lab: E2E_OUT, E2E_T0, E2E_APP_DIR.
"""

import base64
import hashlib
import json
import os
import re
import socket
import sqlite3
import subprocess
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import parse_qs, urlsplit

OUT = Path(os.environ["E2E_OUT"]).resolve()
APP = Path(os.environ["E2E_APP_DIR"]).resolve()
T0 = float(os.environ.get("E2E_T0") or time.time())
WINDOWS = sys.platform == "win32"
NO_WINDOW = 0x08000000 if WINDOWS else 0

TOKEN = "tok_lab_mattermost_alpha"
ME = "u_me"
OTHER = "u_rowan"
TEAM = "t_workshop"
ALPHA = "chan_alpha"
BETA = "chan_beta"
NEW_POST_ID = "post_a3"

USERS = [
    {"id": ME, "username": "meadow", "first_name": "Mira", "last_name": "Quill", "nickname": "", "is_bot": False, "delete_at": 0, "last_picture_update": 0},
    {"id": OTHER, "username": "rowan", "first_name": "Rowan", "last_name": "Fen", "nickname": "", "is_bot": False, "delete_at": 0, "last_picture_update": 0},
]
TEAMS = [{"id": TEAM, "name": "workshop", "display_name": "Workshop", "delete_at": 0}]
CHANNELS = [
    {"id": ALPHA, "team_id": TEAM, "type": "O", "name": "alpha", "display_name": "Alpha Notes", "header": "", "purpose": "", "delete_at": 0, "total_msg_count": 2, "last_post_at": 1760000002000},
    {"id": BETA, "team_id": TEAM, "type": "O", "name": "beta", "display_name": "Beta Notes", "header": "", "purpose": "", "delete_at": 0, "total_msg_count": 1, "last_post_at": 1760000001000},
]
MEMBERS = [
    {"channel_id": ALPHA, "user_id": ME, "msg_count": 2, "mention_count": 0, "notify_props": {"mark_unread": "all"}},
    {"channel_id": BETA, "user_id": ME, "msg_count": 1, "mention_count": 0, "notify_props": {"mark_unread": "all"}},
]
TINY_PNG = base64.b64decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==")
LOG_LINE = re.compile(rb"tinyclient: messages: (checking shown|current|check failed shown)")


def post(pid, when, channel, message):
    return {
        "id": pid,
        "create_at": when,
        "update_at": when,
        "edit_at": 0,
        "delete_at": 0,
        "user_id": OTHER,
        "channel_id": channel,
        "root_id": "",
        "message": message,
        "type": "",
        "pending_post_id": "",
        "metadata": {"reactions": [], "files": []},
        "reply_count": 0,
        "last_reply_at": 0,
        "participants": [],
    }


OLD_ALPHA = [
    post("post_a1", 1760000001000, ALPHA, "First cached alpha note"),
    post("post_a2", 1760000002000, ALPHA, "Second cached alpha note"),
]
NEW_ALPHA = post(NEW_POST_ID, 1760000003000, ALPHA, "Fresh alpha note from the server")
OLD_BETA = [post("post_b1", 1760000001000, BETA, "Cached beta note")]


class Fake:
    def __init__(self):
        self.lock = threading.Lock()
        self.stop = threading.Event()
        self.alpha_posts = list(OLD_ALPHA)
        self.beta_posts = list(OLD_BETA)
        self.alpha_gate = None
        self.beta_fail = False
        self.alpha_hits = 0
        self.beta_hits = 0

    def hold_alpha(self):
        with self.lock:
            self.alpha_gate = threading.Event()

    def release_alpha_with_new(self):
        with self.lock:
            if not any(row["id"] == NEW_POST_ID for row in self.alpha_posts):
                self.alpha_posts.insert(0, NEW_ALPHA)
            gate = self.alpha_gate
            self.alpha_gate = None
        if gate is not None:
            gate.set()

    def fail_beta(self):
        with self.lock:
            self.beta_fail = True

    def recover_beta(self):
        with self.lock:
            self.beta_fail = False


class Server(ThreadingHTTPServer):
    daemon_threads = True
    allow_reuse_address = True


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, fmt, *args):
        pass

    @property
    def fake(self):
        return self.server.fake

    def do_GET(self):
        self.route("GET")

    def do_POST(self):
        self.route("POST")

    def do_PUT(self):
        self.route("PUT")

    def do_DELETE(self):
        self.route("DELETE")

    def send_json(self, status, payload):
        body = json.dumps(payload).encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Connection", "close")
        self.end_headers()
        try:
            self.wfile.write(body)
        except OSError:
            pass
        self.close_connection = True

    def send_png(self):
        self.send_response(200)
        self.send_header("Content-Type", "image/png")
        self.send_header("Content-Length", str(len(TINY_PNG)))
        self.send_header("Connection", "close")
        self.end_headers()
        try:
            self.wfile.write(TINY_PNG)
        except OSError:
            pass
        self.close_connection = True

    def page(self, posts):
        ordered = sorted(posts, key=lambda row: (-row["create_at"], row["id"]))
        return {"order": [row["id"] for row in ordered], "posts": {row["id"]: row for row in ordered}}

    def route(self, method):
        parsed = urlsplit(self.path)
        path = parsed.path
        query = parse_qs(parsed.query)
        length = int(self.headers.get("Content-Length") or 0)
        body = self.rfile.read(length) if length else b""
        auth = self.headers.get("Authorization", "")
        if path == "/api/v4/system/ping":
            self.send_json(200, {"status": "OK"})
            return
        if path == "/api/v4/websocket" and method == "GET":
            if auth != "Bearer " + TOKEN:
                self.send_json(401, {"id": "api.context.session_expired.app_error", "message": "expired", "status_code": 401})
                return
            self.websocket()
            return
        if auth != "Bearer " + TOKEN:
            self.send_json(401, {"id": "api.context.session_expired.app_error", "message": "expired", "status_code": 401})
            return

        if method == "GET" and path == "/api/v4/users/me":
            self.send_json(200, USERS[0])
        elif method == "POST" and path == "/api/v4/users/ids":
            try:
                wanted = json.loads(body.decode("utf-8"))
            except ValueError:
                wanted = []
            if not isinstance(wanted, list):
                wanted = []
            self.send_json(200, [user for user in USERS if user["id"] in wanted])
        elif method == "GET" and path == "/api/v4/users/me/teams":
            self.send_json(200, TEAMS)
        elif method == "GET" and path == "/api/v4/users/me/channels":
            self.send_json(200, CHANNELS)
        elif method == "GET" and re.fullmatch(r"/api/v4/users/me/teams/[^/]+/channels/members", path):
            self.send_json(200, MEMBERS)
        elif method == "GET" and path == "/api/v4/emoji":
            page = int((query.get("page") or ["0"])[0])
            self.send_json(200, [] if page > 0 else [])
        elif method == "GET" and re.fullmatch(r"/api/v4/emoji/name/[^/]+", path):
            self.send_json(404, {"id": "app.emoji.get_by_name.app_error", "message": "no such emoji", "status_code": 404})
        elif method == "GET" and re.fullmatch(r"/api/v4/users/[^/]+/image", path):
            self.send_png()
        elif method == "GET" and re.fullmatch(r"/api/v4/posts/[^/]+/thread", path):
            self.send_json(200, {"order": [], "posts": {}})
        elif method == "GET" and re.fullmatch(r"/api/v4/channels/([^/]+)/posts", path):
            channel = path.rsplit("/", 2)[-2]
            if channel == ALPHA:
                with self.fake.lock:
                    self.fake.alpha_hits += 1
                    gate = self.fake.alpha_gate
                if gate is not None:
                    while not gate.wait(0.2):
                        if self.fake.stop.is_set():
                            break
                with self.fake.lock:
                    posts = list(self.fake.alpha_posts)
                self.send_json(200, self.page(posts))
            elif channel == BETA:
                with self.fake.lock:
                    self.fake.beta_hits += 1
                    fail = self.fake.beta_fail
                    posts = list(self.fake.beta_posts)
                if fail:
                    self.send_json(500, {"id": "api.context.internal", "message": "server busy", "status_code": 500})
                else:
                    self.send_json(200, self.page(posts))
            else:
                self.send_json(404, {"id": "api.context.bad_channel", "message": "No such channel", "status_code": 404})
        elif method == "POST" and re.fullmatch(r"/api/v4/channels/members/[^/]+/view", path):
            self.send_json(200, {"status": "OK"})
        else:
            self.send_json(404, {"id": "api.not_found", "message": "No route", "status_code": 404})

    def websocket(self):
        key = self.headers.get("Sec-WebSocket-Key", "")
        if not key:
            self.send_json(400, {"id": "api.websocket.bad", "message": "no websocket key", "status_code": 400})
            return
        accept = base64.b64encode(hashlib.sha1((key + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11").encode("ascii")).digest()).decode("ascii")
        sock = self.connection
        self.close_connection = True
        try:
            sock.sendall((
                "HTTP/1.1 101 Switching Protocols\r\n"
                "Upgrade: websocket\r\n"
                "Connection: Upgrade\r\n"
                "Sec-WebSocket-Accept: " + accept + "\r\n\r\n"
            ).encode("ascii"))
            sock.settimeout(0.5)
        except OSError:
            return

        buffer = bytearray()

        def read_exact(count):
            while len(buffer) < count:
                if self.fake.stop.is_set():
                    return None
                try:
                    chunk = sock.recv(4096)
                except socket.timeout:
                    continue
                except OSError:
                    return None
                if not chunk:
                    return None
                buffer.extend(chunk)
            out = bytes(buffer[:count])
            del buffer[:count]
            return out

        def send_frame(opcode, payload):
            header = bytearray([0x80 | opcode])
            if len(payload) < 126:
                header.append(len(payload))
            elif len(payload) < 65536:
                header.append(126)
                header.extend(len(payload).to_bytes(2, "big"))
            else:
                header.append(127)
                header.extend(len(payload).to_bytes(8, "big"))
            sock.sendall(bytes(header) + payload)

        def send_text(text):
            send_frame(1, text.encode("utf-8"))

        try:
            send_text(json.dumps({"event": "hello", "data": {"server_version": "9.0.0"}, "seq": 0}))
            while not self.fake.stop.is_set():
                head = read_exact(2)
                if head is None:
                    break
                first, second = head
                opcode = first & 0x0F
                masked = bool(second & 0x80)
                length = second & 0x7F
                if length == 126:
                    ext = read_exact(2)
                    if ext is None:
                        break
                    length = int.from_bytes(ext, "big")
                elif length == 127:
                    ext = read_exact(8)
                    if ext is None:
                        break
                    length = int.from_bytes(ext, "big")
                mask = read_exact(4) if masked else b""
                if masked and mask is None:
                    break
                payload = read_exact(length) if length else b""
                if payload is None:
                    break
                if masked:
                    payload = bytes(byte ^ mask[index % 4] for index, byte in enumerate(payload))
                if opcode == 8:
                    break
                if opcode == 9:
                    send_frame(10, payload)
                elif opcode == 1:
                    try:
                        message = json.loads(payload.decode("utf-8"))
                    except ValueError:
                        continue
                    if message.get("action") == "ping":
                        send_text(json.dumps({"status": "OK", "seq_reply": message.get("seq", 0)}))
        except OSError:
            pass
        finally:
            try:
                sock.close()
            except OSError:
                pass


def step(words, ok):
    print(("[ok] " if ok else "[FAILED] ") + words, flush=True)
    with (OUT / "steps.jsonl").open("a", encoding="utf-8") as log:
        log.write(json.dumps({"t": round(time.time() - T0, 2), "step": words, "ok": bool(ok)}) + "\n")
    if not ok:
        raise RuntimeError(words)


def until(predicate, seconds=30, every=0.2):
    deadline = time.monotonic() + seconds
    while True:
        if predicate():
            return True
        if time.monotonic() >= deadline:
            return False
        time.sleep(every)


def stop(process):
    if process is None or process.poll() is not None:
        return
    process.terminate()
    try:
        process.wait(timeout=5)
    except subprocess.TimeoutExpired:
        process.kill()
        process.wait(timeout=5)


def app_folder():
    return APP / "Contents" / "MacOS" if APP.suffix == ".app" else APP


def program(name):
    return app_folder() / (name + (".exe" if WINDOWS else ""))


def clean_env():
    env = {key: value for key, value in os.environ.items() if not key.upper().startswith("TINYCLIENT_")}
    return env


def account_for(port):
    host = ("127.0.0.1:%d" % port).lower()
    return "".join(ch if (ch.isascii() and (ch.isalnum() or ch in ".-")) else "_" for ch in host) + "-" + ME


def log_bytes(data, process):
    folder = data / "logs"
    if not folder.is_dir():
        return b""
    return b"".join(path.read_bytes() for path in sorted(folder.glob(process + ".log*")))


def log_counts(data):
    counts = {"checking shown": 0, "current": 0, "check failed shown": 0}
    for found in LOG_LINE.finditer(log_bytes(data, "tinyclient")):
        counts[found.group(1).decode("utf-8")] += 1
    return counts


def chatd_ready_count(data):
    return log_bytes(data, "chatd").count(b"chatd listening on")


def stored(data, conversation, message_id=None):
    path = data / "chat.sqlite"
    if not path.exists():
        return False
    try:
        with sqlite3.connect(str(path), timeout=2) as db:
            if message_id is None:
                row = db.execute(
                    "SELECT count(*) FROM message WHERE network = 'mattermost' AND conversation = ?",
                    (conversation,),
                ).fetchone()
                return bool(row and row[0] > 0)
            row = db.execute(
                "SELECT 1 FROM message WHERE network = 'mattermost' AND conversation = ? AND id = ?",
                (conversation, message_id),
            ).fetchone()
            return row is not None
    except sqlite3.Error:
        return False


def write_open(data, account, conversation, title):
    (data / "shell.prefs").write_text(
        "mode\tnetwork\tmattermost\n"
        "open\tmattermost\t%s\t%s\t%s\n" % (account, conversation, title),
        encoding="utf-8",
    )


def main():
    OUT.mkdir(parents=True, exist_ok=True)
    (OUT / "steps.jsonl").write_text("", encoding="utf-8")
    data = OUT / "data"
    data.mkdir(parents=True, exist_ok=True)
    chatd = program("chatd")
    tinyclient = program("tinyclient")
    if not chatd.is_file() or not tinyclient.is_file():
        step("chatd and tinyclient are in E2E_APP_DIR", False)
        return

    fake = Fake()
    server = Server(("127.0.0.1", 0), Handler)
    server.fake = fake
    port = server.server_address[1]
    serving = threading.Thread(target=server.serve_forever, kwargs={"poll_interval": 0.1}, daemon=True)
    serving.start()
    account = account_for(port)
    session = json.dumps({
        "url": "http://127.0.0.1:%d" % port,
        "token": TOKEN,
        "user_id": ME,
        "username": "meadow",
        "name": "Mira Quill",
    }, separators=(",", ":"))
    env = clean_env()
    env.update(
        TINYCLIENT_DIR=str(data),
        TINYCLIENT_LOG_LEVEL="info",
        TINYCLIENT_SESSION_MATTERMOST=session,
    )

    processes = []
    log = (OUT / "app.log").open("wb")

    def spawn_window(record_pid):
        window = subprocess.Popen(
            [str(tinyclient)],
            cwd=str(data),
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=log,
            stderr=log,
        )
        processes.append(window)
        if record_pid:
            (OUT / "app.pid").write_text(str(window.pid), encoding="utf-8")
        return window

    def spawn_chatd():
        before = chatd_ready_count(data)
        daemon = subprocess.Popen(
            [str(chatd)],
            cwd=str(data),
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=log,
            stderr=log,
            creationflags=NO_WINDOW,
        )
        processes.append(daemon)
        if not until(lambda: daemon.poll() is not None or chatd_ready_count(data) > before, 30):
            raise RuntimeError("chatd did not start")
        if daemon.poll() is not None:
            raise RuntimeError("chatd exited with %s" % daemon.returncode)
        return daemon

    window = None
    daemon = None
    try:
        daemon = spawn_chatd()

        # Cache channel A's old messages in a window before the held open.
        write_open(data, account, ALPHA, "Alpha Notes")
        alpha_before = fake.alpha_hits
        window = spawn_window(False)
        if not until(lambda: fake.alpha_hits > alpha_before and stored(data, ALPHA, "post_a1") and stored(data, ALPHA, "post_a2"), 30):
            step("Channel A's old messages are cached before chatd is restarted", False)
        stop(window)
        window = None

        # Cache channel B's old message too, so its refused check has messages under the note.
        write_open(data, account, BETA, "Beta Notes")
        beta_before = fake.beta_hits
        window = spawn_window(False)
        if not until(lambda: fake.beta_hits > beta_before and stored(data, BETA, "post_b1"), 30):
            step("Channel B's old message is cached before chatd is restarted", False)
        stop(window)
        window = None

        stop(daemon)
        daemon = None
        sock = data / "chat.sock"
        if sock.exists():
            sock.unlink()
        step("Channel A's old messages are cached before chatd is restarted", True)

        daemon = spawn_chatd()
        fake.hold_alpha()
        write_open(data, account, ALPHA, "Alpha Notes")
        checking_before = log_counts(data)["checking shown"]
        hits_before = fake.alpha_hits
        window = spawn_window(True)
        shown = until(
            lambda: fake.alpha_hits > hits_before and log_counts(data)["checking shown"] > checking_before,
            30,
        )
        step("Channel A opens on its old messages with the history check line up", shown)
        time.sleep(3)

        current_before = log_counts(data)["current"]
        fake.release_alpha_with_new()
        current = until(
            lambda: log_counts(data)["current"] > current_before and stored(data, ALPHA, NEW_POST_ID),
            30,
        )
        step("The new message ends the check and leaves channel A current", current)
        time.sleep(3)
        stop(window)
        window = None

        fake.fail_beta()
        write_open(data, account, BETA, "Beta Notes")
        failed_before = log_counts(data)["check failed shown"]
        beta_before = fake.beta_hits
        window = spawn_window(True)
        failed = until(
            lambda: fake.beta_hits > beta_before and log_counts(data)["check failed shown"] > failed_before,
            30,
        )
        step("Channel B's refused history check puts the failure note up", failed)
        fake.recover_beta()
        time.sleep(3)
    finally:
        stop(window)
        for process in reversed(processes):
            stop(process)
        log.close()
        fake.stop.set()
        server.shutdown()
        server.server_close()


if __name__ == "__main__":
    try:
        main()
    except (RuntimeError, OSError, subprocess.TimeoutExpired) as error:
        print(error, file=sys.stderr)
        sys.exit(1)
