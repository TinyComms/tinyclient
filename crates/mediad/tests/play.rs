//! `mediad --play` as chatd runs it: frames in on stdin, events out on stdout, the speaker
//! replaced by a file (`TINYCLIENT_MEDIAD_SINK`) that drains at a device's pace.

use protocol::{read_frame, write_frame, PlayerEvent, PlayerRequest};
use std::io::{BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

fn fixture(name: &str) -> String {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(name).display().to_string()
}

/// A silent WAV of `seconds`. The fixtures are about a second long, which a busy machine can
/// play out before the thread reading stdin is scheduled, so a pause test needs a longer one.
fn silence(path: &Path, seconds: u32) {
    let rate = 48_000u32;
    let channels = 2u16;
    let data = rate * seconds * u32::from(channels) * 2;
    let mut file = std::fs::File::create(path).unwrap();
    let mut head = Vec::with_capacity(44);
    head.extend_from_slice(b"RIFF");
    head.extend_from_slice(&(36 + data).to_le_bytes());
    head.extend_from_slice(b"WAVEfmt ");
    head.extend_from_slice(&16u32.to_le_bytes());
    head.extend_from_slice(&1u16.to_le_bytes());
    head.extend_from_slice(&channels.to_le_bytes());
    head.extend_from_slice(&rate.to_le_bytes());
    head.extend_from_slice(&(rate * u32::from(channels) * 2).to_le_bytes());
    head.extend_from_slice(&(channels * 2).to_le_bytes());
    head.extend_from_slice(&16u16.to_le_bytes());
    head.extend_from_slice(b"data");
    head.extend_from_slice(&data.to_le_bytes());
    file.write_all(&head).unwrap();
    let piece = vec![0u8; 48_000];
    let mut left = data;
    while left > 0 {
        let n = (left as usize).min(piece.len());
        file.write_all(&piece[..n]).unwrap();
        left -= n as u32;
    }
}

struct Player {
    child: Child,
    out: BufReader<ChildStdout>,
    sink: PathBuf,
    /// A scratch `TINYCLIENT_DIR`: without one mediad logs into the installed app's own directory.
    dir: PathBuf,
}

impl Drop for Player {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Player {
    fn open(name: &str, path: &str, at: u32, rate: u16) -> Player {
        Self::open_with(name, path, at, rate, false, false, 100, false)
    }

    fn open_with(name: &str, path: &str, at: u32, rate: u16, video: bool, muted: bool, volume: u8, looped: bool) -> Player {
        let sink = std::env::temp_dir().join(format!("tinyclient-play-{}-{name}.pcm", std::process::id()));
        let dir = std::env::temp_dir().join(format!("tinyclient-play-{}-{name}", std::process::id()));
        let mut child = Command::new(env!("CARGO_BIN_EXE_mediad"))
            .arg("--play")
            .env("TINYCLIENT_DIR", &dir)
            .env("TINYCLIENT_MEDIAD_AUDIO", "null")
            .env("TINYCLIENT_MEDIAD_SINK", &sink)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let out = BufReader::new(child.stdout.take().unwrap());
        let mut player = Player { child, out, sink, dir };
        player.ask(&PlayerRequest::Open {
            path: path.to_owned(),
            at,
            rate,
            output: None,
            round: false,
            video,
            muted,
            volume,
            looped,
        });
        player
    }

    fn ask(&mut self, request: &PlayerRequest) {
        write_frame(self.child.stdin.as_mut().unwrap(), request).unwrap();
    }

    fn next(&mut self) -> PlayerEvent {
        read_frame(&mut self.out).unwrap()
    }

    /// Seconds of sound that reached the speaker.
    fn played(&self) -> f32 {
        std::fs::metadata(&self.sink).map_or(0., |meta| meta.len() as f32 / 4. / 48_000.)
    }

    fn exits_cleanly(mut self) {
        let status = self.child.wait().unwrap();
        assert!(status.success(), "{status}");
        let _ = std::fs::remove_file(&self.sink);
    }
}

#[test]
fn a_voice_message_plays_to_its_end_and_the_process_goes() {
    let started = Instant::now();
    let mut player = Player::open("end", &fixture("tone.opus"), 0, 100);
    let PlayerEvent::Playing { at: 0, duration, rate: 100 } = player.next() else { panic!("not playing") };
    let playing = Instant::now();
    assert!((980..=1010).contains(&duration), "{duration} ms");
    let PlayerEvent::Ended { duration: ended } = player.next() else { panic!("did not end") };
    assert!(ended >= duration);
    // It took as long as the message is: it was played, not just read. The bound above is from
    // when it played: starting the process is slow on a busy machine.
    let (took, from_playing) = (started.elapsed(), playing.elapsed());
    assert!(took > Duration::from_millis(900) && from_playing < Duration::from_secs(3), "{took:?}, {from_playing:?} from playing");
    let played = player.played();
    assert!((0.98..1.02).contains(&played), "{played} s played");
    player.exits_cleanly();
}

#[test]
fn closing_stdin_pauses_and_says_where() {
    let wav = std::env::temp_dir().join(format!("tinyclient-play-{}-pause.wav", std::process::id()));
    silence(&wav, 30);
    let mut player = Player::open("pause", &wav.display().to_string(), 0, 100);
    let PlayerEvent::Playing { duration, .. } = player.next() else { panic!("not playing") };
    assert!(duration >= 30_000, "{duration} ms");
    let playing = Instant::now();
    std::thread::sleep(Duration::from_millis(400));
    // Measured, not assumed: a busy machine stretches the sleep, and the sound plays on meanwhile.
    let played = playing.elapsed().as_millis() as u32;
    drop(player.child.stdin.take());
    let event = player.next();
    let PlayerEvent::Stopped { at } = event else { panic!("did not stop: {event:?}") };
    assert!((played.saturating_sub(100)..=played + 100).contains(&at), "stopped at {at} ms after {played} ms of playing");
    player.exits_cleanly();
    let _ = std::fs::remove_file(&wav);
}

#[test]
fn twice_as_fast_takes_half_as_long_and_a_seek_jumps() {
    // Timed from when it plays: starting a process is no part of it, and is slow on a busy machine.
    let mut player = Player::open("fast", &fixture("tone.opus"), 0, 200);
    assert!(matches!(player.next(), PlayerEvent::Playing { rate: 200, .. }));
    let started = Instant::now();
    assert!(matches!(player.next(), PlayerEvent::Ended { .. }));
    let took = started.elapsed();
    assert!(took < Duration::from_millis(900), "{took:?} at 2x");
    player.exits_cleanly();

    let mut player = Player::open("seek", &fixture("tone.opus"), 0, 100);
    assert!(matches!(player.next(), PlayerEvent::Playing { .. }));
    player.ask(&PlayerRequest::Seek { at: 800 });
    assert!(matches!(player.next(), PlayerEvent::Playing { at: 800, .. }));
    assert!(matches!(player.next(), PlayerEvent::Ended { .. }));
    player.exits_cleanly();

    // Opened part of the way in, as a paused message resumes.
    let mut player = Player::open("resume", &fixture("tone.m4a"), 700, 100);
    assert!(matches!(player.next(), PlayerEvent::Playing { at: 700, .. }));
    let started = Instant::now();
    assert!(matches!(player.next(), PlayerEvent::Ended { .. }));
    assert!(started.elapsed() < Duration::from_millis(800));
    player.exits_cleanly();
}

#[test]
fn a_file_that_is_gone_or_not_audio_fails_in_words() {
    for (name, path, words) in [
        ("gone", "/nonexistent/voice.ogg".to_owned(), "The file is no longer on this computer."),
        ("text", fixture("../../Cargo.toml"), "This file can't be played."),
    ] {
        let mut player = Player::open(name, &path, 0, 100);
        let PlayerEvent::Failed { detail } = player.next() else { panic!("{name} did not fail") };
        assert_eq!(detail, words);
        assert_eq!(player.child.wait().unwrap().code(), Some(2));
        let _ = std::fs::remove_file(&player.sink);
    }
}

fn ebml_vint_size(len: usize) -> Vec<u8> {
    if len < 0x7F {
        vec![0x80 | (len as u8)]
    } else if len < 0x3FFF {
        let v = (len as u16) | 0x4000;
        v.to_be_bytes().to_vec()
    } else {
        let v = (len as u32) | 0x1000_0000;
        v.to_be_bytes().to_vec()
    }
}

fn ebml_elem(id: &[u8], payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(id.len() + 4 + payload.len());
    out.extend_from_slice(id);
    out.extend_from_slice(&ebml_vint_size(payload.len()));
    out.extend_from_slice(payload);
    out
}

/// Encodes a real multi-frame VP8 WebM video (no audio track) so `mediad --play` video tests run
/// deterministically on every platform without downloading external codecs.
fn write_vp8_webm(path: &Path, width: u32, height: u32, frame_count: usize, step_ms: u16) {
    let cfg = vp8_encoder::EncoderConfig::new(width, height, 20, 400_000);
    let mut enc = vp8_encoder::Encoder::new(cfg).expect("vp8 encoder");
    let (w, h) = (width as usize, height as usize);
    let mut frames = Vec::with_capacity(frame_count);
    for idx in 0..frame_count {
        let luma = (60 + (idx * 15) % 160) as u8;
        let mut i420 = vec![luma; w * h];
        i420.resize(w * h + (w / 2) * (h / 2) * 2, 128);
        let pic = vp8_decoder::Picture::from_i420(&i420, width, height).unwrap();
        let pkt = enc.encode(&pic, idx % 6 == 0).expect("vp8 encode").expect("vp8 packet");
        frames.push((idx as u16 * step_ms, idx % 6 == 0, pkt.data));
    }

    let mut header = Vec::new();
    header.extend_from_slice(&ebml_elem(&[0x42, 0x82], b"webm"));
    header.extend_from_slice(&ebml_elem(&[0x42, 0x87], &[2]));
    header.extend_from_slice(&ebml_elem(&[0x42, 0x85], &[2]));
    let ebml = ebml_elem(&[0x1A, 0x45, 0xDF, 0xA3], &header);

    let duration_ms = (frame_count as f64) * f64::from(step_ms);
    let mut info = Vec::new();
    info.extend_from_slice(&ebml_elem(&[0x2A, 0xD7, 0xB1], &1_000_000u32.to_be_bytes()));
    info.extend_from_slice(&ebml_elem(&[0x44, 0x89], &duration_ms.to_be_bytes()));
    let info = ebml_elem(&[0x15, 0x49, 0xA9, 0x66], &info);

    let mut video = Vec::new();
    video.extend_from_slice(&ebml_elem(&[0xB0], &(width as u16).to_be_bytes()));
    video.extend_from_slice(&ebml_elem(&[0xBA], &(height as u16).to_be_bytes()));
    let mut track = Vec::new();
    track.extend_from_slice(&ebml_elem(&[0xD7], &[1]));
    track.extend_from_slice(&ebml_elem(&[0x73, 0xC5], &[1]));
    track.extend_from_slice(&ebml_elem(&[0x83], &[1]));
    track.extend_from_slice(&ebml_elem(&[0x86], b"V_VP8"));
    track.extend_from_slice(&ebml_elem(&[0xE0], &video));
    let tracks = ebml_elem(&[0x16, 0x54, 0xAE, 0x6B], &ebml_elem(&[0xAE], &track));

    let mut cluster = Vec::new();
    cluster.extend_from_slice(&ebml_elem(&[0xE7], &[0]));
    for (ts, key, data) in frames {
        let mut block = Vec::with_capacity(4 + data.len());
        block.push(0x81); // track 1
        block.extend_from_slice(&(ts as i16).to_be_bytes());
        block.push(if key { 0x80 } else { 0x00 });
        block.extend_from_slice(&data);
        cluster.extend_from_slice(&ebml_elem(&[0xA3], &block));
    }
    let cluster = ebml_elem(&[0x1F, 0x43, 0xB6, 0x75], &cluster);

    let mut seg = Vec::new();
    seg.extend_from_slice(&info);
    seg.extend_from_slice(&tracks);
    seg.extend_from_slice(&cluster);
    let segment = ebml_elem(&[0x18, 0x53, 0x80, 0x67], &seg);

    let mut webm = Vec::with_capacity(ebml.len() + segment.len());
    webm.extend_from_slice(&ebml);
    webm.extend_from_slice(&segment);
    std::fs::write(path, webm).unwrap();
}

#[test]
fn a_vp8_webm_video_decodes_frames_seeks_backwards_and_ends() {
    let webm = std::env::temp_dir().join(format!("tinyclient-play-{}-clip.webm", std::process::id()));
    write_vp8_webm(&webm, 64, 48, 12, 50); // 600 ms
    let mut player = Player::open_with("vp8-video", &webm.display().to_string(), 0, 100, true, false, 100, false);

    let PlayerEvent::Playing { at: 0, duration, rate: 100 } = player.next() else {
        panic!("video did not start playing");
    };
    assert!((550..=650).contains(&duration), "unexpected video duration {duration} ms");

    // Wait for at least two decoded JPEG frames before seeking backwards to 0.
    let mut frames_before_seek = 0usize;
    let mut last_gen = 0u64;
    while frames_before_seek < 2 {
        match player.next() {
            PlayerEvent::Frame { path, width, height, generation } => {
                assert_eq!((width, height), (64, 48));
                assert!(generation > last_gen);
                if let Some(rest) = path.strip_prefix("bgra://") {
                    let (file, meta) = rest.rsplit_once('#').expect("bgra:// path must include #offset:wxh");
                    let (off_s, _) = meta.split_once(':').expect("bgra:// meta must include offset:wxh");
                    let offset: usize = off_s.parse().expect("valid ring offset");
                    let bytes = std::fs::read(file).expect("BGRA ring file on disk");
                    assert!(bytes.len() >= offset + 32 + 64 * 48 * 4, "ring slot too short");
                    assert_eq!(&bytes[offset..offset + 4], b"TCBG", "ring slot must start with TCBG magic");
                } else {
                    let bytes = std::fs::read(&path).expect("frame JPEG on disk");
                    assert!(bytes.starts_with(&[0xFF, 0xD8]), "frame must be a valid JPEG");
                }
                last_gen = generation;
                frames_before_seek += 1;
            }
            other => panic!("unexpected event while decoding video frames: {other:?}"),
        }
    }

    // Live volume change + backward seek on a cueless WebM must keep emitting new frames and end cleanly.
    player.ask(&PlayerRequest::Volume { volume: 40 });
    player.ask(&PlayerRequest::Seek { at: 0 });
    let mut saw_seek_playing = false;
    let mut frames_after_seek = 0usize;
    loop {
        match player.next() {
            PlayerEvent::Playing { at: 0, .. } => saw_seek_playing = true,
            PlayerEvent::Frame { generation, .. } => {
                assert!(generation > last_gen);
                last_gen = generation;
                if saw_seek_playing {
                    frames_after_seek += 1;
                }
            }
            PlayerEvent::Ended { .. } => break,
            other => panic!("unexpected event after seek: {other:?}"),
        }
    }
    assert!(saw_seek_playing, "backward seek should report Playing at 0");
    assert!(frames_after_seek >= 2, "backward seek must keep decoding frames, got {frames_after_seek}");
    player.exits_cleanly();
    let _ = std::fs::remove_file(&webm);
}

#[test]
fn a_looping_video_continues_emitting_frames_after_wrap_and_keeps_rate() {
    let webm = std::env::temp_dir().join(format!("tinyclient-play-{}-loop.webm", std::process::id()));
    write_vp8_webm(&webm, 64, 48, 8, 50); // 400 ms, 200 ms at 2x
    let mut player = Player::open_with("vp8-loop", &webm.display().to_string(), 0, 200, true, true, 0, true);

    let PlayerEvent::Playing { at: 0, rate: 200, .. } = player.next() else {
        panic!("looping video did not start");
    };
    let mut loops = 0usize;
    let mut frames_after_loop = 0usize;
    loop {
        match player.next() {
            PlayerEvent::Playing { at: 0, rate, .. } => {
                assert_eq!(rate, 200, "looping must preserve playback rate");
                loops += 1;
            }
            PlayerEvent::Frame { width: 64, height: 48, .. } => {
                if loops >= 1 {
                    frames_after_loop += 1;
                    if frames_after_loop >= 2 {
                        break;
                    }
                }
            }
            other => panic!("unexpected event while looping video: {other:?}"),
        }
    }
    assert!(loops >= 1);
    assert!(frames_after_loop >= 2);
    drop(player.child.stdin.take());
    // Drain any in-flight Frame before Stopped.
    loop {
        match player.next() {
            PlayerEvent::Stopped { .. } => break,
            PlayerEvent::Frame { .. } | PlayerEvent::Playing { .. } => {}
            other => panic!("unexpected event while stopping looping video: {other:?}"),
        }
    }
    player.exits_cleanly();
    let _ = std::fs::remove_file(&webm);
}
