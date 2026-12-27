"""A loopback Fluxer instance: discovery, the few REST routes the scenario reaches, and the gateway."""

import base64
from contextlib import contextmanager
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import struct
from threading import Lock, Thread, Timer
from urllib.parse import urlsplit

ME = "100"
ROBIN = "200"
GUILD = "10"
CHANNEL = "11"
TOKEN = "flx_fixture_network"
SERVER = "Harbor Labs"
ROOM = "town-square"
WAITING = "Lanterns are ready"
LIVE = "Meet at noon"


def person(person_id, username, name):
    return {"id": person_id, "username": username, "discriminator": "0000", "global_name": name, "avatar": None, "flags": 0}


TAYLOR = person(ME, "taylor", "Taylor")
ROBIN_VALE = person(ROBIN, "robin", "Robin")


def message(message_id, author, content):
    return {
        "id": message_id, "channel_id": CHANNEL, "type": 0, "author": author, "content": content,
        "timestamp": "2026-12-01T10:00:00.000Z", "edited_timestamp": None, "mention_everyone": False, "mentions": [],
        "mention_roles": [], "attachments": [], "embeds": [], "pinned": False, "flags": 0,
    }


READY = {
    "session_id": "fixture", "version": 1, "user": TAYLOR,
    "guilds": [{
        "id": GUILD, "properties": {"id": GUILD, "name": SERVER, "icon": None, "owner_id": ME, "features": []},
        "roles": [{"id": GUILD, "name": "@everyone", "permissions": "3148800", "position": 0}],
        "channels": [{"id": CHANNEL, "type": 0, "guild_id": GUILD, "name": ROOM, "position": 0, "last_message_id": "1001",
                      "permission_overwrites": []}],
        "emojis": [], "stickers": [], "members": [{"user": {"id": ME}, "nick": None, "roles": [], "joined_at": "2026-01-01T00:00:00.000Z"}],
        "member_count": 2, "online_count": 2, "presences": [], "voice_states": [], "joined_at": "2026-01-01T00:00:00.000Z",
    }],
    "private_channels": [], "relationships": [], "users": [TAYLOR, ROBIN_VALE], "presences": [], "sessions": [],
    "read_states": [{"id": CHANNEL, "mention_count": 0, "last_message_id": "1001"}],
    "user_settings": {"status": "online"}, "user_guild_settings": [], "notes": {}, "pinned_dms": [],
}


class Instance(ThreadingHTTPServer):
    daemon_threads = True

    def __init__(self):
        super().__init__(("127.0.0.1", 0), Handler)
        self.lock = Lock()
        self.sent = []
        self.sockets = []

    def discovery(self):
        base = f"http://127.0.0.1:{self.server_port}"
        return {
            "endpoints": {"api": f"{base}/api", "api_public": f"{base}/api", "gateway": f"ws://127.0.0.1:{self.server_port}/gateway",
                          "media": f"{base}/media", "static_cdn": f"{base}/static", "webapp": base, "invite": f"{base}/invite"},
            "features": {"self_hosted": True, "voice_enabled": True, "tag_style": "none"},
            "limits": {"rules": []},
        }

    def environment(self):
        session = {"url": f"http://127.0.0.1:{self.server_port}", "token": TOKEN, "user_id": ME, "username": "taylor", "name": "Taylor"}
        return {"TINYCLIENT_SESSION_FLUXER": json.dumps(session)}

    def push(self, event, data):
        with self.lock:
            sockets = list(self.sockets)
        for socket in sockets:
            socket.tell({"op": 0, "t": event, "s": 2, "d": data})


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *_):
        pass

    def reply(self, status, body):
        body = b"" if status == 204 else json.dumps(body).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Connection", "close")
        self.end_headers()
        self.wfile.write(body)

    def signed_in(self):
        if self.headers.get("Authorization") == TOKEN:
            return True
        self.reply(401, {"code": "UNAUTHORIZED", "message": "Unauthorized"})
        return False

    def do_GET(self):
        path = urlsplit(self.path).path
        if path == "/.well-known/fluxer":
            self.reply(200, self.server.discovery())
        elif path == "/gateway":
            self.gateway()
        elif not self.signed_in():
            return
        elif path == f"/api/v1/channels/{CHANNEL}/messages":
            self.reply(200, [message("1001", ROBIN_VALE, WAITING)])
        else:
            self.reply(404, {"code": "NOT_FOUND", "message": "No route"})

    def do_POST(self):
        body = self.rfile.read(int(self.headers.get("Content-Length", 0)))
        if not self.signed_in():
            return
        if urlsplit(self.path).path != f"/api/v1/channels/{CHANNEL}/messages":
            self.reply(204, None)
            return
        asked = json.loads(body)
        self.server.sent.append(asked["content"])
        self.reply(200, message("1002", TAYLOR, asked["content"]) | {"nonce": asked.get("nonce")})
        answer = message("1003", ROBIN_VALE, LIVE) | {"guild_id": GUILD}
        Timer(1.0, self.server.push, ("MESSAGE_CREATE", answer)).start()

    do_PUT = do_PATCH = do_DELETE = do_POST

    def tell(self, frame):
        data = json.dumps(frame).encode()
        size = bytes((len(data),)) if len(data) < 126 else b"\x7e" + struct.pack(">H", len(data))
        with self.server.lock:
            self.wfile.write(b"\x81" + size + data)
            self.wfile.flush()

    def hear(self):
        """One frame's opcode and bytes. A client masks what it sends."""
        first, second = self.rfile.read(2)
        size = second & 0x7F
        if size == 126:
            size = struct.unpack(">H", self.rfile.read(2))[0]
        elif size == 127:
            size = struct.unpack(">Q", self.rfile.read(8))[0]
        mask = self.rfile.read(4)
        return first & 0x0F, bytes(byte ^ mask[at % 4] for at, byte in enumerate(self.rfile.read(size)))

    def gateway(self):
        self.close_connection = True
        key = self.headers["Sec-WebSocket-Key"] + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"
        self.send_response(101)
        self.send_header("Upgrade", "websocket")
        self.send_header("Connection", "Upgrade")
        self.send_header("Sec-WebSocket-Accept", base64.b64encode(hashlib.sha1(key.encode()).digest()).decode())
        self.end_headers()
        try:
            self.tell({"op": 10, "d": {"heartbeat_interval": 30000}})
            while True:
                kind, data = self.hear()
                if kind == 8:
                    return
                asked = json.loads(data) if kind == 1 else {}
                if asked.get("op") == 1:
                    self.tell({"op": 11})
                elif asked.get("op") == 2:
                    self.tell({"op": 0, "t": "READY", "s": 1, "d": READY})
                    with self.server.lock:
                        self.server.sockets.append(self)
        except (OSError, ValueError):
            pass
        finally:
            with self.server.lock:
                if self in self.server.sockets:
                    self.server.sockets.remove(self)


@contextmanager
def fluxer_instance():
    with Instance() as server:
        worker = Thread(target=server.serve_forever, daemon=True)
        worker.start()
        try:
            yield server
        finally:
            server.shutdown()
            worker.join()
