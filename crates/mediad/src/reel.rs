//! Video playback picture pipeline, beside the audio [`crate::decode::Source`] already reads.
//!
//! Supports MP4 / MOV / M4V (`isomp4`) and WebM / MKV (`mkv`) containers across all five
//! platforms, decoding:
//! - H.264 / AVC: platform hardware/system decoder first (Windows Media Foundation D3D11 or CPU,
//!   macOS VideoToolbox, Linux FFmpeg VA-API/NVDEC, Android/iOS `platform`), falling back to
//!   OpenH264 on desktop.
//! - VP8: pure-Rust RFC 6386 decoder (`vp8-decoder`).
//! - AV1: pure-Rust decoder (`rusty_av1d`).
//!
//! Container headers are inspected by streaming/seeking (skipping `mdat` / `Cluster` payloads),
//! so arbitrarily large videos open in milliseconds with minimal memory. Painted frames are kept
//! in a small JPEG ring buffer so the GUI never races frame deletion, and MP4 seeks snap to the
//! preceding keyframe (`stss`) before decoding forward to the target timestamp.

use crate::av1::Av1Decoder;
use crate::picture::{self, Planes};
use crate::platform::{PixelFormat, VideoFrame};
use crate::vp8::Vp8Decoder;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
use openh264::formats::YUVSource;
use protocol::{annex_b_from_avcc, avc_config, AvcConfig, PlayerEvent};
use std::collections::VecDeque;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
#[cfg(not(any(target_os = "android", target_os = "ios")))]
use std::time::{Duration, Instant};
use symphonia::core::codecs::CODEC_TYPE_NULL;
use symphonia::core::errors::Error;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;
use symphonia::core::units::{Time, TimeBase};

const UNREADABLE: &str = "This video can't be played here.";
/// How far ahead of the clock a packet may be decoded, and minimum spacing between emitted JPEGs
/// (~30 fps).
const SLACK_MS: u32 = 40;
const FRAME_MS: u32 = 33;
/// Maximum painted dimensions for video playback JPEGs so 4K/1080p clips stay smooth.
const MAX_VIDEO_FRAME: (u32, u32) = (1280, 720);
/// Recent JPEG files kept on disk before unlinking the oldest, avoiding GUI read races.
const CANVAS_RING: usize = 4;
/// Safety cap when reading a single MP4 `moov` box or MKV `Tracks` element into memory.
const HEADER_LIMIT: u64 = 64 * 1024 * 1024;
/// Maximum packets decoded past `heard + SLACK_MS` while priming the very first frame (reordered
/// B-frames typically need 1–4 packets before the first picture emerges).
const PRIME_PACKETS: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Container {
    Mp4,
    Mkv,
}

#[derive(Debug, Clone)]
enum TrackCodec {
    H264(AvcConfig),
    Vp8,
    Av1,
}

#[derive(Debug, Clone)]
struct TrackInfo {
    container: Container,
    /// Matches Symphonia's `track.id`: 0-based `trak` index for MP4, `TrackNumber` for MKV.
    track_id: u32,
    codec: TrackCodec,
    /// Sorted keyframe timestamps in milliseconds (from MP4 `stss` + `stts`), when known.
    keyframes_ms: Vec<u32>,
    /// Fallback duration in milliseconds from container headers when Symphonia omits `n_frames`.
    duration_ms: u32,
}

trait FrameDecode {
    fn decode(&mut self, packet: &[u8], need_sets: bool) -> Result<Option<(u32, u32, Vec<u8>)>, String>;
    fn flush(&mut self) {}
}

