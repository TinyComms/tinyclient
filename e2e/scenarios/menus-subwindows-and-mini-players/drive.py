#!/usr/bin/env python3
"""Menus, sub-windows, mini screen players, and mobile release wait-for-run proof.

Runs tinyclient with TINYCLIENT_PROVE=menus-subwindows-and-mini-players, and when run from a
repository checkout with POSIX sh available, also verifies packaging/ci/wait-for-run.sh falls
back to workflow_dispatch when a push run ends skipped while still failing on actual failures.

Env from the lab: E2E_OUT, E2E_T0, E2E_APP_DIR.
"""

import os
import shutil
import stat
import subprocess
import sys
import tempfile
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


def app_bin(app_dir):
    name = "tinyclient.exe" if sys.platform == "win32" else "tinyclient"
    if sys.platform == "darwin" and app_dir.endswith(".app"):
        return os.path.join(app_dir, "Contents", "MacOS", "tinyclient")
    return os.path.join(app_dir, name)


def find_sh():
    if sys.platform == "win32":
        for candidate in [
            r"C:\Program Files\Git\bin\sh.exe",
            r"C:\Program Files\Git\usr\bin\sh.exe",
        ]:
            if os.path.isfile(candidate):
                return candidate
    return shutil.which("sh")


def verify_wait_for_run():
    repo_root = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", "..", ".."))
    script = os.path.join(repo_root, "packaging", "ci", "wait-for-run.sh")
    sh = find_sh()
    if not os.path.isfile(script) or not sh:
        return True

    with tempfile.TemporaryDirectory() as tmp:
        for name, body in {
            "sleep": "#!/bin/sh\nexit 0\n",
            "gh": """#!/bin/sh
case "$*" in
  "run list --workflow mobile.yml --commit deadbeef --limit 1 --event push --branch main --json databaseId --jq .[0].databaseId // empty")
    echo "1001"
    ;;
  "run view 1001 --json url --jq .url")
    echo "https://github.com/TinyComms/tinyclient/actions/runs/1001"
    ;;
  "run view 1001 --json status --jq .status")
    echo "completed"
    ;;
  "run view 1001 --json conclusion --jq .conclusion")
    echo "${PUSH_CONCLUSION:-skipped}"
    ;;
  "workflow run mobile.yml --ref v0.2.90")
    touch "$MOCK_DIR/dispatched"
    ;;
  "run list --workflow mobile.yml --commit deadbeef --event workflow_dispatch --limit 5 --json databaseId,createdAt --jq "*)
    if [ -f "$MOCK_DIR/dispatched" ]; then
      echo "2002"
    fi
    ;;
  "run view 2002 --json url --jq .url")
    echo "https://github.com/TinyComms/tinyclient/actions/runs/2002"
    ;;
  "run view 2002 --json status --jq .status")
    echo "completed"
    ;;
  "run view 2002 --json conclusion --jq .conclusion")
    echo "success"
    ;;
  *)
    exit 99
    ;;
esac
""",
        }.items():
            path = os.path.join(tmp, name)
            with open(path, "w", encoding="utf-8", newline="\n") as f:
                f.write(body)
            os.chmod(path, stat.S_IRUSR | stat.S_IWUSR | stat.S_IXUSR)

        out1 = os.path.join(tmp, "out1")
        open(out1, "w", encoding="utf-8").close()
        env = os.environ.copy()
        env["PATH"] = tmp + os.pathsep + env.get("PATH", "")
        env["MOCK_DIR"] = tmp
        env["GITHUB_SHA"] = "deadbeef"
        env["GITHUB_REF_TYPE"] = "tag"
        env["GITHUB_REF_NAME"] = "v0.2.90"
        env["GITHUB_OUTPUT"] = out1
        env["PUSH_CONCLUSION"] = "skipped"
        r1 = subprocess.run([sh, script, "mobile.yml", "--dispatch"], cwd=repo_root, env=env, capture_output=True, text=True)
        if r1.returncode != 0 or not os.path.isfile(os.path.join(tmp, "dispatched")):
            return False
        if "run=2002" not in open(out1, encoding="utf-8").read():
            return False

        os.remove(os.path.join(tmp, "dispatched"))
        out2 = os.path.join(tmp, "out2")
        open(out2, "w", encoding="utf-8").close()
        env["GITHUB_OUTPUT"] = out2
        env["PUSH_CONCLUSION"] = "failure"
        r2 = subprocess.run([sh, script, "mobile.yml", "--dispatch"], cwd=repo_root, env=env, capture_output=True, text=True)
        if r2.returncode == 0 or os.path.isfile(os.path.join(tmp, "dispatched")):
            return False
    return True


def main():
    global STEPS
    if not OUT or not APP:
        print("E2E_OUT and E2E_APP_DIR are required", file=sys.stderr)
        return 1
    os.makedirs(OUT, exist_ok=True)
    STEPS = os.path.join(OUT, "steps.jsonl")
    open(STEPS, "w", encoding="utf-8").close()
    binary = app_bin(APP)
    if not os.path.isfile(binary):
        step("tinyclient is in E2E_APP_DIR", False)
        return 1

    data = os.path.join(OUT, "data")
    os.makedirs(data, exist_ok=True)
    env = os.environ.copy()
    env["TINYCLIENT_DIR"] = data
    env["TINYCLIENT_PROVE"] = "menus-subwindows-and-mini-players"
    env["TINYCLIENT_LOG_LEVEL"] = "info"
    kwargs = {"cwd": data, "env": env, "stdin": subprocess.DEVNULL}
    if sys.platform == "win32":
        kwargs["creationflags"] = 0x08000000
    with (
        open(os.path.join(OUT, "app.out.log"), "w", encoding="utf-8") as out,
        open(os.path.join(OUT, "app.err.log"), "w", encoding="utf-8") as err,
    ):
        kwargs["stdout"] = out
        kwargs["stderr"] = err
        proc = subprocess.Popen([binary], **kwargs)
        try:
            code = proc.wait(timeout=45)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait(timeout=5)
            code = None
    step("menus-subwindows-and-mini-players invariants pass", code == 0)
    step("wait-for-run skipped mobile push falls back to dispatch", verify_wait_for_run())
    return 1 if FAILED else 0


if __name__ == "__main__":
    sys.exit(main())
