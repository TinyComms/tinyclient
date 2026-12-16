"""A private loopback Slack workspace whose catalog holds a long-named custom emoji.

Copied from slack-text-emoji-fetch's fixture: the picker search scenario drives
the real app against this workspace, whose ``emoji.list`` answers a custom
``party_parrot`` (found on the fixed build by the tokens ``parrot party`` and
by the subsequence ``pp``, and by neither on the build before the fix).
"""

import base64
import binascii
from contextlib import contextmanager
import hashlib
import struct
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from threading import Event, Thread
from urllib.parse import parse_qs, urlsplit
import zlib

TEAM = "T01EMOJI"
CHANNEL = "C0EMOJI"
WORKSPACE = "Emoji Fixture"
TOKEN = "xoxc-fixture-emoji"
LATEST = "1735689600.000000"

# The customs the workspace answers. `party_parrot` is the one the picker
# search must find by token, pack and subsequence.
CUSTOMS = ("party_parrot", "heart", "tada")


def environment(port):
    return {
        "TINYCLIENT_SESSION_SLACK": json.dumps({
            "cookie": "xoxd-fixture-emoji", "active": TEAM,
            "teams": [{"id": TEAM, "name": WORKSPACE, "url": "https://emoji-fixture.slack.com/", "token": TOKEN}],
        }),
        "TINYCLIENT_SLACK_API": f"http://127.0.0.1:{port}/",
        "TINYCLIENT_SLACK_SOCKET": f"ws://127.0.0.1:{port}/socket",
    }


def _chunk(kind, data):
    return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", binascii.crc32(kind + data) & 0xFFFFFFFF)


def emoji_png():
    """A checkerboard with distinctive colors, so the recording shows a fetched image."""
    rows = []
    for y in range(32):
        row = bytearray([0])
        for x in range(32):
            if 4 <= x < 28 and 4 <= y < 28:
                row.extend((255, 0, 255, 255) if (x // 4 + y // 4) % 2 else (255, 230, 0, 255))
            else:
                row.extend((0, 220, 255, 255))
        rows.append(bytes(row))
    raw = b"".join(rows)
    header = struct.pack(">2I5B", 32, 32, 8, 6, 0, 0, 0)
    return b"\x89PNG\r\n\x1a\n" + _chunk(b"IHDR", header) + _chunk(b"IDAT", zlib.compress(raw)) + _chunk(b"IEND", b"")


PEOPLE = [
    {"id": "U0ME", "name": "taylor", "real_name": "Taylor", "team_id": TEAM},
    {"id": "U0ANA", "name": "ana", "real_name": "Ana", "team_id": TEAM},
]
ROOM = {"id": CHANNEL, "name": "emoji-fixture", "is_channel": True, "is_member": True, "created": [1735689600]}
MESSAGE = {"type": "message", "user": "U0ANA", "text": "Custom emoji: :party_parrot:", "ts": LATEST}


def payload(method, params, port):
    answers = {
        "auth.test": {"team": WORKSPACE, "team_id": TEAM, "user": "taylor", "user_id": "U0ME"},
        "team.info": {"team": {"id": TEAM, "name": WORKSPACE}},
        "client.counts": {"channels": [{"id": CHANNEL, "last_read": LATEST, "latest": LATEST}]},
        "users.conversations": {"channels": [ROOM]},
        "conversations.info": {"channel": ROOM},
        "conversations.history": {"messages": [MESSAGE]},
        "emoji.list": {"emoji": {name: f"http://127.0.0.1:{port}/emoji/{name}.png" for name in CUSTOMS}},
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
        self.emoji_requested = Event()
        self.catalog_requested = Event()


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def do_POST(self):
        method = urlsplit(self.path).path.removeprefix("/api/").removeprefix(f"/cache/{TEAM}/")
        body = self.rfile.read(int(self.headers.get("Content-Length", 0)))
        params = parse_qs(body.decode()) if method != "users/info" else {}
        if method == "emoji.list":
            self.server.catalog_requested.set()
        reply = json.dumps(payload(method, params, self.server.server_port)).encode()
        self._reply(reply, "application/json")

    def do_GET(self):
        path = urlsplit(self.path).path
        if path.startswith("/emoji/") and path.removeprefix("/emoji/").removesuffix(".png") in CUSTOMS:
            self.server.emoji_requested.set()
            self._reply(emoji_png(), "image/png")
        elif path == "/socket":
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
            yield server.server_port, server.catalog_requested
        finally:
            server.shutdown()
            worker.join()
