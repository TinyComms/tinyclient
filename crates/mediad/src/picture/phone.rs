//! A phone's pictures, through the registered `platform`: its camera and screen deliver frames
//! to a sink that keeps the newest one, and its H.264 encoders and decoder code them. The capture
//! thread pulls a frame at 15 a second exactly as on a desktop, so `video` does not know which it
//! has. Built on every target so host tests drive it with `platform::fake`; only phones use it
//! as `picture::Outgoing` and `picture::Incoming`.
//!
//! A platform's encoder takes its bitrate when it is made, so a track's `Ask::bps` here only says
//! whether it runs: it stops or starts as on a desktop, and spends its full rate while it does.

use super::convert::{nv12, planes};
use super::{fit, rgb, scale_rgb, Ask, Canvas, Encoded, Painted, Planes, Tag, CAMERA_HIGH, CAMERA_HIGH_BPS, CAMERA_LOW, CAMERA_LOW_BPS, CODEC_LATER, SMALL_TILE};
use crate::platform::{self, CameraRequest, EncoderConfig, Facing, FrameSink, H264Decoder, H264Encoder, Permission, Platform, VideoFrame};
use std::sync::{Arc, Mutex};

const FPS: u32 = 15;

/// A capture running on the platform, and the newest frame it delivered.
struct Capture {
    platform: Arc<dyn Platform>,
    newest: Arc<Mutex<Option<VideoFrame>>>,
    camera: bool,
}

impl Capture {
    fn sink(newest: &Arc<Mutex<Option<VideoFrame>>>) -> FrameSink {
        let newest = newest.clone();
        Arc::new(move |frame: VideoFrame| {
            if frame.is_whole() {
                *newest.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(frame);
            }
        })
    }

    fn camera(platform: Arc<dyn Platform>) -> Result<Capture, String> {
        platform.request_permission(Permission::Camera)?;
        let newest = Arc::default();
        let request = CameraRequest { facing: Facing::Front, width: CAMERA_HIGH.0, height: CAMERA_HIGH.1, fps: FPS };
        platform.start_camera(request, Capture::sink(&newest))?;
        Ok(Capture { platform, newest, camera: true })
    }

    fn screen(platform: Arc<dyn Platform>) -> Result<Capture, String> {
        let newest = Arc::default();
        platform.start_screen_share(Capture::sink(&newest))?;
        Ok(Capture { platform, newest, camera: false })
    }

    /// The newest frame, or "later" while none has come yet (a camera warming up).
    fn frame(&self) -> Result<VideoFrame, String> {
        self.newest.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone().ok_or_else(|| CODEC_LATER.to_owned())
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        if self.camera {
            self.platform.stop_camera();
        } else {
            self.platform.stop_screen_share();
        }
    }
}

/// One encoder at the size, bitrate, and frame rate it was made for.
struct Coded {
    encoder: Box<dyn H264Encoder>,
    width: u32,
    height: u32,
    bps: u32,
    fps: u32,
}

/// The size, bitrate, and frame rate a layer is coded at, an encoder kept while they stay.
fn coded<'a>(slot: &'a mut Option<Coded>, platform: &dyn Platform, width: u32, height: u32, bps: u32, fps: u32, screen: bool) -> Result<&'a mut Coded, String> {
    if !slot.as_ref().is_some_and(|coded| coded.width == width && coded.height == height && coded.bps == bps && coded.fps == fps) {
        let config = EncoderConfig { width, height, bitrate_bps: bps, fps, screen };
        *slot = Some(Coded { encoder: platform.h264_encoder(config)?, width, height, bps, fps });
    }
    Ok(slot.as_mut().expect("just made"))
}

/// Encodes one layer. An encoder that holds the frame for now is "later", which the call skips.
fn encode(coded: &mut Coded, planes: &Planes, key: bool) -> Result<Encoded, String> {
    let bytes = coded.encoder.encode(&nv12(planes), key)?;
    if bytes.is_empty() {
        return Err(CODEC_LATER.to_owned());
    }
    Ok(Encoded { bytes, key, at: None })
}

