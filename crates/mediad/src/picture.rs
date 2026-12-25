//! One H.264 picture for a Tiny call: a screen or a camera out, and the one picture in.
//!
//! The SFU takes constrained baseline. A share is one layer, at the size, rate and bitrate the
//! sharer chose ([`Quality`]): the screen as it is up to 2560×1440 at up to 60 frames a second,
//! or less. A camera is two layers, 640×360 and 320×180, sent with the same RTP time, at 15
//! frames a second.
//! On a desktop (`desktop`) OpenH264 is Cisco's binary, downloaded from Cisco and loaded when the first picture is
//! encoded, so this crate still builds with no C toolchain. The camera is the system's own
//! (Media Foundation, AVFoundation, V4L2), and on Linux a camera V4L2 cannot open is asked for
//! through the desktop portal. The screen is GDI or Desktop Duplication on Windows, Core Graphics
//! on macOS, the X11 root on an X11 session, and that same portal on Wayland, with the sharer's
//! pointer drawn in where the platform can (`cursor`, and the portal's own embedded mode). A capture that fails
//! is said in words and the voice call stays. A phone captures and codes through its `platform`
//! (`phone`). All of it is slow, and none of it runs on the call's tick: `video` holds the threads.

use protocol::{CameraQuality, CameraSettings, PictureKind, ShareQuality, ShareResolution};
use std::collections::VecDeque;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::Mutex;
use std::time::Duration;

/// Said while the binary is on its way, so a call does not treat the wait as a failure.
pub const CODEC_LATER: &str = "OpenH264 is still downloading.";

// Desktop: OpenH264 and the desktop's own camera and screen. Phones: `platform`.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
mod desktop;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub use desktop::*;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub(crate) use desktop::{RoundCam, RoundEncoder};
/// What a share sends: the picker's list and the one chosen.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
mod screens;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub use screens::{choose_screen, chosen_screen, screens};
/// A phone offers Settings no camera list: its own picker chooses, and `--cameras` prints none.
#[cfg(any(target_os = "android", target_os = "ios"))]
pub fn cameras(_folder: Option<&std::path::Path>) -> Vec<protocol::CameraSource> {
    Vec::new()
}
/// A phone's share has no desktop source id. The loopback is not offered there.
#[cfg(any(target_os = "android", target_os = "ios"))]
pub fn chosen_screen() -> Option<String> {
    None
}
/// A screen through Desktop Duplication, which is what a share at 60 frames a second needs.
#[cfg(windows)]
mod duplicate;
/// The sharer's pointer for a share's frames: Windows never puts it in a GDI grab or a
/// duplication frame, so it is fetched once per shape and drawn onto each frame (`#797`).
#[cfg(windows)]
mod cursor;
/// PipeWire's SPA pods and the struct layout a `dlopen` has to match, plus which Linux session
/// this is. Compiled into the tests on every desktop; only a Linux build loads PipeWire.
#[cfg(any(test, all(target_os = "linux", not(target_env = "ohos"))))]
mod spa_pod;
#[cfg(any(test, all(target_os = "linux", not(target_env = "ohos"))))]
mod pipewire_abi;
#[cfg(any(test, all(target_os = "linux", not(target_env = "ohos"))))]
mod session;
/// xdg-desktop-portal ScreenCast and Camera. One path for every desktop that ships a portal.
#[cfg(all(target_os = "linux", not(target_env = "ohos")))]
mod portal;
#[cfg(all(target_os = "linux", not(target_env = "ohos")))]
mod x11;
#[cfg(target_os = "macos")]
pub(crate) mod mac_screen;

/// The camera the next camera frame comes from, as `settings::CAMERA` stores it (a name, then a
/// tab and the system's id); `None` is the first one listed. One choice per process.
static CAMERA: Mutex<Option<String>> = Mutex::new(None);

/// What the camera opens from its next frame on. One already open is closed and opened again.
pub fn choose_camera(choice: Option<String>) {
    *CAMERA.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = choice;
}

pub(crate) fn camera_chosen() -> Option<String> {
    CAMERA.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone()
}

/// The size my own camera or share preview is shown to me at: crisp up to 720p so a resized
/// in-chat preview or stage tile stays sharp, and 1:1 with a 720p webcam capture.
pub const SELF_VIEW: (u32, u32) = (1280, 720);
/// How often my own camera preview is painted for me (~60 fps ceiling, so local video stays as
/// smooth as the capture).
pub const SELF_VIEW_EVERY: Duration = Duration::from_millis(16);
/// The same for my own share. The screen itself is in front of me, and at 60 a second its preview
/// took as much of the processor as the rest of the share.
pub const SHARE_VIEW_EVERY: Duration = Duration::from_millis(100);
pub mod convert;
/// Built everywhere, so host tests drive it with `platform::fake`.
pub mod phone;
#[cfg(any(target_os = "android", target_os = "ios"))]
pub use phone::*;

/// A phone's share is fitted inside this, and so is a desktop's at `Low`. Even, and inside
/// level 3.1, which is what a phone's hardware codec is sure to take.
pub const SHARE_MAX: (u32, u32) = (1280, 720);
/// The camera's HD top layer when a hardware encoder is available or HD is chosen.
pub const CAMERA_HD: (u32, u32) = (1280, 720);
/// The camera's standard high layer.
pub const CAMERA_HIGH: (u32, u32) = (640, 360);
/// The camera's low layer.
pub const CAMERA_LOW: (u32, u32) = (320, 180);

/// A phone's share, and a desktop's at `Low`.
pub const SHARE_BPS: u32 = 1_500_000;
pub const CAMERA_HD_BPS: u32 = 1_500_000;
pub const CAMERA_HD_FPS: u32 = 30;
pub const CAMERA_HIGH_BPS: u32 = 500_000;
pub const CAMERA_DATA_SAVER_BPS: u32 = 350_000;
pub const CAMERA_LOW_BPS: u32 = 150_000;

/// Resolved camera top-layer target: maximum size, frame rate, and bitrate ceiling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CameraProfile {
    pub max: (u32, u32),
    pub fps: u32,
    pub bps: u32,
}

impl CameraProfile {
    pub const fn resolve(quality: CameraQuality, hardware_encoder: bool) -> CameraProfile {
        match quality {
            CameraQuality::Hd => CameraProfile { max: CAMERA_HD, fps: CAMERA_HD_FPS, bps: CAMERA_HD_BPS },
            CameraQuality::Auto if hardware_encoder => CameraProfile { max: CAMERA_HD, fps: CAMERA_HD_FPS, bps: CAMERA_HD_BPS },
            CameraQuality::Auto | CameraQuality::Standard => CameraProfile { max: CAMERA_HIGH, fps: 15, bps: CAMERA_HIGH_BPS },
            CameraQuality::DataSaver => CameraProfile { max: CAMERA_HIGH, fps: 15, bps: CAMERA_DATA_SAVER_BPS },
        }
    }

    /// The companion low simulcast layer for this profile: 360p@15 beneath a 720p@30 top layer,
    /// or 180p@15 beneath a 360p@15 top layer.
    pub const fn low_layer(&self) -> CameraProfile {
        if self.max.0 > CAMERA_HIGH.0 {
            CameraProfile { max: CAMERA_HIGH, fps: 15, bps: CAMERA_DATA_SAVER_BPS }
        } else {
            CameraProfile { max: CAMERA_LOW, fps: 15, bps: CAMERA_LOW_BPS }
        }
    }
}

/// Whether this machine has a hardware H.264 encoder available for HD camera encoding.
pub fn has_hardware_encoder() -> bool {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        desktop::hardware_encoder_available()
    }
    #[cfg(any(target_os = "android", target_os = "ios"))]
    {
        false
    }
}

static CAMERA_QUALITY_STATE: AtomicU8 = AtomicU8::new(0);
static CAMERA_MIRROR_STATE: AtomicBool = AtomicBool::new(true);
static CAMERA_BLUR_STATE: AtomicBool = AtomicBool::new(false);

