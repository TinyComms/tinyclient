"""A private loopback Discord server with one forum and one existing post.

The driver opens the forum in the real app, creates another post through the New Post form,
and checks that it is listed at once. The new post is a real thread response from this fake;
its search index is not needed for the branch's board to show it.
"""

import base64
from contextlib import contextmanager
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import struct
from threading import Event, Lock, Thread
from urllib.parse import urlsplit

TOKEN = "MTAwMA.forum-fixture"
ACCOUNT = "1000"
GUILD = "4000"
FORUM = "4106"
EXISTING = "4601"
CREATED = "4900"
STARTER = "1300000000000000950"
CREATED_STARTER = "1300080000000001000"

EXISTING_THREAD = {
    "id": EXISTING,
    "type": 11,
    "guild_id": GUILD,
    "parent_id": FORUM,
    "name": "Existing post",
    "owner_id": "2001",
    "flags": 0,
    "applied_tags": [],
    "message_count": 1,
    "total_message_sent": 1,
    "last_message_id": STARTER,
    "thread_metadata": {"archived": False, "locked": False, "auto_archive_duration": 1440},
}

EXISTING_MESSAGE = {
    "id": STARTER,
    "channel_id": EXISTING,
    "type": 0,
    "author": {"id": "2001", "username": "ada", "global_name": "Ada", "discriminator": "0"},
    "content": "Already here",
    "timestamp": "2026-10-13T08:15:00.000000+00:00",
    "edited_timestamp": None,
    "mentions": [],
    "mention_roles": [],
    "mention_everyone": False,
    "attachments": [],
    "embeds": [],
    "pinned": False,
}


def ready():
    return {
        "session_id": "forum-new-post-gateway",
        "auth_session_id_hash": "forum-browser=",
        "user": {
            "id": ACCOUNT,
            "username": "wave-account",
            "global_name": "Wave Account",
            "discriminator": "0",
            "verified": True,
        },
        "private_channels": [],
        "read_state": {
            "entries": [
                {"id": FORUM, "last_message_id": STARTER, "mention_count": 0, "flags": 0},
                {"id": EXISTING, "last_message_id": STARTER, "mention_count": 0, "flags": 0},
            ]
        },
        "user_guild_settings": {"entries": [{"guild_id": GUILD}]},
        "guilds": [
            {
                "id": GUILD,
                "version": 1700000000000,
                "joined_at": "2023-03-01T12:00:00+00:00",
                "large": False,
                "properties": {
                    "id": GUILD,
                    "name": "Wave Server",
                    "icon": None,
                    "owner_id": ACCOUNT,
                    "features": [],
                },
                "roles": [
                    {
                        "id": GUILD,
                        "name": "@everyone",
                        "permissions": "309274414656",
                        "position": 0,
                        "color": 0,
                    }
                ],
                "emojis": [],
                "stickers": [],
                "guild_scheduled_events": [],
                "channels": [
                    {
                        "id": "4100",
                        "type": 4,
                        "name": "Text",
                        "position": 0,
                        "permission_overwrites": [],
                    },
                    {
                        "id": FORUM,
                        "type": 15,
                        "name": "help",
                        "position": 1,
                        "parent_id": "4100",
                        "last_message_id": STARTER,
                        "topic": "Say what you tried.",
                        "flags": 0,
                        "available_tags": [],
                        "default_thread_rate_limit_per_user": 0,
                        "permission_overwrites": [],
                    },
                ],
                "threads": [EXISTING_THREAD],
            }
        ],
        "merged_members": [
            [
                {
                    "user_id": ACCOUNT,
                    "roles": [],
                    "nick": "Wave User",
                    "joined_at": "2023-03-01T12:00:00+00:00",
                    "flags": 0,
                }
            ]
        ],
    }


class Server(ThreadingHTTPServer):
    daemon_threads = True

    def __init__(self, address, handler):
        super().__init__(address, handler)
        self.lock = Lock()
        self.threads = [EXISTING_THREAD.copy()]
        self.messages = {EXISTING: [EXISTING_MESSAGE]}
        self.created = Event()
        self.created_body = None


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *args):
        pass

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
            return
        if path.startswith("/users/@me/settings-proto/"):
            self.reply(200, {"settings": ""})
            return
        if path == f"/channels/{FORUM}/threads/search":
            with self.server.lock:
                threads = [thread.copy() for thread in self.server.threads]
                first = [message for thread in threads for message in self.server.messages.get(thread["id"], [])[:1]]
            self.reply(
                200,
                {
                    "threads": threads,
                    "members": [],
                    "has_more": False,
                    "total_results": len(threads),
                    "first_messages": first,
                },
            )
            return
        if path.startswith("/channels/") and path.endswith("/messages"):
            channel = path.split("/")[2]
            with self.server.lock:
                messages = list(self.server.messages.get(channel, []))
            self.reply(200, messages)
            return
        self.reply(404, {"message": "Fixture route not found"})

    def do_POST(self):
        path = urlsplit(self.path).path
        length = int(self.headers.get("Content-Length", "0"))
        raw = self.rfile.read(length) if length else b""
        body = json.loads(raw.decode("utf-8", "replace") or "{}") if raw else {}
        if path == f"/channels/{FORUM}/threads":
            starter = body.get("message") or {}
            name = body.get("name") or "Post"
            thread = {
                "id": CREATED,
                "type": 11,
                "guild_id": GUILD,
                "parent_id": FORUM,
                "name": name,
                "owner_id": ACCOUNT,
                "flags": 0,
                "applied_tags": body.get("applied_tags") or [],
                "message_count": 1,
                "total_message_sent": 1,
                "member_count": 1,
                "last_message_id": CREATED_STARTER,
                "thread_metadata": {"archived": False, "locked": False, "auto_archive_duration": 4320},
            }
            message = {
                "id": CREATED_STARTER,
                "channel_id": CREATED,
                "type": 0,
                "author": {
                    "id": ACCOUNT,
                    "username": "wave-account",
                    "global_name": "Wave Account",
                    "discriminator": "0",
                },
                "content": starter.get("content", ""),
                "timestamp": "2026-10-13T08:15:00.000000+00:00",
                "edited_timestamp": None,
                "mentions": [],
                "mention_roles": [],
                "mention_everyone": False,
                "attachments": [],
                "embeds": [],
                "pinned": False,
            }
            with self.server.lock:
                self.server.threads.insert(0, thread)
                self.server.messages[CREATED] = [message]
                self.server.created_body = body
            self.server.created.set()
            self.reply(200, {**thread, "newly_created": True, "message": message})
            return
        if path.startswith("/channels/") and path.endswith("/ack"):
            self.reply(200, {"token": None})
            return
        if path == "/read-states/ack-bulk":
            self.reply(200, {})
            return
        self.reply(404, {"message": "Fixture route not found"})

    def do_DELETE(self):
        self.reply(204)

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
                    send({"op": 0, "t": "READY", "s": 1, "d": ready()})
                    send({"op": 0, "t": "READY_SUPPLEMENTAL", "s": 2, "d": {}})
        except (OSError, ValueError):
            return


@contextmanager
def discord_fixture():
    with Server(("127.0.0.1", 0), Handler) as server:
        thread = Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            yield server
        finally:
            server.shutdown()
            thread.join()
