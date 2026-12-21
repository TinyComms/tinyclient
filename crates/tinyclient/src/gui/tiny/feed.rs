//! The picture being watched. mediad writes each frame as a JPEG (pixels would not fit through
//! chatd's frames, which also carry every other change), and each gets a path of its own. Drawn
//! by path, GPUI keeps every one of them until told otherwise, as much as 37 MB a second at
//! 720p. So a frame is read off the main thread into one [`RenderImage`], drawn by that image,
//! and let go of as soon as the next one is in. A frame that comes while one is being read is
//! only remembered, so a window that cannot keep up skips frames and does not queue them.

use crate::gui::state::Shell;
use gpui::{Context, RenderImage};
use image::RgbaImage;
use protocol::{Call, PictureKind};
use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

/// What the picture's frames are doing, whatever `I` holds a frame.
pub(in crate::gui) struct Feed<I> {
    shown: Option<I>,
    /// The newest frame chatd told of: its generation and file.
    newest: Option<(u64, String)>,
    /// The generation being read now.
    reading: Option<u64>,
}

impl<I> Default for Feed<I> {
    fn default() -> Self {
        Feed {
            shown: None,
            newest: None,
            reading: None,
        }
    }
}

impl<I> Feed<I> {
    pub(in crate::gui) fn shown(&self) -> Option<&I> {
        self.shown.as_ref()
    }

    /// chatd says this is the picture now. What comes back is the file to start reading, and a
    /// frame that came off the screen.
    fn offer(&mut self, picture: Option<(u64, String)>) -> (Option<(u64, String)>, Option<I>) {
        let Some(picture) = picture else {
            self.newest = None;
            self.reading = None;
            return (None, self.shown.take());
        };
        if self
            .newest
            .as_ref()
            .is_some_and(|(generation, _)| picture.0 <= *generation)
        {
            return (None, None);
        }
        self.newest = Some(picture);
        (self.next(), None)
    }

    /// A read finished. What comes back is the frame it replaced, or itself if nobody wants it
    /// any more, and the next file to read.
    fn landed(&mut self, generation: u64, image: Option<I>) -> (Option<I>, Option<(u64, String)>) {
        // The user can stop and resume (or change sources) while a JPEG is being decoded.
        // A completion from the previous feed must not paint over the new one.
        if self.reading != Some(generation) {
            return (image, None);
        }
        self.reading = None;
        let wanted = self.newest.is_some();
        let gone = match image {
            Some(image) if wanted => self.shown.replace(image),
            image => image,
        };
        if self
            .newest
            .as_ref()
            .is_some_and(|(newest, _)| *newest == generation)
        {
            return (gone, None);
        }
        (gone, self.next())
    }

    fn next(&mut self) -> Option<(u64, String)> {
        if self.reading.is_some() {
            return None;
        }
        let newest = self.newest.clone()?;
        self.reading = Some(newest.0);
        Some(newest)
    }
}

/// A JPEG as the BGRA GPUI draws.
fn bgra(jpeg: &[u8]) -> Option<RgbaImage> {
    let mut pixels = image::load_from_memory_with_format(jpeg, image::ImageFormat::Jpeg)
        .ok()?
        .into_rgba8();
    for pixel in pixels.chunks_exact_mut(4) {
        pixel.swap(0, 2);
    }
    Some(pixels)
}

/// One frame from its file. mediad removes a file once the next is written, so one the window
/// fell behind on may be gone, and the newer one is on its way.
fn frame(path: &Path) -> Option<Arc<RenderImage>> {
    let pixels = bgra(&std::fs::read(path).ok()?)?;
    Some(Arc::new(RenderImage::new(vec![image::Frame::new(pixels)])))
}

/// Which of the three feeds: the picture being watched, my own camera, or my own share.
#[derive(Clone, Copy)]
pub(in crate::gui) enum Which {
    Mine,
    Screen,
}

/// The frame a call names for each feed: its generation and file.
pub(in crate::gui) fn named(call: Option<&Call>) -> [(Which, Option<(u64, String)>); 2] {
    let frame = |picture: Option<&protocol::CallPicture>| picture.map(|picture| (picture.generation, picture.path.clone()));
    [
        (Which::Mine, frame(call.and_then(|call| call.self_view.as_ref()))),
        (Which::Screen, frame(call.and_then(|call| call.share_view.as_ref()))),
    ]
}

impl Shell {
    fn feed_of(&mut self, which: Which) -> &mut Feed<Arc<RenderImage>> {
        match which {
            Which::Mine => &mut self.call_state.self_feed,
            Which::Screen => &mut self.call_state.screen_feed,
        }
    }

    /// The call changed: the frames it names are read, and ones no longer named are let go.
    pub(in crate::gui) fn feed_follow(&mut self, call: Option<&Call>, cx: &mut Context<Self>) {
        for (which, picture) in named(call) {
            let (read, gone) = self.feed_of(which).offer(picture);
            if let Some(gone) = gone {
                cx.drop_image(gone, None);
                cx.notify();
                self.call_refresh_popout(cx);
            }
            if let Some(read) = read {
                self.feed_read(which, read, cx);
            }
        }
        // Multi-stream pictures keyed by `(user_id, kind)`.
        let mut active: HashSet<(String, PictureKind)> = HashSet::new();
        let mut to_read: Vec<((String, PictureKind), (u64, String))> = Vec::new();
        let mut dropped: Vec<Arc<RenderImage>> = Vec::new();
        if let Some(call) = call {
            // A legacy primary picture is often also listed among the video slots. Decode it
            // just once, and never display a previous slot owner's last frame under a new name.
            for pic in call.pictures.iter().chain(&call.picture) {
                if pic.path.is_empty() {
                    continue;
                }
                let key = (pic.user_id.clone(), pic.kind);
                if !active.insert(key.clone()) {
                    continue;
                }
                let feed = self.call_state.feeds.entry(key.clone()).or_default();
                let (read, gone) = feed.offer(Some((pic.generation, pic.path.clone())));
                if let Some(gone) = gone {
                    dropped.push(gone);
                }
                if let Some(read) = read {
                    to_read.push((key, read));
                }
            }
        }
        let stale: Vec<(String, PictureKind)> = self
            .call_state
            .feeds
            .keys()
            .filter(|key| !active.contains(*key))
            .cloned()
            .collect();
        for key in stale {
            if let Some(mut feed) = self.call_state.feeds.remove(&key) {
                let (_, gone) = feed.offer(None);
                if let Some(gone) = gone {
                    dropped.push(gone);
                }
            }
        }
        if !dropped.is_empty() {
            for gone in dropped {
                cx.drop_image(gone, None);
            }
            self.call_refresh_popout(cx);
            cx.notify();
        }
        for (key, read) in to_read {
            self.feed_read_key(key, read, cx);
        }
    }

