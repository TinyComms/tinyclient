//! tinyclient replacing itself (`docs/design/08-first-run-settings.md` §8,
//! `docs/product/08-sign-in-accounts.md` story 18).
//!
//! While the window is open it asks GitHub's public release about once an hour, and again
//! shortly after launch, whether a newer one exists. A newer release is said in the window
//! until it is dismissed. When that release has this copy's version, a second request asks
//! GitHub to compare the release's tag with the commit this copy was built from: a build from
//! before the tag (a copy made from main ahead of the release) is offered the release too. Each
//! request's user agent is `tinyclient/<version>` and it carries nothing else: no account, no
//! machine id. The commit in the second request's address is the public one this build is from.
//! With automatic install on, and only when this process is the installed app (not a build under
//! `target/`), the archive is downloaded, checked against the release's `SHA256SUMS`, and on
//! macOS the new app is checked with `codesign` before it is kept. It replaces this copy when
//! the app quits, and tinyclient opens again only when the quit was a Restart: a closed window
//! stays closed. A failure is remembered for a day and said only in About. A build with no
//! archive of its own (see [`archive_name`]) is still told about a newer release.
//!
//! The window draws the states. This module does the check, the file and the swap.

use sha2::{Digest, Sha256};
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

const FEED: &str = "https://api.github.com/repos/TinyComms/tinyclient/releases/latest";
const COMPARE: &str = "https://api.github.com/repos/TinyComms/tinyclient/compare";
const RELEASES: &str = "https://github.com/TinyComms/tinyclient/releases/latest";
const ARCHIVE_LIMIT: u64 = 200 * 1024 * 1024;
/// How long a version that failed to install is left alone: About says "tomorrow".
const RETRY_AFTER: i64 = 24 * 60 * 60;

/// What the window is allowed to say. Quiet is said by saying nothing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Shown {
    Quiet,
    Available { version: String, page: String },
    Ready { version: String },
    Failed { version: String },
}

/// Why a check is running.
#[derive(Clone, Copy, Debug)]
pub enum Policy {
    /// Check for Updates…, and the check while the window is open. Downloads when automatic
    /// install is on.
    Now { automatic: bool },
    /// About's Install, or the switch being turned on. Downloads when this copy can replace itself.
    Install,
}

struct Memory {
    shown: Shown,
    checked: i64,
    busy: bool,
    /// The version this process has already told the user about.
    announced: Option<String>,
}

static MEMORY: Mutex<Memory> = Mutex::new(Memory {
    shown: Shown::Quiet,
    checked: 0,
    busy: false,
    announced: None,
});

fn memory() -> std::sync::MutexGuard<'static, Memory> {
    MEMORY
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub fn shown() -> Shown {
    memory().shown.clone()
}

pub fn menu_label() -> &'static str {
    if matches!(shown(), Shown::Ready { .. }) {
        "Restart to Update"
    } else {
        "Check for Updates…"
    }
}

/// The rail's dot: a version is waiting, whether or not it has been downloaded.
pub fn announced() -> bool {
    matches!(shown(), Shown::Available { .. } | Shown::Ready { .. })
}

/// A newer release the window has not told the user about yet, in this process. The same
/// version is returned only once, so the hourly check does not repeat the alert.
pub fn announce() -> Option<String> {
    let mut memory = memory();
    let version = match &memory.shown {
        Shown::Available { version, .. } | Shown::Ready { version } => version.clone(),
        _ => return None,
    };
    if memory.announced.as_deref() == Some(version.as_str()) {
        return None;
    }
    memory.announced = Some(version.clone());
    Some(version)
}

pub fn current() -> &'static str {
    // `TINYCLIENT_UPDATE_AS=0.2.2` pretends this build is older, so the real GitHub feed can
    // be watched without publishing a release. A shipped app never sets it.
    static PINNED: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    PINNED
        .get_or_init(|| std::env::var("TINYCLIENT_UPDATE_AS").unwrap_or_else(|_| env!("CARGO_PKG_VERSION").to_owned()))
        .as_str()
}

/// The commit this build is from (`build.rs`), or empty when it was built without git.
pub fn commit() -> &'static str {
    env!("TINYCLIENT_COMMIT")
}

/// The commit as people read it next to the version: its first seven characters.
pub fn short_commit() -> Option<&'static str> {
    commit().get(..7)
}

/// This build's archive, as `.github/workflows/release.yml` names the unversioned copy. A build
/// with none cannot replace itself: it is told about a release and sent to its page.
pub fn archive_name() -> Option<&'static str> {
    archive_name_for(std::env::consts::OS, std::env::consts::ARCH)
}

fn archive_name_for(os: &str, arch: &str) -> Option<&'static str> {
    match (os, arch) {
        ("macos", "aarch64") => Some("tinyclient-macos.zip"),
        ("macos", "x86_64") => Some("tinyclient-macos-x86_64.zip"),
        ("linux", "x86_64") => Some("tinyclient-linux-x86_64.tar.gz"),
        ("linux", "aarch64") => Some("tinyclient-linux-aarch64.tar.gz"),
        ("windows", "x86_64") => Some("tinyclient-windows-x86_64.zip"),
        ("windows", "aarch64") => Some("tinyclient-windows-aarch64.zip"),
        _ => None,
    }
}

/// What a versioned copy of `name` ends in: `tinyclient-v0.9.0-macos.zip` for `tinyclient-macos.zip`.
fn archive_suffix(name: &str) -> &str {
    name.strip_prefix("tinyclient").unwrap_or(name)
}

/// Where a quit may write the new copy. See [`replaceable`].
/// Named profiles (such as `dev`) never self-update into a production release.
pub fn install_into() -> Option<PathBuf> {
    if protocol::profile().is_some() {
        return None;
    }
    archive_name()?;
    let exe = std::env::current_exe().ok()?;
    if !replaceable(&exe) {
        return None;
    }
    if cfg!(target_os = "macos") {
        // The swap renames the bundle, so it is the folder holding it that has to be writable.
        return mac_bundle(&exe).filter(|app| app.parent().is_some_and(writable));
    }
    let dir = exe.parent()?.to_owned();
    let sibling = |name: &str| dir.join(program(name)).is_file();
    (sibling("chatd") && sibling("mediad") && sibling("tinyclient-login") && writable(&dir)).then_some(dir)
}

/// Whether this user can put files in `dir`. A copy installed for everyone (Program Files, a
/// system package) is not: it is updated by downloading the installer, not in place.
fn writable(dir: &Path) -> bool {
    let probe = dir.join(format!(".tinyclient-write-probe-{}", std::process::id()));
    let made = fs::OpenOptions::new().write(true).create_new(true).open(&probe).is_ok();
    let _ = fs::remove_file(&probe);
    made
}

/// A tree under Cargo's `target/` is a development build and is never replaced. Neither is a copy
/// in the Nix store, which is read-only and changes only when Nix builds a new one
/// (`packaging/nix/package.nix`).
fn replaceable(exe: &Path) -> bool {
    !exe.components().any(|part| part.as_os_str() == "target") && !exe.starts_with("/nix/store")
}

fn program(name: &str) -> String {
    if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_owned()
    }
}

/// `…/tinyclient.app/Contents/MacOS/<exe>` → the `.app`.
fn mac_bundle(exe: &Path) -> Option<PathBuf> {
    let macos = exe.parent()?;
    if macos.file_name()? != "MacOS" {
        return None;
    }
    let contents = macos.parent()?;
    if contents.file_name()? != "Contents" {
        return None;
    }
    let app = contents.parent()?;
    (app.extension()? == "app").then(|| app.to_owned())
}

fn work_dir() -> PathBuf {
    protocol::support_dir().join("update")
}

/// Reads a download left from the last run, so the dot is there before the check answers.
pub fn recall() {
    let saved = read_state(&work_dir().join("state"));
    // What the last swap did, left by the script that ran after we quit.
    let swapped = fs::read_to_string(work_dir().join(SWAP_RESULT)).unwrap_or_default();
    let swapped_at = fs::metadata(work_dir().join(SWAP_RESULT)).and_then(|file| file.modified()).ok();
    let _ = fs::remove_file(work_dir().join(SWAP_RESULT));
    if let Some(version) = failed_swap(&swapped) {
        let mut memory = memory();
        // The day before the next try is counted from the swap that failed.
        memory.checked = swapped_at
            .and_then(|at| at.duration_since(UNIX_EPOCH).ok())
            .map_or_else(unix_now, |d| d.as_secs() as i64);
        memory.shown = Shown::Failed { version };
        let _ = write_state(&work_dir(), &memory.shown, &saved.page, memory.checked);
        return;
    }
    let mut memory = memory();
    memory.checked = saved.checked;
    memory.shown = still_shown(saved, payload_ready(&work_dir()).is_some(), current());
}

