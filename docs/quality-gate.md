# The quality gate

Code does not reach people because a test passed. It reaches them because the real app was driven
on every platform it touches, and a recording of that run exists. This page is the whole gate:
what is checked, by whom, and what blocks.

Platforms: Windows, macOS, Linux, Android, iOS. Plus the server, which is its own repository
(`tinyserver`) and its own gate, written the same way.

## The rule

A `feature` or a `fix` merges only with an **e2e scenario** that:

1. is in the same pull request, so the proof moves with the change;
2. drives the real app (a release-profile build of this branch's SHA, not a mock) on every
   platform the diff reaches;
3. **fails on the base commit and passes on the branch**, both recorded, so the test is shown to
   test something;
4. leaves a **recording** of each platform's run that the lab itself made.

Nobody pastes their own screenshots as proof. The lab makes the recording and posts the status.

## Four gates

| Gate | When | Who runs it | What blocks |
| --- | --- | --- | --- |
| 1. Build and unit | every pull request; Linux also on every push to `main` | GitHub Actions (`ci.yml`, `platform-matrix.yml`, `mobile.yml`) | `check (linux)` or `test (windows-latest …)` red |
| 2. Pull request | every pull request | `pr-gate.yml` + the lab | `pr-gate` red, `e2e-proof` not green |
| 3. Release | before a cut | the lab, on the exact `origin/main` SHA | `release-cut.sh` BLOCK: no `e2e-release` |
| 4. Installed | after a release | the lab, on the installed build | not "done" (the `ship-it` skill) |

### Gate 2, in detail

`pr-gate` (hosted, cheap, fails in seconds) checks that the pull request says what it is:

- **template**: a description, and exactly one type.
- **scenario**: a `feature` or `fix` that changes code names an `e2e/scenarios/<id>` that exists
  on the branch **and is in the diff**. Its `scenario.json`, a driver or a helper has to change; an
  edit to its README does not count.
- **driver**: the lab could run that scenario, and it runs the app. For every platform the
  scenario lists there is the driver file the lab starts (`drive.windows.ps1`, `drive.macos.sh`,
  `drive.linux.sh`, `drive.ios.sh`, `drive.android.py`). Every platform in the plan is either
  listed or has a `not_applicable` reason. And no file in the folder sets `TINYCLIENT_PROVE`, reads
  `--capabilities` or runs `cargo test`: those check the build, they go red and green with the
  change whether or not the app works, and they belong in `#[test]`s. `python
  .github/scripts/pr-gate.py scenarios` lists the existing scenarios this refuses (226 of 258 on
  2026-12-01, see "What the gate does not prove").

It runs from the **base** commit, so a pull request that edits the gate is judged by the gate it
found, not the one it wrote.

The lab (see below) does the expensive part. It asks `pr-gate.py plan <number>` which platforms
the diff reaches, so the two cannot disagree. The path map is `e2e/gate.json`. A platform ticked
in the template adds to the plan. Only a dated waiver in `e2e/gate.json` takes one off:

```json
"waivers": [{"platform": "ios", "reason": "no lab host records it yet", "until": "2027-01-31"}]
```

`pr-gate` and the lab print every waiver in force, and it stops counting the day after `until`.
The list is empty today. A change under `crates/` reaches all five until the map is made finer
from evidence.

For each platform in the plan the lab: builds the branch SHA, runs the scenario on the base (must
fail), runs it on the branch (must pass), records both, and posts `e2e-lab/<platform>`. When every
platform in the plan is green it posts **`e2e-proof`**. `refactor`, `perf` and `chore` need no new
scenario, but the lab still runs the existing smoke suite on their platforms and records it.
`docs` needs nothing and `pr-gate` fails a `docs` pull request that changes code.

### Gate 3, in detail

The release suite (`"release": true` in `scenario.json`) runs on the exact `origin/main` SHA the
captain is about to cut, on all five platforms, and the lab posts `e2e-release` on that SHA.
`packaging/release-cut.sh` prints it as `e2e:` and, once `e2e/gate.json` has `"release_proof":
"enforce"`, blocks without it. Everything else the captain checks is unchanged: one release a
local day, the freeze file, CI green on that SHA, a clean `main`.

For main-window changes, include a keyboard and screen-reader pass with NVDA on Windows
and VoiceOver on macOS. Open a conversation, read the last three messages with sender
and time, send a reply, and check that closing a message menu returns focus. GPUI uses
AccessKit for Windows UI Automation, macOS accessibility, and Linux AT-SPI. Use Orca
for the equivalent Linux check when AT-SPI is available.

### Gate 4, in detail

"Done" already means the installed app on Zeppelin reports the new version with screenshots. An
installed-build scenario (`smoke-installed`) is meant to turn that into a recording, including the
update from the previous release to this one through the real updater. **It does not exist yet**:
nothing records an install or an update, and gate 4 is the screenshots alone (#274).

## The lab

The lab is the machines that already exist, driven over `ssh`. Nothing in GitHub runs on them.

| Platform | Host | Recorder | Checked 2026-11-04 |
| --- | --- | --- | --- |
| Linux | `tiny-linux` VM (X11, 1280x800) | ffmpeg `x11grab` | **works**: recorded `smoke`, validated |
| Windows | `winbuild` VM, in its console session through a one-shot task | ffmpeg `gdigrab` | **works**: recorded `smoke`, validated |
| Android | headless `Pixel_7` on Zeppelin (WHPX) | `adb shell screenrecord`, chained past its 3 minute limit | **works**: recorded `smoke`, validated |
| iOS | `mbp` simulator (iPhone 18 Pro) | `xcrun simctl io <udid> recordVideo` | **blocked**: builds and installs, no passing run yet |
| macOS | `mbp`, the tinyclient window only | `TinyLabHelper.app` (ScreenCaptureKit) | **blocked**: Screen Recording and Accessibility not granted |

The Mac host is also blocked: its external drive stalled and its internal disk is at 97%. Details
and the exact steps are in [`e2e/README.md`](../e2e/README.md#status-of-each-platform-2026-11-04).

Why push and not a self-hosted runner: both repositories are public. A self-hosted runner on this
network runs whatever a fork pull request sends it. The lab only builds and runs a pull request
after an agent or Justin starts it, which is also how releases already work ("nothing tags or
releases with no agent in the thread").

How a run goes is in [`e2e/README.md`](../e2e/README.md).

## What the gate does not prove

Said plainly, so that "closed" and a green check are not read as more than they are:

- **No scenario and no test talks to a real third-party network.** Telegram, Discord, Slack, Teams,
  Signal and Google Messages are scripted wires and hand-written fixtures. A scenario shows the app
  does the right thing with the data we invented, not that the service accepts it. Proof against
  the real services needs lab accounts and recordings that are not public (#1021); neither exists.
- **Most existing scenarios are not runs of the app.** Of the 258 folders on 2026-12-01, 185 set
  `TINYCLIENT_PROVE` and run a function compiled into the program, 11 wrap `cargo test`, 2 read
  `chatd --capabilities`, and 31 have no driver for a desktop platform they list. The `driver`
  rule refuses all of them for new pull requests. The issues that were closed on them were not
  re-proved; #1007, #1020 and #1026 list them.
- **The parity table is self-declared.** An **N** in `docs/parity.md` comes from the capability
  flags in the code, not from a scenario.
- **The client and the server are never tested against each other in CI**, and the Rust code
  under `crates/tinyclient/src/mobile/` has tests that no workflow compiles (#1026).
- **Nothing here is required yet.** Until the settings below are on, every check on this page is
  advice.

## What blocks, and who can override it

Target branch protection on `main` (a settings change that needs Justin; nothing here applies it).
The names are the check names exactly as GitHub shows them:

- required status checks: `check (linux)`, `test (windows-latest 1/2)`, `test (windows-latest 2/2)`,
  `pr-gate`, and `e2e-proof` once step 4 below is reached
- no force pushes, squash only (already true)
- **no admin bypass**, and the code-owner review requirement removed

All four workflow checks report on every pull request, docs-only ones included (the jobs decide
what to skip; the workflows are not filtered by path), so requiring them cannot leave a pull
request waiting for a check that never starts. `package (linux-x86_64)` and `mobile check` run
only for some paths, and `test (macos-latest …)` fails when no hosted runner starts; do not
require those. The release captain's script blocks a cut when the Windows or macOS tests failed on
that code, and says so when they have not run.

The review requirement does nothing today. Justin is the only code owner and the author of every
pull request, so every merge is `--admin`. The gate replaces the review with something that can
actually say no. When it is on, `--admin` stops working for a pull request without `e2e-proof`,
and `ship-it` step 4 must stop using it.

Two honest limits. `e2e-proof` is a commit status, and anyone with write access can post one. The
lab posts it from one account (`lab_actors` in `e2e/gate.json`); `pr-gate` shows a status from
anyone else as untrusted and `release-cut.sh` ignores it. That account is also the one that opens
the pull requests, so this stops a mistake, not the owner. And a recording proves the scenario
ran, not that the scenario is good. A
reviewer still reads the scenario in the diff.

## Rolling it on

Each step is a line in `e2e/gate.json` or one branch-protection setting, so it can go on one
platform at a time and come off if it stalls the work.

1. **Now**: template, `pr-gate` with `template`, `scenario` and `driver` enforced. Nothing needs a lab.
2. **Done**: the lab, and Linux, Windows and Android recording `smoke`.
3. **Blocked, needs Justin at the Mac**: macOS and iOS (permissions, the stalled drive, disk space).
4. Require `e2e-proof` on `main`, and set `"release_proof": "enforce"`. Not before step 3, or a
   dated waiver for macOS and iOS in its place: the plan
   for a change under `crates/` includes macOS and iOS, so the check could never go green. The
   call scenario from `scripts/e2e/local-tiny-call.ps1` is not ported yet either; that script is
   broken at present because the server now refuses a bare-IP `TINYSERVER_PUBLIC_URL`.

Before step 4, the required checks have to be reliable. The red runs on `main` on 2026-11-03 and
2026-11-04 were `test (macos-latest)` never getting a hosted runner ("not acquired ... capacity
constraints"), not a failing test. A required check that can fail that way stalls every pull
request, which is why the macOS test jobs are left out of the list above.

The `ci` profile still retries a failed test twice, so a test that fails now and then leaves the
job green. Each run names those tests as warnings and in its summary ("Flaky tests"). The
retries, and the one test the profile leaves out, go when those tests are fixed (#1026).
