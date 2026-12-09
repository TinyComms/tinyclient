//! The mediad process. Its body is `mediad::serve::run`, which a phone runs in process instead
//! (`mediad::inproc`).

use std::env;
use std::process::ExitCode;

/// macOS reads the reason for the microphone prompt from the Info.plist of the process it holds
/// responsible. Inside `tinyclient.app` that is the app, whose Info.plist says it. When mediad is
/// responsible for itself (its parents were started by hand and are gone), this copy, in the
/// section a single-file tool keeps its Info.plist in, is what the system reads; without one
/// the system kills the process the moment it opens the microphone. The camera is asked about
/// the same way, so the copy says why that is opened too.
#[used]
#[link_section = "__TEXT,__info_plist"]
static INFO_PLIST: [u8; include_bytes!("../Info.plist").len()] = *include_bytes!("../Info.plist");

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("--version") {
        println!("mediad {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }
    // `mediad --frames <path> <max_edge> <max_frames>`: a short clip's frames as BGRA on stdout
    // (`reel::FrameStrip`), for the window to play inline. Video only: no audio device is opened.
    if args.first().map(String::as_str) == Some("--frames") {
        return ExitCode::from(mediad::reel::frames_command(&args[1..]));
    }
    // The lab's clean-ring-loops driver. A build without this opens the audio engine below.
    if env::var("TINYCLIENT_PROVE").ok().as_deref() == Some("clean-ring-loops") {
        if let Err(err) = mediad::cue::prove_clean_ring_loops() {
            eprintln!("clean-ring-loops: {err}");
            return ExitCode::from(1);
        }
        // What the driver looks for: any mediad exits 0 once its input closes.
        eprintln!("clean-ring-loops: proved");
        return ExitCode::SUCCESS;
    }
    // The lab's short-hole driver. A build without this opens the audio engine below and stays up.
    if env::var("TINYCLIENT_PROVE").ok().as_deref() == Some("short-hole") {
        if let Err(err) = mediad::jitter::prove_short_hole() {
            eprintln!("short-hole: {err}");
            return ExitCode::from(1);
        }
        return ExitCode::SUCCESS;
    }
    // The lab's empty-ring driver. A build without this opens the audio engine below and stays up.
    if env::var("TINYCLIENT_PROVE").ok().as_deref() == Some("drift-empty") {
        if let Err(err) = mediad::audio::prove_drift_empty() {
            eprintln!("drift-empty: {err}");
            return ExitCode::from(1);
        }
        return ExitCode::SUCCESS;
    }
    // The lab's missed-frame driver. A build without this opens the audio engine below and stays up.
    // The lab's voice-playout driver. A build without this opens the audio engine below and
    // stays up.
    if env::var("TINYCLIENT_PROVE").ok().as_deref() == Some("voice-playout") {
        if let Err(err) = mediad::media::prove_voice_playout() {
            eprintln!("voice-playout: {err}");
            return ExitCode::from(1);
        }
        // What the driver looks for: any mediad exits 0 once its input closes.
        eprintln!("voice-playout: proved");
        return ExitCode::SUCCESS;
    }
    // The lab's voice-stall driver. A build without this opens the audio engine below and stays up.
    if env::var("TINYCLIENT_PROVE").ok().as_deref() == Some("voice-stall") {
        if let Err(err) = mediad::media::prove_voice_stall() {
            eprintln!("voice-stall: {err}");
            return ExitCode::from(1);
        }
        // What the driver looks for: any mediad exits 0 once its input closes.
        eprintln!("voice-stall: proved");
        return ExitCode::SUCCESS;
    }
    // The lab's voice-freeze-held driver. A build without this opens the audio engine below and
    // stays up.
    if env::var("TINYCLIENT_PROVE").ok().as_deref() == Some("voice-freeze-held") {
        if let Err(err) = mediad::media::prove_voice_freeze() {
            eprintln!("voice-freeze-held: {err}");
            return ExitCode::from(1);
        }
        // What the driver looks for: any mediad exits 0 once its input closes.
        eprintln!("voice-freeze-held: proved");
        return ExitCode::SUCCESS;
    }
    if env::var("TINYCLIENT_PROVE").ok().as_deref() == Some("missed-frame") {
        if let Err(err) = mediad::media::prove_missed_frame() {
            eprintln!("missed-frame: {err}");
            return ExitCode::from(1);
        }
        return ExitCode::SUCCESS;
    }
    // The lab's bridge-image driver. A build without this opens the audio engine below and stays up.
    if env::var("TINYCLIENT_PROVE").ok().as_deref() == Some("bridge-image") {
        if let Err(err) = mediad::process::prove_bridge_image() {
            eprintln!("bridge-image: {err}");
            return ExitCode::from(1);
        }
        return ExitCode::SUCCESS;
    }
    // The lab's high-band driver. A build without this opens the audio engine below and stays up.
    if env::var("TINYCLIENT_PROVE").ok().as_deref() == Some("high-band") {
        if let Err(err) = mediad::process::prove_high_band() {
            eprintln!("high-band: {err}");
            return ExitCode::from(1);
        }
        return ExitCode::SUCCESS;
    }
    // The lab's discord-share-quality driver. A build without this opens the audio engine below and stays up.
    if env::var("TINYCLIENT_PROVE").ok().as_deref() == Some("discord-share-quality") {
        if let Err(err) = mediad::session::prove_discord_share_quality() {
            eprintln!("discord-share-quality: {err}");
            return ExitCode::from(1);
        }
        eprintln!("prove-discord-share-quality:0");
        return ExitCode::SUCCESS;
    }
    // The lab's discord-wave15-share driver. A build without this opens the audio engine below and stays up.
    if env::var("TINYCLIENT_PROVE").ok().as_deref() == Some("discord-wave15-share") {
        if let Err(err) = mediad::session::prove_discord_wave15_share() {
            eprintln!("discord-wave15-share: {err}");
            return ExitCode::from(1);
        }
        eprintln!("prove-discord-wave15-share:0");
        return ExitCode::SUCCESS;
    }
    // The lab's discord-wave15a3 driver: VP8/AV1 codec negotiation, camera simulcast op 12,
    // per-SSRC op 15 sink wants, and pure-Rust AV1 depacketize + decode.
    if env::var("TINYCLIENT_PROVE").ok().as_deref() == Some("discord-wave15a3") {
        if let Err(err) = mediad::session::prove_discord_wave15a3() {
            eprintln!("discord-wave15a3: {err}");
            return ExitCode::from(1);
        }
        eprintln!("prove-discord-wave15a3:0");
        return ExitCode::SUCCESS;
    }
    // The lab's isolation-bounded driver.
    if env::var("TINYCLIENT_PROVE").ok().as_deref() == Some("isolation-bounded") {
        if let Err(err) = mediad::process::prove_isolation_limit() {
            eprintln!("isolation-bounded: {err}");
            return ExitCode::from(1);
        }
        // What the driver looks for: any mediad exits 0 once its input closes.
        eprintln!("isolation-bounded: proved");
        return ExitCode::SUCCESS;
    }
    // The lab's OpenH264 download driver: the real download from Cisco, into an isolated
    // folder. The download says precisely what went wrong only in its log, so the log goes
    // where a call's goes. A build without this is asked for no call, exits 0 at once and
    // says nothing, which the driver counts as a failure.
    if env::var("TINYCLIENT_PROVE").ok().as_deref() == Some("openh264-download") {
        let _log = protocol::log_policy::install("mediad", protocol::log_policy::LogPolicy::from_env());
        if let Err(err) = mediad::picture::prove_openh264_download() {
            eprintln!("openh264-download: {err}");
            return ExitCode::from(1);
        }
        // What the driver looks for: the exit code alone proves nothing.
        eprintln!("openh264-download: proved");
        return ExitCode::SUCCESS;
    }
    let _log = protocol::log_policy::install("mediad", protocol::log_policy::LogPolicy::from_env());
    protocol::crash::install_panic_hook("mediad");
    let code = mediad::serve::run(&args);
    // What is queued for chatd goes first (`out`).
    mediad::out::flush();
    ExitCode::from(code)
}

#[cfg(test)]
mod tests {
    use super::INFO_PLIST;

    /// What an XML plist holds for `key`: the tag of the value after the first `<key>` with that
    /// name, and the text between that value's tags, trimmed. `None` when there is no such key.
    fn value<'a>(plist: &'a str, key: &str) -> Option<(&'a str, &'a str)> {
        let mut found = false;
        let mut commented = false;
        // Each piece is one tag and the text up to the next tag.
        for piece in plist.split('<').skip(1) {
            // A comment runs to its `-->`, whatever stands inside it: a tag commented out is not read.
            if commented || piece.starts_with("!--") {
                commented = !piece.contains("-->");
                continue;
            }
            let Some((tag, text)) = piece.split_once('>') else { continue };
            // A closing tag, the header and the doctype are not an element.
            if tag.starts_with(['/', '?', '!']) {
                continue;
            }
            // `<true/>` and `<true />` are one element, and an element may carry attributes.
            let Some(name) = tag.strip_suffix('/').unwrap_or(tag).split_whitespace().next() else { continue };
            let text = text.trim();
            if found {
                return Some((name, text));
            }
            found = name == "key" && text == key;
        }
        None
    }

    #[test]
    fn a_plist_value_is_the_element_after_its_key() {
        let plist = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>One</key>
	<array><dict><key>Two</key><string>in a dict</string></dict></array>
	<key> Three </key>
	<string>
		Why &amp; how
	</string>
	<key>Four</key>
	<string></string>
	<key>Five</key>
	<true/>
	<key>Six</key>
	<true />
	<key>Seven</key>
	<false/>
	<!-- <key>Nine</key><string>commented out</string> -->
	<key>Eight</key>
	<string>after the comment</string>
</dict>
</plist>
"#;
        assert_eq!(value(plist, "One"), Some(("array", "")));
        assert_eq!(value(plist, "Two"), Some(("string", "in a dict")));
        assert_eq!(value(plist, "Three"), Some(("string", "Why &amp; how")));
        assert_eq!(value(plist, "Four"), Some(("string", "")));
        assert_eq!(value(plist, "Five"), Some(("true", "")));
        assert_eq!(value(plist, "Six"), Some(("true", "")));
        assert_eq!(value(plist, "Seven"), Some(("false", "")));
        assert_eq!(value(plist, "Eight"), Some(("string", "after the comment")));
        assert_eq!(value(plist, "Nine"), None, "a key inside a comment is not in the plist");
        assert_eq!(value(plist, "Missing"), None);
        assert_eq!(value("<dict><key>Last</key>", "Last"), None, "a key with no value after it");
    }

    #[test]
    fn both_info_plists_say_why_the_camera_is_opened() {
        // macOS ends a process that opens a camera when the Info.plist of the app it holds
        // responsible gives no reason, instead of asking the person (#1019). Inside
        // `tinyclient.app` that is the app's plist, which `packaging/bundle.sh` makes from
        // `packaging/Info.plist`. When mediad is responsible for itself, the system reads the copy
        // embedded above. An empty reason tells the person nothing, so it fails too.
        let embedded = std::str::from_utf8(&INFO_PLIST).expect("the embedded Info.plist is UTF-8");
        for (file, plist) in [
            ("packaging/Info.plist", include_str!("../../../packaging/Info.plist")),
            ("crates/mediad/Info.plist", embedded),
        ] {
            let Some((tag, reason)) = value(plist, "NSCameraUsageDescription") else {
                panic!("{file} does not say why the camera is opened")
            };
            assert!(tag == "string" && !reason.is_empty(), "{file} holds NSCameraUsageDescription as <{tag}> `{reason}`");
        }
    }

    #[test]
    fn the_entitlements_allow_the_camera() {
        // `packaging/bundle.sh` signs `packaging/entitlements.plist` into mediad and into the app.
        // It is inert until the hardened runtime is turned on; from then on the camera needs it
        // (#1019).
        let Some((tag, _)) = value(include_str!("../../../packaging/entitlements.plist"), "com.apple.security.device.camera") else {
            panic!("packaging/entitlements.plist has no camera entitlement")
        };
        assert!(tag == "true", "packaging/entitlements.plist holds the camera entitlement as <{tag}/>");
    }
}