pub fn choose_camera_settings(settings: CameraSettings) {
    let code = match settings.quality {
        CameraQuality::Auto => 0,
        CameraQuality::Hd => 1,
        CameraQuality::Standard => 2,
        CameraQuality::DataSaver => 3,
    };
    CAMERA_QUALITY_STATE.store(code, Ordering::Relaxed);
    CAMERA_MIRROR_STATE.store(settings.mirror, Ordering::Relaxed);
    CAMERA_BLUR_STATE.store(settings.blur, Ordering::Relaxed);
}

pub fn camera_settings() -> CameraSettings {
    let quality = match CAMERA_QUALITY_STATE.load(Ordering::Relaxed) {
        1 => CameraQuality::Hd,
        2 => CameraQuality::Standard,
        3 => CameraQuality::DataSaver,
        _ => CameraQuality::Auto,
    };
    CameraSettings {
        quality,
        mirror: CAMERA_MIRROR_STATE.load(Ordering::Relaxed),
        blur: CAMERA_BLUR_STATE.load(Ordering::Relaxed),
    }
}

pub fn camera_profile() -> CameraProfile {
    #[cfg(any(target_os = "android", target_os = "ios"))]
    {
        CameraProfile::resolve(CameraQuality::Standard, false)
    }
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        CameraProfile::resolve(camera_settings().quality, has_hardware_encoder())
    }
}

pub fn camera_fps() -> u32 {
    camera_profile().fps.max(1)
}

pub fn camera_high_bps() -> u32 {
    camera_profile().bps
}

pub fn camera_mirror() -> bool {
    CAMERA_MIRROR_STATE.load(Ordering::Relaxed)
}

pub fn camera_blur() -> bool {
    CAMERA_BLUR_STATE.load(Ordering::Relaxed)
}

/// Flip an RGB8 image horizontally in-place. Used only for the local camera self-view so peers
/// always receive the unmirrored camera frame.
pub fn mirror_rgb_horizontal(rgb: &mut [u8], width: u32, height: u32) {
    let w = width as usize;
    let h = height as usize;
    let stride = w.saturating_mul(3);
    if w < 2 || h == 0 || rgb.len() < stride.saturating_mul(h) {
        return;
    }
    for y in 0..h {
        let row = &mut rgb[y * stride..(y + 1) * stride];
        for x in 0..(w / 2) {
            let left = x * 3;
            let right = (w - 1 - x) * 3;
            for c in 0..3 {
                row.swap(left + c, right + c);
            }
        }
    }
}

/// Lightweight on-device portrait background blur applied in-place before camera encoding.
/// Softens pixels outside a centered portrait ellipse using a downscaled separable box blur,
/// with zero downloaded models and minimal CPU overhead.
pub fn apply_background_blur(frame: &mut Rgba) {
    let w = frame.width as usize;
    let h = frame.height as usize;
    let total = w.saturating_mul(h).saturating_mul(4);
    if w < 4 || h < 4 || frame.pixels.len() < total {
        return;
    }
    let bw = (w / 4).max(2);
    let bh = (h / 4).max(2);
    let mut small = vec![0u8; bw * bh * 3];
    for by in 0..bh {
        let sy = by * h / bh;
        for bx in 0..bw {
            let sx = bx * w / bw;
            let src = (sy * w + sx) * 4;
            let dst = (by * bw + bx) * 3;
            small[dst] = frame.pixels[src];
            small[dst + 1] = frame.pixels[src + 1];
            small[dst + 2] = frame.pixels[src + 2];
        }
    }
    let radius: isize = 2;
    let mut horiz = vec![0u8; bw * bh * 3];
    for by in 0..bh {
        for bx in 0..bw {
            let mut acc = [0u32; 3];
            let mut count = 0u32;
            for dx in -radius..=radius {
                let nx = (bx as isize + dx).clamp(0, bw as isize - 1) as usize;
                let idx = (by * bw + nx) * 3;
                acc[0] += u32::from(small[idx]);
                acc[1] += u32::from(small[idx + 1]);
                acc[2] += u32::from(small[idx + 2]);
                count += 1;
            }
            let dst = (by * bw + bx) * 3;
            horiz[dst] = (acc[0] / count) as u8;
            horiz[dst + 1] = (acc[1] / count) as u8;
            horiz[dst + 2] = (acc[2] / count) as u8;
        }
    }
    let mut blurred = vec![0u8; bw * bh * 3];
    for by in 0..bh {
        for bx in 0..bw {
            let mut acc = [0u32; 3];
            let mut count = 0u32;
            for dy in -radius..=radius {
                let ny = (by as isize + dy).clamp(0, bh as isize - 1) as usize;
                let idx = (ny * bw + bx) * 3;
                acc[0] += u32::from(horiz[idx]);
                acc[1] += u32::from(horiz[idx + 1]);
                acc[2] += u32::from(horiz[idx + 2]);
                count += 1;
            }
            let dst = (by * bw + bx) * 3;
            blurred[dst] = (acc[0] / count) as u8;
            blurred[dst + 1] = (acc[1] / count) as u8;
            blurred[dst + 2] = (acc[2] / count) as u8;
        }
    }
    let wf = w as f32;
    let hf = h as f32;
    for y in 0..h {
        let dy = (y as f32 / hf - 0.55) / 0.44;
        let dy2 = dy * dy;
        let by = (y * bh / h).min(bh - 1);
        for x in 0..w {
            let dx = (x as f32 / wf - 0.5) / 0.30;
            let d2 = dx * dx + dy2;
            if d2 <= 0.72 {
                continue;
            }
            let t = ((d2 - 0.72) / (1.35 - 0.72)).clamp(0.0, 1.0);
            let alpha = t * t * (3.0 - 2.0 * t);
            let bx = (x * bw / w).min(bw - 1);
            let b = (by * bw + bx) * 3;
            let p = (y * w + x) * 4;
            for c in 0..3 {
                let orig = f32::from(frame.pixels[p + c]);
                let soft = f32::from(blurred[b + c]);
                frame.pixels[p + c] = (orig + (soft - orig) * alpha).round().clamp(0.0, 255.0) as u8;
            }
        }
    }
}

/// What a camera's encoder is opened at. `video` halves it when encoding falls behind.
pub(crate) const FULL_FPS: f32 = 15.;
/// The most a share is captured at, whatever the screen refreshes at. The capture, the
/// conversion and the encoder are all on the CPU; above this they could not keep up anyway.
pub const SHARE_FPS_MOST: u32 = 60;

/// What a share spends, by the sharer's choice ([`protocol::ShareQuality`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Quality {
    /// The share is fitted inside this.
    pub max: (u32, u32),
    /// Frames a second, at most: the screen's own rate caps it too.
    pub fps: u32,
    /// Bits a second, at most.
    pub bps: u32,
}

impl Quality {
    pub const fn of(quality: ShareQuality) -> Quality {
        match quality {
            ShareQuality::Best => Quality { max: (2560, 1440), fps: SHARE_FPS_MOST, bps: 8_000_000 },
            ShareQuality::Balanced => Quality { max: (1920, 1080), fps: 30, bps: 4_000_000 },
            ShareQuality::Low => Quality { max: SHARE_MAX, fps: 15, bps: SHARE_BPS },
        }
    }
}

/// The quality the next share goes at. One call per process, so one choice per process.
static QUALITY: AtomicU8 = AtomicU8::new(ShareQuality::Best as u8);
/// Optional explicit resolution override (`0` = use quality default, `1`..=`4` = 720p/1080p/1440p/Source).
static RESOLUTION: AtomicU8 = AtomicU8::new(0);
/// Optional explicit FPS override (`0` = use quality default, else 1..=60).
static FPS_OVERRIDE: AtomicU32 = AtomicU32::new(0);
/// Set once `choose_share_config` or `choose_quality` has been called explicitly.
static SHARE_CONFIGURED: AtomicBool = AtomicBool::new(false);
/// Monotonic counter incremented whenever screen, quality, resolution, FPS, or cursor changes.
static SHARE_CONFIG_VERSION: AtomicU64 = AtomicU64::new(0);

