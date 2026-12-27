//! The pane on a Tiny server: one top bar across it, then the home or the channel on show. The People
//! drawer at its right is mounted by the window's layout, not here (`tiny_members_drawer`).

use super::{look, Modal, Page};
use crate::gui::chrome::{self, End};
use crate::gui::components::{glyph, icon_button, pane_title, tip, BadgeLook};
use crate::gui::layout::{drags_window, RAIL_WIDTH, TOP_BAR};
use crate::gui::network_home as parts;
use crate::gui::phone::tokens;
use crate::gui::state::Shell;
use crate::gui::theme::{self, Type};
use gpui::{div, prelude::*, px, Context, Div, MouseButton, Window};

/// Whether the inline 260 px directory column should be drawn inside `tiny_page`.
/// Never forced when the user explicitly hid the sidebar or when the pane is narrower than 580 px.
pub(in crate::gui) fn inline_directory_shown(beside: bool, phone: bool, sidebar_hidden: bool, width: f32) -> bool {
    !beside && !phone && !sidebar_hidden && width >= 580.
}

/// The channel list inside the pane, in a window too narrow for the sidebar.
const INLINE: f32 = 260.;

fn inline_column(head: Div, list: impl IntoElement) -> Div {
    div()
        .w(px(INLINE))
        .h_full()
        .flex_none()
        .rounded_l(px(theme::R_SHEET))
        .flex()
        .flex_col()
        .bg(theme::sidebar())
        .child(head)
        .child(div().flex_1().min_h_0().child(list))
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) enum PhoneTab {
    #[default]
    Channels,
    Messages,
    Home,
}

impl PhoneTab {
    fn back(self, in_room: bool) -> Option<Self> {
        match (in_room, self) {
            (true, tab) => Some(tab),
            (false, Self::Messages | Self::Home) => Some(Self::Channels),
            (false, Self::Channels) => None,
        }
    }
}

impl Shell {
    /// The rail and phone gestures both lead back to the channel list. Leaving a
    /// room's page only changes what's visible, never the call itself.
    pub(in crate::gui) fn tiny_phone_channels(&mut self, cx: &mut Context<Self>) {
        self.tiny_state.phone_tab = PhoneTab::Channels;
        self.tiny_clear_find(cx);
        if self.tiny_state.channel.is_some() {
            self.show_channel(None, cx);
        }
    }

    pub(in crate::gui) fn tiny_phone_server_back(&mut self, cx: &mut Context<Self>) -> bool {
        // What was found goes first, and leaves the tab it was asked on.
        if self.tiny_state.channel.is_none() && self.tiny_state.phone_tab != PhoneTab::Home && self.tiny_clear_find(cx) {
            return true;
        }
        let Some(tab) = self.tiny_state.phone_tab.back(self.tiny_state.channel.is_some()) else {
            return false;
        };
        self.tiny_state.phone_tab = tab;
        self.show_channel(None, cx);
        true
    }

