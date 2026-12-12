//! Moving pictures: animated GIF, WebP, APNG and (with the GUI) Lottie, decoded at the size they
//! are drawn. A file's header is read first, without decoding, for its canvas, frame count and
//! how many times it plays; that decides the size and how many frames are kept so one
//! animation never passes its [`Limits`]. Frames are scaled down one at a time as they are
//! decoded, so a large GIF is never held whole.
//!
//! An MP4 or WebM that is really a GIF (Telegram animations, Discord's Tenor and Giphy, WebM
//! stickers) is decoded by `mediad --frames`, which hands back the frames in the same shape.
//!
//! Plain Rust, no window: the shell turns what this returns into GPUI's multi-frame image.

use image::codecs::{gif::GifDecoder, png::PngDecoder, webp::WebPDecoder};
use image::{imageops, AnimationDecoder, RgbaImage};
use std::borrow::Cow;
use std::io::Cursor;
use std::path::Path;
#[cfg(not(all(feature = "mobile", any(target_os = "android", target_os = "ios"))))]
use std::path::PathBuf;
use std::time::Duration;

/// What one animation may cost decoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Bytes of every kept frame together, four a pixel.
    pub bytes: usize,
    /// Frames kept; a longer file keeps every second (third, ...) frame and holds each longer.
    pub frames: usize,
}

/// A message's picture, sticker or link preview: the size of a 400 x 300 pt box at 2x holds
/// eight frames whole, so a long or large GIF is drawn a little softer instead.
pub const MESSAGE: Limits = Limits { bytes: 16 << 20, frames: 120 };
/// A custom emoji, an avatar, a picker cell: many are on screen at once.
pub const SMALL: Limits = Limits { bytes: 2 << 20, frames: 120 };

/// A file with more frames than this is drawn still: decoding it would take seconds.
const MOST_FRAMES: usize = 1_000;
/// A canvas larger than this is drawn still: one frame of it is 64 MB before scaling.
const MOST_PIXELS: u64 = 4096 * 4096;

/// What a moving picture's header says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sniff {
    pub width: u32,
    pub height: u32,
    pub frames: usize,
    /// How many times it plays through: `None` is forever.
    pub plays: Option<u32>,
}

/// Reads a file's header for whether it moves. `None` for a still picture, one frame, or a
/// file that is not a supported animation format.
pub fn sniff(bytes: &[u8]) -> Option<Sniff> {
    let found = if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        gif(bytes)
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        webp(bytes)
    } else if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        apng(bytes)
    } else {
        #[cfg(feature = "gui")]
        { crate::lottie::sniff(bytes) }
        #[cfg(not(feature = "gui"))]
        { None }
    }?;
    (found.frames > 1 && found.width > 0 && found.height > 0).then_some(found)
}

/// Walks a GIF's blocks without decoding: its screen, its images, and the loop count of its
/// NETSCAPE block. With no such block a browser plays it once, so this does too.
fn gif(bytes: &[u8]) -> Option<Sniff> {
    let width = u32::from(u16::from_le_bytes([*bytes.get(6)?, *bytes.get(7)?]));
    let height = u32::from(u16::from_le_bytes([*bytes.get(8)?, *bytes.get(9)?]));
    let table = |packed: u8| if packed & 0x80 != 0 { 3usize << ((packed & 7) + 1) } else { 0 };
    let mut at = 13 + table(*bytes.get(10)?);
    // Data sub-blocks: a length byte, that many bytes, until a zero length.
    let skip = |mut at: usize| -> Option<usize> {
        loop {
            let length = *bytes.get(at)? as usize;
            at += 1;
            if length == 0 {
                return Some(at);
            }
            at += length;
        }
    };
    let (mut frames, mut plays) = (0usize, Some(1));
    // A truncated file counts what it has.
    while let Some(&block) = bytes.get(at) {
        match block {
            0x21 => {
                let label = *bytes.get(at + 1)?;
                let looping = bytes.get(at + 3..at + 14).is_some_and(|id| id == b"NETSCAPE2.0" || id == b"ANIMEXTS1.0");
                if label == 0xff && looping && bytes.get(at + 14) == Some(&3) && bytes.get(at + 15) == Some(&1) {
                    let count = u16::from_le_bytes([*bytes.get(at + 16)?, *bytes.get(at + 17)?]);
                    // The count is of repeats after the first play; zero is forever.
                    plays = (count != 0).then(|| u32::from(count) + 1);
                }
                let Some(next) = skip(at + 2) else { break };
                at = next;
            }
            0x2c => {
                frames += 1;
                let Some(&packed) = bytes.get(at + 9) else { break };
                // The descriptor, its color table, the code size byte, then the data.
                let Some(next) = skip(at + 10 + table(packed) + 1) else { break };
                at = next;
            }
            _ => break,
        }
    }
    Some(Sniff { width, height, frames, plays })
}

