"""Loopback Teams for the channel admin scenario. Every identity here is invented.

It stands where Microsoft's services stand for chatd's Teams adapter (crates/chatd/src/adapters/teams.rs):
the token service, authz, trouter's socket, the registrar, the teams list, the chat service and the
middle tier. The answers have the shape of the hand-written payloads in crates/chatd/tests/fixtures/teams/,
which tests/teams.rs replays the same way. Nothing here reaches Microsoft.

Three teams are listed. Locked says its members may not delete channels
(`memberSettings.allowDeleteChannels`); Platform's listing says nothing against it, which the
adapter reads as allowed. Retired is archived, so its channel Notes may not be renamed. Neither lets General be deleted. Ben mentioned me in Deploys and in
Plans, so each carries a mention and stands in the window's Inbox, where the rename and the
delete are on camera. One unread group chat gives the Inbox one more row.

    with teams_fixture() as fixture:
        fixture["env"]     the variables that point chatd here
        fixture["asked"]   what it was asked, (method, path, body), oldest first
        fixture["refuse"]  call it with a channel id: Teams then answers that channel's delete with a 403
"""

import base64
from contextlib import contextmanager
from datetime import datetime, timezone
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from threading import Lock, Thread
import time
from urllib.parse import unquote, urlsplit

TENANT = "11111111-1111-4111-8111-111111111111"
ME_ID = "00000000-0000-4000-8000-0000000000aa"
BEN_ID = "00000000-0000-4000-8000-0000000000b2"
ME = "8:orgid:" + ME_ID
BEN = "8:orgid:" + BEN_ID
# On Teams a team's own thread is the id of its General channel.
PLATFORM = "19:platform0general@thread.tacv2"
DEPLOYS = "19:platform0deploys@thread.tacv2"
LOCKED = "19:locked0general@thread.tacv2"
PLANS = "19:locked0plans@thread.tacv2"
RETIRED = "19:retired0general@thread.tacv2"
NOTES = "19:retired0notes@thread.tacv2"
CHAT = "19:lab0crew@thread.v2"
# Teams' Activity stream, where its notifications arrive.
ACTIVITY = "48:notifications"
# What the sign-in helper prints for one tenant. The client id is Teams' own desktop client.
SESSION = json.dumps({
    "client_id": "1fec8e78-bce4-4aaf-ab1b-5451cc387264", "user_agent": "Tiny Teams Lab",
    "oid": ME_ID, "name": "Lab Organizer", "upn": "organizer@example.test",
    "tenants": [{"id": TENANT, "name": "Lab Teams", "refresh_token": "rt-lab"}],
})


def asked(fixture, method, ending):
    """What the loopback was asked, oldest first: the entries of this method whose path ends as given."""
    return [entry for entry in fixture["asked"] if entry[0] == method and entry[1].endswith(ending)]


def iso(ms):
    return datetime.fromtimestamp(ms / 1000, tz=timezone.utc).isoformat()


