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
use gpui::{prelude::*, px, radians, Animation, AnimationExt, Div, Stateful, Transformation};

/// How long a wait goes on before the mark shows.
pub const DELAY: Duration = Duration::from_millis(400);
/// The least time the mark stays once shown, so it never strobes.
pub const HOLD: Duration = Duration::from_millis(600);
/// How long one wait may keep the mark up.
pub const GIVE_UP: Duration = Duration::from_secs(15);

/// The mark: a small arc turning in the strip under the last message, above the composer, at the
/// left, in line with the messages' text. It takes no room, so nothing moves when it comes and goes.
pub fn mark() -> Stateful<Div> {
    let arc = icon(Icon::Loader, 24., theme::text_faint());
    let arc = if crate::gui::app::reduce_motion() {
        arc.into_any_element()
    } else {
        arc.with_animation(
            "busy-mark-turning",
            Animation::new(Duration::from_millis(900)).repeat(),
            |arc, turned| arc.with_transformation(Transformation::rotate(radians(turned * std::f32::consts::TAU))),
        )
        .into_any_element()
    };
    crate::gui::components::spoken(gpui::Role::Status, "Loading").absolute().bottom(px(0.)).left(px(theme::PANE_PAD)).child(arc)
}

#[derive(Default)]
pub struct Busy {
    /// When the wait now going on began.
    since: Option<Instant>,
    /// The wait the mark was shown for, and when it appeared: (the wait's start, the mark's).
    /// A wait that starts after this mark's hold has run out gets a mark of its own; one that
    /// starts inside the hold keeps this one up, so the mark never blinks.
    shown: Option<(Instant, Instant)>,
}

/// What to draw now, and when to look again.
pub struct Verdict {
    pub visible: bool,
    pub wake: Option<Duration>,
}

impl Busy {
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// `waiting` is whether the pane is waiting on anything at `now`.
    pub fn observe(&mut self, waiting: bool, now: Instant) -> Verdict {
        if !waiting {
            self.since = None;
            return match self.shown {
                Some((_, shown)) if now.saturating_duration_since(shown) < HOLD => {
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
        // The mark belongs to the wait it appeared for. Drop a mark whose wait is over and
        // whose hold has run out: a wait that starts then is a new one, with its own delay and
        // its own hold, instead of hiding on the old stamp (a stutter) and then coming back
        // to vanish the moment that old hold ends.
        if let Some((for_wait, shown)) = self.shown {
            if for_wait != since && now.saturating_duration_since(shown) >= HOLD {
                self.shown = None;
            }
        }
        if waited < DELAY {
            if let Some((_, shown)) = self.shown {
                let held = now.saturating_duration_since(shown);
                if held < HOLD {
                    return Verdict { visible: true, wake: Some(HOLD - held) };
                }
            }
            return Verdict { visible: false, wake: Some(DELAY - waited) };
        }
        self.shown = Some(self.shown.map_or((since, now), |(_, shown)| (since, shown)));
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

    #[test]
    fn a_new_wait_inside_the_hold_keeps_the_mark_visible() {
        let start = Instant::now();
        let mut busy = Busy::default();
        busy.observe(true, start);
        assert!(busy.observe(true, at(start, 400)).visible);
        busy.observe(false, at(start, 500));
        let again = busy.observe(true, at(start, 520));
        assert!(again.visible);
        assert_eq!(again.wake, Some(Duration::from_millis(480)));
    }

    #[test]
    fn a_wait_that_starts_after_the_hold_hides_the_mark_and_then_shows_it_again_for_its_own_delay() {
        // The reviewer's sequence: a wait, a gap, and a second wait that begins after the first
        // mark's hold has run out. The mark is up at 800 (the new wait begins inside the hold),
        // hidden at 1000 by the old stamp, back at 1200, and — the second fault — hidden at 1210
        // because the "hold" was still counted from 400.
        let start = Instant::now();
        let mut busy = Busy::default();
        busy.observe(true, start);
        assert!(busy.observe(true, at(start, 400)).visible);
        assert!(busy.observe(false, at(start, 500)).visible, "kept for the first mark's hold");
        assert!(busy.observe(true, at(start, 800)).visible, "the second wait begins inside the hold");
        assert!(!busy.observe(true, at(start, 1_000)).visible  || busy.shown.is_none(),
                "a hidden mark is not left holding a stale stamp");
        let back = busy.observe(true, at(start, 1_200));
        assert!(back.visible, "the second wait shows the mark after its own delay");
        assert!(busy.observe(false, at(start, 1_210)).visible, "and keeps it for its own hold");
        assert!(busy.observe(false, at(start, 1_250)).visible, "still inside the second mark's hold");
        assert!(!busy.observe(false, at(start, 1_800)).visible, "gone once that hold is over");
    }

    #[test]
    fn a_mark_whose_hold_is_over_is_retired_and_the_next_wait_starts_fresh() {
        // Waiting, shown at 400, idle long past the hold, then waiting again: the mark must not
        // be up on the first frame of the new wait, and must come up after its own delay.
        let start = Instant::now();
        let mut busy = Busy::default();
        busy.observe(true, start);
        assert!(busy.observe(true, at(start, 400)).visible);
        busy.observe(false, at(start, 500));
        busy.observe(false, at(start, 2_000));
        let first = busy.observe(true, at(start, 3_000));
        assert!(!first.visible, "the old mark is not carried into a new wait");
        assert_eq!(first.wake, Some(DELAY));
        assert!(!busy.observe(true, at(start, 3_300)).visible);
        assert!(busy.observe(true, at(start, 3_400)).visible);
    }

    #[test]
    fn resetting_for_another_conversation_starts_a_fresh_clock() {
        let start = Instant::now();
        let mut busy = Busy::default();
        busy.observe(true, start);
        assert!(busy.observe(true, at(start, 400)).visible);
        busy.reset();
        let first = busy.observe(true, at(start, 16_000));
        assert!(!first.visible);
        assert_eq!(first.wake, Some(DELAY));
        assert!(busy.observe(true, at(start, 16_400)).visible);
    }
}
