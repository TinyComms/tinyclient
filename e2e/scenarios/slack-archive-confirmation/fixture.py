"""Loopback Slack workspace for the archive confirmation scenario."""

import base64
from contextlib import contextmanager
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from threading import Thread
from urllib.parse import parse_qs, urlsplit

TEAM = "T01ARCHIVE"
CHANNEL = "C0ARCHIVE"
WORKSPACE = "Archive Fixture"
TOKEN = "xoxc-fixture-archive"
LATEST = "1760000000.000000"


def environment(port):
    return {
        "TINYCLIENT_SESSION_SLACK": json.dumps({
            "cookie": "xoxd-fixture-archive", "active": TEAM,
            "teams": [{"id": TEAM, "name": WORKSPACE, "url": "https://archive-fixture.slack.com/", "token": TOKEN}],
        }),
        "TINYCLIENT_SLACK_API": f"http://127.0.0.1:{port}/",
        "TINYCLIENT_SLACK_SOCKET": f"ws://127.0.0.1:{port}/socket",
    }


def user(person_id, name):
    return {"id": person_id, "name": name.lower(), "real_name": name, "team_id": TEAM}


PEOPLE = [user("U0ME", "Taylor"), user("U0ANA", "Ana")]
ROOM = {"id": CHANNEL, "name": "archive-fixture", "is_channel": True, "is_member": True, "created": 1760000000}
MESSAGE = {"type": "message", "user": "U0ANA", "text": "Archive confirmation fixture", "ts": LATEST}


def payload(method, params):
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


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def do_POST(self):
        method = urlsplit(self.path).path.removeprefix("/api/").removeprefix(f"/cache/{TEAM}/")
        body = self.rfile.read(int(self.headers.get("Content-Length", 0)))
        params = parse_qs(body.decode()) if method != "users/info" else {}
        reply = json.dumps(payload(method, params)).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(reply)))
        self.send_header("Connection", "close")
        self.end_headers()
        self.wfile.write(reply)

    def do_GET(self):
        if urlsplit(self.path).path == "/socket":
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
        else:
            self.send_error(404)


@contextmanager
def slack_fixture():
    with ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
        worker = Thread(target=server.serve_forever, daemon=True)
        worker.start()
        try:
            yield server.server_port
        finally:
            server.shutdown()
            worker.join()
