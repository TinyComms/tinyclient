//! What floats: tooltip, popover, context menu, modal, toast. Each is `overlay` fill, a 1 pt
//! edge and a shadow; panes never cast one. No blur.

use super::glyph;
use super::place::Layer;
use crate::gui::theme::{self, Type};
use gpui::{
    deferred, div, prelude::*, px, Animation, AnimationElement, AnimationExt, AnyElement, AnyView, App, ClickEvent,
    Context, Div, ElementId, MouseButton, Rgba, SharedString, Stateful, Window,
};
use std::time::Duration;

struct Tip {
    words: SharedString,
    shortcut: Option<SharedString>,
}

impl Render for Tip {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .max_w(px(240.))
            .px(px(8.))
            .py(px(4.))
            .rounded(px(theme::R_CONTROL))
            .bg(theme::tooltip())
            .border_1()
            .border_color(theme::border())
            .shadow(theme::shadow_tooltip())
            .flex()
            .items_baseline()
            .gap(px(8.))
            .font_family(theme::FONT)
            .type_small()
            .text_color(theme::text())
            .child(div().flex_1().min_w_0().whitespace_normal().overflow_hidden().child(self.words.clone()))
            .children(self.shortcut.clone().map(|keys| div().flex_none().whitespace_nowrap().text_color(theme::text_faint()).child(keys)))
    }
}

/// For `.tooltip(..)`: the words, and the shortcut that does the same.
pub fn tip(
    words: impl Into<SharedString>,
    shortcut: Option<&'static str>,
) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static {
    let words: SharedString = words.into();
    let words: SharedString = crate::gui::shortcuts::label(&words).into();
    move |_, cx| {
        let words = words.clone();
        // A phone has no keyboard: a tooltip there (a long press shows one) names no keys.
        let shortcut = shortcut.filter(|_| !crate::gui::phone::active());
        cx.new(|_| Tip { words, shortcut: shortcut.map(|keys| crate::gui::shortcuts::label(keys).into()) }).into()
    }
}

fn floating(radius: f32) -> Div {
    div()
        .rounded(px(radius))
        .bg(theme::overlay())
        .border_1()
        .border_color(theme::overlay_edge())
        .font_family(theme::FONT)
        .type_ui()
        .text_color(theme::text())
        // A floating surface takes the pointer: nothing under it hovers or clicks.
        .occlude()
}

/// An elevated panel, 200 to 360 wide, placed 6 from its anchor by the caller.
pub fn popover() -> Div {
    floating(theme::R_FLOAT).p(px(12.)).min_w(px(200.)).max_w(px(360.)).shadow(theme::shadow_popover())
}

/// The next row when Up or Down moves through a menu of `len` actionable rows.
/// An empty menu stays at 0. Movement wraps.
pub fn menu_step(len: usize, index: usize, down: bool) -> usize {
    if len == 0 {
        return 0;
    }
    let index = index % len;
    if down {
        (index + 1) % len
    } else {
        (index + len - 1) % len
    }
}

/// A context menu: a column of [`menu_item`]s, [`menu_separator`]s and [`menu_label`]s.
pub fn menu() -> Div {
    floating(theme::R_FLOAT)
        .p(px(4.))
        .min_w(px(180.))
        .max_w(px(280.))
        .shadow(theme::shadow_popover())
        .flex()
        .flex_col()
}

/// Pass as a menu item's glyph to keep the 16 pt leading slot empty, so labels line up in a menu
/// where any item has a glyph.
pub const NO_GLYPH: &str = "";

