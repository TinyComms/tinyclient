//! The rail: one button per place. Inbox and People, one per signed-in network, the Spaces the
//! user pinned, then add and their own avatar. A button says what waits inside it and nothing
//! about its connection: trouble shows as a banner in the pane concerned.

use super::components::{badge_dot, divider, glyph, network_icon, tip, Avatar, Shape};
use super::layout::{drags_window, rail_width, Menu, TOP_BAR};
use super::phone::tokens;
use super::people::presence;
use super::sidebar::Mode;
use super::state::{Shell, Snapshot};
use super::theme::{self, Type};
use gpui::{
    div, prelude::*, px, AnyElement, Bounds, Context, Div, ElementId, MouseButton, Pixels, SharedString, Stateful,
    Window,
};
use std::time::Duration;
use protocol::{Link, Network};

/// What a rail button's tooltip says after its name.
fn waiting(attention: u32, unread: bool) -> String {
    match (attention, unread) {
        (0, false) => String::new(),
        (0, true) => " · Unread".to_owned(),
        (1, _) => " · 1 waiting".to_owned(),
        (count, _) => format!(" · {count} waiting"),
    }
}

/// Servers a rail list shows before it says how many more there are.
const FLYOUT_SHOWN: usize = 5;

/// A list of servers hanging off a rail icon. `button` and `list`: the pointer is on the icon, on
/// the list. `shown`: the beat before it appears has passed.
#[derive(Clone, Debug)]
pub struct Flyout {
    pub network: Network,
    pub at: Bounds<Pixels>,
    pub button: bool,
    pub list: bool,
    pub shown: bool,
    pub keyboard: bool,
    pub opener: Option<gpui::FocusHandle>,
}

/// One button of the rail.
struct Place {
    mode: Mode,
    content: AnyElement,
    /// The number of things that need me inside, and whether anything else is unread.
    waiting: (u32, bool),
    /// A mention of me is inside: the dot (or the Inbox's number) is accent.
    mention: bool,
    /// Only the Inbox carries a number (rule 5); every other place a dot.
    counted: bool,
    /// The account is in trouble: drawn faint, the pane says why.
    faint: bool,
    name: SharedString,
    /// Its position, which is its `cmd-digit`.
    index: usize,
}

impl Shell {
    /// The places `cmd-1` to `cmd-9` reach, in the rail's order.
    pub(super) fn places(&self) -> Vec<Mode> {
        let networks = self.snapshot.iter().flat_map(|snapshot| snapshot.signed_in()).map(Mode::Network);
        let pins = self.sidebar_state.pins.iter().filter(|pin| self.spaces.iter().any(|s| &s.key == *pin));
        [Mode::Inbox, Mode::People].into_iter().chain(networks).chain(pins.cloned().map(Mode::Space)).collect()
    }

