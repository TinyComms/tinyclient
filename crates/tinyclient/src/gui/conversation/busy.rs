//! When the open conversation shows that it is waiting on data.
//!
//! A blank conversation has one centered status. Once there are messages, the only
//! background feedback is a hairline under the header, clear of the rows and composer.

use std::time::{Duration, Instant};

use protocol::HistoryCheck;

use super::icons::{icon, Icon};
use crate::gui::components::{glyph, spoken};
use crate::gui::theme::{self, Type};
use gpui::{div, prelude::*, px, radians, relative, Animation, AnimationExt, Div, Stateful, Transformation};

/// How long a wait goes on before the mark shows.
pub const DELAY: Duration = Duration::from_millis(400);
/// The least time the mark stays once shown, so it never strobes.
pub const HOLD: Duration = Duration::from_millis(600);
/// How long one wait may keep the mark up.
pub const GIVE_UP: Duration = Duration::from_secs(15);
/// What the notice says when the check for new messages failed or went unanswered.
pub const CHECK_FAILED: &str = "Couldn't check for new messages";

/// chatd can answer from an empty cache before its network backfill starts. Once this
/// grace period ends, describe what is on screen without claiming the channel is new.
const BACKFILL: Duration = Duration::from_secs(4);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Surface {
    #[default]
    Hidden,
    Blank,
    History,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Loading,
    /// Still waiting after [`GIVE_UP`]: not known to be empty.
    Slow,
    Empty,
    Background,
}

pub struct Presentation {
    pub status: Option<Status>,
    /// The "Couldn't check for new messages" notice is up, never with the thin line.
    pub note: bool,
    pub wake: Option<Duration>,
}

fn earliest(a: Option<Duration>, b: Option<Duration>) -> Option<Duration> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

/// Whether the check is a failure now: chatd said so, or it has gone unanswered for [`GIVE_UP`].
pub fn check_failed(check: Option<(HistoryCheck, Instant)>, now: Instant) -> bool {
    match check {
        Some((HistoryCheck::Failed, _)) => true,
        Some((HistoryCheck::Checking, at)) => now.saturating_duration_since(at) >= GIVE_UP,
        _ => false,
    }
}

/// What the pane draws for the history check now, as logged for the lab. `None` when nothing
/// of it is on screen or when the network does not report a check at all.
pub fn drawn_history_state(check: Option<HistoryCheck>, waiting: bool, presentation: &Presentation) -> Option<&'static str> {
    let check = check?;
    if presentation.note {
        return Some("check failed shown");
    }
    match check {
        HistoryCheck::Checking => matches!(presentation.status, Some(Status::Background) | Some(Status::Loading)).then_some("checking shown"),
        HistoryCheck::Current => match presentation.status {
            Some(Status::Background) => Some("checking shown"),
            Some(Status::Loading) => None,
            _ if waiting => None,
            _ => Some("current"),
        },
        HistoryCheck::Failed => None,
    }
}

pub fn mark(status: Status) -> Stateful<Div> {
    let still = crate::gui::app::reduce_motion();
    if status == Status::Background {
        let line = div().absolute().h_full().w(relative(0.25)).bg(theme::accent());
        let segment = if still {
            line.left(relative(0.375)).into_any_element()
        } else {
            line.with_animation(
                "history-progress",
                Animation::new(Duration::from_millis(1600)).repeat(),
                |line, phase| line.left(relative(0.375 * (1. - (phase * std::f32::consts::TAU).cos()))),
            ).into_any_element()
        };
        return spoken(gpui::Role::Status, "Loading").absolute().top_0().left_0().w_full().h(px(2.)).child(segment);
    }
    let (words, symbol) = if status == Status::Empty {
        ("No messages to show", glyph("icons/message-square.svg", 16., theme::text_faint()).into_any_element())
    } else if status == Status::Slow {
        ("Messages are taking a while to load", glyph("icons/message-square.svg", 16., theme::text_faint()).into_any_element())
    } else {
        let arc = icon(Icon::Loader, 16., theme::text_soft());
        let arc = if still {
            arc.into_any_element()
        } else {
            arc.with_animation(
                "history-loading",
                Animation::new(Duration::from_millis(900)).repeat(),
                |arc, turn| arc.with_transformation(Transformation::rotate(radians(turn * std::f32::consts::TAU))),
            ).into_any_element()
        };
        ("Loading messages…", arc)
    };
    spoken(gpui::Role::Status, words)
        .absolute().inset_0()
        .flex().items_center().justify_center()
        .px(px(theme::PANE_PAD)).gap(px(8.))
        .type_ui().text_color(theme::text_soft())
        .child(div().flex_none().child(symbol))
        .child(div().min_w_0().child(words))
}

