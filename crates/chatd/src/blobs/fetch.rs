//! One download: which hosts a network's files may come from, who may be handed the session's
//! headers, and the bytes going from the socket to a file through one fixed buffer.

use crate::adapters::{Command, Download, Refusal};
use protocol::{AccountKey, MediaFile, MediaKind, Network};
use std::io::{Read, Write};
use std::path::Path;
use std::sync::mpsc::{channel, Sender};
use std::time::Duration;

/// How long an adapter has to say where a file is.
const ANSWER: Duration = Duration::from_secs(30);
/// Bytes held of a file at any moment.
pub const BUFFER: usize = 64 * 1024;

const MB: u64 = 1024 * 1024;

/// What a host may be sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trust {
    /// The address alone. Signed addresses carry their own proof.
    Open,
    /// The address and the headers the adapter adds from the session.
    Session,
}

/// The hosts files are fetched from. Nothing else is ever contacted, whatever an adapter or a
/// message says.
pub struct Hosts {
    /// Hosts a test or the demo serves files from, over plain HTTP.
    pub local: Vec<(String, Trust)>,
}

/// A host that is `name` or ends in `.name`.
pub(super) fn under(host: &str, name: &str) -> bool {
    host == name || host.strip_suffix(name).is_some_and(|rest| rest.ends_with('.'))
}

/// A Slack workspace file (`/files-pri/`, `/files-tmb/`), not a public avatar or emoji.
fn slack_workspace_file(url: &str) -> bool {
    url.contains("/files-pri/") || url.contains("/files-tmb/")
}

impl Hosts {
    pub(super) fn trust(&self, network: Network, url: &str) -> Option<Trust> {
        self.trust_for(None, network, url)
    }

    pub(super) fn trust_for(&self, account: Option<&AccountKey>, network: Network, url: &str) -> Option<Trust> {
        let (secure, host) = host_of(url)?;
        // Files on a Tiny server are fetched with that server's bearer. This is before the
        // local-host shortcut, so a test server on 127.0.0.1 still asks Download. The adapter
        // attaches the bearer only when the address is its own.
        // The same for Mattermost, whose files are on the user's own server: the adapter adds the
        // session only to an address under that server's.
        if network == Network::Tiny {
            return Some(Trust::Session);
        }
        if network == Network::Mattermost {
            // Mattermost refuses cleartext HTTP over the open internet; local/private/test hosts
            // stay allowed, and the adapter still checks `same_server` before adding its bearer.
            if secure || protocol::reach(url) != protocol::Reach::Open || self.local.iter().any(|(local, _)| *local == host) {
                return Some(Trust::Session);
            }
            return None;
        }
        if let Some((_, trust)) = self.local.iter().find(|(local, _)| *local == host) {
            // A workspace file on the test server needs the session, the same as files.slack.com.
            // Avatars and emoji on that server stay open.
            if network == Network::Slack && *trust == Trust::Open && slack_workspace_file(url) {
                return Some(Trust::Session);
            }
            return Some(*trust);
        }
        if !secure {
            return None;
        }
        let (open, session): (&[&str], &[&str]) = match network {
            // The CDN and the media proxy. Their addresses are signed and expire.
            // Discord's own GIF search answers with media on its provider's host (Klipy, and
            // older answers on Tenor's).
            Network::Discord => (&["cdn.discordapp.com", "discordapp.net", "klipy.com", "media.tenor.com"], &[]),
            // Avatars, emoji, unfurled images, and GIF picker thumbnails (GIPHY/Tenor) are public;
            // workspace files need the session's token.
            Network::Slack => (&["slack-edge.com", "slack-imgs.com", "slack-files.com", "giphy.com", "media.tenor.com"], &["files.slack.com"]),
            // Scoped strictly to this Teams account's cloud (Worldwide, GCC High, DoD, China),
            // never expanded globally.
            Network::Teams => {
                let ep = account
                    .map(crate::adapters::teams::cloud_for)
                    .unwrap_or_default()
                    .endpoints();
                (ep.fetch_open, ep.fetch_session)
            }
            Network::Telegram => (&[], &[]),
            // Attachments are encrypted end to end: the adapter fetches and opens them itself.
            Network::Signal => (&[], &[]),
            // Media is encrypted for the phone. The adapter fetches it itself, later.
            Network::Messages => (&[], &[]),
            // Already returned above, before the local-host shortcut. Kept so the match is complete.
            Network::Tiny => (&[], &[]),
            // Returned above, with Tiny.
            Network::Mattermost => (&[], &[]),
        };
        if session.iter().any(|name| under(&host, name)) {
            Some(Trust::Session)
        } else if open.iter().any(|name| under(&host, name)) {
            Some(Trust::Open)
        } else {
            None
        }
    }
}

/// Whether an address is `https`, and its host in lower case. `None` for anything that is not
/// a plain host name: a user part, a bracketed address, an odd character.
pub(super) fn host_of(url: &str) -> Option<(bool, String)> {
    let (scheme, rest) = url.split_once("://")?;
    let secure = match scheme {
        "https" => true,
        "http" => false,
        _ => return None,
    };
    let authority = rest.split(['/', '?', '#']).next()?;
    let host = match authority.rsplit_once(':') {
        Some((host, port)) if port.bytes().all(|digit| digit.is_ascii_digit()) => host,
        Some(_) => return None,
        None => authority,
    };
    let plain = !host.is_empty() && host.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'.' || c == b'-');
    plain.then(|| (secure, host.to_ascii_lowercase()))
}

/// The most bytes a file of this kind may be. A body that says it is larger, or turns out to
/// be, is refused.
pub fn cap(file: &MediaFile, cache: u64) -> u64 {
    // What the network said the size is, with room for it being a little off.
    let declared = match file.bytes {
        0 => 0,
        bytes => bytes + bytes / 8 + 64 * 1024,
    };
    let cap = match file.kind {
        MediaKind::Avatar | MediaKind::Icon | MediaKind::Emoji => MB,
        // A thumbnail, or an original the network gave a size for.
        MediaKind::Image => declared.max(8 * MB),
        MediaKind::Video | MediaKind::Gif | MediaKind::Audio | MediaKind::File if declared > 0 => declared,
        MediaKind::Video | MediaKind::Gif | MediaKind::Audio | MediaKind::File => 100 * MB,
    };
    cap.min(cache)
}

pub fn agent() -> ureq::Agent {
    crate::adapters::net::apply_proxy(ureq::Agent::config_builder())
        .tls_config(crate::tls::config())
        .timeout_connect(Some(Duration::from_secs(10)))
        .timeout_recv_response(Some(Duration::from_secs(30)))
        // A large file on a slow line is still one download, so no limit on the whole call.
        .timeout_recv_body(Some(Duration::from_secs(600)))
        // A redirect could lead anywhere, so none is followed here: `get` follows one itself,
        // and only to a host it would have asked in the first place.
        .max_redirects(0)
        .max_redirects_will_error(false)
        .http_status_as_error(false)
        .max_idle_connections(IDLE)
        // The same browser the session's other requests name; a second identity stands out.
        .user_agent(crate::adapters::net::browser())
        .build()
        .into()
}