@contextmanager
def teams_fixture():
    lock = Lock()
    asked = []
    titles = {PLATFORM: "General", DEPLOYS: "Deploys", LOCKED: "General", PLANS: "Plans", RETIRED: "General", NOTES: "Notes"}
    # Each team's channels in Teams' order (General first). A channel made while the run is on is Platform's.
    channels = {PLATFORM: [PLATFORM, DEPLOYS], LOCKED: [LOCKED, PLANS], RETIRED: [RETIRED, NOTES]}
    # Channels deleted, and the ones Teams refuses to delete.
    gone, refused = [], []
    said = int(time.time() * 1000) - 5 * 60_000
    base = ""

    def last_message(number, content):
        """A list entry's `lastMessage`, as the fixture in tests/teams.rs carries it."""
        return {
            "messageType": "RichText/Html", "content": content, "imDisplayName": "Ben Okafor", "id": str(number),
            "type": "Message", "composeTime": iso(number), "originalArrivalTime": iso(number), "from": BEN,
        }

    def page_message():
        """The chat's one message as the chat service sends it, in the long form tests/teams.rs writes."""
        return {
            "id": str(said), "type": "Message", "messagetype": "RichText/Html", "contenttype": "text",
            "content": "<p>Can you look at the deploy?</p>", "conversationid": CHAT,
            "conversationLink": "%s/chat/v1/users/ME/conversations/%s" % (base, CHAT),
            "from": "%s/chat/v1/users/ME/contacts/%s" % (base, BEN), "imdisplayname": "Ben Okafor",
            "composetime": iso(said), "originalarrivaltime": iso(said), "properties": {},
        }

    def mentions():
        """The Activity stream at connect: Ben mentioned me in both channels, so each carries a
        mention and stands in the window's Inbox, where a rename and a delete show on camera."""
        return [{
            "id": str(said - at * 60_000), "type": "Message", "messagetype": "Text", "contenttype": "text",
            "content": "Ben Okafor mentioned you", "conversationid": ACTIVITY,
            "properties": {"activity": json.dumps({
                "activityType": "mention", "sourceThreadId": channel, "sourceMessageId": str(said - at * 60_000 - 1_000),
                "sourceUserId": BEN, "sourceUserImDisplayName": "Ben Okafor", "messagePreview": "@Lab Organizer",
            })},
        } for at, channel in enumerate((DEPLOYS, PLANS))]

    def listing():
        def team(team_id, name, settings):
            return {
                "id": team_id, "displayName": name, "isFavorite": True, "isDeleted": False, "isArchived": False,
                "tenantId": TENANT, "channels": [channel(entry, team_id, at) for at, entry in enumerate(channels[team_id])],
                **settings,
            }

        def channel(cid, team_id, at):
            return {
                "id": cid, "displayName": titles[cid], "parentTeamId": team_id, "isGeneral": cid == team_id,
                "isFavorite": True, "isMember": True, "isDeleted": cid in gone, "isArchived": False, "channelType": 0,
                "isMessageRead": True,
                "lastMessage": last_message(said - (at + 1) * 60_000, "<p>Latest in %s</p>" % titles[cid]),
            }

        return {
            "teams": [
                team(PLATFORM, "Platform", {}),
                team(LOCKED, "Locked", {"memberSettings": {"allowDeleteChannels": False}}),
                team(RETIRED, "Retired", {"isArchived": True}),
            ],
            "chats": [{
                "id": CHAT, "title": "Launch crew", "isOneOnOne": False, "isRead": False, "chatType": "chat",
                "members": [{"mri": ME, "objectId": ME_ID, "role": "Admin"}, {"mri": BEN, "objectId": BEN_ID, "role": "Admin"}],
                "lastMessage": last_message(said, "<p>Can you look at the deploy?</p>"),
            }],
        }

    class Handler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, *_):
            pass

        def handle(self):
            try:
                super().handle()
            except (BrokenPipeError, ConnectionResetError, ConnectionAbortedError):
                # chatd was stopped with a connection still open.
                pass

        def respond(self, body, status=200, kind="application/json"):
            data = body if isinstance(body, bytes) else json.dumps(body).encode()
            self.send_response(status)
            self.send_header("Content-Type", kind)
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

        def missing(self):
            self.respond({"errorCode": 404, "message": "not here"}, 404)

        # Trouter's socket.io 0.9 socket (push.rs). The upgrade, then `1::` says the session is up,
        # which chatd answers by registering. What chatd sends is read until it closes: a heartbeat
        # (`2::`) gets one back, and an event id that asks to be acknowledged (`5:<id>+::`) gets `6:<id>::`.
        def socket_io(self):
            key = self.headers["Sec-WebSocket-Key"]
            digest = hashlib.sha1((key + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11").encode()).digest()
            self.send_response(101)
            self.send_header("Upgrade", "websocket")
            self.send_header("Connection", "Upgrade")
            self.send_header("Sec-WebSocket-Accept", base64.b64encode(digest).decode())
            self.end_headers()
            self.close_connection = True
            self.send_frame("1::")
            while True:
                text = self.read_frame()
                if text is None:
                    return
                parts = text.split(":", 2)
                if parts[0] == "2":
                    self.send_frame("2::")
                elif parts[0] == "5" and parts[1].endswith("+"):
                    self.send_frame("6:%s::" % parts[1][:-1])

        def send_frame(self, data, opcode=0x1):
            """One unmasked frame, as a server sends them. Short: its payload fits in one length byte."""
            payload = data.encode() if isinstance(data, str) else data
            self.wfile.write(bytes([0x80 | opcode, len(payload)]) + payload)

        def read_frame(self):
            """The next frame chatd sent, as text. None once the socket is closed. "" for one that was
            answered here (a ping). A client's frames are masked, as RFC 6455 asks."""
            def exactly(count):
                data = b""
                while len(data) < count:
                    piece = self.rfile.read(count - len(data))
                    if not piece:
                        return None
                    data += piece
                return data

            head = exactly(2)
            if head is None:
                return None
            opcode, size = head[0] & 0x0F, head[1] & 0x7F
            # A payload of 126 bytes or more sends its length in the two or eight bytes that follow.
            wide = {126: 2, 127: 8}.get(size)
            extra = exactly(wide) if wide else b""
            key = exactly(4) if head[1] & 0x80 else b"\0\0\0\0"
            payload = exactly(int.from_bytes(extra, "big")) if wide else exactly(size)
            if extra is None or key is None or payload is None:
                return None
            data = bytes(byte ^ key[at % 4] for at, byte in enumerate(payload))
            if opcode == 0x8:
                self.send_frame(data[:2], 0x8)
                return None
            if opcode == 0x9:
                self.send_frame(data, 0xA)
                return ""
            return data.decode("utf-8", "replace")

        # The chat service. `rest` is what follows its address.
        def chat_service(self, method, rest, query, body):
            threads, chats = "/v1/threads/", "/v1/users/ME/conversations/"
            if method == "PUT" and rest.startswith(threads) and rest.endswith("/properties"):
                if query == "name=topic":
                    with lock:
                        titles[rest[len(threads):-len("/properties")]] = json.loads(body)["topic"]
                return self.respond({})
            if method == "GET" and rest.startswith(threads):
                return self.respond({"id": rest[len(threads):], "properties": {}, "members": []})
            if method == "GET" and rest.startswith(chats) and rest.endswith("/messages"):
                asked_for = rest[len(chats):-len("/messages")]
                messages = [page_message()] if asked_for == CHAT else mentions() if asked_for == ACTIVITY else []
                return self.respond({"messages": messages, "_metadata": {}})
            return self.missing()

        # The middle tier. `rest` is what follows its address.
        def middle_tier(self, method, rest, body):
            made = "/beta/teams/"
            if method == "DELETE" and rest.startswith(made) and "/channels/" in rest:
                target = rest.split("/channels/", 1)[1]
                with lock:
                    if target in refused:
                        return self.respond({"errorCode": 403, "message": "policy forbids deleting this channel"}, 403)
                    gone.append(target)
                return self.respond({})
            if method == "POST" and rest.startswith(made) and rest.endswith("/channels"):
                with lock:
                    cid = "19:lab0new%d@thread.tacv2" % (len(channels[PLATFORM]) - 1)
                    titles[cid] = json.loads(body)["displayName"]
                    channels[PLATFORM].append(cid)
                    return self.respond({"id": cid, "displayName": titles[cid]}, 201)
            if method == "GET" and rest == "/beta/users/blocklist":
                return self.respond({"blockedUsers": []})
            return self.missing()

        def handle_request(self):
            if (self.headers.get("Upgrade") or "").lower() == "websocket":
                return self.socket_io()
            path = unquote(urlsplit(self.path).path)
            query = urlsplit(self.path).query
            body = self.rfile.read(int(self.headers.get("Content-Length") or 0)).decode("utf-8", "replace")
            with lock:
                asked.append((self.command, path + ("?" + query if query else ""), body))
            if path.endswith("/oauth2/v2.0/token"):
                # No next refresh token: the one presented stays the session's.
                return self.respond({"token_type": "Bearer", "expires_in": 3599, "access_token": "lab-access-token"})
            if path == "/api/authsvc/v1.0/authz":
                # Nothing checks a signature: the adapter only reads its own id from this claim.
                claims = base64.urlsafe_b64encode(json.dumps({"skypeid": ME[2:], "exp": 1900000000}).encode()).decode().rstrip("=")
                return self.respond({
                    "tokens": {"skypeToken": "e30.%s.c2ln" % claims, "expiresIn": 86400},
                    "regionGtms": {
                        "chatService": base + "/chat",
                        "middleTier": base + "/api/mt/emea",
                        "unifiedPresence": base + "/presence",
                    },
                })
            if path == "/v4/a":
                return self.respond({
                    "socketio": base + "/",
                    "surl": base + "/v4/f/abc123/",
                    "connectparams": {"sr": "abc123", "issuer": "prod-2", "sp": "connect"},
                })
            if path == "/socket.io/1/":
                return self.respond(b"lab-42:180:180:websocket,xhr-polling", kind="text/plain")
            if path == "/api/csa/api/v1/teams/users/me":
                with lock:
                    return self.respond(listing())
            if path == "/registrar/prod/V2/registrations":
                return self.respond({}, 202)
            if path.startswith("/chat/"):
                return self.chat_service(self.command, path[len("/chat"):], query, body)
            if path.startswith("/api/mt/emea"):
                return self.middle_tier(self.command, path[len("/api/mt/emea"):], body)
            if path.startswith("/presence/"):
                return self.respond({})
            return self.missing()

        do_GET = do_POST = do_PUT = do_DELETE = handle_request

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    base = "http://127.0.0.1:%d" % server.server_port
    thread = Thread(target=server.serve_forever, daemon=True)
    thread.start()

    def refuse(channel):
        with lock:
            refused.append(channel)

    try:
        yield {
            "env": {
                "TINYCLIENT_SESSION_TEAMS": SESSION, "TINYCLIENT_TEAMS_LOGIN": base, "TINYCLIENT_TEAMS_API": base,
                "TINYCLIENT_TEAMS_GRAPH": base + "/graph", "TINYCLIENT_TEAMS_TROUTER": base,
                "TINYCLIENT_MEDIA_HOSTS": "127.0.0.1",
            },
            "asked": asked,
            "refuse": refuse,
        }
    finally:
        server.shutdown()
        server.server_close()
        thread.join()