    fn rail_button(&self, id: impl Into<ElementId>, place: Place, cx: &mut Context<Self>) -> Stateful<Div> {
        let Place { mode, content, waiting: (attention, unread), mention, counted, faint, name, index: place } = place;
        let lit = self.sidebar_state.mode == mode;
        let call_here = matches!(mode, Mode::Network(net) if self.snapshot.as_ref().and_then(|s| s.call.as_ref()).is_some_and(|c| c.conversation.network == net && matches!(c.state, protocol::CallState::Joined | protocol::CallState::Reconnecting)));
        let phone = super::phone::active();
        const KEYS: [&str; 9] = ["⌘1", "⌘2", "⌘3", "⌘4", "⌘5", "⌘6", "⌘7", "⌘8", "⌘9"];
        let label = format!("{name}{}", waiting(attention, unread));
        let flies = !phone
            && matches!(mode, Mode::Network(net @ (Network::Slack | Network::Mattermost | Network::Discord))
                if self.spaces.iter().filter(|s| s.key.network == net).count() >= if net == Network::Discord { 1 } else { 2 });
        let flyout_open = matches!(mode, Mode::Network(network) if self.layout_state.flyout.as_ref().is_some_and(|flyout| flyout.network == network));
        div()
            .id(id)
            .role(gpui::Role::Button)
            .aria_label(label.clone())
            .aria_expanded(flyout_open)
            .when(lit, |row| row.aria_description("Current place"))
            .tab_index(0)
            .focus_visible(|style| style.shadow(theme::focus_ring_inset()))
            .relative()
            .size(px(44.))
            .flex_none()
            .rounded(px(theme::R_FLOAT))
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .when(lit, |button| button.bg(theme::selected()))
            .when(!lit && !phone, |button| button.hover(|style| style.bg(theme::hover())))
            .when(phone, |button| button.active(|style| style.bg(theme::pressed())))
            .when(!flies, |button| button.tooltip(tip(label, KEYS.get(place).copied())))
            .when_some(flies.then_some(mode.clone()), |button, mode| {
                let Mode::Network(network) = mode else { return button };
                button
                    .track_focus(self.layout_state.rail_focus.get(&network).expect("eligible network has a rail focus handle"))
                    .on_hover(cx.listener(move |this, over: &bool, window, cx| this.rail_hover(network, *over, window, cx)))
                    .on_key_down(cx.listener(move |this, event: &gpui::KeyDownEvent, window, cx| {
                        if event.keystroke.key == "down" {
                            cx.stop_propagation();
                            this.rail_keyboard_open(network, window, cx);
                        }
                    }))
            })
            .on_click(cx.listener(move |this, _, window, cx| this.visit(mode.clone(), window, cx)))
            .child(div().when(faint, |content| content.opacity(0.4)).child(content))
            .children(rail_badge(attention, unread, mention, counted))
            .when(call_here, |button| {
                button.child(
                    div()
                        .absolute()
                        .bottom(px(6.))
                        .right(px(6.))
                        .size(px(8.))
                        .rounded_full()
                        .bg(theme::positive())
                        .border_1()
                        .border_color(theme::rail()),
                )
            })
    }

    /// Open the flyout from the keyboard when its rail button is focused. Centering the anchor in
    /// the rail keeps it visible even when the focused button is in a scrolled server list.
    fn rail_keyboard_open(&mut self, network: Network, window: &mut Window, cx: &mut Context<Self>) {
        let y = f32::from(window.viewport_size().height) / 2. - 22.;
        let at = super::components::place::anchor(0., y.max(0.), super::layout::RAIL_WIDTH, 44.);
        let opener = self.layout_state.rail_focus.get(&network).cloned();
        self.layout_state.flyout = Some(Flyout { network, at, button: false, list: false, shown: true, keyboard: true, opener });
        window.focus(&self.layout_state.flyout_focus, cx);
        self.rail_flyout_lapse(network, window.window_handle(), Duration::from_millis(200), cx);
        cx.notify();
    }

