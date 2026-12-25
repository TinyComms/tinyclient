//! Video playback picture pipeline, beside the audio [`crate::decode::Source`] already reads.
//!
//! Supports MP4 / MOV / M4V (`isomp4`) and WebM / MKV (`mkv`) containers across all five
//! platforms, decoding:
//! - H.264 / AVC: platform hardware/system decoder first (Windows Media Foundation D3D11 or CPU,
//!   macOS VideoToolbox, Linux FFmpeg VA-API/NVDEC, Android/iOS `platform`), falling back to
//!   OpenH264 on desktop.
//! - HEVC and VP9: Windows Media Foundation, when the machine has the codec's Store extension.
//!   Other systems say the format can't be played here.
//! - VP8: pure-Rust RFC 6386 decoder (`vp8-decoder`).
//! - AV1: pure-Rust decoder (`rusty_av1d`).
//!
//! Container headers are inspected by streaming/seeking (skipping `mdat` / `Cluster` payloads),
//! so arbitrarily large videos open in milliseconds with minimal memory, and MP4 seeks snap to the
//! preceding keyframe (`stss`) before decoding forward to the target timestamp.
//!
//! Decoded pictures stay as the decoder made them (NV12 / I420) until one is shown. Only a
//! picture that is shown is converted to BGRA8 (and shrunk, when it is larger than the cap) and
//! written into a ring file ([`crate::picture::BgraRing`]): no JPEG, no file made or deleted per
//! frame.
//!
//! [`VideoThread`] runs the demux and decode on a thread of its own, paced by the
//! [`MasterClock`] the audio loop keeps. A picture is shown when the container's own timestamp
//! for it is reached, not on the audio loop's 20 ms beat. [`frames_command`] is `mediad --frames`:
//! the whole of a short clip as BGRA frames on stdout, for the window to play inline.

use crate::av1::Av1Decoder;
use crate::picture::{self, BgraRing, Planes};
use crate::platform::{PixelFormat, VideoFrame};
use crate::vp8::Vp8Decoder;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
use openh264::formats::YUVSource;
use protocol::{annex_b_from_avcc, avc_config, AvcConfig, PlayerEvent};
use std::cmp::Reverse;
use std::collections::{BinaryHeap, VecDeque};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::Arc;
use std::time::{Duration, Instant};
use symphonia::core::codecs::CODEC_TYPE_NULL;
use symphonia::core::errors::Error;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;
use symphonia::core::units::{Time, TimeBase};

const UNREADABLE: &str = "This video can't be played here.";
/// Maximum painted dimensions for video playback so 4K/1080p clips stay smooth.
const MAX_VIDEO_FRAME: (u32, u32) = (1280, 720);
/// Safety cap when reading a single MP4 `moov` box or MKV `Tracks` element into memory.
const HEADER_LIMIT: u64 = 64 * 1024 * 1024;
/// Decoded pictures the video thread holds ahead of the clock.
const QUEUE_MAX: usize = 6;
/// Packets the video thread decodes without showing anything while every picture it holds is
/// already late (after a seek), before it shows the newest anyway.
const CATCH_UP_PACKETS: usize = 48;
/// The longest the video thread sleeps before it looks at the clock again.
const WAKE: Duration = Duration::from_millis(40);
/// How far past the audio loop's last word the clock reads on its own. The loop speaks at least
/// every 20 ms while it plays, so this only matters when it stalls.
const CLOCK_LEAD_MS: u32 = 50;
/// The most pictures a decoder holds back to reorder (H.264's DPB), so a packet that never
/// produced one cannot skew every timestamp after it.
const MAX_REORDER: usize = 16;
/// `mediad --frames` stops before its frames, in BGRA, come to more than this (what the window
/// takes for one message).
const FRAMES_BUDGET: usize = 16 * 1024 * 1024;
/// The most frames `mediad --frames` returns.
const FRAMES_MAX: usize = 180;
/// The first four bytes of `mediad --frames`' output.
pub const FRAMES_MAGIC: [u8; 4] = *b"TCFR";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Container {
    Mp4,
    Mkv,
}

/// An HEVC decoder configuration record (`hvcC`, or an MKV track's CodecPrivate), as Annex B.
#[derive(Debug, Clone)]
struct HevcConfig {
    /// Bytes of each NAL's length in a sample.
    nal_length: usize,
    /// The VPS, SPS and PPS, each behind a start code.
    parameter_sets: Vec<u8>,
}

#[derive(Debug, Clone)]
enum TrackCodec {
    H264(AvcConfig),
    Hevc(HevcConfig),
    Vp8,
    Vp9,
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

/// One decoded picture, kept as the decoder produced it until it is shown.
pub(crate) enum Raw {
    /// Tightly packed NV12 or I420 (or BGRA / RGBA from a platform decoder).
    Frame(VideoFrame),
    /// I420 planes with the row strides of the decoder's own buffers (OpenH264's, so desktop only).
    #[cfg_attr(any(target_os = "android", target_os = "ios"), allow(dead_code))]
    Planar { width: usize, height: usize, y: Vec<u8>, u: Vec<u8>, v: Vec<u8>, strides: (usize, usize, usize) },
    /// The pure-Rust decoders' planes.
    Planes(Planes),
}

impl Raw {
    pub(crate) fn size(&self) -> (u32, u32) {
        match self {
            Raw::Frame(frame) => (frame.width, frame.height),
            Raw::Planar { width, height, .. } => (*width as u32, *height as u32),
            Raw::Planes(planes) => (planes.width as u32, planes.height as u32),
        }
    }

