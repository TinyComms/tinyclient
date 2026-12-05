#!/usr/bin/env python3
"""A Tiny server small enough to show where "Mark unread from here" lands.

Tiny message ids are UUIDs, so their text is no clock. Once the account's lists are published and
the live socket said ready, the driver has this server send three messages down that socket, the
way Bea's posts arrive: oldest first, a second apart, with ids whose text sorts the other way
round (the first message sorts last, the one in the middle sorts first). The person reads the
chat and marks the middle message unread. chatd must count that message and the newer one, and
put the read marker on the first.

The lists are the shape the server really sends: a channel and a direct, each with a last
message and no read cursor. The handshake is held until the first list has been applied, so
the live messages only ever come after ready.

Standard library only. `python fixture.py --self-test` checks the lists and the three frames
without chatd.
"""

import base64
import hashlib
import json
import socket
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import urlsplit

TOKEN = "fixture-token"
ME = "11111111-1111-4111-8111-111111111111"
BEA = "22222222-2222-4222-8222-222222222222"
GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"
DIRECT = "direct-1"
# The three messages Bea sends, oldest first. Time runs one way and their text the other.
FIRST = "ffffffff-ffff-4fff-8fff-ffffffffffff"
MIDDLE = "00000000-0000-4000-8000-000000000000"
LAST = "55555555-5555-4555-8555-555555555555"
POSTS = ((FIRST, "morning Ada"), (MIDDLE, "lunch at one?"), (LAST, "ping"))
# How long the handshake waits for the first list, inside the client's 10s connect limit.
HANDSHAKE_WAIT = 8.0
# After the first list's last HTTP response, before ready: long enough for that publish to apply.
APPLY_PAUSE = 1.0

STATE = None


def stamp(unix):
    """A server time: `2026-01-02T03:04:05Z`, whole seconds."""
    return time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(unix))


class State:
    def __init__(self):
        self.lock = threading.Lock()
        self.channels = 0
        self.directs = 0
        self.rooms = 0
        self.created_at = int(time.time())
        self.created = stamp(self.created_at)
        self.stop = threading.Event()
        # Set once ready is on the wire. Everything the driver queues goes after it.
        self.ready_sent = threading.Event()
        self.log = []
        # Frames the driver asked for, waiting for the live socket's next look.
        self.outbox = []

    def bump(self, kind):
        with self.lock:
            setattr(self, kind, getattr(self, kind) + 1)
            return getattr(self, kind)

    def counts(self):
        with self.lock:
            return self.channels, self.directs, self.rooms

    def note(self, line):
        with self.lock:
            self.log.append(line)

    def say(self, frame):
        """Queues one frame for the live socket, as a server event."""
        with self.lock:
            self.outbox.append(frame)

    def unsaid(self):
        """Everything queued, taken off the queue."""
        with self.lock:
            frames, self.outbox = self.outbox, []
            return frames


def message(message_id):
    """A direct's last message as the list names it: one from before this run."""
    return {
        "id": message_id,
        "author_id": BEA,
        "body": "did the build finish?",
        "created_at": STATE.created,
    }


def lists():
    """The channel has no cursor, which is what the server sends. So does the direct: nothing
    is unread until the live messages arrive."""
    channels = {
        "channels": [{
            "id": "night-watch",
            "name": "Night Watch",
            "topic": "The late shift",
            "position": 1,
            "unread": 0,
            "last_message": message("00000000-0000-4000-8000-000000000001"),
        }]
    }
    directs = {
        "directs": [{
            "id": DIRECT,
            "peer": {"user_id": BEA, "display_name": "Bea"},
            "unread": 0,
            "last_message": message("00000000-0000-4000-8000-000000000002"),
        }]
    }
    return channels, directs