    /// A phone has only one column next to the network rail. Keep the server
    /// menu and People available on every tab, and mount only the selected body.
    fn tiny_phone_server(&self, page: &Page, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let tab = self.tiny_state.phone_tab;
        let header = div()
            .h(px(tokens::NAV))
            .flex_none()
            .pl(px(tokens::GUTTER))
            .pr(px(4.))
            .flex()
            .items_center()
            .when(self.phone_state.rail_hidden, |bar| bar.pl(px(2.)).gap(px(4.)).child(self.phone_rail_button(cx)))
            .child(self.tiny_header(cx))
            .child(self.tiny_phone_compose(cx))
            .child(look::icon_button("tiny-members-toggle", "icons/users.svg", "Show people", false).on_click(cx.listener(|this, _, window, cx| this.tiny_toggle_drawer(Some(window), cx))));
        let mut tabs = parts::tabs("tiny-phone-tabs").mx(px(tokens::GUTTER - parts::TAB_PAD));
        for (target, id, label) in [
            (PhoneTab::Channels, "tiny-tab-channels", "Channels"),
            (PhoneTab::Messages, "tiny-tab-messages", "Messages"),
            (PhoneTab::Home, "tiny-tab-home", "Home"),
        ] {
            let waits = if target == PhoneTab::Messages { super::messages::waiting(&self.tiny_chats()) } else { BadgeLook::None };
            let mut said = label.to_owned();
            if waits != BadgeLook::None {
                said.push_str(", unread");
            }
            if target == tab {
                said.push_str(", selected");
            }
            let count = match waits {
                BadgeLook::Count(count) => Some(div().font_weight(theme::REGULAR).child(count.to_string())),
                waits => look::badge(waits),
            };
            tabs = tabs.child(parts::tab(id, label, target == tab).aria_label(said).children(count).on_click(cx.listener(move |this, _, _, cx| {
                this.tiny_state.phone_tab = target;
                this.tiny_clear_find(cx);
                cx.notify();
            })));
        }
        let found = (tab != PhoneTab::Home).then(|| self.tiny_phone_found(page, cx)).flatten();
        let body = match (found, tab) {
            (Some(found), _) => found,
            (None, PhoneTab::Channels) => self.tiny_directory(cx),
            (None, PhoneTab::Messages) => self.tiny_phone_messages(page, cx),
            (None, PhoneTab::Home) => self.tiny_home(page, 0., cx),
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(header)
            .child(tabs)
            .when(tab != PhoneTab::Home, |column| column.child(self.tiny_phone_find(window, cx)))
            .children(super::settings::passkeys::migration_banner(self, page, cx))
            .child(div().flex_1().min_h_0().child(body))
    }

    /// `beside`: the sidebar is in the row with the pane. Without it (a narrow window), the
    /// channel list is drawn at the pane's left when there is room and the sidebar wasn't hidden.
    pub(in crate::gui) fn tiny_page(&self, beside: bool, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let Some(page) = self.tiny_page_facts() else {
            let strip = div()
                .size_full()
                .flex()
                .flex_col()
                .child(
                    drags_window(div())
                        .h(px(TOP_BAR))
                        .flex_none()
                        .overflow_hidden()
                        .pl(px(theme::PANE_PAD))
                        .pr(px(chrome::end_pad(End::Conversation, 12.)))
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .when(!crate::gui::phone::active(), |bar| bar.child(self.strip_controls(window, cx)))
                        .child(pane_title(self.tiny_cached_name())),
                );
            if let Some(rows) = self.tiny_cached_rows(beside, cx) {
                return strip.child(div().flex_1().min_h_0().child(rows));
            }
            let Some(detail) = self.tiny_state.error.clone() else {
                return strip.child(self.tiny_loading_pane(beside));
            };
            return strip.child(
                div()
                    .px(px(theme::PANE_PAD))
                    .pt(px(8.))
                    .whitespace_normal()
                    .map(|line| line.type_small().text_color(theme::danger()))
                    .child(detail),
            );
        };
        let phone = crate::gui::phone::active();
        let room = self.tiny_state.channel.as_ref().and_then(|id| page.community.rooms.iter().find(|room| room.id == *id));
        if phone && room.is_none() {
            return self.tiny_phone_server(&page, window, cx);
        }
        let width = f32::from(window.viewport_size().width) - RAIL_WIDTH - if beside { self.layout_state.sidebar_width } else { 0. };
        let inline_directory = inline_directory_shown(beside, phone, self.layout_state.sidebar_hidden, width);
        let end_pad = chrome::end_pad(End::Conversation, 12.);
        let header_usable = (width - end_pad).max(0.);

        let people = self.tiny_drawer_visible(window);
        let Some(room) = room else {
            // The home's name is over the page itself, not on a strip of the window.
            let drawer = if people { super::members::MEMBERS_WIDTH } else { 0. };
            let pane = width - drawer - if inline_directory { INLINE } else { 0. } - theme::SHEET_GAP;
            let home = div()
                .flex_1()
                .min_w_0()
                .h_full()
                .flex()
                .flex_col()
                // A narrow window has no sheet under the pane.
                .when(!beside, |home| home.rounded_l(px(theme::R_SHEET)).bg(theme::pane()))
                .child(self.tiny_home_head(&page, pane, people, window, cx))
                .children(super::settings::passkeys::migration_banner(self, &page, cx))
                .child(div().flex_1().min_h_0().child(self.tiny_home(&page, pane, cx)));
            let directory = inline_directory.then(|| inline_column(div().flex_none().p(px(8.)).pl(px(16.)).flex().child(self.tiny_header(cx)), self.tiny_directory(cx)));
            return div().size_full().flex().children(directory).child(home);
        };
        let title = {
            // The sidebar beside the pane already names the server, so the crumb to it is a
            // small icon; only a pane without its sidebar spells the name out.
            let home = if phone {
                icon_button("tiny-crumb-home", "icons/chevron-left.svg", false).size(px(tokens::TOUCH)).aria_label("Back to server")
            } else if beside {
                icon_button("tiny-crumb-home", "icons/server.svg", false).size(px(28.)).tooltip(tip(format!("Back to {} home", page.name), None))
            } else {
                div()
                    .id("tiny-crumb-home")
                    .flex_initial()
                    .min_w(px(48.))
                    .h(px(28.))
                    .px(px(6.))
                    .ml(px(-6.))
                    .rounded(px(theme::R_CONTROL))
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .cursor_pointer()
                    .hover(|style| style.bg(theme::hover()))
                    .tooltip(tip("Server home", None))
                    .child(div().min_w_0().max_w(px(160.)).truncate().type_ui().text_color(theme::text_soft()).child(page.name.clone()))
            };
            let room_security = self
                .tiny_call()
                .filter(|call| call.conversation.id == room.id && call.state == protocol::CallState::Joined)
                .and_then(|call| self.call_security_in(&call, crate::gui::call::security::Place::TopBar, Some(window), cx));
            div()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .flex()
                .items_center()
                .gap(px(8.))
                .child(
                    home.on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if phone {
                                this.tiny_phone_server_back(cx);
                            } else {
                                this.tiny_pick_channel(None, cx);
                            }
                        })),
                )
                .when(!phone, |row| row
                    .child(div().flex_none().child(glyph("icons/chevron-right.svg", 14., theme::text_faint())))
                    .child(div().flex_none().child(glyph("icons/volume-2.svg", 18., if page.mine == Some(room.id.as_str()) { theme::positive() } else { theme::text_soft() }))))
                .child(div().flex_initial().min_w(px(if phone { 0. } else { 64. })).max_w(px(240.)).truncate().type_title().text_color(theme::text()).child(room.name.clone()))
                .when(header_usable >= 560., |row| row.child(self.tiny_channel_facts(&page, room, cx)))
                .children(room_security)
        };
        let toggle = icon_button("tiny-members-toggle", "icons/users.svg", people)
            .when(phone, |button| button.size(px(tokens::TOUCH)).aria_label("Show people"))
            .tooltip(tip(if people { "Hide people" } else { "Show people" }, None))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(|this, _, window, cx| this.tiny_toggle_drawer(Some(window), cx)));
        let invite = page.may.invite.then(|| {
            icon_button("tiny-invite", "icons/user-plus.svg", false)
                .when(phone, |button| button.size(px(tokens::TOUCH)).aria_label("Invite people"))
                .tooltip(tip("Invite people", None))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(|this, _, window, cx| this.tiny_open_modal(Modal::Invite, window, cx)))
        });
        let copy_link = {
            let link = protocol::room_link(&page.community.origin, &room.id)
                .unwrap_or_else(|| format!("tinyclient://room?server={}&id={}", protocol::join_host(&page.community.origin), room.id));
            icon_button("tiny-copy-channel-link", "icons/link.svg", false)
                .when(phone, |button| button.size(px(tokens::TOUCH)).aria_label("Copy channel link"))
                .tooltip(tip("Copy channel link", None))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |this, _, _, cx| this.tiny_copy(link.clone(), "Channel link copied", cx)))
        };
        // The window's own buttons sit over this strip's right end: a hairline keeps Members off them.
        let window_buttons = end_pad > 12.;
        let bar = drags_window(div())
            .h(px(TOP_BAR))
            .flex_none()
            .overflow_hidden()
            .pl(px(theme::PANE_PAD))
            .pr(px(end_pad))
            .when(phone, |bar| bar.px(px(4.)).h(px(tokens::NAV)))
            .border_b_1()
            .border_color(theme::hairline())
            .flex()
            .items_center()
            .gap(px(8.))
            // A phone has no sidebar to hide and goes back with its own gesture.
            .when(!phone, |bar| bar.child(self.strip_controls(window, cx)))
            .child(title)
            .child(div().flex_none().flex().items_center().gap(px(4.)).child(copy_link).children(invite).child(toggle))
            .when(window_buttons, |bar| bar.child(div().flex_none().w(px(1.)).h(px(16.)).bg(theme::hairline())));
        let room_popover = self.tiny_call().filter(|call| call.conversation.id == room.id).and_then(|call| self.call_view_popover_layer(&call, window, cx));
        let main = self.tiny_channel(&page, room, cx);
        let passkey_banner = super::settings::passkeys::migration_banner(self, &page, cx);
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(bar)
            .children(passkey_banner)
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .when(inline_directory, |row| row.child(inline_column(div(), self.tiny_directory(cx))))
                    .child(div().flex_1().min_w_0().h_full().child(main)),
            )
            .children(room_popover)
    }
}

#[cfg(test)]
mod tests {
    use super::PhoneTab;

    #[test]
    fn phone_servers_start_in_channels_and_return_from_rooms_to_their_source() {
        let start = PhoneTab::default();
        assert_eq!(start, PhoneTab::Channels);
        assert_eq!(start.back(false), None);
        assert_eq!(start.back(true), Some(PhoneTab::Channels));
        assert_eq!(PhoneTab::Home.back(true), Some(PhoneTab::Home));
        assert_eq!(PhoneTab::Home.back(false), Some(PhoneTab::Channels));
        assert_eq!(PhoneTab::Messages.back(true), Some(PhoneTab::Messages));
        assert_eq!(PhoneTab::Messages.back(false), Some(PhoneTab::Channels));
    }
}