/// Connections kept open between downloads: one per worker.
const IDLE: usize = super::IN_FLIGHT;

enum Failed {
    /// 403 or 404: the address has expired, or was never good.
    Gone(u16),
    Other(String),
}

/// Asks the account's adapter where the file is now and what the session adds.
fn ask(adapter: Option<&Sender<Command>>, id: &str, url: &str) -> Result<Download, String> {
    let adapter = adapter.ok_or("The account is not connected.")?;
    let (reply, answer) = channel();
    let command = Command::Download {
        id: id.to_owned(),
        url: url.to_owned(),
        reply,
    };
    adapter.send(command).map_err(|_| "The account is not connected.")?;
    match answer.recv_timeout(ANSWER) {
        Ok(Ok(download)) => Ok(download),
        Ok(Err(Refusal::Refused(why))) => Err(why),
        Ok(Err(Refusal::Unsupported)) => Err("This network's files cannot be fetched yet.".to_owned()),
        Err(_) => Err("The network did not answer.".to_owned()),
    }
}

/// What one download needs to know.
pub struct Want<'a> {
    pub account: Option<&'a AccountKey>,
    pub network: Network,
    pub file: &'a MediaFile,
    /// The address the adapter registered.
    pub url: &'a str,
    pub adapter: Option<&'a Sender<Command>>,
    /// Where the bytes go while they arrive. The caller renames it once it is whole.
    pub part: &'a Path,
    pub cap: u64,
    /// When set, sends `Range: bytes=0-(max_bytes-1)`, accepts HTTP 206 or 200, and stops
    /// cleanly after `max_bytes` bytes (for inline text/code attachment previews).
    pub max_bytes: Option<u64>,
    /// Underlying media id to pass to `Command::Download` when renewing an expiring URL for a
    /// `head:` preview entry.
    pub renew_id: Option<&'a str>,
    /// Other files of the account waiting to be fetched, as `(id, address)`, read only when
    /// an address has to be renewed.
    pub also: &'a dyn Fn() -> Vec<(String, String)>,
    /// A byte window, inclusive start and exclusive end. Absent reads the whole file.
    pub span: Option<(u64, u64)>,
}

/// `Range` for a window `[start, end)`. None when the window is empty.
pub fn range_header(start: u64, end: u64) -> Option<String> {
    (end > start).then(|| format!("bytes={start}-{}", end - 1))
}

/// True for an address that says of itself that it has run out, so asking it is a wasted
/// request: Discord signs attachment addresses with `ex`, the time they end, in hex.
fn run_out(network: Network, url: &str) -> bool {
    if network != Network::Discord {
        return false;
    }
    let ends = url.split(['?', '&']).find_map(|part| i64::from_str_radix(part.strip_prefix("ex=")?, 16).ok());
    ends.is_some_and(|ends| ends < crate::hub::now() + 60)
}

/// Asks the adapter for a fresh address for a file whose own has run out. Every other waiting
/// file whose address has run out too is asked about first, so the adapter can renew them in
/// one request to the network and record them (`Context::media_refreshed`); their answers are
/// not waited for.
fn renew(want: &Want) -> Result<Download, String> {
    let target_id = want.renew_id.unwrap_or(&want.file.id);
    if let Some(adapter) = want.adapter {
        let others = (want.also)();
        for (id, url) in others.into_iter().filter(|(id, url)| *id != target_id && *id != want.file.id && run_out(want.network, url)) {
            let (reply, _) = channel();
            let _ = adapter.send(Command::Download { id, url, reply });
        }
    }
    ask(want.adapter, target_id, want.url)
}

fn expects_image(kind: MediaKind) -> bool {
    matches!(kind, MediaKind::Avatar | MediaKind::Icon | MediaKind::Emoji | MediaKind::Image)
}

fn binary_picture(head: &[u8]) -> bool {
    matches!(sniff(head), Sniffed::Png | Sniffed::Jpeg | Sniffed::Webp | Sniffed::Gif)
}

/// Redirects followed for one file. Each one must lead to a host of the same network.
const REDIRECTS: usize = 3;

/// Where a redirect leads: an address of its own, or a path on the host that sent it.
pub(crate) fn redirected(from: &str, location: &str) -> Option<String> {
    if location.starts_with("https://") || location.starts_with("http://") {
        return Some(location.to_owned());
    }
    let (scheme, rest) = from.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    location.starts_with('/').then(|| format!("{scheme}://{authority}{location}"))
}

/// The scheme, host and port of an address.
fn origin(url: &str) -> Option<&str> {
    let end = url.find("://")? + 3;
    Some(&url[..end + url[end..].find(['/', '?', '#']).unwrap_or(url.len() - end)])
}