    fn feed_read_key(
        &mut self,
        key: (String, PictureKind),
        (generation, path): (u64, String),
        cx: &mut Context<Self>,
    ) {
        cx.spawn(async move |this, cx| {
            let image = cx
                .background_executor()
                .spawn(async move { frame(Path::new(&path)) })
                .await;
            let _ = this.update(cx, |this, cx| {
                let Some(feed) = this.call_state.feeds.get_mut(&key) else {
                    if let Some(image) = image {
                        cx.drop_image(image, None);
                    }
                    return;
                };
                let (gone, next) = feed.landed(generation, image);
                if let Some(gone) = gone {
                    cx.drop_image(gone, None);
                }
                this.call_refresh_popout(cx);
                cx.notify();
                if let Some(next) = next {
                    this.feed_read_key(key, next, cx);
                }
            });
        })
        .detach();
    }

    fn feed_read(&mut self, which: Which, (generation, path): (u64, String), cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let image = cx
                .background_executor()
                .spawn(async move { frame(Path::new(&path)) })
                .await;
            let _ = this.update(cx, |this, cx| {
                let (gone, next) = this.feed_of(which).landed(generation, image);
                if let Some(gone) = gone {
                    cx.drop_image(gone, None);
                }
                cx.notify();
                this.call_refresh_popout(cx);
                if let Some(next) = next {
                    this.feed_read(which, next, cx);
                }
            });
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(generation: u64) -> Option<(u64, String)> {
        Some((generation, format!("{generation}.jpg")))
    }

    #[test]
    fn each_new_frame_lets_go_of_the_one_before_it() {
        let mut feed = Feed::<u64>::default();
        assert_eq!(feed.offer(at(1)), (at(1), None));
        assert_eq!(feed.landed(1, Some(1)), (None, None));
        assert_eq!(feed.shown(), Some(&1));
        assert_eq!(feed.offer(at(2)), (at(2), None));
        assert_eq!(
            feed.landed(2, Some(2)),
            (Some(1), None),
            "frame 1 is released"
        );
        assert_eq!(feed.shown(), Some(&2));
    }

    #[test]
    fn frames_that_come_during_a_read_are_skipped_to_the_newest() {
        let mut feed = Feed::<u64>::default();
        assert_eq!(feed.offer(at(1)), (at(1), None));
        assert_eq!(feed.offer(at(2)), (None, None), "one read at a time");
        assert_eq!(feed.offer(at(3)), (None, None));
        assert_eq!(feed.landed(1, Some(1)), (None, at(3)), "2 was never read");
        assert_eq!(feed.landed(3, Some(3)), (Some(1), None));
    }

    #[test]
    fn a_frame_that_could_not_be_read_keeps_the_one_on_screen() {
        let mut feed = Feed::<u64>::default();
        feed.offer(at(1));
        feed.landed(1, Some(1));
        feed.offer(at(2));
        assert_eq!(feed.landed(2, None), (None, None));
        assert_eq!(feed.shown(), Some(&1));
    }

    #[test]
    fn stopping_releases_the_frame_and_one_still_being_read() {
        let mut feed = Feed::<u64>::default();
        feed.offer(at(1));
        feed.landed(1, Some(1));
        feed.offer(at(2));
        assert_eq!(feed.offer(None), (None, Some(1)));
        assert_eq!(feed.shown(), None);
        assert_eq!(
            feed.landed(2, Some(2)),
            (Some(2), None),
            "nobody wants it any more"
        );
        assert_eq!(feed.shown(), None);
    }

    #[test]
    fn a_late_image_after_restart_cannot_replace_the_new_feed() {
        let mut feed = Feed::<u64>::default();
        feed.offer(at(7));
        feed.offer(None);
        assert_eq!(feed.offer(at(8)), (at(8), None));
        assert_eq!(feed.landed(7, Some(7)), (Some(7), None));
        assert_eq!(feed.shown(), None);
        assert_eq!(feed.landed(8, Some(8)), (None, None));
        assert_eq!(feed.shown(), Some(&8));
    }

    #[test]
    fn a_jpeg_arrives_as_bgra() {
        let mut jpeg = Vec::new();
        let red = image::RgbImage::from_pixel(16, 16, image::Rgb([250, 0, 0]));
        red.write_to(
            &mut std::io::Cursor::new(&mut jpeg),
            image::ImageFormat::Jpeg,
        )
        .unwrap();
        let pixels = bgra(&jpeg).unwrap();
        let pixel = pixels.get_pixel(8, 8).0;
        assert!(
            pixel[2] > 200 && pixel[0] < 60,
            "red is in the third byte: {pixel:?}"
        );
        assert!(bgra(b"not a jpeg").is_none());
    }
}
