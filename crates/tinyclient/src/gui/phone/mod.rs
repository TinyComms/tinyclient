//! The mobile layout. Its home is the desktop's own rail and
//! sidebar side by side (the rail at `layout::RAIL_WIDTH`), and whatever the sidebar opens is
//! pushed over it full-screen: a conversation, then the right pane's page (Details, members, a
//! thread, a profile). Menus open as bottom sheets, the switcher full-screen.

pub mod conversation;
pub mod swipe;
pub mod tokens;
#[cfg(any(target_os = "android", target_os = "ios"))]
mod sharing;

use crate::gui::components::{fade_in, icon_button, photo_button, scrim};
use crate::gui::state::{Shell, Snapshot};
use crate::gui::theme;
use crate::gui::phone::tokens::PhoneType;
use gpui::{div, prelude::*, px, AnyElement, Context, Div, MouseButton, Pixels, Point, Window};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// This window is a phone, set once per frame from its width. One window, one form, read by
/// deep modules that would otherwise have to thread the width through every signature — the
/// same bargain `theme::text_step` makes.
static ACTIVE: AtomicBool = AtomicBool::new(false);

pub fn set_active(on: bool) {
    ACTIVE.store(on, Ordering::Relaxed);
    // What the window says of the machine it is on follows its form: "this phone".
    crate::host::set_phone(on);
}

pub fn active() -> bool {
    ACTIVE.load(Ordering::Relaxed)
}

/// Whether a window `width` wide is a phone, given whether it was one a frame ago. A phone is
/// under `layout::PHONE`; once a window is a phone it stays one until it is 40 pt wider than that,
/// so a width that hovers at the edge (a split screen being dragged, a fold opening) does not
/// flip the layout every frame.
///
/// A phone turned on its side is still a phone: what decides is the device, not the window's
/// width. On Android and iOS that is the screen's shorter side (a phone's is under 600 pt, a
/// tablet's is not, so a tablet in either orientation may use the desktop layout).
/// Only the screenshot harness can simulate a phone on a desktop.
pub fn form(was_phone: bool, width: f32, height: f32) -> bool {
    if HANDHELD {
        return mobile_form(was_phone, width, height);
    }
    cfg!(feature = "gui-shot") && mobile_form(was_phone, width,
        if height < crate::gui::layout::WINDOW_MIN.1 { height } else { f32::INFINITY })
}

fn mobile_form(was_phone: bool, width: f32, height: f32) -> bool {
    let edge = crate::gui::layout::PHONE;
    let side = width.min(height);
    if was_phone {
        side < edge + 40.
    } else {
        side < edge
    }
}

/// Built for a phone or a tablet, whose window is the whole screen.
pub const HANDHELD: bool = cfg!(any(target_os = "android", target_os = "ios"));

/// How long a finger rests on a row before it is a long press: the row's menu, not a tap.
pub const LONG_PRESS: Duration = Duration::from_millis(450);

/// A touch screen's long press over the element this is laid inside (its parent must be
/// `relative`): `act` runs where the finger went down, and the press is claimed, so lifting the
/// finger is not a tap too. A mouse never makes one; a mouse's long press is the press timer the
/// rows and messages keep (`State::press_held`, `press_message`). gpui-ce delivers a finger's
/// mouse-down only when it lifts, so that timer never runs on a touch screen: this is what does.
pub fn long_press(act: impl Fn(&gpui::LongPressEvent, &mut Window, &mut gpui::App) + 'static) -> impl IntoElement {
    gpui::canvas(
        |bounds, window, _| window.insert_hitbox(bounds, gpui::HitboxBehavior::Normal),
        move |_, hitbox, window, _| {
            window.on_mouse_event(move |event: &gpui::LongPressEvent, phase, window, cx| {
                if !phase.bubble() || event.phase != gpui::TouchPhase::Started || window.default_prevented() || !hitbox.is_hovered(window) {
                    return;
                }
                window.prevent_default();
                cx.stop_propagation();
                act(event, window, cx);
            });
        },
    )
    .absolute()
    .top_0()
    .left_0()
    .size_full()
}