    /// The pointer came to rest on a network's rail icon, or left it: after a beat the list of
    /// that network's servers or workspaces hangs off the icon, and goes when the pointer has
    /// left both.
    fn rail_hover(&mut self, network: Network, over: bool, window: &mut Window, cx: &mut Context<Self>) {
        const WAIT: Duration = Duration::from_millis(250);
        const GRACE: Duration = Duration::from_millis(200);
        if over {
            let y = f32::from(window.mouse_position().y) - 22.;
            let at = super::components::place::anchor(0., y.max(0.), super::layout::RAIL_WIDTH, 44.);
            let shown = self.layout_state.flyout.as_ref().is_some_and(|f| f.shown);
            self.layout_state.flyout = Some(Flyout { network, at, button: true, list: false, shown, keyboard: false, opener: None });
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(if shown { Duration::ZERO } else { WAIT }).await;
                let _ = this.update(cx, |this, cx| {
                    if let Some(flyout) = this.layout_state.flyout.as_mut().filter(|f| f.network == network && f.button) {
                        flyout.shown = true;
                        cx.notify();
                    }
                });
            })
            .detach();
        } else {
            if let Some(flyout) = self.layout_state.flyout.as_mut().filter(|f| f.network == network) {
                flyout.button = false;
            }
            self.rail_flyout_lapse(network, window.window_handle(), GRACE, cx);
        }
    }

    /// After a grace, drop the flyout if the pointer is on neither the icon nor the list.
    fn rail_flyout_lapse(&mut self, network: Network, window: gpui::AnyWindowHandle, grace: Duration, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(grace).await;
            let _ = cx.update_window(window, |_, window, cx| {
                let _ = this.update(cx, |this, cx| {
                    if let Some(flyout) = this.layout_state.flyout.as_ref().filter(|f| f.network == network && !f.button && !f.list) {
                        if flyout.keyboard && this.layout_state.flyout_focus.contains_focused(window, cx) {
                            this.rail_flyout_lapse(network, window.window_handle(), Duration::from_millis(200), cx);
                            return;
                        }
                        this.layout_state.flyout = None;
                        cx.notify();
                    }
                });
            });
        })
        .detach();
    }

    /// The list that hangs off a rail icon: the network's servers (Discord, Mattermost) or
    /// workspaces (Slack), the current one marked. Picking one goes there.
    pub(super) fn rail_flyout_layer(&self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let flyout = self.layout_state.flyout.as_ref().filter(|f| f.shown)?;
        let network = flyout.network;
        let here: Vec<&protocol::Space> = self.spaces.iter().filter(|s| s.key.network == network).collect();
        let single = network != Network::Discord;
        if here.len() < if single { 2 } else { 1 } {
            return None;
        }
        let current = match (&self.sidebar_state.mode, single) {
            (Mode::Space(key), _) => Some(key.clone()),
            (_, true) => self.workspace_space(network),
            _ => None,
        };
        let mut menu = super::components::menu().w(px(260.)).child(super::components::menu_label(format!("{} · {}", network.label(), if network == Network::Slack { "Workspaces" } else { "Servers" })));
        let more = here.len().saturating_sub(FLYOUT_SHOWN);
        for (ix, space) in here.iter().take(FLYOUT_SHOWN).enumerate() {
            let key = space.key.clone();
            let click_key = key.clone();
            let keyboard_key = key.clone();
            let icon = self.media_path(&space.key, space.icon.as_ref());
            menu = menu.child(
                div()
                    .id(("rail-flyout-row", ix))
                    .role(gpui::Role::MenuItem)
                    .aria_label(space.name.clone())
                    .tab_index(0)
                    .focus_visible(|style| style.shadow(theme::focus_ring_inset()))
                    .h(px(28.))
                    .px(px(8.))
                    .mx(px(4.))
                    .rounded(px(theme::R_CONTROL))
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .cursor_pointer()
                    .when(current.as_ref() == Some(&space.key), |row| row.bg(theme::selected()))
                    .hover(|style| style.bg(theme::hover()))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.choose_rail_space(network, click_key.clone(), window, cx);
                    }))
                    .on_key_down(cx.listener(move |this, event: &gpui::KeyDownEvent, window, cx| {
                        if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                            cx.stop_propagation();
                            this.choose_rail_space(network, keyboard_key.clone(), window, cx);
                        }
                    }))
                    .child(Avatar::new(&space.key, &space.name, 20.).shape(Shape::Place).image_at(icon).build())
                    .child(div().flex_1().min_w_0().truncate().type_ui().text_color(theme::text()).child(space.name.clone()))
                    .children(super::components::rollup_badge(space.attention, space.unread)),
            );
        }
        if more > 0 {
            menu = menu.child(
                div()
                    .id("rail-flyout-more")
                    .role(gpui::Role::MenuItem)
                    .aria_label(format!("Show all {}", network.label()))
                    .tab_index(0)
                    .focus_visible(|style| style.shadow(theme::focus_ring_inset()))
                    .h(px(28.))
                    .px(px(8.))
                    .mx(px(4.))
                    .rounded(px(theme::R_CONTROL))
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .cursor_pointer()
                    .hover(|style| style.bg(theme::hover()))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.show_all_rail_spaces(network, window, cx);
                    }))
                    .on_key_down(cx.listener(move |this, event: &gpui::KeyDownEvent, window, cx| {
                        if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                            cx.stop_propagation();
                            this.show_all_rail_spaces(network, window, cx);
                        }
                    }))
                    .child(div().size(px(20.)).flex_none().flex().items_center().justify_center().child(glyph("icons/ellipsis.svg", 14., theme::text_faint())))
                    .child(div().flex_1().min_w_0().type_ui().text_color(theme::text_soft()).child(format!("{more} more")))
                    .child(glyph("icons/chevron-right.svg", 12., theme::text_faint())),
            );
        }
        let menu = menu
            .id("rail-flyout-list")
            .role(gpui::Role::Menu)
            .aria_label(format!("{} {}", network.label(), if network == Network::Slack { "workspaces" } else { "servers" }))
            .tab_index(0)
            .track_focus(&self.layout_state.flyout_focus)
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                match event.keystroke.key.as_str() {
                    "down" => window.focus_next(cx),
                    "up" => window.focus_prev(cx),
                    "escape" => {
                        let opener = this.layout_state.flyout.take().and_then(|flyout| flyout.opener);
                        if let Some(opener) = opener.as_ref() {
                            window.focus(opener, cx);
                        }
                        cx.notify();
                    }
                    _ => return,
                }
                cx.stop_propagation();
                cx.notify();
            }))
            .on_hover(cx.listener(move |this, over: &bool, window, cx| {
            if let Some(flyout) = this.layout_state.flyout.as_mut().filter(|flyout| flyout.network == network) {
                flyout.list = *over;
            }
            if !*over {
                this.rail_flyout_lapse(network, window.window_handle(), Duration::from_millis(200), cx);
            }
        }));
        Some(super::components::placed("rail-flyout", super::components::Place::Beside(flyout.at), super::components::Layer::Popover, window, menu))
    }

    fn close_rail_flyout(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let opener = self.layout_state.flyout.take().and_then(|flyout| flyout.keyboard.then_some(flyout.opener).flatten());
        if let Some(opener) = opener.as_ref() {
            window.focus(opener, cx);
        }
    }

    fn choose_rail_space(&mut self, network: Network, key: protocol::Key, window: &mut Window, cx: &mut Context<Self>) {
        self.close_rail_flyout(window, cx);
        if network == Network::Discord {
            self.visit(Mode::Space(key), window, cx);
        } else {
            match network {
                Network::Slack => self.sidebar_state.slack = Some(key),
                Network::Mattermost => self.sidebar_state.mattermost = Some(key),
                _ => return,
            }
            self.visit(Mode::Network(network), window, cx);
            self.show_mode(cx);
        }
    }

    fn show_all_rail_spaces(&mut self, network: Network, window: &mut Window, cx: &mut Context<Self>) {
        self.close_rail_flyout(window, cx);
        self.visit(Mode::Network(network), window, cx);
    }

    /// A rail click: the place opens in the sidebar. In a window too narrow to keep the
    /// sidebar in the row, it floats over the conversation.
    pub(super) fn visit(&mut self, mode: Mode, window: &mut Window, cx: &mut Context<Self>) {
        let state = &mut self.layout_state;
        let width = f32::from(window.viewport_size().width);
        // A rail click always brings a hidden sidebar back.
        state.sidebar_hidden = false;
        if super::layout::plan(width, state.sidebar_width, false, None).sidebar.is_none() {
            state.floating = !super::phone::active() && !(state.floating && self.sidebar_state.mode == mode);
        }
        self.go(mode, cx);
        cx.notify();
    }

    pub(super) fn rail(&self, snapshot: &Snapshot, _window: &mut Window, cx: &mut Context<Self>) -> Stateful<Div> {
        let mode = &self.sidebar_state.mode;
        let tint = |lit: bool| if lit { theme::text() } else { theme::text_soft() };
        let rule = || div().w(px(28.)).flex_none().child(divider());
        let mut place = 0;
        let mut next = || {
            place += 1;
            place - 1
        };

        let inbox = Place {
            mode: Mode::Inbox,
            content: glyph("icons/inbox.svg", 20., tint(*mode == Mode::Inbox)).into_any_element(),
            waiting: (snapshot.attention(None), snapshot.unread(None)),
            mention: self.sidebar_state.counts.mentions > 0,
            counted: true,
            faint: false,
            name: "Inbox".into(),
            index: next(),
        };
        let inbox = self.rail_button("rail-inbox", inbox, cx);
        let people = Place {
            mode: Mode::People,
            content: glyph("icons/users.svg", 20., tint(*mode == Mode::People)).into_any_element(),
            waiting: (0, self.sidebar_state.friend_requests > 0),
            mention: false,
            counted: false,
            faint: false,
            name: "People".into(),
            index: next(),
        };
        let people = self.rail_button("rail-people", people, cx);

        let mut places = div().flex().flex_col().items_center().gap(px(8.)).child(rule());
        for network in snapshot.signed_in() {
            let link = snapshot.link(network);
            let workspaces = snapshot.accounts_of(network);
            let name = match (link, workspaces) {
                (Link::Connected, 0 | 1) => network.label().to_owned(),
                (Link::Connected, n) => format!("{} · {n} {}", network.label(), if matches!(network, Network::Discord | Network::Telegram | Network::Signal | Network::Messages | Network::Tiny | Network::Mattermost) { "accounts" } else { "workspaces" }),
                (other, _) => format!("{} · {}", network.label(), super::components::link_word(other)),
            };
            let trouble = snapshot.accounts.iter().any(|a| a.key.network == network && (a.link == Link::Expired || !a.required.is_empty()));
            let mentioned = self.sidebar_state.inbox.all().iter().any(|c| c.key.network == network && c.mentions > 0 && !c.muted);
            let place = Place {
                mode: Mode::Network(network),
                content: network_icon(network, 24.).into_any_element(),
                waiting: (snapshot.attention(Some(network)), snapshot.unread(Some(network))),
                mention: mentioned,
                counted: false,
                faint: trouble,
                name: name.into(),
                index: next(),
            };
            places = places.child(self.rail_button(("rail-network", network as usize), place, cx));
        }
        // CONTRACT: the window's prefs (slice A's) keep pinned Spaces only, so a pinned Telegram
        // folder (`04` §4, P2) has nowhere to be remembered yet.
        let pins: Vec<_> = self
            .sidebar_state
            .pins
            .iter()
            .filter_map(|pin| self.spaces.iter().find(|space| &space.key == pin))
            .collect();
        if !pins.is_empty() {
            places = places.child(rule());
        }
        for (ix, space) in pins.into_iter().enumerate() {
            let icon = self.media_path(&space.key, space.icon.as_ref());
            let avatar = Avatar::new(&space.key, &space.name, 36.).shape(Shape::Place).image_at(icon).build();
            let place = Place {
                mode: Mode::Space(space.key.clone()),
                content: avatar.into_any_element(),
                waiting: (space.attention, space.unread),
                mention: space.attention > 0,
                counted: false,
                faint: false,
                name: space.name.clone().into(),
                index: next(),
            };
            places = places.child(self.rail_button(("rail-pin", ix), place, cx));
        }

        // My picture: the one chosen on this device, else the first signed-in account that has
        // one, fetched if it is not here yet.
        let local = super::app::prefs::me();
        let me = snapshot.accounts.iter().find(|account| account.avatar.is_some()).or(snapshot.accounts.first());
        let mine = match me {
            Some(account) => {
                let key = protocol::Key::new(&account.key, account.me.clone());
                let name = match local.name.is_empty() {
                    true => self.people_state.hub().person(&key).map_or_else(|| account.name.clone(), |person| person.name),
                    false => local.name.clone(),
                };
                let picture = local.picture_path().or_else(|| self.person_picture(&key, cx)).or_else(|| self.own_avatar(&account.key));
                Avatar::new(&key, &name, 32.).image_at(picture)
            }
            None => Avatar::named(&local.name, 32.).image_at(local.picture_path()),
        };
        let mine = mine.build().children(
            presence::Shape::of(self.own_presence()).and_then(|shape| presence::dot(shape, 32., &presence::Ring::on(theme::rail()))),
        );
        let phone = super::phone::active();
        let chrome = |id: &'static str, menu: Menu, words: &'static str| {
            let lit = matches!((&self.layout_state.menu, &menu), (Some(Menu::Add), Menu::Add) | (Some(Menu::Own), Menu::Own));
            div()
                .id(id)
                .role(gpui::Role::Button)
                .aria_label(words)
                .aria_expanded(lit)
                .tab_index(0)
                .focus_visible(|style| style.shadow(theme::focus_ring_inset()))
                .size(px(44.))
                .flex_none()
                .rounded(px(theme::R_FLOAT))
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .when(lit, |button| button.bg(theme::selected()))
                .when(!phone, |button| button.hover(|style| style.bg(theme::hover())))
                .when(phone, |button| button.active(|style| style.bg(theme::pressed())))
                .tooltip(tip(words, None))
                .on_click(cx.listener(move |this, _, _, cx| this.open_menu(menu.clone(), cx)))
        };

        div()
            .id("places")
            .role(gpui::Role::Navigation)
            .aria_label("Places")
            .w(px(rail_width()))
            .h_full()
            .flex_none()
            .flex()
            .flex_col()
            .items_center()
            .bg(theme::rail())
            .border_r_1()
            .border_color(theme::hairline())
            // On a phone the status bar takes the strip's place, and the Inbox button sits level with
            // the sidebar's title: 4 above a 44 button in a 52 strip.
            .child(drags_window(div().h(px(if phone { tokens::safe_top() + 4. } else { TOP_BAR })).w_full().flex_none()))
            .child(div().flex().flex_col().items_center().gap(px(8.)).child(inbox).child(people))
            // The networks and pins scroll together; what is above and below never moves.
            .child(div().mt(px(8.)).flex_1().min_h_0().w_full().child(crate::gui::components::scroll::scroll_page("rail-scroll-frame", div().id("rail-places").size_full().overflow_y_scroll().child(places)).keyboard(false)))
            .child(
                div()
                    .flex_none()
                    .pt(px(8.))
                    .pb(px(8. + if phone { tokens::safe_bottom() } else { 0. }))
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(4.))
                    .child(chrome("rail-add", Menu::Add, "Add an account").size(px(if phone { 44. } else { 32. })).child(glyph("icons/plus.svg", 16., theme::text_faint())))
                    .child({
                        let (words, waiting) = match crate::update::shown() {
                            crate::update::Shown::Ready { .. } => ("Update ready", true),
                            crate::update::Shown::Available { .. } => ("Update available", true),
                            _ => ("You", false),
                        };
                        div()
                            .relative()
                            .child(chrome("rail-me", Menu::Own, words).child(mine))
                            .when(waiting, |row| {
                                row.child(
                                    div()
                                        .absolute()
                                        .top(px(2.))
                                        .right(px(2.))
                                        .size(px(10.))
                                        .rounded(px(5.))
                                        .border_2()
                                        .border_color(theme::rail())
                                        .bg(theme::accent()),
                                )
                            })
                            .child(self.settings_cog(cx))
                    }),
            )
    }

    /// Settings sits on the avatar so it is reachable without the macOS menu bar.
    fn settings_cog(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        div()
            .id("rail-settings")
            .role(gpui::Role::Button)
            .aria_label("Settings")
            .tab_index(0)
            .focus_visible(|style| style.shadow(theme::focus_ring()))
            .absolute()
            .bottom(px(1.))
            .left(px(1.))
            .size(px(20.))
            .rounded(px(10.))
            .flex()
            .items_center()
            .justify_center()
            .occlude()
            .cursor_pointer()
            .bg(theme::overlay())
            .border_2()
            .border_color(theme::rail())
            .hover(|style| style.bg(theme::over(theme::hover(), theme::overlay())))
            .tooltip(tip("Settings", Some("⌘,")))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(|this, _, _, cx| {
                cx.stop_propagation();
                this.close_menu(cx);
                super::settings::open(super::settings::Section::last(), cx);
            }))
            .child(glyph("icons/settings.svg", 12., theme::text()))
    }
}