/// Walks a WebP's chunks: `VP8X` says whether it moves and its canvas, `ANIM` its loop
/// count, and each `ANMF` is a frame.
fn webp(bytes: &[u8]) -> Option<Sniff> {
    let (mut found, mut moving, mut at) = (Sniff { width: 0, height: 0, frames: 0, plays: None }, false, 12);
    while let Some(head) = bytes.get(at..at + 8) {
        let size = u32::from_le_bytes([head[4], head[5], head[6], head[7]]) as usize;
        let data = bytes.get(at + 8..).unwrap_or(&[]);
        let le24 = |d: &[u8]| u32::from(d[0]) | u32::from(d[1]) << 8 | u32::from(d[2]) << 16;
        match &head[..4] {
            b"VP8X" if data.len() >= 10 => {
                moving = data[0] & 0x02 != 0;
                found.width = le24(&data[4..7]) + 1;
                found.height = le24(&data[7..10]) + 1;
            }
            b"ANIM" if data.len() >= 6 => {
                let count = u16::from_le_bytes([data[4], data[5]]);
                found.plays = (count != 0).then_some(u32::from(count));
            }
            b"ANMF" => found.frames += 1,
            // A plain VP8 or VP8L file is one picture.
            b"VP8 " | b"VP8L" if !moving => return None,
            _ => {}
        }
        at += 8 + size + (size & 1);
    }
    moving.then_some(found)
}

/// Reads a PNG's chunks up to its first image data: an `acTL` there makes it an APNG.
fn apng(bytes: &[u8]) -> Option<Sniff> {
    let mut at = 8;
    let (mut width, mut height) = (0, 0);
    while let Some(head) = bytes.get(at..at + 8) {
        let size = u32::from_be_bytes([head[0], head[1], head[2], head[3]]) as usize;
        let data = bytes.get(at + 8..at + 8 + size)?;
        let be = |d: &[u8]| u32::from_be_bytes([d[0], d[1], d[2], d[3]]);
        match &head[4..] {
            b"IHDR" if size >= 8 => (width, height) = (be(&data[0..4]), be(&data[4..8])),
            b"acTL" if size >= 8 => {
                let plays = be(&data[4..8]);
                return Some(Sniff { width, height, frames: be(&data[0..4]) as usize, plays: (plays != 0).then_some(plays) });
            }
            b"IDAT" => return None,
            _ => {}
        }
        at += 12 + size;
    }
    None
}

/// Whether a file starts like an MP4 or a WebM (EBML): a video that `mediad --frames` can turn
/// into frames. HEIC and AVIF share the `ftyp` box with MP4 and are stills, so their brands are
/// left out.
pub fn is_video(head: &[u8]) -> bool {
    if head.starts_with(&[0x1a, 0x45, 0xdf, 0xa3]) {
        return true;
    }
    head.get(4..8) == Some(b"ftyp".as_slice())
        && !matches!(
            head.get(8..12),
            Some(b"heic" | b"heix" | b"heim" | b"heis" | b"hevc" | b"hevx" | b"hevm" | b"hevs" | b"mif1" | b"msf1" | b"avif" | b"avis")
        )
}

/// [`is_video`] for the file at `path`.
pub fn is_video_file(path: &Path) -> bool {
    use std::io::Read;
    let mut head = [0u8; 12];
    let read = std::fs::File::open(path).and_then(|mut file| file.read(&mut head)).unwrap_or(0);
    is_video(&head[..read])
}

/// Limits sent to the decoder itself. Sampling a long strip after it arrived would
/// still make a reader wait for the whole decode before seeing the first frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct VideoRequest {
    edge: u32,
    count: usize,
    limits: Limits,
}

pub(crate) const PREVIEW_EDGE: u32 = 220;

impl VideoRequest {
    fn animation(edge: u32, limits: Limits) -> Self {
        Self { edge: edge.clamp(1, 400), count: 120, limits }
    }