/// A finger's drag that starts on the element this is laid inside (its parent `relative`): the
/// touch is claimed as a drag, not a tap or a scroll, and `act` hears each of its phases. A
/// finger's mouse events come only when it lifts, so a drag on a touch screen is this or nothing.
pub fn touch_drag(act: impl Fn(&gpui::TouchDragEvent, &mut Window, &mut gpui::App) + 'static) -> impl IntoElement {
    gpui::canvas(
        |bounds, window, _| window.insert_hitbox(bounds, gpui::HitboxBehavior::Normal),
        move |_, hitbox, window, _| {
            window.on_mouse_event(move |event: &gpui::TouchDragEvent, phase, window, cx| {
                // Every phase is told where the touch began, so the hit test holds all through.
                if !phase.bubble() || !hitbox.is_hovered(window) {
                    return;
                }
                if event.phase == gpui::TouchPhase::Started {
                    if window.default_prevented() {
                        return;
                    }
                    window.prevent_default();
                }
                cx.stop_propagation();
                act(event, window, cx);
            });
        },
    )
    .absolute()
    .top_0()
    .left_0()
    .size_full()
}

/// A pointer position as the two numbers the slop test wants.
pub fn at(point: Point<Pixels>) -> (f32, f32) {
    (f32::from(point.x), f32::from(point.y))
}

/// A token for a row, from what names it, so a release can be matched to its press.
pub fn token(parts: &[&str]) -> u64 {
    parts.iter().flat_map(|part| part.bytes().chain(std::iter::once(0))).fold(0xcbf2_9ce4_8422_2325u64, |hash, byte| {
        (hash ^ byte as u64).wrapping_mul(0x0100_0000_01b3)
    })
}

/// The conversation whose row a finger is swiping, told apart by its key: the row itself changes
/// as messages land.
#[derive(Clone)]
pub struct SwipedRow(pub Rc<protocol::Conversation>);

impl PartialEq for SwipedRow {
    fn eq(&self, other: &Self) -> bool {
        self.0.key == other.0.key
    }
}

#[derive(Default)]
pub struct State {
    /// The list row swiped open, or on its way.
    pub(in crate::gui) swipe: swipe::Swipe<SwipedRow>,
    /// The list may use the whole screen. Separate from desktop's saved column choice.
    pub(in crate::gui) rail_hidden: bool,
    #[cfg(any(target_os = "android", target_os = "ios"))]
    share: Option<sharing::State>,
    #[cfg(any(target_os = "android", target_os = "ios"))]
    share_epoch: u64,
    /// Where a left-edge drag began, for the back gesture.
    edge: Option<f32>,
    /// A press on a row that has not yet been released: it acts only if it ends where it began.
    /// A press that travels past the slop is a scroll, and does nothing.
    press: Option<Press>,
    /// Counts presses, so a long-press timer knows its press is still the one down.
    presses: u64,
}

/// A press on a row, and where it began.
#[derive(Clone, Copy)]
struct Press {
    token: u64,
    at: (f32, f32),
    count: u64,
}

impl State {
    /// A finger went down on a row. Answers the press's number, for its long-press timer.
    pub fn press_down(&mut self, token: u64, at: (f32, f32)) -> u64 {
        self.presses += 1;
        self.press = Some(Press { token, at, count: self.presses });
        self.presses
    }

    /// The pointer moved. Past the slop the press is a scroll, and it will not act.
    pub fn press_move(&mut self, to: (f32, f32)) {
        if self.press.is_some_and(|press| !tokens::within_slop(press.at, to)) {
            self.press = None;
        }
    }

    /// The finger lifted. True when it lifted on the row it went down on, within the slop.
    pub fn press_up(&mut self, token: u64, to: (f32, f32)) -> bool {
        match self.press.take() {
            Some(press) => press.token == token && tokens::within_slop(press.at, to),
            None => false,
        }
    }

    /// The long-press timer fired: true, and the press is spent, when press `count` is still
    /// down where it began.
    pub fn press_held(&mut self, count: u64) -> bool {
        if self.press.is_some_and(|press| press.count == count) {
            self.press = None;
            return true;
        }
        false
    }

    pub fn press_cancel(&mut self) {
        self.press = None;
    }

    fn arm_edge(&mut self, x: f32) {
        self.edge = Some(x);
    }

    fn edge_start(&self) -> Option<f32> {
        self.edge
    }

    fn disarm_edge(&mut self) {
        self.edge = None;
    }
}

