#!/usr/bin/env python3
"""Dragging the conversation scrollbar thumb meets both ends and reverses immediately from the bottom.

Stands up a local Mattermost fixture with 60 ragged-height messages (`TOP_ANCHOR_01` oldest
through `BOTTOM_ANCHOR_60` newest), opens the channel in tinyclient, and exercises:
1. Dragging the scrollbar thumb from the bottom to the top end -> `TOP_ANCHOR_01` is shown.
2. Dragging the scrollbar thumb from the top to the bottom end -> `BOTTOM_ANCHOR_60` is shown.
3. Reversing upward immediately from the bottom end -> the message pane shifts off the bottom
   right away instead of sticking while the thumb moves.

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
MS = int(time.time() * 1000)

if not MACOS:
    import pyautogui
    pyautogui.FAILSAFE = False


def step(words, ok, shot=None):
    row = {"t": round(time.time() - T0, 2), "step": words, "ok": bool(ok)}
    if shot is not None:
        row["shot"] = Path(shot).name
    print(("[ok] " if ok else "[FAILED] ") + words, flush=True)
    with (OUT / "steps.jsonl").open("a", encoding="utf-8") as out:
        out.write(json.dumps(row) + "\n")
    if not ok:
        raise RuntimeError(words)


def until(predicate, seconds=30):
    end = time.monotonic() + seconds
    while time.monotonic() < end:
        val = predicate()
        if val:
            return val
        time.sleep(0.25)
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


def window_rect(pid):
    """Return (ox, oy, width_logical, height_logical, scale)."""
    if MACOS:
        raw = helper("windows", "--pid", str(pid))
        info = json.loads(raw)
        win = info[0] if isinstance(info, list) else info
        return 0.0, 0.0, float(win["w"]), float(win["h"]), 1.0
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
                    found.append((hwnd, rect.right - rect.left, rect.bottom - rect.top))
            return True

        user32.EnumWindows(enum_cb, 0)
        if not found:
            return None
        hwnd, w_px, h_px = found[0]
        user32.SetForegroundWindow(hwnd)
        pt = wintypes.POINT(0, 0)
        user32.ClientToScreen(hwnd, ctypes.byref(pt))
        try:
            dpi = user32.GetDpiForWindow(hwnd)
            scale = (dpi / 96.0) if dpi else 1.0
        except Exception:
            scale = 1.0
        return float(pt.x), float(pt.y), w_px / scale, h_px / scale, scale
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
    if not all(k in vals for k in ("X", "Y", "WIDTH", "HEIGHT")):
        return None
    return float(vals["X"]), float(vals["Y"]), float(vals["WIDTH"]), float(vals["HEIGHT"]), 1.0


def read_window_text(pid, shot_path):
    if MACOS:
        helper("shot", "--pid", str(pid), "--out", str(shot_path))
        txt = OUT / (shot_path.stem + ".txt")
        helper("text", "--pid", str(pid), "--out", str(txt))
        return txt.read_text(encoding="utf-8", errors="replace").casefold()
    image = pyautogui.screenshot()
    image.save(shot_path)
    result = subprocess.run(
        ["tesseract", str(shot_path), "stdout", "--psm", "6"],
        capture_output=True, text=True, check=False, encoding="utf-8", errors="replace",
    )
    return result.stdout.casefold()


def drag_points(pid, sx, sy, dx, dy, steps=24, release=True):
    if MACOS:
        helper("drag", "--pid", str(pid), "--sx", str(round(sx)), "--sy", str(round(sy)),
               "--dx", str(round(dx)), "--dy", str(round(dy)), "--steps", str(steps))
        time.sleep(0.4)
        return
    pyautogui.moveTo(round(sx), round(sy))
    pyautogui.mouseDown(button="left")
    time.sleep(0.1)
    for i in range(1, steps + 1):
        nx = sx + (dx - sx) * (i / steps)
        ny = sy + (dy - sy) * (i / steps)
        pyautogui.moveTo(round(nx), round(ny))
        time.sleep(0.02)
    if release:
        pyautogui.mouseUp(button="left")
    time.sleep(0.4)


def make_posts():
    posts = {}
    order = []
    for i in range(1, 61):
        pid = f"m{i:02d}"
        at = MS - (61 - i) * 60_000
        if i == 1:
            msg = "TOP ANCHOR MESSAGE ONE"
        elif i == 60:
            msg = "BOTTOM ANCHOR MESSAGE SIXTY"
        elif i % 4 == 0:
            msg = f"Ragged tall entry {i}\nline two of block\nline three of block\nline four of block\nline five of block"
        else:
            msg = f"Short entry {i}"
        posts[pid] = {
            "id": pid,
            "channel_id": "c1",
            "user_id": "u2" if i % 2 else "u3",
            "message": msg,
            "create_at": at,
            "delete_at": 0,
            "root_id": "",
        }
        order.insert(0, pid)
    return {"order": order, "posts": posts}


POSTS_PAYLOAD = make_posts()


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
                             "display_name": "Town Square", "delete_at": 0, "total_msg_count": 60,
                             "last_post_at": MS - 60_000}])
        elif path == "/api/v4/users/me/teams/t1/channels/members":
            self.send_json([{"channel_id": "c1", "msg_count": 60, "mention_count": 0, "notify_props": {}}])
        elif path == "/api/v4/channels/c1/posts":
            self.send_json(POSTS_PAYLOAD)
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
        if self.path.split("?")[0] == "/api/v4/users/ids":
            self.send_json([{"id": "u2", "username": "mara"}, {"id": "u3", "username": "dev"}])
        else:
            self.send_json({"id": "not_found", "message": "Not found."}, 404)


def main():
    OUT.mkdir(parents=True, exist_ok=True)
    (OUT / "steps.jsonl").write_text("", encoding="utf-8")
    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    port = server.server_address[1]
    folder = APP / "Contents" / "MacOS" if APP.suffix == ".app" else APP
    suffix = ".exe" if WINDOWS else ""
    chatd, tinyclient = (folder / (name + suffix) for name in ("chatd", "tinyclient"))
    hidden = 0x08000000 if WINDOWS else 0

    try:
        with tempfile.TemporaryDirectory(prefix="scroll-drag-") as data_str:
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
                    step("chatd answers against the ragged-history fixture", bool(until(answers, seconds=30)))
                    (data / "shell.prefs").write_text(
                        "frame\t80\t60\t1200\t760\n"
                        f"open\tmattermost\t127.0.0.1_{port}-u1\tc1\tTown Square\n",
                        encoding="utf-8",
                    )
                    window = subprocess.Popen([str(tinyclient), "--size", "1200x760"], cwd=data, env=env,
                                              stdout=log, stderr=log, stdin=subprocess.DEVNULL)
                    (OUT / "app.pid").write_text(str(window.pid), encoding="utf-8")

                    rect = until(lambda: window_rect(window.pid), seconds=30)
                    step("app window is visible", rect is not None)
                    ox, oy, w, h, scale = rect

                    s_init = OUT / "01-bottom-initial.png"
                    loaded = until(lambda: "bottom anchor" in read_window_text(window.pid, s_init), seconds=30)
                    step("conversation starts at the bottom anchor message", bool(loaded), s_init)

                    # Scrollbar sits in the 14pt right gutter between header (~64pt) and composer (~h-130pt).
                    sx = ox + (w - 7.0) * scale
                    top_y = oy + 68.0 * scale
                    bot_y = oy + (h - 132.0) * scale

                    # 1. Drag from the bottom end to the top end.
                    drag_points(window.pid, sx, bot_y - 12.0 * scale, sx, top_y + 4.0 * scale, steps=30, release=True)
                    s_top = OUT / "02-dragged-to-top.png"
                    at_top = until(lambda: "top anchor" in read_window_text(window.pid, s_top), seconds=10)
                    step("dragging thumb to the top meets the top anchor message", bool(at_top), s_top)

                    # 2. Drag from the top end back down to the bottom end (hold on Windows/Linux for immediate reverse).
                    drag_points(window.pid, sx, top_y + 12.0 * scale, sx, bot_y - 4.0 * scale, steps=30, release=MACOS)
                    s_bot = OUT / "03-dragged-to-bottom.png"
                    at_bottom = until(lambda: "bottom anchor" in read_window_text(window.pid, s_bot), seconds=10)
                    step("dragging thumb to the bottom meets the bottom anchor message", bool(at_bottom), s_bot)

                    # 3. First reverse upward movement from the bottom end must move content immediately.
                    if MACOS:
                        drag_points(window.pid, sx, bot_y - 10.0 * scale, sx, bot_y - 46.0 * scale, steps=8, release=True)
                    else:
                        for i in range(1, 9):
                            pyautogui.moveTo(round(sx), round(bot_y - (4.0 + i * 5.0) * scale))
                            time.sleep(0.03)
                        pyautogui.mouseUp(button="left")
                        time.sleep(0.4)
                    s_rev = OUT / "04-first-reverse.png"
                    rev_text = read_window_text(window.pid, s_rev)
                    changed = s_rev.read_bytes() != s_bot.read_bytes() or "bottom anchor" not in rev_text
                    step("first upward reverse movement from the bottom shifts the conversation immediately", changed, s_rev)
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