fn menu_row(
    id: impl Into<ElementId>,
    icon: Option<&'static str>,
    label: impl Into<SharedString>,
    shortcut: Option<&'static str>,
    color: Rgba,
    icon_color: Rgba,
    highlight: Rgba,
    enabled: bool,
) -> Stateful<Div> {
    // On a phone every menu is a sheet: 48 pt rows, a 20 pt glyph and 16 pt words, as the
    // message sheet has them, lit while pressed rather than under a pointer.
    let phone = crate::gui::phone::active();
    let glyph_size = if phone { 20. } else { 16. };
    let lead = icon.map(|icon| match icon {
        NO_GLYPH => div().flex_none().size(px(glyph_size)).into_any_element(),
        icon => glyph(icon, glyph_size, icon_color).into_any_element(),
    });
    let words = crate::gui::phone::tokens::scaled(16.);
    let label = label.into();
    div()
        .id(id)
        .role(gpui::Role::MenuItem)
        .aria_label(label.clone())
        .when(enabled, |row| row.tab_index(0).group("menu-item"))
        .when(!enabled, |row| row.aria_disabled(true).tab_stop(false))
        .flex_none()
        .min_h(px(if phone { (crate::gui::phone::tokens::scaled(22.) + 26.).max(48.) } else { theme::row_height(theme::ROW_ONE).max(32.) }))
        .px(px(if phone { 12. } else { 10. }))
        .rounded(px(if phone { theme::R_CARD } else { theme::R_CONTROL }))
        .flex()
        .items_center()
        .gap(px(if phone { 14. } else { 8. }))
        .when(enabled, |row| row.cursor_pointer())
        .when(!enabled, |row| row.cursor_default())
        .text_color(color)
        .when(phone, |row| {
            row.text_size(px(words))
                .line_height(px(crate::gui::phone::tokens::scaled(22.)))
                .when(enabled, |row| row.active(move |style| style.bg(highlight)))
        })
        .when(!phone && enabled, |row| {
            row.hover(move |style| style.bg(highlight))
                .active(|style| style.bg(theme::pressed()))
        })
        .when(enabled, |row| row.focus_visible(|style| style.shadow(theme::focus_ring_inset())))
        .children(lead)
        .child(div().flex_1().min_w_0()
            .when(phone, |words| words.whitespace_normal().py(px(8.)))
            .when(!phone, |words| words.truncate())
            .child(label))
        // A phone has no keyboard: its menus name no keys.
        .children(shortcut.filter(|_| !crate::gui::phone::active()).map(|keys| {
            div()
                .flex_none()
                .whitespace_nowrap()
                .type_small()
                .text_color(if enabled { theme::text_faint() } else { theme::text_disabled() })
                .when(enabled, |s| s.group_hover("menu-item", |style| style.text_color(theme::text_soft())))
                .child(crate::gui::shortcuts::label(keys))
        }))
}

/// A choice in a menu: the current one carries a check in the leading slot. No radio circles,
/// no fills.
pub fn menu_item_check(
    id: impl Into<ElementId>,
    checked: bool,
    label: impl Into<SharedString>,
    shortcut: Option<&'static str>,
) -> Stateful<Div> {
    menu_item(id, Some(if checked { "icons/check.svg" } else { NO_GLYPH }), label, shortcut)
        .role(gpui::Role::MenuItemCheckBox)
        .aria_toggled(if checked { gpui::Toggled::True } else { gpui::Toggled::False })
}

/// An item that does not apply here: drawn, never hidden, and it takes no click.
pub fn menu_item_disabled(
    id: impl Into<ElementId>,
    icon: Option<&'static str>,
    label: impl Into<SharedString>,
    shortcut: Option<&'static str>,
) -> Stateful<Div> {
    menu_row(id, icon, label, shortcut, theme::text_disabled(), theme::text_disabled(), gpui::rgba(0), false)
}

/// The highlight is `selected`, never accent.
pub fn menu_item(
    id: impl Into<ElementId>,
    icon: Option<&'static str>,
    label: impl Into<SharedString>,
    shortcut: Option<&'static str>,
) -> Stateful<Div> {
    menu_row(id, icon, label, shortcut, theme::text(), theme::text_soft(), theme::selected(), true)
}

pub fn menu_item_danger(
    id: impl Into<ElementId>,
    icon: Option<&'static str>,
    label: impl Into<SharedString>,
) -> Stateful<Div> {
    menu_row(id, icon, label, None, theme::danger(), theme::danger(), theme::danger_soft(), true)
}