fn rgb_of(frame: &VideoFrame) -> Option<(u32, u32, Vec<u8>)> {
    if !frame.is_whole() || frame.width == 0 || frame.height == 0 {
        return None;
    }
    let (y, u, v) = match frame.format {
        PixelFormat::I420 => {
            let y_len = frame.width as usize * frame.height as usize;
            let chroma = y_len / 4;
            (
                frame.data[..y_len].to_vec(),
                frame.data[y_len..y_len + chroma].to_vec(),
                frame.data[y_len + chroma..].to_vec(),
            )
        }
        PixelFormat::Nv12 => {
            let y_len = frame.width as usize * frame.height as usize;
            let mut u = Vec::with_capacity(y_len / 4);
            let mut v = Vec::with_capacity(y_len / 4);
            for pair in frame.data[y_len..].chunks_exact(2) {
                u.push(pair[0]);
                v.push(pair[1]);
            }
            (frame.data[..y_len].to_vec(), u, v)
        }
        PixelFormat::Rgba | PixelFormat::Bgra => {
            let bgra = frame.format == PixelFormat::Bgra;
            let mut colors = Vec::with_capacity(frame.data.len() / 4 * 3);
            for pixel in frame.data.chunks_exact(4) {
                if bgra {
                    colors.extend_from_slice(&[pixel[2], pixel[1], pixel[0]]);
                } else {
                    colors.extend_from_slice(&pixel[..3]);
                }
            }
            return Some((frame.width, frame.height, colors));
        }
    };
    let planes = Planes {
        width: frame.width as usize,
        height: frame.height as usize,
        y,
        u,
        v,
    };
    Some((frame.width, frame.height, picture::rgb(&planes)))
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn open_openh264_ready() -> Result<openh264::decoder::Decoder, String> {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        match picture::open_h264() {
            Ok(decoder) => return Ok(decoder),
            Err(why) if why == picture::CODEC_LATER && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(why) => return Err(why),
        }
    }
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
enum H264Backend {
    #[cfg(windows)]
    MediaFoundation(crate::mf_decoder::Decoder),
    #[cfg(target_os = "macos")]
    VideoToolbox(crate::vt_codec::Decoder),
    #[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))]
    Ffmpeg(crate::ffmpeg_codec::Decoder),
    OpenH264(openh264::decoder::Decoder),
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
impl H264Backend {
    fn open() -> Result<Self, String> {
        let software_only = crate::out::var_os("TINYCLIENT_DIR").is_some()
            && crate::out::var("TINYCLIENT_MEDIAD_VIDEO_CODEC").as_deref() == Some("software");
        if !software_only {
            #[cfg(windows)]
            {
                match crate::mf_decoder::Decoder::open_playback() {
                    Ok(decoder) => return Ok(Self::MediaFoundation(decoder)),
                    Err(why) => tracing::debug!(%why, "mediad: MF playback decoder unavailable; falling back to OpenH264"),
                }
            }
            #[cfg(target_os = "macos")]
            {
                match crate::vt_codec::Decoder::new() {
                    Ok(decoder) => return Ok(Self::VideoToolbox(decoder)),
                    Err(why) => tracing::debug!(%why, "mediad: VideoToolbox decoder unavailable; falling back to OpenH264"),
                }
            }
            #[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))]
            {
                match crate::ffmpeg_codec::Decoder::open() {
                    Ok(decoder) => return Ok(Self::Ffmpeg(decoder)),
                    Err(why) => tracing::debug!(%why, "mediad: FFmpeg HW decoder unavailable; falling back to OpenH264"),
                }
            }
        }
        open_openh264_ready().map(Self::OpenH264)
    }

    fn is_software(&self) -> bool {
        matches!(self, Self::OpenH264(_))
    }

    fn decode_annex_b(&mut self, annex_b: &[u8]) -> Result<Option<(u32, u32, Vec<u8>)>, String> {
        match self {
            #[cfg(windows)]
            Self::MediaFoundation(decoder) => match decoder.decode(annex_b)? {
                Some(frame) => Ok(rgb_of(&frame)),
                None => Ok(None),
            },
            #[cfg(target_os = "macos")]
            Self::VideoToolbox(decoder) => {
                use crate::platform::H264Decoder;
                match decoder.decode(annex_b)? {
                    Some(frame) => Ok(rgb_of(&frame)),
                    None => Ok(None),
                }
            }
            #[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))]
            Self::Ffmpeg(decoder) => {
                use crate::platform::H264Decoder;
                match decoder.decode(annex_b)? {
                    Some(frame) => Ok(rgb_of(&frame)),
                    None => Ok(None),
                }
            }
            Self::OpenH264(decoder) => {
                let Some(decoded) = decoder.decode(annex_b).map_err(|err| err.to_string())? else {
                    return Ok(None);
                };
                let (width, height) = decoded.dimensions();
                if width == 0 || height == 0 {
                    return Ok(None);
                }
                let mut colors = vec![0u8; width * height * 3];
                decoded.write_rgb8(&mut colors);
                Ok(Some((width as u32, height as u32, colors)))
            }
        }
    }

    fn flush(&mut self) {
        #[cfg(windows)]
        if let Self::MediaFoundation(decoder) = self {
            decoder.flush();
        }
    }
}

struct H264TrackDecoder {
    config: AvcConfig,
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    backend: H264Backend,
    #[cfg(any(target_os = "android", target_os = "ios"))]
    backend: Box<dyn crate::platform::H264Decoder>,
}

impl H264TrackDecoder {
    fn open(config: AvcConfig) -> Result<Self, String> {
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        let backend = H264Backend::open()?;
        #[cfg(any(target_os = "android", target_os = "ios"))]
        let backend = crate::platform::required()?.h264_decoder()?;
        Ok(Self { config, backend })
    }
}

impl FrameDecode for H264TrackDecoder {
    fn decode(&mut self, packet: &[u8], need_sets: bool) -> Result<Option<(u32, u32, Vec<u8>)>, String> {
        let Some(annex) = annex_b_from_avcc(packet, self.config.nal_length, &self.config.parameter_sets, need_sets) else {
            return Ok(None);
        };
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        {
            match self.backend.decode_annex_b(&annex) {
                Ok(frame) => Ok(frame),
                Err(why) if !self.backend.is_software() => {
                    tracing::warn!(%why, "mediad: hardware playback decoder failed; switching to OpenH264");
                    let mut sw = open_openh264_ready().map(H264Backend::OpenH264)?;
                    let with_sets = annex_b_from_avcc(packet, self.config.nal_length, &self.config.parameter_sets, true)
                        .unwrap_or(annex);
                    let res = sw.decode_annex_b(&with_sets);
                    self.backend = sw;
                    res
                }
                Err(why) => Err(why),
            }
        }
        #[cfg(any(target_os = "android", target_os = "ios"))]
        {
            let Some(frame) = self.backend.decode(&annex)? else {
                return Ok(None);
            };
            rgb_of(&frame).map(Some).ok_or_else(|| UNREADABLE.to_owned())
        }
    }

    fn flush(&mut self) {
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        self.backend.flush();
    }
}

struct Vp8TrackDecoder {
    inner: Vp8Decoder,
    awaiting_key: bool,
}

impl FrameDecode for Vp8TrackDecoder {
    fn decode(&mut self, packet: &[u8], _need_sets: bool) -> Result<Option<(u32, u32, Vec<u8>)>, String> {
        if self.awaiting_key {
            if !crate::vp8::is_key(packet) {
                return Ok(None);
            }
            self.awaiting_key = false;
        }
        let Some(planes) = self.inner.decode(packet).map_err(|()| UNREADABLE.to_owned())? else {
            return Ok(None);
        };
        let (w, h) = (planes.width as u32, planes.height as u32);
        Ok(Some((w, h, picture::rgb(&planes))))
    }

    fn flush(&mut self) {
        self.inner = Vp8Decoder::new();
        self.awaiting_key = true;
    }
}

struct Av1TrackDecoder(Av1Decoder);

impl FrameDecode for Av1TrackDecoder {
    fn decode(&mut self, packet: &[u8], _need_sets: bool) -> Result<Option<(u32, u32, Vec<u8>)>, String> {
        let Some(planes) = self.0.decode(packet).map_err(|()| UNREADABLE.to_owned())? else {
            return Ok(None);
        };
        let (w, h) = (planes.width as u32, planes.height as u32);
        Ok(Some((w, h, picture::rgb(&planes))))
    }

    fn flush(&mut self) {
        if let Ok(fresh) = Av1Decoder::new() {
            self.0 = fresh;
        }
    }
}

fn open_decoder(codec: TrackCodec) -> Result<Box<dyn FrameDecode>, String> {
    match codec {
        TrackCodec::H264(config) => H264TrackDecoder::open(config).map(|d| Box::new(d) as Box<dyn FrameDecode>),
        TrackCodec::Vp8 => Ok(Box::new(Vp8TrackDecoder { inner: Vp8Decoder::new(), awaiting_key: true })),
        TrackCodec::Av1 => Av1Decoder::new()
            .map(|d| Box::new(Av1TrackDecoder(d)) as Box<dyn FrameDecode>)
            .map_err(|()| {
                tracing::warn!("mediad: AV1 decoder failed to open");
                UNREADABLE.to_owned()
            }),
    }
}

// ---------------------------------------------------------------------------
// Streaming container inspection (MP4/MOV and MKV/WebM)
// ---------------------------------------------------------------------------

fn inspect_container(path: &Path) -> Result<TrackInfo, String> {
    let mut file = File::open(path).map_err(|_| UNREADABLE.to_owned())?;
    let mut head = [0u8; 16];
    let n = file.read(&mut head).map_err(|_| UNREADABLE.to_owned())?;
    if n < 8 {
        return Err(UNREADABLE.to_owned());
    }
    file.seek(SeekFrom::Start(0)).map_err(|_| UNREADABLE.to_owned())?;
    if head[..4] == [0x1A, 0x45, 0xDF, 0xA3] {
        return inspect_mkv(&mut file);
    }
    if matches!(&head[4..8], b"ftyp" | b"moov" | b"mdat" | b"wide" | b"free" | b"skip") {
        return inspect_mp4(&mut file);
    }
    Err(UNREADABLE.to_owned())
}

/// Walks top-level MP4 boxes via `Seek` (skipping `mdat` without reading it), reads `moov`,
/// and extracts the first decodable video track's codec config and keyframe index.
fn inspect_mp4(file: &mut File) -> Result<TrackInfo, String> {
    let file_len = file.metadata().map(|m| m.len()).unwrap_or(0);
    let mut pos = 0u64;
    let mut moov_bytes = None;
    while pos + 8 <= file_len {
        file.seek(SeekFrom::Start(pos)).map_err(|_| UNREADABLE.to_owned())?;
        let mut hdr = [0u8; 8];
        if file.read_exact(&mut hdr).is_err() {
            break;
        }
        let size32 = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as u64;
        let kind = [hdr[4], hdr[5], hdr[6], hdr[7]];
        let (box_size, header_len) = if size32 == 0 {
            (file_len.saturating_sub(pos), 8u64)
        } else if size32 == 1 {
            let mut ext = [0u8; 8];
            if file.read_exact(&mut ext).is_err() {
                break;
            }
            (u64::from_be_bytes(ext), 16u64)
        } else {
            (size32, 8u64)
        };
        if box_size < header_len || pos.saturating_add(box_size) > file_len {
            break;
        }
        let payload_len = box_size - header_len;
        if &kind == b"moov" {
            if payload_len > HEADER_LIMIT {
                return Err(UNREADABLE.to_owned());
            }
            let mut buf = vec![0u8; payload_len as usize];
            file.read_exact(&mut buf).map_err(|_| UNREADABLE.to_owned())?;
            moov_bytes = Some(buf);
            break;
        }
        pos = pos.saturating_add(box_size);
    }
    let moov = moov_bytes.ok_or_else(|| UNREADABLE.to_owned())?;
    parse_mp4_moov(&moov).ok_or_else(|| UNREADABLE.to_owned())
}

/// Iterates immediate child boxes inside an MP4 container box payload.
fn mp4_children(data: &[u8]) -> impl Iterator<Item = ([u8; 4], &[u8])> {
    let mut at = 0usize;
    std::iter::from_fn(move || {
        if at + 8 > data.len() {
            return None;
        }
        let size32 = u32::from_be_bytes([data[at], data[at + 1], data[at + 2], data[at + 3]]) as usize;
        let kind = [data[at + 4], data[at + 5], data[at + 6], data[at + 7]];
        let (box_size, header_len) = if size32 == 0 {
            (data.len() - at, 8usize)
        } else if size32 == 1 {
            if at + 16 > data.len() {
                return None;
            }
            let size64 = u64::from_be_bytes([
                data[at + 8],
                data[at + 9],
                data[at + 10],
                data[at + 11],
                data[at + 12],
                data[at + 13],
                data[at + 14],
                data[at + 15],
            ]);
            (usize::try_from(size64).ok()?, 16usize)
        } else {
            (size32, 8usize)
        };
        // Compared without adding: a size near the largest number must not wrap past the end.
        if box_size < header_len || box_size > data.len() - at {
            return None;
        }
        let payload = &data[at + header_len..at + box_size];
        at += box_size;
        Some((kind, payload))
    })
}

fn parse_mp4_moov(moov: &[u8]) -> Option<TrackInfo> {
    let mut trak_index = 0u32;
    for (kind, payload) in mp4_children(moov) {
        if &kind != b"trak" {
            continue;
        }
        let idx = trak_index;
        trak_index += 1;
        if let Some(info) = parse_mp4_trak(payload, idx) {
            return Some(info);
        }
    }
    None
}

fn parse_mp4_trak(trak: &[u8], trak_index: u32) -> Option<TrackInfo> {
    let mdia = mp4_children(trak).find(|(k, _)| k == b"mdia")?.1;
    let mut timescale = 0u32;
    let mut duration_ticks = 0u64;
    let mut is_video_handler = None;
    let mut minf = None;
    for (kind, payload) in mp4_children(mdia) {
        match &kind {
            b"mdhd" => {
                if let Some((ts, dur)) = parse_mdhd(payload) {
                    timescale = ts;
                    duration_ticks = dur;
                }
            }
            b"hdlr" => {
                // FullBox: 4 bytes version/flags + 4 bytes pre_defined + 4 bytes handler_type.
                if payload.len() >= 12 {
                    is_video_handler = Some(&payload[8..12] == b"vide");
                }
            }
            b"minf" => minf = Some(payload),
            _ => {}
        }
    }
    if is_video_handler == Some(false) {
        return None;
    }
    let stbl = mp4_children(minf?).find(|(k, _)| k == b"stbl")?.1;
    let mut codec = None;
    let mut stts: Vec<(u32, u32)> = Vec::new();
    let mut stss: Vec<u32> = Vec::new();
    for (kind, payload) in mp4_children(stbl) {
        match &kind {
            b"stsd" => codec = parse_stsd(payload),
            b"stts" => stts = parse_stts(payload),
            b"stss" => stss = parse_stss(payload),
            _ => {}
        }
    }
    let codec = codec?;
    let keyframes_ms = if timescale > 0 && !stss.is_empty() && !stts.is_empty() {
        build_keyframe_times(&stts, &stss, timescale)
    } else {
        Vec::new()
    };
    let duration_ms = if timescale > 0 && duration_ticks > 0 {
        ((duration_ticks as u128 * 1000) / u128::from(timescale)) as u32
    } else {
        0
    };
    Some(TrackInfo {
        container: Container::Mp4,
        track_id: trak_index,
        codec,
        keyframes_ms,
        duration_ms,
    })
}

fn parse_mdhd(payload: &[u8]) -> Option<(u32, u64)> {
    let version = *payload.first()?;
    if version == 0 && payload.len() >= 20 {
        let ts = u32::from_be_bytes([payload[12], payload[13], payload[14], payload[15]]);
        let dur = u32::from_be_bytes([payload[16], payload[17], payload[18], payload[19]]) as u64;
        Some((ts, dur))
    } else if version == 1 && payload.len() >= 32 {
        let ts = u32::from_be_bytes([payload[20], payload[21], payload[22], payload[23]]);
        let dur = u64::from_be_bytes([
            payload[24],
            payload[25],
            payload[26],
            payload[27],
            payload[28],
            payload[29],
            payload[30],
            payload[31],
        ]);
        Some((ts, dur))
    } else {
        None
    }
}

fn parse_stsd(payload: &[u8]) -> Option<TrackCodec> {
    // FullBox: 4 bytes version/flags + 4 bytes entry_count, followed by SampleEntry boxes.
    if payload.len() < 8 {
        return None;
    }
    for (entry_kind, entry) in mp4_children(&payload[8..]) {
        // VisualSampleEntry has 78 bytes of fixed header fields before child boxes (avcC, av1C, …).
        if matches!(&entry_kind, b"avc1" | b"avc3") {
            let sub = entry.get(78..).unwrap_or(&[]);
            for (sub_kind, sub_payload) in mp4_children(sub) {
                if &sub_kind == b"avcC" {
                    if let Some(cfg) = avc_config(sub_payload) {
                        return Some(TrackCodec::H264(cfg));
                    }
                }
            }
            // Fallback scan inside the sample entry for non-standard padding.
            let mut at = 4;
            while at + 4 < entry.len() {
                if &entry[at..at + 4] == b"avcC" {
                    let size = u32::from_be_bytes([entry[at - 4], entry[at - 3], entry[at - 2], entry[at - 1]]) as usize;
                    if size >= 8 && at + size - 4 <= entry.len() {
                        if let Some(cfg) = avc_config(&entry[at + 4..at + size - 4]) {
                            return Some(TrackCodec::H264(cfg));
                        }
                    }
                }
                at += 1;
            }
        } else if &entry_kind == b"av01" {
            return Some(TrackCodec::Av1);
        }
    }
    None
}

fn parse_stts(payload: &[u8]) -> Vec<(u32, u32)> {
    if payload.len() < 8 {
        return Vec::new();
    }
    let count = u32::from_be_bytes([payload[4], payload[5], payload[6], payload[7]]) as usize;
    let max_entries = (payload.len() - 8) / 8;
    let count = count.min(max_entries);
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let base = 8 + i * 8;
        let sample_count = u32::from_be_bytes([payload[base], payload[base + 1], payload[base + 2], payload[base + 3]]);
        let sample_delta = u32::from_be_bytes([payload[base + 4], payload[base + 5], payload[base + 6], payload[base + 7]]);
        out.push((sample_count, sample_delta));
    }
    out
}

fn parse_stss(payload: &[u8]) -> Vec<u32> {
    if payload.len() < 8 {
        return Vec::new();
    }
    let count = u32::from_be_bytes([payload[4], payload[5], payload[6], payload[7]]) as usize;
    let max_entries = (payload.len() - 8) / 4;
    let count = count.min(max_entries);
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let base = 8 + i * 4;
        out.push(u32::from_be_bytes([payload[base], payload[base + 1], payload[base + 2], payload[base + 3]]));
    }
    out
}

