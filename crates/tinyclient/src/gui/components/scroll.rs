//! Shared scroll controls. Geometry is read during paint, after the content has laid out.
use super::super::theme;
use gpui::{
    canvas, div, point, prelude::*, px, size, AnyElement, App, Bounds, Div, ElementId,
    HitboxBehavior, IntoElement, KeyDownEvent, ListState, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, PaintQuad, Pixels, Point, RenderOnce, ScrollHandle, Stateful,
    UniformListScrollHandle, Window,
};
use std::{cell::Cell, rc::Rc};

#[derive(Clone)]
pub enum ScrollTarget {
    Container(ScrollHandle),
    List(ListState),
}
impl From<ScrollHandle> for ScrollTarget {
    fn from(value: ScrollHandle) -> Self {
        Self::Container(value)
    }
}
impl From<ListState> for ScrollTarget {
    fn from(value: ListState) -> Self {
        Self::List(value)
    }
}
impl From<UniformListScrollHandle> for ScrollTarget {
    fn from(value: UniformListScrollHandle) -> Self {
        Self::Container(value.0.borrow().base_handle.clone())
    }
}
impl ScrollTarget {
    fn geometry(&self) -> (Point<Pixels>, Point<Pixels>, Bounds<Pixels>) {
        match self {
            Self::Container(h) => (h.offset(), h.max_offset(), h.bounds()),
            Self::List(h) => (
                h.scroll_px_offset_for_scrollbar(),
                h.max_offset_for_scrollbar(),
                h.viewport_bounds(),
            ),
        }
    }
    /// Page navigation for regions whose parent already owns keyboard focus.
    pub fn page_key(&self, event: &KeyDownEvent) -> bool {
        let modifiers = event.keystroke.modifiers;
        if modifiers.control || modifiers.platform || modifiers.alt {
            return false;
        }
        let (mut offset, max, bounds) = self.geometry();
        let page = bounds.size.height * 0.9;
        offset.y = match event.keystroke.key.as_str() {
            "pageup" => (offset.y + page).min(px(0.)),
            "pagedown" => (offset.y - page).max(-max.y),
            "home" => px(0.),
            "end" => -max.y,
            _ => return false,
        };
        self.set(offset);
        true
    }
    fn set(&self, offset: Point<Pixels>) {
        match self {
            Self::Container(h) => h.set_offset(offset),
            Self::List(h) => h.set_offset_from_scrollbar(offset),
        }
    }
    /// Moves a list by a distance in pixels. A thumb drag uses this rather than `set`: a list
    /// resolves an absolute offset through the heights of the rows above the viewport, so a row
    /// there that measures during the drag moves the content under a fixed pixel. A distance
    /// moves the rows that are on screen, whatever the rows above now measure.
    fn scroll_by(&self, distance: Pixels) {
        if let Self::List(h) = self {
            h.scroll_by(distance);
        }
    }
    /// Whether a list is showing its end. At the end a list holds no row position, only the end
    /// itself, so a distance has nothing to move from: the first step of a drag away from the
    /// end asks for the absolute place instead, and the rest go by distance from there.
    fn at_end(&self) -> bool {
        matches!(self, Self::List(h) if h.is_scrolled_to_end() == Some(true))
    }
    /// Reports the content height the list has now, while keeping the drag active.
    ///
    /// A list freezes its height when a thumb drag starts, so the thumb's length cannot change
    /// while it moves. The freeze also hides how much content is really left toward the end as the
    /// rows below come in and measure. Taking the freeze again gives that answer; the thumb is
    /// drawn from its own length (see `Drag::limit`) rather than this.
    fn refresh_drag(&self) {
        if let Self::List(h) = self {
            h.scrollbar_drag_ended();
            h.scrollbar_drag_started();
        }
    }
    fn dragging(&self, active: bool) {
        if let Self::List(h) = self {
            if active {
                h.scrollbar_drag_started();
            } else {
                h.scrollbar_drag_ended();
            }
        }
    }
}

const TRACK_WIDTH: f32 = 12.;

/// Keep the viewport stable as rows load or filters change. The track owns
/// its whole hit area, including the space around the painted thumb.
pub(in crate::gui) fn gutter() -> f32 {
    if crate::gui::phone::active() { 0. } else { TRACK_WIDTH }
}

#[derive(Clone, Copy)]
struct Drag {
    horizontal: bool,
    grab: f32,
    /// The last position this drag asked for. The thumb is drawn from it, so measuring rows above
    /// or below the viewport cannot move the thumb away from the mouse.
    applied: f32,
    /// The scroll range when the thumb was grabbed. The mouse's map to a position and the thumb's
    /// length keep this for the whole drag, so the thumb does not resize while rows measure.
    limit: f32,
}

impl Drag {
    // Keep the same point of the thumb under the pointer when measured rows
    // replace estimates. Both directions use the current scrollable range.
    fn offset(self, position: f32, extent: f32, length: f32, limit: f32) -> f32 {
        let travel = extent - length;
        if travel <= 0. {
            return 0.;
        }
        -((position - self.grab * length) / travel).clamp(0., 1.) * limit
    }
}

/// First-step absolute offset when dragging away from the pinned bottom of a virtual list.
///
/// Anchors the reverse step to the *live* scrollable range (`live_limit`) rather than the range
/// captured at drag start: if remeasurement shrank the range from 1000 to 800, reversing `value`
/// from -1000 to -990 moves proportionally off -800 (to -792) instead of clamping -990 to -800
/// and leaving the content stuck while the thumb moves.
fn reverse_from_end_offset(live_limit: f32, applied: f32, value: f32) -> f32 {
    let live_limit = live_limit.max(0.);
    if value <= applied {
        return -live_limit;
    }
    let to_top = -applied;
    let step = if to_top > 0. {
        (live_limit * (value - applied) / to_top).min(live_limit)
    } else {
        0.
    };
    -(live_limit - step)
}

#[derive(Default)]
struct Pointer {
    drag: Option<Drag>,
    hovered: bool,
    /// The pointer is over the frame: the thumb shows only then, so a list at rest is its words.
    over: bool,
    drag_target: Option<ScrollTarget>,
}

#[derive(Clone, Copy)]
struct Track {
    horizontal: bool,
    track: Bounds<Pixels>,
    at: f32,
    length: f32,
    limit: f32,
    page: f32,
}

fn compute_tracks(
    bounds: Bounds<Pixels>,
    offset: Point<Pixels>,
    max: Point<Pixels>,
    viewport: Bounds<Pixels>,
) -> Vec<Track> {
    let mut tracks = Vec::new();
    for horizontal in [false, true] {
        let (extent, page, limit, current) = if horizontal {
            (bounds.size.width, viewport.size.width, max.x, offset.x)
        } else {
            (bounds.size.height, viewport.size.height, max.y, offset.y)
        };
        if limit <= px(0.) || extent <= px(8.) {
            continue;
        }
        let track_len = f32::from(extent)
            - 6.
            - if max.x > px(0.) && max.y > px(0.) {
                TRACK_WIDTH
            } else {
                0.
            };
        if track_len <= 0. {
            continue;
        }
        let (at, length) = thumb(track_len, page.into(), limit.into(), current.into());
        let track = if horizontal {
            Bounds::new(
                point(bounds.left() + px(3.), bounds.bottom() - px(TRACK_WIDTH)),
                size(px(track_len), px(TRACK_WIDTH)),
            )
        } else {
            Bounds::new(
                point(bounds.right() - px(TRACK_WIDTH), bounds.top() + px(3.)),
                size(px(TRACK_WIDTH), px(track_len)),
            )
        };
        tracks.push(Track {
            horizontal,
            track,
            at,
            length,
            limit: f32::from(limit),
            page: f32::from(page),
        });
    }
    tracks
}
impl Pointer {
    fn finish_drag(&mut self) {
        self.drag = None;
        if let Some(target) = self.drag_target.take() {
            target.dragging(false);
        }
    }
}
impl Drop for Pointer {
    fn drop(&mut self) {
        self.finish_drag();
    }
}