/// An item that opens a submenu beside it: its label, then a chevron. `open` keeps it lit
/// while the submenu shows.
pub fn menu_item_more(
    id: impl Into<ElementId>,
    icon: Option<&'static str>,
    label: impl Into<SharedString>,
    open: bool,
) -> Stateful<Div> {
    menu_row(id, icon, label, None, theme::text(), theme::text_soft(), theme::selected(), true)
        .when(open, |row| row.bg(theme::selected()))
        .child(chevron(open))
}

/// The trailing chevron of a submenu row: lit while the submenu is `open` or the row is hovered.
fn chevron(open: bool) -> AnyElement {
    if open {
        return glyph("icons/chevron-right.svg", 14., theme::text_soft()).into_any_element();
    }
    div()
        .relative()
        .size(px(14.))
        .flex_none()
        .child(
            div()
                .absolute()
                .inset_0()
                .group_hover("menu-item", |s| s.opacity(0.))
                .child(glyph("icons/chevron-right.svg", 14., theme::text_faint())),
        )
        .child(
            div()
                .absolute()
                .inset_0()
                .opacity(0.)
                .group_hover("menu-item", |s| s.opacity(1.))
                .child(glyph("icons/chevron-right.svg", 14., theme::text_soft())),
        )
        .into_any_element()
}

/// A submenu row that also says something about what is inside: its label, a muted detail
/// on the right ("3", "Checking…"), then the chevron. `active` is the submenu showing, `focused`
/// the keyboard cursor; either keeps the row lit.
pub fn menu_item_more_detail(
    id: impl Into<ElementId>,
    icon: Option<&'static str>,
    label: impl Into<SharedString>,
    detail: impl Into<SharedString>,
    active: bool,
    focused: bool,
) -> Stateful<Div> {
    let detail = detail.into();
    menu_row(id, icon, label, None, theme::text(), theme::text_soft(), theme::selected(), true)
        .when(active || focused, |row| row.bg(theme::selected()))
        .child(div().flex_none().whitespace_nowrap().type_small().text_color(theme::text_faint()).child(detail))
        .child(chevron(active))
}

/// A compact, muted row that states a fact and takes no click: "Seen 4:12 PM", "Delivered".
/// `detail` sits right-aligned and may be empty.
pub fn menu_info_row(icon: &'static str, label: impl Into<SharedString>, detail: impl Into<SharedString>) -> Div {
    let phone = crate::gui::phone::active();
    let detail = detail.into();
    div()
        .flex_none()
        .h(px(if phone { 40. } else { 26. }))
        .px(px(if phone { 12. } else { 8. }))
        .flex()
        .items_center()
        .gap(px(if phone { 14. } else { 8. }))
        .type_small()
        .text_color(theme::text_faint())
        .child(glyph(icon, if phone { 18. } else { 14. }, theme::text_faint()))
        .child(div().flex_1().min_w_0().truncate().child(label.into()))
        .when(!detail.is_empty(), |row| row.child(div().flex_none().whitespace_nowrap().child(detail)))
}

/// A person in a reader or delivery list: their 20 pt `avatar`, their name, and `detail`
/// (when they saw it) right-aligned. It takes a click, to open their card; `focused` is the
/// keyboard cursor.
pub fn menu_person_row(
    id: impl Into<ElementId>,
    avatar: impl IntoElement,
    name: impl Into<SharedString>,
    detail: impl Into<SharedString>,
    focused: bool,
) -> Stateful<Div> {
    let (name, detail) = (name.into(), detail.into());
    let phone = crate::gui::phone::active();
    div()
        .id(id)
        .role(gpui::Role::MenuItem)
        .aria_label(name.clone())
        .tab_index(0)
        .flex_none()
        .h(px(if phone { 48. } else { theme::row_height(theme::ROW_ONE) }))
        .px(px(if phone { 12. } else { 8. }))
        .rounded(px(if phone { theme::R_CARD } else { theme::R_CONTROL }))
        .flex()
        .items_center()
        .gap(px(if phone { 14. } else { 8. }))
        .cursor_pointer()
        .text_color(theme::text())
        .when(focused, |row| row.bg(theme::selected()))
        .hover(|style| style.bg(theme::selected()))
        .active(|style| style.bg(theme::pressed()))
        .focus_visible(|style| style.shadow(theme::focus_ring_inset()))
        .child(div().flex_none().size(px(20.)).child(avatar))
        .child(div().flex_1().min_w_0().truncate().child(name))
        .when(!detail.is_empty(), |row| {
            row.child(div().flex_none().whitespace_nowrap().type_small().text_color(theme::text_faint()).child(detail))
        })
}