/// The encoders and the captures of what a call sends. Built on the first picture.
#[derive(Default)]
pub struct Outgoing {
    share: Option<Coded>,
    high: Option<Coded>,
    low: Option<Coded>,
    camera: Option<Capture>,
    screen: Option<Capture>,
}

impl Outgoing {
    /// One share frame, or why the screen could not be read.
    pub fn share(&mut self, ask: Ask) -> Result<Encoded, String> {
        let platform = platform::required()?;
        if self.screen.is_none() {
            self.screen = Some(Capture::screen(platform.clone())?);
        }
        let grabbed = self.screen.as_ref().expect("just started").frame()?;
        let quality = super::phone_share_quality();
        let (width, height) = fit(grabbed.width, grabbed.height, quality.max.0, quality.max.1);
        let picture = planes(&grabbed, width, height);
        encode(coded(&mut self.share, &*platform, width, height, quality.bps, quality.fps, true)?, &picture, ask.key)
    }

    /// The camera's two layers, high then low, or why the camera could not be read. A layer with
    /// no `Ask` is stopped: nothing is spent on it and it comes back empty.
    pub fn camera(&mut self, high: Option<Ask>, low: Option<Ask>) -> Result<(Encoded, Encoded), String> {
        let platform = platform::required()?;
        if self.camera.is_none() {
            self.camera = Some(Capture::camera(platform.clone())?);
        }
        let grabbed = self.camera.as_ref().expect("just started").frame()?;
        let (hw, hh) = fit(grabbed.width, grabbed.height, CAMERA_HIGH.0, CAMERA_HIGH.1);
        let (lw, lh) = fit(grabbed.width, grabbed.height, CAMERA_LOW.0, CAMERA_LOW.1);
        let high = match high {
            Some(ask) => encode(coded(&mut self.high, &*platform, hw, hh, CAMERA_HIGH_BPS, FPS, false)?, &planes(&grabbed, hw, hh), ask.key)?,
            None => Encoded::default(),
        };
        let low = match low {
            Some(ask) => encode(coded(&mut self.low, &*platform, lw, lh, CAMERA_LOW_BPS, FPS, false)?, &planes(&grabbed, lw, lh), ask.key)?,
            None => Encoded::default(),
        };
        Ok((high, low))
    }

    /// A phone paints no preview of its own camera or share for its call screen, so `Source` has
    /// nothing to take from it.
    pub fn self_view(&mut self) -> Option<Painted> {
        None
    }

    pub fn share_view(&mut self) -> Option<Painted> {
        None
    }

    pub fn take_camera_wait(&mut self) -> std::time::Duration {
        std::time::Duration::ZERO
    }

    /// The button is off: a phone's camera light goes off with it.
    pub fn close_camera(&mut self) {
        self.camera = None;
        self.high = None;
        self.low = None;
    }

    /// The share is off: the platform's capture stops.
    pub fn close_share(&mut self) {
        self.screen = None;
        self.share = None;
    }
}

enum ActiveDecoder {
    H264(Box<dyn H264Decoder>),
    Vp8(crate::vp8::Vp8Decoder),
    Av1(crate::av1::Av1Decoder),
}

/// The one decoder a call holds, and the picture it last painted.
#[derive(Default)]
pub struct Incoming {
    decoder: Option<ActiveDecoder>,
    canvas: Canvas,
    /// Painted at once, taken by `painted`.
    pending: Vec<(Tag, Painted)>,
}

impl Incoming {
    /// Drops a decoder whose sender changed, so the next frame starts from a keyframe.
    pub fn reset(&mut self) {
        self.decoder = None;
    }

    fn paint_rgb(&mut self, mut colors: Vec<u8>, mut width: u32, mut height: u32, tag: Tag) {
        if tag.small && (width > SMALL_TILE.0 || height > SMALL_TILE.1) {
            let (tw, th) = fit(width, height, SMALL_TILE.0, SMALL_TILE.1);
            colors = scale_rgb(&colors, width, height, tw, th);
            (width, height) = (tw, th);
        }
        if let Some(painted) = self.canvas.paint(&colors, width, height, super::received_generation()) {
            self.pending.push((tag, painted));
        }
    }