#[derive(Default)]
pub struct Busy {
    surface: Surface,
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
    pub fn present(&mut self, surface: Surface, waiting: bool, check: Option<(HistoryCheck, Instant)>, now: Instant) -> Presentation {
        // A hold must never carry a centered loader over newly arrived messages or Retry.
        if self.surface != surface {
            self.reset();
            self.surface = surface;
        }
        if surface == Surface::Hidden {
            return Presentation { status: None, note: false, wake: None };
        }
        if check_failed(check, now) {
            self.since = None;
            self.shown = None;
            return Presentation { status: None, note: true, wake: None };
        }
        let check_wake = match check {
            Some((HistoryCheck::Checking, at)) => Some(GIVE_UP.saturating_sub(now.saturating_duration_since(at))),
            _ => None,
        };
        match surface {
            Surface::Hidden => unreachable!(),
            Surface::Blank => match check {
                Some((HistoryCheck::Current, _)) if !waiting => {
                    self.since = None;
                    self.shown = None;
                    Presentation { status: Some(Status::Empty), note: false, wake: None }
                }
                Some((HistoryCheck::Checking, _)) => {
                    let verdict = self.observe(true, now);
                    Presentation {
                        status: verdict.visible.then_some(Status::Loading),
                        note: false,
                        wake: earliest(verdict.wake, check_wake),
                    }
                }
                _ => {
                    let verdict = self.observe(true, now);
                    let elapsed = now.saturating_duration_since(self.since.unwrap_or(now));
                    let limit = if waiting { GIVE_UP } else { BACKFILL };
                    if elapsed >= limit {
                        return Presentation { status: Some(if waiting { Status::Slow } else { Status::Empty }), note: false, wake: None };
                    }
                    Presentation {
                        status: verdict.visible.then_some(Status::Loading),
                        note: false,
                        wake: earliest(verdict.wake, Some(limit.saturating_sub(elapsed))),
                    }
                }
            },
            Surface::History => {
                let waiting = waiting || matches!(check, Some((HistoryCheck::Checking, _)));
                let verdict = self.observe(waiting, now);
                Presentation {
                    status: verdict.visible.then_some(Status::Background),
                    note: false,
                    wake: earliest(verdict.wake, check_wake),
                }
            }
        }
    }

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
    fn an_empty_cache_stops_spinning_and_the_first_message_clears_the_status_immediately() {
        let start = Instant::now();
        let mut busy = Busy::default();
        let first = busy.present(Surface::Blank, false, None, start);
        assert_eq!(first.status, None);
        assert_eq!(first.wake, Some(DELAY));
        let waiting = busy.present(Surface::Blank, false, None, at(start, 500));
        assert_eq!(waiting.status, Some(Status::Loading));
        assert_eq!(waiting.wake, Some(Duration::from_millis(3500)));
        assert_eq!(busy.present(Surface::Blank, false, None, at(start, 4000)).status, Some(Status::Empty));
        assert_eq!(busy.present(Surface::History, false, None, at(start, 4010)).status, None);

        busy.present(Surface::Blank, true, None, at(start, 5000));
        assert_eq!(busy.present(Surface::Blank, true, None, at(start, 5500)).status, Some(Status::Loading));
        let mut slow = Busy::default();
        slow.present(Surface::Blank, true, None, start);
        assert_eq!(slow.present(Surface::Blank, true, None, at(start, 15_000)).status, Some(Status::Slow), "a request still out does not say the chat is empty");
        assert_eq!(busy.present(Surface::History, true, None, at(start, 5510)).status, None);
        assert_eq!(busy.present(Surface::History, true, None, at(start, 6010)).status, Some(Status::Background));
        assert_eq!(busy.present(Surface::Hidden, false, None, at(start, 6020)).status, None);
    }