/// A slider's track and knob, `width` wide, filled to `at` (0 to 1). `mark` draws a tick
/// under the track where the default is. The caller takes the pointer and turns its position
/// into a value with [`slider_value`].
pub fn slider(at: f32, width: f32, mark: Option<f32>) -> Div {
    let at = at.clamp(0., 1.) * width;
    div()
        .relative()
        .flex_none()
        .w(px(width))
        .h(px(24.))
        .child(div().absolute().top(px(10.)).left_0().w(px(width)).h(px(4.)).rounded(px(2.)).bg(theme::border_strong()))
        .child(div().absolute().top(px(10.)).left_0().w(px(at)).h(px(4.)).rounded(px(2.)).bg(theme::accent()))
        .children(mark.map(|mark| div().absolute().top(px(17.)).left(px(mark.clamp(0., 1.) * width - 1.)).w(px(2.)).h(px(6.)).bg(theme::text_faint())))
        .child(
            div()
                .absolute()
                .top(px(4.))
                .left(px(at - 8.))
                .size(px(16.))
                .rounded_full()
                .bg(theme::slider_knob())
                .border_1()
                .border_color(theme::border_strong())
                .shadow(theme::shadow_tooltip()),
        )
}

/// Where along a slider `x` falls, 0 to 1, given the track's left edge and width.
pub fn slider_value(x: f32, left: f32, width: f32) -> f32 {
    if width <= 0. {
        return 0.;
    }
    ((x - left) / width).clamp(0., 1.)
}

pub fn menu_separator() -> Div {
    div().flex_none().my(px(4.)).when(crate::gui::phone::active(), |rule| rule.mx(px(12.))).h(px(1.)).bg(theme::hairline())
}

/// A menu's own label: 28 high, 11/500, sentence case. `text_soft`, since `text_faint` is too
/// weak on an overlay's fill.
pub fn menu_label(label: impl Into<SharedString>) -> Div {
    div()
        .flex_none()
        .min_w_0()
        .min_h(px(theme::MENU_LABEL.max(28.)))
        .px(px(10.))
        .flex()
        .items_center()
        .type_micro()
        .text_color(theme::text_soft())
        .child(div().min_w_0().truncate().child(label.into()))
}

/// What dims the window behind a modal. It takes every click; the caller closes on one.
pub fn scrim() -> Div {
    div().absolute().top_0().left_0().size_full().bg(theme::scrim()).occlude()
}

/// Standard top-right close (`×`) icon button for modal panels and sheets.
pub fn modal_close_button(
    id: impl Into<ElementId>,
    on_close: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    div()
        .id(id)
        .role(gpui::Role::Button)
        .aria_label("Close")
        .flex_none()
        .size(px(28.))
        .rounded(px(theme::R_CONTROL))
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .tab_index(0)
        .hover(|style| style.bg(theme::hover()))
        .active(|style| style.bg(theme::pressed()))
        .focus_visible(|style| style.shadow(theme::focus_ring()))
        .tooltip(tip("Close", Some("Esc")))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(on_close)
        .child(glyph("icons/x.svg", 14., theme::text_soft()))
}