    /// Decodes one received frame (`H264`, `Vp8`, or `Av1`), and paints it if `paint`. Every frame
    /// goes through the decoder, painted or not: the next one is built on it. `Err` means it did
    /// not decode; `Ok(())` with no pending entry means there was nothing to paint.
    #[allow(clippy::result_unit_err)]
    pub fn decode(&mut self, codec: crate::video::VideoCodec, data: &[u8], paint: Option<Tag>) -> Result<(), ()> {
        let matches_codec = match (&self.decoder, codec) {
            (Some(ActiveDecoder::H264(_)), crate::video::VideoCodec::H264) => true,
            (Some(ActiveDecoder::Vp8(_)), crate::video::VideoCodec::Vp8) => true,
            (Some(ActiveDecoder::Av1(_)), crate::video::VideoCodec::Av1) => true,
            _ => false,
        };
        if !matches_codec {
            self.decoder = match codec {
                crate::video::VideoCodec::H264 => platform::get().ok_or(())?.h264_decoder().ok().map(ActiveDecoder::H264),
                crate::video::VideoCodec::Vp8 => Some(ActiveDecoder::Vp8(crate::vp8::Vp8Decoder::new())),
                crate::video::VideoCodec::Av1 => crate::av1::Av1Decoder::new().ok().map(ActiveDecoder::Av1),
            };
        }
        match self.decoder.as_mut().ok_or(())? {
            ActiveDecoder::H264(decoder) => {
                let Some(decoded) = decoder.decode(data).map_err(|_| ())? else {
                    return Ok(());
                };
                let Some(tag) = paint.filter(|_| decoded.width != 0 && decoded.height != 0) else {
                    return Ok(());
                };
                let (width, height) = (decoded.width & !1, decoded.height & !1);
                let colors = rgb(&planes(&decoded, width, height));
                self.paint_rgb(colors, width, height, tag);
            }
            ActiveDecoder::Vp8(decoder) => {
                let Some(decoded) = decoder.decode(data)? else {
                    return Ok(());
                };
                let Some(tag) = paint else {
                    return Ok(());
                };
                let (width, height) = (decoded.width as u32, decoded.height as u32);
                self.paint_rgb(rgb(&decoded), width, height, tag);
            }
            ActiveDecoder::Av1(decoder) => {
                let Some(decoded) = decoder.decode(data)? else {
                    return Ok(());
                };
                let Some(tag) = paint else {
                    return Ok(());
                };
                let (width, height) = (decoded.width as u32, decoded.height as u32);
                self.paint_rgb(rgb(&decoded), width, height, tag);
            }
        }
        Ok(())
    }

    /// The pictures painted since this was last asked.
    pub fn painted(&mut self) -> Vec<(Tag, Painted)> {
        std::mem::take(&mut self.pending)
    }

    /// The file on disk goes.
    pub fn forget(&mut self) {
        self.canvas.forget();
    }
}

/// A phone's share is the system's own picker's: nothing here to choose.
pub fn choose_screen(_id: Option<String>) {}

/// A phone lists nothing: the system asks what to share.
pub fn screens(_folder: Option<&std::path::Path>) -> Vec<protocol::ScreenSource> {
    Vec::new()
}

/// Whether the screen can be shared, before the button claims it: a platform that shares.
pub fn probe_screen() -> Result<(), String> {
    platform::required().map(|_| ())
}

/// Whether a camera can be used, before the button claims it: asks for the permission.
pub fn probe_camera() -> Result<(), String> {
    platform::required()?.request_permission(Permission::Camera)
}

/// Nothing is fetched on a phone: its codecs are the platform's.
pub fn warm() {}