/// Wrap a bounded scrollable element. The content retains its existing scroll state.
#[derive(IntoElement)]
pub struct ScrollFrame {
    id: ElementId,
    content: AnyElement,
    target: ScrollTarget,
    natural_height: bool,
    horizontal: bool,
    keyboard: bool,
    thumb_released: Option<Rc<Cell<bool>>>,
}
pub fn scroll_frame(
    id: impl Into<ElementId>,
    target: impl Into<ScrollTarget>,
    content: impl IntoElement,
) -> ScrollFrame {
    ScrollFrame {
        id: id.into(),
        target: target.into(),
        content: content.into_any_element(),
        natural_height: false,
        horizontal: false,
        keyboard: true,
        thumb_released: None,
    }
}

impl ScrollFrame {
    fn horizontal(mut self) -> Self {
        self.horizontal = true;
        self
    }

    /// Records a thumb release for the owner to consume after the input event is dispatched.
    pub fn on_thumb_release(mut self, released: Rc<Cell<bool>>) -> Self {
        self.thumb_released = Some(released);
        self
    }

    pub fn fit_content(mut self) -> Self {
        self.natural_height = true;
        self
    }
    pub fn keyboard(mut self, enabled: bool) -> Self {
        self.keyboard = enabled;
        self
    }
}

/// Ordinary page with a handle scoped to this element's identity.
#[derive(IntoElement)]
pub struct ScrollPage {
    id: ElementId,
    content: Stateful<Div>,
    natural_height: bool,
    keyboard: bool,
}
pub fn scroll_page(id: impl Into<ElementId>, content: Stateful<Div>) -> ScrollPage {
    ScrollPage {
        id: id.into(),
        content,
        natural_height: false,
        keyboard: true,
    }
}
/// A horizontally scrolling block whose height follows its content.
pub fn scroll_content(id: impl Into<ElementId>, content: Stateful<Div>) -> ScrollPage {
    ScrollPage {
        id: id.into(),
        content,
        natural_height: true,
        keyboard: true,
    }
}
impl ScrollPage {
    pub fn keyboard(mut self, enabled: bool) -> Self {
        self.keyboard = enabled;
        self
    }
}
impl RenderOnce for ScrollPage {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let handle = window
            .use_keyed_state((self.id.clone(), "page-scroll"), cx, |_, _| {
                ScrollHandle::new()
            })
            .read(cx)
            .clone();
        let content = self
            .content
            .when(!self.natural_height, |content| content.size_full());
        let mut frame = scroll_frame(self.id, handle.clone(), content.track_scroll(&handle));
        // Only scroll_content is horizontal. Vertical popovers also use
        // ScrollFrame::fit_content, so height alone cannot determine the axis.
        if self.natural_height {
            frame = frame.horizontal().fit_content();
        }
        frame.keyboard = self.keyboard;
        frame
    }
}

/// Thumb position and length in the usable track, with a usable minimum grab size.
fn thumb(track: f32, viewport: f32, max: f32, offset: f32) -> (f32, f32) {
    // Leave some travel even in a very short viewport or with only slight overflow.
    let longest = if max > 0. {
        (track - 4.).max(track / 2.)
    } else {
        track
    };
    let length = (track * viewport / (viewport + max)).max(32.).min(longest);
    let position = if max > 0. {
        (-offset / max).clamp(0., 1.) * (track - length)
    } else {
        0.
    };
    (position, length)
}