    /// The picture as tightly packed BGRA8 at its own size. `None` for one that is not whole.
    pub(crate) fn to_bgra(&self) -> Option<Vec<u8>> {
        match self {
            Raw::Frame(frame) => {
                if !frame.is_whole() || frame.width == 0 || frame.height == 0 {
                    return None;
                }
                let (width, height) = (frame.width as usize, frame.height as usize);
                match frame.format {
                    PixelFormat::Nv12 => picture::nv12_to_bgra(&frame.data, width, height),
                    PixelFormat::I420 => {
                        let (luma, chroma) = (width * height, (width / 2) * (height / 2));
                        picture::i420_to_bgra(
                            &frame.data[..luma],
                            &frame.data[luma..luma + chroma],
                            &frame.data[luma + chroma..],
                            (width, width / 2, width / 2),
                            width,
                            height,
                        )
                    }
                    PixelFormat::Bgra => Some(frame.data.clone()),
                    PixelFormat::Rgba => Some(frame.data.chunks_exact(4).flat_map(|px| [px[2], px[1], px[0], px[3]]).collect()),
                }
            }
            Raw::Planar { width, height, y, u, v, strides } => picture::i420_to_bgra(y, u, v, *strides, *width, *height),
            Raw::Planes(planes) => picture::planes_to_bgra(planes),
        }
    }
}

/// One picture and when the container says it is shown.
pub struct Decoded {
    pts_ms: u32,
    raw: Raw,
}

trait FrameDecode {
    /// One packet in (`pts_us` is its timestamp in microseconds); every picture it released out,
    /// in display order.
    fn decode(&mut self, packet: &[u8], pts_us: i64, need_sets: bool) -> Result<Vec<Raw>, String>;
    /// The pictures still held back at the end of the stream.
    fn drain(&mut self) -> Vec<Raw> {
        Vec::new()
    }
    fn flush(&mut self) {}
    /// True when pictures come out later, and in another order, than their packets went in.
    fn reorders(&self) -> bool {
        false
    }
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

    /// Every picture this access unit released, as the decoder made them.
    fn decode_annex_b(&mut self, annex_b: &[u8], pts_us: i64) -> Result<Vec<Raw>, String> {
        match self {
            #[cfg(windows)]
            Self::MediaFoundation(decoder) => Ok(decoder.decode_frames(annex_b, pts_us.saturating_mul(10))?.into_iter().map(Raw::Frame).collect()),
            #[cfg(target_os = "macos")]
            Self::VideoToolbox(decoder) => {
                use crate::platform::H264Decoder;
                let _ = pts_us;
                Ok(decoder.decode(annex_b)?.into_iter().map(Raw::Frame).collect())
            }
            #[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))]
            Self::Ffmpeg(decoder) => {
                use crate::platform::H264Decoder;
                let _ = pts_us;
                Ok(decoder.decode(annex_b)?.into_iter().map(Raw::Frame).collect())
            }
            Self::OpenH264(decoder) => {
                let _ = pts_us;
                let Some(decoded) = decoder.decode(annex_b).map_err(|err| err.to_string())? else {
                    return Ok(Vec::new());
                };
                let (width, height) = decoded.dimensions();
                if width == 0 || height == 0 {
                    return Ok(Vec::new());
                }
                // Copied as they are, with the decoder's strides: the conversion waits for the
                // picture to be shown.
                Ok(vec![Raw::Planar {
                    width,
                    height,
                    y: decoded.y().to_vec(),
                    u: decoded.u().to_vec(),
                    v: decoded.v().to_vec(),
                    strides: decoded.strides(),
                }])
            }
        }
    }

    fn flush(&mut self) {
        #[cfg(windows)]
        if let Self::MediaFoundation(decoder) = self {
            decoder.flush();
        }
    }

    fn drain(&mut self) -> Vec<Raw> {
        #[cfg(windows)]
        if let Self::MediaFoundation(decoder) = self {
            return decoder.drain().unwrap_or_default().into_iter().map(Raw::Frame).collect();
        }
        Vec::new()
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
    fn decode(&mut self, packet: &[u8], pts_us: i64, need_sets: bool) -> Result<Vec<Raw>, String> {
        let Some(annex) = annex_b_from_avcc(packet, self.config.nal_length, &self.config.parameter_sets, need_sets) else {
            return Ok(Vec::new());
        };
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        {
            match self.backend.decode_annex_b(&annex, pts_us) {
                Ok(frames) => Ok(frames),
                Err(why) if !self.backend.is_software() => {
                    tracing::warn!(%why, "mediad: hardware playback decoder failed; switching to OpenH264");
                    let mut sw = open_openh264_ready().map(H264Backend::OpenH264)?;
                    let with_sets = annex_b_from_avcc(packet, self.config.nal_length, &self.config.parameter_sets, true)
                        .unwrap_or(annex);
                    let res = sw.decode_annex_b(&with_sets, pts_us);
                    self.backend = sw;
                    res
                }
                Err(why) => Err(why),
            }
        }
        #[cfg(any(target_os = "android", target_os = "ios"))]
        {
            let _ = pts_us;
            Ok(self.backend.decode(&annex)?.into_iter().map(Raw::Frame).collect())
        }
    }

    fn drain(&mut self) -> Vec<Raw> {
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        {
            self.backend.drain()
        }
        #[cfg(any(target_os = "android", target_os = "ios"))]
        {
            Vec::new()
        }
    }

    fn flush(&mut self) {
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        self.backend.flush();
    }

    fn reorders(&self) -> bool {
        true
    }
}

/// HEVC and VP9 through Media Foundation, which takes the codec's Store extension.
#[cfg(windows)]
struct MfTrackDecoder {
    inner: crate::mf_decoder::Decoder,
    /// HEVC only: a sample is length-prefixed and goes in as Annex B. VP9's goes in as it is.
    hevc: Option<HevcConfig>,
}

#[cfg(windows)]
impl FrameDecode for MfTrackDecoder {
    fn decode(&mut self, packet: &[u8], pts_us: i64, need_sets: bool) -> Result<Vec<Raw>, String> {
        let pts = pts_us.saturating_mul(10);
        let frames = match &self.hevc {
            Some(config) => {
                let Some(annex) = annex_b_from_hvcc(packet, config.nal_length, &config.parameter_sets, need_sets) else {
                    return Ok(Vec::new());
                };
                self.inner.decode_frames(&annex, pts)?
            }
            None => self.inner.decode_frames(packet, pts)?,
        };
        Ok(frames.into_iter().map(Raw::Frame).collect())
    }

    fn drain(&mut self) -> Vec<Raw> {
        self.inner.drain().unwrap_or_default().into_iter().map(Raw::Frame).collect()
    }

    fn flush(&mut self) {
        self.inner.flush();
    }