/// What the last run left to say, now that this copy is `current`. The version it named may be
/// this one, installed since: the next check would say so, but not while GitHub is out of reach
/// or the newest release has no archive for this machine yet, so it is not left to the check.
fn still_shown(saved: Saved, downloaded: bool, current: &str) -> Shown {
    match saved.shown {
        Shown::Available { version, .. } | Shown::Ready { version } | Shown::Failed { version } if !newer(&version, current) => Shown::Quiet,
        Shown::Ready { version } if !downloaded => Shown::Available { version, page: saved.page },
        other => other,
    }
}

/// Asks, and downloads when the policy says to. Safe to call while another check is running:
/// the second call leaves the state as it was.
pub fn pursue(policy: Policy) -> Shown {
    if protocol::profile().is_some() {
        return Shown::Quiet;
    }
    let automatic = match policy {
        Policy::Now { automatic } => automatic,
        Policy::Install => true,
    };
    {
        let mut memory = memory();
        // A phone's store owns its updates. Every other build asks, with or without an archive.
        if memory.busy || cfg!(any(target_os = "android", target_os = "ios")) {
            return memory.shown.clone();
        }
        memory.busy = true;
    }
    let outcome = fetch(automatic && install_into().is_some());
    let mut memory = memory();
    memory.busy = false;
    match outcome {
        Outcome::Unchanged => {}
        Outcome::Set {
            shown,
            checked,
            page,
        } => {
            memory.shown = shown;
            memory.checked = checked;
            let _ = write_state(&work_dir(), &memory.shown, &page, memory.checked);
        }
    }
    memory.shown.clone()
}

/// Forgets a downloaded copy and goes back to "available", so quitting does not install it.
/// The version we already found stays, so About can still offer Install.
pub fn discard_download() {
    let dir = work_dir();
    let _ = fs::remove_dir_all(dir.join("staged"));
    let _ = fs::remove_file(dir.join("incoming.part"));
    let mut memory = memory();
    if let Shown::Ready { version } = memory.shown.clone() {
        let page = read_state(&dir.join("state")).page;
        memory.shown = Shown::Available {
            version,
            page: page.clone(),
        };
        let _ = write_state(&dir, &memory.shown, &page, memory.checked);
    }
}

/// Set by Restart, just before it quits: the swap then opens tinyclient again. Any other quit,
/// a closed window among them, installs what is waiting and stays closed.
static REOPEN: AtomicBool = AtomicBool::new(false);

pub fn reopen_after_quit() {
    REOPEN.store(true, Ordering::Relaxed);
}

/// Starts the swap, which waits until this process has exited. Does nothing when no download
/// is waiting. Called at the start of quit, before chatd is asked to stop.
pub fn apply_on_quit() {
    let Shown::Ready { version } = shown() else {
        return;
    };
    let Some(dest) = install_into() else {
        return;
    };
    let Some(payload) = payload_ready(&work_dir()) else {
        return;
    };
    if cfg!(target_os = "macos") && dest.extension().and_then(|ext| ext.to_str()) != Some("app") {
        return;
    }
    let _ = spawn_swap(std::process::id(), &payload, &dest, &version, REOPEN.load(Ordering::Relaxed));
}

/// Whether `version` failed to install less than a day before `now`, so it is not fetched again
/// yet. `checked` is when it failed.
fn put_off(shown: &Shown, version: &str, checked: i64, now: i64) -> bool {
    matches!(shown, Shown::Failed { version: failed } if failed == version) && (0..RETRY_AFTER).contains(&(now - checked))
}

enum Outcome {
    Unchanged,
    Set {
        shown: Shown,
        checked: i64,
        page: String,
    },
}

fn fetch(download: bool) -> Outcome {
    let now = unix_now();
    let Some(body) = http_text(FEED, true) else {
        tracing::warn!(phase = "check", "updater failed");
        return Outcome::Unchanged;
    };
    let Some(release) = parse_release(&body) else {
        return Outcome::Unchanged;
    };
    // The compare is asked only for the same version: a newer one is offered without it.
    let compared = if cmp_version(&release.version, current()).is_eq() {
        compare(&release.tag, commit())
    } else {
        None
    };
    if !offered(&release.version, current(), compared.as_deref()) {
        let _ = fs::remove_dir_all(work_dir().join("staged"));
        return Outcome::Set {
            shown: Shown::Quiet,
            checked: now,
            page: release.page,
        };
    }
    if !download {
        return Outcome::Set {
            shown: Shown::Available {
                version: release.version.clone(),
                page: release.page.clone(),
            },
            checked: now,
            page: release.page,
        };
    }
    // Left as it is, `checked` too: the day runs from the failure, not from this look.
    if put_off(&shown(), &release.version, memory().checked, now) {
        return Outcome::Unchanged;
    }
    if let Shown::Ready { version } = shown() {
        if version == release.version && payload_ready(&work_dir()).is_some() {
            return Outcome::Set {
                shown: Shown::Ready { version },
                checked: now,
                page: release.page,
            };
        }
    }
    let page = release.page.clone();
    match stage(&release) {
        Ok(()) => Outcome::Set {
            shown: Shown::Ready {
                version: release.version,
            },
            checked: now,
            page,
        },
        Err(()) => Outcome::Set {
            shown: Shown::Failed {
                version: release.version,
            },
            checked: now,
            page,
        },
    }
}

struct Release {
    tag: String,
    version: String,
    page: String,
    archive: String,
    archive_url: String,
    sums_url: String,
}

fn stage(release: &Release) -> Result<(), ()> {
    let dir = work_dir();
    fs::create_dir_all(&dir).map_err(|_| ())?;
    let incoming = dir.join("incoming.part");
    let _ = fs::remove_file(&incoming);
    if http_file(&release.archive_url, &incoming).is_err() {
        tracing::warn!(phase = "download", "updater failed");
        return Err(());
    }
    let len = fs::metadata(&incoming).map_err(|_| ())?.len();
    if len == 0 || len > ARCHIVE_LIMIT {
        let _ = fs::remove_file(&incoming);
        return Err(());
    }
    let sums = http_text(&release.sums_url, false).ok_or(())?;
    let want = sum_for(&sums, &release.archive).ok_or(())?;
    let got = sha256_file(&incoming).map_err(|_| ())?;
    if !got.eq_ignore_ascii_case(want) {
        let _ = fs::remove_file(&incoming);
        tracing::warn!(phase = "verify", "updater failed");
        return Err(());
    }
    let staged = dir.join("staged");
    let _ = fs::remove_dir_all(&staged);
    fs::create_dir_all(&staged).map_err(|_| ())?;
    extract(&incoming, &staged)?;
    let _ = fs::remove_file(&incoming);
    if payload_ready(&dir).is_none() {
        let _ = fs::remove_dir_all(&staged);
        return Err(());
    }
    if cfg!(target_os = "macos") {
        let app = staged.join("tinyclient.app");
        if !codesign_ok(&app) {
            let _ = fs::remove_dir_all(&staged);
            return Err(());
        }
    }
    Ok(())
}

fn payload_ready(dir: &Path) -> Option<PathBuf> {
    let staged = dir.join("staged");
    if cfg!(target_os = "macos") {
        let app = staged.join("tinyclient.app");
        return (app.join("Contents/MacOS/tinyclient").is_file()
            && app.join("Contents/MacOS/chatd").is_file())
        .then_some(app);
    }
    // The Linux archive holds one `tinyclient` folder (`packaging/linux.sh`); the Windows zip is flat.
    let staged = if staged.join("tinyclient").is_dir() { staged.join("tinyclient") } else { staged };
    let tinyclient = staged.join(program("tinyclient"));
    let chatd = staged.join(program("chatd"));
    (tinyclient.is_file() && chatd.is_file()).then_some(staged)
}

fn extract(archive: &Path, into: &Path) -> Result<(), ()> {
    let status =
        if cfg!(target_os = "macos") && archive_name().is_some_and(|name| name.ends_with(".zip")) {
            Command::new("/usr/bin/ditto")
                .args(["-x", "-k"])
                .arg(archive)
                .arg(into)
                .status()
        } else {
            Command::new("tar")
                .args(["-xf"])
                .arg(archive)
                .arg("-C")
                .arg(into)
                .status()
        };
    status.map_err(|_| ())?.success().then_some(()).ok_or(())
}