    fn preview(edge: u32, limits: Limits) -> Self {
        // The first 36 frames are 1.2–1.5 seconds at 30–24 fps. Even a square strip
        // at full resolution fits in 8 MiB without dropping frames or changing timing.
        let count = 36;
        let limits = Limits { bytes: limits.bytes.min(8 << 20), frames: limits.frames.min(count) };
        Self { edge: edge.clamp(1, PREVIEW_EDGE), count, limits }
    }
}

/// Video-backed GIFs and animated stickers keep their normal animation length.
pub fn decode_video(path: &Path, edge: u32, limits: Limits) -> Option<Animation> {
    decode_strip(path, VideoRequest::animation(edge, limits))
}

/// Only the explicit muted preview of an ordinary video uses a short initial strip.
pub(crate) fn decode_video_preview(path: &Path, edge: u32, limits: Limits) -> Option<Animation> {
    decode_strip(path, VideoRequest::preview(edge, limits))
}

/// `TINYCLIENT_MEDIAD`, the `mediad` beside this program, or the one on the path.
#[cfg(not(all(feature = "mobile", any(target_os = "android", target_os = "ios"))))]
fn mediad_path() -> PathBuf {
    if let Some(path) = std::env::var_os("TINYCLIENT_MEDIAD") {
        return path.into();
    }
    let name = format!("mediad{}", std::env::consts::EXE_SUFFIX);
    match std::env::current_exe().map(|exe| exe.with_file_name(&name)) {
        Ok(beside) if beside.exists() => beside,
        _ => name.into(),
    }
}

/// Phones link mediad directly. Its in-process command dispatcher doesn't implement
/// `--frames`, so consume the decoded buffers on the existing decode worker. No pipe
/// or second contiguous frame pack is needed.
#[cfg(all(feature = "mobile", any(target_os = "android", target_os = "ios")))]
fn decode_strip(path: &Path, request: VideoRequest) -> Option<Animation> {
    let VideoRequest { edge, count, limits } = request;
    let strip = mediad::reel::collect_frames(path, edge, count).ok()?;
    let (width, height, count) = (strip.width, strip.height, strip.frames.len());
    let mut frames = strip.frames.into_iter();
    video_frames(width, height, count, edge, limits, |_| {
        frames.next().map(|(delay, pixels)| (delay, Cow::Owned(pixels)))
    })
}

/// Decodes the MP4 or WebM at `path` through mediad, within `limits`. `None` when mediad is
/// missing, will not read the file, or it has no motion.
#[cfg(not(all(feature = "mobile", any(target_os = "android", target_os = "ios"))))]
fn decode_strip(path: &Path, request: VideoRequest) -> Option<Animation> {
    let VideoRequest { edge, count, limits } = request;
    let mut command = std::process::Command::new(mediad_path());
    command.arg("--frames").arg(path).arg(edge.to_string()).arg(count.to_string());
    command.stderr(std::process::Stdio::null());
    let pack = protocol::media_host::output(protocol::launch::no_console(&mut command)).ok()?;
    parse_pack(&pack, edge, limits)
}

/// Reads mediad's frame pack: `TCFR`, then width, height and count as little-endian `u32`, then
/// per frame its delay in ms (`u32`) and `width * height * 4` bytes of BGRA, the byte order the
/// window takes. Fitted to `limits` like any animation: smaller, then fewer frames. `None` for a
/// pack that is cut short or does not move.
#[cfg(any(test, not(all(feature = "mobile", any(target_os = "android", target_os = "ios")))))]
pub fn parse_pack(pack: &[u8], edge: u32, limits: Limits) -> Option<Animation> {
    let word = |at: usize| pack.get(at..at + 4).map(|bytes| u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]));
    if pack.get(..4)? != b"TCFR" {
        return None;
    }
    let (width, height, count) = (word(4)?, word(8)?, word(12)? as usize);
    let mut at = 16;
    video_frames(width, height, count, edge, limits, |size| {
        let delay = word(at)?;
        let pixels = pack.get(at + 4..at + 4 + size)?;
        at += 4 + size;
        Some((delay, Cow::Borrowed(pixels)))
    })
}