    fn reorders(&self) -> bool {
        self.hevc.is_some()
    }
}

#[cfg(windows)]
fn open_mf_decoder(codec: TrackCodec) -> Result<Box<dyn FrameDecode>, String> {
    let (kind, hevc) = match codec {
        TrackCodec::Hevc(config) => (crate::mf_decoder::Codec::Hevc, Some(config)),
        _ => (crate::mf_decoder::Codec::Vp9, None),
    };
    let inner = crate::mf_decoder::Decoder::open_playback_for(kind)?;
    Ok(Box::new(MfTrackDecoder { inner, hevc }))
}

#[cfg(not(windows))]
fn open_mf_decoder(_codec: TrackCodec) -> Result<Box<dyn FrameDecode>, String> {
    tracing::warn!("mediad: HEVC and VP9 playback needs Windows Media Foundation");
    Err("This video's format (HEVC or VP9) can't be played on this device yet.".to_owned())
}

struct Vp8TrackDecoder {
    inner: Vp8Decoder,
    awaiting_key: bool,
}

impl FrameDecode for Vp8TrackDecoder {
    fn decode(&mut self, packet: &[u8], _pts_us: i64, _need_sets: bool) -> Result<Vec<Raw>, String> {
        if self.awaiting_key {
            if !crate::vp8::is_key(packet) {
                return Ok(Vec::new());
            }
            self.awaiting_key = false;
        }
        let planes = self.inner.decode(packet).map_err(|()| UNREADABLE.to_owned())?;
        Ok(planes.into_iter().map(Raw::Planes).collect())
    }

    fn flush(&mut self) {
        self.inner = Vp8Decoder::new();
        self.awaiting_key = true;
    }
}

struct Av1TrackDecoder(Av1Decoder);

impl FrameDecode for Av1TrackDecoder {
    fn decode(&mut self, packet: &[u8], _pts_us: i64, _need_sets: bool) -> Result<Vec<Raw>, String> {
        let planes = self.0.decode(packet).map_err(|()| UNREADABLE.to_owned())?;
        Ok(planes.into_iter().map(Raw::Planes).collect())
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
        TrackCodec::Hevc(_) | TrackCodec::Vp9 => open_mf_decoder(codec),
        TrackCodec::Vp8 => Ok(Box::new(Vp8TrackDecoder { inner: Vp8Decoder::new(), awaiting_key: true })),
        TrackCodec::Av1 => Av1Decoder::new()
            .map(|d| Box::new(Av1TrackDecoder(d)) as Box<dyn FrameDecode>)
            .map_err(|()| {
                tracing::warn!("mediad: AV1 decoder failed to open");
                UNREADABLE.to_owned()
            }),
    }
}

/// An `hvcC` record (ISO 14496-15) or an MKV HEVC CodecPrivate: the NAL length size and the VPS,
/// SPS and PPS it carries, as Annex B.
fn hevc_config(record: &[u8]) -> Option<HevcConfig> {
    if record.len() < 23 || record[0] != 1 {
        return None;
    }
    let nal_length = usize::from(record[21] & 3) + 1;
    let mut parameter_sets = Vec::new();
    let mut at = 23usize;
    for _ in 0..record[22] {
        let count = u16::from_be_bytes([*record.get(at + 1)?, *record.get(at + 2)?]);
        at += 3;
        for _ in 0..count {
            let len = usize::from(u16::from_be_bytes([*record.get(at)?, *record.get(at + 1)?]));
            at += 2;
            parameter_sets.extend_from_slice(&[0, 0, 0, 1]);
            parameter_sets.extend_from_slice(record.get(at..at + len)?);
            at += len;
        }
    }
    Some(HevcConfig { nal_length, parameter_sets })
}

/// Length-prefixed HEVC NALs (a sample of `hvc1` / `hev1`) as Annex B. `with_sets` puts the
/// parameter sets in front, which a seek needs, and so does an intra random access picture
/// (IDR, CRA, BLA). A buffer that is already Annex B is kept.
fn annex_b_from_hvcc(packet: &[u8], nal_length: usize, parameter_sets: &[u8], with_sets: bool) -> Option<Vec<u8>> {
    if packet.starts_with(&[0, 0, 0, 1]) || packet.starts_with(&[0, 0, 1]) {
        let mut out = Vec::new();
        if with_sets {
            out.extend_from_slice(parameter_sets);
        }
        out.extend_from_slice(packet);
        return Some(out);
    }
    if !matches!(nal_length, 1 | 2 | 4) || packet.is_empty() {
        return None;
    }
    let mut nals = Vec::with_capacity(packet.len() + 8);
    let (mut at, mut random_access) = (0usize, false);
    while at + nal_length <= packet.len() {
        let len = packet[at..at + nal_length].iter().fold(0usize, |len, byte| (len << 8) | usize::from(*byte));
        at += nal_length;
        if len == 0 || at + len > packet.len() {
            return None;
        }
        let nal = &packet[at..at + len];
        if (16..=23).contains(&((nal[0] >> 1) & 0x3f)) {
            random_access = true;
        }
        nals.extend_from_slice(&[0, 0, 0, 1]);
        nals.extend_from_slice(nal);
        at += len;
    }
    if nals.is_empty() || packet[at..].iter().any(|byte| *byte != 0) {
        return None;
    }
    let mut out = Vec::with_capacity(parameter_sets.len() + nals.len());
    if with_sets || random_access {
        out.extend_from_slice(parameter_sets);
    }
    out.extend_from_slice(&nals);
    Some(out)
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
        } else if matches!(&entry_kind, b"hvc1" | b"hev1") {
            for (sub_kind, sub_payload) in mp4_children(entry.get(78..).unwrap_or(&[])) {
                if &sub_kind == b"hvcC" {
                    if let Some(cfg) = hevc_config(sub_payload) {
                        return Some(TrackCodec::Hevc(cfg));
                    }
                }
            }
        } else if &entry_kind == b"vp09" {
            return Some(TrackCodec::Vp9);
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
    // An eight-byte size has no payload bits in the first byte.
    let mask = (0xFFu16 >> width) as u8;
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
            "V_MPEGH/ISO/HEVC" => TrackCodec::Hevc(hevc_config(codec_private?)?),
            "V_VP8" => TrackCodec::Vp8,
            "V_VP9" => TrackCodec::Vp9,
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

/// When each picture is shown. A decoder with B-frames releases pictures later, and in another
/// order, than their packets went in, but always in display order: the n-th picture out is the
/// n-th earliest timestamp in. So the timestamps of the packets in are held sorted, and each
/// picture out takes the smallest. A decoder that does not reorder (VP8, AV1, VP9) gives each
/// picture the timestamp of the packet that made it.
#[derive(Default)]
struct Stamper {
    reorders: bool,
    held: BinaryHeap<Reverse<i64>>,
}

impl Stamper {
    fn push(&mut self, pts_us: i64) {
        if self.reorders {
            self.held.push(Reverse(pts_us));
            // A packet that never made a picture would stay the smallest forever.
            while self.held.len() > MAX_REORDER {
                self.held.pop();
            }
        }
    }

    fn take(&mut self, own: i64) -> i64 {
        if self.reorders {
            self.held.pop().map_or(own, |Reverse(pts_us)| pts_us)
        } else {
            own
        }
    }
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
    stamper: Stamper,
    /// The next sample after a seek carries the parameter sets again.
    need_sets: bool,
    eof: bool,
    /// The newest packet's timestamp, which stamps what the decoder holds back at the end.
    last_pts: i64,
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
        let stamper = Stamper { reorders: decoder.reorders(), held: BinaryHeap::new() };
        Ok(Reel {
            path: path.to_path_buf(),
            container: info.container,
            format,
            track,
            time_base,
            duration,
            keyframes_ms: info.keyframes_ms,
            decoder,
            stamper,
            need_sets: true,
            eof: false,
            last_pts: 0,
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
                    // so decoding runs cleanly from frame 0 to `at`.
                    self.format = open_format(&self.path, self.container)?;
                } else if seeked.is_err() {
                    return Err(UNREADABLE.to_owned());
                }
            }
        }
        self.decoder.flush();
        self.stamper.held.clear();
        self.need_sets = true;
        self.eof = false;
        Ok(())
    }