/// Snapshot of what the outbound video encoder is actively sending, for Call Health stats.
#[derive(Debug, Clone, Default)]
pub struct OutboundInfo {
    pub width: u32,
    pub height: u32,
    pub target_fps: u32,
    pub encoder: &'static str,
}

static OUTBOUND_INFO: Mutex<OutboundInfo> = Mutex::new(OutboundInfo {
    width: 0,
    height: 0,
    target_fps: 0,
    encoder: "",
});

pub(crate) fn set_outbound_info(width: u32, height: u32, target_fps: u32, encoder: &'static str) {
    let mut info = OUTBOUND_INFO.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    info.width = width;
    info.height = height;
    info.target_fps = target_fps;
    info.encoder = encoder;
}

pub(crate) fn clear_outbound_info() {
    set_outbound_info(0, 0, 0, "");
}

pub(crate) fn outbound_info() -> OutboundInfo {
    OUTBOUND_INFO.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone()
}

pub(crate) fn bump_share_config_version() {
    SHARE_CONFIG_VERSION.fetch_add(1, Ordering::Relaxed);
}

pub fn share_config_version() -> u64 {
    SHARE_CONFIG_VERSION.load(Ordering::Relaxed)
}

/// Whether the next share draws the sharer's pointer. On by default: viewers follow what is
/// pointed at, which is what the Wayland portal already embedded. One call per process, so
/// one choice per process.
static CURSOR: AtomicBool = AtomicBool::new(true);

/// What a share does with the pointer from its next frame on. `None` leaves it shown, as a
/// shell that says nothing is an older one.
pub fn choose_cursor(show: Option<bool>) {
    CURSOR.store(show != Some(false), Ordering::Relaxed);
    bump_share_config_version();
}

/// Whether the capture draws the pointer into the share's frames now.
pub fn cursor_shown() -> bool {
    CURSOR.load(Ordering::Relaxed)
}

/// What a share spends from its next frame on: quality preset plus optional resolution and FPS overrides.
pub fn choose_share_config(quality: Option<ShareQuality>, resolution: Option<ShareResolution>, fps: Option<u32>) {
    QUALITY.store(quality.unwrap_or_default() as u8, Ordering::Relaxed);
    let res_code = match resolution {
        None => 0,
        Some(ShareResolution::P720) => 1,
        Some(ShareResolution::P1080) => 2,
        Some(ShareResolution::P1440) => 3,
        Some(ShareResolution::Source) => 4,
    };
    RESOLUTION.store(res_code, Ordering::Relaxed);
    FPS_OVERRIDE.store(fps.map_or(0, |f| f.clamp(1, SHARE_FPS_MOST)), Ordering::Relaxed);
    SHARE_CONFIGURED.store(quality.is_some() || resolution.is_some() || fps.is_some(), Ordering::Relaxed);
    bump_share_config_version();
}

/// What a share spends from its next frame on.
pub fn choose_quality(quality: Option<ShareQuality>) {
    choose_share_config(quality, None, None);
}

/// Frames a second for the share now: what was chosen, held to the shared screen's own refresh
/// rate where that is known. Nothing new is on a screen between its refreshes.
pub fn share_fps() -> u32 {
    let chosen = share_quality().fps;
    #[cfg(windows)]
    {
        screens::refresh_rate(screens::chosen().as_deref()).map_or(chosen, |hz| chosen.min(hz)).max(1)
    }
    #[cfg(not(windows))]
    {
        chosen.max(1)
    }
}

/// What the share spends now.
pub fn share_quality() -> Quality {
    let preset = if cfg!(any(target_os = "android", target_os = "ios")) && !SHARE_CONFIGURED.load(Ordering::Relaxed) {
        ShareQuality::Low
    } else {
        match QUALITY.load(Ordering::Relaxed) {
            1 => ShareQuality::Balanced,
            2 => ShareQuality::Low,
            _ => ShareQuality::Best,
        }
    };
    let mut q = Quality::of(preset);
    let max = match RESOLUTION.load(Ordering::Relaxed) {
        1 => Some(ShareResolution::P720.max_size()),
        2 => Some(ShareResolution::P1080.max_size()),
        3 => Some(ShareResolution::P1440.max_size()),
        4 => Some(ShareResolution::Source.max_size()),
        _ => None,
    };
    if let Some(max) = max {
        q.max = max;
    }
    let fps = FPS_OVERRIDE.load(Ordering::Relaxed);
    if fps > 0 {
        q.fps = fps.clamp(1, SHARE_FPS_MOST);
    }
    q
}

/// Phone-specific share quality: defaults to `Low` (`1280×720 @ 15 fps`) until explicitly configured.
pub fn phone_share_quality() -> Quality {
    if SHARE_CONFIGURED.load(Ordering::Relaxed) {
        share_quality()
    } else {
        Quality::of(ShareQuality::Low)
    }
}

/// What one track is asked for, for one frame.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Ask {
    /// Force a keyframe.
    pub key: bool,
    pub bps: u32,
    /// Since the first capture, on the capture's clock.
    pub at: Duration,
    pub fps: f32,
}

/// One track's frame, Annex B. Empty when the encoder skipped it to keep to its rate; empty with
/// `key`, the keyframe it was asked for is still on its way.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Encoded {
    pub bytes: Vec<u8>,
    pub key: bool,
    /// The [`Ask::at`] these bits are of, where the encoder says: they can come out late.
    pub at: Option<Duration>,
}

/// One captured picture, RGBA, top-down, tightly packed.
#[derive(Clone)]
pub struct Rgba {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
    /// Windows, macOS, X11 and a portal screen hand back BGRA. A camera hands back RGBA, unless the portal's camera negotiated BGRA.
    pub bgra: bool,
}

/// I420 planes for one even-sized picture.
pub struct Planes {
    pub(crate) width: usize,
    pub(crate) height: usize,
    pub(crate) y: Vec<u8>,
    pub(crate) u: Vec<u8>,
    pub(crate) v: Vec<u8>,
}

/// The even size inside `max_w` × `max_h` that keeps the picture's shape.
pub fn fit(width: u32, height: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    if width == 0 || height == 0 {
        return (2, 2);
    }
    let scale = (max_w as f32 / width as f32).min(max_h as f32 / height as f32).min(1.0);
    let even = |value: f32| ((value as u32) & !1).max(2);
    (even(width as f32 * scale), even(height as f32 * scale))
}

/// How far apart the two samples of a scaled pixel are: none at full size, and otherwise enough
/// that a one-pixel line of text falls under one of them.
fn reach(from: usize, to: usize) -> usize {
    if from <= to {
        0
    } else {
        ((from + to) / (2 * to)).max(1)
    }
}

