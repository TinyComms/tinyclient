//! An oversized desktop menu can use the display's work area, independent of
//! the chat window. Keep the normal in-window path as the fallback.
use super::components::{place, placed, Layer, Place};
use gpui::{
    div, point, prelude::*, px, size, AnyElement, AnyWindowHandle, App, Bounds, ElementId,
    FocusHandle, KeyDownEvent, Pixels, Point, Size, Window, WindowBounds, WindowKind,
    WindowOptions,
};
use std::{
    cell::{Cell, RefCell},
    rc::{Rc, Weak},
};

type Measure = Box<dyn FnOnce(Size<Pixels>, &mut Window, &mut App)>;
type Draw<T> = fn(&mut T, &mut Window, &mut Context<T>) -> Option<AnyElement>;
type Key<T> = fn(&mut T, &KeyDownEvent, &mut Window, &mut Context<T>) -> bool;

#[derive(Default)]
struct State {
    owner: Cell<Option<AnyWindowHandle>>,
    attempted: Cell<bool>,
    measure: RefCell<Option<Measure>>,
}

#[derive(Default)]
pub(super) struct Popup(Rc<State>);

fn frame(at: Point<Pixels>, content: Size<Pixels>, screen: Bounds<Pixels>) -> Bounds<Pixels> {
    fn axis(at: Pixels, start: Pixels, room: Pixels, length: Pixels) -> Pixels {
        let end = start + room - length;
        let after = at + px(2.);
        let before = at - length - px(2.);
        if after > end && before >= start {
            before
        } else {
            after.clamp(start, end.max(start))
        }
    }
    let width = content.width.ceil().min(screen.size.width);
    let height = content.height.ceil().min(screen.size.height);
    Bounds {
        origin: point(
            axis(at.x, screen.origin.x, screen.size.width, width),
            axis(at.y, screen.origin.y, screen.size.height, height),
        ),
        size: size(width, height),
    }
}

impl Popup {
    pub fn owner(&self) -> Option<AnyWindowHandle> {
        self.0.owner.get()
    }

    pub fn show<T: 'static>(
        &self,
        at: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<T>,
        draw: Draw<T>,
        dismiss: fn(&mut T, &mut Context<T>),
    ) -> bool {
        self.show_with_key(at, window, cx, draw, dismiss, |_, _, _, _| false)
    }

    pub fn show_with_key<T: 'static>(
        &self,
        at: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<T>,
        draw: Draw<T>,
        dismiss: fn(&mut T, &mut Context<T>),
        key: Key<T>,
    ) -> bool {
        if let Some(owner) = self.owner() {
            return owner == window.window_handle();
        }
        if self.0.attempted.get()
            || super::phone::active()
            // GPUI's X11 PopUp is an override-redirect notification and may
            // never receive focus. Like Wayland, keep the inline click catcher.
            || cfg!(any(target_os = "ios", target_os = "android", target_os = "linux"))
        {
            return false;
        }
        let state = Rc::downgrade(&self.0);
        let view = cx.weak_entity();
        self.0
            .measure
            .replace(Some(Box::new(move |content, window, cx| {
                let viewport = window.viewport_size();
                if content.height + px(2. * place::MARGIN) <= viewport.height
                    && content.width + px(2. * place::MARGIN) <= viewport.width
                {
                    return;
                }
                let Some(display) = window.display(cx) else {
                    return;
                };
                let bounds = frame(
                    window.bounds().origin + at,
                    content,
                    display.visible_bounds(),
                );
                let display_id = display.id();
                let parent = window.window_handle();
                cx.defer(move |cx| {
                    let (Some(live), Some(view)) = (state.upgrade(), view.upgrade()) else {
                        return;
                    };
                    if !cx.windows().contains(&parent) || live.attempted.replace(true) {
                        return;
                    }
                    live.owner.set(Some(parent));
                    let options = WindowOptions {
                        window_bounds: Some(WindowBounds::Windowed(bounds)),
                        display_id: Some(display_id),
                        titlebar: None,
                        kind: WindowKind::PopUp,
                        is_resizable: false,
                        is_minimizable: false,
                        is_movable: false,
                        focus: true,
                        show: true,
                        ..Default::default()
                    };
                    let id = view.entity_id();
                    let result = cx.open_window(options, move |window, cx| {
                        cx.new(|cx| {
                            let focus = cx.focus_handle();
                            window.focus(&focus, cx);
                            let redraw = cx.observe(&view, |_, _, cx| cx.notify());
                            let view_gone =
                                cx.observe_release_in(&view, window, |_, _, window, _| {
                                    window.remove_window();
                                });
                            // A pane may outlive the detached window that displayed it.
                            let handle = window.window_handle();
                            let parent_gone = cx.on_window_closed(move |cx, id| {
                                if id == parent.window_id() {
                                    cx.defer(move |cx| {
                                        let _ = handle
                                            .update(cx, |_, window, _| window.remove_window());
                                    });
                                }
                            });
                            // Programmatic closes (including Cmd-W) skip should-close.
                            cx.on_release(|this: &mut MenuWindow<T>, cx| this.release_owner(cx))
                                .detach();
                            cx.observe_window_activation(
                                window,
                                |this: &mut MenuWindow<T>, window, cx| {
                                    if !window.is_window_active() {
                                        this.dismiss(window, cx);
                                    }
                                },
                            )
                            .detach();
                            let weak = cx.weak_entity();
                            window.on_window_should_close(cx, move |window, cx| {
                                let _ = weak.update(cx, |this, cx| this.dismiss(window, cx));
                                true
                            });
                            MenuWindow {
                                state,
                                view: view.downgrade(),
                                draw,
                                dismiss,
                                key,
                                focus,
                                _subscriptions: [redraw, view_gone, parent_gone],
                            }
                        })
                    });
                    if result.is_err() {
                        live.owner.set(None);
                    }
                    cx.notify(id);
                });
            })));
        false
    }

    pub fn placed(
        &self,
        id: impl Into<ElementId>,
        at: Place,
        layer: Layer,
        window: &Window,
        content: impl IntoElement,
    ) -> AnyElement {
        if self.owner().is_some() {
            return div()
                .id(id)
                .size_full()
                .overflow_y_scroll()
                .child(content)
                .into_any_element();
        }
        let state = Rc::downgrade(&self.0);
        let probe =
            div()
                .flex_none()
                .child(content)
                .on_children_prepainted(move |children, window, cx| {
                    if let (Some(state), Some(child)) = (state.upgrade(), children.first()) {
                        if let Some(measure) = state.measure.take() {
                            measure(child.size, window, cx);
                        }
                    }
                });
        placed(id, at, layer, window, probe)
    }
}