    #[test]
    fn a_checking_history_check_shows_the_thin_line_and_current_clears_it() {
        let start = Instant::now();
        let checking = Some((HistoryCheck::Checking, start));
        let mut busy = Busy::default();
        assert_eq!(busy.present(Surface::History, true, checking, start).status, None, "waits out the delay");
        let line = busy.present(Surface::History, true, checking, at(start, 400));
        assert_eq!(line.status, Some(Status::Background));
        assert!(!line.note);
        // Current ends the check; the mark keeps its hold so it does not strobe.
        let settling = busy.present(Surface::History, false, Some((HistoryCheck::Current, at(start, 500))), at(start, 500));
        assert!(!settling.note);
        assert_eq!(settling.status, Some(Status::Background));
        let clear = busy.present(Surface::History, false, Some((HistoryCheck::Current, at(start, 500))), at(start, 1_001));
        assert_eq!((clear.status, clear.note, clear.wake), (None, false, None));
    }

    #[test]
    fn a_failed_check_shows_the_note_never_with_the_line_and_a_late_current_clears_it() {
        let start = Instant::now();
        let failed = Some((HistoryCheck::Failed, start));
        let mut busy = Busy::default();
        let verdict = busy.present(Surface::History, true, failed, start);
        assert_eq!(verdict.status, None, "no thin line beside the note");
        assert!(verdict.note);
        // A blank conversation shows the note instead of "No messages to show".
        let blank = busy.present(Surface::Blank, false, failed, start);
        assert_eq!(blank.status, None);
        assert!(blank.note);
        // A late Current clears the note at once.
        let current = busy.present(Surface::History, false, Some((HistoryCheck::Current, at(start, 1_000))), at(start, 1_000));
        assert_eq!((current.status, current.note), (None, false));
        let blank = busy.present(Surface::Blank, false, Some((HistoryCheck::Current, at(start, 1_000))), at(start, 1_000));
        assert_eq!((blank.status, blank.note), (Some(Status::Empty), false));
    }

    #[test]
    fn a_check_unanswered_for_fifteen_seconds_shows_the_note_and_wakes_at_its_deadline() {
        let start = Instant::now();
        let checking = Some((HistoryCheck::Checking, start));
        let mut busy = Busy::default();
        assert_eq!(busy.present(Surface::History, true, checking, start).status, None);
        let line = busy.present(Surface::History, true, checking, at(start, 400));
        assert_eq!(line.status, Some(Status::Background));
        assert!(!line.note);
        assert_eq!(line.wake, Some(Duration::from_secs(15) - Duration::from_millis(400)));
        let overdue = busy.present(Surface::History, true, checking, at(start, 15_000));
        assert_eq!(overdue.status, None, "the line and the note are never shown together");
        assert!(overdue.note);

        let mut blank = Busy::default();
        assert_eq!(blank.present(Surface::Blank, true, checking, start).status, None);
        assert_eq!(blank.present(Surface::Blank, true, checking, at(start, 400)).status, Some(Status::Loading));
        let overdue = blank.present(Surface::Blank, true, checking, at(start, 15_000));
        assert_eq!(overdue.status, None);
        assert!(overdue.note);
    }

    #[test]
    fn a_blank_pane_without_a_report_keeps_the_four_second_guess_and_checking_holds_loading() {
        let start = Instant::now();
        let mut busy = Busy::default();
        let first = busy.present(Surface::Blank, false, None, start);
        assert_eq!((first.status, first.note), (None, false));
        assert_eq!(first.wake, Some(DELAY));
        assert_eq!(busy.present(Surface::Blank, false, None, at(start, 3_999)).status, Some(Status::Loading));
        assert_eq!(busy.present(Surface::Blank, false, None, at(start, 4_000)).status, Some(Status::Empty));

        let checking = Some((HistoryCheck::Checking, at(start, 5_000)));
        let mut checking_busy = Busy::default();
        assert_eq!(checking_busy.present(Surface::Blank, true, checking, at(start, 5_000)).status, None);
        let loading = checking_busy.present(Surface::Blank, true, checking, at(start, 5_400));
        assert_eq!(loading.status, Some(Status::Loading));
        assert_eq!(loading.wake, Some(GIVE_UP - Duration::from_millis(400)));
        assert_eq!(checking_busy.present(Surface::Blank, true, checking, at(start, 12_000)).status, Some(Status::Loading), "stays loading past four seconds");
        let current = Some((HistoryCheck::Current, at(start, 12_000)));
        assert_eq!(checking_busy.present(Surface::Blank, false, current, at(start, 12_100)).status, Some(Status::Empty), "current shows empty at once");
    }