/// RGBA (or BGRA, when `bgra`) scaled to `width` × `height` and stored as I420. Each pixel is the
/// mean of four samples, so a shrunken screen keeps its thin strokes at four times the cost of
/// taking the nearest pixel, whatever the size of the screen.
pub fn i420(src: &[u8], src_w: u32, src_h: u32, width: u32, height: u32, bgra: bool) -> Planes {
    let (width, height) = (width.max(2) as usize, height.max(2) as usize);
    let (src_w, src_h) = (src_w.max(1) as usize, src_h.max(1) as usize);
    let mut y = vec![0u8; width * height];
    let mut u = vec![0u8; (width / 2) * (height / 2)];
    let mut v = vec![0u8; (width / 2) * (height / 2)];
    let (across, down) = (reach(src_w, width), reach(src_h, height));
    let scale = Scale { src, src_w, src_h, width, height, bgra, across, down };
    // Bands of rows, an even number each so a band owns whole chroma rows, each converted on a
    // thread of its own: one thread took longer than a frame at 60 on a 1440p screen.
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get()).min(8);
    let rows_per = (height.div_ceil(threads).max(2) + 1) & !1;
    let mut bands = Vec::with_capacity(threads);
    let (mut y_rest, mut u_rest, mut v_rest) = (&mut y[..], &mut u[..], &mut v[..]);
    let mut first = 0;
    while first < height {
        let rows = rows_per.min(height - first);
        let chroma = (rows.div_ceil(2) * (width / 2)).min(u_rest.len());
        let (y_band, y_next) = y_rest.split_at_mut(rows * width);
        let (u_band, u_next) = u_rest.split_at_mut(chroma);
        let (v_band, v_next) = v_rest.split_at_mut(chroma);
        bands.push((first, y_band, u_band, v_band));
        (y_rest, u_rest, v_rest) = (y_next, u_next, v_next);
        first += rows;
    }
    if bands.len() == 1 {
        let (first, y_band, u_band, v_band) = bands.pop().expect("one band");
        scale.band(first, y_band, u_band, v_band);
    } else {
        let priority = crate::rt::Priority::mine();
        std::thread::scope(|scope| {
            for (first, y_band, u_band, v_band) in bands {
                let scale = &scale;
                scope.spawn(move || {
                    priority.take();
                    scale.band(first, y_band, u_band, v_band);
                });
            }
        });
    }
    Planes { width, height, y, u, v }
}

/// One scaled conversion, shared by the threads that each do a band of its rows.
struct Scale<'a> {
    src: &'a [u8],
    src_w: usize,
    src_h: usize,
    width: usize,
    height: usize,
    bgra: bool,
    across: usize,
    down: usize,
}

impl Scale<'_> {
    fn sample(&self, row: usize, col: usize) -> (i32, i32, i32) {
        let at = (row * self.src_w + col) * 4;
        match self.src.get(at..at + 3) {
            Some(&[first, g, last]) if self.bgra => (last as i32, g as i32, first as i32),
            Some(&[first, g, last]) => (first as i32, g as i32, last as i32),
            _ => (0, 0, 0),
        }
    }

    /// Rows `first` on, as many as `y` holds, into these slices of the three planes.
    fn band(&self, first: usize, y: &mut [u8], u: &mut [u8], v: &mut [u8]) {
        if (self.src_w, self.src_h) == (self.width, self.height) && self.src.len() >= self.src_w * self.src_h * 4 {
            return if self.bgra { self.band_whole::<2, 0>(first, y, u, v) } else { self.band_whole::<0, 2>(first, y, u, v) };
        }
        let (width, height, src_w, src_h) = (self.width, self.height, self.src_w, self.src_h);
        let rows = y.len() / width;
        for row in first..first + rows {
            let top = row * src_h / height;
            let bottom = (top + self.down).min(src_h - 1);
            for col in 0..width {
                let left = col * src_w / width;
                let right = (left + self.across).min(src_w - 1);
                let (r, g, b) = if self.across == 0 && self.down == 0 {
                    self.sample(top, left)
                } else {
                    let (a, b, c, d) = (self.sample(top, left), self.sample(top, right), self.sample(bottom, left), self.sample(bottom, right));
                    ((a.0 + b.0 + c.0 + d.0 + 2) / 4, (a.1 + b.1 + c.1 + d.1 + 2) / 4, (a.2 + b.2 + c.2 + d.2 + 2) / 4)
                };
                y[(row - first) * width + col] = clamp(66 * r + 129 * g + 25 * b + 128, 16);
                if row % 2 == 0 && col % 2 == 0 {
                    let chroma = (row / 2 - first / 2) * (width / 2) + col / 2;
                    if let (Some(cu), Some(cv)) = (u.get_mut(chroma), v.get_mut(chroma)) {
                        *cu = clamp(-38 * r - 74 * g + 112 * b + 128, 128);
                        *cv = clamp(112 * r - 94 * g - 18 * b + 128, 128);
                    }
                }
            }
        }
    }

    /// [`Scale::band`] for a picture at its own size, which is every frame of a share. Each
    /// chroma sample is the mean of the four pixels it covers, so coloured text keeps its strokes.
    fn band_whole<const R: usize, const B: usize>(&self, first: usize, y: &mut [u8], u: &mut [u8], v: &mut [u8]) {
        let (width, stride) = (self.width, self.width * 4);
        for (pair, ((y, u), v)) in y.chunks_exact_mut(width * 2).zip(u.chunks_exact_mut(width / 2)).zip(v.chunks_exact_mut(width / 2)).enumerate() {
            let (top, bottom) = self.src[(first + pair * 2) * stride..][..stride * 2].split_at(stride);
            let (y_top, y_bottom) = y.split_at_mut(width);
            luma::<R, B>(top, y_top);
            luma::<R, B>(bottom, y_bottom);
            for (((above, below), u), v) in top.chunks_exact(8).zip(bottom.chunks_exact(8)).zip(u).zip(v) {
                let sum = |at: usize| i32::from(above[at]) + i32::from(above[at + 4]) + i32::from(below[at]) + i32::from(below[at + 4]);
                let (r, g, b) = (sum(R), sum(1), sum(B));
                *u = (((-38 * r - 74 * g + 112 * b + 512) >> 10) + 128) as u8;
                *v = (((112 * r - 94 * g - 18 * b + 512) >> 10) + 128) as u8;
            }
        }
    }
}

/// Luma of one row of pixels whose red is at byte `R` and blue at `B`.
fn luma<const R: usize, const B: usize>(row: &[u8], y: &mut [u8]) {
    for (pixel, y) in row.chunks_exact(4).zip(y) {
        *y = ((66 * u32::from(pixel[R]) + 129 * u32::from(pixel[1]) + 25 * u32::from(pixel[B]) + 128) >> 8) as u8 + 16;
    }
}

fn clamp(sum: i32, bias: i32) -> u8 {
    (sum >> 8).saturating_add(bias).clamp(0, 255) as u8
}

/// RGB from I420, tightly packed.
pub fn rgb(planes: &Planes) -> Vec<u8> {
    let (w, h) = (planes.width, planes.height);
    let mut out = vec![0u8; w * h * 3];
    for row in 0..h {
        for col in 0..w {
            let y = planes.y[row * w + col] as i32;
            let chroma = (row / 2) * (w / 2) + col / 2;
            let u = planes.u[chroma] as i32 - 128;
            let v = planes.v[chroma] as i32 - 128;
            let c = y - 16;
            let r = (298 * c + 409 * v + 128) >> 8;
            let g = (298 * c - 100 * u - 208 * v + 128) >> 8;
            let b = (298 * c + 516 * u + 128) >> 8;
            let at = (row * w + col) * 3;
            out[at] = r.clamp(0, 255) as u8;
            out[at + 1] = g.clamp(0, 255) as u8;
            out[at + 2] = b.clamp(0, 255) as u8;
        }
    }
    out
}

/// Runs `work(row, line)` for every `row_bytes`-wide row of `out`, in bands of rows on scoped
/// threads (one thread when the picture is small). The same banding as [`i420`].
fn par_rows(out: &mut [u8], row_bytes: usize, work: impl Fn(usize, &mut [u8]) + Sync) {
    let rows = out.len().checked_div(row_bytes).unwrap_or(0);
    if rows == 0 {
        return;
    }
    let threads = if out.len() < 256 * 1024 { 1 } else { std::thread::available_parallelism().map_or(1, |n| n.get()).min(8) };
    if threads == 1 {
        for (row, line) in out.chunks_exact_mut(row_bytes).enumerate() {
            work(row, line);
        }
        return;
    }
    let per = rows.div_ceil(threads).max(1);
    let priority = crate::rt::Priority::mine();
    std::thread::scope(|scope| {
        for (band, lines) in out.chunks_mut(per * row_bytes).enumerate() {
            let work = &work;
            scope.spawn(move || {
                priority.take();
                for (at, line) in lines.chunks_exact_mut(row_bytes).enumerate() {
                    work(band * per + at, line);
                }
            });
        }
    });
}