def live_direct(state):
    """The three `message.created` frames, oldest first, the way a current server says them: a
    durable `seq` each, the post's own `seq`, and a stamp a second apart. Every stamp is later
    than the lists'."""
    base = max(int(time.time()) - (len(POSTS) - 1), state.created_at + 1)
    return [
        {
            "type": "message.created",
            "seq": 2 + at,
            "conversation_id": DIRECT,
            "message": {
                "id": post,
                "author_id": BEA,
                "body": body,
                "seq": 1 + at,
                "created_at": stamp(base + at),
            },
        }
        for at, (post, body) in enumerate(POSTS)
    ]


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, fmt, *args):
        STATE.note("%s %s" % (self.command, self.path))

    def _json(self, status, body):
        raw = json.dumps(body).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(raw)))
        self.send_header("Connection", "close")
        self.end_headers()
        self.wfile.write(raw)

    def _authorized(self):
        if self.headers.get("Authorization") == "Bearer " + TOKEN:
            return True
        self._json(401, {"error": "unauthorized"})
        return False

    def do_GET(self):
        path = urlsplit(self.path).path
        # A fresh ready asks /health with no bearer, only to see if call audio is up.
        if path == "/health":
            self._json(200, {"ok": True, "media": "off"})
            return
        if not self._authorized():
            return
        if path == "/v1/live":
            self._live()
            return
        if path == "/v1/capabilities":
            self._json(200, {"features": []})
            return
        if path == "/v1/members":
            self._json(200, [
                {"user_id": ME, "display_name": "Ada", "email": "ada@example.com", "role": "member"},
                {"user_id": BEA, "display_name": "Bea", "email": "bea@example.com", "role": "member"},
            ])
            return
        if path == "/v1/channels":
            STATE.bump("channels")
            self._json(200, lists()[0])
            return
        if path == "/v1/directs":
            STATE.bump("directs")
            self._json(200, lists()[1])
            return
        if path == "/v1/rooms":
            STATE.bump("rooms")
            # An empty list, not a wrapped object: chatd reads this body as the array itself.
            # 404 would also do; an empty 200 keeps the publish on the path that stores unreads.
            self._json(200, [])
            return
        self._json(404, {"error": "not_found"})

    def do_POST(self):
        if not self._authorized():
            return
        if urlsplit(self.path).path == "/v1/conversations/%s/read" % DIRECT:
            # The read receipt chatd posts. The server notes it and has nothing to say back.
            self.rfile.read(int(self.headers.get("Content-Length") or 0))
            self.send_response(204)
            self.send_header("Connection", "close")
            self.end_headers()
            return
        self._json(404, {"error": "not_found"})

    do_PUT = do_DELETE = do_PATCH = do_POST

    def _live(self):
        # Stay in the handshake until the account's first publish can have been stored, so the
        # direct exists when the live messages come. ready goes out first; whatever the driver
        # queues follows it.
        deadline = time.time() + HANDSHAKE_WAIT
        while time.time() < deadline and not STATE.stop.is_set():
            channels, directs, rooms = STATE.counts()
            if channels >= 1 and directs >= 1 and rooms >= 1:
                break
            time.sleep(0.02)
        else:
            self._json(503, {"error": "the first list never arrived"})
            return
        time.sleep(APPLY_PAUSE)
        if STATE.stop.is_set():
            return
        key = self.headers.get("Sec-WebSocket-Key", "")
        if not key:
            self._json(400, {"error": "not a websocket"})
            return
        accept = base64.b64encode(hashlib.sha1((key + GUID).encode()).digest()).decode()
        self.send_response(101, "Switching Protocols")
        self.send_header("Upgrade", "websocket")
        self.send_header("Connection", "Upgrade")
        self.send_header("Sec-WebSocket-Accept", accept)
        self.end_headers()
        ready = json.dumps({
            "type": "ready",
            "seq": 1,
            "me": {"role": "member"},
            "online": [],
            "calls": [],
        }).encode()
        self.wfile.write(_frame(ready))
        self.wfile.flush()
        STATE.ready_sent.set()
        self._frames(self.connection)
        self.close_connection = True

    def _frames(self, sock):
        sock.settimeout(0.5)
        try:
            while not STATE.stop.is_set():
                # What the driver asked the server to say goes out first.
                for frame in STATE.unsaid():
                    sock.sendall(_frame(json.dumps(frame).encode()))
                try:
                    header = _exact(sock, 2)
                except socket.timeout:
                    continue
                if not header:
                    return
                opcode = header[0] & 0x0F
                length = header[1] & 0x7F
                if length == 126:
                    length = int.from_bytes(_exact(sock, 2), "big")
                elif length == 127:
                    length = int.from_bytes(_exact(sock, 8), "big")
                mask = _exact(sock, 4) if header[1] & 0x80 else b""
                payload = _exact(sock, length) if length else b""
                if payload is None:
                    return
                if mask:
                    payload = bytes(b ^ mask[i % 4] for i, b in enumerate(payload))
                if opcode == 0x8:
                    sock.sendall(_frame(payload, 0x8))
                    return
                if opcode == 0x9:
                    sock.sendall(_frame(payload, 0xA))
                    continue
                if opcode != 0x1:
                    continue
                try:
                    kind = json.loads(payload.decode()).get("type")
                except (UnicodeDecodeError, json.JSONDecodeError, AttributeError):
                    continue
                if kind == "ping":
                    sock.sendall(_frame(json.dumps({"type": "pong"}).encode()))
        except OSError:
            return


def _frame(payload, opcode=0x1):
    n = len(payload)
    if n < 126:
        head = bytes([0x80 | opcode, n])
    elif n < 65536:
        head = bytes([0x80 | opcode, 126]) + n.to_bytes(2, "big")
    else:
        head = bytes([0x80 | opcode, 127]) + n.to_bytes(8, "big")
    return head + payload


