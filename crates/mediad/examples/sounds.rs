//! Renders the seven bundled notification sounds to 16-bit WAV, 22.05 kHz mono, from the code in
//! `mediad::cue`. The committed CAF files in `packaging/sounds` are these, encoded:
//!
//!     cargo run -p mediad --example sounds -- /tmp/sounds
//!     for f in /tmp/sounds/*.wav; do
//!         afconvert -f caff -d ima4 -c 1 "$f" "packaging/sounds/$(basename "$f" .wav).caf"
//!     done
//!
//! `packaging/sounds/SHA256SUMS` holds the WAVs' hashes; a test renders them again and compares,
//! so the files cannot drift from the code.
//!
//! `sounds strip <file.caf>...` then drops what afconvert adds that nothing plays: the 'free'
//! padding (3.9 KB a file) and the 'info' strings.

use mediad::cue::{caf_ima4, cue_stereo, sound, sound_stereo, wav, wav_stereo, Sound, FILE_RATE};
use protocol::Cue;
use sha2::{Digest, Sha256};

/// A CAF file without its 'free' and 'info' chunks. The header is 8 bytes; each chunk is a
/// four-letter type, a big-endian 64-bit size, then its bytes. A size of -1 (only 'data', last)
/// runs to the end of the file.
fn strip(bytes: &[u8]) -> Vec<u8> {
    let mut out = bytes[..8].to_vec();
    let mut at = 8;
    while at + 12 <= bytes.len() {
        let kind = &bytes[at..at + 4];
        let size = i64::from_be_bytes(bytes[at + 4..at + 12].try_into().expect("8 bytes"));
        let end = if size < 0 { bytes.len() } else { (at + 12 + size as usize).min(bytes.len()) };
        if kind != b"free" && kind != b"info" {
            out.extend_from_slice(&bytes[at..end]);
        }
        at = end;
    }
    out
}

fn main() {
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        Some("strip") => {
            for path in args {
                let bytes = std::fs::read(&path).expect("the file is read");
                assert_eq!(&bytes[..4], b"caff", "{path} is not a CAF file");
                std::fs::write(&path, strip(&bytes)).expect("the file is written");
            }
            return;
        }
        Some("bundle") => {
            let dir = args.next().unwrap_or_else(|| "packaging/sounds".to_owned());
            std::fs::create_dir_all(&dir).expect("the directory is made");
            let mut manifest_lines = Vec::new();
            for which in Sound::BUNDLED {
                let stem = which.file().expect("bundled");
                let samples = sound(which, FILE_RATE);
                let wav_bytes = wav(&samples, FILE_RATE);
                let hash: String = Sha256::digest(&wav_bytes).iter().map(|b| format!("{b:02x}")).collect();
                manifest_lines.push(format!("{hash}  {stem}.wav"));
                let caf_path = std::path::Path::new(&dir).join(format!("{stem}.caf"));
                std::fs::write(&caf_path, caf_ima4(&samples, FILE_RATE)).expect("caf written");
                println!("{}", caf_path.display());
            }
            manifest_lines.sort();
            let manifest_path = std::path::Path::new(&dir).join("SHA256SUMS");
            std::fs::write(&manifest_path, manifest_lines.join("\n") + "\n").expect("manifest written");
            println!("{}", manifest_path.display());
            return;
        }
        Some("preview") => {
            let dir = args.next().unwrap_or_else(|| "sounds-preview".to_owned());
            std::fs::create_dir_all(&dir).expect("the directory is made");
            let rate = 48_000;
            for (name, which) in [
                ("ringback", Sound::Ringback),
                ("soft_ring", Sound::SoftRing),
                ("classic_ring", Sound::ClassicRing),
                ("ripple", Sound::Ripple),
                ("call_accept", Sound::CallAccept),
                ("call_decline", Sound::CallDecline),
                ("pebble", Sound::Pebble),
                ("drop", Sound::Drop),
                ("tap", Sound::Tap),
                ("chime", Sound::Chime),
                ("glass", Sound::Glass),
                ("marimba", Sound::Marimba),
                ("bell", Sound::Bell),
                ("felt", Sound::Felt),
                ("grove", Sound::Grove),
                ("mist", Sound::Mist),
            ] {
                let pcm = sound_stereo(which, rate);
                let path = std::path::Path::new(&dir).join(format!("{name}.wav"));
                std::fs::write(&path, wav_stereo(&pcm, rate)).expect("wav written");
                println!("{}", path.display());
                if which.ring() {
                    let mut looped = Vec::with_capacity(pcm.len() * 2);
                    looped.extend_from_slice(&pcm);
                    looped.extend_from_slice(&pcm);
                    let loop_path = std::path::Path::new(&dir).join(format!("{name}_2x.wav"));
                    std::fs::write(&loop_path, wav_stereo(&looped, rate)).expect("loop wav written");
                    println!("{}", loop_path.display());
                }
            }
            for (name, which) in [
                ("cue_joined", Cue::Joined),
                ("cue_left", Cue::Left),
                ("cue_muted", Cue::Muted),
                ("cue_unmuted", Cue::Unmuted),
                ("cue_deafened", Cue::Deafened),
                ("cue_undeafened", Cue::Undeafened),
                ("cue_disconnected", Cue::Disconnected),
                ("cue_share_started", Cue::ShareStarted),
                ("cue_share_stopped", Cue::ShareStopped),
                ("cue_video_started", Cue::VideoStarted),
                ("cue_video_stopped", Cue::VideoStopped),
                ("cue_viewer_joined", Cue::ViewerJoined),
                ("cue_viewer_left", Cue::ViewerLeft),
                ("cue_ptt_on", Cue::PttOn),
                ("cue_ptt_off", Cue::PttOff),
            ] {
                let path = std::path::Path::new(&dir).join(format!("{name}.wav"));
                std::fs::write(&path, wav_stereo(&cue_stereo(which, rate), rate)).expect("wav written");
                println!("{}", path.display());
            }
            return;
        }
        _ => {}
    }
    let dir = std::env::args().nth(1).unwrap_or_else(|| "sounds".to_owned());
    std::fs::create_dir_all(&dir).expect("the directory is made");
    for which in Sound::BUNDLED {
        let path = std::path::Path::new(&dir).join(format!("{}.wav", which.file().expect("bundled")));
        std::fs::write(&path, wav(&sound(which, FILE_RATE), FILE_RATE)).expect("the file is written");
        println!("{}", path.display());
    }
}