/// One BGRA pixel from limited-range BT.601 Y'CbCr, the matrix [`rgb`] uses. Whole, not byte by
/// byte: the compiler then does many at once, which takes a 1440p picture from 31 ms of a core to 5.
#[inline(always)]
fn bgra([y, u, v]: [u8; 3]) -> [u8; 4] {
    let c = 298 * (i32::from(y) - 16) + 128;
    let (u, v) = (i32::from(u) - 128, i32::from(v) - 128);
    let byte = |value: i32| (value >> 8).clamp(0, 255) as u32;
    (byte(c + 516 * u) | byte(c - 100 * u - 208 * v) << 8 | byte(c + 409 * v) << 16 | 255 << 24).to_le_bytes()
}

thread_local! {
    static SPARE: std::cell::Cell<Vec<u8>> = const { std::cell::Cell::new(Vec::new()) };
}

/// Room for a picture of `len` bytes: the last one this thread was [`done_with`], if there is one.
/// Fresh memory costs a page fault every 4 KB, so for a 1440p picture more than filling it does.
fn room(len: usize) -> Vec<u8> {
    let mut bytes = SPARE.take();
    bytes.resize(len, 0);
    bytes
}

pub(crate) fn done_with(picture: Vec<u8>) {
    SPARE.set(picture);
}

/// One row of pixels: `chroma` gives Cb and Cr for each two of them.
#[inline(always)]
fn bgra_row(line: &mut [u8], luma: &[u8], chroma: impl Iterator<Item = (u8, u8)> + Clone) {
    if let (true, Some(&y), Some((u, v))) = (luma.len() % 2 == 1, luma.last(), chroma.clone().nth(luma.len() / 2)) {
        line[(luma.len() - 1) * 4..].copy_from_slice(&bgra([y, u, v]));
    }
    for ((pair, y), (u, v)) in line.chunks_exact_mut(8).zip(luma.chunks_exact(2)).zip(chroma) {
        pair[..4].copy_from_slice(&bgra([y[0], u, v]));
        pair[4..].copy_from_slice(&bgra([y[1], u, v]));
    }
}

/// I420 planes, each with its own row stride, as tightly packed BGRA8. `None` when a plane is
/// shorter than its size and stride say. Rows are converted on several threads.
pub fn i420_to_bgra(y: &[u8], u: &[u8], v: &[u8], strides: (usize, usize, usize), width: usize, height: usize) -> Option<Vec<u8>> {
    let (chroma_w, chroma_h) = (width.div_ceil(2), height.div_ceil(2));
    if width == 0
        || height == 0
        || strides.0 < width
        || strides.1 < chroma_w
        || strides.2 < chroma_w
        || y.len() < strides.0 * (height - 1) + width
        || u.len() < strides.1 * (chroma_h - 1) + chroma_w
        || v.len() < strides.2 * (chroma_h - 1) + chroma_w
    {
        return None;
    }
    let mut out = room(width * height * 4);
    par_rows(&mut out, width * 4, |row, line| {
        let luma = &y[row * strides.0..row * strides.0 + width];
        let (cu, cv) = (&u[(row / 2) * strides.1..], &v[(row / 2) * strides.2..]);
        bgra_row(line, luma, cu.iter().copied().zip(cv.iter().copied()));
    });
    Some(out)
}

/// A packed NV12 picture (`width * height` luma, then interleaved Cb/Cr rows of `width` bytes) as
/// tightly packed BGRA8. `None` when `data` is shorter than that.
pub fn nv12_to_bgra(data: &[u8], width: usize, height: usize) -> Option<Vec<u8>> {
    let chroma_w = width.div_ceil(2);
    let luma_len = width * height;
    if width == 0 || height == 0 || data.len() < luma_len + chroma_w * 2 * height.div_ceil(2) {
        return None;
    }
    let (luma, chroma) = data.split_at(luma_len);
    let mut out = room(width * height * 4);
    par_rows(&mut out, width * 4, |row, line| {
        let ys = &luma[row * width..(row + 1) * width];
        let uv = &chroma[(row / 2) * chroma_w * 2..];
        bgra_row(line, ys, uv.chunks_exact(2).map(|pair| (pair[0], pair[1])));
    });
    Some(out)
}

/// An I420 [`Planes`] as BGRA8.
pub fn planes_to_bgra(planes: &Planes) -> Option<Vec<u8>> {
    let chroma = planes.width.div_ceil(2);
    i420_to_bgra(&planes.y, &planes.u, &planes.v, (planes.width, chroma, chroma), planes.width, planes.height)
}

/// `channels` interleaved bytes a pixel (3 for RGB24, 4 for BGRA8) scaled to `dst_w` × `dst_h` with
/// a box filter: each destination pixel is the mean of the source pixels it covers, so a shrunken
/// screen keeps the weight of its thin strokes and does not alias the way nearest-neighbour does.
/// A destination larger than the source repeats source pixels (nothing here enlarges a picture).
pub(crate) fn scale_box(src: &[u8], src_w: u32, src_h: u32, dst_w: u32, dst_h: u32, channels: usize) -> Vec<u8> {
    let (sw, sh) = (src_w.max(1) as usize, src_h.max(1) as usize);
    let (dw, dh) = (dst_w.max(1) as usize, dst_h.max(1) as usize);
    let mut out = vec![0u8; dw * dh * channels];
    if src.len() < sw * sh * channels {
        return out;
    }
    let span = |index: usize, to: usize, from: usize| {
        let first = (index * from / to).min(from - 1);
        (first, ((index + 1) * from).div_ceil(to).clamp(first + 1, from))
    };
    let columns: Vec<(usize, usize)> = (0..dw).map(|x| span(x, dw, sw)).collect();
    par_rows(&mut out, dw * channels, |row, line| {
        let (top, bottom) = span(row, dh, sh);
        for (&(left, right), pixel) in columns.iter().zip(line.chunks_exact_mut(channels)) {
            let mut sum = [0u32; 4];
            for source_row in top..bottom {
                let base = source_row * sw;
                for sample in src[(base + left) * channels..(base + right) * channels].chunks_exact(channels) {
                    for (total, value) in sum.iter_mut().zip(sample) {
                        *total += u32::from(*value);
                    }
                }
            }
            let count = ((bottom - top) * (right - left)) as u32;
            for (channel, total) in pixel.iter_mut().zip(sum) {
                *channel = ((total + count / 2) / count) as u8;
            }
        }
    });
    out
}

/// BGRA8 scaled to `dst_w` × `dst_h` (see [`scale_box`]).
pub(crate) fn scale_bgra(src: &[u8], src_w: u32, src_h: u32, dst_w: u32, dst_h: u32) -> Vec<u8> {
    scale_box(src, src_w, src_h, dst_w, dst_h, 4)
}

/// The first four bytes of a raw BGRA slot written by [`BgraRing`].
pub const BGRA_MAGIC: [u8; 4] = *b"TCBG";
/// A slot's header: magic, width, height and byte length (each `u32`, little-endian), the
/// sequence number (`u64`), and eight reserved bytes. The BGRA8 pixels follow it.
pub const BGRA_HEADER: usize = 32;
/// Slots in one ring: the window reads the newest while the next is written and one more is spare.
const BGRA_SLOTS: u64 = 3;

/// A slot's header bytes.
pub fn bgra_header(width: u32, height: u32, seq: u64) -> [u8; BGRA_HEADER] {
    let mut head = [0u8; BGRA_HEADER];
    head[..4].copy_from_slice(&BGRA_MAGIC);
    head[4..8].copy_from_slice(&width.to_le_bytes());
    head[8..12].copy_from_slice(&height.to_le_bytes());
    head[12..16].copy_from_slice(&(width.saturating_mul(height).saturating_mul(4)).to_le_bytes());
    head[16..24].copy_from_slice(&seq.to_le_bytes());
    head
}