fn codesign_ok(app: &Path) -> bool {
    Command::new("/usr/bin/codesign")
        .args(["--verify", "--deep", "--strict"])
        .arg(app)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn spawn_swap(pid: u32, payload: &Path, dest: &Path, version: &str, reopen: bool) -> io::Result<()> {
    let dir = work_dir();
    fs::create_dir_all(&dir)?;
    let result = dir.join(SWAP_RESULT);
    let _ = fs::remove_file(&result);
    if cfg!(windows) {
        let script = dir.join("apply.ps1");
        fs::write(&script, windows_script(pid, payload, dest, version, &result, reopen))?;
        let mut command = Command::new(windows_swap_program());
        hide_helper_console(&mut command).args(windows_swap_args(&script))
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()?;
        return Ok(());
    }
    let script = dir.join("apply.sh");
    let body = if cfg!(target_os = "macos") {
        mac_script(pid, payload, dest, version, &result, reopen)
    } else {
        unix_script(pid, payload, dest, version, &result, reopen)
    };
    fs::write(&script, body)?;
    // The inner shell is backgrounded at once, so it is reparented before we exit and is not
    // taken down with the window.
    let launch = format!(
        "/bin/sh {} >/dev/null 2>&1 &",
        shell_quote(&script.display().to_string())
    );
    Command::new("/bin/sh")
        .args(["-c", &launch])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()?;
    Ok(())
}

/// The new app is copied beside the old one, the old one is moved aside, and the new one takes
/// its name. The old app is put back if that fails, so a failure never leaves no app at all.
fn mac_script(pid: u32, payload: &Path, dest: &Path, version: &str, result: &Path, reopen: bool) -> String {
    r#"#!/bin/sh
set -u
dest=@DEST@
src=@SRC@
result=@RESULT@
version=@VERSION@
while kill -0 @PID@ 2>/dev/null; do sleep 0.2; done
sleep 0.5
ok=
rm -rf "$dest.new" "$dest.old"
if ditto "$src" "$dest.new" && mv "$dest" "$dest.old"; then
  if mv "$dest.new" "$dest"; then ok=1; rm -rf "$dest.old"; else mv "$dest.old" "$dest"; fi
fi
rm -rf "$dest.new"
if [ -n "$ok" ]; then printf 'updated %s\n' "$version" > "$result"; else printf 'failed %s the app could not be replaced\n' "$version" > "$result"; fi
@START@"#
        .replace("@START@", if reopen { "open \"$dest\"\n" } else { "" })
        .replace("@DEST@", &shell_quote(&dest.display().to_string()))
        .replace("@SRC@", &shell_quote(&payload.display().to_string()))
        .replace("@RESULT@", &shell_quote(&result.display().to_string()))
        .replace("@VERSION@", &shell_quote(version))
        .replace("@PID@", &pid.to_string())
}

/// As the Windows swap does: the old programs are moved aside first and put back if any step
/// fails, so a failure never leaves two versions side by side.
fn unix_script(pid: u32, payload: &Path, dest: &Path, version: &str, result: &Path, reopen: bool) -> String {
    r#"#!/bin/sh
set -u
dest=@DEST@
src=@SRC@
result=@RESULT@
version=@VERSION@
names='tinyclient chatd mediad tinyclient-login'
while kill -0 @PID@ 2>/dev/null; do sleep 0.2; done
sleep 0.5
ok=1
for n in $names; do if [ -e "$dest/$n" ]; then mv -f "$dest/$n" "$dest/$n.old" || ok=; fi; done
if [ -n "$ok" ]; then for n in $names; do mv -f "$src/$n" "$dest/$n" && chmod +x "$dest/$n" || ok=; done; fi
if [ -n "$ok" ]; then
  for n in $names; do rm -f "$dest/$n.old"; done
  printf 'updated %s\n' "$version" > "$result"
else
  for n in $names; do if [ -e "$dest/$n.old" ]; then rm -f "$dest/$n"; mv -f "$dest/$n.old" "$dest/$n"; fi; done
  printf 'failed %s the programs could not be replaced\n' "$version" > "$result"
fi
@START@"#
        .replace("@START@", if reopen { "\"$dest/tinyclient\" >/dev/null 2>&1 &\n" } else { "" })
        .replace("@DEST@", &shell_quote(&dest.display().to_string()))
        .replace("@SRC@", &shell_quote(&payload.display().to_string()))
        .replace("@RESULT@", &shell_quote(&result.display().to_string()))
        .replace("@VERSION@", &shell_quote(version))
        .replace("@PID@", &pid.to_string())
}

/// The file every swap leaves: `updated <version>`, or `failed <version> <why>`.
const SWAP_RESULT: &str = "swap-result";

/// The uninstall entry of the Inno Setup AppId in `packaging/windows/tinyclient.iss`. Windows
/// shows its version under Installed apps.
const WINDOWS_APP_KEY: &str =
    r"HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\{8C1B5E0A-4F3D-4C1E-9B7A-2D6E5F1A7C3B}_is1";

/// The version a failed swap was for, from [`SWAP_RESULT`].
fn failed_swap(result: &str) -> Option<String> {
    let mut words = result.split_whitespace();
    (words.next() == Some("failed")).then(|| words.next().map(str::to_owned)).flatten()
}

/// Runs after the window has quit. chatd, mediad and a sign-in window outlive it by a moment, and
/// Windows will not replace a running program, so it waits for everything started from this
/// folder and stops what is still there after 15 s. The old programs are moved aside first and
/// put back if any step fails, so a failure never leaves two versions side by side. After a
/// Restart, whatever happened, tinyclient opens again.
fn windows_script(pid: u32, payload: &Path, dest: &Path, version: &str, result: &Path, reopen: bool) -> String {
    let quoted = |text: &str| format!("'{}'", text.replace('\'', "''"));
    r#"$ErrorActionPreference = 'Stop'
$dest = @DEST@
$src = @SRC@
$result = @RESULT@
$names = 'tinyclient','chatd','mediad','tinyclient-login'
function Running { Get-Process -ErrorAction SilentlyContinue | Where-Object { $_.Path -and ((Split-Path $_.Path) -eq $dest) } }
Wait-Process -Id @PID@ -Timeout 30 -ErrorAction SilentlyContinue
$until = (Get-Date).AddSeconds(15)
while ((Running) -and ((Get-Date) -lt $until)) { Start-Sleep -Milliseconds 200 }
Running | Stop-Process -Force -ErrorAction SilentlyContinue
Start-Sleep -Milliseconds 300
try {
  foreach ($n in $names) { $d = Join-Path $dest "$n.exe"; if (Test-Path $d) { Move-Item -Force $d "$d.old" } }
  foreach ($n in $names) { Move-Item -Force (Join-Path $src "$n.exe") (Join-Path $dest "$n.exe") }
  foreach ($n in $names) { Remove-Item -Force -ErrorAction SilentlyContinue (Join-Path $dest "$n.exe.old") }
  if (Test-Path @KEY@) { Set-ItemProperty -Path @KEY@ -Name DisplayVersion -Value @VERSION@ -ErrorAction SilentlyContinue }
  Set-Content -Path $result -Value ('updated ' + @VERSION@)
} catch {
  foreach ($n in $names) {
    $d = Join-Path $dest "$n.exe"
    if (Test-Path "$d.old") { Remove-Item -Force -ErrorAction SilentlyContinue $d; Move-Item -Force "$d.old" $d -ErrorAction SilentlyContinue }
  }
  Set-Content -Path $result -Value ('failed ' + @VERSION@ + ' ' + $_.Exception.Message)
}
@START@"#
    .replace("@START@", if reopen { "Start-Process (Join-Path $dest 'tinyclient.exe')\n" } else { "" })
    .replace("@DEST@", &quoted(&dest.display().to_string()))
    .replace("@SRC@", &quoted(&payload.display().to_string()))
    .replace("@RESULT@", &quoted(&result.display().to_string()))
    .replace("@KEY@", &quoted(WINDOWS_APP_KEY))
    .replace("@VERSION@", &quoted(version))
    .replace("@PID@", &pid.to_string())
}

fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

/// Where the updater may talk to, and be sent on to: GitHub's API, its release pages, and the two
/// hosts it serves release files from. Anything else, in a link from the release or in a redirect,
/// is not followed.
const TRUSTED_HOSTS: [&str; 4] = ["api.github.com", "github.com", "objects.githubusercontent.com", "release-assets.githubusercontent.com"];
/// How many redirects one fetch follows. GitHub sends a release file through one or two.
const MAX_HOPS: u8 = 5;

/// An `https` address on a host the updater trusts, with no user name in it and no port other than
/// the default.
fn trusted_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains(['@', '\\', ' ']) {
        return false;
    }
    let host = authority.strip_suffix(":443").unwrap_or(authority);
    TRUSTED_HOSTS.iter().any(|trusted| host.eq_ignore_ascii_case(trusted))
}

/// What to do with a fetch's answer: it is the file, it sends us on, or it is refused.
#[derive(Debug, PartialEq, Eq)]
enum Hop {
    Done,
    Follow(String),
    Refuse,
}

/// A redirect is followed only to a trusted `https` address, and only so many times.
fn after(status: u32, redirect: &str, hops: u8) -> Hop {
    match status {
        200..=299 => Hop::Done,
        301 | 302 | 303 | 307 | 308 if hops < MAX_HOPS && trusted_url(redirect) => Hop::Follow(redirect.to_owned()),
        _ => Hop::Refuse,
    }
}

