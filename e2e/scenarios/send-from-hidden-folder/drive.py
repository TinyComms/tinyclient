#!/usr/bin/env python3
"""A document in a hidden folder of the home directory is sent, like any other file.

Runs this build's chatd and window on the scripted Signal wire, the way
`signal-long-text-sent-whole` does, with a made-up home directory. A build from before the change
refuses the document ("HOSTING.md is not a file tinyclient can send."), so its two steps are red
there, and so is the last: the refusal of a key did not say what was wrong.

Env from the lab: E2E_OUT, E2E_T0, E2E_APP_DIR, E2E_SRC_DIR. E2E_NO_WINDOW=1 skips the window.
"""

import importlib.util
import os
from pathlib import Path
import sys

ROOT = Path(os.environ.get("E2E_SRC_DIR") or Path(__file__).resolve().parents[3])
spec = importlib.util.spec_from_file_location("signal_wire", ROOT / "e2e/scenarios/signal-long-text-sent-whole/drive.py")
wire = importlib.util.module_from_spec(spec)
spec.loader.exec_module(wire)

HOME = Path(wire.OUT).resolve() / "home"
WHY = "id_ed25519 is in a folder that holds app data or passwords. Copy it somewhere else to send it."


def drive(chat, control, data, tiny_bin, env, windows):
    def send(client_id, path):
        asked = {"op": "send", "conversation": wire.key(wire.GRACE), "client_id": client_id, "text": "", "with": {"files": [{"path": str(path), "name": path.name}]}}
        return wire.ask(chat, asked) or {}

    def connected():
        accounts = (wire.ask(chat, {"op": "status"}) or {}).get("accounts") or []
        return True if any(account["link"] == "connected" for account in accounts) else None

    wire.wait("Signal is connected", chat, connected)
    wire.steer(control, "incoming grace %d Can you send the hosting notes?" % wire.GRACE_AT)
    wire.wait("Grace's conversation is known", chat, lambda: wire.conversation(chat, wire.GRACE))
    if not wire.NO_WINDOW:
        window = wire.open_window(tiny_bin, data, env)
        windows.append(window)
        wire.wait_until(30, lambda: window.poll() is not None or wire.window_open(window, data))
        wire.step("the window opens on Grace's conversation", wire.window_open(window, data))

    document = HOME / ".worktrees" / "site" / "docs" / "HOSTING.md"
    key = HOME / ".ssh" / "id_ed25519"
    for file in (document, key):
        file.parent.mkdir(parents=True, exist_ok=True)
        file.write_text("invented\n", encoding="utf-8")

    wire.step("a document in a hidden folder is taken", send("hidden-1", document).get("op") == "sent")
    sent = "send %s files HOSTING.md" % wire.GRACE
    wire.wait("Signal hears the document", chat, lambda: next((line for line in wire.calls(data) if line.startswith(sent)), None))
    wire.step("a key in .ssh is refused in words that say why", send("hidden-2", key).get("detail") == WHY)


if __name__ == "__main__":
    os.environ["HOME"] = os.environ["USERPROFILE"] = str(HOME)
    wire.drive = drive
    sys.exit(wire.main())