/// `(width, height, seq)` from a slot's header; `None` when it is not a whole, consistent one.
pub fn parse_bgra_header(head: &[u8]) -> Option<(u32, u32, u64)> {
    let head = head.get(..BGRA_HEADER)?;
    if head[..4] != BGRA_MAGIC {
        return None;
    }
    let word = |at: usize| u32::from_le_bytes([head[at], head[at + 1], head[at + 2], head[at + 3]]);
    let (width, height, len) = (word(4), word(8), word(12));
    let seq = u64::from_le_bytes(head[16..24].try_into().ok()?);
    (width > 0 && height > 0 && u64::from(len) == u64::from(width) * u64::from(height) * 4).then_some((width, height, seq))
}

/// The picture in the slot that `descriptor` names, as RGBA. For tests: the window reads its own.
pub fn read_slot(descriptor: &str) -> Option<image::RgbaImage> {
    let (file, slot) = descriptor.strip_prefix("bgra://")?.rsplit_once('#')?;
    let at: usize = slot.split_once(':')?.0.parse().ok()?;
    let bytes = std::fs::read(file).ok()?;
    let (width, height, _) = parse_bgra_header(bytes.get(at..)?)?;
    let mut pixels = bytes.get(at + BGRA_HEADER..)?.get(..width as usize * height as usize * 4)?.to_vec();
    pixels.chunks_exact_mut(4).for_each(|pixel| pixel.swap(0, 2));
    image::RgbaImage::from_raw(width, height, pixels)
}

/// One file for a whole playback session holding [`BGRA_SLOTS`] raw BGRA8 pictures. Writing a picture is
/// one write into the page cache at a fixed offset: no file is created or deleted per frame, and
/// neither side encodes or decodes a JPEG. A slot's header is cleared before its pixels change
/// and written again after, so a reader that sees the same header before and after reading the
/// pixels has a whole picture.
pub(crate) struct BgraRing {
    file: std::fs::File,
    path: PathBuf,
    /// Bytes of pixels one slot holds.
    capacity: usize,
    next: u64,
    seq: u64,
}

impl BgraRing {
    /// A ring whose slots each hold a picture up to `width` × `height`.
    pub(crate) fn create(width: u32, height: u32) -> io::Result<BgraRing> {
        use std::fs::OpenOptions;
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        static SWEPT: std::sync::Once = std::sync::Once::new();
        SWEPT.call_once(|| sweep_stale(&picture_dir(), std::process::id(), std::time::Duration::from_secs(600)));
        let capacity = width as usize * height as usize * 4;
        let unique = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = picture_dir().join(format!("tinyclient-play-{}-{unique}.bgra", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut options = OpenOptions::new();
        options.read(true).write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            // Pictures replaced sixty times a second stay in memory, not on the disk, and go with
            // this process however it ends. Not shared for deletion: another mediad's sweep must
            // not take the file from under a long call.
            const FILE_ATTRIBUTE_TEMPORARY: u32 = 0x100;
            const FILE_FLAG_DELETE_ON_CLOSE: u32 = 0x0400_0000;
            const FILE_SHARE_READ_WRITE: u32 = 3;
            options.attributes(FILE_ATTRIBUTE_TEMPORARY).custom_flags(FILE_FLAG_DELETE_ON_CLOSE).share_mode(FILE_SHARE_READ_WRITE);
        }
        let file = options.open(&path)?;
        if let Err(err) = file.set_len((BGRA_HEADER + capacity) as u64 * BGRA_SLOTS) {
            drop(file);
            let _ = std::fs::remove_file(&path);
            return Err(err);
        }
        Ok(BgraRing { file, path, capacity, next: 0, seq: 0 })
    }

    /// True when a `width` × `height` picture fits a slot.
    pub(crate) fn fits(&self, width: u32, height: u32) -> bool {
        width as usize * height as usize * 4 <= self.capacity
    }

    /// Writes one tightly packed BGRA8 picture into the next slot. Returns what the window is told:
    /// the descriptor (`bgra://<path>#<offset>:<width>x<height>`) and the sequence number.
    pub(crate) fn write(&mut self, bgra: &[u8], width: u32, height: u32) -> io::Result<(String, u64)> {
        use std::io::{Seek, SeekFrom, Write};
        if bgra.len() != width as usize * height as usize * 4 || !self.fits(width, height) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "the picture does not fit a slot"));
        }
        let offset = self.next * (BGRA_HEADER + self.capacity) as u64;
        self.next = (self.next + 1) % BGRA_SLOTS;
        self.seq += 1;
        self.file.seek(SeekFrom::Start(offset))?;
        self.file.write_all(&[0u8; BGRA_HEADER])?;
        self.file.write_all(bgra)?;
        self.file.seek(SeekFrom::Start(offset))?;
        self.file.write_all(&bgra_header(width, height, self.seq))?;
        Ok((format!("bgra://{}#{offset}:{width}x{height}", self.path.display()), self.seq))
    }
}