    /// True once the last packet was read and what the decoder held back came out.
    pub(crate) fn is_eof(&self) -> bool {
        self.eof
    }

    /// Reads packets until the decoder releases pictures, and returns them in display order. At
    /// the end of the file the decoder is drained once (the last reordered pictures), then every
    /// call is empty and [`Self::is_eof`] is true.
    pub(crate) fn next_frames(&mut self) -> Result<Vec<Decoded>, String> {
        while !self.eof {
            let Some((pts_us, data)) = self.next_sample()? else {
                self.eof = true;
                let held = self.decoder.drain();
                let last = self.last_pts;
                return Ok(self.stamped(held, last));
            };
            self.last_pts = pts_us;
            self.stamper.push(pts_us);
            let need_sets = std::mem::replace(&mut self.need_sets, false);
            let released = self.decoder.decode(&data, pts_us, need_sets)?;
            if !released.is_empty() {
                return Ok(self.stamped(released, pts_us));
            }
        }
        Ok(Vec::new())
    }

    fn stamped(&mut self, pictures: Vec<Raw>, own: i64) -> Vec<Decoded> {
        pictures
            .into_iter()
            .map(|raw| Decoded { pts_ms: ((self.stamper.take(own).max(0) + 500) / 1000) as u32, raw })
            .collect()
    }

    /// The next packet of the video track and its timestamp in microseconds.
    fn next_sample(&mut self) -> Result<Option<(i64, Vec<u8>)>, String> {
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
            let us = (time.seconds as f64 * 1_000_000. + time.frac * 1_000_000.).round() as i64;
            return Ok(Some((us, packet.data.to_vec())));
        }
    }
}

// ---------------------------------------------------------------------------
// Showing a picture: BGRA8 into the ring file
// ---------------------------------------------------------------------------

/// `raw`, shrunk to fit inside `most`, into the next slot of `ring`: what the window is told, and
/// the size it was written at. A picture the ring cannot hold makes a new one.
pub(crate) fn into_ring(ring: &mut Option<BgraRing>, raw: &Raw, most: (u32, u32)) -> Option<(String, u32, u32)> {
    let (mut width, mut height) = raw.size();
    if width == 0 || height == 0 {
        return None;
    }
    let mut bgra = raw.to_bgra()?;
    if width > most.0 || height > most.1 {
        let (w, h) = picture::fit(width, height, most.0, most.1);
        bgra = picture::scale_bgra(&bgra, width, height, w, h);
        (width, height) = (w, h);
    }
    if !ring.as_ref().is_some_and(|ring| ring.fits(width, height)) {
        // The old file goes with its ring, before the new one is made.
        *ring = None;
        *ring = BgraRing::create(width, height).map_err(|err| tracing::warn!("mediad: no picture ring: {err}")).ok();
    }
    let written = ring.as_mut()?.write(&bgra, width, height);
    picture::done_with(bgra);
    match written {
        Ok((path, _)) => Some((path, width, height)),
        Err(err) => {
            tracing::warn!("mediad: picture ring write failed: {err}");
            None
        }
    }
}

/// Turns the pictures that are due into [`PlayerEvent::Frame`]s whose path names a slot of one
/// ring file (`bgra://<path>#<offset>:<width>x<height>`), made once and written in place.
#[derive(Default)]
struct Presenter {
    ring: Option<BgraRing>,
    generation: u64,
}

impl Presenter {
    fn present(&mut self, raw: &Raw) -> Option<PlayerEvent> {
        let (path, width, height) = into_ring(&mut self.ring, raw, MAX_VIDEO_FRAME)?;
        self.generation += 1;
        Some(PlayerEvent::Frame { path, width, height, generation: self.generation })
    }
}

// ---------------------------------------------------------------------------
// The master clock and the video thread
// ---------------------------------------------------------------------------

/// Where the listener is, in milliseconds of the file, as the audio loop last said, and carried
/// forward by the time since at the playing speed. The audio loop moves it at least every 20 ms,
/// but the picture reads it as often as it likes and never sees a step.
///
/// One `AtomicU64` holds the file position (low half) and the millisecond, on this clock's own
/// timeline, at which it was said (high half), so a reader never sees one without the other.
pub struct MasterClock {
    epoch: Instant,
    cell: AtomicU64,
    /// The playing speed in percent.
    rate: AtomicU32,
}

impl MasterClock {
    pub fn new() -> Arc<MasterClock> {
        Arc::new(MasterClock { epoch: Instant::now(), cell: AtomicU64::new(0), rate: AtomicU32::new(100) })
    }

    fn stamp(&self) -> u32 {
        self.epoch.elapsed().as_millis() as u32
    }

    /// The audio loop's word: the listener is at `heard_ms` now.
    pub fn set(&self, heard_ms: u32) {
        self.cell.store((u64::from(self.stamp()) << 32) | u64::from(heard_ms), Ordering::Release);
    }

    pub fn set_rate(&self, percent: u16) {
        self.rate.store(u32::from(percent.max(25)), Ordering::Relaxed);
    }

    pub fn rate(&self) -> u16 {
        self.rate.load(Ordering::Relaxed) as u16
    }

    /// The listener's position now, in milliseconds of the file.
    pub fn now(&self) -> u32 {
        let cell = self.cell.load(Ordering::Acquire);
        let (heard, said_at) = (cell as u32, (cell >> 32) as u32);
        let age = self.stamp().wrapping_sub(said_at).min(CLOCK_LEAD_MS);
        heard.saturating_add((u64::from(age) * u64::from(self.rate.load(Ordering::Relaxed)) / 100) as u32)
    }
}

