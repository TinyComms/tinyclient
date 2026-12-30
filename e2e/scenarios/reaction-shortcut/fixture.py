"""A private loopback Slack workspace with one message to react to.

The driver types the ``+:tada:`` reaction shortcut in the composer against this
workspace. On the branch the app adds ``tada`` to the existing message and never
posts the shortcut text; on the base it posts ``+:tada:`` as a message.
"""

import base64
from contextlib import contextmanager
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from threading import Event, Thread
from urllib.parse import parse_qs, urlsplit

TEAM = "T01EMOJI"
CHANNEL = "C0EMOJI"
WORKSPACE = "Emoji Fixture"
TOKEN = "xoxc-fixture-emoji"
LATEST = "1760000000.000100"

PEOPLE = [
    {"id": "U0ME", "name": "taylor", "real_name": "Taylor", "team_id": TEAM},
    {"id": "U0ANA", "name": "ana", "real_name": "Ana", "team_id": TEAM},
]
ROOM = {"id": CHANNEL, "name": "emoji-fixture", "is_channel": True, "is_member": True, "created": 1760000000}
MESSAGE = {"type": "message", "user": "U0ANA", "text": "Ready for the demo?", "ts": LATEST}


def environment(port):
    return {
        "TINYCLIENT_SESSION_SLACK": json.dumps({
            "cookie": "xoxd-fixture-emoji", "active": TEAM,
            "teams": [{"id": TEAM, "name": WORKSPACE, "url": "https://emoji-fixture.slack.com/", "token": TOKEN}],
        }),
        "TINYCLIENT_SLACK_API": f"http://127.0.0.1:{port}/",
        "TINYCLIENT_SLACK_SOCKET": f"ws://127.0.0.1:{port}/socket",
    }


def payload(method, params, port):
    answers = {
        "auth.test": {"team": WORKSPACE, "team_id": TEAM, "user": "taylor", "user_id": "U0ME"},
        "team.info": {"team": {"id": TEAM, "name": WORKSPACE}},
        "client.counts": {"channels": [{"id": CHANNEL, "last_read": LATEST, "latest": LATEST}]},
        "users.conversations": {"channels": [ROOM]},
        "conversations.info": {"channel": ROOM},
        "conversations.history": {"messages": [MESSAGE]},
        "users/info": {"results": PEOPLE},
    }
    if method == "users.info":
        person_id = params.get("user", [""])[0]
        person = next((person for person in PEOPLE if person["id"] == person_id), None)
        return {"ok": True, "user": person} if person else {"ok": False, "error": "user_not_found"}
    return {"ok": True, **answers.get(method, {})}


class Server(ThreadingHTTPServer):
    daemon_threads = True

    def __init__(self, address, handler):
        super().__init__(address, handler)
        self.reaction_added = Event()
        self.posted = Event()
        self.calls = []


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def do_POST(self):
        method = urlsplit(self.path).path.removeprefix("/api/").removeprefix(f"/cache/{TEAM}/")
        body = self.rfile.read(int(self.headers.get("Content-Length", 0)))
        params = parse_qs(body.decode()) if method != "users/info" else {}
        if method in ("reactions.add", "chat.postMessage"):
            self.server.calls.append((method, params))
            if method == "reactions.add":
                self.server.reaction_added.set()
            else:
                self.server.posted.set()
        reply = json.dumps(payload(method, params, self.server.server_port)).encode()
        self._reply(reply, "application/json")

    def do_GET(self):
        if urlsplit(self.path).path == "/socket":
            self._socket()
        else:
            self.send_error(404)

    def _reply(self, body, mime):
        self.send_response(200)
        self.send_header("Content-Type", mime)
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Connection", "close")
        self.end_headers()
        self.wfile.write(body)

    def _socket(self):
        self.close_connection = True
        key = self.headers["Sec-WebSocket-Key"] + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"
        accept = base64.b64encode(hashlib.sha1(key.encode()).digest()).decode()
        self.send_response(101)
        self.send_header("Upgrade", "websocket")
        self.send_header("Connection", "Upgrade")
        self.send_header("Sec-WebSocket-Accept", accept)
        self.end_headers()
        hello = b'{"type":"hello"}'
        self.wfile.write(bytes((0x81, len(hello))) + hello)
        self.connection.settimeout(90)
        try:
            while self.connection.recv(4096):
                pass
        except OSError:
            pass


@contextmanager
def slack_fixture():
    with Server(("127.0.0.1", 0), Handler) as server:
        worker = Thread(target=server.serve_forever, daemon=True)
        worker.start()
        try:
            yield server
        finally:
            server.shutdown()
            worker.join()