impl Drop for BgraRing {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Where the watched picture is written. The system's temporary directory on a desktop. A phone
/// app may not write there (Android's is `/data/local/tmp`), so it is the app's own data
/// directory, which the shell reading the path shares.
fn picture_dir() -> PathBuf {
    if cfg!(any(target_os = "android", target_os = "ios")) {
        let dir = protocol::support_dir().join("pictures");
        let _ = std::fs::create_dir_all(&dir);
        return dir;
    }
    std::env::temp_dir()
}

/// Removes the pictures an earlier mediad left in `dir` when it was killed or crashed: files of
/// another process that nothing has written for `quiet`. A mediad that is running writes its
/// pictures many times a second, so a file that old belongs to no call.
fn sweep_stale(dir: &std::path::Path, own: u32, quiet: std::time::Duration) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(rest) = name.to_str().and_then(|name| {
            name.strip_prefix("tinyclient-call-").filter(|rest| rest.ends_with(".jpg")).or_else(|| name.strip_prefix("tinyclient-play-").filter(|rest| rest.ends_with(".bgra")))
        }) else { continue };
        let theirs = rest.split('-').next().and_then(|pid| pid.parse::<u32>().ok()).is_some_and(|pid| pid != own);
        let old = entry.metadata().and_then(|meta| meta.modified()).is_ok_and(|at| at.elapsed().is_ok_and(|age| age >= quiet));
        if theirs && old {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// One picture on disk for the window, and the file before it gone. Decrypted video: only we may
/// read it, and a name someone else made first is not followed.
fn write_jpeg(rgb: &[u8], width: u32, height: u32, generation: u64) -> io::Result<PathBuf> {
    use std::fs::OpenOptions;
    // A local preview and the receive painters each have their own generation counter.
    // Their files must never collide: replacing either image deletes its previous file.
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let unique = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    static SWEPT: std::sync::Once = std::sync::Once::new();
    SWEPT.call_once(|| sweep_stale(&picture_dir(), std::process::id(), std::time::Duration::from_secs(600)));
    let path = picture_dir().join(format!("tinyclient-call-{}-{generation}-{unique}.jpg", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    // Buffered: the encoder writes a few bytes at a time, and each write straight to the file
    // was a system call. That made a 1080p picture cost half a second instead of 15 ms.
    let mut file = io::BufWriter::with_capacity(1 << 16, options.open(&path)?);
    let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut file, 82);
    let written = encoder.encode(rgb, width, height, image::ExtendedColorType::Rgb8).map_err(io::Error::other).and_then(|()| file.into_inner().map_err(|err| err.into_error())).and_then(|mut file| io::Write::flush(&mut file));
    if let Err(err) = written {
        let _ = std::fs::remove_file(&path);
        return Err(err);
    }
    Ok(path)
}

/// One picture for the window: a JPEG's path, or a ring slot's descriptor ([`BgraRing::write`]).
#[derive(Debug, Clone, PartialEq)]
pub struct Painted {
    pub path: PathBuf,
    pub width: u32,
    pub height: u32,
    pub generation: u64,
}

/// The GUI follows a user and media kind across receive slots. Assign the number before
/// handing the frame to a painter so a slow older job can never outrank a newer frame.
fn received_generation() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// Maximum painted dimensions for small multi-stream camera tiles.
pub const SMALL_TILE: (u32, u32) = (320, 180);

/// Scales an RGB24 buffer down to `(dst_w, dst_h)` with a box filter (see [`scale_box`]).
pub(crate) fn scale_rgb(src: &[u8], src_w: u32, src_h: u32, dst_w: u32, dst_h: u32) -> Vec<u8> {
    scale_box(src, src_w, src_h, dst_w.max(2), dst_h.max(2), 3)
}

/// Whose picture a painted one is: what the window is told with it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tag {
    pub user: String,
    pub kind: PictureKind,
    /// Small multi-stream tile: painted at most [`SMALL_TILE`] (320×180).
    pub small: bool,
}

/// How many recent JPEG files each painter keeps on disk before evicting the oldest, so the
/// GUI thread reading the previous frame never races a 60 fps deletion.
const CANVAS_RING: usize = 4;

/// The recent pictures a painter painted, cleaned up in ring order and all removed on `forget`.
#[derive(Default)]
struct Canvas {
    recent: VecDeque<PathBuf>,
}

impl Canvas {
    /// Writes the picture as `generation`, which the caller keeps unique: the window tells
    /// pictures apart by it, and so do the files.
    fn paint(&mut self, colors: &[u8], width: u32, height: u32, generation: u64) -> Option<Painted> {
        let path = write_jpeg(colors, width, height, generation).ok()?;
        self.recent.push_back(path.clone());
        while self.recent.len() > CANVAS_RING {
            if let Some(old) = self.recent.pop_front() {
                let _ = std::fs::remove_file(old);
            }
        }
        Some(Painted { path, width, height, generation })
    }

    /// All files on disk go.
    fn forget(&mut self) {
        while let Some(old) = self.recent.pop_front() {
            let _ = std::fs::remove_file(old);
        }
    }
}

/// A call that ends while a picture is on (the capture thread told to stop, with nothing turned
/// off first) leaves no picture of a screen or a face behind in the temp folder.
impl Drop for Canvas {
    fn drop(&mut self) {
        self.forget();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pictures_an_earlier_process_left_are_swept_and_nothing_else() {
        let dir = std::env::temp_dir().join(format!("tinyclient-sweep-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for name in ["tinyclient-call-7-1-0.jpg", "tinyclient-call-8-1-0.jpg", "tinyclient-call-x.jpg", "holiday.jpg"] {
            std::fs::write(dir.join(name), b"x").unwrap();
        }
        sweep_stale(&dir, 8, std::time::Duration::from_secs(3600));
        assert!(dir.join("tinyclient-call-7-1-0.jpg").exists(), "a picture still being written stays");
        sweep_stale(&dir, 8, std::time::Duration::ZERO);
        let mut left: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().map(|entry| entry.file_name().into_string().unwrap()).collect();
        left.sort();
        assert_eq!(left, ["holiday.jpg", "tinyclient-call-8-1-0.jpg", "tinyclient-call-x.jpg"]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_picture_fits_inside_the_cap_and_stays_even() {
        assert_eq!(fit(1920, 1080, 1280, 720), (1280, 720));
        assert_eq!(fit(800, 800, 1280, 720), (720, 720));
        assert_eq!(fit(100, 50, 1280, 720), (100, 50));
        let (width, height) = fit(1919, 1079, 1280, 720);
        assert_eq!(width % 2, 0);
        assert_eq!(height % 2, 0);
        assert!(width <= 1280 && height <= 720);
    }

    /// Text shrunk from 1080p to 720p: nearest-neighbour takes two rows in three, so it loses
    /// any one-pixel stroke that falls on the third.
    #[test]
    fn a_shrunken_screen_keeps_a_one_pixel_line() {
        for line in 0..6 {
            let (width, height) = (6usize, 6usize);
            let mut rgba = vec![255u8; width * height * 4];
            rgba[line * width * 4..(line + 1) * width * 4].fill(0);
            let planes = i420(&rgba, 6, 6, 4, 4, false);
            let darkest = planes.y.iter().copied().min().unwrap();
            assert!(darkest < 150, "line {line} vanished: darkest {darkest}");
        }
    }

    #[test]
    fn a_picture_at_its_own_size_is_left_exactly_as_it_is() {
        let rgba: Vec<u8> = [[0u8, 0, 0, 255], [255, 255, 255, 255]].repeat(8).concat();
        let planes = i420(&rgba, 4, 4, 4, 4, false);
        assert_eq!(planes.y[0], 16);
        assert_eq!(planes.y[1], 235);
    }

    #[test]
    fn small_tile_scaling_fits_within_320x180() {
        let (tw, th) = fit(1280, 720, SMALL_TILE.0, SMALL_TILE.1);
        assert_eq!((tw, th), (320, 180));
        let src = vec![0x7fu8; 640 * 360 * 3];
        let out = scale_rgb(&src, 640, 360, tw, th);
        assert_eq!(out.len(), (tw * th * 3) as usize);
        assert!(out.iter().all(|&b| b == 0x7f));
    }

    #[test]
    fn a_short_grab_scales_as_black_and_does_not_panic() {
        let planes = i420(&[255; 8], 4, 4, 2, 2, false);
        assert_eq!(planes.y[2], 16);
    }

    #[test]
    fn a_failed_decode_leaves_no_file_behind_and_stopping_takes_the_last_one() {
        let mut canvas = Canvas::default();
        let generation = u64::from(std::process::id()) * 1000;
        let colors = [128u8; 2 * 2 * 3];
        let first = canvas.paint(&colors, 2, 2, generation + 1).unwrap();
        assert!(first.path.exists());
        // A frame in between decoded to nothing, so its generation never reached the disk.
        let mut last = first.clone();
        for step in 1..=CANVAS_RING as u64 {
            last = canvas.paint(&colors, 2, 2, generation + 1 + step * 2).unwrap();
        }
        assert!(!first.path.exists(), "the oldest file beyond the ring went too");
        assert!(last.path.exists());
        canvas.forget();
        assert!(!last.path.exists());
    }

    #[test]
    fn independent_renderers_do_not_delete_each_others_images() {
        let mut local = Canvas::default();
        let mut remote = Canvas::default();
        let colors = [128u8; 2 * 2 * 3];
        let preview = local.paint(&colors, 2, 2, 1).unwrap();
        let received = remote.paint(&colors, 2, 2, 1).unwrap();
        assert_ne!(preview.path, received.path, "generation numbers are local to each renderer");
        local.forget();
        assert!(received.path.exists(), "removing a camera preview must not erase remote video");
        remote.forget();
    }

    #[test]
    fn a_red_pixel_is_red_in_i420_and_back_in_rgb() {
        let rgba = [255u8, 0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255];
        let planes = i420(&rgba, 2, 2, 2, 2, false);
        assert!((planes.y[0] as i16 - 81).abs() < 8, "y {}", planes.y[0]);
        assert!(planes.v[0] > 200, "v {}", planes.v[0]);
        let colors = rgb(&planes);
        assert!(colors[0] > 200 && colors[1] < 40 && colors[2] < 40, "{colors:?}");
    }

    #[test]
    fn the_pointer_is_shown_unless_a_share_asks_for_none() {
        assert!(cursor_shown(), "the default is on: viewers follow what is pointed at");
        choose_cursor(Some(false));
        assert!(!cursor_shown());
        choose_cursor(Some(true));
        assert!(cursor_shown());
        // A shell that says nothing is an older one, and leaves it shown.
        choose_cursor(None);
        assert!(cursor_shown());
    }

    #[test]
    fn camera_profile_uses_hd_on_hardware_auto_and_respects_data_saver() {
        assert_eq!(CameraProfile::resolve(CameraQuality::Auto, true), CameraProfile { max: (1280, 720), fps: 30, bps: 1_500_000 });
        assert_eq!(CameraProfile::resolve(CameraQuality::Auto, false), CameraProfile { max: (640, 360), fps: 15, bps: 500_000 });
        assert_eq!(CameraProfile::resolve(CameraQuality::Hd, false), CameraProfile { max: (1280, 720), fps: 30, bps: 1_500_000 });
        assert_eq!(CameraProfile::resolve(CameraQuality::Standard, true), CameraProfile { max: (640, 360), fps: 15, bps: 500_000 });
        assert_eq!(CameraProfile::resolve(CameraQuality::DataSaver, true), CameraProfile { max: (640, 360), fps: 15, bps: 350_000 });
    }

    #[test]
    fn mirror_rgb_horizontal_flips_rows_without_touching_vertical_order() {
        // 3x2 RGB: top row R, G, B; bottom row C, M, Y.
        let mut rgb = vec![
            255, 0, 0,   0, 255, 0,   0, 0, 255,
            0, 255, 255, 255, 0, 255, 255, 255, 0,
        ];
        mirror_rgb_horizontal(&mut rgb, 3, 2);
        assert_eq!(rgb, vec![
            0, 0, 255,   0, 255, 0,   255, 0, 0,
            255, 255, 0, 255, 0, 255, 0, 255, 255,
        ]);
    }

    #[test]
    fn background_blur_softens_corners_while_keeping_portrait_center_sharp() {
        let (w, h) = (32u32, 32u32);
        let mut pixels = vec![0u8; (w * h * 4) as usize];
        // Checkerboard everywhere so blur averages high-contrast pixels toward mid-gray. Its cells
        // are 4 px, the blur's own downscale step: one sample per cell, so it sees both colours.
        for y in 0..h {
            for x in 0..w {
                let v = if (x / 4 + y / 4) % 2 == 0 { 255 } else { 0 };
                let p = ((y * w + x) * 4) as usize;
                pixels[p] = v;
                pixels[p + 1] = v;
                pixels[p + 2] = v;
                pixels[p + 3] = 255;
            }
        }
        let center_idx = ((17 * w + 16) * 4) as usize;
        let center_before = pixels[center_idx];
        let mut frame = Rgba { width: w, height: h, pixels, bgra: false };
        apply_background_blur(&mut frame);
        assert_eq!(frame.pixels[center_idx], center_before, "portrait center remains sharp");
        // The top-left corner was 255 beside 0 cells; blur moves it off the extreme.
        let corner = frame.pixels[0];
        assert!(corner > 0 && corner < 255, "corner pixel should be softened, got {corner}");
    }

    /// A 4x2 picture of arbitrary colours, in I420 planes (and, below, the same bytes as NV12).
    fn sample_planes() -> Planes {
        Planes { width: 4, height: 2, y: vec![81, 81, 145, 145, 41, 41, 235, 235], u: vec![90, 240], v: vec![240, 110] }
    }

    #[test]
    fn i420_and_nv12_to_bgra_match_the_rgb_conversion() {
        let planes = sample_planes();
        let rgb24 = rgb(&planes);
        let expect: Vec<u8> = rgb24.chunks_exact(3).flat_map(|px| [px[2], px[1], px[0], 255]).collect();
        assert_eq!(planes_to_bgra(&planes).unwrap(), expect);
        let mut nv12 = planes.y.clone();
        for (u, v) in planes.u.iter().zip(&planes.v) {
            nv12.extend_from_slice(&[*u, *v]);
        }
        assert_eq!(nv12_to_bgra(&nv12, 4, 2).unwrap(), expect);
        assert!(nv12_to_bgra(&nv12[..nv12.len() - 1], 4, 2).is_none(), "a short picture is refused, not read past");
        assert!(i420_to_bgra(&planes.y, &planes.u[..1], &planes.v, (4, 2, 2), 4, 2).is_none());
    }

    #[test]
    fn a_picture_of_odd_width_has_its_last_column() {
        let nv12 = [&[235u8; 3 * 2][..], &[128; 4]].concat();
        assert_eq!(nv12_to_bgra(&nv12, 3, 2).unwrap(), [255; 3 * 2 * 4]);
        assert_eq!(i420_to_bgra(&nv12[..6], &[128; 2], &[128; 2], (3, 2, 2), 3, 2).unwrap(), [255; 3 * 2 * 4]);
    }

    #[test]
    fn a_strided_i420_picture_skips_its_padding() {
        let (y, u, v) = (vec![16, 16, 99, 99, 16, 16, 99, 99], vec![128, 99], vec![128, 99]);
        let packed = i420_to_bgra(&y, &u, &v, (4, 2, 2), 2, 2).unwrap();
        assert_eq!(packed.len(), 2 * 2 * 4);
        assert!(packed.chunks_exact(4).all(|px| px == [0, 0, 0, 255]), "limited-range black, padding never read");
    }

    /// A one-pixel line shrunk by a box filter keeps its weight in whichever row it falls, and a
    /// flat picture stays flat.
    #[test]
    fn the_box_scaler_keeps_thin_lines_and_flat_colour() {
        for line in 0..6 {
            let mut bgra = vec![255u8; 6 * 6 * 4];
            bgra[line * 6 * 4..(line + 1) * 6 * 4].fill(0);
            let out = scale_bgra(&bgra, 6, 6, 4, 4);
            assert_eq!(out.len(), 4 * 4 * 4);
            assert!(out.iter().step_by(4).copied().min().unwrap() < 200, "line {line} vanished");
        }
        let flat = scale_bgra(&vec![0x7f; 1920 * 1080 * 4], 1920, 1080, 1280, 720);
        assert_eq!(flat.len(), 1280 * 720 * 4);
        assert!(flat.iter().all(|&b| b == 0x7f));
        assert_eq!(scale_bgra(&[1, 2, 3, 4], 1, 1, 2, 2), [1, 2, 3, 4].repeat(4), "a larger target repeats pixels");
    }

    #[test]
    fn the_bgra_ring_writes_whole_slots_in_turn_and_removes_its_file() {
        let mut ring = BgraRing::create(4, 2).unwrap();
        let mut slots = Vec::new();
        for n in 0..4u8 {
            let bgra = vec![n + 1; 4 * 2 * 4];
            let (descriptor, seq) = ring.write(&bgra, 4, 2).unwrap();
            assert_eq!(seq, u64::from(n) + 1);
            let (path, at) = descriptor.strip_prefix("bgra://").unwrap().rsplit_once('#').unwrap();
            let (offset, size) = at.split_once(':').unwrap();
            assert_eq!(size, "4x2");
            let bytes = std::fs::read(path).unwrap();
            let offset: usize = offset.parse().unwrap();
            assert_eq!(parse_bgra_header(&bytes[offset..]), Some((4, 2, seq)));
            assert_eq!(&bytes[offset + BGRA_HEADER..offset + BGRA_HEADER + 32], &bgra[..]);
            slots.push((path.to_owned(), offset));
        }
        assert_eq!(slots[0].1, slots[3].1, "the fourth picture takes the first slot again");
        assert_ne!(slots[0].1, slots[1].1);
        assert!(ring.write(&[0; 4], 1, 1).is_ok() && ring.write(&vec![0; 9 * 4], 9, 1).is_err(), "a picture past the slot is refused");
        assert!(ring.write(&[0; 3], 1, 1).is_err(), "a short buffer is refused");
        assert!(std::path::Path::new(&slots[0].0).exists());
        drop(ring);
        assert!(!std::path::Path::new(&slots[0].0).exists());
        assert_eq!(parse_bgra_header(&bgra_header(0, 2, 1)), None);
        assert_eq!(parse_bgra_header(&[0; BGRA_HEADER]), None, "a slot being rewritten reads as empty");
    }
}