struct MenuWindow<T: 'static> {
    state: Weak<State>,
    view: gpui::WeakEntity<T>,
    draw: Draw<T>,
    dismiss: fn(&mut T, &mut Context<T>),
    key: Key<T>,
    focus: FocusHandle,
    _subscriptions: [gpui::Subscription; 3],
}

impl<T: 'static> MenuWindow<T> {
    // Each open has its own state. A late close cannot touch a replacement,
    // and only the first of blur, should-close and release dismisses the menu.
    fn release_owner(&self, cx: &mut App) {
        if self
            .state
            .upgrade()
            .is_some_and(|state| state.owner.take().is_some())
        {
            let _ = self.view.update(cx, self.dismiss);
        }
    }

    fn dismiss(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.release_owner(cx);
        window.remove_window();
    }
}

impl<T: 'static> Render for MenuWindow<T> {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let state = self
            .state
            .upgrade()
            .filter(|state| state.owner.get().is_some());
        let body = state.as_ref().and_then(|_| {
            self.view
                .update(cx, |view, cx| (self.draw)(view, window, cx))
                .ok()
                .flatten()
        });
        if body.is_none() {
            // The parent already handled the action and closed its menu.
            if let Some(state) = state {
                state.owner.set(None);
            }
            window.remove_window();
        }
        div()
            .size_full()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if !this
                    .state
                    .upgrade()
                    .is_some_and(|state| state.owner.get().is_some())
                {
                    return;
                }
                let handled = this
                    .view
                    .update(cx, |view, cx| (this.key)(view, event, window, cx))
                    .unwrap_or(false);
                if !handled && event.keystroke.key == "escape" {
                    this.dismiss(window, cx);
                }
            }))
            .children(body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn menu_flips_on_the_current_display_and_only_shrinks_at_screen_edges() {
        let screen = Bounds {
            origin: point(px(-1000.), px(30.)),
            size: size(px(1000.), px(800.)),
        };
        let at = point(px(-10.), px(780.));
        let menu = frame(at, size(px(260.), px(600.)), screen);
        assert_eq!(menu.origin, point(px(-272.), px(178.)));
        assert_eq!(menu.size.height, px(600.));
        assert_eq!(frame(at, size(px(1400.), px(900.)), screen), screen);
    }
}