/// Desktop's packed frames and mobile's owned buffers use the same sampling and timing.
fn video_frames<'a>(
    width: u32,
    height: u32,
    count: usize,
    edge: u32,
    limits: Limits,
    mut read: impl FnMut(usize) -> Option<(u32, Cow<'a, [u8]>)>,
) -> Option<Animation> {
    let sniff = Sniff { width, height, frames: count, plays: None };
    if width == 0 || height == 0 || count < 2 {
        return None;
    }
    let plan = plan(&sniff, edge, None, limits)?;
    let size = width as usize * height as usize * 4;
    let mut kept: Vec<(Vec<u8>, Duration)> = Vec::with_capacity(count.div_ceil(plan.step));
    for number in 0..count {
        let (delay, pixels) = read(size)?;
        if pixels.len() != size {
            return None;
        }
        let delay = Duration::from_millis(u64::from(delay.max(16)));
        if number % plan.step != 0 {
            if let Some((_, held)) = kept.last_mut() {
                *held += delay;
            }
            continue;
        }
        let pixels = if (plan.width, plan.height) == (width, height) {
            pixels.into_owned()
        } else {
            // Channel order does not matter to a resize: each channel is scaled alone.
            let frame = image::ImageBuffer::<image::Rgba<u8>, _>::from_raw(width, height, pixels.into_owned())?;
            imageops::resize(&frame, plan.width, plan.height, imageops::FilterType::Triangle).into_raw()
        };
        kept.push((pixels, delay));
    }
    (kept.len() >= 2).then_some(Animation { width: plan.width, height: plan.height, frames: kept, plays: None })
}

/// The size an animation is decoded at and which of its frames are kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Plan {
    pub width: u32,
    pub height: u32,
    /// Every `step`th frame is kept and held for the frames it stands for.
    pub step: usize,
}

/// The pixels of a `canvas` scaled to `edge` on its longer side, then cut to `crop` times its
/// width from the top.
pub(crate) fn scaled(canvas: (u32, u32), edge: u32, crop: Option<f32>) -> (u32, u32) {
    let (w, h) = (u64::from(canvas.0.max(1)), u64::from(canvas.1.max(1)));
    let edge = u64::from(edge.max(1));
    let (width, height) = if w >= h { (edge, (h * edge / w).max(1)) } else { ((w * edge / h).max(1), edge) };
    let height = match crop {
        Some(ratio) => ((width as f32 * ratio).round() as u64).clamp(1, height),
        None => height,
    };
    (width as u32, height as u32)
}

/// Fits an animation in its limits: never larger than the file or than `edge`; then smaller,
/// down to half of that; then fewer frames. `None` when even that will not fit: it is drawn
/// still.
pub fn plan(sniff: &Sniff, edge: u32, crop: Option<f32>, limits: Limits) -> Option<Plan> {
    if sniff.frames > MOST_FRAMES || u64::from(sniff.width) * u64::from(sniff.height) > MOST_PIXELS {
        return None;
    }
    let first = edge.min(sniff.width.max(sniff.height)).max(1);
    let floor = (first / 2).max(64).min(first);
    let (mut edge, mut step) = (first, sniff.frames.div_ceil(limits.frames.max(2)).max(1));
    loop {
        let (width, height) = scaled((sniff.width, sniff.height), edge, crop);
        let kept = sniff.frames.div_ceil(step);
        if kept < 2 {
            return None;
        }
        let bytes = width as usize * height as usize * 4 * kept;
        if bytes <= limits.bytes {
            return Some(Plan { width, height, step });
        }
        if edge > floor {
            // Pixels go with the square of the edge.
            let shrink = (limits.bytes as f64 / bytes as f64).sqrt();
            edge = ((f64::from(edge) * shrink).floor() as u32).clamp(floor, edge - 1);
        } else {
            step += 1;
        }
    }
}

/// Decoded frames, ready for the window.
pub struct Animation {
    pub width: u32,
    pub height: u32,
    /// Blue, green, red, alpha (straight), and how long each is shown.
    pub frames: Vec<(Vec<u8>, Duration)>,
    pub plays: Option<u32>,
}

impl Animation {
    pub fn bytes(&self) -> usize {
        self.frames.iter().map(|(pixels, _)| pixels.len()).sum()
    }
}

/// How long a frame is shown. Browsers show a frame of 10 ms or less for 100 ms, and files
/// are made for browsers.
fn shown_for(delay: image::Delay) -> Duration {
    let (numerator, denominator) = delay.numer_denom_ms();
    let ms = u64::from(numerator) / u64::from(denominator.max(1));
    Duration::from_millis(if ms <= 10 { 100 } else { ms })
}