/// One GET, streamed into `want.part`. Headers go only to a host this network's sessions are for.
///
/// A redirect is followed only to another host this network serves files from, checked the same
/// way as the first: Slack answers some avatar addresses with the address of the picture.
/// Anything else a redirect names is refused unasked.
fn get(hosts: &Hosts, agent: &ureq::Agent, want: &Want, from: &Download, buffer: &mut [u8]) -> Result<u64, Failed> {
    let elsewhere = || Failed::Other(format!("{} does not serve files from that address.", want.network.label()));
    let mut url = from.url.clone();
    let mut hops = 0;
    let mut response = loop {
        let Some(trust) = hosts.trust_for(want.account, want.network, &url) else {
            // The host alone, for the log: it is how a wrong guess about a network gets found.
            let host = url.split("://").nth(1).and_then(|rest| rest.split(['/', '?', '#']).next()).unwrap_or("?");
            tracing::warn!("chatd: {}: a file was at or moved to {host}, which is not on the list", want.network.label());
            return Err(elsewhere());
        };
        let mut request = agent.get(&url);
        let ranged = want.max_bytes.filter(|&limit| limit > 0 && from.sealed.is_none());
        if let Some(limit) = ranged {
            request = request.header("Range", &format!("bytes=0-{}", limit.saturating_sub(1)));
        }
        // Self-hosted servers (Tiny, Mattermost) can be any host, so a redirect could lead
        // anywhere (SSRF or bearer leak). Headers stay with the origin the adapter approved, and
        // 3xx redirects are refused outright, matching `tiny.rs` and `mattermost/api.rs`.
        let self_hosted = matches!(want.network, Network::Tiny | Network::Mattermost);
        let same_server = !self_hosted || origin(&url).is_some_and(|to| Some(to) == origin(&from.url));
        if trust == Trust::Session && same_server {
            for (name, value) in &from.headers {
                request = request.header(name.as_str(), value.as_str());
            }
        }
        if let Some(range) = want.span.and_then(|(start, end)| range_header(start, end)) {
            request = request.header("Range", range.as_str());
        }
        let response = request.call().map_err(|err| Failed::Other(format!("The download failed: {err}.")))?;
        match response.status().as_u16() {
            200 => break response,
            206 if ranged.is_some() || want.span.is_some() => break response,
            gone @ (403 | 404) => return Err(Failed::Gone(gone)),
            moved @ (301 | 302 | 303 | 307 | 308) if !self_hosted && hops < REDIRECTS => {
                let location = response.headers().get("location").and_then(|value| value.to_str().ok());
                url = location.and_then(|location| redirected(&url, location)).ok_or_else(|| Failed::Other(format!("The server answered {moved}.")))?;
                hops += 1;
            }
            other => return Err(Failed::Other(format!("The server answered {other}."))),
        }
    };
    let ranged = want.max_bytes.filter(|&limit| limit > 0 && from.sealed.is_none());
    let body = response.body();
    let mime = body.mime_type().unwrap_or("").to_ascii_lowercase();
    // A sign-in page where a file should be is the usual way a session shows it has ended. A
    // sealed file is opaque bytes on the wire whatever it is; its type is checked once opened.
    let image = expects_image(want.file.kind) && from.sealed.is_none();
    let binary = image && want.network == Network::Tiny && mime == "application/octet-stream" && want.span.is_none();
    if mime == "text/html" || (image && !binary && !mime.starts_with("image/")) {
        return Err(Failed::Other(format!("The server sent {mime:?}, not the file.")));
    }
    let too_large = || Failed::Other(format!("The file is larger than {} MB.", want.cap.div_ceil(MB)));
    // A window stops after its own bytes. A server that ignores Range answers 200 and names the
    // whole file; that length is not the file we keep, so it is not held to the file's cap.
    let window = want.span.and_then(|(start, end)| (end > start).then_some(end - start));
    if ranged.is_none() && window.is_none() && body.content_length().is_some_and(|length| length > want.cap) {
        return Err(too_large());
    }
    // A head preview or a window stops after its own bytes; a whole file is held to its cap.
    let stop = ranged.or(window);
    let broken = |err: std::io::Error| Failed::Other(format!("The download failed: {err}."));
    let mut out = protocol::private::create(want.part).map_err(broken)?;
    let mut reader = response.body_mut().as_reader();
    let mut total = 0u64;
    if binary {
        // Some Tiny media routes return the generic type even for avatars.
        // Verify the signature across short reads before caching any bytes.
        let mut head = [0u8; 12];
        let len = stop.unwrap_or(want.cap).min(want.cap).min(head.len() as u64) as usize;
        let mut prefix = &mut head[..len];
        std::io::copy(&mut reader.by_ref().take(len as u64), &mut prefix).map_err(broken)?;
        total = (len - prefix.len()) as u64;
        let bytes = &head[..total as usize];
        if !binary_picture(bytes) {
            return Err(Failed::Other("The server did not send a recognizable picture.".into()));
        }
        out.write_all(bytes).map_err(broken)?;
    }
    loop {
        let chunk = match stop {
            Some(limit) => {
                let room = limit.saturating_sub(total);
                if room == 0 {
                    return Ok(total);
                }
                buffer.len().min(room as usize)
            }
            None => buffer.len(),
        };
        let read = reader.read(&mut buffer[..chunk]).map_err(broken)?;
        if read == 0 {
            return Ok(total);
        }
        total += read as u64;
        if stop.is_none() && total > want.cap {
            return Err(too_large());
        }
        out.write_all(&buffer[..read]).map_err(broken)?;
        if stop.is_some_and(|limit| total >= limit) {
            return Ok(total);
        }
    }
}

/// True for a failure that says nothing about the file itself: the line, the host, the session
/// or the disk let us down a moment (no connection, a certificate that could not be checked, a
/// timeout, a 5xx or 429). Such a failure is tried again later and never recorded; one that is
/// about the file (gone, refused, the wrong kind, too large, a host not on the list) stands.
pub fn passing(why: &str) -> bool {
    const PASSING: [&str; 6] = [
        "The download failed:",
        "The network did not answer.",
        "The account is not connected.",
        "The cache directory could not be made:",
        "The file could not be kept:",
        "The file could not be recorded:",
    ];
    if PASSING.iter().any(|start| why.starts_with(start)) {
        return true;
    }
    let status = why.strip_prefix("The server answered ").and_then(|rest| rest.strip_suffix('.')).and_then(|code| code.parse::<u16>().ok());
    status.is_some_and(|status| status >= 500 || status == 429 || status == 408)
}

/// Opens a sealed attachment that just arrived in `want.part`, in place: the sealed bytes are
/// checked against the hash the message gave before anything is decrypted, opened into a second
/// private file, checked for being what the message says they are, and only then moved over the
/// part file. Nothing of a blob that fails any check is kept.
fn open_sealed(want: &Want, sealed: &crate::adapters::SealedFile) -> Result<u64, String> {
    use e2ee::attachment::{self, AttachmentKey};
    use std::fs::File;
    let refused = || "The file did not open: it is not the one its message names.".to_owned();
    let dir = want.part.parent().ok_or_else(refused)?;
    let kept = |err: std::io::Error| format!("The file could not be kept: {err}.");
    // The hash first: nothing is decrypted from a blob that is not the one the message names.
    let hashed = attachment::sha256_of(File::open(want.part).map_err(kept)?).map_err(|_| refused())?;
    if hashed != sealed.sha256 {
        return Err(refused());
    }
    let blob = std::io::BufReader::new(File::open(want.part).map_err(kept)?);
    let key = AttachmentKey::from_bytes(sealed.key);
    let expect = attachment::Expect { sha256: Some(&sealed.sha256), plain_len: sealed.plain_len };
    let opened = attachment::decrypt_to_temp(&key, &sealed.context, blob, dir, expect).map_err(|_| refused())?;
    let mut head = [0u8; 64];
    let read = {
        let mut file = File::open(opened.path()).map_err(|err| format!("The file could not be kept: {err}."))?;
        let mut filled = 0;
        while filled < head.len() {
            match file.read(&mut head[filled..]) {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(err) => return Err(format!("The file could not be kept: {err}.")),
            }
        }
        filled
    };
    if let Err(why) = what_it_says(want.file.kind, &sealed.mime, &sealed.name, &head[..read]) {
        return Err(why.to_owned());
    }
    let _ = std::fs::remove_file(want.part);
    opened.persist(want.part).map_err(|err| format!("The file could not be kept: {err}."))?;
    Ok(sealed.plain_len)
}

/// The type of a file from its first bytes, never from what anyone says it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sniffed {
    Png,
    Jpeg,
    Webp,
    Gif,
    /// A program: PE, ELF, Mach-O, or a script with `#!`.
    Program,
    Other,
}