/// A bottom sheet over the screen: the scrim behind it closes it, a grabber on top, 12 pt top
/// corners, and the home indicator's room under its last row. `tall` caps it below the status bar;
/// while the keyboard is up it stands on that.
pub fn sheet(id: &'static str, tall: f32, body: impl IntoElement, close: impl Fn(&gpui::MouseDownEvent, &mut Window, &mut gpui::App) + 'static) -> Div {
    let keyboard = tokens::keyboard();
    let cap = tall - tokens::safe_top() - 24. - keyboard;
    div()
        .absolute()
        .top_0()
        .left_0()
        .size_full()
        .occlude()
        .child(scrim().on_mouse_down(MouseButton::Left, close))
        .child(
            div()
                .absolute()
                .left_0()
                .right_0()
                .bottom_0()
                .max_h(px(cap))
                .flex()
                .flex_col()
                .bg(theme::overlay())
                .rounded_t(px(theme::R_MODAL))
                .border_t_1()
                .border_color(theme::overlay_edge())
                .shadow(tokens::shadow_sheet())
                .occlude()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(div().flex_none().h(px(20.)).flex().items_center().justify_center().child(div().w(px(36.)).h(px(4.)).rounded(px(2.)).bg(theme::border_strong())))
                .child(fade_in(id, 120, div().id(id).flex_1().min_h_0().overflow_y_scroll().px(px(8.)).pb(px(8. + tokens::bottom_padding(tokens::safe_bottom(), keyboard))).child(body))),
        )
}

/// What the platform draws over every screen, in a picture of one: the clock, the battery and the
/// home indicator. Without them their room reads as the app stopping short of the glass.
fn platform_chrome() -> Div {
    let ink = theme::text();
    let bar = div().absolute().top_0().left_0().right_0().h(px(tokens::status_bar())).px(px(28.)).flex().items_center().justify_between()
        .child(div().text_size(px(16.)).font_weight(theme::SEMIBOLD).text_color(ink).child("9:41"))
        .child(div().w(px(25.)).h(px(12.)).p(px(2.)).rounded(px(4.)).border_1().border_color(ink).child(div().size_full().rounded(px(2.)).bg(ink)));
    let home = div().absolute().bottom(px(8.)).left_0().right_0().flex().justify_center()
        .child(div().w(px(134.)).h(px(5.)).rounded_full().bg(ink));
    div().absolute().top_0().left_0().size_full().child(bar).child(home)
}

/// A sheet's heading: what the sheet is about, 44 tall, under the grabber.
pub fn sheet_title(words: impl Into<gpui::SharedString>) -> Div {
    div().flex_none().h(px(44.)).px(px(8.)).flex().items_center().child(div().min_w_0().truncate().phone_title().child(words.into()))
}


