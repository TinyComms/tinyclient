# Agents in tinyclient

## Release captain

These rules are complete here. You do not need `tiny/AGENTS.md` to follow them.

### What the captain does

The captain decides the cut and then stops. It does not merge feature work, fix a failing build, or open a feature pull request. Feature work stays on a branch and merges through a normal pull request into `main`. `main` is squash-only.

An agent doing feature work does not bump the version, tag, or announce. It may tell Justin that a client cut is waiting. It cuts only when Justin asks to ship, cut, or release.

Nothing tags or releases with no agent in the thread: no scheduler, no GitHub Action, no cron. No release on a day when no one asks for one.

### The quality gate

One check decides a pull request: `check (linux)` (`ci.yml`), the whole workspace built and tested on Linux. `docs/quality-gate.md` has the rest. For a feature agent:

- Do not run the whole suite by hand first. Run the tests of what you changed (`cargo nextest run -p chatd some_test`), push, and let CI run the rest. Several agents each building everything on Zeppelin is what made every one of them slow.
- A `feature` or `fix` comes with a test that fails on `main` without it. An `e2e/scenarios/<id>` is for a change only the running app can show; it is not required.
- Green is enough to merge. Nothing else is waited for: the Windows and macOS tests and the phone builds run nightly.
- Each checkout builds in its own target directory (`CARGO_TARGET_DIR`): cargo's names for the workspace's own artifacts leave out the checkout's path, so two checkouts that share one directory build one with the other's crates.
- A change that only Windows, macOS or a phone can prove: `gh workflow run platform-matrix.yml --ref BRANCH` or `mobile.yml`, for that change alone.
- The crates' own version is `0.0.0` and stays there. The version people see is `protocol::VERSION`, from the workspace's `Cargo.toml`. `CARGO_PKG_VERSION` is wrong everywhere.

### The check

`packaging/release-cut.sh` prints the cut, the next version, and every reason it may not ship today. It changes nothing unless it is passed `--apply`. Run it before every release and paste its output into the thread.

- Exit 0: ready. Exit 1: blocked, each reason is a `BLOCK` line. Exit 2: it could not work out the cut.
- `--apply --summary "<one line from the cut>"` makes the release commit and the tag and pushes both in one push. Pass it only when Justin asked to ship, cut, or release.
- `--wait X.Y.Z` polls the GitHub release every 5s (up to 30m) until `tinyclient-windows-x86_64-setup.exe` and `SHA256SUMS` are present.
- `--check-release X.Y.Z` confirms the GitHub release has its Windows and Linux files. The Mac, Arm and phone files are listed as `later` until they are attached.

### The cut

The cut is every commit on `origin/main` since the previous `vX.Y.Z` tag. Something that should not ship is not merged. There is no list of merged commits to skip.

### When there is no release

No release when any of these hold:

- `packaging/release-freeze` covers today. One inclusive range per line, `YYYY-MM-DD YYYY-MM-DD`, in the local date of Justin's Windows machine (Zeppelin). A line that does not parse blocks too.
- `origin/main` has nothing since the last tag except a release commit.
- CI (`.github/workflows/ci.yml`) is not green on that exact `origin/main` SHA (or on the merged PR head commit with an identical git tree).
- The worktree is dirty, or the checkout is not `main` at `origin/main`.

Override (only on Justin's exact words; every other check still runs):

- "ship through the freeze": pass `--through-freeze`. The release commit body records the phrase.

The shared checkout at `tiny/tinyclient` is often on someone's branch with uncommitted work. Do not switch it, stash it, or clean it. Cut from a clean worktree on `main` instead.

### Making the release

1. The next version is a patch unless Justin names a minor (`--minor`) or a major (`--major`).
2. On an up-to-date `main`: bump the workspace `version` in `Cargo.toml` (nothing else changes), commit `Release X.Y.Z: <one line from the cut>`, push that one commit to `main`. `release-cut.sh --apply` does exactly this.
3. The tag is `vX.Y.Z` and must match `Cargo.toml`. `packaging/ci-label.sh` fails the release run otherwise.
4. Wait for the Windows and Linux files (`packaging/release-cut.sh --wait X.Y.Z`, in the background). It takes a few minutes. Then `--check-release X.Y.Z`; a `MISSING` line means the release is not done.
5. That is the release. `release-platforms.yml` builds the Mac, Arm and phone files afterwards and attaches them. Do not wait for it or keep a thread open for it. If a platform failed: `gh workflow run release-platforms.yml -f tag=vX.Y.Z`.
6. Discord: a published release posts to #releases from the release workflow when the webhook is set. A separate post is the `announce` input of `release.yml` (`workflow_dispatch`). Do not run it unless Justin asked.

### Done

When Justin asked to ship or update the client, done includes the installed app on Zeppelin reporting the new version and screenshots of that installed app. The `ship-it` skill is how that proof is done. A green GitHub release by itself is not done.

### tinyserver

tinyserver is not on the daily train. A client release does not wait for a server deploy, and a server deploy does not wait for a client release. The written compatibility rules are on the server side: tinyserver `docs/server.md` ("older clients keep working, and `GET /v1/capabilities` answers 404 on servers from before it"), the Compatibility table in tinyserver `docs/calls.md`, and tinyserver `docs/privacy/migration.md`.