impl RenderOnce for ScrollFrame {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let pointer = window.use_keyed_state((self.id.clone(), "scroll-pointer"), cx, |_, _| {
            Pointer::default()
        });
        let focus = window
            .use_keyed_state((self.id.clone(), "scroll-focus"), cx, |_, cx| {
                cx.focus_handle().tab_index(0).tab_stop(true)
            })
            .read(cx)
            .clone();
        let target = self.target;
        let thumb_released = self.thumb_released;
        let keyboard = target.clone();
        let key_focus = focus.clone();
        let bar_focus = self.keyboard.then_some(focus.clone());
        let click_focus = focus.clone();
        let bars = canvas(
            move |bounds, window, _| window.insert_hitbox(bounds, HitboxBehavior::Normal),
            move |bounds, hitbox, window, cx| {
                let (offset, max, viewport) = target.geometry();
                let drag = pointer.read(cx).drag;
                let mut thumb = offset;
                let mut length_from = max;
                if let Some(drag) = drag {
                    // A list's reported offset includes rows above the viewport that measured
                    // during the drag. Draw the thumb at the drag's own position instead, so it
                    // stays under the mouse however those rows measure. The content height is
                    // refreshed during the drag (see `Drag::limit`), so the length comes from the
                    // range the thumb was grabbed with: it cannot change while it moves.
                    if !drag.horizontal && matches!(&target, ScrollTarget::List(_)) {
                        thumb.y = px(drag.applied);
                        length_from.y = px(drag.limit);
                    }
                }
                let tracks = compute_tracks(bounds, thumb, length_from, viewport);
                let hovered = pointer.read(cx).hovered;
                let active = hovered || drag.is_some();
                let over = active || bounds.contains(&window.mouse_position());
                for track in tracks.iter().filter(|_| over) {
                    let width = if active { 8. } else { 4. };
                    let painted = if track.horizontal {
                        Bounds::new(
                            point(
                                track.track.left() + px(track.at),
                                track.track.top() + px((TRACK_WIDTH - width) / 2.),
                            ),
                            size(px(track.length), px(width)),
                        )
                    } else {
                        Bounds::new(
                            point(
                                track.track.left() + px((TRACK_WIDTH - width) / 2.),
                                track.track.top() + px(track.at),
                            ),
                            size(px(width), px(track.length)),
                        )
                    };
                    window.paint_quad(
                        PaintQuad::new(painted)
                            .background(if active {
                                theme::scrollbar_hover()
                            } else {
                                theme::scrollbar()
                            })
                            .corner_radii(px(width / 2.)),
                    );
                }
                // The track is outside the scrollable child, so wheel input
                // there needs to be routed to the same scroll handle.
                let wheel_target = target.clone();
                let wheel_hitbox = hitbox.clone();
                let wheel_tracks = tracks.clone();
                window.on_mouse_event(move |event: &gpui::ScrollWheelEvent, phase, window, cx| {
                    if !phase.bubble() || !wheel_hitbox.is_hovered(window) { return; }
                    let Some(track) = wheel_tracks.iter().find(|t| t.track.contains(&event.position)) else { return };
                    let delta = event.delta.pixel_delta(window.line_height());
                    let (mut offset, max, _) = wheel_target.geometry();
                    let old = offset;
                    if track.horizontal {
                        let change = if delta.x == px(0.) { delta.y } else { delta.x };
                        offset.x = (offset.x + change).clamp(-max.x, px(0.));
                    } else {
                        offset.y = (offset.y + delta.y).clamp(-max.y, px(0.));
                    }
                    if offset != old {
                        wheel_target.set(offset);
                        window.refresh();
                        cx.stop_propagation();
                    }
                });
                let down_target = target.clone();
                let down_pointer = pointer.clone();
                let down_tracks = tracks.clone();
                let down_focus = bar_focus.clone();
                window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
                    if !phase.bubble()
                        || event.button != MouseButton::Left
                        || !hitbox.is_hovered(window)
                    {
                        return;
                    }
                    for track in &down_tracks {
                        if !track.track.contains(&event.position) {
                            continue;
                        }
                        let position = f32::from(if track.horizontal {
                            event.position.x - track.track.left()
                        } else {
                            event.position.y - track.track.top()
                        });
                        if position >= track.at && position <= track.at + track.length {
                            down_target.dragging(true);
                            window.capture_pointer(hitbox.id);
                            let (offset, _, _) = down_target.geometry();
                            let start_offset = f32::from(if track.horizontal { offset.x } else { offset.y });
                            down_pointer.update(cx, |state, _| {
                                state.drag = Some(Drag {
                                    horizontal: track.horizontal,
                                    grab: (position - track.at) / track.length,
                                    applied: start_offset,
                                    limit: track.limit,
                                });
                                state.drag_target = Some(down_target.clone());
                            });
                        } else {
                            let (mut offset, _, _) = down_target.geometry();
                            let value = if track.horizontal {
                                &mut offset.x
                            } else {
                                &mut offset.y
                            };
                            *value = px((f32::from(*value)
                                + if position < track.at {
                                    track.page * 0.9
                                } else {
                                    -track.page * 0.9
                                })
                            .clamp(-track.limit, 0.));
                            down_target.set(offset);
                        }
                        // Thumb and track presses scroll; they must not steal focus onto the
                        // frame. Keyboard focus stays on Tab / programmatic focus only.
                        if scrollbar_press_focuses_frame() {
                            if let Some(focus) = &down_focus {
                                window.focus(focus, cx);
                            }
                        }
                        window.prevent_default();
                        cx.stop_propagation();
                        window.refresh();
                        break;
                    }
                });
                let move_target = target.clone();
                let move_pointer = pointer.clone();
                let move_thumb_released = thumb_released.clone();
                window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
                    if !phase.capture() {
                        return;
                    }
                    let drag = move_pointer.read(cx).drag;
                    let hovered = if drag.is_some() {
                        true
                    } else {
                        let (offset, max, viewport) = move_target.geometry();
                        compute_tracks(bounds, offset, max, viewport)
                            .iter()
                            .any(|track| track.track.contains(&event.position))
                    };
                    let over = bounds.contains(&event.position);
                    if (move_pointer.read(cx).hovered, move_pointer.read(cx).over) != (hovered, over) {
                        move_pointer.update(cx, |state, _| (state.hovered, state.over) = (hovered, over));
                        window.refresh();
                    }
                    if let Some(drag) = drag {
                        if event.pressed_button != Some(MouseButton::Left) {
                            move_pointer.update(cx, |state, _| state.finish_drag());
                            if let Some(released) = &move_thumb_released {
                                released.set(true);
                            }
                            window.release_pointer();
                            window.refresh();
                            return;
                        }
                        let vertical_list =
                            !drag.horizontal && matches!(&move_target, ScrollTarget::List(_));
                        if vertical_list {
                            // Let the list report the content height it has now, so the drag can
                            // see how much is really left toward the end as rows below come in and
                            // measure. The thumb keeps the length it was grabbed with.
                            move_target.refresh_drag();
                        }
                        let (offset, max, viewport) = move_target.geometry();
                        // The mouse's map to a position keeps the range the thumb was grabbed with;
                        // a refreshed height would change it mid-drag.
                        let length_from = if vertical_list {
                            point(max.x, px(drag.limit))
                        } else {
                            max
                        };
                        let tracks = compute_tracks(bounds, offset, length_from, viewport);
                        let Some(track) = tracks.iter().find(|track| track.horizontal == drag.horizontal) else {
                            return;
                        };
                        let (position, extent) = if drag.horizontal {
                            (event.position.x - track.track.left(), track.track.size.width)
                        } else {
                            (event.position.y - track.track.top(), track.track.size.height)
                        };
                        let value = drag.offset(position.into(), extent.into(), track.length, track.limit);
                        let mut target = offset;
                        if drag.horizontal {
                            target.x = px(value);
                        } else {
                            target.y = px(value);
                        }
                        if drag.horizontal
                            || matches!(move_target, ScrollTarget::Container(_))
                        {
                            move_target.set(target);
                        } else if move_target.at_end() {
                            target.y = px(reverse_from_end_offset(f32::from(max.y), drag.applied, value));
                            move_target.set(target);
                        } else if value > drag.applied {
                            // Toward the top. A list started out guessing how tall the rows above
                            // are, and finds out as they come into view: a fixed distance per
                            // mouse pixel runs out of content while the thumb still has part of
                            // the track to go. So the content covers the share of what is left of
                            // its own range that the thumb covers of the rest of its travel, and
                            // both reach the top together. The thumb stays under the mouse; only
                            // how far the content moves under it changes, and it changes as the
                            // rows measure.
                            let room = (-f32::from(offset.y)).max(0.);
                            let to_top = -drag.applied;
                            let step = if to_top > 0. {
                                (room * (value - drag.applied) / to_top).min(room)
                            } else {
                                0.
                            };
                            move_target.scroll_by(px(-step));
                        } else if value < drag.applied {
                            // Toward the bottom, the same share of what is really left: the rows
                            // below measure as they come in too, and the content reached its end
                            // while the thumb still had a stretch of track to go.
                            let room = (f32::from(max.y) + f32::from(offset.y)).max(0.);
                            let to_bottom = drag.limit + drag.applied;
                            let step = if to_bottom > 0. {
                                (room * (drag.applied - value) / to_bottom).min(room)
                            } else {
                                0.
                            };
                            move_target.scroll_by(px(step));
                        }
                        move_pointer.update(cx, |state, _| {
                            if let Some(drag) = state.drag.as_mut() {
                                drag.applied = value;
                            }
                        });
                        window.refresh();
                        cx.stop_propagation();
                    }
                });
                let up_thumb_released = thumb_released.clone();
                window.on_mouse_event(move |event: &MouseUpEvent, phase, window, cx| {
                    if phase.capture()
                        && event.button == MouseButton::Left
                        && pointer.read(cx).drag.is_some()
                    {
                        pointer.update(cx, |state, _| state.finish_drag());
                        if let Some(released) = &up_thumb_released {
                            released.set(true);
                        }
                        // capture_pointer on thumb-down must clear here. The move path
                        // releases when the button is already up, but a mouse-up with no
                        // further move leaves the scroll hitbox owning every later click.
                        if scrollbar_mouseup_releases_pointer(true) {
                            window.release_pointer();
                        }
                        window.refresh();
                        cx.stop_propagation();
                    }
                });
            },
        )
        .absolute()
        .top_0()
        .left_0()
        .size_full();
        div()
            .id(self.id)
            .relative()
            .w_full()
            .when(!self.natural_height, |frame| frame.h_full())
            .min_h_0()
            .min_w_0()
            .when(self.keyboard, |frame| {
                frame
                    .track_focus(&focus)
                    .tab_index(0)
                    .focus_visible(|style| style.shadow(frame_focus_ring()))
            })
            .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                // GPUI's track_focus registers an earlier bubble listener that focuses
                // this frame on every press unless default is prevented. Call that here
                // (still before the auto-focus listener in reverse registration order)
                // so empty chrome does not steal focus from controls.
                if mouse_press_focuses_scroll_frame(
                    self.keyboard,
                    click_focus.contains_focused(window, cx),
                ) {
                    window.focus(&click_focus, cx);
                } else {
                    window.prevent_default();
                }
            })
            .on_key_down(move |event, window, cx| {
                // Descendant text inputs and controls retain their editing keys.
                if !self.keyboard
                    || !key_focus.is_focused(window)
                    || event.keystroke.modifiers.control
                    || event.keystroke.modifiers.platform
                    || event.keystroke.modifiers.alt
                {
                    return;
                }
                if keyboard.page_key(event) {
                    cx.stop_propagation();
                    window.refresh();
                    return;
                }
                let (mut offset, max, _) = keyboard.geometry();
                let key = event.keystroke.key.as_str();
                if matches!(key, "left" | "right") && max.x > px(0.) {
                    offset.x = (offset.x + px(if key == "left" { 40. } else { -40. }))
                        .clamp(-max.x, px(0.));
                    keyboard.set(offset);
                    cx.stop_propagation();
                    window.refresh();
                    return;
                }
                offset.y = match key {
                    "up" => (offset.y + px(40.)).min(px(0.)),
                    "down" => (offset.y - px(40.)).max(-max.y),
                    _ => return,
                };
                keyboard.set(offset);
                cx.stop_propagation();
                window.refresh();
            })
            // Size the content independently of the absolute scrollbar canvas.
            // This covers ordinary divs, variable lists and uniform lists alike.
            .child(div().w_full().min_w_0().min_h_0()
                .when(!self.natural_height, |area| area.h_full())
                .map(|area| if self.horizontal { area.pb(px(gutter())) } else { area.pr(px(gutter())) })
                .child(self.content))
            .when(!crate::gui::phone::active(), |frame| frame.child(bars))
    }
}