/// Nothing is fetched on a phone.
pub fn retry_codec() {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::picture::SHARE_BPS;
    use crate::platform::fake::FakePlatform;
    use std::time::{Duration, Instant};

    /// Pulls as the call loop does until a capture has delivered.
    fn until<T>(mut pull: impl FnMut() -> Result<T, String>) -> T {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match pull() {
                Ok(value) => return value,
                Err(words) if words == CODEC_LATER && Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
                Err(words) => panic!("{words}"),
            }
        }
    }

    #[test]
    fn moving_a_phone_feed_to_a_fresh_decoder_keeps_generations_in_order() {
        let (mut tile, mut stage) = (Incoming::default(), Incoming::default());
        let tag = Tag { user: "ada".into(), kind: protocol::PictureKind::Camera, small: true };
        for _ in 0..3 {
            tile.paint_rgb(vec![0; 12], 2, 2, tag.clone());
        }
        let last = tile.painted().pop().unwrap().1.generation;
        stage.paint_rgb(vec![0; 12], 2, 2, Tag { small: false, ..tag });
        assert!(stage.painted().pop().unwrap().1.generation > last);
        tile.forget();
        stage.forget();
    }

    #[test]
    fn the_camera_and_the_screen_go_through_the_platform_and_come_back_as_a_picture() {
        let fake = Arc::new(FakePlatform::default());
        platform::register(fake.clone());
        let mut outgoing = Outgoing::default();
        let mut incoming = Incoming::default();
        let ask = Ask { key: true, ..Ask::default() };

        // Camera: asked for permission and the 640×360 front camera, coded in two layers.
        let (high, low) = until(|| outgoing.camera(Some(ask), Some(ask)));
        assert_eq!(*fake.log.permissions.lock().unwrap(), [Permission::Camera]);
        assert_eq!(fake.log.cameras.lock().unwrap()[0], CameraRequest { facing: Facing::Front, width: 640, height: 360, fps: 15 });
        let configs = fake.log.encoders.lock().unwrap().clone();
        assert_eq!(
            configs.iter().map(|c| (c.width, c.height, c.bitrate_bps, c.fps, c.screen)).collect::<Vec<_>>(),
            [(640, 360, CAMERA_HIGH_BPS, 15, false), (320, 180, CAMERA_LOW_BPS, 15, false)]
        );
        assert!(fake.camera_on());

        // What a peer sends back decodes, through the platform's decoder, into a JPEG.
        let tag = Tag { user: "ada".into(), kind: protocol::PictureKind::Camera, small: false };
        incoming.decode(crate::video::VideoCodec::H264, &high.bytes, Some(tag.clone())).expect("the high layer decodes");
        let (_, painted) = incoming.painted().pop().expect("painted");
        assert_eq!((painted.width, painted.height), (640, 360));
        assert!(std::fs::metadata(&painted.path).unwrap().len() > 0);
        incoming.decode(crate::video::VideoCodec::H264, &low.bytes, Some(tag)).expect("the low layer decodes");
        let (_, smaller) = incoming.painted().pop().expect("painted");
        assert_eq!((smaller.width, smaller.height), (320, 180));
        incoming.forget();
        assert!(!smaller.path.exists());

        // A layer with no `Ask` is stopped.
        let (_, stopped) = until(|| outgoing.camera(Some(ask), None));
        assert!(stopped.bytes.is_empty());

        // The button off: the platform's camera stops.
        outgoing.close_camera();
        assert!(!fake.camera_on());

        // Share: the 1920×1080 screen fitted inside 1280×720, coded as screen content.
        let shared = until(|| outgoing.share(ask));
        assert!(fake.screen_on());
        let last = *fake.log.encoders.lock().unwrap().last().unwrap();
        assert_eq!((last.width, last.height, last.bitrate_bps, last.screen), (1280, 720, SHARE_BPS, true));
        assert!(!shared.bytes.is_empty());
        outgoing.close_share();
        assert!(!fake.screen_on());
        until(|| outgoing.share(ask));
        assert!(fake.screen_on(), "asked again, it starts again");
        drop(outgoing);
        assert!(!fake.screen_on(), "dropping the call's pictures stops the share");
    }
}
