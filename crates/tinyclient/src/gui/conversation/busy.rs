//! When the open conversation shows that it is waiting on data.
//!
//! The pane is waiting while a page of history is on its way, a file it drew is not on disk
//! yet, or it has no messages at all, which is how a conversation opened for the first time
//! looks while chatd fetches its history from the network. Most waits are over in a few milliseconds, and a mark that flashed for each would be
//! noise, so it appears only after a wait has lasted [`DELAY`], stays [`HOLD`] once it has, and
//! gives up after [`GIVE_UP`] so a file that never lands cannot leave it on for good.

use std::time::{Duration, Instant};

use super::icons::{icon, Icon};
use crate::gui::theme;
use gpui::{div, prelude::*, px, radians, Animation, AnimationExt, Div, Stateful, Transformation};

/// How long a wait goes on before the mark shows.
pub const DELAY: Duration = Duration::from_millis(400);
/// The least time the mark stays once shown, so it never strobes.
pub const HOLD: Duration = Duration::from_millis(600);
/// How long one wait may keep the mark up.
pub const GIVE_UP: Duration = Duration::from_secs(15);

/// The mark: a small arc turning in the strip under the last message, above the composer, at the
/// left, in line with the messages' text. It takes no room, so nothing moves when it comes and goes. Under Reduce Motion GPUI
/// draws its first frame, so it holds still.
pub fn mark() -> Stateful<Div> {
    let arc = icon(Icon::Loader, 24., theme::text_faint()).with_animation(
        "busy-mark-turning",
        Animation::new(Duration::from_millis(900)).repeat(),
        |arc, turned| arc.with_transformation(Transformation::rotate(radians(turned * std::f32::consts::TAU))),
    );
    crate::gui::components::spoken(gpui::Role::Status, "Loading").absolute().bottom(px(0.)).left(px(theme::PANE_PAD)).child(arc)
}

#[derive(Default)]
pub struct Busy {
    /// When the wait now going on began.
    since: Option<Instant>,
    /// When the mark appeared for it.
    shown: Option<Instant>,
}

/// What to draw now, and when to look again.
pub struct Verdict {
    pub visible: bool,
    pub wake: Option<Duration>,
}

impl Busy {
    /// `waiting` is whether the pane is waiting on anything at `now`.
    pub fn observe(&mut self, waiting: bool, now: Instant) -> Verdict {
        if !waiting {
            self.since = None;
            return match self.shown {
                Some(shown) if now.saturating_duration_since(shown) < HOLD => {
                    Verdict { visible: true, wake: Some(HOLD - now.saturating_duration_since(shown)) }
                }
                _ => {
                    self.shown = None;
                    Verdict { visible: false, wake: None }
                }
            };
        }
        let since = *self.since.get_or_insert(now);
        let waited = now.saturating_duration_since(since);
        if waited >= GIVE_UP {
            self.shown = None;
            return Verdict { visible: false, wake: None };
        }
        if waited < DELAY {
            return Verdict { visible: false, wake: Some(DELAY - waited) };
        }
        self.shown.get_or_insert(now);
        Verdict { visible: true, wake: Some(GIVE_UP - waited) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(start: Instant, millis: u64) -> Instant {
        start + Duration::from_millis(millis)
    }

    #[test]
    fn a_short_wait_never_shows_the_mark() {
        let start = Instant::now();
        let mut busy = Busy::default();
        let first = busy.observe(true, start);
        assert!(!first.visible);
        assert_eq!(first.wake, Some(DELAY));
        assert!(!busy.observe(true, at(start, 300)).visible);
        assert!(!busy.observe(false, at(start, 350)).visible);
    }

    #[test]
    fn a_long_wait_shows_it_after_the_delay_and_it_stays_the_hold_after_the_wait_ends() {
        let start = Instant::now();
        let mut busy = Busy::default();
        busy.observe(true, start);
        assert!(busy.observe(true, at(start, 400)).visible, "shown once the wait has lasted the delay");
        let after = busy.observe(false, at(start, 500));
        assert!(after.visible, "kept for the hold even though the wait is over");
        assert_eq!(after.wake, Some(Duration::from_millis(500)));
        assert!(!busy.observe(false, at(start, 1_000)).visible);
    }

    #[test]
    fn a_wait_that_never_ends_gives_up_and_the_next_wait_starts_over() {
        let start = Instant::now();
        let mut busy = Busy::default();
        busy.observe(true, start);
        assert!(busy.observe(true, at(start, 5_000)).visible);
        assert!(!busy.observe(true, at(start, 15_000)).visible, "given up");
        assert!(!busy.observe(true, at(start, 25_000)).visible, "and stays given up");
        busy.observe(false, at(start, 26_000));
        assert!(!busy.observe(true, at(start, 26_100)).visible, "a new wait waits for the delay again");
        assert!(busy.observe(true, at(start, 26_600)).visible);
    }

    #[test]
    fn a_wait_that_stops_and_starts_again_restarts_the_delay() {
        let start = Instant::now();
        let mut busy = Busy::default();
        busy.observe(true, start);
        busy.observe(false, at(start, 200));
        assert!(!busy.observe(true, at(start, 500)).visible, "the clock began again at 500, not 0");
        assert!(busy.observe(true, at(start, 900)).visible);
    }
}