/// Keyboard focus on a scroll frame. An outset ring is painted under the whole frame, and a
/// transparent frame shows that as a fill.
pub(crate) fn frame_focus_ring() -> Vec<gpui::BoxShadow> {
    theme::focus_ring_inset()
}

/// Whether mouse-up after a scrollbar thumb drag must release the captured pointer.
/// A finished grab without release leaves later clicks on the scroll hitbox.
pub(crate) fn scrollbar_mouseup_releases_pointer(had_grab: bool) -> bool {
    had_grab
}

/// Whether a left press on empty scroll chrome should move focus onto the frame.
///
/// GPUI's `track_focus` auto-focuses on mouse press. Allowing that on scroll frames
/// made every keyboard-enabled pane look "active" (blue inset ring once any key set
/// keyboard modality) and stole focus from controls, so later clicks felt dead. When
/// this returns false the frame's mouse-down handler calls `prevent_default` so the
/// auto-focus transfer is skipped. Tab still focuses the frame for page keys;
/// `focus_visible` keeps the ring keyboard-only.
pub(crate) fn mouse_press_focuses_scroll_frame(keyboard: bool, contains_focused: bool) -> bool {
    let _ = (keyboard, contains_focused);
    false
}

/// Whether a scrollbar thumb or track press should focus the scroll frame.
pub(crate) fn scrollbar_press_focuses_frame() -> bool {
    false
}

/// The lab's scroll-release driver. A thumb drag's mouse-up releases the pointer.
pub(crate) fn prove_scroll_release() -> Result<(), &'static str> {
    if scrollbar_mouseup_releases_pointer(true) && !scrollbar_mouseup_releases_pointer(false) {
        Ok(())
    } else {
        Err("a scrollbar mouse-up would leave the pointer captured")
    }
}

/// The lab's pane-focus-pointer driver. A mouse press on scroll chrome must not
/// move focus onto the frame (Tab still can; the ring stays keyboard-only).
pub(crate) fn prove_pane_focus_pointer() -> Result<(), &'static str> {
    if mouse_press_focuses_scroll_frame(true, false) {
        return Err("a mouse press on scroll chrome still moves focus onto the frame");
    }
    if mouse_press_focuses_scroll_frame(true, true) {
        return Err("a mouse press focuses the frame even when a descendant is focused");
    }
    if mouse_press_focuses_scroll_frame(false, false) {
        return Err("a non-keyboard scroll frame takes focus from a mouse press");
    }
    if scrollbar_press_focuses_frame() {
        return Err("a scrollbar press still moves focus onto the frame");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        frame_focus_ring, mouse_press_focuses_scroll_frame, scrollbar_mouseup_releases_pointer,
        scrollbar_press_focuses_frame, thumb,
    };
    #[test]
    fn track_hit_areas_stay_beside_the_content_and_clear_of_each_other() {
        use super::*;
        let frame = Bounds::new(point(px(21.), px(37.)), size(px(205.), px(431.)));
        for (x, y) in [(false, true), (true, false), (true, true)] {
            let mut viewport = frame;
            if x { viewport.size.height -= px(TRACK_WIDTH); }
            if y { viewport.size.width -= px(TRACK_WIDTH); }
            let max = point(px(if x { 50. } else { 0. }), px(if y { 80. } else { 0. }));
            let tracks = compute_tracks(frame, point(px(0.), px(0.)), max, viewport);
            assert_eq!(tracks.len(), x as usize + y as usize);
            for bar in tracks {
                if bar.horizontal {
                    assert_eq!(bar.track.top(), viewport.bottom());
                    assert!(bar.track.right() <= viewport.right());
                } else {
                    assert_eq!(bar.track.left(), viewport.right());
                    assert!(bar.track.bottom() <= viewport.bottom());
                }
            }
        }
    }

    #[test]
    fn a_resize_during_drag_preserves_grab_and_immediate_reversal() {
        let drag = super::Drag { horizontal: false, grab: 0.5, applied: 0., limit: 1000. };
        // Track shrinks from 1000 to 800 pixels of content range.
        assert_eq!(drag.offset(190., 200., 20., 800.), -800.);
        assert!(drag.offset(189., 200., 20., 800.) > -800.);
        assert_eq!(drag.offset(10., 200., 20., 800.), 0.);
        assert!(drag.offset(11., 200., 20., 800.) < 0.);
        assert_eq!(drag.offset(100., 200., 40., 1200.), -600.);
    }

    #[test]
    fn reversing_from_a_shrunk_bottom_moves_immediately_from_live_range() {
        // Drag started at limit 1000, reached bottom (applied = -1000), remeasurement shrank live
        // range to 800. A small upward drag (value = -990) must move off -800 immediately instead
        // of clamping -990 to -800 and sticking at the bottom.
        let reversed = super::reverse_from_end_offset(800., -1000., -990.);
        assert_eq!(reversed, -792.);
        assert!(reversed > -800.);
        assert_eq!(super::reverse_from_end_offset(800., -1000., -1000.), -800.);
        assert_eq!(super::reverse_from_end_offset(800., -1000., 0.), 0.);
    }

    #[test]
    fn thumb_tracks_endpoints_and_clamps() {
        assert_eq!(thumb(200., 200., 600., 0.), (0., 50.));
        assert_eq!(thumb(200., 200., 600., -600.), (150., 50.));
        assert_eq!(thumb(200., 200., 600., -900.), (150., 50.));
        assert_eq!(thumb(200., 200., 10000., 0.).1, 32.);
        assert_eq!(thumb(20., 20., 1000., 0.), (0., 16.));
        assert_eq!(thumb(20., 20., 1000., -1000.), (4., 16.));
    }

    #[test]
    fn a_keyboard_scroll_frame_focus_ring_does_not_fill_the_frame() {
        assert!(
            frame_focus_ring().iter().all(|shadow| shadow.inset),
            "an outset shadow is painted under a transparent frame"
        );
    }

    #[test]
    fn a_scrollbar_mouseup_releases_the_captured_pointer() {
        assert!(scrollbar_mouseup_releases_pointer(true));
        assert!(!scrollbar_mouseup_releases_pointer(false));
    }

    #[test]
    fn a_mouse_press_does_not_focus_the_scroll_frame() {
        assert!(
            !mouse_press_focuses_scroll_frame(true, false),
            "empty chrome must not steal focus on mouse press"
        );
        assert!(!mouse_press_focuses_scroll_frame(true, true));
        assert!(!mouse_press_focuses_scroll_frame(false, false));
        assert!(
            !scrollbar_press_focuses_frame(),
            "a scrollbar press must not focus the frame"
        );
    }
}

#[cfg(all(test, feature = "gui-shot"))]
mod interaction_tests {
    use super::*;
    use gpui::{list, Context, FocusHandle, ListAlignment, ListOffset, Render, TestApp};
    use std::{cell::Cell, rc::Rc};

