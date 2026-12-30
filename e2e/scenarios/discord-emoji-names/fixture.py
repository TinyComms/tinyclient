"""Loopback Discord gateway and settings for the emoji names scenario. Invented people only."""

import base64
from contextlib import contextmanager
import hashlib
import json
import struct
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from threading import Thread
from urllib.parse import urlsplit

TOKEN = "MTAwMA.emoji-fixture"
ACCOUNT = "1000"
CONVERSATION = "3001"


def varint(value):
    out = bytearray()
    while True:
        byte = value & 0x7F
        value >>= 7
        if value:
            out.append(byte | 0x80)
        else:
            out.append(byte)
            return bytes(out)


def field(number, payload):
    return varint(number << 3 | 2) + varint(len(payload)) + payload


def settings():
    """FrecencyUserSettings with emoji_frecency["laughing"] = 40."""
    item = varint(4 << 3) + varint(40)
    entry = field(1, b"laughing") + field(2, item)
    emoji_map = field(1, entry)
    whole = field(6, emoji_map)
    return base64.b64encode(whole).decode()


SETTINGS = settings()
READY = {
    "session_id": "emoji-names-gateway",
    "auth_session_id_hash": "emoji-browser=",
    "user": {"id": ACCOUNT, "username": "wave-account", "global_name": "Wave Account", "verified": True},
    "private_channels": [
        {"id": CONVERSATION, "type": 1, "recipients": [
            {"id": "1001", "username": "wave-chat", "global_name": "Wave Chat"},
        ]},
    ],
}


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def reply(self, status, body=None):
        data = json.dumps(body).encode() if body is not None else b""
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.send_header("Connection", "close")
        self.end_headers()
        self.wfile.write(data)
        self.close_connection = True

    def do_GET(self):
        path = urlsplit(self.path).path
        if self.headers.get("Upgrade", "").lower() == "websocket":
            self.gateway()
        elif path.startswith("/users/@me/settings-proto/"):
            self.reply(200, {"settings": SETTINGS})
        elif path == f"/channels/{CONVERSATION}/messages":
            self.reply(200, [])
        else:
            self.reply(404, {"message": "Fixture route not found"})

    def send_frame(self, opcode, data):
        if len(data) < 126:
            header = bytes((0x80 | opcode, len(data)))
        else:
            header = struct.pack("!BBH", 0x80 | opcode, 126, len(data))
        self.wfile.write(header + data)

    def read_frame(self):
        header = self.rfile.read(2)
        if len(header) != 2:
            return 8, b""
        opcode, length = header[0] & 0x0F, header[1] & 0x7F
        if length in (126, 127):
            length = int.from_bytes(self.rfile.read(2 if length == 126 else 8), "big")
        mask = self.rfile.read(4)
        payload = self.rfile.read(length)
        return opcode, bytes(value ^ mask[index % 4] for index, value in enumerate(payload))

    def gateway(self):
        key = self.headers["Sec-WebSocket-Key"] + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"
        accept = base64.b64encode(hashlib.sha1(key.encode()).digest()).decode()
        self.send_response(101)
        self.send_header("Upgrade", "websocket")
        self.send_header("Connection", "Upgrade")
        self.send_header("Sec-WebSocket-Accept", accept)
        self.end_headers()
        self.close_connection = True

        def send(data):
            self.send_frame(1, json.dumps(data).encode())

        try:
            send({"op": 10, "d": {"heartbeat_interval": 30000}})
            while True:
                opcode, payload = self.read_frame()
                if opcode == 8:
                    return
                if opcode == 9:
                    self.send_frame(10, payload)
                if opcode != 1:
                    continue
                event = json.loads(payload)
                if event["op"] == 1:
                    send({"op": 11, "d": None})
                if event["op"] == 2:
                    send({"op": 0, "t": "READY", "s": 1, "d": READY})
                    send({"op": 0, "t": "READY_SUPPLEMENTAL", "s": 2, "d": {}})
        except (OSError, ValueError):
            return


@contextmanager
def discord_fixture():
    with ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
        thread = Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            yield server.server_port
        finally:
            server.shutdown()
            thread.join()