/// Decodes the frames of a moving picture per its plan. `None` when it does not move, does not
/// fit, or will not decode.
pub fn decode(bytes: &[u8], edge: u32, crop: Option<f32>, limits: Limits) -> Option<Animation> {
    #[cfg(feature = "gui")]
    if crate::lottie::candidate(bytes) { return crate::lottie::decode(bytes, edge, crop, Some(limits)); }

    let sniff = sniff(bytes)?;
    let plan = plan(&sniff, edge, crop, limits)?;
    let source = || Cursor::new(bytes);
    let frames = if bytes.starts_with(b"GIF") {
        GifDecoder::new(source()).ok()?.into_frames()
    } else if bytes.starts_with(b"RIFF") {
        WebPDecoder::new(source()).ok()?.into_frames()
    } else {
        PngDecoder::new(source()).ok()?.apng().ok()?.into_frames()
    };
    let mut kept: Vec<(Vec<u8>, Duration)> = Vec::with_capacity(sniff.frames.div_ceil(plan.step));
    for (at, frame) in frames.enumerate() {
        let frame = frame.ok()?;
        let delay = shown_for(frame.delay());
        if at % plan.step != 0 {
            if let Some((_, held)) = kept.last_mut() {
                *held += delay;
            }
            continue;
        }
        kept.push((pixels(frame.into_buffer(), plan), delay));
    }
    if kept.len() < 2 {
        return None;
    }
    Some(Animation { width: plan.width, height: plan.height, frames: kept, plays: sniff.plays })
}