enum Control {
    Seek(u32),
    Stop,
}

/// How long to sleep, in real time, until a picture due at `pts_ms` when the clock reads `now_ms`
/// and runs at `rate` percent. Never longer than [`WAKE`], so the clock is looked at again.
fn wait_for(pts_ms: u32, now_ms: u32, rate: u16) -> Duration {
    let ahead = u64::from(pts_ms.saturating_sub(now_ms));
    Duration::from_micros(ahead * 100_000 / u64::from(rate.max(25))).min(WAKE)
}

/// A decode that fails ends the playback, as it always has: chatd is told, and mediad exits.
fn video_fail(detail: String) -> ! {
    crate::out::write(&PlayerEvent::Failed { detail });
    crate::out::exit(2)
}

/// A picture file's demux and decode on a thread of its own, so neither waits for the audio loop
/// and the audio loop never waits for a decode. Dropping it stops the thread and removes the
/// ring file.
pub struct VideoThread {
    control: Sender<Control>,
    join: Option<std::thread::JoinHandle<()>>,
    duration: u32,
}

impl VideoThread {
    /// Opens `path` on the new thread (a decoder lives and dies on the thread that made it) and
    /// returns once it has, or says why it could not. The thread shows pictures as `clock` reaches
    /// their timestamps, from the start of the file until [`Self::seek`] says otherwise.
    pub fn spawn(path: &Path, clock: Arc<MasterClock>) -> Result<VideoThread, String> {
        let (control, commands) = channel();
        let (ready_tx, ready_rx) = channel::<Result<u32, String>>();
        let path = path.to_path_buf();
        let join = crate::out::spawn(std::thread::Builder::new().name("video".to_owned()), move || {
            let reel = match Reel::open(&path) {
                Ok(reel) => reel,
                Err(detail) => {
                    let _ = ready_tx.send(Err(detail));
                    return;
                }
            };
            let _ = ready_tx.send(Ok(reel.duration()));
            video_loop(reel, &clock, &commands);
        })
        .map_err(|_| UNREADABLE.to_owned())?;
        match ready_rx.recv() {
            Ok(Ok(duration)) => Ok(VideoThread { control, join: Some(join), duration }),
            Ok(Err(detail)) => {
                let _ = join.join();
                Err(detail)
            }
            Err(_) => Err(UNREADABLE.to_owned()),
        }
    }

    /// Milliseconds, or 0 when the container does not say.
    pub fn duration(&self) -> u32 {
        self.duration
    }

    /// Jumps to `at`. Set the clock to `at` first.
    pub fn seek(&self, at: u32) {
        let _ = self.control.send(Control::Seek(at));
    }
}