def _exact(sock, n):
    buf = b""
    while len(buf) < n:
        chunk = sock.recv(n - len(buf))
        if not chunk:
            return None
        buf += chunk
    return buf


def serve():
    """Listen on 127.0.0.1 and a free port. Returns (httpd, state)."""
    global STATE
    STATE = State()
    httpd = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    httpd.daemon_threads = True
    threading.Thread(target=httpd.serve_forever, name="tiny-fixture", daemon=True).start()
    return httpd, STATE


def stop(httpd, state):
    state.stop.set()
    httpd.shutdown()
    httpd.server_close()


def _unframe(held):
    """The first frame the server wrote, as (payload, what was read past it), or None while it
    is not all there yet."""
    if len(held) < 2:
        return None
    length, at = held[1] & 0x7F, 2
    if length == 126:
        if len(held) < 4:
            return None
        length, at = int.from_bytes(held[2:4], "big"), 4
    elif length == 127:
        if len(held) < 10:
            return None
        length, at = int.from_bytes(held[2:10], "big"), 10
    if len(held) < at + length:
        return None
    return held[at:at + length], held[at + length:]


def _self_test():
    import urllib.request

    httpd, state = serve()
    port = httpd.server_address[1]
    base = "http://127.0.0.1:%d" % port

    def get(path):
        req = urllib.request.Request(base + path, headers={"Authorization": "Bearer " + TOKEN})
        with urllib.request.urlopen(req) as res:
            return res.status, json.loads(res.read().decode())

    try:
        status, body = get("/v1/channels")
        assert status == 200 and body["channels"][0]["unread"] == 0, body
        assert "last_read" not in body["channels"][0]
        _, directs = get("/v1/directs")
        assert (directs["directs"][0]["id"], directs["directs"][0]["unread"]) == (DIRECT, 0), directs
        assert "last_read" not in directs["directs"][0]
        status, rooms = get("/v1/rooms")
        assert status == 200 and rooms == []
        # The read receipt chatd posts is taken, and nothing is said back.
        receipt = urllib.request.Request(
            base + "/v1/conversations/%s/read" % DIRECT,
            data=b'{"message_id": "x"}',
            headers={"Authorization": "Bearer " + TOKEN},
            method="POST",
        )
        with urllib.request.urlopen(receipt) as res:
            assert res.status == 204 and res.read() == b"", res.status
        # ready is withheld until the first list is done.
        sock = socket.create_connection(("127.0.0.1", port), 5)
        key = base64.b64encode(b"fixture-self-test!").decode()
        sock.sendall((
            "GET /v1/live HTTP/1.1\r\n"
            "Host: 127.0.0.1:%d\r\n"
            "Upgrade: websocket\r\n"
            "Connection: Upgrade\r\n"
            "Sec-WebSocket-Key: %s\r\n"
            "Sec-WebSocket-Version: 13\r\n"
            "Authorization: Bearer %s\r\n"
            "\r\n" % (port, key, TOKEN)
        ).encode())
        sock.settimeout(5)
        buffered = b""
        while b"\r\n\r\n" not in buffered:
            buffered += sock.recv(1)

        def take(held):
            """The next frame the server wrote: its payload, and what was read past it."""
            while True:
                found = _unframe(held)
                if found:
                    return found
                held += sock.recv(4096)

        head, held = buffered.split(b"\r\n\r\n", 1)
        assert head.startswith(b"HTTP/1.1 101 "), head
        payload, held = take(held)
        assert json.loads(payload.decode())["type"] == "ready", payload
        assert state.ready_sent.wait(5), "the driver is told once ready is on the wire"

        # The live messages come down the socket oldest first, each after the ready's own
        # sequence, and their ids sort the other way round from their time.
        frames = live_direct(state)
        assert [frame["message"]["id"] for frame in frames] == [FIRST, MIDDLE, LAST], frames
        assert [frame["seq"] for frame in frames] == [2, 3, 4], frames
        stamps = [frame["message"]["created_at"] for frame in frames]
        assert stamps == sorted(stamps) and min(stamps) > state.created, stamps
        assert MIDDLE < LAST < FIRST, "the ids sort the other way from their time"
        for frame in frames:
            state.say(frame)
        heard = []
        for _ in frames:
            payload, held = take(held)
            heard.append(json.loads(payload.decode())["message"]["id"])
        assert heard == [FIRST, MIDDLE, LAST], heard
        _, body = get("/v1/channels")
        assert body["channels"][0]["last_message"]["created_at"] == state.created
        _, directs = get("/v1/directs")
        assert directs["directs"][0]["unread"] == 0
        sock.close()
    finally:
        stop(httpd, state)
    print("fixture self-test passed")


if __name__ == "__main__":
    if "--self-test" in sys.argv:
        _self_test()
    else:
        print("run drive.py; this file is the server it starts", file=sys.stderr)
        sys.exit(2)
