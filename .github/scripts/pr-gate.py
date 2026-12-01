#!/usr/bin/env python3
"""The merge gate's cheap half: does this pull request carry the proof its change needs?

Reads e2e/gate.json and the pull request (its body, its changed files, the statuses on its head).

  pr-gate.py check          the required check `pr-gate` (needs GH_TOKEN, GITHUB_EVENT_PATH)
  pr-gate.py scenarios      lists the scenarios in this checkout that the `driver` rule refuses
  pr-gate.py plan <number>  prints the platforms the lab has to record for that pull request, as
                            JSON. The lab (e2e/README.md) runs this, so it and the gate can never
                            disagree about what a change touches.

The expensive half is the lab, which records the real app on each platform and posts the
`e2e-proof` status. This script never fails a pull request for a missing recording; branch
protection does, once `e2e-proof` is a required status. It only says what is still missing.

What it does fail (the `driver` rule): a named scenario the lab could not have run, or whose
driver never starts the app as a person would. Those are not proof, whatever status they carry.
"""
import datetime
import fnmatch
import json
import os
import re
import subprocess
import sys

ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", ".."))
SCENARIO_DIR = "e2e/scenarios"
ID = r"[a-z0-9][a-z0-9._-]*"

# The file the lab runs on each platform (e2e/lab/platforms/). Anything else in a scenario's
# folder is a helper: a folder without these was never run by the lab.
DRIVERS = {
    "windows": ["drive.windows.ps1"],
    "macos": ["drive.macos.sh"],
    "linux": ["drive.linux.sh"],
    "android": ["drive.android.py", "drive.android.ps1"],
    "ios": ["drive.ios.sh"],
}
# A driver that does one of these checks the build, not the running app. That is a `#[test]`'s
# job, and it goes red and green with the change whether or not the app works. The last pattern
# also finds the command written as a list: ["cargo", "test", ...].
NOT_THE_APP = {
    r"TINYCLIENT_PROVE": "runs a self-check compiled into the program (TINYCLIENT_PROVE)",
    r"--capabilities": "reads the capability table (--capabilities), which the change itself edits",
    r"\bcargo\b\W{1,8}(test|nextest)\b": "runs `cargo test`",
}


def load_config(path=None):
    with open(path or os.path.join(ROOT, "e2e", "gate.json"), encoding="utf-8") as f:
        return json.load(f)


def glob_to_regex(pattern):
    out, i = "", 0
    while i < len(pattern):
        if pattern.startswith("**/", i):
            out += "(?:.*/)?"
            i += 3
        elif pattern.startswith("**", i):
            out += ".*"
            i += 2
        elif pattern[i] == "*":
            out += "[^/]*"
            i += 1
        elif pattern[i] == "?":
            out += "[^/]"
            i += 1
        else:
            out += re.escape(pattern[i])
            i += 1
    return re.compile("^" + out + "$")


def matches(path, patterns):
    return any(glob_to_regex(p).match(path) for p in patterns)


def code_files(files, cfg):
    """The changed files that are not docs, site or licence text."""
    return [f for f in files if not matches(f, cfg["no_proof_paths"])]


def platforms_for(files, cfg):
    """The platforms the changed files reach, by gate.json's path map."""
    found = set()
    excludes = cfg.get("platform_excludes", {})
    for platform, patterns in cfg["platforms"].items():
        for f in code_files(files, cfg):
            if matches(f, patterns) and not matches(f, excludes.get(platform, [])):
                found.add(platform)
                break
    return found


def waived(cfg, today=None):
    """{platform: why} for the waivers in gate.json that have not run out. A waiver is the only
    thing that takes a platform off the plan, and it is dated so it cannot stay by accident."""
    today = today or datetime.date.today().isoformat()
    return {w["platform"]: "%s (until %s)" % (w["reason"], w["until"])
            for w in cfg.get("waivers", []) if w["until"] >= today}


def driver_problems(folder, plan, sid=None):
    """Why a scenario cannot be proof. `folder` is {relative file path: text} of its folder,
    without `.md` files. `plan` is the platforms the change reaches."""
    try:
        scenario = json.loads(folder.get("scenario.json") or "")
    except ValueError:
        return ["has a scenario.json that is not JSON"]
    problems = []
    listed = scenario.get("platforms") or []
    # Only device-sync's drivers come from the lab's coordinator (e2e/lab/coordinated.py).
    if not (scenario.get("execution") == "coordinated-ipc" and sid == "device-sync"):
        for platform in listed:
            names = DRIVERS.get(platform, [])
            if not any(name in folder for name in names):
                problems.append("lists %s but has no %s, so the lab cannot run it there" % (platform, " or ".join(names) or "driver"))
    if not listed:
        problems.append("lists no platform")
    elif plan and not set(plan) & set(listed):
        problems.append("runs on none of the platforms this change reaches (%s)" % ", ".join(plan))
    for platform in plan:
        if platform not in listed and not (scenario.get("not_applicable") or {}).get(platform):
            problems.append("does not cover %s and gives no `not_applicable` reason for it" % platform)
    for name, text in sorted(folder.items()):
        for pattern, why in NOT_THE_APP.items():
            if name != "scenario.json" and re.search(pattern, text or ""):
                problems.append("%s %s. That is a unit test, not a run of the app" % (name, why))
    return problems