impl Drop for VideoThread {
    fn drop(&mut self) {
        let _ = self.control.send(Control::Stop);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

fn jump(reel: &mut Reel, queue: &mut VecDeque<Decoded>, last: &mut u32, behind: &mut usize, at: u32) {
    if let Err(detail) = reel.seek(at) {
        video_fail(detail);
    }
    queue.clear();
    *last = at;
    *behind = 0;
}

/// The video thread's loop: keep a few decoded pictures ahead of the clock, show the newest one
/// that is due the moment it is, and sleep until the next one is.
fn video_loop(mut reel: Reel, clock: &MasterClock, commands: &Receiver<Control>) {
    let _timer = crate::rt::FineTimer::hold();
    let mut presenter = Presenter::default();
    // Decoded, in display order, not yet shown.
    let mut queue: VecDeque<Decoded> = VecDeque::new();
    let mut last = clock.now();
    // Packets decoded since a picture was last shown.
    let mut behind = 0usize;
    loop {
        loop {
            match commands.try_recv() {
                Ok(Control::Seek(at)) => jump(&mut reel, &mut queue, &mut last, &mut behind, at),
                Ok(Control::Stop) | Err(TryRecvError::Disconnected) => return,
                Err(TryRecvError::Empty) => break,
            }
        }
        // The clock never runs backwards but by a seek.
        let now = clock.now().max(last);
        last = now;
        let due = queue.iter().take_while(|picture| picture.pts_ms <= now).count();
        // Everything held is late and more is coming: decode on, and show only the newest.
        let catching_up = !reel.is_eof() && due == queue.len() && queue.len() < QUEUE_MAX && behind < CATCH_UP_PACKETS;
        if due > 0 && !catching_up {
            for _ in 1..due {
                queue.pop_front();
            }
            if let Some(picture) = queue.pop_front() {
                if let Some(event) = presenter.present(&picture.raw) {
                    crate::out::write(&event);
                }
            }
            behind = 0;
        }
        if !reel.is_eof() && queue.len() < QUEUE_MAX {
            match reel.next_frames() {
                Ok(pictures) => {
                    behind += 1;
                    queue.extend(pictures);
                }
                Err(detail) => video_fail(detail),
            }
            continue;
        }
        let wait = queue.front().map_or(WAKE, |picture| wait_for(picture.pts_ms, now, clock.rate()));
        match commands.recv_timeout(wait) {
            Ok(Control::Seek(at)) => jump(&mut reel, &mut queue, &mut last, &mut behind, at),
            Ok(Control::Stop) | Err(RecvTimeoutError::Disconnected) => return,
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
}

// ---------------------------------------------------------------------------
// `mediad --frames <path> <max_edge> <max_frames>`
// ---------------------------------------------------------------------------

/// The frames of a short clip, all one size, each with how long to show it.
#[derive(Debug, Clone, PartialEq)]
pub struct FrameStrip {
    pub width: u32,
    pub height: u32,
    /// `(delay in milliseconds, width * height * 4 bytes of BGRA8)`.
    pub frames: Vec<(u32, Vec<u8>)>,
}

impl FrameStrip {
    /// `TCFR`, width, height and count (each `u32`, little-endian), then for each frame its delay
    /// (`u32`, little-endian) and its BGRA8 pixels.
    pub fn write_to(&self, out: &mut impl Write) -> io::Result<()> {
        out.write_all(&FRAMES_MAGIC)?;
        for word in [self.width, self.height, self.frames.len() as u32] {
            out.write_all(&word.to_le_bytes())?;
        }
        for (delay, pixels) in &self.frames {
            out.write_all(&delay.to_le_bytes())?;
            out.write_all(pixels)?;
        }
        out.flush()
    }

    /// The other side of [`Self::write_to`].
    pub fn read_from(input: &mut impl Read) -> io::Result<FrameStrip> {
        let bad = |why: &str| io::Error::new(io::ErrorKind::InvalidData, why.to_owned());
        let mut head = [0u8; 16];
        input.read_exact(&mut head)?;
        if head[..4] != FRAMES_MAGIC {
            return Err(bad("not a frame stream"));
        }
        let word = |at: usize| u32::from_le_bytes([head[at], head[at + 1], head[at + 2], head[at + 3]]);
        let (width, height, count) = (word(4), word(8), word(12) as usize);
        let size = (width as usize).checked_mul(height as usize).and_then(|px| px.checked_mul(4)).filter(|size| *size > 0 && count > 0 && count <= FRAMES_MAX && size.saturating_mul(count) <= FRAMES_BUDGET);
        let Some(size) = size else {
            return Err(bad("a frame stream of an impossible size"));
        };
        let mut frames = Vec::with_capacity(count);
        for _ in 0..count {
            let mut delay = [0u8; 4];
            input.read_exact(&mut delay)?;
            let mut pixels = vec![0u8; size];
            input.read_exact(&mut pixels)?;
            frames.push((u32::from_le_bytes(delay), pixels));
        }
        Ok(FrameStrip { width, height, frames })
    }
}

/// How long to show each picture: the gap to the next one's timestamp, `16..=5000` ms, 33 where
/// there is none (the last picture repeats the one before's delay).
fn delays(pts_ms: &[u32]) -> Vec<u32> {
    let mut out: Vec<u32> = pts_ms
        .windows(2)
        .map(|pair| match pair[1].saturating_sub(pair[0]) {
            0 => 33,
            gap => gap.clamp(16, 5000),
        })
        .collect();
    out.push(out.last().copied().unwrap_or(33));
    out
}

/// The even size inside `max_edge` that, four bytes a pixel, still fits `budget`.
fn target_size(width: u32, height: u32, max_edge: u32, budget: usize) -> (u32, u32) {
    let (mut shown_w, mut shown_h) = picture::fit(width, height, max_edge, max_edge);
    while shown_w as usize * shown_h as usize * 4 > budget && shown_w.max(shown_h) > 2 {
        let edge = shown_w.max(shown_h) * 3 / 4;
        (shown_w, shown_h) = picture::fit(width, height, edge.max(2), edge.max(2));
    }
    (shown_w, shown_h)
}

/// Decodes up to `max_frames` pictures of `path`, video only, shrunk to fit `max_edge` and
/// stopping before they come to more than `FRAMES_BUDGET` bytes.
pub fn collect_frames(path: &Path, max_edge: u32, max_frames: usize) -> Result<FrameStrip, String> {
    let max_frames = max_frames.clamp(1, FRAMES_MAX);
    let mut reel = Reel::open(path)?;
    let mut size: Option<(u32, u32)> = None;
    let (mut pts, mut frames, mut used) = (Vec::new(), Vec::new(), 0usize);
    'decode: while frames.len() < max_frames {
        let pictures = reel.next_frames()?;
        if pictures.is_empty() {
            break;
        }
        for picture in pictures {
            let (width, height) = picture.raw.size();
            if width == 0 || height == 0 {
                continue;
            }
            let (shown_w, shown_h) = *size.get_or_insert_with(|| target_size(width, height, max_edge, FRAMES_BUDGET));
            let Some(mut bgra) = picture.raw.to_bgra() else { continue };
            if (width, height) != (shown_w, shown_h) {
                bgra = picture::scale_bgra(&bgra, width, height, shown_w, shown_h);
            }
            if frames.len() >= max_frames || used + bgra.len() > FRAMES_BUDGET {
                break 'decode;
            }
            used += bgra.len();
            pts.push(picture.pts_ms);
            frames.push(bgra);
        }
    }
    let Some((width, height)) = size.filter(|_| !frames.is_empty()) else {
        return Err(UNREADABLE.to_owned());
    };
    Ok(FrameStrip { width, height, frames: delays(&pts).into_iter().zip(frames).collect() })
}

/// `mediad --frames <path> <max_edge> <max_frames>`: the clip's frames on stdout (see
/// [`FrameStrip::write_to`]). The exit code: 0 with at least one frame, 2 for a bad command, 1
/// for a clip that will not decode.
pub fn frames_command(args: &[String]) -> u8 {
    let [path, edge, count] = args else {
        eprintln!("usage: mediad --frames <path> <max_edge> <max_frames>");
        return 2;
    };
    let (Ok(edge), Ok(count)) = (edge.parse::<u32>(), count.parse::<usize>()) else {
        eprintln!("mediad --frames: max_edge and max_frames are whole numbers");
        return 2;
    };
    let strip = match collect_frames(Path::new(path), edge.clamp(16, 4096), count) {
        Ok(strip) => strip,
        Err(detail) => {
            eprintln!("mediad --frames: {detail}");
            return 1;
        }
    };
    let stdout = io::stdout();
    let mut out = io::BufWriter::with_capacity(1 << 20, stdout.lock());
    match strip.write_to(&mut out) {
        Ok(()) => 0,
        Err(err) => {
            eprintln!("mediad --frames: {err}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ffmpeg_eight_byte_sizes_strip_the_marker_and_recognize_unknown_lengths() {
        for (encoded, expected) in [
            ([1, 0, 0, 0, 0, 0, 0, 79], Some(79)),
            ([1, 255, 255, 255, 255, 255, 255, 255], None),
        ] {
            let mut at = 0;
            assert_eq!(read_vint_size(&encoded, &mut at), Some(expected));
            assert_eq!(at, 8);
        }
        assert_eq!(read_vint_size(&[1, 0, 0], &mut 0), None);
    }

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

    fn elem(id: &[u8], data: &[u8]) -> Vec<u8> {
        let mut out = id.to_vec();
        assert!(data.len() < 127);
        out.push(0x80 | data.len() as u8);
        out.extend_from_slice(data);
        out
    }

    /// An `hvcC` record: `nal_length_minus_one`, and one array a (type, NAL) each.
    fn hvcc(nal_length_minus_one: u8, sets: &[(u8, &[u8])]) -> Vec<u8> {
        let mut record = vec![0u8; 22];
        record[0] = 1;
        record[21] = 0xfc | nal_length_minus_one;
        record.push(sets.len() as u8);
        for (kind, nal) in sets {
            record.push(0x80 | kind);
            record.extend_from_slice(&1u16.to_be_bytes());
            record.extend_from_slice(&(nal.len() as u16).to_be_bytes());
            record.extend_from_slice(nal);
        }
        record
    }

    const SETS: [(u8, &[u8]); 3] = [(32, &[0x40, 1, 0xaa]), (33, &[0x42, 1, 0xbb]), (34, &[0x44, 1, 0xcc])];

    /// A moov with one video track whose sample description holds `entry`.
    fn moov_with_entry(entry: Vec<u8>) -> Vec<u8> {
        let mut stsd_payload = vec![0u8; 8];
        stsd_payload[4..8].copy_from_slice(&1u32.to_be_bytes());
        stsd_payload.extend_from_slice(&entry);
        let stbl = box_of(b"stbl", &box_of(b"stsd", &stsd_payload));
        let minf = box_of(b"minf", &stbl);
        let mut hdlr_payload = vec![0u8; 12];
        hdlr_payload[8..12].copy_from_slice(b"vide");
        let mut mdia_payload = box_of(b"hdlr", &hdlr_payload);
        mdia_payload.extend_from_slice(&minf);
        box_of(b"trak", &box_of(b"mdia", &mdia_payload))
    }

    #[test]
    fn an_hvcc_record_gives_its_nal_length_and_annex_b_parameter_sets() {
        let config = hevc_config(&hvcc(3, &SETS)).unwrap();
        assert_eq!(config.nal_length, 4);
        assert_eq!(
            config.parameter_sets,
            [0, 0, 0, 1, 0x40, 1, 0xaa, 0, 0, 0, 1, 0x42, 1, 0xbb, 0, 0, 0, 1, 0x44, 1, 0xcc]
        );
        assert_eq!(hevc_config(&hvcc(1, &[])).unwrap().nal_length, 2);
        assert!(hevc_config(&[1; 10]).is_none(), "too short for a record");
        let mut cut = hvcc(3, &SETS);
        cut.truncate(cut.len() - 2);
        assert!(hevc_config(&cut).is_none(), "a NAL past the end of the record");
        let mut wrong = hvcc(3, &SETS);
        wrong[0] = 0;
        assert!(hevc_config(&wrong).is_none(), "not configurationVersion 1");
    }

    #[test]
    fn hevc_samples_become_annex_b_and_a_random_access_picture_brings_its_sets() {
        let sets = hevc_config(&hvcc(3, &SETS)).unwrap().parameter_sets;
        // IDR_W_RADL (type 19), then a trailing picture (type 1).
        let idr = [&3u32.to_be_bytes()[..], &[0x26, 1, 0x11]].concat();
        let trail = [&3u32.to_be_bytes()[..], &[0x02, 1, 0x22]].concat();
        let out = annex_b_from_hvcc(&idr, 4, &sets, false).unwrap();
        assert_eq!(&out[..sets.len()], &sets[..], "an IDR carries the sets");
        assert_eq!(&out[sets.len()..], [0, 0, 0, 1, 0x26, 1, 0x11]);
        assert_eq!(annex_b_from_hvcc(&trail, 4, &sets, false).unwrap(), [0, 0, 0, 1, 0x02, 1, 0x22]);
        let seeked = annex_b_from_hvcc(&trail, 4, &sets, true).unwrap();
        assert_eq!(&seeked[..sets.len()], &sets[..], "the first sample after a seek carries them");
        let two = [&trail[..], &idr[..]].concat();
        assert_eq!(annex_b_from_hvcc(&two, 4, &sets, false).unwrap().len(), sets.len() + 14);
        assert!(annex_b_from_hvcc(&trail[..6], 4, &sets, false).is_none(), "a NAL longer than the sample");
        assert!(annex_b_from_hvcc(&[], 4, &sets, false).is_none());
        let annex = [0, 0, 0, 1, 0x02, 1];
        assert_eq!(annex_b_from_hvcc(&annex, 4, &sets, false).unwrap(), annex, "Annex B is kept");
    }

    #[test]
    fn mp4_hevc_and_vp9_tracks_are_detected() {
        let mut hvc1 = vec![0u8; 78];
        hvc1.extend_from_slice(&box_of(b"hvcC", &hvcc(3, &SETS)));
        let info = parse_mp4_moov(&moov_with_entry(box_of(b"hvc1", &hvc1))).unwrap();
        assert!(matches!(&info.codec, TrackCodec::Hevc(config) if config.nal_length == 4));
        let info = parse_mp4_moov(&moov_with_entry(box_of(b"hev1", &hvc1))).unwrap();
        assert!(matches!(info.codec, TrackCodec::Hevc(_)));
        let info = parse_mp4_moov(&moov_with_entry(box_of(b"vp09", &[0u8; 78]))).unwrap();
        assert!(matches!(info.codec, TrackCodec::Vp9));
        assert!(parse_mp4_moov(&moov_with_entry(box_of(b"hvc1", &[0u8; 78]))).is_none(), "no hvcC, nothing to decode with");
    }

    #[test]
    fn mkv_hevc_and_vp9_tracks_are_detected() {
        let track = |number: u8, codec: &[u8], private: Option<&[u8]>| {
            let mut entry = Vec::new();
            entry.extend_from_slice(&elem(&[0xD7], &[number]));
            entry.extend_from_slice(&elem(&[0x83], &[1]));
            entry.extend_from_slice(&elem(&[0x86], codec));
            if let Some(private) = private {
                entry.extend_from_slice(&elem(&[0x63, 0xA2], private));
            }
            elem(&[0xAE], &entry)
        };
        let info = parse_mkv_tracks(&track(2, b"V_VP9", None)).unwrap();
        assert!(matches!(info.codec, TrackCodec::Vp9));
        assert_eq!(info.track_id, 2);
        let record = hvcc(3, &SETS);
        let info = parse_mkv_tracks(&track(1, b"V_MPEGH/ISO/HEVC", Some(&record[..]))).unwrap();
        assert!(matches!(&info.codec, TrackCodec::Hevc(config) if config.nal_length == 4));
        assert!(parse_mkv_tracks(&track(1, b"V_MPEGH/ISO/HEVC", None)).is_none());
    }

    #[test]
    fn pictures_take_the_earliest_timestamps_in_display_order() {
        let mut stamper = Stamper { reorders: true, held: BinaryHeap::new() };
        // Packets in decode order carry 0, 40, 80, 120; two pictures come out after the third.
        stamper.push(0);
        assert_eq!(stamper.take(0), 0);
        stamper.push(40);
        stamper.push(80);
        assert_eq!((stamper.take(80), stamper.take(80)), (40, 80));
        assert_eq!(stamper.take(80), 80, "nothing held: the packet's own");
        for pts in 0..20 {
            stamper.push(pts);
        }
        assert_eq!(stamper.held.len(), MAX_REORDER);
        assert_eq!(stamper.take(0), 4, "the oldest four were let go");
        let mut plain = Stamper::default();
        plain.push(10);
        assert_eq!(plain.take(77), 77);
    }

    #[test]
    fn the_video_thread_sleeps_until_the_next_pictures_own_time() {
        assert_eq!(wait_for(1020, 1000, 100), Duration::from_millis(20));
        assert_eq!(wait_for(1020, 1000, 200), Duration::from_millis(10), "twice the speed, half the wait");
        assert_eq!(wait_for(1020, 1000, 50), Duration::from_millis(40));
        assert_eq!(wait_for(2000, 1000, 100), WAKE, "never longer than a look at the clock");
        assert_eq!(wait_for(900, 1000, 100), Duration::ZERO, "late");
    }

    #[test]
    fn the_master_clock_carries_the_audio_position_forward_between_words() {
        let clock = MasterClock::new();
        clock.set(5000);
        let first = clock.now();
        assert!((5000..=5000 + CLOCK_LEAD_MS).contains(&first));
        std::thread::sleep(Duration::from_millis(30));
        let later = clock.now();
        assert!(later >= first + 20 && later <= 5000 + CLOCK_LEAD_MS, "{first} then {later}");
        std::thread::sleep(Duration::from_millis(120));
        assert_eq!(clock.now(), 5000 + CLOCK_LEAD_MS, "an audio loop that stalls does not carry the picture off");
        clock.set(100);
        assert!(clock.now() < 200, "a seek moves it back at once");
        clock.set_rate(200);
        assert_eq!(clock.rate(), 200);
        clock.set_rate(0);
        assert_eq!(clock.rate(), 25);
    }

    fn frame(width: u32, height: u32, format: PixelFormat, data: Vec<u8>) -> Raw {
        Raw::Frame(VideoFrame { width, height, format, data, timestamp_us: 0 })
    }

    #[test]
    fn a_decoded_picture_stays_yuv_until_it_is_shown_and_then_is_bgra() {
        let nv12 = frame(2, 2, PixelFormat::Nv12, vec![16, 16, 16, 16, 128, 128]);
        assert_eq!(nv12.size(), (2, 2));
        assert_eq!(nv12.to_bgra().unwrap(), [0, 0, 0, 255].repeat(4));
        let i420 = frame(2, 2, PixelFormat::I420, vec![235, 235, 235, 235, 128, 128]);
        assert_eq!(i420.to_bgra().unwrap(), [255, 255, 255, 255].repeat(4));
        assert!(frame(2, 2, PixelFormat::I420, vec![16; 5]).to_bgra().is_none(), "a short picture is not shown");
        let rgba = frame(1, 1, PixelFormat::Rgba, vec![1, 2, 3, 4]);
        assert_eq!(rgba.to_bgra().unwrap(), [3, 2, 1, 4]);
        let planar = Raw::Planar { width: 2, height: 2, y: vec![16, 16, 99, 99, 16, 16, 99, 99], u: vec![128, 99], v: vec![128, 99], strides: (4, 2, 2) };
        assert_eq!(planar.to_bgra().unwrap(), [0, 0, 0, 255].repeat(4));
    }

    #[test]
    fn a_delay_is_the_gap_to_the_next_timestamp_within_limits() {
        assert_eq!(delays(&[0, 33, 66, 100]), [33, 33, 34, 34]);
        assert_eq!(delays(&[0, 5]), [16, 16]);
        assert_eq!(delays(&[0, 9999]), [5000, 5000]);
        assert_eq!(delays(&[5, 5]), [33, 33], "the same instant twice is not a frame of no time");
        assert_eq!(delays(&[7]), [33]);
        assert!(delays(&[]).len() == 1);
    }

    #[test]
    fn a_frame_size_fits_the_edge_and_the_budget() {
        assert_eq!(target_size(1920, 1080, 1280, FRAMES_BUDGET), (1280, 720));
        assert_eq!(target_size(100, 50, 1280, FRAMES_BUDGET), (100, 50));
        let (width, height) = target_size(1280, 720, 1280, 100 * 100 * 4);
        assert!(width as usize * height as usize * 4 <= 100 * 100 * 4 && width >= 2 && height >= 2);
        assert_eq!((width % 2, height % 2), (0, 0));
    }

    #[test]
    fn a_frame_stream_round_trips_and_refuses_what_is_not_one() {
        let strip = FrameStrip { width: 2, height: 1, frames: vec![(33, vec![1, 2, 3, 4, 5, 6, 7, 8]), (5000, vec![9; 8])] };
        let mut bytes = Vec::new();
        strip.write_to(&mut bytes).unwrap();
        assert_eq!(&bytes[..4], b"TCFR");
        assert_eq!(bytes[4..16], [2, 0, 0, 0, 1, 0, 0, 0, 2, 0, 0, 0]);
        assert_eq!(bytes[16..20], [33, 0, 0, 0]);
        assert_eq!(bytes.len(), 16 + 2 * (4 + 8));
        assert_eq!(FrameStrip::read_from(&mut &bytes[..]).unwrap(), strip);
        assert!(FrameStrip::read_from(&mut &bytes[..bytes.len() - 1]).is_err(), "cut short");
        let mut other = bytes.clone();
        other[0] = b'X';
        assert!(FrameStrip::read_from(&mut &other[..]).is_err());
        let mut huge = bytes.clone();
        huge[4..8].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(FrameStrip::read_from(&mut &huge[..]).is_err(), "no allocation for a size that cannot be");
    }

    #[test]
    fn the_frames_command_says_when_it_cannot_run() {
        assert_eq!(frames_command(&[]), 2);
        assert_eq!(frames_command(&["a.mp4".to_owned(), "x".to_owned(), "3".to_owned()]), 2);
        assert_eq!(frames_command(&["no-such-file.mp4".to_owned(), "256".to_owned(), "3".to_owned()]), 1);
    }

    #[cfg(not(windows))]
    #[test]
    fn hevc_and_vp9_say_so_where_there_is_no_decoder_for_them() {
        assert!(open_decoder(TrackCodec::Vp9).is_err());
    }
}
