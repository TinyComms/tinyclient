"""A loopback Discord with one server, whose event list is rate limited after the first answer."""
import base64
import hashlib
import json
import struct
import time
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from threading import Lock, Thread
from urllib.parse import urlsplit

TOKEN = 'MTAwMA.events.fixture'
RETRY_AFTER = 9.8
# Ids carry their time, and the Inbox lists what is recent.
NOW = int((time.time() - 1420070400) * 1000) << 22
EVENTS = '/guilds/4000/scheduled-events'
HISTORY = {'4101': 'The harbor is quiet', '4102': 'The lantern is lit', '5101': 'The market is open'}
FRIEND = {'id': '1001', 'username': 'wave-chat', 'global_name': 'Wave Chat'}


def guild(guild_id, name, channels):
    return {
        'id': guild_id, 'data_mode': 'full', 'member_count': 2, 'joined_at': '2026-01-01T00:00:00+00:00',
        'properties': {'id': guild_id, 'name': name, 'owner_id': '1001', 'features': []},
        'roles': [{'id': guild_id, 'name': '@everyone', 'permissions': '309274414656', 'position': 0}],
        'channels': [{'id': channel, 'type': 0, 'name': name, 'position': position, 'last_message_id': str(NOW + int(channel))}
                     for position, (channel, name) in enumerate(channels.items())],
        'threads': [], 'emojis': [], 'stickers': [], 'stage_instances': [], 'guild_scheduled_events': [],
    }


READY = {
    'session_id': 'events-gateway',
    'user': {'id': '1000', 'username': 'wave-account', 'global_name': 'Wave Account', 'verified': True},
    'private_channels': [{'id': '3001', 'type': 1, 'recipients': [FRIEND], 'last_message_id': str(NOW)}],
    'guilds': [guild('4000', 'Wave Server', {'4101': 'harbor', '4102': 'lantern'}),
               guild('5000', 'Busy Server', {'5101': 'market'})],
    'merged_members': [[{'user_id': '1000', 'roles': []}] for _ in range(2)],
}


def message(number, channel, text):
    return {'id': str(number), 'channel_id': channel, 'type': 0, 'content': text, 'author': FRIEND,
            'timestamp': time.strftime('%Y-%m-%dT%H:%M:%S+00:00', time.gmtime()), 'attachments': [], 'embeds': [], 'mentions': []}


class DiscordFixture(ThreadingHTTPServer):
    daemon_threads = True

    def __init__(self):
        self.asked = 0
        self.sockets = []
        super().__init__(('127.0.0.1', 0), Handler)

    def busy_message(self, number):
        """One more message in the server that is not on screen."""
        body = dict(message(NOW + 10000 + number, '5101', f'Market message {number}'), guild_id='5000')
        for socket in list(self.sockets):
            socket.dispatch('MESSAGE_CREATE', body)


class Handler(BaseHTTPRequestHandler):
    protocol_version = 'HTTP/1.1'

    def reply(self, status, body=None):
        data = json.dumps(body).encode() if body is not None else b''
        self.send_response(status)
        self.send_header('Content-Type', 'application/json')
        self.send_header('Content-Length', str(len(data)))
        self.send_header('Connection', 'close')
        self.end_headers()
        self.wfile.write(data)
        self.close_connection = True

    def do_GET(self):
        path = urlsplit(self.path).path
        if self.headers.get('Upgrade', '').lower() == 'websocket':
            self.gateway()
        elif path == EVENTS:
            self.server.asked += 1
            if self.server.asked == 1:
                self.reply(200, [])
            else:
                self.reply(429, {'message': 'You are being rate limited.', 'retry_after': RETRY_AFTER, 'global': False})
        elif path.startswith('/users/@me/settings-proto/'):
            self.reply(200, {'settings': ''})
        elif path == '/channels/3001/messages':
            self.reply(200, [])
        elif path.startswith('/channels/') and path.split('/')[2] in HISTORY and path.endswith('/messages'):
            channel = path.split('/')[2]
            self.reply(200, [message(NOW + int(channel), channel, HISTORY[channel])])
        else:
            self.reply(404, {'message': 'Fixture route not found'})

    def do_POST(self):
        self.rfile.read(int(self.headers.get('Content-Length', '0')))
        self.reply(200, {'token': None})

    def send_frame(self, opcode, data):
        if len(data) < 126:
            header = bytes((0x80 | opcode, len(data)))
        else:
            header = struct.pack('!BBH', 0x80 | opcode, 126, len(data))
        self.wfile.write(header + data)

    def read_frame(self):
        header = self.rfile.read(2)
        if len(header) != 2:
            return 8, b''
        opcode, length = header[0] & 0x0f, header[1] & 0x7f
        if length in (126, 127):
            length = int.from_bytes(self.rfile.read(2 if length == 126 else 8), 'big')
        mask = self.rfile.read(4)
        payload = self.rfile.read(length)
        return opcode, bytes(value ^ mask[index % 4] for index, value in enumerate(payload))

    def gateway(self):
        key = self.headers['Sec-WebSocket-Key'] + '258EAFA5-E914-47DA-95CA-C5AB0DC85B11'
        accept = base64.b64encode(hashlib.sha1(key.encode()).digest()).decode()
        self.send_response(101)
        self.send_header('Upgrade', 'websocket')
        self.send_header('Connection', 'Upgrade')
        self.send_header('Sec-WebSocket-Accept', accept)
        self.end_headers()
        self.close_connection = True

        writing, seq = Lock(), 0

        def send(data):
            with writing:
                self.send_frame(1, json.dumps(data).encode())

        def dispatch(kind, body):
            nonlocal seq
            seq += 1
            send({'op': 0, 't': kind, 's': seq, 'd': body})

        self.dispatch = dispatch
        try:
            send({'op': 10, 'd': {'heartbeat_interval': 30000}})
            while True:
                opcode, payload = self.read_frame()
                if opcode == 8:
                    return
                if opcode == 9:
                    self.send_frame(10, payload)
                if opcode != 1:
                    continue
                event = json.loads(payload)
                if event['op'] == 1:
                    send({'op': 11, 'd': None})
                if event['op'] == 2:
                    dispatch('READY', READY)
                    dispatch('READY_SUPPLEMENTAL', {})
                    self.server.sockets.append(self)
        except (OSError, ValueError):
            return
        finally:
            if self in self.server.sockets:
                self.server.sockets.remove(self)


@contextmanager
def discord_fixture():
    with DiscordFixture() as server:
        thread = Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            yield server
        finally:
            server.shutdown()
            thread.join()