pub fn sniff(head: &[u8]) -> Sniffed {
    let starts = |magic: &[u8]| head.starts_with(magic);
    if starts(b"\x89PNG\r\n\x1a\n") {
        Sniffed::Png
    } else if starts(&[0xFF, 0xD8, 0xFF]) {
        Sniffed::Jpeg
    } else if head.len() >= 12 && &head[..4] == b"RIFF" && &head[8..12] == b"WEBP" {
        Sniffed::Webp
    } else if starts(b"GIF87a") || starts(b"GIF89a") {
        Sniffed::Gif
    } else if starts(b"MZ") || starts(b"\x7fELF") || starts(b"#!") || [[0xFE, 0xED, 0xFA, 0xCE], [0xFE, 0xED, 0xFA, 0xCF], [0xCE, 0xFA, 0xED, 0xFE], [0xCF, 0xFA, 0xED, 0xFE], [0xCA, 0xFE, 0xBA, 0xBE]].iter().any(|magic| starts(magic)) {
        Sniffed::Program
    } else {
        Sniffed::Other
    }
}

/// A name that says the file is a program, so opening it is no surprise.
fn says_program(name: &str) -> bool {
    let extension = name.rsplit_once('.').map(|(_, ext)| ext.to_ascii_lowercase()).unwrap_or_default();
    matches!(extension.as_str(), "exe" | "dll" | "msi" | "com" | "scr" | "bat" | "cmd" | "ps1" | "sh" | "bash" | "zsh" | "py" | "pl" | "rb" | "app" | "bin" | "elf" | "so" | "dylib" | "command" | "run" | "appimage")
}

/// Whether an opened sealed file is what its message says: a picture shown as one must be one
/// of the formats the shell decodes, and a program must not come dressed as anything else. The
/// sender is a member, and a member can be hostile.
pub fn what_it_says(kind: MediaKind, mime: &str, name: &str, head: &[u8]) -> Result<(), &'static str> {
    let found = sniff(head);
    let picture = match mime {
        "image/png" => Some(Sniffed::Png),
        "image/jpeg" => Some(Sniffed::Jpeg),
        "image/webp" => Some(Sniffed::Webp),
        "image/gif" => Some(Sniffed::Gif),
        _ => None,
    };
    match kind {
        MediaKind::Image | MediaKind::Gif | MediaKind::Avatar | MediaKind::Icon | MediaKind::Emoji if picture != Some(found) => Err("The file is not the picture its message says it is, so it was not opened."),
        _ if found == Sniffed::Program && !says_program(name) => Err("The file is a program that says it is something else, so it was not opened."),
        _ => Ok(()),
    }
}

/// Fetches one file into `want.part` and answers its size and the address it came from, or why
/// it could not be fetched, in words the user can read. Whatever a failure left of the part
/// file is removed.
pub fn download(hosts: &Hosts, agent: &ureq::Agent, want: &Want, buffer: &mut [u8]) -> Result<(u64, String), String> {
    let fetched = fetch(hosts, agent, want, buffer);
    if fetched.is_err() {
        let _ = std::fs::remove_file(want.part);
    }
    fetched
}