fn http_text(url: &str, api: bool) -> Option<String> {
    let scratch = work_dir().join(format!("fetch-{}.tmp", std::process::id()));
    fs::create_dir_all(work_dir()).ok()?;
    let got = curl(url, &scratch, if api { 20 } else { 60 }, api, 2 * 1024 * 1024);
    let bytes = got.and_then(|()| fs::read(&scratch));
    let _ = fs::remove_file(&scratch);
    let bytes = bytes.ok()?;
    if bytes.len() > 2 * 1024 * 1024 {
        return None;
    }
    String::from_utf8(bytes).ok()
}

fn http_file(url: &str, path: &Path) -> Result<(), ()> {
    curl(url, path, 180, false, ARCHIVE_LIMIT).map_err(|_| ())
}

/// Fetches `url` into `out`. Only `https`, to the hosts in [`TRUSTED_HOSTS`], at the first address
/// and at every redirect: curl is told not to follow any itself, so that each hop is looked at here
/// first. `--proto` and `--proto-redir` are a second line in curl.
fn curl(url: &str, out: &Path, seconds: u64, api: bool, limit: u64) -> io::Result<()> {
    let mut url = url.to_owned();
    for hops in 0..=MAX_HOPS {
        if !trusted_url(&url) {
            return Err(io::Error::other("the update is not at an address the updater trusts"));
        }
        let (status, redirect) = curl_once(&url, out, seconds, api, limit)?;
        match after(status, &redirect, hops) {
            Hop::Done => return Ok(()),
            Hop::Follow(next) => url = next,
            Hop::Refuse => return Err(io::Error::other("the update could not be fetched")),
        }
    }
    Err(io::Error::other("the update was redirected too many times"))
}

/// Flags for curl.exe. Zero opens a terminal on Windows when the app looks for an update.
pub(crate) fn helper_console_flags() -> u32 {
    0x0800_0000
}

fn windows_swap_program() -> &'static str {
    "powershell"
}

/// How the swap script is started. `Start-Process` detaches it, and both windows stay hidden.
/// `cmd /C start` opened a new console even when cmd itself had no window.
pub(crate) fn windows_swap_args(script: &Path) -> Vec<String> {
    let quoted = script.display().to_string().replace('\'', "''");
    vec![
        "-NoProfile".into(),
        "-WindowStyle".into(),
        "Hidden".into(),
        "-Command".into(),
        format!("Start-Process -WindowStyle Hidden powershell -ArgumentList '-NoProfile','-ExecutionPolicy','Bypass','-File','{quoted}'"),
    ]
}

fn hide_helper_console(command: &mut Command) -> &mut Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(helper_console_flags());
    }
    command
}

/// The proxy chosen in Settings, for what this process fetches itself: the update and the
/// Wikipedia summary. The window sets it whenever the settings arrive.
static PROXY: Mutex<Option<protocol::settings::ProxyConfig>> = Mutex::new(None);

pub fn set_proxy(config: protocol::settings::ProxyConfig) {
    *PROXY.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(config);
}

pub fn proxy() -> protocol::settings::ProxyConfig {
    PROXY.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone().unwrap_or_default()
}

/// What tells curl to follow that choice. "System" is curl's own reading of the environment.
/// A custom proxy that is not filled in names one that refuses, so nothing goes out directly.
fn proxy_args(config: &protocol::settings::ProxyConfig) -> Vec<String> {
    use protocol::settings::ProxyMode;
    match config.mode {
        ProxyMode::System => Vec::new(),
        ProxyMode::None => vec!["--noproxy".to_owned(), "*".to_owned()],
        ProxyMode::Custom => {
            // The proxy password is not stored in `ProxyConfig`, so passing `user@host:port`
            // without a password would fail closed and strand authenticated-proxy users from
            // receiving updates. Keep the system/env path when a username is configured.
            if config.user.as_deref().is_some_and(|u| !u.is_empty()) {
                return Vec::new();
            }
            let url = config.custom_url(None).ok().flatten().unwrap_or_else(|| "http://127.0.0.1:1".to_owned());
            vec!["--proxy".to_owned(), url]
        }
    }
}

/// One request, not following a redirect. Its status and where it sends us, if it does.
fn curl_once(url: &str, out: &Path, seconds: u64, api: bool, limit: u64) -> io::Result<(u32, String)> {
    let mut cmd = Command::new(if cfg!(windows) { "curl.exe" } else { "curl" });
    hide_helper_console(&mut cmd);
    cmd.args([
        "--fail",
        "--silent",
        "--show-error",
        "--proto",
        "=https",
        "--proto-redir",
        "=https",
        "--max-redirs",
        "0",
        "--max-time",
        &seconds.to_string(),
        "--max-filesize",
        &limit.to_string(),
        "--write-out",
        "%{response_code} %{redirect_url}",
    ]);
    cmd.args(proxy_args(&proxy()));
    cmd.arg("--user-agent")
        .arg(format!("tinyclient/{}", current()));
    if api {
        cmd.arg("--header")
            .arg("Accept: application/vnd.github+json");
    }
    cmd.arg("--output").arg(out);
    cmd.arg(url);
    cmd.stdin(std::process::Stdio::null());
    let output = cmd.output()?;
    if !output.status.success() {
        return Err(io::Error::other("the update could not be fetched"));
    }
    let said = String::from_utf8_lossy(&output.stdout);
    let (status, redirect) = said.trim().split_once(' ').unwrap_or((said.trim(), ""));
    let status = status.parse().map_err(|_| io::Error::other("the update could not be fetched"))?;
    Ok((status, redirect.to_owned()))
}

fn sha256_file(path: &Path) -> io::Result<String> {
    let mut file = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buf)?;
        if read == 0 {
            break;
        }
        hasher.update(&buf[..read]);
    }
    Ok(hex(&hasher.finalize()))
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(DIGITS[(byte >> 4) as usize] as char);
        out.push(DIGITS[(byte & 0xf) as usize] as char);
    }
    out
}

struct Saved {
    shown: Shown,
    page: String,
    checked: i64,
}

fn read_state(path: &Path) -> Saved {
    let text = fs::read_to_string(path).unwrap_or_default();
    parse_state(&text)
}

fn write_state(dir: &Path, shown: &Shown, page: &str, checked: i64) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    let (kind, version) = match shown {
        Shown::Quiet => ("quiet", String::new()),
        Shown::Available { version, .. } => ("available", version.clone()),
        Shown::Ready { version } => ("ready", version.clone()),
        Shown::Failed { version } => ("failed", version.clone()),
    };
    let text = format!("checked\t{checked}\nshown\t{kind}\nversion\t{version}\npage\t{page}\n");
    fs::write(dir.join("state"), text)
}

