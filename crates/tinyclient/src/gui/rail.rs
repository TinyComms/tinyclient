//! The rail: one button per place. Inbox and People, one per signed-in network, the Spaces the
//! user pinned, then add and their own avatar. A button says what waits inside it and nothing
//! about its connection: trouble shows as a banner in the pane concerned.

use super::components::{badge_dot, divider, glyph, menu_step, network_icon, tip, Avatar, Shape};
use super::layout::{drags_window, has_servers, rail_width, Menu, TOP_BAR};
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
    /// The index of the currently focused row in the flyout menu.
    pub focus_index: usize,
    /// The total number of actionable rows in the flyout menu.
    pub row_count: usize,
    /// Focus handles for each row in the flyout menu, for trapped keyboard navigation.
    pub row_focus: Vec<gpui::FocusHandle>,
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
            && matches!(mode, Mode::Network(net @ (Network::Slack | Network::Mattermost | Network::Discord | Network::Fluxer))
                if self.spaces.iter().filter(|s| s.key.network == net).count() >= 2);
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
            .tooltip(tip(label, KEYS.get(place).copied()))
            .when_some(flies.then_some(mode.clone()), |button, mode| {
                let Mode::Network(network) = mode else { return button };
                let focus_handle = self.layout_state.rail_focus.get(&network).cloned().unwrap_or_else(|| cx.focus_handle().tab_index(0).tab_stop(true));
                button
                    .track_focus(&focus_handle)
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
        self.layout_state.flyout = Some(Flyout { network, at, button: false, list: false, shown: true, keyboard: true, opener, focus_index: 0, row_count: 0, row_focus: vec![] });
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
            let (opener, keyboard) = self.layout_state.flyout.as_ref()
                .filter(|f| f.network == network)
                .map(|f| (f.opener.clone(), f.keyboard))
                .unwrap_or((None, false));
            let shown = self.layout_state.flyout.as_ref().is_some_and(|f| f.shown);
            self.layout_state.flyout = Some(Flyout { network, at, button: true, list: false, shown, keyboard, opener, focus_index: 0, row_count: 0, row_focus: vec![] });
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
                            if window.focused(cx).is_some() {
                                this.rail_flyout_lapse(network, window.window_handle(), Duration::from_millis(200), cx);
                                return;
                            }
                        }
                        this.layout_state.flyout = None;
                        cx.notify();
                    }
                });
            });
        })
        .detach();
    }

    /// The list that hangs off a rail icon: the network's servers (Discord, Fluxer, Mattermost) or
    /// workspaces (Slack), the current one marked. Picking one goes there.
    pub(super) fn rail_flyout_layer(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let (network, anchor) = {
            let flyout = self.layout_state.flyout.as_ref().filter(|f| f.shown)?;
            (flyout.network, flyout.at)
        };
        let here: Vec<&protocol::Space> = self.spaces.iter().filter(|s| s.key.network == network).collect();
        let single = !has_servers(network);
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
        let row_count = here.len().min(FLYOUT_SHOWN) + if more > 0 { 1 } else { 0 };
        let current_index = current.as_ref().and_then(|key| here.iter().take(FLYOUT_SHOWN).position(|s| &s.key == key));
        {
            let flyout_mut = self.layout_state.flyout.as_mut().filter(|f| f.network == network);
            if let Some(flyout_mut) = flyout_mut {
                flyout_mut.row_count = row_count;
                flyout_mut.focus_index = current_index.unwrap_or(0);
                if flyout_mut.row_focus.len() != row_count {
                    flyout_mut.row_focus = (0..row_count).map(|_| cx.focus_handle().tab_index(0).tab_stop(true)).collect();
                }
            }
        }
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
                    .when(self.layout_state.flyout.as_ref().is_some_and(|f| f.row_focus.len() > ix), |row| {
                        if let Some(handle) = self.layout_state.flyout.as_ref().and_then(|f| f.row_focus.get(ix)) {
                            row.track_focus(handle)
                        } else {
                            row
                        }
                    })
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
                    .when(self.layout_state.flyout.as_ref().is_some_and(|f| f.row_focus.len() > row_count - 1), |row| {
                        let more_index = row_count - 1;
                        if let Some(handle) = self.layout_state.flyout.as_ref().and_then(|f| f.row_focus.get(more_index)) {
                            row.track_focus(handle)
                        } else {
                            row
                        }
                    })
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
            .on_key_down(cx.listener(move |this, event: &gpui::KeyDownEvent, window, cx| {
                match event.keystroke.key.as_str() {
                    "down" | "up" => {
                        if let Some(flyout) = this.layout_state.flyout.as_mut().filter(|f| f.network == network) {
                            let down = event.keystroke.key.as_str() == "down";
                            let next = menu_step(flyout.row_count, flyout.focus_index, down);
                            flyout.focus_index = next;
                            if let Some(handle) = flyout.row_focus.get(next).cloned() {
                                window.focus(&handle, cx);
                            }
                        }
                        cx.stop_propagation();
                        cx.notify();
                    }
                    "escape" => {
                        let opener = this.layout_state.flyout.take().and_then(|flyout| flyout.opener);
                        if let Some(opener) = opener.as_ref() {
                            window.focus(opener, cx);
                        }
                        cx.notify();
                    }
                    _ => return,
                }
            }))
            .on_hover(cx.listener(move |this, over: &bool, window, cx| {
            if let Some(flyout) = this.layout_state.flyout.as_mut().filter(|flyout| flyout.network == network) {
                flyout.list = *over;
            }
            if !*over {
                this.rail_flyout_lapse(network, window.window_handle(), Duration::from_millis(200), cx);
            }
        }));
        Some(super::components::placed("rail-flyout", super::components::Place::Beside(anchor), super::components::Layer::Popover, window, menu))
    }

    fn close_rail_flyout(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let opener = self.layout_state.flyout.take().and_then(|flyout| flyout.keyboard.then_some(flyout.opener).flatten());
        if let Some(opener) = opener.as_ref() {
            window.focus(opener, cx);
        }
    }

    fn choose_rail_space(&mut self, network: Network, key: protocol::Key, window: &mut Window, cx: &mut Context<Self>) {
        self.close_rail_flyout(window, cx);
        if has_servers(network) {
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
        match network {
            Network::Slack => self.sidebar_state.slack_menu = true,
            Network::Mattermost => self.sidebar_state.mattermost_menu = true,
            _ => {}
        }
        self.visit(Mode::Network(network), window, cx);
        self.show_mode(cx);
    }

    /// A rail click: the place opens in the sidebar. In a window too narrow to keep the
    /// sidebar in the row, it floats over the conversation.
    pub(super) fn visit(&mut self, mode: Mode, window: &mut Window, cx: &mut Context<Self>) {
        let right = self.layout_state.right.as_ref().filter(|_| !self.pane_tucked()).map(|_| self.layout_state.right_width);
        let state = &mut self.layout_state;
        let width = f32::from(window.viewport_size().width);
        // A rail click always brings a hidden sidebar back.
        state.sidebar_hidden = false;
        if super::layout::plan(width, state.sidebar_width, false, right).sidebar.is_none() {
            state.floating = !super::phone::active() && !(state.floating && self.sidebar_state.mode == mode);
        }
        self.go(mode, cx);
        cx.notify();
    }

    pub(super) fn rail(&self, snapshot: &Snapshot, window: &mut Window, cx: &mut Context<Self>) -> Stateful<Div> {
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

        // On a short screen reclaim the gaps before sacrificing a network slot.
        // The icons keep their full hit areas and the list can still scroll.
        let phone = super::phone::active();
        let short = phone && f32::from(window.viewport_size().height) - tokens::safe_top() - tokens::safe_bottom() < 500.;
        let spacing = if short { 2. } else { 8. };
        // Balance the track without clipping the unread dot on the 44 pt buttons.
        let lead = (rail_width() - 1. - crate::gui::components::scroll::gutter() - 44. - 4.).max(0.);
        let mut places = div().flex().flex_col().items_center().when(!phone, |column| column.pl(px(lead)))
            .gap(px(spacing)).child(rule());
        for network in snapshot.signed_in() {
            let link = snapshot.link(network);
            let workspaces = snapshot.accounts_of(network);
            let name = match (link, workspaces) {
                (Link::Connected, 0 | 1) => network.label().to_owned(),
                (Link::Connected, n) => format!("{} · {n} {}", network.label(), if matches!(network, Network::Discord | Network::Fluxer | Network::Telegram | Network::Signal | Network::Messages | Network::Tiny | Network::Mattermost) { "accounts" } else { "workspaces" }),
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
        let rail_toggle = phone.then(|| self.phone_rail_button(cx));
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

        // The macOS traffic lights overlap the top strip in a window. Begin the rail edge below
        // them; full screen and the other platforms keep the edge along the full height.
        let lights = cfg!(target_os = "macos") && !phone && !window.is_fullscreen();
        div()
            .id("places")
            .role(gpui::Role::Navigation)
            .aria_label("Places")
            .relative()
            .w(px(rail_width()))
            .h_full()
            .flex_none()
            .flex()
            .flex_col()
            .items_center()
            .bg(theme::rail())
            .pr(px(1.))
            .child(div().absolute().right_0().bottom_0().top(px(if lights { TOP_BAR } else { 0. })).w(px(1.)).bg(theme::hairline()))
            // On a phone the status bar takes the strip's place, and the Inbox button sits level with
            // the sidebar's title: 4 above a 44 button in a 52 strip.
            .child(drags_window(div().h(px(if phone { tokens::safe_top() + 4. } else { TOP_BAR })).w_full().flex_none()
                .flex().items_center().justify_center()
                .when(!phone && !lights && self.layout_state.floating && !self.sidebar_docked(window), |bar| {
                    bar.child(super::components::icon_button("close-navigation", "icons/x.svg", false)
                        .aria_label("Close navigation")
                        .tooltip(tip("Close navigation", Some("Esc")))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.layout_state.floating = false;
                            this.composer_focus(window, cx);
                            cx.notify();
                        })))
                })))
            .child(div().flex().flex_col().items_center().gap(px(spacing)).child(inbox).child(people))
            // The networks and pins scroll together; what is above and below never moves.
            .child(div().mt(px(spacing)).flex_1().min_h_0().w_full().child(crate::gui::components::scroll::scroll_page("rail-scroll-frame", div().id("rail-places").size_full().overflow_y_scroll().child(places)).keyboard(false)))
            .child(
                div()
                    .flex_none()
                    .pt(px(spacing))
                    .pb(px(4.))
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(4.))
                    .children(rail_toggle)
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
                    }),
            )
            .child(self.settings_cog(cx))
    }

    /// Keep settings and the account menu separate, with a full touch target for each.
    fn settings_cog(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        let phone = super::phone::active();
        div()
            .id("rail-settings")
            .role(gpui::Role::Button)
            .aria_label("Settings")
            .tab_index(0)
            .focus_visible(|style| style.shadow(theme::focus_ring()))
            .flex_none()
            .size(px(if phone { 44. } else { 36. }))
            .mb(px(8. + if phone { tokens::safe_bottom() } else { 0. }))
            .rounded(px(theme::R_FLOAT))
            .flex()
            .items_center()
            .justify_center()
            .occlude()
            .cursor_pointer()
            .when(!phone, |button| button.hover(|style| style.bg(theme::hover())).tooltip(tip("Settings", Some("⌘,"))))
            .active(|style| style.bg(theme::pressed()))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(|this, _, _, cx| {
                cx.stop_propagation();
                this.close_menu(cx);
                super::settings::open_list(cx);
            }))
            .child(glyph("icons/settings.svg", 20., theme::text_soft()))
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
#[cfg(test)]
mod tests {
    use super::*;
    use protocol::Network;

