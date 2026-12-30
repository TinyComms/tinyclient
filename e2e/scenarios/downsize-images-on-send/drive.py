#!/usr/bin/env python3
"""With downsize_images on, a large pasted picture is sent at 1600 px on its longest side.

Stands up a local Mattermost v4 fixture server, opens its channel in tinyclient
with ``downsize_images on`` in shell.prefs, puts a 2400x1200 picture on the
clipboard and pastes it into the composer. Enter sends it. The fixture sees
``POST /api/v4/files`` with a PNG whose header dimensions are 1600x800, and
``POST /api/v4/posts`` naming the uploaded file id.

On main without the setting the picture goes up at 2400x1200, so the dimension
step is red there.

Env from the lab: E2E_OUT, E2E_T0, E2E_APP_DIR, E2E_HELPER (macOS).
"""

import base64
import ctypes
from ctypes import wintypes
from email.parser import BytesParser
from email.policy import default as email_policy
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import struct
import tempfile
import threading
import time
import zlib

OUT = Path(os.environ["E2E_OUT"]).resolve()
APP = Path(os.environ["E2E_APP_DIR"]).resolve()
T0 = float(os.environ.get("E2E_T0") or time.time())
WINDOWS = sys.platform == "win32"
MACOS = sys.platform == "darwin"
# Written when the row opens or closes: how many controls it has, where "Aa" is and where the card is.
FORMATTING = re.compile(
    rb"mattermost composer: formatting (shown|hidden), (\d+) controls, "
    rb"toggle at ([0-9.]+),([0-9.]+),([0-9.]+),([0-9.]+) in the card at ([0-9.]+),([0-9.]+),([0-9.]+),([0-9.]+)"
)
MS = int(time.time() * 1000)


def solid_png(width, height, colour=(17, 34, 51)):
    """A valid RGB PNG of one colour, built with only the standard library."""
    def chunk(kind, data):
        return struct.pack("!I", len(data)) + kind + data + struct.pack("!I", zlib.crc32(kind + data) & 0xFFFFFFFF)
    row = b"\x00" + bytes(colour) * width
    header = struct.pack("!IIBBBBB", width, height, 8, 2, 0, 0, 0)
    return b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", header) + chunk(b"IDAT", zlib.compress(row * height, 9)) + chunk(b"IEND", b"")


def png_dimensions(data):
    """The width and height from a PNG's IHDR, or None when it is not one."""
    if len(data) < 24 or data[:8] != b"\x89PNG\r\n\x1a\n" or data[12:16] != b"IHDR":
        return None
    return struct.unpack("!II", data[16:24])


PNG = solid_png(2400, 1200)

if not MACOS:
    import pyautogui
    pyautogui.FAILSAFE = False


def step(words, ok):
    print(("[ok] " if ok else "[FAILED] ") + words, flush=True)
    with (OUT / "steps.jsonl").open("a", encoding="utf-8") as out:
        out.write(json.dumps({"t": round(time.time() - T0, 2), "step": words, "ok": bool(ok)}) + "\n")
    if not ok:
        raise RuntimeError(words)


def until(predicate, seconds=30):
    end = time.monotonic() + seconds
    while time.monotonic() < end:
        val = predicate()
        if val:
            return val
        time.sleep(0.1)
    return None


def stop(process):
    if process and process.poll() is None:
        process.terminate()
        try:
            process.wait(timeout=5)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait(timeout=5)


def helper(*args):
    path = OUT / "tiny-lab-helper.log"
    result = subprocess.run(
        ["open", "-W", "-n", "--stdout", str(path), "--stderr", str(path), "-a", os.environ["E2E_HELPER"], "--args", *args],
        capture_output=True, text=True, check=False,
    )
    output = path.read_text(encoding="utf-8", errors="replace") if path.exists() else result.stderr
    if result.returncode:
        raise RuntimeError("TinyLabHelper failed: " + output[-500:])
    return output


