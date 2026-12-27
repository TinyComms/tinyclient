//! A finger's sideways swipe on a row: a conversation's (left: Mute and Mark read) and a
//! message's (right: reply). gpui locks a pan to one axis as it leaves the touch slop and sends it
//! as scroll events, so a sideways swipe is a scroll with no vertical part. The page over the rows
//! listens first ([`listen`] into [`Swipe::hear`]) and the row under the finger takes a sideways
//! pan as it begins ([`Swipe::take`]). Nothing here claims a touch, so a scroll, a tap, a long
//! press and the edge's back swipe stay as they are.

use gpui::{canvas, px, App, InteractiveElement, IntoElement, Pixels, Point, ScrollDelta, ScrollWheelEvent, Styled, TouchPhase, Window};
use std::time::{Duration, Instant};

/// How wide each action behind a conversation's row is when the row rests open.
pub const ACTION: f32 = 72.;
/// Let go past this, and a row stays open on its actions.
const OPENS: f32 = 48.;
/// Let go past this share of the row's width, and it is marked read (or unread) at once.
const FULL: f32 = 0.6;
/// How far a message follows the finger, and how far it must go for letting go to reply.
pub const REPLY_MAX: f32 = 72.;
pub const REPLY_AT: f32 = 56.;
/// The way back to rest after the finger lifts.
const SETTLE: Duration = Duration::from_millis(160);

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    /// A conversation's row `width` wide, with `actions` behind its right edge.
    Row { width: f32, actions: u8 },
    /// A message, which goes right and always comes back.
    Message,
}

/// What letting go does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Release {
    Back,
    Open,
    Act,
}

impl Kind {
    fn clamp(self, offset: f32) -> f32 {
        match self {
            Kind::Row { width, .. } => offset.clamp(-width.max(0.), 0.),
            Kind::Message => offset.clamp(0., REPLY_MAX),
        }
    }

    fn open(self) -> f32 {
        match self {
            Kind::Row { actions, .. } => -ACTION * f32::from(actions),
            Kind::Message => 0.,
        }
    }

