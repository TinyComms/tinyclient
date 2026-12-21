#!/usr/bin/env python3
"""Drive chatd against fixture.py and read Bea's formatted messages back from the store.

Bea writes three messages in markdown over the live socket, the way the Tiny composer sends them:
`**morning** Ada`, `lunch at _one_?`, and a quote with inline code above a list item. chatd must
keep each as the words alone, with bold, italic, quote, code and list ranges on them, which is
what the window draws. Before the fix the markers were stored and drawn as typed.

Env from the lab: E2E_OUT, E2E_T0, E2E_APP_DIR, E2E_SABOTAGE=1 (no session, so nothing arrives
and the check fails). E2E_NO_WINDOW=1 skips opening the window, for a run with no display.
"""

import json
import os
import sqlite3
import subprocess
import sys
import tempfile
import time

import fixture

OUT = os.environ.get("E2E_OUT", "")
T0 = float(os.environ.get("E2E_T0") or time.time())
APP = os.environ.get("E2E_APP_DIR", "")
SABOTAGE = os.environ.get("E2E_SABOTAGE") == "1"
NO_WINDOW = os.environ.get("E2E_NO_WINDOW") == "1"
ME = fixture.ME
TOKEN = fixture.TOKEN
CHECK = "Bea's messages are stored as styled words, without their markdown markers"
# What each post must become: its words, and the words each style covers.
WANT = {
    fixture.FIRST: ("morning Ada", {"bold": ["morning"]}),
    fixture.MIDDLE: ("lunch at one?", {"italic": ["one"]}),
    fixture.LAST: ("run make\nping", {"quote": ["run make"], "code": ["make"], "list_item": ["ping"]}),
}

FAILED = False
STEPS = ""


def now():
    return time.time() - T0


def step(words, ok):
    global FAILED
    if not ok:
        FAILED = True
    line = json.dumps({"t": round(now(), 1), "step": words, "ok": bool(ok)}, ensure_ascii=True)
    print(("[ok] " if ok else "[FAILED] ") + words, flush=True)
    if STEPS:
        with open(STEPS, "a", encoding="utf-8") as handle:
            handle.write(line + "\n")


def binaries(app_dir):
    if sys.platform == "win32":
        return os.path.join(app_dir, "chatd.exe"), os.path.join(app_dir, "tinyclient.exe")
    if sys.platform == "darwin" and app_dir.endswith(".app"):
        mac = os.path.join(app_dir, "Contents", "MacOS")
        return os.path.join(mac, "chatd"), os.path.join(mac, "tinyclient")
    return os.path.join(app_dir, "chatd"), os.path.join(app_dir, "tinyclient")


def scratch_dir():
    if sys.platform == "win32":
        path = os.path.join(OUT, "data")
        os.makedirs(path, exist_ok=True)
        return path
    return tempfile.mkdtemp(prefix="tmd-")


def session(port):
    return json.dumps({
        "base_url": "http://127.0.0.1:%d" % port,
        "token": TOKEN,
        "user_id": ME,
        "email": "ada@example.com",
        "display_name": "Ada",
        "role": "member",
    })


def child_env(data, port):
    env = os.environ.copy()
    for key in list(env):
        if key.startswith("TINYCLIENT_SESSION_"):
            del env[key]
    env["TINYCLIENT_DIR"] = data
    env["TINYCLIENT_LOG_LEVEL"] = "info"
    if not SABOTAGE:
        # The label is "Tiny server", so the scratch session name keeps the space.
        env["TINYCLIENT_SESSION_TINY SERVER"] = session(port)
    return env


def popen(args, **kwargs):
    if sys.platform == "win32":
        kwargs["creationflags"] = kwargs.get("creationflags", 0x08000000)
    return subprocess.Popen(args, **kwargs)


def stop(proc):
    if proc is None or proc.poll() is not None:
        return
    proc.terminate()
    try:
        proc.wait(timeout=5)
    except subprocess.TimeoutExpired:
        proc.kill()


def wait_until(limit, predicate):
    deadline = time.time() + limit
    while time.time() < deadline:
        if predicate():
            return True
        time.sleep(0.1)
    return False


def inbox(tinyclient, env, data):
    kwargs = {"cwd": data, "env": env, "capture_output": True, "text": True, "timeout": 30}
    if sys.platform == "win32":
        kwargs["creationflags"] = 0x08000000
    done = subprocess.run([tinyclient, "--text"], **kwargs)
    return done.returncode, done.stdout or ""