/// A modal panel: up to 440 wide (clamped to its container), title, then the caller's body and a [`modal_buttons`] row.
pub fn modal(title: impl Into<SharedString>) -> Div {
    let title = title.into();
    TITLE.with(|said| said.replace(Some(title.clone())));
    floating(theme::R_MODAL)
        .w(px(440.))
        .max_w_full()
        .p(px(20.))
        .shadow(theme::shadow_modal())
        .flex()
        .flex_col()
        .child(div().id("dialog-title").role(gpui::Role::Heading).aria_label(title.clone()).type_title().child(title))
}

/// A modal panel with a top-right `×` close button alongside its title.
pub fn modal_with_close(
    title: impl Into<SharedString>,
    close_id: impl Into<ElementId>,
    on_close: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Div {
    let title = title.into();
    TITLE.with(|said| said.replace(Some(title.clone())));
    floating(theme::R_MODAL)
        .w(px(440.))
        .max_w_full()
        .p(px(20.))
        .shadow(theme::shadow_modal())
        .flex()
        .flex_col()
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(12.))
                .child(
                    div()
                        .id("dialog-title")
                        .role(gpui::Role::Heading)
                        .aria_label(title.clone())
                        .flex_1()
                        .min_w_0()
                        .type_title()
                        .child(title),
                )
                .child(modal_close_button(close_id, on_close)),
        )
}

/// Mounts a modal panel at [`Layer::Modal`] above every pane, toast, and window button, with
/// 16 pt outer padding, viewport width/height clamping, and vertical scrolling when tall.
pub fn modal_layer(
    id: impl Into<ElementId>,
    window: &Window,
    panel: impl IntoElement,
    on_dismiss: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let tall = f32::from(window.viewport_size().height);
    let keyboard = if crate::gui::phone::active() { crate::gui::phone::tokens::keyboard() } else { 0. };
    let max_h = (tall - keyboard - 32.).max(200.);
    deferred(
        div()
            .id(id)
            .absolute()
            .inset_0()
            .p(px(16.))
            .bg(theme::scrim())
            .occlude()
            .flex()
            .items_center()
            .justify_center()
            .on_click(on_dismiss)
            .child(
                dialog(div().id("modal-scroll"))
                    .max_w_full()
                    .max_h(px(max_h))
                    .overflow_y_scroll()
                    .rounded(px(theme::R_MODAL))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(|_, _, cx| cx.stop_propagation())
                    .child(panel),
            ),
    )
    .priority(Layer::Modal as usize)
    .into_any_element()
}

/// Same as [`modal_layer`] for callers without `&Window`: uses `max_h_full()` inside the 16 pt padded
/// viewport backdrop so the modal stays clamped to `(W - 32) × (H - 32)` and scrolls when tall.
pub fn modal_layer_fit(
    id: impl Into<ElementId>,
    panel: impl IntoElement,
    on_dismiss: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    deferred(
        div()
            .id(id)
            .absolute()
            .inset_0()
            .p(px(16.))
            .bg(theme::scrim())
            .occlude()
            .flex()
            .items_center()
            .justify_center()
            .on_click(on_dismiss)
            .child(
                dialog(div().id("modal-scroll"))
                    .max_w_full()
                    .max_h_full()
                    .overflow_y_scroll()
                    .rounded(px(theme::R_MODAL))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(|_, _, cx| cx.stop_propagation())
                    .child(panel),
            ),
    )
    .priority(Layer::Modal as usize)
    .into_any_element()
}

thread_local! {
    /// The title of the panel [`modal`] made last, for the layer it is mounted in to name the
    /// dialog by. Taken by the next layer that is built.
    static TITLE: std::cell::RefCell<Option<SharedString>> = const { std::cell::RefCell::new(None) };
    /// The one focus scope every dialog's layer tracks, so Tab can tell inside from outside.
    static SCOPE: std::cell::RefCell<Option<gpui::FocusHandle>> = const { std::cell::RefCell::new(None) };
}

/// Makes the scope dialogs track. Called once, when the window is made.
pub fn dialog_scope(cx: &mut App) {
    SCOPE.with(|scope| scope.borrow_mut().get_or_insert_with(|| cx.focus_handle()).clone());
}

