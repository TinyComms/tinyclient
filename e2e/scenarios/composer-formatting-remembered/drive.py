#!/usr/bin/env python3
"""The composer's formatting row is closed until "Aa" opens it, and a restart keeps it as it was left.

Opens a channel of the local Mattermost fixture, sees the row closed, opens it with "Aa", quits,
starts the app again and sees it open without a click. Then closes it and sees that kept too.

Before this change the row was always drawn, "Aa" was not on the desktop, and nothing was kept.

Env from the lab: E2E_OUT, E2E_T0, E2E_APP_DIR, E2E_HELPER (macOS).
"""

import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import threading
import time

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "mattermost-composer-format"))
import drive as mattermost  # noqa: E402  the sibling's fixture server and pointer

step, until = mattermost.step, mattermost.until


def main():
    out, app = mattermost.OUT, mattermost.APP
    out.mkdir(parents=True, exist_ok=True)
    (out / "steps.jsonl").write_text("", encoding="utf-8")
    server = mattermost.Server(("127.0.0.1", 0), mattermost.Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    port = server.server_address[1]
    folder = app / "Contents" / "MacOS" if app.suffix == ".app" else app
    suffix = ".exe" if mattermost.WINDOWS else ""
    chatd, tinyclient = (folder / (name + suffix) for name in ("chatd", "tinyclient"))
    hidden = 0x08000000 if mattermost.WINDOWS else 0

    with tempfile.TemporaryDirectory(prefix="aa-") as data_str, (out / "app.log").open("wb") as log:
        data = Path(data_str)
        env = {k: v for k, v in os.environ.items() if not k.startswith("TINYCLIENT_SESSION_")}
        env.update(
            TINYCLIENT_DIR=str(data),
            TINYCLIENT_LOG_LEVEL="info",
            TINYCLIENT_SESSION_MATTERMOST=json.dumps({"url": f"http://127.0.0.1:{port}", "token": "tok", "user_id": "u1"}),
        )

        def answers():
            result = subprocess.run([str(tinyclient), "--text"], cwd=data, env=env, capture_output=True,
                                    timeout=10, creationflags=hidden)
            return result.returncode == 0 and bool(result.stdout.strip())

        def open_window():
            """Start the app and return it with the formatting row's state as this run draws it."""
            for old in (data / "logs").glob("tinyclient.log*"):
                old.unlink()
            window = subprocess.Popen([str(tinyclient), "--size", "1200x760"], cwd=data, env=env,
                                      stdout=log, stderr=log, stdin=subprocess.DEVNULL)
            (out / "app.pid").write_text(str(window.pid), encoding="utf-8")
            return window, until(lambda: mattermost.formatting(data), seconds=45)

        def click_aa(window):
            origin = until(lambda: mattermost.window_origin_and_scale(window.pid), seconds=15)
            now = origin and mattermost.toggle_formatting(window.pid, data, origin)
            time.sleep(1.5)  # The choice is written with the window's other state.
            return now

        daemon = window = None
        try:
            daemon = subprocess.Popen([str(chatd)], cwd=data, env=env, stdout=log, stderr=log,
                                      stdin=subprocess.DEVNULL, creationflags=hidden)
            step("chatd answers against the local Mattermost fixture", bool(until(answers, seconds=30)))
            (data / "shell.prefs").write_text(
                f"frame\t80\t60\t1200\t760\nopen\tmattermost\t127.0.0.1_{port}-u1\tc1\tTown Square\n", encoding="utf-8")

            window, said = open_window()
            step("the composer starts as one row, its formatting closed", said is not None and not said[0])
            card = said[3]
            step(f"the closed composer is 44 high (it is {card[3]:g})", abs(card[3] - 44) <= 1)
            said = click_aa(window)
            step("\"Aa\" opens the formatting row", bool(said) and said[0])
            mattermost.stop(window)

            window, said = open_window()
            step("after a restart the formatting row is open, with no click", said is not None and said[0])
            said = click_aa(window)
            step("\"Aa\" closes it", bool(said) and not said[0])
            mattermost.stop(window)

            window, said = open_window()
            step("after another restart it is closed", said is not None and not said[0])
            step("the window stays open", window.poll() is None)
            time.sleep(1.5)
        finally:
            mattermost.stop(window)
            mattermost.stop(daemon)
            server.shutdown()


if __name__ == "__main__":
    try:
        main()
    except (RuntimeError, OSError, subprocess.TimeoutExpired) as error:
        print(error, file=sys.stderr)
        sys.exit(1)