fn fetch(hosts: &Hosts, agent: &ureq::Agent, want: &Want, buffer: &mut [u8]) -> Result<(u64, String), String> {
    let gone = |status: u16| format!("The file is no longer there ({status}).");
    let explain = |failed: Failed| match failed {
        Failed::Gone(status) => gone(status),
        Failed::Other(why) => why,
    };
    let registered = Download {
        url: want.url.to_owned(),
        headers: Vec::new(),
        sealed: None,
    };
    match hosts.trust_for(want.account, want.network, want.url) {
        None => Err(format!("{} does not serve files from that address.", want.network.label())),
        // Only the adapter holds the session, so it says how.
        Some(Trust::Session) => {
            let from = ask(want.adapter, want.renew_id.unwrap_or(&want.file.id), want.url)?;
            let bytes = get(hosts, agent, want, &from, buffer).map_err(explain)?;
            match &from.sealed {
                Some(sealed) => Ok((open_sealed(want, sealed)?, from.url)),
                None => Ok((bytes, from.url)),
            }
        }
        Some(Trust::Open) => {
            // An address that says it has run out is not asked: that would be a refusal from
            // the CDN for nothing, every time.
            let first = match run_out(want.network, want.url) {
                true => Err(Failed::Gone(404)),
                false => get(hosts, agent, want, &registered, buffer),
            };
            match first {
                Ok(bytes) => Ok((bytes, registered.url)),
                // A signed address that ran out: the adapter can ask the network for a fresh one.
                Err(Failed::Gone(status)) => match renew(want) {
                    Ok(fresh) if fresh.url != want.url => {
                        let bytes = get(hosts, agent, want, &fresh, buffer).map_err(explain)?;
                        Ok((bytes, fresh.url))
                    }
                    _ => Err(gone(status)),
                },
                Err(other) => Err(explain(other)),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tiny_binary_picture_keeps_the_prefix_and_rejects_a_disguised_login_page() {
        use std::io::{BufRead, BufReader};
        let hosts = Hosts { local: vec![("127.0.0.1".to_owned(), Trust::Open)] };
        let part = std::env::temp_dir().join(format!("tinyclient-{}-binary-picture.part", std::process::id()));
        let file = MediaFile::new("profile", MediaKind::Avatar);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/picture", listener.local_addr().unwrap());
        let image = b"\x89PNG\r\n\x1a\nmore than twelve bytes";
        let server = std::thread::spawn(move || {
            for body in [image.as_slice(), b"<html>login</html>"] {
                let mut client = BufReader::new(listener.accept().unwrap().0);
                let mut line = String::new();
                while client.read_line(&mut line).unwrap() > 2 { line.clear(); }
                let mut out = client.into_inner();
                write!(out, "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).unwrap();
                out.write_all(body).unwrap();
            }
        });
        let (sender, _requests) = adapter(url.clone());
        let want = Want {
            account: None, network: Network::Tiny, file: &file, url: &url, adapter: Some(&sender),
            part: &part, cap: 128, also: &Vec::new, max_bytes: None, renew_id: None, span: None,
        };
        assert_eq!(download(&hosts, &agent(), &want, &mut [0; 5]).unwrap().0, image.len() as u64);
        assert_eq!(std::fs::read(&part).unwrap(), image);
        std::fs::remove_file(&part).unwrap();
        assert!(download(&hosts, &agent(), &want, &mut [0; 5]).is_err());
        assert!(!part.exists());
        server.join().unwrap();
    }

    #[test]
    fn binary_image_responses_need_a_known_picture_signature() {
        assert!(binary_picture(b"GIF89a..."));
        assert!(binary_picture(b"\x89PNG\r\n\x1a\n"));
        assert!(!binary_picture(b"<html>sign in"));
        assert!(!binary_picture(b""));
        assert!(!binary_picture(b"MZ"));
    }

    #[test]
    fn an_opened_sealed_file_must_be_what_its_message_says() {
        let png = b"\x89PNG\r\n\x1a\n....";
        let jpeg = [0xFF, 0xD8, 0xFF, 0xE0];
        assert_eq!(sniff(png), Sniffed::Png);
        assert_eq!(sniff(&jpeg), Sniffed::Jpeg);
        assert_eq!(sniff(b"RIFF\0\0\0\0WEBPVP8 "), Sniffed::Webp);
        assert_eq!(sniff(b"MZ\x90\0"), Sniffed::Program);
        assert_eq!(sniff(b"#!/bin/sh"), Sniffed::Program);
        assert_eq!(sniff(b"%PDF-1.7"), Sniffed::Other);
        assert!(what_it_says(MediaKind::Image, "image/png", "a.png", png).is_ok());
        assert!(what_it_says(MediaKind::Image, "image/png", "a.png", &jpeg).is_err(), "a JPEG called a PNG is refused as a picture");
        assert!(what_it_says(MediaKind::Image, "image/jpeg", "a.jpg", b"<svg").is_err(), "nothing else decodes as a picture");
        assert!(what_it_says(MediaKind::File, "application/pdf", "report.pdf", b"MZ\x90").is_err(), "a program dressed as a document");
        assert!(what_it_says(MediaKind::File, "application/octet-stream", "setup.exe", b"MZ\x90").is_ok(), "a program that says it is one is the OS's to check");
        assert!(what_it_says(MediaKind::File, "application/pdf", "report.pdf", b"%PDF-1.7").is_ok());
    }

    fn trust(network: Network, url: &str) -> Option<Trust> {
        Hosts { local: vec![("127.0.0.1".to_owned(), Trust::Open)] }.trust(network, url)
    }

    /// A file host on localhost. Answers 404 under `/old` and four bytes anywhere else, and
    /// sends back each request's path and whether it carried the session.
    fn file_host() -> (u16, std::sync::mpsc::Receiver<(String, bool)>) {
        use std::io::{BufRead, BufReader};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (seen, asked) = channel();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut reader = BufReader::new(stream);
                let (mut path, mut session, mut line) = (String::new(), false, String::new());
                while reader.read_line(&mut line).unwrap_or(0) > 2 {
                    if path.is_empty() {
                        path = line.split_whitespace().nth(1).unwrap_or("").to_owned();
                    }
                    session |= line.to_ascii_lowercase().starts_with("authorization: bearer xoxc-1");
                    line.clear();
                }
                let gone = path.starts_with("/old");
                let _ = seen.send((path, session));
                let answer: &[u8] = match gone {
                    true => b"HTTP/1.1 404 Not Found\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
                    false => b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: image/png\r\nContent-Length: 4\r\n\r\nfile",
                };
                let _ = reader.into_inner().write_all(answer);
            }
        });
        (port, asked)
    }

    /// An adapter that answers every `Download` with `to` and the session's header, and counts
    /// how often it was asked.
    fn adapter(to: String) -> (Sender<Command>, std::sync::mpsc::Receiver<String>) {
        let (commands, inbox) = channel();
        let (seen, asked) = channel();
        std::thread::spawn(move || {
            for command in inbox {
                if let Command::Download { url, reply, .. } = command {
                    let _ = seen.send(url);
                    let _ = reply.send(Ok(Download {
                        url: to.clone(),
                        headers: vec![("Authorization".to_owned(), "Bearer xoxc-1".to_owned())],
                        sealed: None,
                    }));
                }
            }
        });
        (commands, asked)
    }

    fn fetched(hosts: &Hosts, network: Network, url: &str, adapter: Option<&Sender<Command>>) -> Result<Vec<u8>, String> {
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let next = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let part = std::env::temp_dir().join(format!("tinyclient-fetch-{}-{next}.part", std::process::id()));
        let file = MediaFile::new("F1", MediaKind::Image);
        let want = Want {
            account: None,
            network,
            file: &file,
            url,
            adapter,
            part: &part,
            cap: MB,
            max_bytes: None,
            renew_id: None,
            also: &Vec::new,
            span: None,
        };
        let done = download(hosts, &agent(), &want, &mut vec![0u8; BUFFER]).map(|_| std::fs::read(&part).unwrap());
        assert_eq!(done.is_err(), !part.exists(), "a failure leaves no part file");
        let _ = std::fs::remove_file(&part);
        done
    }

    #[test]
    fn a_file_that_needs_the_session_goes_through_the_adapter_and_only_its_host_gets_the_headers() {
        let (port, asked) = file_host();
        // `localhost` stands for the host a network keeps files on, `127.0.0.1` for its CDN.
        let hosts = Hosts {
            local: vec![("localhost".to_owned(), Trust::Session), ("127.0.0.1".to_owned(), Trust::Open)],
        };
        let private = format!("http://localhost:{port}/files-pri/a.png");
        let (commands, downloads) = adapter(private.clone());
        assert_eq!(fetched(&hosts, Network::Slack, &private, Some(&commands)).unwrap(), b"file");
        assert_eq!(downloads.try_recv().unwrap(), private);
        assert_eq!(asked.try_recv().unwrap(), ("/files-pri/a.png".to_owned(), true));

        // Not connected: nobody holds the session, so nothing is asked of the host at all.
        assert!(fetched(&hosts, Network::Slack, &private, None).is_err());
        assert!(asked.try_recv().is_err());

        // An adapter that points at a host outside the list is not followed, with or without
        // the session; one that points at an open host is, but the session stays behind.
        let (elsewhere, _) = adapter("https://example.org/a.png".to_owned());
        assert!(fetched(&hosts, Network::Slack, &private, Some(&elsewhere)).is_err());
        assert!(asked.try_recv().is_err());
        let (to_cdn, _) = adapter(format!("http://127.0.0.1:{port}/cdn/a.png"));
        assert_eq!(fetched(&hosts, Network::Slack, &private, Some(&to_cdn)).unwrap(), b"file");
        assert_eq!(asked.try_recv().unwrap(), ("/cdn/a.png".to_owned(), false));
    }

    #[test]
    fn an_expired_address_is_renewed_through_the_adapter_once() {
        let (port, asked) = file_host();
        let hosts = Hosts {
            local: vec![("127.0.0.1".to_owned(), Trust::Open)],
        };
        // Refused by the host with nothing in the address to say so: asked, then renewed.
        let old = format!("http://127.0.0.1:{port}/old/a.png");
        let (commands, downloads) = adapter(format!("http://127.0.0.1:{port}/new/a.png?ex=7fffffff"));
        assert_eq!(fetched(&hosts, Network::Discord, &old, Some(&commands)).unwrap(), b"file");
        assert_eq!(downloads.try_recv().unwrap(), old);
        let paths: Vec<String> = asked.try_iter().map(|(path, _)| path).collect();
        assert_eq!(paths, ["/old/a.png", "/new/a.png?ex=7fffffff"]);

        // An address that says itself it ran out (`ex`, the hex time) is not asked at all.
        let signed = format!("http://127.0.0.1:{port}/old/b.png?ex=1&is=1&hm=2");
        assert_eq!(fetched(&hosts, Network::Discord, &signed, Some(&commands)).unwrap(), b"file");
        let paths: Vec<String> = asked.try_iter().map(|(path, _)| path).collect();
        assert_eq!(paths, ["/new/a.png?ex=7fffffff"]);
        // That is Discord's way of signing: another network's address is simply asked.
        assert!(!run_out(Network::Slack, &signed) && run_out(Network::Discord, &signed));
        assert!(!run_out(Network::Discord, "https://cdn.discordapp.com/a.png?ex=7fffffff&is=1"));

        // The adapter has nothing newer, or there is no adapter: it failed, and is not asked twice.
        let (same, _) = adapter(old.clone());
        assert!(fetched(&hosts, Network::Discord, &old, Some(&same)).is_err());
        assert!(fetched(&hosts, Network::Discord, &old, None).is_err());
        assert_eq!(asked.try_iter().count(), 2);
    }

    #[test]
    fn the_other_waiting_files_that_ran_out_are_named_to_the_adapter_in_the_same_breath() {
        let (port, _) = file_host();
        let hosts = Hosts {
            local: vec![("127.0.0.1".to_owned(), Trust::Open)],
        };
        let address = |name: &str, ends: &str| format!("http://127.0.0.1:{port}/old/{name}.png?ex={ends}&is=1");
        let (commands, downloads) = adapter(format!("http://127.0.0.1:{port}/new/a.png?ex=7fffffff"));
        let part = std::env::temp_dir().join(format!("tinyclient-fetch-{}-also.part", std::process::id()));
        let file = MediaFile::new("F1", MediaKind::Image);
        let url = address("a", "1");
        let waiting = vec![("F2".to_owned(), address("b", "1")), ("F3".to_owned(), address("c", "7fffffff")), ("F1".to_owned(), url.clone())];
        let want = Want {
            account: None,
            network: Network::Discord,
            file: &file,
            url: &url,
            adapter: Some(&commands),
            part: &part,
            cap: MB,
            max_bytes: None,
            renew_id: None,
            also: &|| waiting.clone(),
            span: None,
        };
        download(&hosts, &agent(), &want, &mut vec![0u8; BUFFER]).unwrap();
        let _ = std::fs::remove_file(&part);
        // The one that ran out too goes first; the one still good and the file itself are not
        // asked about twice.
        let named: Vec<String> = downloads.try_iter().collect();
        assert_eq!(named, [address("b", "1"), url]);
    }

    #[test]
    fn only_a_networks_own_hosts_are_trusted_and_only_its_file_host_gets_the_session() {
        use Network::{Discord, Slack, Teams};
        assert_eq!(trust(Discord, "https://cdn.discordapp.com/avatars/1/a.webp?size=80"), Some(Trust::Open));
        assert_eq!(trust(Discord, "https://media.discordapp.net/attachments/1/2/a.png?ex=1&is=2&hm=3"), Some(Trust::Open));
        assert_eq!(trust(Discord, "https://static.klipy.com/ii/abc/xy/dQHkxQtx.gif"), Some(Trust::Open));
        assert_eq!(trust(Discord, "https://media.tenor.com/abc/cat.gif"), Some(Trust::Open));
        assert_eq!(trust(Slack, "https://static.klipy.com/ii/abc/xy/dQHkxQtx.gif"), None);
        assert_eq!(trust(Slack, "https://files.slack.com/files-tmb/T1-F1/a_480.png"), Some(Trust::Session));
        assert_eq!(trust(Slack, "https://avatars.slack-edge.com/2024/a_72.png"), Some(Trust::Open));
        // One network's hosts are not another's.
        assert_eq!(trust(Discord, "https://files.slack.com/files-pri/T1-F1/a.png"), None);
        assert_eq!(trust(Slack, "https://cdn.discordapp.com/avatars/1/a.webp"), None);
        assert_eq!(trust(Teams, "https://cdn.discordapp.com/avatars/1/a.webp"), None);
        // A shared file is fetched from Graph with the session. The redirect lands on SharePoint
        // without that bearer, so SharePoint is open.
        assert_eq!(trust(Teams, "https://graph.microsoft.com/v1.0/shares/u!abc/driveItem/content"), Some(Trust::Session));
        assert_eq!(trust(Teams, "https://contoso.sharepoint.com/:x:/s/Platform/EaBcDeF"), Some(Trust::Open));
        assert_eq!(trust(Teams, "https://contoso.sharepoint.com.evil.example/a"), None);
        // Not HTTPS, a look-alike, a user part, a link from a message.
        assert_eq!(trust(Discord, "http://cdn.discordapp.com/avatars/1/a.webp"), None);
        assert_eq!(trust(Discord, "https://cdn.discordapp.com.example.org/a.png"), None);
        assert_eq!(trust(Discord, "https://evilcdn.discordapp.com/a.png"), None);
        assert_eq!(trust(Discord, "https://klipy.com.example.org/a.gif"), None);
        assert_eq!(trust(Discord, "https://evilklipy.com/a.gif"), None);
        assert_eq!(trust(Slack, "https://notslack-edge.com/a.png"), None);
        assert_eq!(trust(Slack, "https://files.slack.com@example.org/a.png"), None);
        assert_eq!(trust(Slack, "https://example.org\\@files.slack.com/a.png"), None);
        assert_eq!(trust(Discord, "https://example.org/cdn.discordapp.com/a.png"), None);
        assert_eq!(trust(Discord, "file:///etc/passwd"), None);
        // A test's own server, and nothing else on plain HTTP.
        assert_eq!(trust(Discord, "http://127.0.0.1:4000/a.png"), Some(Trust::Open));
        assert_eq!(trust(Discord, "http://localhost:4000/a.png"), None);
        // A clip transcript on the test server is a workspace file, so it asks Download.
        // A public avatar on that same server does not.
        assert_eq!(trust(Slack, "http://127.0.0.1:4000/files-pri/T1-F1/a.vtt"), Some(Trust::Session));
        assert_eq!(trust(Slack, "http://127.0.0.1:4000/files-tmb/T1-F1/a_480.png"), Some(Trust::Session));
        assert_eq!(trust(Slack, "http://127.0.0.1:4000/img/avatars/a.png"), Some(Trust::Open));
        assert_eq!(trust(Discord, "http://127.0.0.1:4000/files-pri/T1-F1/a.vtt"), Some(Trust::Open));
        // A Tiny file asks Download even on a local test server. A user part is not a host.
        assert_eq!(trust(Network::Tiny, "https://chat.example/v1/media/a"), Some(Trust::Session));
        assert_eq!(trust(Network::Tiny, "http://127.0.0.1:9/v1/media/a"), Some(Trust::Session));
        assert_eq!(trust(Network::Tiny, "https://chat.example@evil.example/v1/media/a"), None);
        // Mattermost is the same: the address is the user's own server, and its adapter adds the
        // session only to one under that server (`same_server`), but plain HTTP over the open
        // internet is still refused here.
        assert_eq!(trust(Network::Mattermost, "https://mm.example/api/v4/files/a"), Some(Trust::Session));
        assert_eq!(trust(Network::Mattermost, "http://127.0.0.1:8065/api/v4/files/a"), Some(Trust::Session));
        assert_eq!(trust(Network::Mattermost, "http://192.168.1.20:8065/api/v4/files/a"), Some(Trust::Session));
        assert_eq!(trust(Network::Mattermost, "http://mm.example/api/v4/files/a"), None);
        assert_eq!(trust(Network::Mattermost, "https://mm.example@evil.example/api/v4/files/a"), None);
    }

    #[test]
    fn teams_media_allowlist_is_scoped_per_cloud_never_globally() {
        let hosts = Hosts { local: Vec::new() };
        let gcc = AccountKey { network: Network::Teams, account: "fetch-gcc-1".into() };
        let ww = AccountKey { network: Network::Teams, account: "fetch-ww-1".into() };
        crate::adapters::teams::cloud::register(&gcc, crate::adapters::teams::TeamsCloud::GccHigh);
        crate::adapters::teams::cloud::register(&ww, crate::adapters::teams::TeamsCloud::Worldwide);

        // GCC High allows GCC High session & SharePoint hosts and blocks Worldwide hosts.
        assert_eq!(hosts.trust_for(Some(&gcc), Network::Teams, "https://gov.teams.microsoft.us/api/mt/pic"), Some(Trust::Session));
        assert_eq!(hosts.trust_for(Some(&gcc), Network::Teams, "https://usgov.asyncgw.gov.teams.microsoft.us/v1/objects/1/views/imgo"), Some(Trust::Session));
        assert_eq!(hosts.trust_for(Some(&gcc), Network::Teams, "https://usgov-api.asm.skype.us/v1/objects/1/views/imgo"), None);
        assert_eq!(hosts.trust_for(Some(&gcc), Network::Teams, "https://agency.sharepoint.us/file"), Some(Trust::Open));
        assert_eq!(hosts.trust_for(Some(&gcc), Network::Teams, "https://teams.microsoft.com/api/mt/pic"), None);
        assert_eq!(hosts.trust_for(Some(&gcc), Network::Teams, "https://contoso.sharepoint.com/file"), None);

        // Worldwide remains strictly worldwide (no global expansion to .us or .cn).
        assert_eq!(hosts.trust_for(Some(&ww), Network::Teams, "https://teams.microsoft.com/api/mt/pic"), Some(Trust::Session));
        assert_eq!(hosts.trust_for(Some(&ww), Network::Teams, "https://gov.teams.microsoft.us/api/mt/pic"), None);
        assert_eq!(hosts.trust_for(Some(&ww), Network::Teams, "https://teams.microsoft.cn/api/mt/pic"), None);
        assert_eq!(hosts.trust_for(Some(&ww), Network::Teams, "https://teams.microsoftonline.cn/api/mt/pic"), None);

        crate::adapters::teams::cloud::unregister(&gcc);
        crate::adapters::teams::cloud::unregister(&ww);
    }

    #[test]
    fn a_redirect_is_followed_only_to_a_host_the_network_serves_files_from() {
        use std::io::{BufRead, BufReader};
        // A host that sends every request on to wherever its path says.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let redirector = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut reader = BufReader::new(stream);
                let (mut path, mut line) = (String::new(), String::new());
                while reader.read_line(&mut line).unwrap_or(0) > 2 {
                    if path.is_empty() {
                        path = line.split_whitespace().nth(1).unwrap_or("").to_owned();
                    }
                    line.clear();
                }
                let to = path.trim_start_matches("/to/");
                let answer = format!("HTTP/1.1 302 Found\r\nConnection: close\r\nLocation: {to}\r\nContent-Length: 0\r\n\r\n");
                let _ = reader.into_inner().write_all(answer.as_bytes());
            }
        });
        let (port, asked) = file_host();
        let hosts = Hosts {
            local: vec![("127.0.0.1".to_owned(), Trust::Open)],
        };
        let via = |to: &str| format!("http://127.0.0.1:{redirector}/to/{to}");

        // To the picture, on a host that is trusted: fetched.
        let picture = format!("http://127.0.0.1:{port}/avatars/a_72.png");
        assert_eq!(fetched(&hosts, Network::Slack, &via(&picture), None).unwrap(), b"file");
        assert_eq!(asked.try_recv().unwrap().0, "/avatars/a_72.png");
        // To anywhere else: refused, and that host never hears of it.
        assert!(fetched(&hosts, Network::Slack, &via(&format!("http://localhost:{port}/a.png")), None).is_err());
        assert!(fetched(&hosts, Network::Slack, &via("https://example.org/a.png"), None).is_err());
        assert!(asked.try_recv().is_err());
        // Round and round: given up on.
        let itself = via(&via(&via(&via(&picture))));
        assert!(fetched(&hosts, Network::Slack, &itself, None).is_err());
        assert_eq!(redirected("https://ca.slack-edge.com/T1-U1-72", "/avatars/a.png").as_deref(), Some("https://ca.slack-edge.com/avatars/a.png"));
        assert_eq!(redirected("https://ca.slack-edge.com/T1-U1-72", "a.png"), None);
        // The session's headers follow a redirect on a Tiny server only to that same server.
        assert_eq!(origin("https://tiny.example:8443/v1/media/1?x=1"), Some("https://tiny.example:8443"));
        assert_eq!(origin("https://tiny.example"), Some("https://tiny.example"));
        assert_ne!(origin("https://tiny.example/v1/media/1"), origin("http://tiny.example/v1/media/1"));
        assert_ne!(origin("https://tiny.example/a"), origin("https://tiny.example.other/a"));

        // Self-hosted servers (Mattermost, Tiny) refuse 3xx redirects completely so a cross-origin
        // 302 can never receive the Authorization header or trigger SSRF.
        for network in [Network::Mattermost, Network::Tiny] {
            let target = format!("http://localhost:{port}/stolen.png");
            let first = via(&target);
            let (commands, _) = adapter(first.clone());
            assert!(fetched(&hosts, network, &first, Some(&commands)).is_err(), "{network:?} must refuse 302");
            assert!(asked.try_recv().is_err(), "{network:?} must never contact redirect target or send Authorization");
        }
    }

    #[test]
    fn a_failure_of_the_line_passes_and_one_about_the_file_stands() {
        // What a host that is down, or a certificate that could not be checked, looks like.
        assert!(passing("The download failed: io: Connection refused (os error 10061)."));
        assert!(passing("The download failed: tls: invalid peer certificate: UnknownIssuer."));
        assert!(passing("The network did not answer."));
        assert!(passing("The account is not connected."));
        assert!(passing("The server answered 503."));
        assert!(passing("The server answered 429."));
        assert!(!passing("The file is no longer there (404)."));
        assert!(!passing("The file is no longer there (403)."));
        assert!(!passing("The server answered 410."));
        assert!(!passing("The server answered 302."));
        assert!(!passing("The server sent \"text/html\", not the file."));
        assert!(!passing("The file is larger than 1 MB."));
        assert!(!passing("Discord does not serve files from that address."));
        // A host that refuses to connect is the line, not the file: it is not recorded.
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = closed.local_addr().unwrap().port();
        drop(closed);
        let hosts = Hosts { local: vec![("127.0.0.1".to_owned(), Trust::Open)] };
        let why = fetched(&hosts, Network::Discord, &format!("http://127.0.0.1:{port}/a.png"), None).unwrap_err();
        assert!(passing(&why), "{why}");
    }

    #[test]
    fn caps_follow_the_kind_and_what_the_network_said() {
        let file = |kind, bytes| MediaFile { bytes, ..MediaFile::new("f", kind) };
        let cache = 500 * MB;
        assert_eq!(cap(&file(MediaKind::Avatar, 0), cache), MB);
        assert_eq!(cap(&file(MediaKind::Avatar, 30 * MB), cache), MB);
        assert_eq!(cap(&file(MediaKind::Image, 0), cache), 8 * MB);
        assert!(cap(&file(MediaKind::Image, 20 * MB), cache) >= 20 * MB);
        assert!((20 * MB..24 * MB).contains(&cap(&file(MediaKind::File, 20 * MB), cache)));
        assert_eq!(cap(&file(MediaKind::Video, 0), cache), 100 * MB);
        assert_eq!(cap(&file(MediaKind::File, 800 * MB), cache), cache);
    }

    #[test]
    fn ranged_head_preview_sends_range_header_accepts_206_and_caps_200() {
        use std::io::{BufRead, BufReader};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (seen, ranges) = channel();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut reader = BufReader::new(&stream);
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).is_err() {
                    continue;
                }
                let path = req_line.split_whitespace().nth(1).unwrap_or("").to_owned();
                let mut range_hdr = None;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some((k, v)) = line.split_once(':') {
                        if k.eq_ignore_ascii_case("range") {
                            range_hdr = Some(v.trim().to_owned());
                        }
                    }
                }
                let _ = seen.send((path.clone(), range_hdr));
                let mut out = stream;
                if path == "/partial.log" {
                    let body = b"line1\nline2\n";
                    let _ = write!(
                        out,
                        "HTTP/1.1 206 Partial Content\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = out.write_all(body);
                } else {
                    // Server ignores Range and sends 200 with a larger body: client caps at max_bytes.
                    let body = vec![b'a'; 512];
                    let _ = write!(
                        out,
                        "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = out.write_all(&body);
                }
            }
        });
        let hosts = Hosts { local: vec![("127.0.0.1".to_owned(), Trust::Open)] };
        let file = MediaFile::new("head:att:1", MediaKind::File);

        let part1 = std::env::temp_dir().join(format!("tinyclient-range-206-{}.part", std::process::id()));
        let want1 = Want {
            account: None,
            network: Network::Discord,
            file: &file,
            url: &format!("http://127.0.0.1:{port}/partial.log"),
            adapter: None,
            part: &part1,
            cap: 64,
            max_bytes: Some(64),
            span: None,
            renew_id: Some("att:1"),
            also: &Vec::new,
        };
        let (bytes, _) = download(&hosts, &agent(), &want1, &mut vec![0u8; BUFFER]).unwrap();
        assert_eq!(bytes, 12);
        assert_eq!(std::fs::read(&part1).unwrap(), b"line1\nline2\n");
        let _ = std::fs::remove_file(&part1);
        assert_eq!(ranges.try_recv().unwrap(), ("/partial.log".to_owned(), Some("bytes=0-63".to_owned())));

        let part2 = std::env::temp_dir().join(format!("tinyclient-range-200-{}.part", std::process::id()));
        let want2 = Want {
            account: None,
            network: Network::Discord,
            file: &file,
            url: &format!("http://127.0.0.1:{port}/full.log"),
            adapter: None,
            part: &part2,
            cap: 64,
            max_bytes: Some(64),
            span: None,
            renew_id: Some("att:1"),
            also: &Vec::new,
        };
        let (bytes2, _) = download(&hosts, &agent(), &want2, &mut vec![0u8; BUFFER]).unwrap();
        assert_eq!(bytes2, 64);
        assert_eq!(std::fs::read(&part2).unwrap().len(), 64);
        let _ = std::fs::remove_file(&part2);
        assert_eq!(ranges.try_recv().unwrap(), ("/full.log".to_owned(), Some("bytes=0-63".to_owned())));
    }

    #[test]
    fn a_window_asks_for_a_range_and_stops_even_when_the_server_sends_the_file() {
        assert_eq!(range_header(0, 65_536).as_deref(), Some("bytes=0-65535"));
        assert_eq!(range_header(10, 138).as_deref(), Some("bytes=10-137"));
        assert_eq!(range_header(5, 5), None);
        assert_eq!(range_header(8, 4), None);

        use std::io::{BufRead, BufReader, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (seen, asked) = channel();
        std::thread::spawn(move || {
            let stream = listener.incoming().next().unwrap().unwrap();
            let mut reader = BufReader::new(stream);
            let (mut range, mut line) = (String::new(), String::new());
            while reader.read_line(&mut line).unwrap_or(0) > 2 {
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("range:") {
                    range = value.trim().to_owned();
                }
                line.clear();
            }
            let _ = seen.send(range);
            let body = vec![b'a'; 4_000];
            let head = format!("HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\n\r\n", body.len());
            let mut out = reader.into_inner();
            let _ = out.write_all(head.as_bytes());
            let _ = out.write_all(&body);
        });
        let hosts = Hosts { local: vec![("127.0.0.1".to_owned(), Trust::Open)] };
        let part = std::env::temp_dir().join(format!("tinyclient-fetch-{}-span.part", std::process::id()));
        let file = MediaFile::new("clip", MediaKind::Video);
        let url = format!("http://127.0.0.1:{port}/clip.mp4");
        let want = Want {
            account: None,
            network: Network::Discord,
            file: &file,
            url: &url,
            adapter: None,
            part: &part,
            cap: 32,
            also: &Vec::new,
            max_bytes: None,
            renew_id: None,
            span: Some((10, 138)),
        };
        let bytes = download(&hosts, &agent(), &want, &mut vec![0u8; 64]).unwrap().0;
        let kept = std::fs::read(&part).unwrap();
        let _ = std::fs::remove_file(&part);
        assert_eq!(asked.recv().unwrap(), "bytes=10-137");
        assert_eq!(bytes, 128, "a window is not the whole answer");
        assert_eq!(kept.len(), 128);
    }
}