def stored(data):
    """Bea's direct as the store keeps it: message id to (text, {style: [words it covers]}).
    Empty while the file or the rows are not there yet.

    chatd keeps this file open under WAL. A second connection can read the committed rows; one
    that is busy is asked again.
    """
    path = os.path.join(data, "chat.sqlite")
    if not os.path.exists(path):
        return {}
    rows = None
    for _ in range(10):
        try:
            con = sqlite3.connect(path, timeout=2)
            rows = con.execute(
                "SELECT id, text, body FROM message WHERE network = 'tiny' AND account = ? AND conversation = ?",
                (ME, fixture.DIRECT),
            ).fetchall()
            con.close()
            break
        except sqlite3.Error:
            time.sleep(0.1)
    out = {}
    for message_id, text, body in rows or []:
        raw = text.encode("utf-8")
        styles = {}
        for span in json.loads(body or "{}").get("spans") or []:
            style = span.get("style")
            name = style if isinstance(style, str) else (style or {}).get("style")
            words = raw[span.get("start", 0):span.get("end", 0)].decode("utf-8", "replace")
            styles.setdefault(name, []).append(words)
        out[message_id] = (text, styles)
    return out


def matches(found, want):
    """Whether the stored text is the words alone and every wanted style covers its words."""
    text, styles = found
    words, wanted = want
    return text == words and all(sorted(styles.get(name, [])) == sorted(covers) for name, covers in wanted.items())


def main():
    global STEPS
    if not OUT or not APP:
        print("E2E_OUT and E2E_APP_DIR are required", file=sys.stderr)
        return 1
    os.makedirs(OUT, exist_ok=True)
    STEPS = os.path.join(OUT, "steps.jsonl")
    open(STEPS, "w", encoding="utf-8").close()
    chatd_bin, tiny_bin = binaries(APP)
    if not os.path.isfile(chatd_bin) or not os.path.isfile(tiny_bin):
        step("chatd and tinyclient are in E2E_APP_DIR", False)
        return 1

    data = scratch_dir()
    httpd, state = fixture.serve()
    port = httpd.server_address[1]
    env = child_env(data, port)
    chatd = None
    window = None
    try:
        chatd = popen(
            [chatd_bin],
            cwd=data,
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=open(os.path.join(OUT, "chatd.out.log"), "w", encoding="utf-8"),
            stderr=open(os.path.join(OUT, "chatd.err.log"), "w", encoding="utf-8"),
        )
        answered = wait_until(45, lambda: inbox(tiny_bin, env, data)[0] == 0)
        step("chatd answers on the scratch directory", answered and chatd.poll() is None)
        if not answered:
            return 1

        if SABOTAGE:
            step("sabotage has no Tiny session, so nothing arrives", not stored(data))
            # A sabotage run is supposed to fail the real check.
            step(CHECK, False)
            return 1

        ready = state.ready_sent.wait(30)
        step("the live socket is up and said ready", ready)
        if not ready:
            return 1

        for frame in fixture.live_direct(state):
            state.say(frame)
        arrived = wait_until(20, lambda: all(post in stored(data) for post in WANT))
        step("three formatted messages from Bea are stored", arrived)
        if not arrived:
            return 1

        found = stored(data)
        right = all(matches(found[post], want) for post, want in WANT.items())
        detail = CHECK
        if not right:
            detail += " (stored %r)" % {post: found[post] for post in WANT}
        step(detail, right)
        if not right:
            return 1

        if not NO_WINDOW:
            window = popen([tiny_bin], cwd=data, env=env, stdin=subprocess.DEVNULL, creationflags=0)
            opened = wait_until(20, lambda: window.poll() is None)
            step("window stays open", opened)
            if opened:
                time.sleep(3.0)
    finally:
        stop(window)
        stop(chatd)
        fixture.stop(httpd, state)
        with open(os.path.join(OUT, "fixture.log"), "w", encoding="utf-8") as handle:
            handle.write("\n".join(state.log) + "\n")
    return 1 if FAILED else 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except Exception as error:
        step("driver: %s" % error, False)
        print("driver: %s" % error, file=sys.stderr)
        sys.exit(1)
