# The quality gate

What is checked, when, and what waits for it. The rule behind it: only what has to be known before
a merge or a release runs before it, and that takes minutes. Everything slower runs on its own and
reports afterwards.

| When | What runs | Waited for |
| --- | --- | --- |
| Pull request | `check (linux)` in `ci.yml`: the whole workspace, built and tested once, and the phone code compiled for the host | yes, it is the gate |
| Push to `main` | `check (linux)` again, unless the merged pull request ran on the same tree; `release.yml` builds Windows and Linux, so that a tag finds them built | no |
| Tag `vX.Y.Z` | `release.yml`: builds, packages, installs and starts the Windows and Linux downloads, then publishes | yes, it is the release |
| After a release | `release-platforms.yml`: Mac, Arm and phone files, attached to the release as they finish | no |
| Nightly | `platform-matrix.yml` (Windows and macOS tests, doc tests), `mobile.yml` (both phone apps), `audit.yml` | no; `release-cut.sh` prints the last Windows and macOS result |

A change that only another platform can prove runs that platform's tests on its branch by hand:
`gh workflow run platform-matrix.yml --ref BRANCH`.

## Why it is quick, and what would undo that

- **The runners keep their build directories** (`atomicstudio`, `/mnt/downloads_cache/tmp/tinycomms-ci`).
  The two release builds each have a runner of their own, because their directory is only there.
- **The version is not in the crates.** A package's version is part of its compiled name, so bumping
  it made every release compile everything again. The crates are `0.0.0`; `protocol::VERSION` reads
  the workspace's `Cargo.toml`.
- **Release builds are incremental**, and every push to `main` runs them.
- **Windows releases build on `winvm`**, the Windows VM on `atomicstudio`. If it is off, a tag waits
  for it: `release-cut.sh` refuses to cut while either release runner is offline.
- **The tests' `/tmp` is in memory.** The daemon's store flushes to disk on every write.
- **No test may ask for the whole machine** (`threads-required = "num-test-threads"`): all the
  others have to finish before it starts, and wait until it ends.

## The recording lab

`e2e/` has scenarios that drive the real app, and a lab that records them (`e2e/README.md`). Use it
for a change that only the running app can show. It is not a gate.

"Done" for a client release means the installed app on Zeppelin reports the new version, with
screenshots of it (the `ship-it` skill).

## What this does not prove

- No test talks to a real third-party network. Telegram, Discord, Slack, Teams, Signal and Google
  Messages are scripted wires and hand-written fixtures.
- A break that only Windows or macOS shows is found the night after the merge, not before it. The
  Windows release build still has to compile and start before a release is published.
- The `ci` profile retries a failed test twice. Each run names the tests that needed it (#1026).
