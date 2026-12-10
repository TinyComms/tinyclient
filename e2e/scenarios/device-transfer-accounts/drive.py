#!/usr/bin/env python3
"""Device transfer with several accounts of one network.

Runs this build's chatd with TINYCLIENT_PROVE=device-transfer-accounts: two real transfer
sessions over loopback, from a device with two Slack workspaces of one sign-in, two Teams tenants,
Telegram (with and without a two-step password) and Signal. Both workspaces and both tenants must
arrive by name; a different Slack sign-in on the new device is kept and the old device keeps what
did not arrive; an unticked Telegram and Signal still get a checklist row. Then its tinyclient
with TINYCLIENT_PROVE=device-transfer (the approval starts with Telegram ticked). A build from
before the change ignores the chatd variable: chatd runs as the service, times out, and the driver
fails there.

Env from the lab: E2E_OUT, E2E_T0, E2E_APP_DIR.
"""

import os
import subprocess
import sys
import time

OUT = os.environ.get("E2E_OUT", "")
T0 = float(os.environ.get("E2E_T0") or time.time())
APP = os.environ.get("E2E_APP_DIR", "")

FAILED = False
STEPS = ""


def now():
    return time.time() - T0


def step(words, ok):
    global FAILED
    if not ok:
        FAILED = True
    line = '{"t": %s, "step": "%s", "ok": %s}' % (
        round(now(), 1),
        words.replace('"', "'"),
        "true" if ok else "false",
    )
    print(("[ok] " if ok else "[FAILED] ") + words, flush=True)
    if STEPS:
        with open(STEPS, "a", encoding="utf-8") as handle:
            handle.write(line + "\n")


def binary(app_dir, name):
    if sys.platform == "win32":
        return os.path.join(app_dir, name + ".exe")
    if sys.platform == "darwin" and app_dir.endswith(".app"):
        return os.path.join(app_dir, "Contents", "MacOS", name)
    return os.path.join(app_dir, name)


def prove(name, path, data, timeout, variable):
    """Runs one binary with the proof variable; its exit code, or None when it did not exit."""
    os.makedirs(data, exist_ok=True)
    env = os.environ.copy()
    env["TINYCLIENT_DIR"] = data
    env["TINYCLIENT_PROVE"] = variable
    env["TINYCLIENT_LOG_LEVEL"] = "info"
    kwargs = {"cwd": data, "env": env, "stdin": subprocess.DEVNULL}
    if sys.platform == "win32":
        kwargs["creationflags"] = 0x08000000
    with (
        open(os.path.join(OUT, name + ".out.log"), "w", encoding="utf-8") as out,
        open(os.path.join(OUT, name + ".err.log"), "w", encoding="utf-8") as err,
    ):
        kwargs["stdout"] = out
        kwargs["stderr"] = err
        proc = subprocess.Popen([path], **kwargs)
        try:
            return proc.wait(timeout=timeout)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait(timeout=5)
            return None


def main():
    global STEPS
    if not OUT or not APP:
        print("E2E_OUT and E2E_APP_DIR are required", file=sys.stderr)
        return 1
    os.makedirs(OUT, exist_ok=True)
    STEPS = os.path.join(OUT, "steps.jsonl")
    open(STEPS, "w", encoding="utf-8").close()

    chatd = binary(APP, "chatd")
    app = binary(APP, "tinyclient")
    step("chatd is in E2E_APP_DIR", os.path.isfile(chatd))
    step("tinyclient is in E2E_APP_DIR", os.path.isfile(app))
    if FAILED:
        return 1

    # Separate data directories: neither proof may read what the other wrote.
    code = prove("chatd", chatd, os.path.join(OUT, "chatd-data"), 90, "device-transfer-accounts")
    step("both Slack workspaces and both Teams tenants arrive, named; nothing is lost or hidden", code == 0)
    code = prove("app", app, os.path.join(OUT, "app-data"), 45, "device-transfer")
    step("the approval starts with Telegram ticked and the sheet invariants pass", code == 0)
    return 1 if FAILED else 0


if __name__ == "__main__":
    sys.exit(main())