/// What a layer's panel holder is to assistive technology: a modal dialog, named by its title.
fn dialog(holder: Stateful<Div>) -> Stateful<Div> {
    let holder = holder.role(gpui::Role::Dialog).aria_modal(true);
    let holder = match TITLE.with(|title| title.borrow_mut().take()) {
        Some(title) => holder.aria_label(title),
        None => holder,
    };
    focus_scope(holder)
}

/// Marks what floats over the window (a dialog, an open menu) as where [`tab`] stays.
pub fn focus_scope<E: InteractiveElement>(floating: E) -> E {
    match SCOPE.with(|scope| scope.borrow().clone()) {
        Some(scope) => floating.track_focus(&scope),
        None => floating,
    }
}

/// Tab and Shift-Tab. While a dialog is open the step stays inside it: the scrim stops the
/// pointer, and this stops the keyboard from reaching what is behind it. From outside an open
/// dialog the first step goes in.
pub fn tab(forward: bool, window: &mut Window, cx: &mut App) {
    let step = |window: &mut Window, cx: &mut App| if forward { window.focus_next(cx) } else { window.focus_prev(cx) };
    step(window, cx);
    let Some(scope) = SCOPE.with(|scope| scope.borrow().clone()) else { return };
    let landed = window.focused(cx);
    // Walks on until a stop inside the dialog. Back where it landed means no dialog is open
    // (or it has no stop), and the step stands as it was.
    for _ in 0..4096 {
        if scope.contains_focused(window, cx) {
            return;
        }
        step(window, cx);
        if window.focused(cx) == landed {
            return;
        }
    }
    if let Some(landed) = landed {
        window.focus(&landed, cx);
    }
}

#[cfg(all(test, feature = "gui-shot"))]
mod dialog_tests {
    use super::*;
    use gpui::{FocusHandle, TestApp};

    struct Page {
        behind: FocusHandle,
        inside: [FocusHandle; 2],
        open: bool,
    }

    impl Render for Page {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> Div {
            let stop = |id: &'static str, handle: &FocusHandle| div().id(id).track_focus(handle).tab_index(0);
            div()
                .child(stop("behind", &self.behind))
                .when(self.open, |page| {
                    let panel = modal("Delete chat").child(stop("cancel", &self.inside[0])).child(stop("delete", &self.inside[1]));
                    page.child(modal_layer_fit("layer", panel, |_, _, _| {}))
                })
        }
    }

    #[test]
    fn tab_stays_inside_an_open_dialog_and_moves_freely_without_one() {
        let mut app = TestApp::new();
        let mut window = app.open_window(|_, cx| {
            dialog_scope(cx);
            let stop = |cx: &mut Context<Page>| cx.focus_handle().tab_stop(true);
            Page { behind: stop(cx), inside: [stop(cx), stop(cx)], open: true }
        });
        window.draw();
        for _ in 0..5 {
            window.update(|page, window, cx| {
                tab(true, window, cx);
                assert!(page.inside.iter().any(|stop| stop.is_focused(window)), "Tab left the dialog");
            });
        }
        window.update(|page, window, cx| {
            tab(false, window, cx);
            assert!(page.inside.iter().any(|stop| stop.is_focused(window)), "Shift-Tab left the dialog");
            page.open = false;
            window.refresh();
        });
        window.draw();
        window.update(|page, window, cx| {
            tab(true, window, cx);
            assert!(page.behind.is_focused(window), "with no dialog, Tab reaches the page");
        });
    }
}

pub fn accessible_modal(title: impl Into<SharedString>) -> Stateful<Div> {
    let title = title.into();
    modal(title.clone()).id("modal").role(gpui::Role::Dialog).aria_label(title).aria_modal(true)
}

/// Persistent, layout-neutral announcer. Keep the id mounted when there is no update.
pub fn live_status(id: &'static str, words: impl Into<SharedString>) -> Stateful<Div> {
    div().id(id).absolute().size_0()
        .role(gpui::Role::Status)
        .aria_label(words)
        .aria_live(gpui::accesskit::Live::Polite)
        .aria_live_atomic(true)
}