/// The badge on a rail button: the Inbox's one number (accent when a mention is inside, else
/// outlined), a dot everywhere else, ringed in the rail's color.
fn rail_badge(attention: u32, unread: bool, mention: bool, counted: bool) -> Option<Div> {
    let ring = |badge: Div| badge.border_2().border_color(theme::rail());
    if counted && attention > 0 {
        let words = if attention > 99 { "99+".to_owned() } else { attention.to_string() };
        let pill = div()
            .h(px(20.))
            .min_w(px(20.))
            .px(px(5.))
            .rounded(px(10.))
            .flex()
            .items_center()
            .justify_center()
            .text_size(px(11.))
            .font_weight(theme::SEMIBOLD);
        let pill = if mention {
            pill.bg(theme::mention()).text_color(theme::on_accent()).border_2().border_color(theme::rail())
        } else {
            pill.bg(theme::rail()).text_color(theme::text()).border_1().border_color(theme::border_strong())
        };
        return Some(div().absolute().top(px(-4.)).right(px(-6.)).child(pill.child(words)));
    }
    if attention == 0 && !unread {
        return None;
    }
    let color = if mention || (!counted && attention > 0) { theme::mention() } else { theme::unread() };
    Some(div().absolute().top(px(-2.)).right(px(-2.)).rounded(px(6.)).child(ring(div().rounded(px(6.))).bg(theme::rail()).child(badge_dot(8., color).size(px(8.)))))
}