/// One composed frame scaled to the plan, top rows kept, in the window's byte order.
fn pixels(frame: RgbaImage, plan: Plan) -> Vec<u8> {
    let (w, h) = (frame.width().max(1), frame.height().max(1));
    // Scaled to the plan's width, keeping the shape; the plan's height may cut the bottom.
    let full = ((u64::from(h) * u64::from(plan.width) / u64::from(w)).max(1) as u32).max(plan.height);
    let mut frame = if (w, h) == (plan.width, full) { frame } else { imageops::resize(&frame, plan.width, full, imageops::FilterType::Triangle) };
    let mut out = Vec::with_capacity(plan.width as usize * plan.height as usize * 4);
    for row in frame.rows_mut().take(plan.height as usize) {
        for pixel in row {
            out.extend([pixel[2], pixel[1], pixel[0], pixel[3]]);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> Vec<u8> {
        std::fs::read(format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"))).unwrap()
    }

    #[test]
    fn a_header_says_whether_a_file_moves_and_how_often_it_plays() {
        let at = |name| sniff(&fixture(name));
        assert_eq!(at("forever.gif"), Some(Sniff { width: 64, height: 32, frames: 4, plays: None }));
        // No NETSCAPE block: once, as a browser plays it.
        assert_eq!(at("once.gif"), Some(Sniff { width: 64, height: 32, frames: 2, plays: Some(1) }));
        assert_eq!(at("twice.webp"), Some(Sniff { width: 64, height: 32, frames: 3, plays: Some(2) }));
        assert_eq!(at("apng.png"), Some(Sniff { width: 64, height: 32, frames: 3, plays: Some(1) }));
        assert_eq!(at("still.webp"), None);
        assert_eq!(sniff(b"GIF89a"), None);
        assert_eq!(sniff(b"not a picture"), None);
    }

    #[test]
    fn frames_are_decoded_at_the_size_drawn_with_their_own_delays() {
        let gif = decode(&fixture("forever.gif"), 16, None, MESSAGE).unwrap();
        assert_eq!((gif.width, gif.height, gif.frames.len(), gif.plays), (16, 8, 4, None));
        let delays: Vec<u64> = gif.frames.iter().map(|(_, held)| held.as_millis() as u64).collect();
        // The last frame says 10 ms, which browsers show for 100.
        assert_eq!(delays, [50, 50, 100, 100]);
        // Blue, green, red: the left half is each frame's color, the right half black.
        let left = |frame: usize| gif.frames[frame].0[..4].to_vec();
        assert_eq!([left(0), left(1), left(2)], [vec![0, 0, 255, 255], vec![0, 255, 0, 255], vec![255, 0, 0, 255]]);
        let right = &gif.frames[0].0[(16 - 1) * 4..16 * 4];
        assert!(right[..3].iter().all(|channel| *channel < 40), "{right:?}");
        assert!(gif.frames.iter().all(|(pixels, _)| pixels.len() == 16 * 8 * 4));

        let webp = decode(&fixture("twice.webp"), 32, None, SMALL).unwrap();
        assert_eq!((webp.width, webp.height, webp.frames.len(), webp.plays), (32, 16, 3, Some(2)));
        let apng = decode(&fixture("apng.png"), 4096, None, SMALL).unwrap();
        // Never larger than the file.
        assert_eq!((apng.width, apng.height, apng.frames.len(), apng.plays), (64, 32, 3, Some(1)));
        // A crop keeps the top: a quarter as tall as wide.
        let top = decode(&fixture("forever.gif"), 16, Some(0.25), MESSAGE).unwrap();
        assert_eq!((top.width, top.height, top.frames[0].0.len()), (16, 4, 16 * 4 * 4));
        assert!(decode(&fixture("still.webp"), 64, None, MESSAGE).is_none());
    }

    #[test]
    fn a_long_or_large_animation_is_drawn_smaller_then_with_fewer_frames_to_fit() {
        let gif = |width, height, frames| Sniff { width, height, frames, plays: None };
        // 40 frames of a 498 x 280 GIF wanted at 800 px: never more than the file has, then
        // smaller until it fits 16 MB.
        let plan_of = |sniff: Sniff, edge| plan(&sniff, edge, None, MESSAGE).unwrap();
        let fits = plan_of(gif(498, 280, 40), 800);
        assert_eq!(fits.step, 1);
        assert!(fits.width < 498 && fits.width >= 249, "{fits:?}");
        assert!(fits.width as usize * fits.height as usize * 4 * 40 <= MESSAGE.bytes);
        // Small enough already: the file's own size, every frame.
        assert_eq!(plan_of(gif(220, 124, 30), 440), Plan { width: 220, height: 124, step: 1 });
        // More frames than kept: every second one.
        assert_eq!(plan_of(gif(100, 100, 300), 100).step, 3);
        // Half the size is as small as it goes; past that, frames go.
        let long = plan(&gif(800, 800, 200), 800, None, SMALL).unwrap();
        assert_eq!(long.width, 400);
        assert!(long.step > 2 && 400 * 400 * 4 * 200usize.div_ceil(long.step) <= SMALL.bytes, "{long:?}");
        // Nothing that fits keeps two frames: still.
        assert_eq!(plan(&gif(4000, 4000, 2), 4000, None, SMALL), None);
        assert_eq!(plan(&gif(5000, 5000, 4), 64, None, MESSAGE), None);
        assert_eq!(plan(&gif(64, 64, 5000), 64, None, MESSAGE), None);
    }

    #[test]
    fn kept_frames_hold_for_the_ones_they_stand_for() {
        // Four frames kept two at a time: 50 + 50, then 100 + 100.
        let limits = Limits { bytes: 1 << 20, frames: 2 };
        let gif = decode(&fixture("forever.gif"), 16, None, limits).unwrap();
        let delays: Vec<u64> = gif.frames.iter().map(|(_, held)| held.as_millis() as u64).collect();
        assert_eq!(delays, [100, 200]);
        assert_eq!(gif.bytes(), 2 * 16 * 8 * 4);
    }

    /// A pack of `count` frames, each one color, as mediad writes it.
    fn pack(width: u32, height: u32, count: u32) -> Vec<u8> {
        let mut pack = b"TCFR".to_vec();
        pack.extend([width, height, count].iter().flat_map(|word| word.to_le_bytes()));
        for number in 0..count {
            pack.extend((40 + number).to_le_bytes());
            pack.extend(std::iter::repeat([number as u8, 20, 30, 255]).take((width * height) as usize).flatten());
        }
        pack
    }

    #[test]
    fn mp4_and_webm_are_videos_and_heic_is_not() {
        assert!(is_video(b"\0\0\0\x18ftypmp42\0\0\0\0"));
        assert!(is_video(b"\0\0\0\x1cftypisom\0\0\x02\0"));
        assert!(is_video(&[0x1a, 0x45, 0xdf, 0xa3, 0x9f, 0x42]));
        assert!(!is_video(b"\0\0\0\x18ftypheic\0\0\0\0"));
        assert!(!is_video(b"\0\0\0\x1cftypavif\0\0\0\0"));
        assert!(!is_video(b"GIF89a"));
        assert!(!is_video(b""));
        // Videos are not drawn by the image decoders' header reader.
        assert_eq!(sniff(b"\0\0\0\x18ftypmp42\0\0\0\0"), None);
    }

    #[test]
    fn muted_video_preview_limits_the_decoder_and_preserves_source_timing() {
        let request = VideoRequest::preview(960, MESSAGE);
        assert_eq!((request.edge, request.count), (220, 36));
        assert_eq!(request.limits, Limits { bytes: 8 << 20, frames: 36 });
        let mut delays = [33, 50, 40].into_iter().cycle();
        let preview = video_frames(220, 220, request.count, request.edge, request.limits, |size| {
            Some((delays.next()?, Cow::Owned(vec![0; size])))
        }).unwrap();
        assert_eq!(preview.frames.len(), 36);
        assert_eq!(preview.bytes(), 36 * 220 * 220 * 4);
        assert!(preview.bytes() <= 8 << 20);
        let duration: Duration = preview.frames.iter().map(|(_, held)| *held).sum();
        assert_eq!(duration, Duration::from_millis(12 * (33 + 50 + 40)));
        let smaller = VideoRequest::preview(128, SMALL);
        assert_eq!((smaller.edge, smaller.limits.bytes), (128, SMALL.bytes));
    }

    #[test]
    fn ordinary_animation_requests_are_not_shortened_at_the_preview_edge() {
        assert_eq!(VideoRequest::animation(220, MESSAGE), VideoRequest { edge: 220, count: 120, limits: MESSAGE });
        assert_eq!(VideoRequest::animation(960, MESSAGE), VideoRequest { edge: 400, count: 120, limits: MESSAGE });
    }

    #[test]
    fn a_frame_pack_becomes_an_animation_in_the_windows_byte_order() {
        let found = parse_pack(&pack(8, 4, 3), 8, MESSAGE).unwrap();
        assert_eq!((found.width, found.height, found.frames.len(), found.plays), (8, 4, 3, None));
        // Blue, green, red, alpha as mediad wrote them: not swapped.
        assert_eq!(&found.frames[2].0[..4], &[2, 20, 30, 255]);
        let delays: Vec<u64> = found.frames.iter().map(|(_, held)| held.as_millis() as u64).collect();
        assert_eq!(delays, [40, 41, 42]);
        // Drawn smaller than the clip: scaled down to the plan.
        let small = parse_pack(&pack(8, 4, 3), 4, MESSAGE).unwrap();
        assert_eq!((small.width, small.height, small.frames[0].0.len()), (4, 2, 4 * 2 * 4));
        // Fewer frames kept when over the limit; each holds for those it stands for.
        let thin = parse_pack(&pack(8, 4, 4), 8, Limits { bytes: 1 << 20, frames: 2 }).unwrap();
        assert_eq!(thin.frames.len(), 2);
        assert_eq!(thin.frames[0].1.as_millis(), 81);
    }

    #[test]
    fn mobile_frame_buffers_have_the_same_pixels_and_timing_as_desktop_packs() {
        for (edge, frames) in [(8, 4), (4, 4), (8, 2)] {
            let limits = Limits { bytes: 1 << 20, frames };
            let desktop = parse_pack(&pack(8, 4, 4), edge, limits).unwrap();
            let mut frames = (0u32..4).map(|i| (40 + i, Cow::Owned([i as u8, 20, 30, 255].repeat(8 * 4))));
            let mobile = video_frames(8, 4, 4, edge, limits, |_| frames.next()).unwrap();
            assert_eq!(mobile.frames, desktop.frames);
        }
        assert!(video_frames(8, 4, 2, 8, MESSAGE, |_| Some((20, Cow::Owned(vec![0; 3])))).is_none());
    }

    #[test]
    fn a_pack_that_is_cut_short_or_does_not_move_is_not_an_animation() {
        let whole = pack(8, 4, 3);
        assert!(parse_pack(&whole[..whole.len() - 1], 8, MESSAGE).is_none());
        assert!(parse_pack(&pack(8, 4, 1), 8, MESSAGE).is_none());
        assert!(parse_pack(b"TCFR", 8, MESSAGE).is_none());
        assert!(parse_pack(b"GIF89a not a pack at all", 8, MESSAGE).is_none());
    }
}