    #[test]
    fn a_blank_pane_with_current_stays_loading_until_the_re_read_ends() {
        let start = Instant::now();
        let current = Some((HistoryCheck::Current, start));
        let mut busy = Busy::default();
        let first = busy.present(Surface::Blank, true, current, start);
        assert_eq!((first.status, first.note), (None, false), "waits out the delay while re-reading");
        assert_eq!(first.wake, Some(DELAY));
        let loading = busy.present(Surface::Blank, true, current, at(start, 400));
        assert_eq!(loading.status, Some(Status::Loading));
        assert!(!loading.note);
        assert_eq!(busy.present(Surface::Blank, true, current, at(start, 5_000)).status, Some(Status::Loading), "not Empty while still re-reading");
        let settled = busy.present(Surface::Blank, false, current, at(start, 5_100));
        assert_eq!((settled.status, settled.note), (Some(Status::Empty), false), "Empty once the re-read finishes and the pane is still blank");
    }

    #[test]
    fn the_drawn_history_state_logs_only_what_is_on_screen_and_only_for_reported_checks() {
        let start = Instant::now();
        let checking = Some((HistoryCheck::Checking, start));
        let current = Some((HistoryCheck::Current, at(start, 500)));
        let failed = Some((HistoryCheck::Failed, start));

        let mut busy = Busy::default();
        assert_eq!(drawn_history_state(None, false, &busy.present(Surface::History, false, None, start)), None);
        assert_eq!(drawn_history_state(Some(HistoryCheck::Checking), true, &busy.present(Surface::History, true, checking, start)), None);
        assert_eq!(
            drawn_history_state(Some(HistoryCheck::Checking), true, &busy.present(Surface::History, true, checking, at(start, 400))),
            Some("checking shown")
        );
        assert_eq!(
            drawn_history_state(Some(HistoryCheck::Current), false, &busy.present(Surface::History, false, current, at(start, 500))),
            Some("checking shown"),
            "the line is still held"
        );
        assert_eq!(
            drawn_history_state(Some(HistoryCheck::Current), false, &busy.present(Surface::History, false, current, at(start, 1_001))),
            Some("current")
        );
        assert_eq!(
            drawn_history_state(Some(HistoryCheck::Failed), true, &busy.present(Surface::History, true, failed, start)),
            Some("check failed shown")
        );
        assert_eq!(
            drawn_history_state(Some(HistoryCheck::Failed), true, &busy.present(Surface::Hidden, true, failed, start)),
            None,
            "a hidden surface draws no note"
        );
        let mut blank = Busy::default();
        assert_eq!(
            drawn_history_state(Some(HistoryCheck::Current), true, &blank.present(Surface::Blank, true, current, at(start, 400))),
            None,
            "a generic loading pane before the check settles logs nothing"
        );
        assert_eq!(
            drawn_history_state(Some(HistoryCheck::Current), false, &blank.present(Surface::Blank, false, current, at(start, 500))),
            Some("current")
        );
        let mut overdue = Busy::default();
        assert_eq!(
            drawn_history_state(Some(HistoryCheck::Checking), true, &overdue.present(Surface::History, true, checking, at(start, 15_000))),
            Some("check failed shown")
        );
    }

    #[test]
    fn a_failed_check_never_shows_the_note_beside_an_inline_history_failure() {
        let start = Instant::now();
        let failed = Some((HistoryCheck::Failed, start));
        let mut busy = Busy::default();
        // Render maps history_miss and older_failed to Hidden so they take precedence.
        let verdict = busy.present(Surface::Hidden, true, failed, start);
        assert_eq!((verdict.status, verdict.note, verdict.wake), (None, false, None));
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