fn build_keyframe_times(stts: &[(u32, u32)], stss: &[u32], timescale: u32) -> Vec<u32> {
    let mut out = Vec::with_capacity(stss.len());
    let mut sample_idx = 1u64; // stss is 1-based
    let mut tick = 0u64;
    let mut stts_i = 0usize;
    let mut used_in_run = 0u64;
    for &sync_sample in stss {
        let target = u64::from(sync_sample);
        if target < sample_idx {
            continue;
        }
        while sample_idx < target && stts_i < stts.len() {
            let (run_count, delta) = (u64::from(stts[stts_i].0), u64::from(stts[stts_i].1));
            let remaining = run_count.saturating_sub(used_in_run);
            let step = (target - sample_idx).min(remaining);
            tick = tick.saturating_add(step.saturating_mul(delta));
            sample_idx += step;
            used_in_run += step;
            if used_in_run >= run_count {
                stts_i += 1;
                used_in_run = 0;
            }
        }
        let ms = ((tick as u128 * 1000) / u128::from(timescale)) as u32;
        if out.last().copied() != Some(ms) {
            out.push(ms);
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Streaming MKV / WebM EBML header inspection
// ---------------------------------------------------------------------------

fn read_vint_id(data: &[u8], at: &mut usize) -> Option<u32> {
    let first = *data.get(*at)?;
    if first == 0 {
        return None;
    }
    let width = first.leading_zeros() as usize + 1;
    if width > 4 || *at + width > data.len() {
        return None;
    }
    let mut val = 0u32;
    for b in &data[*at..*at + width] {
        val = (val << 8) | u32::from(*b);
    }
    *at += width;
    Some(val)
}

fn read_vint_size(data: &[u8], at: &mut usize) -> Option<Option<u64>> {
    let first = *data.get(*at)?;
    if first == 0 {
        return None;
    }
    let width = first.leading_zeros() as usize + 1;
    if width > 8 || *at + width > data.len() {
        return None;
    }
    let mask = 0xFFu8 >> width;
    let mut val = u64::from(first & mask);
    let mut all_ones = (first & mask) == mask;
    for &b in &data[*at + 1..*at + width] {
        val = (val << 8) | u64::from(b);
        all_ones &= b == 0xFF;
    }
    *at += width;
    Some((!all_ones).then_some(val))
}

fn read_file_ebml_header(file: &mut File, file_len: u64) -> Option<(u32, Option<u64>, u64)> {
    let start = file.stream_position().ok()?;
    if start >= file_len {
        return None;
    }
    let mut buf = [0u8; 16];
    let n = file.read(&mut buf).ok()?;
    let mut at = 0usize;
    let id = read_vint_id(&buf[..n], &mut at)?;
    let size = read_vint_size(&buf[..n], &mut at)?;
    let data_pos = start + at as u64;
    file.seek(SeekFrom::Start(data_pos)).ok()?;
    Some((id, size, data_pos))
}

fn inspect_mkv(file: &mut File) -> Result<TrackInfo, String> {
    let file_len = file.metadata().map(|m| m.len()).unwrap_or(0);
    // Skip EBML header element (0x1A45DFA3).
    let (ebml_id, ebml_size, ebml_data) = read_file_ebml_header(file, file_len).ok_or_else(|| UNREADABLE.to_owned())?;
    if ebml_id != 0x1A45_DFA3 {
        return Err(UNREADABLE.to_owned());
    }
    let seg_pos = ebml_data.saturating_add(ebml_size.ok_or_else(|| UNREADABLE.to_owned())?);
    file.seek(SeekFrom::Start(seg_pos)).map_err(|_| UNREADABLE.to_owned())?;
    // Enter Segment (0x18538067).
    let (seg_id, seg_size, seg_data) = read_file_ebml_header(file, file_len).ok_or_else(|| UNREADABLE.to_owned())?;
    if seg_id != 0x1853_8067 {
        return Err(UNREADABLE.to_owned());
    }
    let seg_end = seg_size.map_or(file_len, |s| seg_data.saturating_add(s).min(file_len));
    // Scan top-level Segment children until Tracks (0x1654AE6B) is found, skipping Clusters.
    let mut scanned = 0usize;
    while scanned < 64 {
        scanned += 1;
        let pos = file.stream_position().map_err(|_| UNREADABLE.to_owned())?;
        if pos >= seg_end {
            break;
        }
        let Some((id, size, data_pos)) = read_file_ebml_header(file, seg_end) else {
            break;
        };
        if id == 0x1654_AE6B {
            let len = size.ok_or_else(|| UNREADABLE.to_owned())?;
            if len > HEADER_LIMIT {
                return Err(UNREADABLE.to_owned());
            }
            let mut buf = vec![0u8; len as usize];
            file.read_exact(&mut buf).map_err(|_| UNREADABLE.to_owned())?;
            return parse_mkv_tracks(&buf).ok_or_else(|| UNREADABLE.to_owned());
        }
        // Unknown-size Cluster means we're past the headers.
        let Some(len) = size else {
            break;
        };
        let next = data_pos.saturating_add(len);
        if next <= pos || next > seg_end {
            break;
        }
        file.seek(SeekFrom::Start(next)).map_err(|_| UNREADABLE.to_owned())?;
    }
    Err(UNREADABLE.to_owned())
}

fn ebml_uint(bytes: &[u8]) -> u64 {
    let mut val = 0u64;
    for &b in bytes.iter().take(8) {
        val = (val << 8) | u64::from(b);
    }
    val
}

fn parse_mkv_tracks(tracks: &[u8]) -> Option<TrackInfo> {
    let mut at = 0usize;
    while at < tracks.len() {
        let id = read_vint_id(tracks, &mut at)?;
        let len = read_vint_size(tracks, &mut at)?? as usize;
        if at + len > tracks.len() {
            break;
        }
        let payload = &tracks[at..at + len];
        at += len;
        if id != 0xAE {
            continue; // TrackEntry
        }
        let mut entry_at = 0usize;
        let mut track_num = 0u32;
        let mut track_type = 0u64;
        let mut codec_id = String::new();
        let mut codec_private: Option<&[u8]> = None;
        while entry_at < payload.len() {
            let cid = read_vint_id(payload, &mut entry_at)?;
            let clen = read_vint_size(payload, &mut entry_at)?? as usize;
            if entry_at + clen > payload.len() {
                break;
            }
            let cdata = &payload[entry_at..entry_at + clen];
            entry_at += clen;
            match cid {
                0xD7 => track_num = ebml_uint(cdata) as u32,
                0x83 => track_type = ebml_uint(cdata),
                0x86 => codec_id = String::from_utf8_lossy(cdata).into_owned(),
                0x63A2 => codec_private = Some(cdata),
                _ => {}
            }
        }
        if track_type != 1 || track_num == 0 {
            continue;
        }
        let codec = match codec_id.as_str() {
            "V_MPEG4/ISO/AVC" => TrackCodec::H264(avc_config(codec_private?)?),
            "V_VP8" => TrackCodec::Vp8,
            "V_AV1" => TrackCodec::Av1,
            _ => continue,
        };
        return Some(TrackInfo {
            container: Container::Mkv,
            track_id: track_num,
            codec,
            keyframes_ms: Vec::new(),
            duration_ms: 0,
        });
    }
    None
}

fn open_format(path: &Path, container: Container) -> Result<Box<dyn FormatReader>, String> {
    let file = File::open(path).map_err(|_| UNREADABLE.to_owned())?;
    let mut hint = Hint::new();
    match container {
        Container::Mp4 => {
            hint.with_extension("mp4");
        }
        Container::Mkv => {
            hint.with_extension("webm");
        }
    }
    let stream = MediaSourceStream::new(Box::new(file), Default::default());
    let probed = symphonia::default::get_probe()
        .format(
            &hint,
            stream,
            &FormatOptions { enable_gapless: true, ..Default::default() },
            &MetadataOptions::default(),
        )
        .map_err(|_| UNREADABLE.to_owned())?;
    Ok(probed.format)
}

pub struct Reel {
    path: PathBuf,
    container: Container,
    format: Box<dyn FormatReader>,
    track: u32,
    time_base: TimeBase,
    /// Milliseconds, from the video track. The clock when the file has no audio.
    duration: u32,
    keyframes_ms: Vec<u32>,
    decoder: Box<dyn FrameDecode>,
    pending: Option<(u32, Vec<u8>)>,
    /// The next sample after a seek carries the parameter sets again.
    need_sets: bool,
    latest: Option<(u32, u32, Vec<u8>)>,
    /// Set when `latest` is newer than the JPEG on disk.
    fresh: bool,
    generation: u64,
    last_emit: Option<u32>,
    /// Ring buffer of recent JPEG files so the GUI never races unlink.
    recent: VecDeque<PathBuf>,
}

impl Drop for Reel {
    fn drop(&mut self) {
        while let Some(path) = self.recent.pop_front() {
            let _ = std::fs::remove_file(path);
        }
    }
}

impl Reel {
    pub fn open(path: &Path) -> Result<Reel, String> {
        let info = inspect_container(path)?;
        let format = open_format(path, info.container)?;
        let video = format
            .tracks()
            .iter()
            .find(|track| track.id == info.track_id && track.codec_params.time_base.is_some())
            .or_else(|| {
                format
                    .tracks()
                    .iter()
                    .find(|track| track.codec_params.codec == CODEC_TYPE_NULL && track.codec_params.time_base.is_some())
            })
            .ok_or_else(|| UNREADABLE.to_owned())?;
        let track = video.id;
        let time_base = video.codec_params.time_base.ok_or_else(|| UNREADABLE.to_owned())?;
        let frames = video.codec_params.n_frames.unwrap_or(0).saturating_sub(
            u64::from(video.codec_params.delay.unwrap_or(0)) + u64::from(video.codec_params.padding.unwrap_or(0)),
        );
        let time = time_base.calc_time(frames);
        let probed_ms = (time.seconds as f64 * 1000. + time.frac * 1000.).round() as u32;
        let duration = if probed_ms > 0 { probed_ms } else { info.duration_ms };
        let decoder = open_decoder(info.codec)?;
        Ok(Reel {
            path: path.to_path_buf(),
            container: info.container,
            format,
            track,
            time_base,
            duration,
            keyframes_ms: info.keyframes_ms,
            decoder,
            pending: None,
            need_sets: true,
            latest: None,
            fresh: false,
            generation: 0,
            last_emit: None,
            recent: VecDeque::new(),
        })
    }

    /// Milliseconds, or 0 when the container does not say.
    pub fn duration(&self) -> u32 {
        self.duration
    }

    /// Keyframe timestamp at or before `at` ms, when the container gave a sync table.
    fn keyframe_before(&self, at: u32) -> u32 {
        if self.keyframes_ms.is_empty() {
            return at;
        }
        let idx = self.keyframes_ms.partition_point(|&kf| kf <= at);
        if idx == 0 {
            self.keyframes_ms[0]
        } else {
            self.keyframes_ms[idx - 1]
        }
    }

    pub fn seek(&mut self, at: u32) -> Result<(), String> {
        let target = self.keyframe_before(at);
        let time = Time::new(u64::from(target / 1000), f64::from(target % 1000) / 1000.);
        if self.container == Container::Mkv && target == 0 {
            self.format = open_format(&self.path, self.container)?;
        } else {
            let seeked = self.format.seek(SeekMode::Accurate, SeekTo::Time { time, track_id: Some(self.track) });
            let landed_past = match &seeked {
                Ok(to) => {
                    let actual = self.time_base.calc_time(to.actual_ts);
                    let actual_ms = (actual.seconds as f64 * 1000. + actual.frac * 1000.).round() as u32;
                    actual_ms > target.saturating_add(50)
                }
                Err(_) => true,
            };
            if landed_past {
                if self.container == Container::Mkv {
                    // A WebM/MKV without Cues cannot seek backwards in place: re-open from the start
                    // so `catch_up` decodes cleanly from frame 0 to `at`.
                    self.format = open_format(&self.path, self.container)?;
                } else if seeked.is_err() {
                    return Err(UNREADABLE.to_owned());
                }
            }
        }
        self.decoder.flush();
        self.pending = None;
        self.need_sets = true;
        self.fresh = false;
        self.last_emit = None;
        Ok(())
    }

    /// Decodes up to where the clock has reached, and writes a JPEG when one is due.
    pub fn catch_up(&mut self, heard: u32) -> Result<Option<PlayerEvent>, String> {
        let mut primed = 0usize;
        loop {
            let (at, data) = if let Some(pending) = self.pending.take() {
                pending
            } else {
                match self.next_sample()? {
                    Some(sample) => sample,
                    None => break,
                }
            };
            let need_first = !self.fresh && self.last_emit.is_none();
            if at > heard.saturating_add(SLACK_MS) {
                if need_first && primed < PRIME_PACKETS {
                    primed += 1;
                } else {
                    self.pending = Some((at, data));
                    break;
                }
            }
            self.decode_sample(&data)?;
            if need_first && self.fresh && at >= heard {
                break;
            }
        }
        self.emit(heard)
    }

    fn next_sample(&mut self) -> Result<Option<(u32, Vec<u8>)>, String> {
        loop {
            let packet = match self.format.next_packet() {
                Ok(packet) => packet,
                Err(Error::IoError(err)) if err.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
                Err(Error::ResetRequired) => return Ok(None),
                Err(_) => return Err(UNREADABLE.to_owned()),
            };
            if packet.track_id() != self.track {
                continue;
            }
            let time = self.time_base.calc_time(packet.ts());
            let at = (time.seconds as f64 * 1000. + time.frac * 1000.).round() as u32;
            return Ok(Some((at, packet.data.to_vec())));
        }
    }

    fn decode_sample(&mut self, data: &[u8]) -> Result<(), String> {
        let need_sets = self.need_sets;
        self.need_sets = false;
        if let Some(picture) = self.decoder.decode(data, need_sets)? {
            self.latest = Some(picture);
            self.fresh = true;
        }
        Ok(())
    }

    fn emit(&mut self, heard: u32) -> Result<Option<PlayerEvent>, String> {
        if !self.fresh {
            return Ok(None);
        }
        if let Some(last) = self.last_emit {
            if heard >= last && heard.saturating_sub(last) < FRAME_MS {
                return Ok(None);
            }
        }
        let Some((width, height, colors)) = self.latest.as_ref() else {
            return Ok(None);
        };
        let (pw, ph, painted_rgb);
        let rgb_slice = if *width > MAX_VIDEO_FRAME.0 || *height > MAX_VIDEO_FRAME.1 {
            let (tw, th) = picture::fit(*width, *height, MAX_VIDEO_FRAME.0, MAX_VIDEO_FRAME.1);
            painted_rgb = picture::scale_rgb(colors, *width, *height, tw, th);
            pw = tw;
            ph = th;
            painted_rgb.as_slice()
        } else {
            pw = *width;
            ph = *height;
            colors.as_slice()
        };
        self.generation += 1;
        let Some(path) = picture::paint_rgb(rgb_slice, pw, ph, self.generation) else {
            return Ok(None);
        };
        self.recent.push_back(path.clone());
        while self.recent.len() > CANVAS_RING {
            if let Some(old) = self.recent.pop_front() {
                let _ = std::fs::remove_file(old);
            }
        }
        self.fresh = false;
        self.last_emit = Some(heard);
        Ok(Some(PlayerEvent::Frame {
            path: path.display().to_string(),
            width: pw,
            height: ph,
            generation: self.generation,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_box_with_an_impossible_size_ends_the_walk() {
        let mut data = vec![0, 0, 0, 8, b'f', b'r', b'e', b'e', 0, 0, 0, 1, b't', b'r', b'a', b'k'];
        data.extend_from_slice(&[0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xfc]);
        data.extend_from_slice(&[0; 16]);
        assert_eq!(mp4_children(&data).count(), 1);
        assert!(parse_mp4_moov(&data).is_none());
    }

    fn box_of(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(8 + payload.len());
        out.extend_from_slice(&((8 + payload.len()) as u32).to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(payload);
        out
    }

    #[test]
    fn mp4_streaming_inspector_skips_large_mdat_and_reads_keyframes() {
        // Build a valid minimal MP4 using protocol::round_mp4, which has ftyp + mdat + moov + avcC.
        let sample_mp4 = protocol::round_mp4(64, &[vec![0, 0, 0, 1, 0x67, 0x42, 0x00, 0x0a, 0, 0, 0, 1, 0x68, 0xce, 0x38, 0x80, 0, 0, 0, 1, 0x65, 1, 2, 3]], 100);
        let path = std::env::temp_dir().join(format!("tinyclient-reel-inspect-{}.mp4", std::process::id()));
        std::fs::write(&path, &sample_mp4.bytes).unwrap();
        let info = inspect_container(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(info.container, Container::Mp4);
        assert_eq!(info.track_id, 0);
        assert!(matches!(info.codec, TrackCodec::H264(_)));
    }

    #[test]
    fn keyframe_table_snaps_to_preceding_sync_sample() {
        let stts = vec![(100, 1000)]; // 100 frames at 1000 ticks each, timescale 10_000 -> 100 ms/frame
        let stss = vec![1, 11, 21, 51]; // 0 ms, 1000 ms, 2000 ms, 5000 ms
        let times = build_keyframe_times(&stts, &stss, 10_000);
        assert_eq!(times, vec![0, 1000, 2000, 5000]);
    }

    #[test]
    fn mp4_av1_track_is_detected() {
        let mut entry = vec![0u8; 78];
        entry[77] = 0;
        let av01 = box_of(b"av01", &entry);
        let mut stsd_payload = vec![0u8; 8];
        stsd_payload[4..8].copy_from_slice(&1u32.to_be_bytes());
        stsd_payload.extend_from_slice(&av01);
        let stsd = box_of(b"stsd", &stsd_payload);
        let stbl = box_of(b"stbl", &stsd);
        let minf = box_of(b"minf", &stbl);
        let mut hdlr_payload = vec![0u8; 12];
        hdlr_payload[8..12].copy_from_slice(b"vide");
        let hdlr = box_of(b"hdlr", &hdlr_payload);
        let mut mdia_payload = Vec::new();
        mdia_payload.extend_from_slice(&hdlr);
        mdia_payload.extend_from_slice(&minf);
        let mdia = box_of(b"mdia", &mdia_payload);
        let trak = box_of(b"trak", &mdia);
        let info = parse_mp4_moov(&trak).unwrap();
        assert!(matches!(info.codec, TrackCodec::Av1));
    }

    #[test]
    fn mkv_vp8_track_is_detected() {
        // Build a minimal MKV Tracks element with TrackEntry: TrackNumber=1, TrackType=1 (video), CodecID="V_VP8".
        fn elem(id: &[u8], data: &[u8]) -> Vec<u8> {
            let mut out = id.to_vec();
            assert!(data.len() < 127);
            out.push(0x80 | data.len() as u8);
            out.extend_from_slice(data);
            out
        }
        let mut entry = Vec::new();
        entry.extend_from_slice(&elem(&[0xD7], &[1])); // TrackNumber = 1
        entry.extend_from_slice(&elem(&[0x83], &[1])); // TrackType = video
        entry.extend_from_slice(&elem(&[0x86], b"V_VP8")); // CodecID
        let tracks = elem(&[0xAE], &entry);
        let info = parse_mkv_tracks(&tracks).unwrap();
        assert_eq!(info.container, Container::Mkv);
        assert_eq!(info.track_id, 1);
        assert!(matches!(info.codec, TrackCodec::Vp8));
    }
}