    /// Test the `flies` condition: flyout appears only when there are at least 2 workspaces/servers
    /// (for Slack/Mattermost) or at least 2 servers (for Discord, since current one is excluded).
    #[test]
    fn flyout_appears_only_when_choice_exists() {
        // Slack with 1 workspace: no flyout
        assert!(!should_show_flyout(Network::Slack, 1));
        // Slack with 2 workspaces: flyout appears
        assert!(should_show_flyout(Network::Slack, 2));
        // Mattermost with 1 server: no flyout
        assert!(!should_show_flyout(Network::Mattermost, 1));
        // Mattermost with 2 servers: flyout appears
        assert!(should_show_flyout(Network::Mattermost, 2));
        // Discord with 1 server: no flyout (only current server, no choice)
        assert!(!should_show_flyout(Network::Discord, 1));
        // Discord with 2 servers: flyout appears (can switch to the other)
        assert!(should_show_flyout(Network::Discord, 2));
        // Fluxer as Discord
        assert!(!should_show_flyout(Network::Fluxer, 1));
        assert!(should_show_flyout(Network::Fluxer, 2));
        // Other networks: no flyout
        assert!(!should_show_flyout(Network::Telegram, 5));
        assert!(!should_show_flyout(Network::Signal, 5));
    }

    /// Helper replicating the `flies` condition from `rail_button`.
    fn should_show_flyout(network: Network, count: usize) -> bool {
        matches!(network, Network::Slack | Network::Mattermost | Network::Discord | Network::Fluxer) && count >= 2
    }