#[test]
fn assistive_technology_can_read_modal_titles_and_live_status() {
    use gpui::Element;
    let dialog = accessible_modal("Delete message");
    let mut node = gpui::accesskit::Node::new(dialog.a11y_role().unwrap());
    dialog.write_a11y_info(&mut node);
    assert_eq!(node.role(), gpui::Role::Dialog);
    assert_eq!(node.label(), Some("Delete message"));
    let status = live_status("test-status", "Call reconnected");
    let mut node = gpui::accesskit::Node::new(status.a11y_role().unwrap());
    status.write_a11y_info(&mut node);
    assert_eq!(node.role(), gpui::Role::Status);
    assert_eq!(node.live(), Some(gpui::accesskit::Live::Polite));
    assert_eq!(node.label(), Some("Call reconnected"));
}

/// A modal's words: 13 / 18 in `text_soft`.
#[allow(dead_code)]
pub fn modal_body(words: impl Into<SharedString>) -> Div {
    div().mt(px(8.)).type_ui().text_color(theme::text_soft()).child(words.into())
}

/// Buttons sit right, 8 apart, wrapping cleanly on narrow viewports, the main action last.
#[allow(dead_code)]
pub fn modal_buttons() -> Div {
    div().mt(px(20.)).flex().flex_wrap().justify_end().gap(px(8.))
}

/// A sheet: the same panel hung from the title bar, so its top corners are square.
#[allow(dead_code)]
pub fn sheet(title: impl Into<SharedString>) -> Div {
    modal(title).rounded_t(px(0.))
}

/// One toast: an optional glyph in its semantic color, the words, and the caller's ghost action.
/// 340 wide; the window's layer narrows it to `place::toast_width` in a small window.
pub fn toast(icon: Option<(&'static str, Rgba)>, words: impl Into<SharedString>) -> Div {
    let words = words.into();
    floating(theme::R_FLOAT)
        .w(px(340.))
        .min_h(px(40.))
        .p(px(12.))
        .shadow(theme::shadow_popover())
        .flex()
        .items_center()
        .gap(px(8.))
        .children(icon.map(|(icon, color)| glyph(icon, 16., color)))
        .child(super::spoken(gpui::Role::Status, words.clone()).flex_1().min_w_0().child(words))
}

/// Fades a floating element in as it mounts: menus and popovers 120 ms, modals and toasts 160.
/// It runs once and asks for no frame afterwards. Under Reduce Motion it is drawn whole at once.
pub fn fade_in<E: IntoElement + Styled + 'static>(
    id: impl Into<ElementId>,
    milliseconds: u64,
    element: E,
) -> AnimationElement<E> {
    let milliseconds = if crate::gui::app::reduce_motion() { 0 } else { milliseconds };
    let animation = Animation::new(Duration::from_millis(milliseconds.max(1))).with_easing(gpui::ease_out_quint());
    // A still starts where the fade ends: its first frame may be the picture.
    let still = still();
    element.with_animation(id, animation, move |element, delta| element.opacity(if still { 1. } else { delta }))
}

/// A screenshot (`--shot`) is a still: what fades in is drawn as it ends. A layer opened by the
/// frame the picture is taken from (the composer's picker, staged once its button has a place)
/// would otherwise be caught at the start of its fade, invisible.
fn still() -> bool {
    #[cfg(feature = "gui-shot")]
    {
        static STILL: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *STILL.get_or_init(|| std::env::args().any(|arg| arg == "--shot") && !std::env::args().any(|arg| arg == "--frames"))
    }
    #[cfg(not(feature = "gui-shot"))]
    {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::menu_step;

    #[test]
    fn menu_keys_wrap_through_the_rows() {
        assert_eq!(menu_step(0, 4, true), 0);
        assert_eq!(menu_step(3, 0, false), 2);
        assert_eq!(menu_step(3, 2, true), 0);
        assert_eq!(menu_step(3, 1, false), 0);
        assert_eq!(menu_step(3, 5, true), 0);
    }
}