def window_origin_and_scale(pid):
    """Return (client_x, client_y, scale) in the coordinate space used by click()."""
    if MACOS:
        raw = helper("windows", "--pid", str(pid))
        info = json.loads(raw)
        win = info[0] if isinstance(info, list) else info
        return float(win["x"]), float(win["y"]), 1.0
    if WINDOWS:
        user32 = ctypes.WinDLL("user32", use_last_error=True)
        try:
            user32.SetProcessDpiAwarenessContext(ctypes.c_void_p(-4))
        except Exception:
            pass
        found = []

        @ctypes.WINFUNCTYPE(wintypes.BOOL, wintypes.HWND, wintypes.LPARAM)
        def enum_cb(hwnd, _):
            if not user32.IsWindowVisible(hwnd):
                return True
            owner = wintypes.DWORD()
            user32.GetWindowThreadProcessId(hwnd, ctypes.byref(owner))
            if owner.value == pid:
                rect = wintypes.RECT()
                if user32.GetClientRect(hwnd, ctypes.byref(rect)) and (rect.right - rect.left) > 200:
                    found.append(hwnd)
            return True

        user32.EnumWindows(enum_cb, 0)
        if not found:
            return None
        hwnd = found[0]
        user32.SetForegroundWindow(hwnd)
        pt = wintypes.POINT(0, 0)
        user32.ClientToScreen(hwnd, ctypes.byref(pt))
        try:
            dpi = user32.GetDpiForWindow(hwnd)
            scale = (dpi / 96.0) if dpi else 1.0
        except Exception:
            scale = 1.0
        return float(pt.x), float(pt.y), scale
    out = subprocess.run(["xdotool", "search", "--onlyvisible", "--pid", str(pid)], capture_output=True, text=True, check=False)
    wids = [w.strip() for w in out.stdout.splitlines() if w.strip()]
    if not wids:
        return None
    wid = wids[-1]
    subprocess.run(["xdotool", "windowactivate", "--sync", wid], capture_output=True, check=False)
    geom = subprocess.run(["xdotool", "getwindowgeometry", "--shell", wid], capture_output=True, text=True, check=False).stdout
    vals = dict(line.split("=", 1) for line in geom.splitlines() if "=" in line)
    if "X" not in vals or "Y" not in vals:
        return None
    return float(vals["X"]), float(vals["Y"]), 1.0


def owner_at(x, y):
    """The process whose window is on top at this point (Windows)."""
    user32 = ctypes.WinDLL("user32")
    user32.WindowFromPoint.argtypes, user32.WindowFromPoint.restype = [wintypes.POINT], wintypes.HWND
    owner = wintypes.DWORD()
    user32.GetWindowThreadProcessId(wintypes.HWND(user32.WindowFromPoint(wintypes.POINT(x, y))), ctypes.byref(owner))
    return owner.value


def click_at(pid, x, y):
    ix, iy = round(x), round(y)
    if WINDOWS and (owner := owner_at(ix, iy)) != pid:
        raise RuntimeError(f"process {owner} covers the app at {ix},{iy}: not clicking")
    if MACOS:
        helper("click", "--pid", str(pid), "--x", str(ix), "--y", str(iy))
    else:
        pyautogui.click(ix, iy)
    time.sleep(0.35)


def key(pid, mac_combo, *parts):
    if MACOS:
        helper("key", "--pid", str(pid), "--combo", mac_combo)
    elif len(parts) == 1:
        pyautogui.press(parts[0])
    else:
        pyautogui.hotkey(*parts)
    time.sleep(0.35)


def type_word(pid, text):
    if MACOS:
        subprocess.run(["pbcopy"], input=text, text=True, check=True)
        helper("key", "--pid", str(pid), "--combo", "cmd-v")
    else:
        pyautogui.write(text, interval=0.05)
    time.sleep(0.35)


def set_clipboard_image(path):
    if MACOS:
        script = f'set the clipboard to (read (POSIX file "{path}") as «class PNGf»)'
        subprocess.run(["osascript", "-e", script], check=True)
    elif WINDOWS:
        quoted = str(path).replace("'", "''")
        command = (
            "Add-Type -AssemblyName System.Windows.Forms; Add-Type -AssemblyName System.Drawing; "
            f"$img = [System.Drawing.Image]::FromFile('{quoted}'); "
            "[System.Windows.Forms.Clipboard]::SetImage($img); Start-Sleep -Milliseconds 200"
        )
        subprocess.run(["powershell", "-NoProfile", "-STA", "-Command", command], check=True)
    else:
        subprocess.run(["xclip", "-selection", "clipboard", "-t", "image/png", "-i", str(path)], check=True)


def formatting(data):
    """What the app last said of its formatting row: (open, controls, "Aa" bounds, card bounds)."""
    said = None
    for path in sorted((data / "logs").glob("tinyclient.log*")) if (data / "logs").exists() else []:
        for match in FORMATTING.finditer(path.read_bytes()):
            at = [float(part) for part in match.groups()[2:]]
            said = match.group(1) == b"shown", int(match.group(2)), at[:4], at[4:]
    return said


