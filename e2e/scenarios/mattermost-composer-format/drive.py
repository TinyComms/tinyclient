#!/usr/bin/env python3
"""Mattermost composer formatting toolbar and shortcuts format selected text.

Stands up a local Mattermost v4 fixture server, opens its channel in tinyclient,
opens the composer's formatting row with "Aa", then:
1. Types ``alpha``, selects all, clicks the Bold toolbar button, and sends -> asserts ``**alpha**``.
2. Types ``beta``, selects all, presses the Italic shortcut (Ctrl/Cmd+I), and sends -> asserts ``*beta*``.
3. Types ``gamma``, selects all, presses the unsupported Underline shortcut (Ctrl/Cmd+U), and sends -> asserts plain ``gamma``.

On main without Mattermost formatting, no formatting toolbar renders and neither the toolbar
nor Ctrl/Cmd+I formats the text.

Env from the lab: E2E_OUT, E2E_T0, E2E_APP_DIR, E2E_HELPER (macOS).
"""

import base64
import ctypes
from ctypes import wintypes
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import threading
import time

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
        time.sleep(0.2)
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
            # Ensure physical pixel coordinates match pyautogui on HiDPI displays.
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
    # Linux (X11 / Xvfb)
    out = subprocess.run(
        ["xdotool", "search", "--onlyvisible", "--pid", str(pid)],
        capture_output=True, text=True, check=False,
    )
    wids = [w.strip() for w in out.stdout.splitlines() if w.strip()]
    if not wids:
        return None
    wid = wids[-1]
    subprocess.run(["xdotool", "windowactivate", "--sync", wid], capture_output=True, check=False)
    geom = subprocess.run(
        ["xdotool", "getwindowgeometry", "--shell", wid],
        capture_output=True, text=True, check=False,
    ).stdout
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
    # Whatever covers the app would take the click, and it may be a system prompt.
    if WINDOWS and (owner := owner_at(ix, iy)) != pid:
        raise RuntimeError(f"process {owner} covers the app at {ix},{iy}: not clicking")
    if MACOS:
        helper("click", "--pid", str(pid), "--x", str(ix), "--y", str(iy))
    else:
        pyautogui.click(ix, iy)
    time.sleep(0.35)


def hotkey(pid, mac_combo, *parts):
    if MACOS:
        helper("key", "--pid", str(pid), "--combo", mac_combo)
    elif len(parts) == 1:
        pyautogui.press(parts[0])
    else:
        pyautogui.hotkey(*parts)
    time.sleep(0.35)


def formatting(data):
    """What the app last said of its formatting row: (open, controls, "Aa" bounds, card bounds)."""
    said = None
    for path in sorted((data / "logs").glob("tinyclient.log*")) if (data / "logs").exists() else []:
        for match in FORMATTING.finditer(path.read_bytes()):
            at = [float(part) for part in match.groups()[2:]]
            said = match.group(1) == b"shown", int(match.group(2)), at[:4], at[4:]
    return said


def toggle_formatting(pid, data, origin):
    """Click "Aa" and return what the app says once the row has changed."""
    before, _, (x, y, w, h), _ = formatting(data)
    left, top, scale = origin
    click_at(pid, left + (x + w / 2) * scale, top + (y + h / 2) * scale)
    return until(lambda: (now := formatting(data)) and now[0] != before and now, seconds=10)


def type_word(pid, text):
    if MACOS:
        for ch in text:
            helper("key", "--pid", str(pid), "--combo", ch)
            time.sleep(0.05)
    else:
        pyautogui.write(text, interval=0.05)
    time.sleep(0.35)


