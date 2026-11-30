#!/usr/bin/env python3
"""Call ring and ringback sounds resolve cleanly and loop seamlessly.

Starts this build's mediad with TINYCLIENT_PROVE=clean-ring-loops. That build verifies that
all four built-in ring assets (soft_ring, classic_ring, ripple, ringback) match their shape
and peak targets, resolve to near-silence over their final 250 ms (no mid-phrase cutoff),
and have no seam click across gapless repeats, printing "clean-ring-loops: proved" on stderr.
A build from before the fix ignores the variable and never prints it, so this driver fails there.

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
    line = '{"t": %s, "step": "%s", "ok": %s}' % (round(now(), 1), words.replace('"', "'"), "true" if ok else "false")
    print(("[ok] " if ok else "[FAILED] ") + words, flush=True)
    if STEPS:
        with open(STEPS, "a", encoding="utf-8") as handle:
            handle.write(line + "\n")


def mediad_bin(app_dir):
    name = "mediad.exe" if sys.platform == "win32" else "mediad"
    if sys.platform == "darwin" and app_dir.endswith(".app"):
        return os.path.join(app_dir, "Contents", "MacOS", "mediad")
    return os.path.join(app_dir, name)


def main():
    global STEPS
    if not OUT or not APP:
        print("E2E_OUT and E2E_APP_DIR are required", file=sys.stderr)
        return 1
    os.makedirs(OUT, exist_ok=True)
    STEPS = os.path.join(OUT, "steps.jsonl")
    open(STEPS, "w", encoding="utf-8").close()
    binary = mediad_bin(APP)
    if not os.path.isfile(binary):
        step("mediad is in E2E_APP_DIR", False)
        return 1

    env = os.environ.copy()
    env["TINYCLIENT_PROVE"] = "clean-ring-loops"
    kwargs = {"env": env, "stdin": subprocess.DEVNULL}
    if sys.platform == "win32":
        kwargs["creationflags"] = 0x08000000
    with open(os.path.join(OUT, "app.out.log"), "w", encoding="utf-8") as out, open(os.path.join(OUT, "app.err.log"), "w", encoding="utf-8") as err:
        kwargs["stdout"] = out
        kwargs["stderr"] = err
        proc = subprocess.Popen([binary], **kwargs)
        try:
            code = proc.wait(timeout=45)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait(timeout=5)
            code = None
    # Any mediad exits 0 once its input closes, so the exit code alone proves nothing: this
    # build says so when the proof passed.
    with open(os.path.join(OUT, "app.err.log"), encoding="utf-8", errors="replace") as err:
        proved = "clean-ring-loops: proved" in err.read()
    step("all built-in call ring and ringback sounds resolve cleanly and loop seamlessly", code == 0 and proved)
    return 1 if FAILED else 0


if __name__ == "__main__":
    sys.exit(main())