fn parse_state(text: &str) -> Saved {
    let mut checked = 0i64;
    let mut kind = String::new();
    let mut version = String::new();
    let mut page = RELEASES.to_owned();
    for line in text.lines() {
        let mut fields = line.split('\t');
        match (fields.next(), fields.next()) {
            (Some("checked"), Some(value)) => checked = value.parse().unwrap_or(0),
            (Some("shown"), Some(value)) => kind = value.to_owned(),
            (Some("version"), Some(value)) => version = value.to_owned(),
            (Some("page"), Some(value)) if value.starts_with("https://") => page = value.to_owned(),
            _ => {}
        }
    }
    let shown = match kind.as_str() {
        "available" if !version.is_empty() => Shown::Available {
            version,
            page: page.clone(),
        },
        "ready" if !version.is_empty() => Shown::Ready { version },
        "failed" if !version.is_empty() => Shown::Failed { version },
        _ => Shown::Quiet,
    };
    Saved {
        shown,
        page,
        checked,
    }
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// `latest` is a newer release than `current`. A pre-release is older than the same numbers
/// with no suffix. The leading `v` of a tag is ignored.
pub fn newer(latest: &str, current: &str) -> bool {
    cmp_version(latest, current).is_gt()
}

/// Whether `latest` is offered to this copy. A newer version always is. The same version is only
/// when GitHub's compare of the release's tag with this build's commit said `behind`: this build
/// is from before the tag. Anything else (the same commit, a build past the tag or off to the
/// side of it, a commit GitHub does not have, no answer) says nothing, as an older release does.
fn offered(latest: &str, current: &str, compared: Option<&str>) -> bool {
    newer(latest, current) || (cmp_version(latest, current).is_eq() && compared == Some("behind"))
}

/// GitHub's word for how `commit` stands to `tag`: `identical`, `ahead`, `behind` or `diverged`.
/// None without a commit, or when GitHub does not answer.
fn compare(tag: &str, commit: &str) -> Option<String> {
    let plain = |text: &str| {
        !text.is_empty() && text.len() <= 64 && text.chars().all(|c| c.is_ascii_alphanumeric() || "._-+".contains(c))
    };
    if !plain(tag) || !plain(commit) {
        return None;
    }
    // One commit per page: a build behind the tag has none of its own to list.
    let body = http_text(&format!("{COMPARE}/{tag}...{commit}?per_page=1"), true)?;
    compare_status(&body).map(str::to_owned)
}

/// The compare's top-level `status`. Each changed file has a `status` of its own, but never one
/// of these four words.
fn compare_status(json: &str) -> Option<&str> {
    let mut rest = json;
    while let Some(at) = rest.find("\"status\"") {
        rest = &rest[at..];
        if let Some(status) = json_string(rest, "status") {
            if ["identical", "ahead", "behind", "diverged"].contains(&status) {
                return Some(status);
            }
        }
        rest = &rest["\"status\"".len()..];
    }
    None
}

fn cmp_version(left: &str, right: &str) -> std::cmp::Ordering {
    let (left, right) = (split_version(left), split_version(right));
    let len = left.numbers.len().max(right.numbers.len());
    for index in 0..len {
        let order = left
            .numbers
            .get(index)
            .copied()
            .unwrap_or(0)
            .cmp(&right.numbers.get(index).copied().unwrap_or(0));
        if order.is_ne() {
            return order;
        }
    }
    match (&left.pre, &right.pre) {
        (None, None) => std::cmp::Ordering::Equal,
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (Some(left), Some(right)) => left.cmp(right),
    }
}

struct Version {
    numbers: Vec<u64>,
    pre: Option<String>,
}

fn split_version(text: &str) -> Version {
    let text = text.trim().trim_start_matches('v');
    let (numbers, pre) = text
        .split_once('-')
        .map(|(numbers, pre)| (numbers, Some(pre.to_owned())))
        .unwrap_or((text, None));
    Version {
        numbers: numbers
            .split('.')
            .map(|part| part.parse().unwrap_or(0))
            .collect(),
        pre,
    }
}

fn parse_release(json: &str) -> Option<Release> {
    release_for(json, archive_name())
}

/// `exact` is this build's archive. A build with none still learns the version and its page, and
/// is given no files.
fn release_for(json: &str, exact: Option<&str>) -> Option<Release> {
    if json.len() > 2 * 1024 * 1024 {
        return None;
    }
    let tag = json_string(json, "tag_name")?.to_owned();
    let version = tag.trim_start_matches('v').to_owned();
    if version.is_empty() || version.len() > 40 {
        return None;
    }
    let page = json_string(json, "html_url")
        .filter(|url| trusted_url(url))
        .unwrap_or(RELEASES)
        .to_owned();
    let Some(exact) = exact else {
        return Some(Release { tag, version, page, archive: String::new(), archive_url: String::new(), sums_url: String::new() });
    };
    let assets = asset_pairs(json);
    let suffix = archive_suffix(exact);
    let archive = assets
        .iter()
        .find(|(name, _)| name == exact)
        .or_else(|| assets.iter().find(|(name, _)| name.ends_with(suffix)))?;
    let sums = assets.iter().find(|(name, _)| name == "SHA256SUMS")?;
    Some(Release {
        tag,
        version,
        page,
        archive: archive.0.clone(),
        archive_url: archive.1.clone(),
        sums_url: sums.1.clone(),
    })
}

/// Asset name is the first `"name"` after `"assets"`, and after each download url: the
/// uploader object later in the same asset also has a `"name"`, and it is not the file.
fn asset_pairs(json: &str) -> Vec<(String, String)> {
    let mut pairs = Vec::new();
    let mut rest = json.split("\"assets\"").nth(1).unwrap_or("");
    while let Some(at) = rest.find("\"browser_download_url\"") {
        let url = json_string(&rest[at..], "browser_download_url").unwrap_or_default();
        let name = json_string(&rest[..at], "name").unwrap_or("").to_owned();
        if !name.is_empty() && trusted_url(url) {
            pairs.push((name, url.to_owned()));
        }
        rest = &rest[at + "\"browser_download_url\"".len()..];
    }
    pairs
}

fn sum_for<'a>(sums: &'a str, name: &str) -> Option<&'a str> {
    for line in sums.lines() {
        let mut parts = line.split_whitespace();
        let (Some(hash), Some(file)) = (parts.next(), parts.next()) else {
            continue;
        };
        let file = file.trim_start_matches('*');
        if file == name && hash.len() == 64 && hash.chars().all(|c| c.is_ascii_hexdigit()) {
            return Some(hash);
        }
    }
    None
}