    struct Page {
        scroll: ScrollHandle,
        clicks: Rc<Cell<usize>>,
        control: FocusHandle,
        keys: usize,
    }
    impl Render for Page {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let clicks = self.clicks.clone();
            scroll_frame(
                "test-page",
                self.scroll.clone(),
                div()
                    .id("content")
                    .size_full()
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll)
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .id("control")
                            .h(px(40.))
                            .flex_none()
                            .track_focus(&self.control)
                            .on_key_down(cx.listener(|this, _, _, cx| {
                                this.keys += 1;
                                cx.stop_propagation();
                            }))
                            .on_click(move |_, _, _| clicks.set(clicks.get() + 1)),
                    )
                    .children((1..50).map(|ix| div().id(ix).h(px(40.)).flex_none())),
            )
        }
    }

    #[test]
    fn track_drag_wheel_and_child_clicks() {
        let mut app = TestApp::new();
        let mut window = app.open_window(|_, cx| Page {
            scroll: ScrollHandle::new(),
            clicks: Rc::new(Cell::new(0)),
            control: cx.focus_handle(),
            keys: 0,
        });
        window.draw();
        let bounds = window.read(|page, _| page.scroll.bounds());
        let x = bounds.right() + px(TRACK_WIDTH / 2.);
        window.simulate_scroll(point(x, bounds.top() + px(20.)), point(px(0.), px(-60.)));
        window.draw();
        window.read(|page, _| assert!(page.scroll.offset().y < px(0.)));
        window.update(|page, _, _| page.scroll.set_offset(point(px(0.), px(0.))));
        window.draw();
        window.simulate_click(point(x, bounds.bottom() - px(25.)), MouseButton::Left);
        window.draw();
        window.read(|page, _| assert!(page.scroll.offset().y < px(0.)));
        window.update(|page, _, _| page.scroll.set_offset(point(px(0.), px(0.))));
        window.draw();
        window.simulate_mouse_down(point(x, bounds.top() + px(10.)), MouseButton::Left);
        let end = point(x, bounds.bottom() - px(3.));
        window.simulate_event(MouseMoveEvent {
            position: end,
            modifiers: Default::default(),
            pressed_button: Some(MouseButton::Left),
        });
        window.draw();
        window.simulate_mouse_up(end, MouseButton::Left);
        window.draw();
        window.read(|page, _| {
            assert!((page.scroll.offset().y + page.scroll.max_offset().y).abs() < px(1.))
        });
        window.update(|page, _, _| page.scroll.set_offset(point(px(0.), px(0.))));
        window.draw();
        window.simulate_click(bounds.origin + point(px(20.), px(20.)), MouseButton::Left);
        window.read(|page, _| assert_eq!(page.clicks.get(), 1));
        window.simulate_scroll(
            bounds.origin + point(px(30.), px(30.)),
            point(px(0.), px(-120.)),
        );
        window.draw();
        window.read(|page, _| assert!(page.scroll.offset().y < px(0.)));
    }

    #[test]
    fn a_mouse_click_keeps_focus_off_the_scroll_frame_and_clicks_still_work() {
        let mut app = TestApp::new();
        let mut window = app.open_window(|_, cx| Page {
            scroll: ScrollHandle::new(),
            clicks: Rc::new(Cell::new(0)),
            control: cx.focus_handle(),
            keys: 0,
        });
        window.draw();
        window.update(|page, window, cx| window.focus(&page.control, cx));
        window.draw();
        window.update(|page, window, _| assert!(page.control.is_focused(window)));
        let bounds = window.read(|page, _| page.scroll.bounds());
        // Empty chrome below the control: must not steal focus onto the frame.
        window.simulate_click(
            bounds.origin + point(px(20.), px(80.)),
            MouseButton::Left,
        );
        window.draw();
        window.update(|page, window, _| {
            assert!(
                page.control.is_focused(window),
                "a mouse press on scroll chrome stole focus from the control"
            );
        });
        window.simulate_click(bounds.origin + point(px(20.), px(20.)), MouseButton::Left);
        window.read(|page, _| assert_eq!(page.clicks.get(), 1));
    }

    #[test]
    fn keyboard_scrolls_focused_page_and_preserves_control_keys() {
        let mut app = TestApp::new();
        let mut window = app.open_window(|_, cx| Page {
            scroll: ScrollHandle::new(),
            clicks: Rc::new(Cell::new(0)),
            control: cx.focus_handle(),
            keys: 0,
        });
        window.draw();
        window.update(|_, window, cx| window.focus_next(cx));
        window.simulate_keystroke("pagedown");
        window.draw();
        window.read(|page, _| assert!(page.scroll.offset().y < px(0.)));
        window.simulate_keystroke("end");
        window.draw();
        window.read(|page, _| {
            assert!((page.scroll.offset().y + page.scroll.max_offset().y).abs() < px(1.))
        });
        window.simulate_keystroke("home");
        window.draw();
        window.read(|page, _| assert_eq!(page.scroll.offset().y, px(0.)));
        window.update(|page, window, cx| window.focus(&page.control, cx));
        window.simulate_keystroke("pagedown");
        window.draw();
        window.read(|page, _| {
            assert_eq!(page.keys, 1);
            assert_eq!(page.scroll.offset().y, px(0.));
        });
    }
    struct VirtualPage {
        list: ListState,
    }
    impl Render for VirtualPage {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            scroll_frame(
                "virtual-page",
                self.list.clone(),
                list(self.list.clone(), |ix, _, _| {
                    div().id(ix).h(px(40.)).into_any_element()
                })
                .size_full(),
            )
            .keyboard(false)
        }
    }

    #[test]
    fn virtual_list_freezes_geometry_and_ends_drag_on_release() {
        let mut app = TestApp::new();
        let mut window = app.open_window(|_, _| VirtualPage {
            list: ListState::new(100, ListAlignment::Top, px(200.)).measure_all(),
        });
        window.draw();
        let bounds = window.read(|page, _| page.list.viewport_bounds());
        let x = bounds.right() + px(TRACK_WIDTH / 2.);
        window.simulate_mouse_down(point(x, bounds.top() + px(10.)), MouseButton::Left);
        window.read(|page, _| assert!(page.list.is_scrollbar_dragging()));
        let end = point(x, bounds.bottom() - px(3.));
        window.simulate_event(MouseMoveEvent {
            position: end,
            modifiers: Default::default(),
            pressed_button: Some(MouseButton::Left),
        });
        window.draw();
        window.read(|page, _| assert!(page.list.logical_scroll_top().item_ix > 0));
        window.simulate_mouse_up(end, MouseButton::Left);
        window.draw();
        window.read(|page, _| assert!(!page.list.is_scrollbar_dragging()));
    }

    #[test]
    fn bottom_aligned_history_can_leave_and_return_to_latest() {
        let mut app = TestApp::new();
        let mut window = app.open_window(|_, _| VirtualPage {
            list: ListState::new(100, ListAlignment::Bottom, px(200.)).measure_all(),
        });
        window.draw();
        window.read(|page, _| assert_eq!(page.list.is_scrolled_to_end(), Some(true)));
        let bounds = window.read(|page, _| page.list.viewport_bounds());
        let x = bounds.right() + px(TRACK_WIDTH / 2.);
        let top = point(x, bounds.top() + px(3.));
        window.simulate_mouse_down(point(x, bounds.bottom() - px(10.)), MouseButton::Left);
        window.simulate_event(MouseMoveEvent {
            position: top,
            modifiers: Default::default(),
            pressed_button: Some(MouseButton::Left),
        });
        window.draw();
        window.simulate_mouse_up(top, MouseButton::Left);
        window.draw();
        window.read(|page, _| assert_eq!(page.list.is_scrolled_to_end(), Some(false)));
        window.simulate_mouse_down(point(x, bounds.top() + px(10.)), MouseButton::Left);
        let end = point(x, bounds.bottom() - px(3.));
        window.simulate_event(MouseMoveEvent {
            position: end,
            modifiers: Default::default(),
            pressed_button: Some(MouseButton::Left),
        });
        window.draw();
        window.simulate_mouse_up(end, MouseButton::Left);
        window.draw();
        window.read(|page, _| assert_eq!(page.list.is_scrolled_to_end(), Some(true)));
    }

    #[test]
    fn a_height_estimate_keeps_the_thumb_usable_before_rows_are_measured() {
        struct EstimatedPage {
            list: ListState,
        }
        impl Render for EstimatedPage {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                scroll_frame(
                    "estimated-page",
                    self.list.clone(),
                    list(self.list.clone(), |ix, _, _| {
                        div().id(ix).h(px(40.)).into_any_element()
                    })
                    .size_full(),
                )
                .keyboard(false)
            }
        }

        let mut app = TestApp::new();
        let mut window = app.open_window(|_, _| EstimatedPage {
            // 200 rows of 40 px: the estimate is the only thing that knows the height of every
            // row the first frame has not drawn yet.
            list: ListState::new(200, ListAlignment::Bottom, px(200.)).with_uniform_item_height(px(40.)),
        });
        window.draw();
        let bounds = window.read(|page, _| page.list.viewport_bounds());
        let x = bounds.right() + px(TRACK_WIDTH / 2.);
        // Every row has a height before it is drawn, so the thumb describes the whole list.
        let whole = (px(200. * 40.) - bounds.size.height).max(px(0.));
        window.read(|page, _| assert_eq!(page.list.max_offset_for_scrollbar().y, whole));
        window.simulate_mouse_down(point(x, bounds.bottom() - px(10.)), MouseButton::Left);
        window.read(|page, _| assert!(page.list.is_scrollbar_dragging()));
        let end = point(x, bounds.top() + px(f32::from(bounds.size.height) * 0.4));
        window.simulate_event(MouseMoveEvent {
            position: end,
            modifiers: Default::default(),
            pressed_button: Some(MouseButton::Left),
        });
        window.draw();
        // Every row was already the same height, so the range is still the whole list: the thumb
        // keeps the length it was grabbed with and cannot change while it moves.
        window.read(|page, _| assert_eq!(page.list.max_offset_for_scrollbar().y, whole));
        window.simulate_mouse_up(end, MouseButton::Left);
        window.draw();
        window.read(|page, _| {
            assert!(!page.list.is_scrollbar_dragging());
            assert_eq!(page.list.is_scrolled_to_end(), Some(false));
            let top = page.list.logical_scroll_top().item_ix;
            assert!((40..160).contains(&top), "a drag to 40% landed at row {top}");
        });
    }

    /// Dragging a list's thumb never lurches. A list used to be set to the absolute offset the
    /// mouse asked for, and that offset is resolved through the live row heights: a row above the
    /// viewport measuring for the first time during the drag moved every row below it by the
    /// difference, so the content jumped. It is now moved by a distance (see
    /// `ScrollTarget::scroll_by`), scaled so both ends are met, and one step of the mouse is one
    /// small change of that rate rather than a jump.
    #[test]
    fn a_thumb_drag_through_unmeasured_rows_does_not_lurch() {
        struct RaggedPage {
            list: ListState,
        }
        impl RaggedPage {
            // Tall and short rows, none of them the 64 px estimate: each one that measures for
            // the first time during the drag is a chance to lurch.
            fn height(ix: usize) -> f32 {
                if ix % 5 == 0 { 96. } else { 28. }
            }
        }
        impl Render for RaggedPage {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                scroll_frame(
                    "ragged-page",
                    self.list.clone(),
                    list(self.list.clone(), |ix, _, _| {
                        div().id(ix).h(px(RaggedPage::height(ix))).into_any_element()
                    })
                    .size_full(),
                )
                .keyboard(false)
            }
        }

        fn snapshot(window: &gpui::TestAppWindow<RaggedPage>) -> Vec<(usize, f32)> {
            window.read(|page, _| {
                let top = page.list.logical_scroll_top().item_ix;
                (top..(top + 40).min(page.list.item_count()))
                    .filter_map(|ix| page.list.bounds_for_item(ix).map(|bounds| (ix, f32::from(bounds.top()))))
                    .collect()
            })
        }

        let mut app = TestApp::new();
        let mut window = app.open_window(|_, _| RaggedPage {
            // Every row starts at the estimate. Only the rows drawn before the drag have a real
            // height, so dragging up crosses rows of both kinds.
            list: ListState::new(300, ListAlignment::Bottom, px(400.)).with_uniform_item_height(px(64.)),
        });
        window.draw();
        let bounds = window.read(|page, _| page.list.viewport_bounds());
        let x = bounds.right() + px(TRACK_WIDTH / 2.);
        window.simulate_mouse_down(point(x, bounds.bottom() - px(10.)), MouseButton::Left);
        let mut mouse_y = f32::from(bounds.bottom()) - 10.;
        // Step once first: at the tail no row is at the top of the viewport to follow.
        mouse_y -= 2.;
        window.simulate_event(MouseMoveEvent {
            position: point(x, px(mouse_y)),
            modifiers: Default::default(),
            pressed_button: Some(MouseButton::Left),
        });
        window.draw();
        let mut previous = snapshot(&window);
        let mut steps = Vec::new();
        for _ in 0..39 {
            mouse_y -= 2.;
            window.simulate_event(MouseMoveEvent {
                position: point(x, px(mouse_y)),
                modifiers: Default::default(),
                pressed_button: Some(MouseButton::Left),
            });
            window.draw();
            let now = snapshot(&window);
            // How far the content moved on screen, from a row both frames show.
            let moved = previous
                .iter()
                .find_map(|(ix, before)| now.iter().find(|(jx, _)| jx == ix).map(|(_, after)| after - before))
                .expect("a row stays on screen from one step of the drag to the next");
            steps.push(moved);
            previous = now;
        }
        let first = steps[0];
        assert!(first > 0., "dragging the thumb up should move the content down: {steps:?}");
        for (step, pair) in steps.windows(2).enumerate() {
            let (before, after) = (pair[0], pair[1]);
            assert!(
                (after - before).abs() < 0.5,
                "step {} moved the content {after} px after {before} the step before: one mouse \
                 step must not jump the content: {steps:?}",
                step + 1
            );
        }
    }

    /// A thumb drag up ends where the content does. The list guessed each row above at 64 px, but
    /// they are 96 or 28 px, and they take their real height as the drag brings them into view: a
    /// fixed distance per mouse pixel reached the top with the thumb still a fifth of the track
    /// away. The drag now gives the content the share of its own remaining range that the thumb
    /// covers of the rest of its travel, so the first frame showing the very top is also the frame
    /// showing the thumb at the top. Both ends are met; nothing jumps on the way (the test above).
    #[test]
    fn a_thumb_drag_and_the_content_reach_the_top_together() {
        struct RaggedPage {
            list: ListState,
        }
        impl Render for RaggedPage {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                scroll_frame(
                    "ragged-end-page",
                    self.list.clone(),
                    list(self.list.clone(), |ix, _, _| {
                        let height = if ix % 5 == 0 { 96. } else { 28. };
                        div().id(ix).h(px(height)).into_any_element()
                    })
                    .size_full(),
                )
                .keyboard(false)
            }
        }

        let mut app = TestApp::new();
        let mut window = app.open_window(|_, _| RaggedPage {
            list: ListState::new(300, ListAlignment::Bottom, px(400.))
                .with_uniform_item_height(px(64.)),
        });
        window.draw();
        let bounds = window.read(|page, _| page.list.viewport_bounds());
        let x = bounds.right() + px(TRACK_WIDTH / 2.);
        let start_y = f32::from(bounds.bottom()) - 10.;
        window.simulate_mouse_down(point(x, px(start_y)), MouseButton::Left);
        let (start_offset, limit) = window.read(|page, _| {
            (
                page.list.scroll_px_offset_for_scrollbar().y,
                page.list.max_offset_for_scrollbar().y,
            )
        });
        assert_eq!(start_offset, -limit, "the drag starts pinned at the tail");
        // Where the mouse must be for the thumb to touch the top of the track: the thumb is drawn
        // from the drag's own position, and that position follows the mouse one for one.
        let track = f32::from(bounds.size.height) - 6.;
        let (_, length) = thumb(
            track,
            f32::from(bounds.size.height),
            f32::from(limit),
            f32::from(start_offset),
        );
        let thumb_top_y = start_y - (track - length);
        let mut top_at = None;
        let mut mouse_y = start_y;
        for step in 0..2_000 {
            mouse_y -= 1.;
            if mouse_y < f32::from(bounds.top()) {
                break;
            }
            window.simulate_event(MouseMoveEvent {
                position: point(x, px(mouse_y)),
                modifiers: Default::default(),
                pressed_button: Some(MouseButton::Left),
            });
            window.draw();
            let at_top = window.read(|page, _| {
                let top = page.list.logical_scroll_top();
                let offset = page.list.scroll_px_offset_for_scrollbar().y;
                top.item_ix == 0 && top.offset_in_item == px(0.) && offset == px(0.)
            });
            if at_top {
                top_at = Some((step, mouse_y));
                break;
            }
        }
        let (step, mouse_y) = top_at.expect("a drag to the top of the track reaches the top");
        assert!(
            (mouse_y - thumb_top_y).abs() <= 2.,
            "step {step}: the content reached the top at y={mouse_y}, but the thumb reaches the top \
             at y={thumb_top_y} (start {start_y}, travel {})",
            track - length
        );
    }

    /// The other end reads the same. Dragging the thumb down from the top reaches the content's end
    /// when the thumb reaches the bottom of the track, though the rows below measure as they come
    /// in and the content height they add is only guessed until they do.
    #[test]
    fn a_thumb_drag_down_and_the_content_reach_the_bottom_together() {
        struct RaggedPage {
            list: ListState,
        }
        impl Render for RaggedPage {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                scroll_frame(
                    "ragged-bottom-page",
                    self.list.clone(),
                    list(self.list.clone(), |ix, _, _| {
                        let height = if ix % 5 == 0 { 96. } else { 28. };
                        div().id(ix).h(px(height)).into_any_element()
                    })
                    .size_full(),
                )
                .keyboard(false)
            }
        }

        let mut app = TestApp::new();
        let mut window = app.open_window(|_, _| RaggedPage {
            list: ListState::new(300, ListAlignment::Bottom, px(400.))
                .with_uniform_item_height(px(64.)),
        });
        window.draw();
        window.update(|page, _, _| {
            page.list.set_offset_from_scrollbar(point(px(0.), px(0.)));
        });
        window.draw();
        let bounds = window.read(|page, _| page.list.viewport_bounds());
        let x = bounds.right() + px(TRACK_WIDTH / 2.);
        let start_y = f32::from(bounds.top()) + 3. + 10.;
        let track = f32::from(bounds.size.height) - 6.;
        window.simulate_mouse_down(point(x, px(start_y)), MouseButton::Left);
        let (start_offset, limit) = window.read(|page, _| {
            (
                page.list.scroll_px_offset_for_scrollbar().y,
                page.list.max_offset_for_scrollbar().y,
            )
        });
        assert_eq!(start_offset, px(0.), "the drag starts with the content at the top");
        let (at, length) = thumb(
            track,
            f32::from(bounds.size.height),
            f32::from(limit),
            f32::from(start_offset),
        );
        assert_eq!(at, 0., "the thumb starts at the top of the track");
        // The thumb is drawn from the drag's own position, which tracks the mouse one for one, so
        // it reaches the bottom of the track when the mouse has gone `travel` pixels.
        let thumb_bottom_y = start_y + (track - length);
        let mut end_at = None;
        let mut mouse_y = start_y;
        for step in 0..2_000 {
            mouse_y += 1.;
            if mouse_y > f32::from(bounds.bottom()) {
                break;
            }
            window.simulate_event(MouseMoveEvent {
                position: point(x, px(mouse_y)),
                modifiers: Default::default(),
                pressed_button: Some(MouseButton::Left),
            });
            window.draw();
            let at_end = window.read(|page, _| {
                page.list.logical_scroll_top().item_ix == page.list.item_count()
                    && page.list.is_scrolled_to_end() == Some(true)
            });
            if at_end {
                end_at = Some((step, mouse_y));
                break;
            }
        }
        let (step, mouse_y) = end_at.expect("a drag to the bottom of the track reaches the end");
        assert!(
            (mouse_y - thumb_bottom_y).abs() <= 2.,
            "step {step}: the content reached the end at y={mouse_y}, but the thumb reaches the \
             bottom at y={thumb_bottom_y} (start {start_y}, travel {})",
            track - length
        );
    }

    /// A list thumb stays under the mouse while the rows above it measure. The list's own offset
    /// runs ahead of the mouse: it resolves that offset through the rows above the viewport, and
    /// those replace their 64 px hint with their real 28 px height as the drag brings them into
    /// the overdraw. The thumb is drawn from the drag's own position instead (see the paint in
    /// `ScrollFrame`), so a press where the mouse has dragged lands on the thumb, not the track.
    #[test]
    fn a_list_thumb_stays_under_the_mouse_while_rows_above_are_measured() {
        struct ShortPage {
            list: ListState,
        }
        impl Render for ShortPage {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                scroll_frame(
                    "short-page",
                    self.list.clone(),
                    list(self.list.clone(), |ix, _, _| {
                        // Every row is far shorter than the hint, so the list's own offset moves a
                        // long way as the drag measures the rows above.
                        div().id(ix).h(px(28.)).into_any_element()
                    })
                    .size_full(),
                )
                .keyboard(false)
            }
        }

        let mut app = TestApp::new();
        let mut window = app.open_window(|_, _| ShortPage {
            list: ListState::new(2_000, ListAlignment::Bottom, px(400.))
                .with_uniform_item_height(px(64.)),
        });
        window.draw();
        let bounds = window.read(|page, _| page.list.viewport_bounds());
        let x = bounds.right() + px(TRACK_WIDTH / 2.);
        let mut mouse_y = f32::from(bounds.bottom()) - 10.;
        window.simulate_mouse_down(point(x, px(mouse_y)), MouseButton::Left);
        for _ in 0..40 {
            mouse_y -= 2.;
            window.simulate_event(MouseMoveEvent {
                position: point(x, px(mouse_y)),
                modifiers: Default::default(),
                pressed_button: Some(MouseButton::Left),
            });
            window.draw();
        }
        // The last draw painted the thumb at the mouse. Press there: a thumb press starts a new
        // drag and leaves the content alone, while a track press pages the list by the viewport.
        let before = window.read(|page, _| page.list.scroll_px_offset_for_scrollbar().y);
        window.simulate_mouse_down(point(x, px(mouse_y)), MouseButton::Left);
        let after = window.read(|page, _| page.list.scroll_px_offset_for_scrollbar().y);
        assert_eq!(
            before, after,
            "a press at the mouse should land on the thumb, not the track"
        );
    }

    /// Dragging down through rows shorter than the estimate shrinks the live scrollable range while
    /// the drag reaches the pinned bottom. Reversing upward by one step must leave the bottom
    /// immediately rather than clamping against the shrunk range and sticking.
    #[test]
    fn a_reverse_drag_after_reaching_the_bottom_moves_immediately_when_remeasurement_shrank_the_list() {
        struct ShortPage {
            list: ListState,
        }
        impl Render for ShortPage {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                scroll_frame(
                    "shrunk-reverse-page",
                    self.list.clone(),
                    list(self.list.clone(), |ix, _, _| {
                        div().id(ix).h(px(28.)).into_any_element()
                    })
                    .size_full(),
                )
                .keyboard(false)
            }
        }

        let mut app = TestApp::new();
        let mut window = app.open_window(|_, _| ShortPage {
            list: ListState::new(300, ListAlignment::Bottom, px(400.))
                .with_uniform_item_height(px(64.)),
        });
        window.draw();
        window.update(|page, _, _| {
            page.list.set_offset_from_scrollbar(point(px(0.), px(0.)));
        });
        window.draw();
        let bounds = window.read(|page, _| page.list.viewport_bounds());
        let x = bounds.right() + px(TRACK_WIDTH / 2.);
        let start_y = f32::from(bounds.top()) + 3. + 10.;
        let track = f32::from(bounds.size.height) - 6.;
        window.simulate_mouse_down(point(x, px(start_y)), MouseButton::Left);
        let initial_limit = window.read(|page, _| f32::from(page.list.max_offset_for_scrollbar().y));
        let (_, length) = thumb(track, f32::from(bounds.size.height), initial_limit, 0.);
        let bottom_y = start_y + (track - length);
        let mut mouse_y = start_y;
        while mouse_y < bottom_y {
            mouse_y = (mouse_y + 4.).min(bottom_y);
            window.simulate_event(MouseMoveEvent {
                position: point(x, px(mouse_y)),
                modifiers: Default::default(),
                pressed_button: Some(MouseButton::Left),
            });
            window.draw();
        }
        let (at_end, live_limit) = window.read(|page, _| {
            (
                page.list.is_scrolled_to_end(),
                f32::from(page.list.max_offset_for_scrollbar().y),
            )
        });
        assert_eq!(at_end, Some(true), "drag down should reach the pinned bottom");
        assert!(
            live_limit < initial_limit - 1000.,
            "remeasuring shorter rows should shrink the live range ({live_limit} vs {initial_limit})"
        );
        // First reverse step upward from the bottom must immediately leave the end.
        mouse_y -= 2.;
        window.simulate_event(MouseMoveEvent {
            position: point(x, px(mouse_y)),
            modifiers: Default::default(),
            pressed_button: Some(MouseButton::Left),
        });
        window.draw();
        let (after_end, after_offset) = window.read(|page, _| {
            (
                page.list.is_scrolled_to_end(),
                f32::from(page.list.scroll_px_offset_for_scrollbar().y),
            )
        });
        assert_ne!(after_end, Some(true), "first upward move must leave the pinned bottom");
        assert!(
            after_offset > -live_limit,
            "content must move off the bottom immediately ({after_offset} vs -{live_limit})"
        );
    }

    struct HorizontalPage {
        scroll: ScrollHandle,
    }
    impl Render for HorizontalPage {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            scroll_frame(
                "horizontal-page",
                self.scroll.clone(),
                div()
                    .id("horizontal-content")
                    .size_full()
                    .overflow_x_scroll()
                    .track_scroll(&self.scroll)
                    .child(div().w(px(4000.)).h(px(40.))),
            )
            .horizontal()
        }
    }

    #[test]
    fn horizontal_track_and_thumb_reach_the_end() {
        let mut app = TestApp::new();
        let mut window = app.open_window(|_, _| HorizontalPage {
            scroll: ScrollHandle::new(),
        });
        window.draw();
        let bounds = window.read(|page, _| page.scroll.bounds());
        let y = bounds.bottom() + px(TRACK_WIDTH / 2.);
        window.simulate_click(point(bounds.right() - px(25.), y), MouseButton::Left);
        window.draw();
        window.read(|page, _| assert!(page.scroll.offset().x < px(0.)));
        window.update(|page, _, _| page.scroll.set_offset(point(px(0.), px(0.))));
        window.draw();
        window.simulate_mouse_down(point(bounds.left() + px(10.), y), MouseButton::Left);
        let end = point(bounds.right() - px(3.), y);
        window.simulate_event(MouseMoveEvent {
            position: end,
            modifiers: Default::default(),
            pressed_button: Some(MouseButton::Left),
        });
        window.draw();
        window.simulate_mouse_up(end, MouseButton::Left);
        window.draw();
        window.read(|page, _| {
            assert!((page.scroll.offset().x + page.scroll.max_offset().x).abs() < px(1.))
        });
    }
    struct ContentPage {
        scroll: ScrollHandle,
    }
    impl Render for ContentPage {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
                .size_full()
                .flex()
                .flex_col()
                .child(
                    scroll_frame(
                        "natural-content",
                        self.scroll.clone(),
                        div()
                            .id("code-content")
                            .overflow_x_scroll()
                            .track_scroll(&self.scroll)
                            .pb(px(16.))
                            .child(div().w(px(4000.)).h(px(80.))),
                    )
                    .horizontal().fit_content(),
                )
                .child(div().h(px(40.)).flex_none())
        }
    }

    #[test]
    fn horizontal_content_keeps_its_natural_height() {
        let mut app = TestApp::new();
        let mut window = app.open_window(|_, _| ContentPage {
            scroll: ScrollHandle::new(),
        });
        window.draw();
        window.read(|page, _| {
            assert_eq!(page.scroll.bounds().size.height, px(96.));
            assert!(page.scroll.max_offset().x > px(0.));
            assert_eq!(page.scroll.max_offset().y, px(0.));
        });
    }

    struct ShrinkingPage {
        list: ListState,
        notice: Rc<Cell<bool>>,
    }
    impl Render for ShrinkingPage {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let notice = self.notice.get();
            div()
                .size_full()
                .flex()
                .flex_col()
                .child(
                    div().flex_1().min_h_0().child(
                        scroll_frame(
                            "shrinking-list",
                            self.list.clone(),
                            list(self.list.clone(), |ix, _, _| {
                                div().id(ix).h(px(40.)).into_any_element()
                            })
                            .size_full(),
                        )
                        .keyboard(false),
                    ),
                )
                .when(notice, |page| page.child(div().id("notice-row").flex_none().h(px(36.))))
        }
    }

    #[test]
    fn a_bottom_pinned_list_stays_at_its_end_when_an_in_flow_row_shrinks_the_viewport() {
        let mut app = TestApp::new();
        let notice = Rc::new(Cell::new(false));
        let list = ListState::new(100, ListAlignment::Bottom, px(200.)).measure_all();
        let mut window = app.open_window(|_, _| ShrinkingPage {
            list: list.clone(),
            notice: notice.clone(),
        });
        window.draw();
        let (before_height, before_end, before_offset, before_max) = window.read(|page, _| {
            (
                page.list.viewport_bounds().size.height,
                page.list.is_scrolled_to_end(),
                page.list.scroll_px_offset_for_scrollbar().y,
                page.list.max_offset_for_scrollbar().y,
            )
        });
        assert_eq!(before_end, Some(true));
        assert_eq!(before_offset, -before_max, "pinned to the newest row");

        window.update(|page, _, cx| {
            page.notice.set(true);
            cx.notify();
        });
        window.draw();
        let (after_height, after_end, after_offset, after_max) = window.read(|page, _| {
            (
                page.list.viewport_bounds().size.height,
                page.list.is_scrolled_to_end(),
                page.list.scroll_px_offset_for_scrollbar().y,
                page.list.max_offset_for_scrollbar().y,
            )
        });
        assert_eq!(before_height - after_height, px(36.), "the row takes its height from the list");
        assert_eq!(after_max - before_max, px(36.), "the whole extra height is at the bottom");
        assert_eq!(after_end, Some(true), "a pinned reader stays at the end");
        assert_eq!(after_offset, -after_max, "the newest row stays wholly visible at the end");

        // A reader scrolled up keeps the same row at the top when the row appears.
        window.update(|page, _, cx| {
            page.notice.set(false);
            page.list.scroll_to(ListOffset { item_ix: 20, offset_in_item: px(8.) });
            cx.notify();
        });
        window.draw();
        let top_before = window.read(|page, _| page.list.logical_scroll_top());
        window.update(|page, _, cx| {
            page.notice.set(true);
            cx.notify();
        });
        window.draw();
        let top_after = window.read(|page, _| page.list.logical_scroll_top());
        assert_eq!((top_after.item_ix, top_after.offset_in_item), (top_before.item_ix, top_before.offset_in_item));
        assert_eq!(top_after.item_ix, 20);
    }
}