impl Shell {
    /// The phone, whole: what is pushed on top (the right pane's page, else the conversation),
    /// or the home of rail and sidebar; then the switcher and the open menu over it.
    pub(in crate::gui) fn phone_screen(&self, snapshot: &Snapshot, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let width = f32::from(window.viewport_size().width) - tokens::safe_left() - tokens::safe_right();
        // A call is the whole phone while it shows (`call::phone`), over everything else.
        if let Some(call) = self.call_phone_screen(snapshot, window, cx) {
            return div().size_full().relative().flex().flex_col().bg(theme::canvas()).text_color(theme::text()).child(call)
                .children(self.voice_status_modal(window, cx))
                .children(matches!(self.layout_state.menu, Some(crate::gui::layout::Menu::VoiceOccupant(..)))
                    .then(|| self.phone_menu(snapshot, window, cx)).flatten())
                .children(self.voice_move_modal(cx))
                .children(self.voice_settings_modal(cx));
        }
        // Minimised, it is a bar under the status bar, and every screen starts under that bar.
        let bar = self.call_phone_bar(snapshot, cx);
        let live_loc_bar = self.live_location_bar(cx);
        let (left, right_inset) = (tokens::safe_left(), tokens::safe_right());
        let live_loc_top = live_loc_bar.map(|inner| {
            div()
                .flex_none()
                .w_full()
                .bg(theme::sidebar())
                .when(bar.is_none(), |el| el.child(div().flex_none().h(px(tokens::status_bar()))))
                .child(div().pl(px(left)).pr(px(right_inset)).child(inner))
        });
        tokens::take_top(bar.is_some() || live_loc_top.is_some());
        let right = self.layout_state.right.is_some() && !self.pane_tucked();
        // Server Settings, when a page of it is open (Encryption, from a conversation's strip).
        let tiny_settings = self.tiny_settings_phone_page(window, cx);
        // A Tiny server's People, asked for by hand, is a page of its own on a phone.
        let tiny_drawer = !right && tiny_settings.is_none() && self.tiny_state.drawer_asked && self.tiny_drawer_context(snapshot);
        let is_home = self.keychain_state(window, cx).is_none() && tiny_settings.is_none() && !right && !tiny_drawer && snapshot.open.is_none();
        let screen: AnyElement = match self.keychain_state(window, cx) {
            Some(waiting) if snapshot.open.is_none() => self.phone_page(waiting).into_any_element(),
            _ if tiny_settings.is_some() => tiny_settings.unwrap_or_else(|| div().into_any_element()),
            _ if right => self.phone_right_page(window, cx).into_any_element(),
            _ if tiny_drawer => self.phone_tiny_drawer_page(width, window, cx).into_any_element(),
            _ if snapshot.open.is_some() => self.phone_page(self.conversation(snapshot, window, cx)).into_any_element(),
            _ => self.phone_home(snapshot, width, window, cx).into_any_element(),
        };
        // What covers the whole window measures from the real status bar again.
        tokens::take_top(false);
        // A phone on its side keeps its screens clear of the cutout and the rounded corners at
        // the sides; the sheets and the switcher over them span the screen, as the platform's do.
        div()
            .size_full()
            .relative()
            .flex()
            .flex_col()
            .bg(theme::canvas())
            .text_color(theme::text())
            .children(bar)
            .children(live_loc_top)
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .pl(px(left))
                    .pr(px(right_inset))
                    .bg(if is_home { theme::sidebar() } else { theme::canvas() })
                    .child(screen),
            )
            .children(self.switcher(window, cx))
            .children(self.create_channel_modal(window, cx))
            .children(self.create_category_modal(window, cx))
            .children(self.edit_channel_modal(window, cx))
            .children(self.voice_status_modal(window, cx))
            .children(self.voice_move_modal(cx))
            .children(self.voice_settings_modal(cx))
            .children(self.move_channels_modal(cx))
            .children(self.delete_channel_modal(window, cx))
            .children(self.browse_channels_modal(window, cx))
            .children(self.discord_admin_layer(window, cx))
            .children(self.folder_edit_modal(window, cx))
            .children(self.forum_post_modal(window, cx))
            .children(self.phone_slack_sheet(window, cx))
            .children(self.phone_more_sheet(window, cx))
            .children(self.phone_menu(snapshot, window, cx))
            .children((cfg!(feature = "gui-shot") && !HANDHELD && !tokens::landscape() && tokens::status_bar() > 0.).then(platform_chrome))
    }

    pub(in crate::gui) fn phone_rail_button(&self, cx: &mut Context<Self>) -> AnyElement {
        let visible = !self.phone_state.rail_hidden;
        super::components::icon_button("phone-rail", "icons/panel-left.svg", false)
            .size(px(tokens::TOUCH))
            .aria_label(if visible { "Hide networks" } else { "Show networks" })
            .aria_expanded(visible)
            .on_click(cx.listener(|this, _, _, cx| {
                this.phone_state.rail_hidden = !this.phone_state.rail_hidden;
                this.phone_state.press_cancel();
                cx.notify();
            }))
            .into_any_element()
    }

    /// The network rail shares the screen with the list, or Tiny's Channels and Home tabs.
    fn phone_home(&self, snapshot: &Snapshot, width: f32, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let hidden = self.phone_state.rail_hidden;
        let rest = if hidden { width } else { width - crate::gui::layout::RAIL_WIDTH };
        let tiny = matches!(self.sidebar_state.mode, crate::gui::sidebar::Mode::Network(protocol::Network::Tiny)) && self.tiny_open();
        let list: AnyElement = if tiny {
            div()
                .flex_1()
                .min_w_0()
                .h_full()
                .pt(px(tokens::safe_top()))
                // The server's lists scroll behind the system's bar; a room's controls stand over it.
                .when(self.tiny_state.channel.is_some(), |page| page.pb(px(tokens::safe_bottom())))
                .bg(theme::sidebar())
                .child(self.tiny_page(false, window, cx))
                .into_any_element()
        } else {
            self.sidebar(snapshot, rest, window, cx).into_any_element()
        };
        if self.phone_state.swipe.moving(Instant::now()) {
            window.request_animation_frame();
        }
        div().size_full().flex().bg(theme::sidebar())
            .when(!hidden, |home| home.child(self.rail(snapshot, window, cx)))
            .child(list)
            .child(swipe::listen(cx.listener(|this, event, _, cx| this.phone_swipe(event, cx))))
    }

    /// A pan over the home's lists, heard before they are.
    fn phone_swipe(&mut self, event: &gpui::ScrollWheelEvent, cx: &mut Context<Self>) {
        match self.phone_state.swipe.hear(event, Instant::now()) {
            swipe::Heard::Pass(shut) => {
                if shut {
                    cx.notify();
                }
                return;
            }
            swipe::Heard::Spent => return cx.stop_propagation(),
            swipe::Heard::Taken => {}
            swipe::Heard::Act(SwipedRow(row)) => self.toggle_row_read(&row, cx),
        }
        cx.stop_propagation();
        cx.notify();
    }

    /// A pushed page: the status bar's band in the strip's color, then the page.
    fn phone_page(&self, page: impl IntoElement) -> Div {
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(theme::canvas())
            .child(div().flex_none().w_full().h(px(tokens::safe_top())))
            .child(div().flex_1().min_h_0().child(page))
    }

    /// A Tiny server's People as a page of its own: the drawer at the full width, with its way back.
    fn phone_tiny_drawer_page(&self, width: f32, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let drawer = self.tiny_members_drawer(width, true, window, cx).unwrap_or_else(|| div().into_any_element());
        // As the right pane's page: the edge swipes back.
        self.phone_page(drawer)
            .bg(theme::pane())
            .relative()
            .on_mouse_move(cx.listener(|this, event: &gpui::MouseMoveEvent, _, cx| {
                if event.pressed_button == Some(MouseButton::Left) {
                    this.phone_drag_back(f32::from(event.position.x), true, cx);
                }
            }))
            .on_mouse_up(MouseButton::Left, cx.listener(|this, _, _, _| this.phone_release_edge()))
            .child(self.phone_edge(cx))
    }

    /// The right pane as a page of its own: back, its title and count, then the desktop pane's
    /// body, full width.
    fn phone_right_page(&self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let Some(pane) = self.layout_state.right.as_ref() else {
            return div();
        };
        // A picture runs under the status bar, with only the way back over it.
        let pictured = pane.kind == crate::gui::layout::RightKind::Info && self.info_pictured(cx);
        let strip = div()
            .flex_none()
            .h(px(tokens::NAV))
            .pl(px(4.))
            .pr(px(tokens::GUTTER))
            .flex()
            .items_center()
            .gap(px(4.))
            .when(!pictured, |strip| strip.border_b_1().border_color(theme::hairline()))
            .child(
                if pictured { photo_button("phone-right-back", "icons/chevron-left.svg") } else { icon_button("phone-right-back", "icons/chevron-left.svg", false) }
                    .size(px(tokens::TOUCH))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(|this, _, _, cx| {
                        if !this.pane_pop(cx) {
                            this.close_right(None, cx);
                        }
                    })),
            )
            .when(!pictured, |strip| strip.child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_baseline()
                    .gap(px(8.))
                    .child(div().min_w_0().truncate().phone_title().child(pane.title.clone()))
                    .children(pane.count.map(|count| div().flex_none().phone_preview().text_color(theme::text_faint()).child(count.to_string()))),
            ));
        let body = (pane.body)(self, window, cx);
        // A thread is messages, on the conversation's page color; the rest are the sidebar's.
        let surface = if pane.kind == crate::gui::layout::RightKind::Thread { theme::canvas() } else { theme::sidebar() };
        div()
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(surface)
            .on_mouse_move(cx.listener(|this, event: &gpui::MouseMoveEvent, _, cx| {
                if event.pressed_button == Some(MouseButton::Left) {
                    this.phone_drag_back(f32::from(event.position.x), true, cx);
                }
            }))
            .on_mouse_up(MouseButton::Left, cx.listener(|this, _, _, _| this.phone_release_edge()))
            // Each body keeps the home indicator's room at its own end, so its list runs under it.
            .map(|page| {
                let top = px(tokens::safe_top());
                let body = div().flex_1().min_h_0().child(body);
                if pictured {
                    page.child(body).child(strip.absolute().top(top).left_0())
                } else {
                    page.child(div().flex_none().w_full().h(top)).child(strip).child(body)
                }
            })
            .child(self.phone_edge(cx))
    }

    /// Back on a phone, one step: the switcher, a menu, the right pane's page, the conversation,
    /// then up out of a Space or a drilled list. False at the home's root, where the
    /// platform's own back leaves the app.
    pub(in crate::gui) fn phone_back(&mut self, mut window: Option<&mut Window>, cx: &mut Context<Self>) -> bool {
        #[cfg(any(target_os = "android", target_os = "ios"))]
        if self.dismiss_phone_share(cx) {
            return true;
        }
        if !active() {
            return false;
        }
        if super::settings::phone_back(cx) {
            return true;
        }
        // The call screen first: its sheet, its people page, then down to the bar.
        if self.call_phone_back(cx) {
            return true;
        }
        // A dialog is over everything below: back closes it, not the page under it or the app.
        if self.close_dialog(window.as_deref_mut(), cx) {
            return true;
        }
        if self.sidebar_state.switcher.is_some() {
            if let Some(window) = window {
                self.close_switcher(window, cx);
                return true;
            }
        }
        if self.menu_back() {
            cx.notify();
            return true;
        }
        if self.close_slack_menu(cx) {
            return true;
        }
        if self.header_more_open() {
            self.set_header_more(false, cx);
            return true;
        }
        // A picture, a message's sheet or the reaction picker over the messages.
        if self.panes_back(cx) {
            return true;
        }
        // The composer's sheets: the emoji picker, `+`, and what holding the mic or Send opens.
        if self.composer_back(cx) {
            return true;
        }
        // Server Settings: a page of it goes back to the list, the list closes; a Tiny dialog or
        // card closes first.
        if self.tiny_back(cx) {
            return true;
        }
        // Tiny's People page goes back to the page it was asked from.
        if self.tiny_state.drawer_asked && matches!(self.sidebar_state.mode, crate::gui::sidebar::Mode::Network(protocol::Network::Tiny)) {
            self.tiny_state.drawer_asked = false;
            cx.notify();
            return true;
        }
        if self.layout_state.right.is_some() && !self.pane_tucked() {
            // A page pushed over another (a Profile from Members) goes back to that one.
            if !self.pane_pop(cx) {
                self.close_right(None, cx);
            }
            return true;
        }
        if self.open.is_some() || self.snapshot.as_ref().is_some_and(|snapshot| snapshot.open.is_some()) {
            self.sidebar_state.navigation_changed();
            self.tiny_state.drawer_asked = false;
            self.open = None;
            if let Some(snapshot) = &mut self.snapshot {
                snapshot.open = None;
            }
            self.phone_state.press_cancel();
            cx.notify();
            return true;
        }
        if self.phone_state.swipe.shut(Instant::now()) {
            cx.notify();
            return true;
        }
        if matches!(self.sidebar_state.mode, crate::gui::sidebar::Mode::Network(protocol::Network::Tiny))
            && self.tiny_open() && self.tiny_phone_server_back(cx)
        {
            return true;
        }
        if self.sidebar_state.drill.is_some() || matches!(self.sidebar_state.mode, crate::gui::sidebar::Mode::Space(_)) {
            self.up_level(cx);
            return true;
        }
        if self.phone_state.rail_hidden {
            self.phone_state.rail_hidden = false;
            cx.notify();
            return true;
        }
        false
    }

    /// A row's press on a phone: it acts on release within the slop, and a long press opens
    /// `menu`, when the row has one, where the finger is.
    pub(in crate::gui) fn phone_press(&mut self, token: u64, at: (f32, f32), menu: Option<crate::gui::layout::Menu>, cx: &mut Context<Self>) {
        let count = self.phone_state.press_down(token, at);
        let Some(menu) = menu else {
            return;
        };
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(LONG_PRESS).await;
            let _ = this.update(cx, |this, cx| {
                if this.phone_state.press_held(count) {
                    this.open_menu(menu, cx);
                }
            });
        })
        .detach();
    }

    /// True when a drag that began in the left 20 pt has gone far enough to be a back swipe.
    pub(in crate::gui) fn phone_drag_back(&mut self, x: f32, target: bool, cx: &mut Context<Self>) -> bool {
        if !target || !active() {
            return false;
        }
        let Some(start) = self.phone_state.edge_start() else {
            return false;
        };
        let far = x - start > 60.;
        if far {
            self.phone_state.disarm_edge();
            return self.phone_back(None, cx);
        }
        false
    }

    /// The 20 pt strip the back gesture owns, over a pushed page's left edge.
    pub(in crate::gui) fn phone_edge(&self, cx: &mut Context<Self>) -> gpui::Stateful<Div> {
        // Not `occlude()`: the strip arms the back gesture on a press at its edge, and the presses
        // it does not use (the composer's first control sits just past it) still reach what is
        // under them. Only the drag that began here is a back swipe.
        div()
            .id("phone-edge")
            .absolute()
            .top(px(tokens::safe_top() + tokens::NAV))
            .bottom(px(tokens::safe_bottom()))
            .left_0()
            .w(px(20.))
            // A finger: its drag from the edge, claimed when it begins.
            .child(touch_drag(cx.listener(|this, event: &gpui::TouchDragEvent, _, cx| match event.phase {
                gpui::TouchPhase::Started => this.phone_state.arm_edge(f32::from(event.start_position.x)),
                gpui::TouchPhase::Moved => {
                    this.phone_drag_back(f32::from(event.position.x), true, cx);
                }
                gpui::TouchPhase::Ended | gpui::TouchPhase::Cancelled => this.phone_release_edge(),
            })))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &gpui::MouseDownEvent, _, _| {
                    this.phone_state.arm_edge(f32::from(event.position.x));
                }),
            )
    }

    pub(in crate::gui) fn phone_release_edge(&mut self) {
        self.phone_state.disarm_edge();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::mobile_form as form;

    #[cfg(not(any(target_os = "android", target_os = "ios", feature = "gui-shot")))]
    #[test]
    fn resizing_a_desktop_window_never_selects_the_mobile_shell() {
        for (w,h) in [(400.,800.), (599.,720.), (844.,390.), (600.,480.)] {
            assert!(!super::form(false, w, h));
            assert!(!super::form(true, w, h));
        }
    }

    #[test]
    fn a_form_flips_below_the_phone_width_and_back_only_past_the_band() {
        let edge = crate::gui::layout::PHONE;
        assert!(form(false, edge - 1., 800.));
        assert!(!form(false, edge, 800.));
        // Once a phone, it stays one through the band above the edge ...
        assert!(form(true, edge, 800.));
        assert!(form(true, edge + 39., 800.));
        // ... and is a desktop again only past it.
        assert!(!form(true, edge + 40., 800.));
    }

    #[test]
    fn a_phone_on_its_side_stays_a_phone() {
        // 844 x 390: an iPhone in landscape, shorter than any desktop window may be.
        assert!(form(false, 844., 390.));
        assert!(form(true, 932., 430.));
        // A desktop window that is merely short and wide is still the desktop.
        assert!(!form(false, 1280., 600.));
        // A tablet on its side is not a phone.
        assert!(!form(false, 1180., 820.));
    }

    #[test]
    fn a_tap_is_a_release_on_the_same_row_within_the_slop() {
        let mut state = State::default();
        let row = token(&["inbox", "a"]);
        state.press_down(row, (10., 10.));
        assert!(state.press_up(row, (14., 12.)));
        // Released on another row: nothing.
        state.press_down(row, (10., 10.));
        assert!(!state.press_up(token(&["inbox", "b"]), (10., 10.)));
        // Dragged past the slop first: a scroll, nothing.
        state.press_down(row, (10., 10.));
        state.press_move((10., 60.));
        assert!(!state.press_up(row, (10., 10.)));
    }

    #[test]
    fn a_long_press_spends_the_press_so_its_release_does_nothing() {
        let mut state = State::default();
        let row = token(&["inbox", "a"]);
        let first = state.press_down(row, (0., 0.));
        assert!(state.press_held(first));
        assert!(!state.press_up(row, (0., 0.)));
        // A timer from an earlier press finds a newer one down and leaves it.
        let older = state.press_down(row, (0., 0.));
        state.press_up(row, (0., 0.));
        let newer = state.press_down(row, (0., 0.));
        assert!(!state.press_held(older));
        assert!(state.press_up(row, (0., 0.)));
        let _ = newer;
    }

    #[test]
    fn tokens_tell_rows_apart() {
        assert_eq!(token(&["inbox", "a"]), token(&["inbox", "a"]));
        assert_ne!(token(&["inbox", "a"]), token(&["inbox", "b"]));
        assert_ne!(token(&["ab", "c"]), token(&["a", "bc"]));
    }
}