class Server(ThreadingHTTPServer):
    daemon_threads = True

    def __init__(self, address, handler):
        super().__init__(address, handler)
        self.posted = []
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
            seed = {"id": "p0", "channel_id": "c1", "user_id": "u2", "message": "Ready for formatting",
                    "create_at": MS - 200_000, "delete_at": 0}
            self.send_json({"order": ["p0"], "posts": {"p0": seed}})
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
        body = json.loads(raw.decode("utf-8", "replace") or "{}")
        if path == "/api/v4/users/ids":
            self.send_json([{"id": "u2", "username": "mara"}])
        elif path == "/api/v4/posts":
            with self.server.lock:
                pid = f"sent{self.server.next_id}"
                self.server.next_id += 1
                msg = body.get("message", "")
                self.server.posted.append(msg)
            self.send_json({
                "id": pid,
                "channel_id": body.get("channel_id", "c1"),
                "user_id": "u1",
                "root_id": body.get("root_id", ""),
                "pending_post_id": body.get("pending_post_id", ""),
                "message": msg,
                "create_at": int(time.time() * 1000),
                "delete_at": 0,
                "metadata": {},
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

    try:
        with tempfile.TemporaryDirectory(prefix="mm-format-") as data_str:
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

            def wait_post(index):
                def ready():
                    with server.lock:
                        return server.posted[index] if len(server.posted) > index else None
                return until(ready, seconds=15)

            with (OUT / "app.log").open("wb") as log:
                daemon = subprocess.Popen([str(chatd)], cwd=data, env=env, stdout=log, stderr=log,
                                          stdin=subprocess.DEVNULL, creationflags=hidden)
                window = None
                try:
                    step("chatd answers against the local Mattermost fixture", bool(until(answers, seconds=30)))
                    (data / "shell.prefs").write_text(
                        "frame\t80\t60\t1200\t760\n"
                        f"open\tmattermost\t127.0.0.1_{port}-u1\tc1\tTown Square\n",
                        encoding="utf-8",
                    )
                    window = subprocess.Popen([str(tinyclient), "--size", "1200x760"], cwd=data, env=env,
                                              stdout=log, stderr=log, stdin=subprocess.DEVNULL)
                    (OUT / "app.pid").write_text(str(window.pid), encoding="utf-8")

                    found = until(lambda: formatting(data), seconds=45)
                    step("the Mattermost composer has \"Aa\" and starts with its formatting row closed",
                         found is not None and not found[0])

                    origin = until(lambda: window_origin_and_scale(window.pid), seconds=15)
                    step("the app window is located on screen", origin is not None)
                    ox, oy, scale = origin
                    found = toggle_formatting(window.pid, data, origin)
                    step("\"Aa\" opens the 9-control formatting row", bool(found) and found[1] == 9)
                    _, _, (_, aa_y, _, aa_h), (card_x, _, card_w, _) = found

                    # The words share "Aa"'s row. Bold is the first button of the row above it:
                    # 1 border + 7 pad + half of 28 from the card's left, and its middle is 40 over
                    # the middle of "Aa" (half of 28, 7 pad, 1 line, 4 pad, half of 28).
                    input_x = ox + (card_x + card_w * 0.5) * scale
                    input_y = oy + (aa_y + aa_h / 2) * scale
                    bold_x = ox + (card_x + 22.0) * scale
                    bold_y = input_y - 40.0 * scale

                    # 1. Select text and format with the Bold toolbar button.
                    click_at(window.pid, input_x, input_y)
                    type_word(window.pid, "alpha")
                    hotkey(window.pid, "cmd-a", mod, "a")
                    click_at(window.pid, bold_x, bold_y)
                    hotkey(window.pid, "return", "enter")
                    first = wait_post(0)
                    step(f"Bold toolbar button formats selected Mattermost text (got {first!r})",
                         first == "**alpha**")

                    # 2. Select text and format with the Italic keyboard shortcut.
                    type_word(window.pid, "beta")
                    hotkey(window.pid, "cmd-a", mod, "a")
                    hotkey(window.pid, "cmd-i", mod, "i")
                    hotkey(window.pid, "return", "enter")
                    second = wait_post(1)
                    step(f"Italic shortcut formats selected Mattermost text (got {second!r})",
                         second == "*beta*")

                    # 3. Unsupported underline shortcut leaves Mattermost text plain.
                    type_word(window.pid, "gamma")
                    hotkey(window.pid, "cmd-a", mod, "a")
                    hotkey(window.pid, "cmd-u", mod, "u")
                    hotkey(window.pid, "return", "enter")
                    third = wait_post(2)
                    step(f"Underline shortcut stays disabled on Mattermost (got {third!r})",
                         third == "gamma")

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
    except (RuntimeError, OSError, subprocess.TimeoutExpired) as error:
        print(error, file=sys.stderr)
        sys.exit(1)