    pub fn release(self, offset: f32) -> Release {
        match self {
            Kind::Row { width, .. } if width > 0. && -offset >= width * FULL => Release::Act,
            Kind::Row { .. } if -offset >= OPENS => Release::Open,
            Kind::Message if offset >= REPLY_AT => Release::Act,
            _ => Release::Back,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Finger {
    /// No pan, or one that is a scroll.
    Away,
    /// A pan has begun and has not moved yet.
    Down,
    /// Its first movement is sideways: the row under it may take it, now or not at all.
    Offered,
    Dragging,
    /// Lifted from a swipe: the rest of its events are the fling, which no list may have.
    Coasting,
}

/// What the page does with an event it heard first.
#[derive(Debug, PartialEq, Eq)]
pub enum Heard<T> {
    /// Not a swipe's: let it through. The flag says an open row began to close.
    Pass(bool),
    /// The swipe's own: stop it here and draw again.
    Taken,
    /// The fling after a swipe: stop it here. Nothing moved.
    Spent,
    /// The finger lifted far enough on this row to act.
    Act(T),
}

pub struct Swipe<T> {
    row: Option<(T, Kind)>,
    offset: f32,
    finger: Finger,
    /// Where the row was when it was let go, and when: it eases from there to `offset`.
    from: Option<(f32, Instant)>,
}

impl<T> Default for Swipe<T> {
    fn default() -> Self {
        Self { row: None, offset: 0., finger: Finger::Away, from: None }
    }
}

impl<T: Clone + PartialEq> Swipe<T> {
    /// Every pan's events, before any row or list sees them.
    pub fn hear(&mut self, event: &ScrollWheelEvent, now: Instant) -> Heard<T> {
        let delta = match event.delta {
            ScrollDelta::Pixels(delta) => delta,
            ScrollDelta::Lines(_) => return Heard::Pass(false),
        };
        self.step(event.touch_phase, f32::from(delta.x), f32::from(delta.y), now)
    }

    fn step(&mut self, phase: TouchPhase, dx: f32, dy: f32, now: Instant) -> Heard<T> {
        if phase == TouchPhase::Started {
            self.finger = Finger::Down;
        }
        match self.finger {
            Finger::Away => Heard::Pass(false),
            Finger::Coasting => Heard::Spent,
            Finger::Offered => {
                self.finger = Finger::Away;
                Heard::Pass(false)
            }
            Finger::Down if dx == 0. && dy == 0. => {
                if phase == TouchPhase::Ended || phase == TouchPhase::Cancelled {
                    self.finger = Finger::Away;
                }
                Heard::Pass(false)
            }
            Finger::Down if dx.abs() > dy.abs() => {
                self.finger = Finger::Offered;
                Heard::Pass(false)
            }
            Finger::Down => {
                self.finger = Finger::Away;
                Heard::Pass(self.shut(now))
            }
            Finger::Dragging => {
                let Some((row, kind)) = self.row.clone() else {
                    self.finger = Finger::Coasting;
                    return Heard::Spent;
                };
                self.offset = kind.clamp(self.offset + dx);
                let release = match phase {
                    TouchPhase::Started | TouchPhase::Moved => return Heard::Taken,
                    TouchPhase::Ended => kind.release(self.offset),
                    TouchPhase::Cancelled => Release::Back,
                };
                self.finger = Finger::Coasting;
                self.settle(if release == Release::Open { kind.open() } else { 0. }, now);
                if release == Release::Act { Heard::Act(row) } else { Heard::Taken }
            }
        }
    }

    /// The row under a pan that has just turned sideways takes it. False when there is none to take.
    pub fn take(&mut self, row: T, kind: Kind, dx: f32) -> bool {
        if self.finger != Finger::Offered {
            return false;
        }
        // An open row goes on from where it is; another row's swipe shuts it at once.
        if self.row.as_ref().is_none_or(|(held, _)| *held != row) {
            self.offset = 0.;
        }
        self.finger = Finger::Dragging;
        self.from = None;
        self.offset = kind.clamp(self.offset + dx);
        self.row = Some((row, kind));
        true
    }

    fn settle(&mut self, to: f32, now: Instant) {
        self.from = Some((self.offset, now));
        self.offset = to;
    }

    /// Closes an open row. True when there was one.
    pub fn shut(&mut self, now: Instant) -> bool {
        let open = self.offset != 0. && self.finger != Finger::Dragging;
        if open {
            self.settle(0., now);
        }
        open
    }

    /// Where `row` is drawn now: 0 at rest.
    pub fn offset(&self, row: &T, now: Instant, still: bool) -> f32 {
        if self.row.as_ref().is_none_or(|(held, _)| held != row) {
            return 0.;
        }
        match self.from {
            Some((from, since)) if !still => {
                let left = 1. - (now.saturating_duration_since(since).as_secs_f32() / SETTLE.as_secs_f32()).min(1.);
                self.offset + (from - self.offset) * left * left * left
            }
            _ => self.offset,
        }
    }

    /// Whether the row is still on its way after the finger lifted: draw the next frame too.
    pub fn moving(&self, now: Instant) -> bool {
        self.from.is_some_and(|(_, since)| now.saturating_duration_since(since) < SETTLE)
    }
}

/// Hears every scroll before what is under it, for as long as the page it is laid in is drawn.
pub fn listen(act: impl Fn(&ScrollWheelEvent, &mut Window, &mut App) + 'static) -> impl IntoElement {
    canvas(
        |_, _, _| {},
        move |_, _, window, _| {
            window.on_mouse_event(move |event: &ScrollWheelEvent, phase, window, cx| {
                if phase.capture() {
                    act(event, window, cx);
                }
            });
        },
    )
    .absolute()
    .size_0()
}

/// How far a pan's event goes sideways.
pub fn sideways(event: &ScrollWheelEvent) -> f32 {
    f32::from(event.delta.pixel_delta(px(16.)).x)
}

/// For something inside a row that scrolls sideways itself, a block of code: a swipe on it
/// scrolls it, and the row does not move.
pub fn keep<E: InteractiveElement>(el: E) -> E {
    if !super::active() {
        return el;
    }
    el.on_scroll_wheel(|event, _, cx| {
        let Point { x, y }: Point<Pixels> = event.delta.pixel_delta(px(16.));
        if x != px(0.) && y == px(0.) {
            cx.stop_propagation();
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use TouchPhase::{Cancelled, Ended, Moved, Started};

    const ROW: Kind = Kind::Row { width: 300., actions: 2 };

    /// A finger's pan: its first movement, then each of `rest`, then it lifts.
    fn pan(swipe: &mut Swipe<u8>, row: u8, kind: Kind, first: (f32, f32), rest: &[(f32, f32)], now: Instant) -> Heard<u8> {
        assert!(matches!(swipe.step(Started, first.0, first.1, now), Heard::Pass(_)));
        swipe.take(row, kind, first.0);
        for (dx, dy) in rest {
            swipe.step(Moved, *dx, *dy, now);
        }
        swipe.step(Ended, 0., 0., now)
    }

    #[test]
    fn a_vertical_pan_is_never_a_swipe_whatever_it_does_later() {
        let (mut swipe, now) = (Swipe::default(), Instant::now());
        assert_eq!(pan(&mut swipe, 1, ROW, (0., -12.), &[(-200., 0.)], now), Heard::Pass(false));
        assert_eq!(swipe.offset(&1, now, true), 0.);
        // Nor is one no row took as it turned sideways: a row it comes over later may not have it.
        swipe.step(Started, -12., 0., now);
        swipe.step(Moved, -12., 0., now);
        assert!(!swipe.take(1, ROW, -12.));
    }

    #[test]
    fn a_row_rests_open_past_its_threshold_and_acts_past_the_full_one() {
        assert_eq!(ROW.release(-47.), Release::Back);
        assert_eq!(ROW.release(-48.), Release::Open);
        assert_eq!(ROW.release(-179.), Release::Open);
        assert_eq!(ROW.release(-180.), Release::Act);
        let (mut swipe, now) = (Swipe::default(), Instant::now());
        assert_eq!(pan(&mut swipe, 1, ROW, (-12., 0.), &[(-60., 0.)], now), Heard::Taken);
        assert_eq!(swipe.offset(&1, now, true), -144.);
        // Pushed back, it shuts; and a scroll shuts it too.
        pan(&mut swipe, 1, ROW, (12., 0.), &[(110., 0.)], now);
        assert_eq!(swipe.offset(&1, now, true), 0.);
        pan(&mut swipe, 1, ROW, (-12., 0.), &[(-60., 0.)], now);
        assert_eq!(swipe.step(Started, 0., 12., now), Heard::Pass(true));
        assert_eq!(swipe.offset(&1, now, true), 0.);
        assert_eq!(pan(&mut swipe, 1, ROW, (-12., 0.), &[(-170., 0.)], now), Heard::Act(1));
        assert_eq!(swipe.offset(&1, now, true), 0.);
    }

    #[test]
    fn a_message_replies_only_when_let_go_past_the_threshold() {
        let (mut swipe, now) = (Swipe::default(), Instant::now());
        assert_eq!(pan(&mut swipe, 1, Kind::Message, (12., 0.), &[(100., 0.)], now), Heard::Act(1));
        assert_eq!(pan(&mut swipe, 1, Kind::Message, (12., 0.), &[(100., 0.), (-20., 0.)], now), Heard::Taken);
        // Left is no way for a message to go.
        assert_eq!(pan(&mut swipe, 1, Kind::Message, (-12., 0.), &[(-100., 0.)], now), Heard::Taken);
        // A touch the platform takes back does nothing.
        swipe.step(Started, 12., 0., now);
        assert!(swipe.take(1, Kind::Message, 12.));
        swipe.step(Moved, 100., 0., now);
        assert_eq!(swipe.step(Cancelled, 0., 0., now), Heard::Taken);
    }

    #[test]
    fn the_fling_after_a_swipe_moves_nothing_and_the_row_eases_back() {
        let (mut swipe, now) = (Swipe::default(), Instant::now());
        pan(&mut swipe, 1, Kind::Message, (12., 0.), &[(28., 0.)], now);
        assert_eq!(swipe.step(Moved, 300., 0., now), Heard::Spent);
        assert_eq!(swipe.step(Ended, 0., 0., now), Heard::Spent);
        assert!(swipe.moving(now));
        assert_eq!(swipe.offset(&1, now, false), 40.);
        assert_eq!(swipe.offset(&1, now, true), 0.);
        assert!(!swipe.moving(now + SETTLE));
        assert_eq!(swipe.offset(&1, now + SETTLE, false), 0.);
        // The next finger is heard afresh.
        assert_eq!(swipe.step(Started, 0., 9., now), Heard::Pass(false));
    }
}
