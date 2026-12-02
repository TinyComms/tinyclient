#!/usr/bin/env python3
"""Verify the Tiny server one-click passkey migration banner predicate and GUI compilation."""

import os
import re
import subprocess
import sys
import time

OUT = os.environ.get("E2E_OUT", "")
T0 = float(os.environ.get("E2E_T0") or time.time())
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


def main():
    global STEPS
    if OUT:
        os.makedirs(OUT, exist_ok=True)
        STEPS = os.path.join(OUT, "steps.jsonl")
        open(STEPS, "w", encoding="utf-8").close()

    cargo = os.environ.get("CARGO", "cargo")
    root = os.environ.get("TINYCLIENT_SOURCE") or os.environ.get("E2E_SRC_DIR")
    if not root:
        root = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", "..", ".."))

    test_name = "gui::tiny::settings::passkeys::tests::migration_banner_prompts_only_members_without_a_passkey_when_passkeys_are_on"
    cmd = [
        cargo,
        "test",
        "--locked",
        "-p",
        "tinyclient",
        "--features",
        "gui",
        "--bin",
        "tinyclient",
        test_name,
        "--",
        "--exact",
        "--nocapture",
    ]
    result = subprocess.run(cmd, cwd=root, capture_output=True, text=True, timeout=600)
    output = result.stdout + result.stderr
    if OUT:
        with open(os.path.join(OUT, "test.log"), "w", encoding="utf-8") as log:
            log.write(output)
    ok = result.returncode == 0 and all(
        re.search(pattern, output, re.M)
        for pattern in (
            r"^running 1 test$",
            r"^test " + re.escape(test_name) + r" \.\.\. ok$",
            r"^test result: ok\. 1 passed; 0 failed; 0 ignored;",
        )
    )
    step("passkey migration banner unit test passes under gui build", ok)
    if not ok:
        print(output, file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