def strip_comments(body):
    return re.sub(r"<!--.*?-->", "", body or "", flags=re.S)


def section(body, heading):
    """The text under `## heading`, up to the next `## `."""
    m = re.search(r"^##\s+" + re.escape(heading) + r"[^\n]*\n(.*?)(?=^##\s|\Z)", body, re.S | re.M)
    return m.group(1) if m else ""


def checked(body, words):
    return sorted({m.group(1).lower() for m in re.finditer(
        r"^\s*[-*]\s*\[[xX]\]\s*`?(" + "|".join(map(re.escape, words)) + r")\b", body, re.M)})


def parse_body(body, cfg):
    body = strip_comments(body)
    return {
        "what": section(body, "What changed").strip(),
        "types": checked(body, cfg["types"]),
        "declared": checked(body, cfg["labs"]),
        "scenarios": sorted(set(re.findall(SCENARIO_DIR + "/(" + ID + ")", section(body, "Proof")))),
    }


def evaluate(cfg, body, files, scenario_exists, statuses, today=None):
    """Returns (findings, plan, lab, proof, kind). A finding is (rule, message). plan is the lab's work.

    `scenario_exists(id)` is false when the head has no such scenario. When it returns the
    scenario's folder as {file name: text}, the `driver` rule reads it as well."""
    parsed = parse_body(body, cfg)
    findings = []
    code = code_files(files, cfg)

    if len(parsed["what"]) < 20:
        findings.append(("template", "Say what changed and why under '## What changed and why'."))
    if len(parsed["types"]) != 1:
        findings.append(("template", "Check exactly one type (feature, fix, perf, refactor, chore, docs); found %d." % len(parsed["types"])))
        kind = None
    else:
        kind = parsed["types"][0]

    if kind == "docs" and code:
        findings.append(("template", "Type is docs but the diff changes code: %s." % ", ".join(code[:3])))

    plan = sorted((platforms_for(files, cfg) | set(parsed["declared"])) - set(waived(cfg, today))) if code else []

    if kind in cfg["proof_types"] and code:
        if not parsed["scenarios"]:
            findings.append(("scenario", "A %s needs an e2e scenario. Name it under '## Proof' as e2e/scenarios/<id>." % kind))
        for sid in parsed["scenarios"]:
            folder = scenario_exists(sid)
            if not folder:
                findings.append(("scenario", "%s/%s/scenario.json does not exist." % (SCENARIO_DIR, sid)))
                continue
            # Its README does not count: only scenario.json, a driver or a helper moves the proof.
            if not any(f.startswith("%s/%s/" % (SCENARIO_DIR, sid)) for f in code):
                findings.append(("scenario", "Scenario %s is not in this diff. The scenario moves with the change, or it proves nothing new." % sid))
            if isinstance(folder, dict):
                findings += [("driver", "Scenario %s %s." % (sid, p)) for p in driver_problems(folder, plan, sid)]

    states = {ctx: state for ctx, state in statuses}
    lab = {p: states.get("e2e-lab/" + p, "missing") for p in plan}
    proof = states.get(cfg["proof_context"], "missing")
    return findings, plan, lab, proof, kind


def summary(cfg, findings, plan, lab, proof, kind, enforced):
    rows = ["### pr-gate", ""]
    rows.append("Type: **%s**. Lab plan: %s." % (kind or "not chosen", ", ".join(plan) or "nothing to record"))
    rows += ["Waived, not recorded: %s: %s." % w for w in sorted(waived(cfg).items())]
    rows.append("")
    for rule, msg in findings:
        rows.append("- %s **%s**: %s" % (":x:" if rule in enforced else ":warning:", rule, msg))
    if not findings:
        rows.append("- :white_check_mark: template, scenario and driver rules pass")
    if plan:
        rows += ["", "| Platform | Recording |", "| --- | --- |"]
        rows += ["| %s | %s |" % (p, lab[p]) for p in plan]
        rows += ["", "`%s`: **%s**. The lab posts it when every platform above is recorded green." % (cfg["proof_context"], proof)]
    return "\n".join(rows) + "\n"