fn json_string<'a>(json: &'a str, key: &str) -> Option<&'a str> {
    let pattern = format!("\"{key}\"");
    let at = json.find(&pattern)?;
    let after = json[at + pattern.len()..].trim_start();
    let after = after.strip_prefix(':')?.trim_start();
    let raw = after.strip_prefix('"')?;
    let end = raw.find('"')?;
    Some(&raw[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_update_swap_does_not_open_a_console() {
        let args = windows_swap_args(Path::new("apply.ps1"));
        assert!(!args.iter().any(|arg| arg == "start"), "start opens a new console");
        assert!(args.iter().any(|arg| arg == "Hidden"), "the swap window stays hidden");
    }

    #[test]
    fn the_update_is_fetched_the_way_the_proxy_setting_says() {
        use protocol::settings::{ProxyConfig, ProxyMode, ProxyScheme};
        let config = |mode, host: &str| ProxyConfig { mode, scheme: ProxyScheme::Socks5, host: host.to_owned(), port: 1080, user: None };
        assert!(proxy_args(&config(ProxyMode::System, "")).is_empty());
        assert_eq!(proxy_args(&config(ProxyMode::None, "")), ["--noproxy", "*"]);
        assert_eq!(proxy_args(&config(ProxyMode::Custom, "10.0.0.2")), ["--proxy", "socks5://10.0.0.2:1080"]);
        assert_eq!(proxy_args(&config(ProxyMode::Custom, "")), ["--proxy", "http://127.0.0.1:1"], "never direct");
    }

    #[test]
    fn an_update_check_does_not_open_a_console() {
        assert_eq!(
            helper_console_flags() & 0x0800_0000,
            0x0800_0000,
            "curl.exe opens a terminal when the app looks for an update"
        );
    }

    #[test]
    fn a_newer_release_is_newer_and_a_pre_release_is_not() {
        assert!(newer("0.3.0", "0.2.1"));
        assert!(newer("v0.3.0", "0.2.1"));
        assert!(!newer("0.2.1", "0.2.1"));
        assert!(!newer("0.2.0", "0.2.1"));
        assert!(!newer("0.3.0-beta", "0.3.0"));
        assert!(newer("0.3.0", "0.3.0-beta"));
        assert!(newer("0.3.0-beta.2", "0.3.0-beta.1"));
        assert!(newer("1.0", "0.9.9"));
    }

    #[test]
    fn the_same_version_is_offered_only_to_a_build_behind_the_tag() {
        assert!(offered("0.2.15", "0.2.15", Some("behind")));
        assert!(offered("v0.2.15", "0.2.15", Some("behind")));
        for compared in [None, Some("identical"), Some("ahead"), Some("diverged"), Some("nonsense")] {
            assert!(!offered("0.2.15", "0.2.15", compared));
        }
        // A newer release does not need the compare, and an older one is never offered by it.
        assert!(offered("0.2.16", "0.2.15", None));
        assert!(offered("0.2.16", "0.2.15", Some("ahead")));
        assert!(!offered("0.2.14", "0.2.15", Some("behind")));
        assert!(!offered("0.2.15-beta", "0.2.15", Some("behind")));
    }

    #[test]
    fn the_compare_status_is_the_top_level_one() {
        let json = r#"{
            "base_commit": {"commit": {"message": "Say \"status\": \"behind\" in a message"}},
            "status": "ahead",
            "ahead_by": 1,
            "files": [{"filename": "a.rs", "status": "modified"}]
        }"#;
        assert_eq!(compare_status(json), Some("ahead"));
        assert_eq!(compare_status(r#"{"status":"behind","behind_by":3}"#), Some("behind"));
        assert_eq!(compare_status(r#"{"files":[{"status":"modified"}]}"#), None);
        assert_eq!(compare_status(r#"{"message":"Not Found","status":"404"}"#), None);
    }

    #[test]
    fn a_compare_is_not_asked_without_a_plain_tag_and_commit() {
        assert_eq!(compare("v0.2.15", ""), None);
        assert_eq!(compare("v0.2.15/../x", "5d854b4"), None);
        assert_eq!(compare("", "5d854b4"), None);
    }

    #[test]
    fn the_build_commit_is_a_full_sha_or_nothing() {
        let sha = commit();
        assert!(sha.is_empty() || (sha.len() == 40 && sha.chars().all(|c| c.is_ascii_hexdigit())));
        assert_eq!(short_commit().map(str::len), (!sha.is_empty()).then_some(7));
    }

    #[test]
    fn the_release_json_picks_this_machines_archive_and_the_sums() {
        let json = r#"{
            "tag_name": "v0.9.0",
            "html_url": "https://github.com/TinyComms/tinyclient/releases/tag/v0.9.0",
            "author": {"html_url": "https://github.com/itz4blitz"},
            "assets": [
                {"name": "tinyclient-v0.9.0-macos.zip", "uploader": {"name": "not-the-file"}, "browser_download_url": "https://github.com/TinyComms/tinyclient/releases/download/v0.9.0/tinyclient-v0.9.0-macos.zip"},
                {"name": "tinyclient-macos.zip", "uploader": {"name": "not-the-file"}, "browser_download_url": "https://github.com/TinyComms/tinyclient/releases/download/v0.9.0/tinyclient-macos.zip"},
                {"name": "tinyclient-macos-x86_64.zip", "browser_download_url": "https://github.com/TinyComms/tinyclient/releases/download/v0.9.0/tinyclient-macos-x86_64.zip"},
                {"name": "tinyclient-linux-x86_64.tar.gz", "browser_download_url": "https://github.com/TinyComms/tinyclient/releases/download/v0.9.0/tinyclient-linux-x86_64.tar.gz"},
                {"name": "tinyclient-linux-aarch64.tar.gz", "browser_download_url": "https://github.com/TinyComms/tinyclient/releases/download/v0.9.0/tinyclient-linux-aarch64.tar.gz"},
                {"name": "tinyclient-windows-x86_64.zip", "browser_download_url": "https://github.com/TinyComms/tinyclient/releases/download/v0.9.0/tinyclient-windows-x86_64.zip"},
                {"name": "tinyclient-windows-aarch64.zip", "browser_download_url": "https://github.com/TinyComms/tinyclient/releases/download/v0.9.0/tinyclient-windows-aarch64.zip"},
                {"name": "SHA256SUMS", "browser_download_url": "https://github.com/TinyComms/tinyclient/releases/download/v0.9.0/SHA256SUMS"}
            ]
        }"#;
        let release = parse_release(json).expect("parsed");
        assert_eq!(release.tag, "v0.9.0");
        assert_eq!(release.version, "0.9.0");
        assert!(release.page.contains("/releases/tag/v0.9.0"));
        let name = archive_name().expect("this test machine has a release archive");
        assert_eq!(release.archive, name);
        assert!(release.archive_url.contains(name));
        assert!(release.sums_url.ends_with("SHA256SUMS"));
    }

    #[test]
    fn each_desktop_architecture_has_its_own_update_archive() {
        for (os, arch, archive) in [
            ("macos", "aarch64", "tinyclient-macos.zip"),
            ("macos", "x86_64", "tinyclient-macos-x86_64.zip"),
            ("linux", "x86_64", "tinyclient-linux-x86_64.tar.gz"),
            ("linux", "aarch64", "tinyclient-linux-aarch64.tar.gz"),
            ("windows", "x86_64", "tinyclient-windows-x86_64.zip"),
            ("windows", "aarch64", "tinyclient-windows-aarch64.zip"),
        ] {
            assert_eq!(archive_name_for(os, arch), Some(archive));
        }
        for (os, arch) in [("ios", "aarch64"), ("android", "aarch64"), ("windows", "x86"), ("linux", "riscv64")] {
            assert_eq!(archive_name_for(os, arch), None);
        }
    }

    #[test]
    fn new_architectures_prefer_stable_archives_and_use_their_own_versioned_fallback() {
        fn fixture(names: &[&str]) -> String {
            let assets = names.iter().map(|name| {
                format!(r#"{{"name":"{name}","browser_download_url":"https://github.com/TinyComms/tinyclient/releases/download/v2.0.0/{name}"}}"#)
            }).collect::<Vec<_>>().join(",");
            format!(r#"{{"tag_name":"v2.0.0","assets":[{assets}]}}"#)
        }
        for (os, arch, other, installer) in [
            ("macos", "x86_64", "tinyclient-macos.zip", "tinyclient-macos-x86_64.dmg"),
            ("windows", "aarch64", "tinyclient-windows-x86_64.zip", "tinyclient-windows-aarch64-setup.exe"),
        ] {
            let stable = archive_name_for(os, arch).unwrap();
            let versioned = format!("tinyclient-v2.0.0{}", archive_suffix(stable));
            let other_versioned = format!("tinyclient-v2.0.0{}", archive_suffix(other));
            let mut assets = vec![other, &other_versioned, installer, "SHA256SUMS"];
            assert!(release_for(&fixture(&assets), Some(stable)).is_none(), "{os} {arch}: no matching archive");
            assets.push(&versioned);
            let release = release_for(&fixture(&assets), Some(stable)).unwrap();
            assert_eq!(release.archive, versioned);
            assert!(release.archive_url.ends_with(&versioned));
            assets.push(stable);
            let release = release_for(&fixture(&assets), Some(stable)).unwrap();
            assert_eq!(release.archive, stable);
            assert!(release.archive_url.ends_with(stable));
            assert!(release.sums_url.ends_with("/SHA256SUMS"));
            assets.retain(|asset| *asset != "SHA256SUMS");
            assert!(release_for(&fixture(&assets), Some(stable)).is_none(), "{os} {arch}: no checksum file");
        }
    }

    #[test]
    fn only_https_on_github_and_its_release_hosts_is_trusted() {
        for good in [
            "https://api.github.com/repos/TinyComms/tinyclient/releases/latest",
            "https://github.com/TinyComms/tinyclient/releases/download/v1/x.zip",
            "https://objects.githubusercontent.com/github-production-release-asset/1?X-Amz=2",
            "https://release-assets.githubusercontent.com/github-production-release-asset/1",
            "https://GitHub.com/a",
            "https://github.com:443/a",
        ] {
            assert!(trusted_url(good), "{good}");
        }
        for bad in [
            "http://github.com/a",
            "ftp://github.com/a",
            "https://github.com.evil.example/a",
            "https://evil.example/github.com/a",
            "https://evilgithub.com/a",
            "https://notgithub.com/a",
            "https://raw.githubusercontent.com/a",
            "https://github.com@evil.example/a",
            "https://user:pw@github.com/a",
            "https://github.com:8443/a",
            "https://github.com\\@evil.example/a",
            "https://github.com evil.example/a",
            "https:///a",
            "//github.com/a",
            "github.com/a",
            "",
        ] {
            assert!(!trusted_url(bad), "{bad}");
        }
    }

    #[test]
    fn a_redirect_is_followed_only_to_a_trusted_https_host_and_only_so_far() {
        let release = "https://release-assets.githubusercontent.com/github-production-release-asset/1";
        assert_eq!(after(200, "", 0), Hop::Done);
        assert_eq!(after(302, release, 0), Hop::Follow(release.to_owned()));
        assert_eq!(after(301, "https://api.github.com/repositories/1/releases/latest", 1), Hop::Follow("https://api.github.com/repositories/1/releases/latest".to_owned()));
        // Off GitHub, down to http, or nowhere at all: refused.
        assert_eq!(after(302, "https://evil.example/x", 0), Hop::Refuse);
        assert_eq!(after(302, "http://github.com/x", 0), Hop::Refuse);
        assert_eq!(after(302, "", 0), Hop::Refuse);
        // A loop is cut off, and an error page is not a file.
        assert_eq!(after(302, release, MAX_HOPS), Hop::Refuse);
        assert_eq!(after(404, "", 0), Hop::Refuse);
        assert_eq!(after(304, release, 0), Hop::Refuse);
    }

    #[test]
    fn a_release_that_points_off_github_or_down_to_http_is_not_taken() {
        let archive = archive_name().expect("this test machine has a release archive");
        let release = |archive_url: &str, sums_url: &str| {
            format!(
                r#"{{"tag_name":"v2.0.0","html_url":"https://github.com/TinyComms/tinyclient/releases/tag/v2.0.0","assets":[
                {{"name":"{archive}","browser_download_url":"{archive_url}"}},
                {{"name":"SHA256SUMS","browser_download_url":"{sums_url}"}}]}}"#
            )
        };
        let good = "https://github.com/TinyComms/tinyclient/releases/download/v2.0.0";
        assert!(parse_release(&release(&format!("{good}/{archive}"), &format!("{good}/SHA256SUMS"))).is_some());
        for bad in ["https://example.invalid/a", "http://github.com/TinyComms/tinyclient/releases/download/v2.0.0/a", "https://github.com.evil.example/a"] {
            assert!(parse_release(&release(bad, &format!("{good}/SHA256SUMS"))).is_none(), "archive at {bad}");
            assert!(parse_release(&release(&format!("{good}/{archive}"), bad)).is_none(), "sums at {bad}");
        }
        // The page link falls back to the releases page rather than opening anywhere else.
        let elsewhere = release(&format!("{good}/{archive}"), &format!("{good}/SHA256SUMS")).replace("https://github.com/TinyComms/tinyclient/releases/tag/v2.0.0", "https://evil.example/");
        assert_eq!(parse_release(&elsewhere).unwrap().page, RELEASES);
    }

    #[test]
    fn the_updater_asks_github_where_the_repository_lives_now() {
        // Checked with `gh repo view`: the repository is owned by the TinyComms organization.
        for address in [FEED, COMPARE, RELEASES] {
            assert!(trusted_url(address) && address.contains("/TinyComms/tinyclient"), "{address}");
        }
    }

    /// Asks GitHub for real: the release feed and its checksums, through the redirects the real
    /// release assets are served by. `cargo test -p tinyclient --features gui -- --ignored live_`.
    #[test]
    #[ignore = "asks GitHub"]
    fn live_the_latest_release_and_its_sums_are_fetched_hop_by_hop() {
        let feed = http_text(FEED, true).expect("the release feed");
        let release = parse_release(&feed).expect("a release with this machine's archive");
        let sums = http_text(&release.sums_url, false).expect("the checksums, through GitHub's redirect");
        assert!(sum_for(&sums, &release.archive).is_some(), "{} is in SHA256SUMS", release.archive);
    }

    #[test]
    fn a_versioned_archive_is_used_when_the_stable_name_is_absent() {
        let suffix = archive_suffix(archive_name().unwrap());
        let json = format!(
            r#"{{"tag_name":"v2.0.0","html_url":"https://github.com/TinyComms/tinyclient/releases/tag/v2.0.0","assets":[
            {{"name":"tinyclient-v2.0.0{suffix}","browser_download_url":"https://github.com/TinyComms/tinyclient/releases/download/v2.0.0/archive"}},
            {{"name":"SHA256SUMS","browser_download_url":"https://github.com/TinyComms/tinyclient/releases/download/v0.9.0/SHA256SUMS"}}]}}"#
        );
        let release = parse_release(&json).expect("parsed");
        assert!(release.archive.ends_with(suffix));
    }

    #[test]
    fn the_checksum_line_names_the_archive() {
        let sums = "abc\n0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef  tinyclient-macos.zip\n";
        assert_eq!(
            sum_for(sums, "tinyclient-macos.zip"),
            Some("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef")
        );
        assert_eq!(sum_for(sums, "other"), None);
        assert_eq!(sum_for("dead beef", "tinyclient-macos.zip"), None);
    }

    #[test]
    fn a_version_installed_since_the_last_run_is_not_offered_again() {
        let left = |shown: &Shown, downloaded| still_shown(Saved { shown: shown.clone(), page: RELEASES.to_owned(), checked: 1 }, downloaded, "0.2.115");
        let available = |version: &str| Shown::Available { version: version.to_owned(), page: RELEASES.to_owned() };
        for version in ["0.2.115", "0.2.114"] {
            let version = version.to_owned();
            for shown in [available(&version), Shown::Ready { version: version.clone() }, Shown::Failed { version }] {
                assert_eq!(left(&shown, true), Shown::Quiet, "{shown:?}");
                assert_eq!(left(&shown, false), Shown::Quiet, "{shown:?}");
            }
        }
        // A later one is still waiting, downloaded or not.
        let later = "0.2.116".to_owned();
        assert_eq!(left(&available(&later), false), available(&later));
        assert_eq!(left(&Shown::Ready { version: later.clone() }, true), Shown::Ready { version: later.clone() });
        assert_eq!(left(&Shown::Ready { version: later.clone() }, false), available(&later));
        assert_eq!(left(&Shown::Failed { version: later.clone() }, false), Shown::Failed { version: later });
        assert_eq!(left(&Shown::Quiet, true), Shown::Quiet);
    }

    #[test]
    fn state_round_trips_and_a_broken_line_is_quiet() {
        let saved = parse_state(
            "checked\t100\nshown\tready\nversion\t0.9.0\npage\thttps://example.invalid/notes\n",
        );
        assert_eq!(saved.checked, 100);
        assert_eq!(
            saved.shown,
            Shown::Ready {
                version: "0.9.0".into()
            }
        );
        assert_eq!(saved.page, "https://example.invalid/notes");
        assert_eq!(parse_state("shown\tnope\n").shown, Shown::Quiet);
    }

    #[test]
    fn the_bundle_is_recognised_and_a_target_tree_or_the_nix_store_is_not_an_install() {
        let app = Path::new("/Applications/tinyclient.app/Contents/MacOS/tinyclient");
        assert_eq!(
            mac_bundle(app),
            Some(PathBuf::from("/Applications/tinyclient.app"))
        );
        assert_eq!(mac_bundle(Path::new("/usr/local/bin/tinyclient")), None);
        assert!(!replaceable(Path::new("/src/target/release/tinyclient")));
        assert!(!replaceable(Path::new(
            "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-tinyclient-0.2.5/lib/tinyclient/tinyclient"
        )));
        assert!(replaceable(Path::new(
            "/home/me/.local/lib/tinyclient/tinyclient"
        )));
    }

    #[test]
    fn the_windows_swap_waits_for_the_folder_rolls_back_and_reopens_only_after_a_restart() {
        let swap = |reopen| {
            windows_script(
                42,
                Path::new(r"C:\Users\o'brien\AppData\Roaming\tinyclient\update\staged"),
                Path::new(r"C:\Users\o'brien\AppData\Local\Programs\tinyclient"),
                "0.9.0",
                Path::new(r"C:\Users\o'brien\AppData\Roaming\tinyclient\update\swap-result"),
                reopen,
            )
        };
        // A closed window: the same swap, and nothing is started after it.
        let quiet = swap(false);
        assert!(!quiet.contains("Start-Process"));
        assert!(quiet.contains("Move-Item") && quiet.contains("'updated ' + '0.9.0'") && !quiet.contains('@'));
        let script = swap(true);
        assert_eq!(script.strip_suffix("Start-Process (Join-Path $dest 'tinyclient.exe')\n"), Some(quiet.as_str()));
        assert!(script.contains("Wait-Process -Id 42 "));
        assert!(script.contains(r"$dest = 'C:\Users\o''brien\AppData\Local\Programs\tinyclient'"));
        // What still runs from the folder is stopped before anything is moved.
        assert!(script.find("Stop-Process").unwrap() < script.find("Move-Item").unwrap());
        assert!(script.contains(r#""$d.old""#));
        assert!(script.contains("'failed ' + '0.9.0'"));
        assert!(script.contains("{8C1B5E0A-4F3D-4C1E-9B7A-2D6E5F1A7C3B}_is1"));
        // Reopening is outside the try, so it happens after a failure too.
        assert!(script.trim_end().ends_with("Start-Process (Join-Path $dest 'tinyclient.exe')"));
        assert!(!script.contains('@'));
    }

    #[test]
    fn a_failed_swap_is_read_back_and_a_good_one_is_not() {
        assert_eq!(failed_swap("failed 0.9.0 Access is denied."), Some("0.9.0".into()));
        assert_eq!(failed_swap("updated 0.9.0"), None);
        assert_eq!(failed_swap(""), None);
        // What the macOS and Linux swaps write.
        assert_eq!(failed_swap("failed 0.9.0 the app could not be replaced\n"), Some("0.9.0".into()));
    }

    #[test]
    fn the_mac_and_linux_swaps_reopen_only_after_a_restart() {
        let (src, dest, result) = (Path::new("/tmp/o'brien/staged/tinyclient.app"), Path::new("/Applications/tinyclient.app"), Path::new("/tmp/o'brien/swap-result"));
        let mac = |reopen| mac_script(42, src, dest, "0.9.0", result, reopen);
        assert_eq!(mac(true).strip_suffix("open \"$dest\"\n"), Some(mac(false).as_str()));
        assert!(!mac(false).contains("open "));
        let (src, dest) = (Path::new("/tmp/o'brien/staged"), Path::new("/home/o'brien/.local/lib/tinyclient"));
        let linux = |reopen| unix_script(42, src, dest, "0.9.0", result, reopen);
        assert_eq!(linux(true).strip_suffix("\"$dest/tinyclient\" >/dev/null 2>&1 &\n"), Some(linux(false).as_str()));
        assert!(!linux(false).contains("2>&1 &"));
        for script in [mac(false), linux(false)] {
            assert!(script.contains("while kill -0 42 2>/dev/null"));
            assert!(script.contains(r"src='/tmp/o'\''brien/staged") && script.contains(r"result='/tmp/o'\''brien/swap-result'"));
            assert!(script.contains("version='0.9.0'") && !script.contains('@'));
        }
    }

    #[test]
    fn the_mac_and_linux_swaps_put_the_old_copy_back_and_say_what_happened() {
        let result = Path::new("/tmp/swap-result");
        let mac = mac_script(42, Path::new("/tmp/staged/tinyclient.app"), Path::new("/Applications/tinyclient.app"), "0.9.0", result, true);
        // The old app is never removed before the new one is whole beside it.
        assert!(!mac.contains("rm -rf \"$dest\"\n") && !mac.contains("rm -rf \"$dest\";"));
        assert!(mac.find("ditto \"$src\" \"$dest.new\"").unwrap() < mac.find("mv \"$dest\" \"$dest.old\"").unwrap());
        assert!(mac.contains("else mv \"$dest.old\" \"$dest\"; fi"));
        let linux = unix_script(42, Path::new("/tmp/staged"), Path::new("/opt/tinyclient"), "0.9.0", result, true);
        assert!(linux.find("mv -f \"$dest/$n\" \"$dest/$n.old\"").unwrap() < linux.find("mv -f \"$src/$n\" \"$dest/$n\"").unwrap());
        assert!(linux.contains("rm -f \"$dest/$n\"; mv -f \"$dest/$n.old\" \"$dest/$n\""));
        for script in [mac, linux] {
            assert!(!script.contains("set -e"), "a failed step is handled, not left where it fell");
            assert!(script.contains("printf 'updated %s\\n' \"$version\" > \"$result\""));
            assert!(script.contains("printf 'failed %s the "));
        }
    }

    /// A process that has already ended, so a swap script does not wait for it.
    #[cfg(unix)]
    fn ended() -> u32 {
        let mut child = Command::new("/bin/sh").args(["-c", ":"]).spawn().unwrap();
        child.wait().unwrap();
        child.id()
    }

    /// Runs the generated Linux swap for real, in folders of its own.
    #[cfg(unix)]
    #[test]
    fn the_linux_swap_replaces_the_programs_or_puts_every_old_one_back() {
        let names = ["tinyclient", "chatd", "mediad", "tinyclient-login"];
        let run = |tag: &str, staged: &[&str]| {
            let root = std::env::temp_dir().join(format!("tinyclient-swap-{tag}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            let (src, dest) = (root.join("staged"), root.join("o'brien app"));
            fs::create_dir_all(&src).unwrap();
            fs::create_dir_all(&dest).unwrap();
            for name in names {
                fs::write(dest.join(name), "old").unwrap();
            }
            for name in staged {
                fs::write(src.join(name), "new").unwrap();
            }
            fs::write(root.join("apply.sh"), unix_script(ended(), &src, &dest, "0.9.0", &root.join(SWAP_RESULT), false)).unwrap();
            assert!(Command::new("/bin/sh").arg(root.join("apply.sh")).status().unwrap().success());
            let result = fs::read_to_string(root.join(SWAP_RESULT)).unwrap();
            let held: Vec<String> = names.iter().map(|name| fs::read_to_string(dest.join(name)).unwrap()).collect();
            let files = fs::read_dir(&dest).unwrap().count();
            let _ = fs::remove_dir_all(&root);
            (result, held, files)
        };
        let (result, held, files) = run("good", &names);
        assert_eq!(result, "updated 0.9.0\n");
        assert!(held.iter().all(|text| text == "new") && files == 4);
        // Two programs are missing from the download: the two that did move are taken out again.
        let (result, held, files) = run("bad", &names[..2]);
        assert_eq!(failed_swap(&result), Some("0.9.0".into()));
        assert!(held.iter().all(|text| text == "old") && files == 4);
    }

    /// Runs the generated macOS swap for real, in folders of its own. It needs `ditto`.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_mac_swap_replaces_the_app_or_leaves_the_old_one() {
        let run = |tag: &str, staged: bool| {
            let root = std::env::temp_dir().join(format!("tinyclient-swap-{tag}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            let (src, dest) = (root.join("staged/tinyclient.app"), root.join("o'brien/tinyclient.app"));
            fs::create_dir_all(dest.join("Contents/MacOS")).unwrap();
            fs::write(dest.join("Contents/MacOS/tinyclient"), "old").unwrap();
            if staged {
                fs::create_dir_all(src.join("Contents/MacOS")).unwrap();
                fs::write(src.join("Contents/MacOS/tinyclient"), "new").unwrap();
            }
            fs::write(root.join("apply.sh"), mac_script(ended(), &src, &dest, "0.9.0", &root.join(SWAP_RESULT), false)).unwrap();
            assert!(Command::new("/bin/sh").arg(root.join("apply.sh")).status().unwrap().success());
            let result = fs::read_to_string(root.join(SWAP_RESULT)).unwrap();
            let held = fs::read_to_string(dest.join("Contents/MacOS/tinyclient")).unwrap();
            let beside = fs::read_dir(dest.parent().unwrap()).unwrap().count();
            let _ = fs::remove_dir_all(&root);
            (result, held, beside)
        };
        assert_eq!(run("mac-good", true), ("updated 0.9.0\n".to_owned(), "new".to_owned(), 1));
        let (result, held, beside) = run("mac-bad", false);
        assert_eq!((failed_swap(&result), held.as_str(), beside), (Some("0.9.0".into()), "old", 1));
    }

    #[test]
    fn a_failed_version_is_left_alone_for_a_day_and_no_other_is() {
        let failed = Shown::Failed { version: "0.9.0".into() };
        let day = 24 * 60 * 60;
        assert!(put_off(&failed, "0.9.0", 1_000, 1_000));
        assert!(put_off(&failed, "0.9.0", 1_000, 1_000 + day - 1));
        assert!(!put_off(&failed, "0.9.0", 1_000, 1_000 + day));
        // A newer release is tried at once, and so is anything that did not fail.
        assert!(!put_off(&failed, "0.9.1", 1_000, 1_001));
        assert!(!put_off(&Shown::Ready { version: "0.9.0".into() }, "0.9.0", 1_000, 1_001));
        assert!(!put_off(&Shown::Quiet, "0.9.0", 1_000, 1_001));
        // A clock set back does not hold the update for longer than a day.
        assert!(!put_off(&failed, "0.9.0", 1_000, 999));
    }

    #[test]
    fn a_build_with_no_archive_still_learns_of_the_release() {
        let json = r#"{"tag_name":"v2.0.0","html_url":"https://github.com/TinyComms/tinyclient/releases/tag/v2.0.0","assets":[
            {"name":"tinyclient-linux-x86_64.tar.gz","browser_download_url":"https://github.com/TinyComms/tinyclient/releases/download/v2.0.0/tinyclient-linux-x86_64.tar.gz"},
            {"name":"tinyclient-linux-aarch64.tar.gz","browser_download_url":"https://github.com/TinyComms/tinyclient/releases/download/v2.0.0/tinyclient-linux-aarch64.tar.gz"},
            {"name":"SHA256SUMS","browser_download_url":"https://github.com/TinyComms/tinyclient/releases/download/v2.0.0/SHA256SUMS"}]}"#;
        // No archive is made for this build: the version and the page to send it to, and no file.
        let release = release_for(json, None).expect("a release to tell the user about");
        assert_eq!((release.version.as_str(), release.archive_url.as_str()), ("2.0.0", ""));
        assert!(release.page.ends_with("/releases/tag/v2.0.0"));
        // The arm64 Linux archive is taken by its own name, not the x86_64 one before it.
        let release = release_for(json, Some("tinyclient-linux-aarch64.tar.gz")).expect("parsed");
        assert!(release.archive_url.ends_with("/tinyclient-linux-aarch64.tar.gz"));
        assert_eq!(archive_suffix("tinyclient-linux-aarch64.tar.gz"), "-linux-aarch64.tar.gz");
        // With an archive name, a release that has not got that file yet is still not taken.
        assert!(release_for(json, Some("tinyclient-macos.zip")).is_none());
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn a_download_is_found_flat_or_inside_the_linux_archives_folder() {
        let dir = std::env::temp_dir().join(format!("tinyclient-payload-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(payload_ready(&dir), None);
        // The Linux .tar.gz: `tinyclient/tinyclient`, `tinyclient/chatd`.
        let folder = dir.join("staged").join("tinyclient");
        fs::create_dir_all(&folder).unwrap();
        for name in ["tinyclient", "chatd"] {
            fs::write(folder.join(program(name)), "").unwrap();
        }
        assert_eq!(payload_ready(&dir), Some(folder.clone()));
        // The Windows zip: the programs at the top.
        fs::remove_dir_all(&folder).unwrap();
        for name in ["tinyclient", "chatd"] {
            fs::write(dir.join("staged").join(program(name)), "").unwrap();
        }
        assert_eq!(payload_ready(&dir), Some(dir.join("staged")));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_folder_this_user_can_write_is_writable_and_the_probe_is_gone() {
        let dir = std::env::temp_dir().join(format!("tinyclient-writable-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        assert!(writable(&dir));
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
        let _ = fs::remove_dir_all(&dir);
        assert!(!writable(&dir));
    }

    #[test]
    fn a_sha256_of_known_bytes_matches() {
        let dir =
            std::env::temp_dir().join(format!("tinyclient-update-test-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("bytes");
        fs::write(&path, b"abc").unwrap();
        // The well-known SHA-256 of the three bytes `abc`.
        assert_eq!(
            sha256_file(&path).unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