class Server(ThreadingHTTPServer):
    daemon_threads = True

    def __init__(self, address, handler):
        super().__init__(address, handler)
        self.posted = []
        self.uploads = []
        self.files = {}
        self.lock = threading.Lock()
        self.next_id = 1


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def send_json(self, body, status=200):
        blob = json.dumps(body).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(blob)))
        self.end_headers()
        self.wfile.write(blob)

    def send_bytes(self, blob, content_type):
        self.send_response(200)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(blob)))
        self.end_headers()
        self.wfile.write(blob)

    def do_GET(self):
        path = self.path.split("?")[0]
        if path == "/api/v4/users/me":
            self.send_json({"id": "u1", "username": "sam"})
        elif path == "/api/v4/users/me/teams":
            self.send_json([{"id": "t1", "title": "Field Team", "delete_at": 0}])
        elif path == "/api/v4/users/me/channels":
            self.send_json([{"id": "c1", "team_id": "t1", "type": "O", "name": "town-square",
                             "display_name": "Town Square", "delete_at": 0, "total_msg_count": 1,
                             "last_post_at": MS - 200_000}])
        elif path == "/api/v4/users/me/teams/t1/channels/members":
            self.send_json([{"channel_id": "c1", "msg_count": 1, "mention_count": 0, "notify_props": {}}])
        elif path == "/api/v4/channels/c1/posts":
            seed = {"id": "p0", "channel_id": "c1", "user_id": "u2", "message": "Ready for a picture",
                    "create_at": MS - 200_000, "delete_at": 0}
            self.send_json({"order": ["p0"], "posts": {"p0": seed}})
        elif path.startswith("/api/v4/files/"):
            fid = path.rsplit("/", 1)[-1]
            with self.server.lock:
                found = self.server.files.get(fid)
            if found and self.headers.get("Authorization") == "Bearer tok":
                self.send_bytes(found["data"], found["mime_type"])
            else:
                self.send_json({"id": "not_found", "message": "Not found."}, 404)
        elif path in ("/api/v4/websocket", "/websocket"):
            accept = base64.b64encode(
                hashlib.sha1((self.headers.get("Sec-WebSocket-Key", "") + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11").encode()).digest()
            ).decode()
            self.send_response(101)
            self.send_header("Upgrade", "websocket")
            self.send_header("Connection", "Upgrade")
            self.send_header("Sec-WebSocket-Accept", accept)
            self.end_headers()
            while True:
                try:
                    if not self.rfile.read(1):
                        break
                except OSError:
                    break
        else:
            self.send_json({"id": "not_found", "message": "Not found."}, 404)

    def do_POST(self):
        path = self.path.split("?")[0]
        length = int(self.headers.get("Content-Length", "0"))
        raw = self.rfile.read(length) if length else b"{}"
        if path == "/api/v4/files":
            message = BytesParser(policy=email_policy).parsebytes(
                b"Content-Type: " + self.headers.get("Content-Type", "").encode() + b"\r\nMIME-Version: 1.0\r\n\r\n" + raw
            )
            channel_id = ""
            upload = None
            for part in message.iter_parts():
                name = part.get_param("name", header="content-disposition")
                if name == "channel_id":
                    channel_id = (part.get_payload(decode=True) or b"").decode("utf-8", "replace")
                elif name == "files":
                    upload = (part.get_filename() or "file", part.get_payload(decode=True) or b"")
            if upload is None or self.headers.get("Authorization") != "Bearer tok":
                self.send_json({"id": "api.file.upload.app_error", "message": "refused"}, 400)
                return
            filename, data = upload
            with self.server.lock:
                fid = f"fupload{len(self.server.files) + 1}"
                info = {
                    "id": fid, "user_id": "u1", "channel_id": channel_id,
                    "create_at": MS, "update_at": MS, "delete_at": 0,
                    "name": filename, "extension": "png", "size": len(data),
                    "mime_type": "image/png", "width": 1, "height": 1, "has_preview_image": False,
                }
                self.server.files[fid] = {"info": info, "data": data, "mime_type": "image/png"}
                self.server.uploads.append({"filename": filename, "data": data, "channel_id": channel_id, "info": info})
            self.send_json({"file_infos": [info]}, status=201)
            return
        try:
            body = json.loads(raw.decode("utf-8", "replace") or "{}")
        except ValueError:
            body = {}
        if path == "/api/v4/users/ids":
            self.send_json([{"id": "u2", "username": "mara"}])
        elif path == "/api/v4/posts":
            file_ids = body.get("file_ids") or []
            with self.server.lock:
                files = [self.server.files[fid]["info"] for fid in file_ids if fid in self.server.files]
                pid = f"sent{self.server.next_id}"
                self.server.next_id += 1
                msg = body.get("message", "")
                self.server.posted.append(body)
            self.send_json({
                "id": pid,
                "channel_id": body.get("channel_id", "c1"),
                "user_id": "u1",
                "root_id": body.get("root_id", ""),
                "pending_post_id": body.get("pending_post_id", ""),
                "message": msg,
                "create_at": MS,
                "delete_at": 0,
                "metadata": {"files": files},
            }, status=201)
        else:
            self.send_json({"id": "not_found", "message": "Not found."}, 404)


def main():
    OUT.mkdir(parents=True, exist_ok=True)
    (OUT / "steps.jsonl").write_text("", encoding="utf-8")
    server = Server(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    port = server.server_address[1]
    folder = APP / "Contents" / "MacOS" if APP.suffix == ".app" else APP
    suffix = ".exe" if WINDOWS else ""
    chatd, tinyclient = (folder / (name + suffix) for name in ("chatd", "tinyclient"))
    hidden = 0x08000000 if WINDOWS else 0
    mod = "command" if MACOS else "ctrl"
    picture = OUT / "pasted.png"
    picture.write_bytes(PNG)

    try:
        with tempfile.TemporaryDirectory(prefix="mm-attach-") as data_str:
            data = Path(data_str)
            env = {k: v for k, v in os.environ.items() if not k.startswith("TINYCLIENT_SESSION_")}
            env.update(
                TINYCLIENT_DIR=str(data),
                TINYCLIENT_LOG_LEVEL="info",
                TINYCLIENT_SESSION_MATTERMOST=json.dumps({
                    "url": f"http://127.0.0.1:{port}",
                    "token": "tok",
                    "user_id": "u1",
                }),
            )

            def answers():
                result = subprocess.run([str(tinyclient), "--text"], cwd=data, env=env, capture_output=True,
                                        timeout=10, creationflags=hidden)
                return result.returncode == 0 and bool(result.stdout.strip())

            with (OUT / "app.log").open("wb") as log:
                daemon = subprocess.Popen([str(chatd)], cwd=data, env=env, stdout=log, stderr=log,
                                          stdin=subprocess.DEVNULL, creationflags=hidden)
                window = None
                try:
                    step("chatd answers against the local Mattermost fixture", bool(until(answers, seconds=30)))
                    (data / "shell.prefs").write_text(
                        "frame\t80\t60\t1200\t760\n"
                        "downsize_images\ton\n"
                        f"open\tmattermost\t127.0.0.1_{port}-u1\tc1\tTown Square\n",
                        encoding="utf-8",
                    )
                    window = subprocess.Popen([str(tinyclient), "--size", "1200x760"], cwd=data, env=env,
                                              stdout=log, stderr=log, stdin=subprocess.DEVNULL)
                    (OUT / "app.pid").write_text(str(window.pid), encoding="utf-8")

                    found = until(lambda: formatting(data), seconds=45)
                    step("the Mattermost conversation is open with a composer", found is not None)
                    origin = until(lambda: window_origin_and_scale(window.pid), seconds=15)
                    step("the app window is located on screen", origin is not None)
                    ox, oy, scale = origin
                    _, _, (_, aa_y, _, aa_h), (card_x, _, card_w, _) = found

                    input_x = ox + (card_x + card_w * 0.5) * scale
                    input_y = oy + (aa_y + aa_h / 2) * scale
                    click_at(window.pid, input_x, input_y)
                    type_word(window.pid, "look at this")

                    set_clipboard_image(picture)
                    key(window.pid, "cmd-v", mod, "v")

                    def staged():
                        outbox = data / "outbox"
                        return [path for path in outbox.glob("*.png")] if outbox.is_dir() else []

                    staged_picture = until(staged, seconds=15)
                    step("a pasted picture is staged in the Mattermost composer", bool(staged_picture))

                    key(window.pid, "return", "enter")
                    uploaded = until(lambda: next(iter(server.uploads), None), seconds=15)
                    step(
                        "the 2400x1200 picture goes up to Mattermost /files scaled down to 1600x800",
                        uploaded is not None and uploaded["channel_id"] == "c1" and png_dimensions(uploaded["data"]) == (1600, 800)
                        and uploaded["data"] != PNG and uploaded["filename"].lower().startswith("pasted image"),
                    )
                    posted = until(lambda: next(iter(server.posted), None), seconds=15)
                    step(
                        "one Mattermost post carries the text and the uploaded file id",
                        posted is not None and posted.get("message") == "look at this"
                        and posted.get("file_ids") == ["fupload1"],
                    )
                    step("the window stays open", window.poll() is None)
                    time.sleep(1.5)
                finally:
                    stop(window)
                    stop(daemon)
    finally:
        server.shutdown()


if __name__ == "__main__":
    try:
        main()
    except (RuntimeError, OSError, subprocess.SubprocessError) as error:
        print(error, file=sys.stderr)
        sys.exit(1)