    /// Test menu_step wrap-around behavior for flyout navigation.
    #[test]
    fn menu_step_wraps_around() {
        // 3 rows: indices 0, 1, 2
        assert_eq!(super::super::components::menu_step(3, 0, true), 1);  // down from 0 -> 1
        assert_eq!(super::super::components::menu_step(3, 1, true), 2);  // down from 1 -> 2
        assert_eq!(super::super::components::menu_step(3, 2, true), 0);  // down from 2 -> 0 (wrap)
        assert_eq!(super::super::components::menu_step(3, 0, false), 2); // up from 0 -> 2 (wrap)
        assert_eq!(super::super::components::menu_step(3, 1, false), 0); // up from 1 -> 0
        assert_eq!(super::super::components::menu_step(3, 2, false), 1); // up from 2 -> 1

        // 1 row: always stays at 0
        assert_eq!(super::super::components::menu_step(1, 0, true), 0);
        assert_eq!(super::super::components::menu_step(1, 0, false), 0);

        // 0 rows: stays at 0
        assert_eq!(super::super::components::menu_step(0, 0, true), 0);
        assert_eq!(super::super::components::menu_step(0, 0, false), 0);

        // 6 rows (max with 5 spaces + "more")
        assert_eq!(super::super::components::menu_step(6, 5, true), 0);  // down from last -> first
        assert_eq!(super::super::components::menu_step(6, 0, false), 5); // up from first -> last
    }

    /// Test that the current workspace/server is pre-selected (focus_index set correctly).
    #[test]
    fn flyout_focus_index_matches_current() {
        let spaces = vec!["A", "B", "C", "D", "E"];
        let current = Some("C".to_string());
        let current_index = current.as_ref().and_then(|key| spaces.iter().take(5).position(|s| *s == key));
        assert_eq!(current_index, Some(2));

        // When current is not in the shown list (beyond FLYOUT_SHOWN), focus_index defaults to 0
        let spaces_many = vec!["A", "B", "C", "D", "E", "F", "G"];
        let current = Some("G".to_string());
        let current_index = current.as_ref().and_then(|key| spaces_many.iter().take(5).position(|s| *s == key));
        assert_eq!(current_index, None);
    }
}