def gh(*args):
    # utf-8 by name: the lab runs this on Windows, where the default is not.
    out = subprocess.run(["gh", "api", *args], check=True, capture_output=True, encoding="utf-8").stdout
    return json.loads(out) if out.strip() else None


def trusted_state(status, actors):
    """A lab status counts only from the account the lab posts as. Empty `actors`: not set up yet."""
    login = (status.get("creator") or {}).get("login", "")
    if status["context"].startswith(("e2e-lab/", "e2e-proof", "e2e-release")) and actors and login not in actors:
        return "untrusted (posted by %s)" % (login or "unknown")
    return status["state"]


def pr_inputs(repo, number, cfg):
    pr = gh("repos/%s/pulls/%s" % (repo, number))
    pages = gh("repos/%s/pulls/%s/files" % (repo, number), "--paginate", "--slurp")
    files = [f["filename"] for page in pages for f in page]
    sha = pr["head"]["sha"]
    seen, statuses = set(), []
    for s in gh("repos/%s/commits/%s/statuses?per_page=100" % (repo, sha)) or []:
        if s["context"] not in seen:  # newest first
            seen.add(s["context"])
            statuses.append((s["context"], trusted_state(s, cfg.get("lab_actors", []))))
    return pr["body"] or "", files, statuses, sha


def scenario_at(repo, sha):
    """Reads a scenario's folder recursively at the pull request's head as {rel path: text};
    None when it has no scenario.json. The checkout here is the base."""
    tree_cache = {}

    def folder(sid):
        prefix = "%s/%s/" % (SCENARIO_DIR, sid)
        try:
            if "tree" not in tree_cache:
                tree_cache["tree"] = gh("repos/%s/git/trees/%s?recursive=1" % (repo, sha)).get("tree", [])
            names = [
                e["path"][len(prefix):]
                for e in tree_cache["tree"]
                if e.get("type") == "blob"
                and e.get("path", "").startswith(prefix)
                and not e["path"].endswith(".md")
            ]
            if "scenario.json" not in names:
                return None
            base = "repos/%s/contents/%s/%s" % (repo, SCENARIO_DIR, sid)
            return {name: subprocess.run(
                ["gh", "api", "-H", "Accept: application/vnd.github.raw", "%s/%s?ref=%s" % (base, name, sha)],
                check=True, capture_output=True, encoding="utf-8", errors="replace").stdout for name in names}
        except subprocess.CalledProcessError:
            return None
    return folder


def local_folder(sid):
    """The same folder read recursively from this checkout."""
    where = os.path.join(ROOT, SCENARIO_DIR, sid)
    out = {}
    for dirpath, _, filenames in os.walk(where):
        for name in filenames:
            if name.endswith(".md"):
                continue
            path = os.path.join(dirpath, name)
            rel = os.path.relpath(path, where).replace(os.sep, "/")
            with open(path, encoding="utf-8", errors="replace") as f:
                out[rel] = f.read()
    return out


def main(argv):
    cfg = load_config()
    command = argv[1] if len(argv) > 1 else "check"

    if command == "scenarios":
        ids = sorted(os.listdir(os.path.join(ROOT, SCENARIO_DIR)))
        refused = 0
        for sid in ids:
            problems = driver_problems(local_folder(sid), [], sid)
            refused += bool(problems)
            for p in problems:
                print("%s %s" % (sid, p))
        print("%d of %d scenarios cannot be named as proof by a pull request." % (refused, len(ids)))
        return 0
    repo = os.environ.get("GITHUB_REPOSITORY") or subprocess.run(
        ["gh", "repo", "view", "--json", "nameWithOwner", "--jq", ".nameWithOwner"],
        capture_output=True, text=True).stdout.strip()

    if command == "plan":
        body, files, statuses, sha = pr_inputs(repo, argv[2], cfg)
        _, plan, _, _, _ = evaluate(cfg, body, files, scenario_at(repo, sha), statuses)
        print(json.dumps(plan))
        return 0

    with open(os.environ["GITHUB_EVENT_PATH"], encoding="utf-8") as f:
        number = json.load(f)["pull_request"]["number"]
    body, files, statuses, sha = pr_inputs(repo, number, cfg)
    exists = scenario_at(repo, sha)
    findings, plan, lab, proof, kind = evaluate(cfg, body, files, exists, statuses)
    enforced = set(cfg["rules_enforced"])
    text = summary(cfg, findings, plan, lab, proof, kind, enforced)
    print(text)
    if os.environ.get("GITHUB_STEP_SUMMARY"):
        with open(os.environ["GITHUB_STEP_SUMMARY"], "a", encoding="utf-8") as f:
            f.write(text)
    failed = False
    for rule, msg in findings:
        level = "error" if rule in enforced else "warning"
        print("::%s title=pr-gate %s::%s" % (level, rule, msg))
        failed = failed or rule in enforced
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
