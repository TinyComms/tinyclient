//! The menus: the server header's, a channel's, a category's, and the person menu, which opens
//! wherever a person is drawn (a seat in the column, a tile, the member list, the home). The
//! person menu's name opens their profile. Then what is mine to choose (their volume for me,
//! 0 to 200 %, and Mute or Unmute for me), then moderation, then membership. A toggle names the
//! action the click will take. What this account may not do to them is absent (`model`).

use super::model::{self, PersonMenu};
use super::{Modal, Page, Sub};
use crate::gui::components::{
    menu, menu_item, menu_item_check, menu_item_danger, menu_item_more, menu_label, menu_separator, Avatar,
};
use crate::gui::state::Shell;
use crate::gui::theme::{self, Type};
use gpui::{canvas, div, prelude::*, px, Context, Div, MouseButton, SharedString, Stateful};
use protocol::Network;

const SLIDER: f32 = 132.;

/// Keeps a submenu's anchor up to date: the bounds of the item that opens it.
fn anchored(item: Stateful<Div>, anchor: std::rc::Rc<std::cell::Cell<Option<gpui::Bounds<gpui::Pixels>>>>) -> Stateful<Div> {
    item.relative().child(canvas(move |bounds, _, _| anchor.set(Some(bounds)), |_, _, _, _| {}).absolute().top_0().left_0().size_full())
}

impl Shell {
    /// An item that closes any submenu when the pointer reaches it.
    fn plain(&self, item: Stateful<Div>, cx: &mut Context<Self>) -> Stateful<Div> {
        item.on_hover(cx.listener(|this, over: &bool, _, cx| {
            if *over && this.tiny_state.sub.is_some() {
                this.tiny_state.sub = None;
                cx.notify();
            }
        }))
    }

    fn more(&self, id: &'static str, icon: &'static str, label: &'static str, sub: Sub, cx: &mut Context<Self>) -> Stateful<Div> {
        let open = self.tiny_state.sub == Some(sub);
        let item = menu_item_more(id, Some(icon), label, open).on_hover(cx.listener(move |this, over: &bool, _, cx| {
            if *over && this.tiny_state.sub != Some(sub) {
                this.tiny_state.sub = Some(sub);
                cx.notify();
            }
        }));
        let item = item.on_click(cx.listener(move |this, _, _, cx| {
            this.tiny_state.sub = Some(sub);
            cx.notify();
        }));
        if open {
            anchored(item, self.tiny_state.sub_anchor.clone())
        } else {
            item
        }
    }

    pub(super) fn tiny_header_menu(&self, page: &Page, cx: &mut Context<Self>) -> Div {
        let may = page.may;
        let mut items = menu().w(px(240.));
        if may.invite {
            items = items.child(self.plain(menu_item("tiny-menu-invite", Some("icons/user-plus.svg"), "Invite people", None), cx).on_click(cx.listener(|this, _, window, cx| this.tiny_open_modal(Modal::Invite, window, cx))));
        }
        items = items
            .child(
                self.plain(menu_item("tiny-menu-account", Some("icons/user.svg"), "My account & profile", None), cx)
                    .on_click(cx.listener(|this, _, window, cx| this.tiny_open_settings(super::settings::Page::SignIn, None, window, cx))),
            )
            .child(
                self.plain(menu_item("tiny-menu-settings", Some("icons/settings.svg"), "Server settings", None), cx)
                    .on_click(cx.listener(|this, _, window, cx| this.tiny_open_settings(super::settings::Page::Overview, None, window, cx))),
            );
        if may.make_room || may.categories {
            items = items.child(menu_separator());
        }
        if may.make_room {
            items = items.child(self.plain(menu_item("tiny-menu-channel", Some("icons/plus.svg"), "Create channel", None), cx).on_click(cx.listener(|this, _, window, cx| this.tiny_open_modal(Modal::NewChannel { category: None, kind: super::NewChannelKind::Text, e2ee: false }, window, cx))));
        }
        if may.categories {
            items = items.child(self.plain(menu_item("tiny-menu-category", Some("icons/folder-plus.svg"), "Create category", None), cx).on_click(cx.listener(|this, _, window, cx| this.tiny_open_modal(Modal::NewCategory, window, cx))));
        }
        let origin = page.community.origin.clone();
        items = items.child(menu_separator()).child(self.plain(menu_item("tiny-menu-copy", Some("icons/link.svg"), "Copy server address", None), cx).on_click(cx.listener(move |this, _, _, cx| {
            this.tiny_close_float(cx);
            this.tiny_copy(origin.clone(), "Server address copied", cx);
        })));
        // Other servers this window is signed in to, and joining another.
        let snapshot = self.snapshot.as_ref();
        let others: Vec<_> = snapshot.map(|snapshot| snapshot.accounts.iter().filter(|account| account.key.network == Network::Tiny).cloned().collect()).unwrap_or_default();
        if others.len() > 1 {
            items = items.child(menu_separator()).child(menu_label("Servers"));
            for (ix, account) in others.into_iter().enumerate() {
                let on = account.key == *page.account;
                let key = account.key.clone();
                let name = if account.name.is_empty() { protocol::join_host(&account.key.account) } else { account.name.clone() };
                items = items.child(self.plain(menu_item_check(("tiny-menu-server", ix), on, name, None), cx).on_click(cx.listener(move |this, _, _, cx| {
                    this.tiny_close_float(cx);
                    this.switch_tiny_server(key.clone(), cx);
                })));
            }
        }
        items
            .child(menu_separator())
            .child(self.plain(menu_item("tiny-menu-join", Some("icons/log-in.svg"), "Join another server", None), cx).on_click(cx.listener(|this, _, _, cx| {
                this.tiny_close_float(cx);
                this.sign_in(Network::Tiny, cx);
            })))
            .child(self.plain(menu_item_danger("tiny-menu-sign-out", Some("icons/log-out.svg"), "Sign out of this server…"), cx).on_click(cx.listener(|this, _, window, cx| this.tiny_open_modal(Modal::SignOut { erase: false }, window, cx))))
            .child(self.plain(menu_item_danger("tiny-menu-delete-account", Some("icons/trash-2.svg"), "Delete my account on this server…"), cx).on_click(cx.listener(|this, _, window, cx| this.tiny_open_modal(Modal::DeleteAccount, window, cx))))
    }

    pub(super) fn tiny_person_menu(&self, page: &Page, user_id: &str, cx: &mut Context<Self>) -> Div {
        let Some(member) = page.community.member(user_id) else {
            return menu();
        };
        let facts: PersonMenu = model::person_menu(page.community, user_id);
        let name = model::name_of(member);
        let color = model::color_of(page.community, member)
            .map(|c| theme::role_color_on(c, theme::overlay(), 4.5))
            .unwrap_or(theme::text());
        let open_name = user_id.to_owned();
        let role_line = if facts.me {
            "You".to_owned()
        } else {
            model::roles_of(page.community, member).first().map(|role| role.name.clone()).unwrap_or_else(|| model::role_word(&member.role).to_owned())
        };
        let mut items = menu().w(px(260.)).child(
            div()
                .h(px(44.))
                .px(px(8.))
                .flex()
                .items_center()
                .gap(px(10.))
                .child(Avatar::new(&page.key(user_id), &name, 28.).image_at(page.picture(user_id)).build())
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .id("tiny-person-name")
                                .min_w_0()
                                .truncate()
                                .cursor_pointer()
                                .type_ui()
                                .font_weight(theme::SEMIBOLD)
                                .text_color(color)
                                .tooltip(crate::gui::components::tip("Profile", None))
                                .hover(|style| style.underline())
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .on_click(cx.listener(move |this, _, window, cx| this.tiny_open_modal(Modal::Profile(open_name.clone()), window, cx)))
                                .child(name.clone()),
                        )
                        .child(div().min_w_0().truncate().type_small().text_color(theme::text_faint()).child(role_line)),
                ),
        );
        items = items.child(menu_separator());
        if facts.me {
            items = items
                .child(self.plain(menu_item("tiny-person-account", Some("icons/user.svg"), "My account & profile", None), cx).on_click(cx.listener(|this, _, window, cx| {
                    this.tiny_open_settings(super::settings::Page::SignIn, None, window, cx);
                })))
                .child(self.plain(menu_item("tiny-person-picture", Some("icons/upload.svg"), "Change picture", None), cx).on_click(cx.listener(|this, _, _, cx| {
                    this.tiny_close_float(cx);
                    this.tiny_pick_avatar(cx);
                })));
            if member.avatar.is_some() {
                items = items.child(self.plain(menu_item("tiny-person-picture-remove", Some("icons/trash-2.svg"), "Remove picture", None), cx).on_click(cx.listener(|this, _, _, cx| {
                    this.tiny_close_float(cx);
                    this.tiny_send_avatar(None, cx);
                })));
            }
        } else {
            let message_id = user_id.to_owned();
            items = items.child(self.plain(menu_item("tiny-person-message", Some("icons/message-square.svg"), "Message", None), cx).on_click(cx.listener(move |this, _, _, cx| this.tiny_message(message_id.clone(), cx))));
            if facts.call && !model::in_call_with(self.tiny_call().as_ref(), &page.account, user_id) {
                let call_id = user_id.to_owned();
                items = items.child(
                    self.plain(menu_item("tiny-person-call", Some("icons/phone.svg"), "Call", None), cx)
                        .on_click(cx.listener(move |this, _, _, cx| this.tiny_call_person(call_id.clone(), cx))),
                );
            }
            if !member.role.eq_ignore_ascii_case("bot") && page.community.has(protocol::TINY_FEATURE_BLOCKS) {
                let person_key = page.key(user_id);
                let blocked = self
                    .people_state
                    .hub()
                    .person(&person_key)
                    .is_some_and(|p| p.relation == protocol::Relation::Blocked);
                let target = protocol::Person::new(person_key, name.clone());
                if blocked {
                    items = items.child(
                        self.plain(menu_item("tiny-person-unblock", Some("icons/circle-alert.svg"), "Unblock", None), cx)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.tiny_close_float(cx);
                                this.relate(&target, protocol::RelateAction::Unblock, cx);
                            })),
                    );
                } else {
                    items = items.child(
                        self.plain(menu_item_danger("tiny-person-block", Some("icons/circle-alert.svg"), "Block…"), cx)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.tiny_close_float(cx);
                                this.confirm_block(target.key.clone(), cx);
                            })),
                    );
                }
            }
        }
        if facts.local {
            items = items
                .child(menu_separator())
                .child(menu_label("For you"))
                .child(self.call_volume_controls(page.account.clone(), user_id, cx));
        }
        if facts.moderates() {
            items = items.child(menu_separator()).child(menu_label("Moderation"));
            if let Some(on) = facts.server_mute {
                let id = user_id.to_owned();
                let words = model::server_mute_words(on);
                items = items.child(self.plain(menu_item("tiny-person-server-mute", Some(words.icon), words.label, None), cx).on_click(cx.listener(move |this, _, _, cx| this.tiny_moderate(id.clone(), Some(!on), None, cx))));
            }
            if let Some(on) = facts.server_deafen {
                let id = user_id.to_owned();
                let words = model::server_deafen_words(on);
                items = items.child(self.plain(menu_item("tiny-person-server-deafen", Some(words.icon), words.label, None), cx).on_click(cx.listener(move |this, _, _, cx| this.tiny_moderate(id.clone(), None, Some(!on), cx))));
            }
            if !facts.move_to.is_empty() {
                items = items.child(self.more("tiny-person-move", "icons/arrow-right-left.svg", "Move to", Sub::Move, cx));
            }
            if facts.disconnect {
                if let Some(share_room) = page
                    .community
                    .rooms
                    .iter()
                    .find(|room| room.participants.iter().any(|seat| seat.user_id == user_id && seat.sharing))
                    .map(|room| room.id.clone())
                {
                    let account = page.account.clone();
                    items = items.child(self.plain(menu_item("tiny-person-end-share", Some("icons/monitor-off.svg"), "End screen share", None), cx).on_click(cx.listener(move |this, _, _, cx| {
                        this.tiny_close_float(cx);
                        let req = protocol::Request::TinyShareEnd { account: account.clone(), room_id: share_room.clone() };
                        this.off_thread(cx, move || crate::client::ask(&req), |this, _, cx| {
                            this.reload_all(cx);
                            cx.notify();
                        });
                    })));
                }
                let id = user_id.to_owned();
                items = items.child(self.plain(menu_item("tiny-person-disconnect", Some("icons/phone-off.svg"), "Disconnect from call", None), cx).on_click(cx.listener(move |this, _, _, cx| {
                    this.tiny_close_float(cx);
                    this.tiny_disconnect(id.clone(), cx);
                })));
            }
            if facts.timeout {
                if facts.timed_out {
                    let id = user_id.to_owned();
                    items = items.child(self.plain(menu_item("tiny-person-timeout-end", Some("icons/x.svg"), "Remove timeout", None), cx).on_click(cx.listener(move |this, _, _, cx| {
                        this.tiny_close_float(cx);
                        this.tiny_timeout(id.clone(), None, cx);
                    })));
                }
                items = items.child(self.more("tiny-person-timeout", "icons/timer.svg", "Timeout", Sub::Timeout, cx));
            }
        }
        if facts.manages() {
            items = items.child(menu_separator());
            if !facts.roles.is_empty() || !facts.legacy_roles.is_empty() {
                items = items.child(self.more("tiny-person-roles", "icons/shield.svg", "Roles", Sub::Roles, cx));
            }
            if facts.kick {
                let id = user_id.to_owned();
                items = items.child(self.plain(menu_item_danger("tiny-person-kick", Some("icons/user-x.svg"), "Kick…"), cx).on_click(cx.listener(move |this, _, window, cx| this.tiny_open_modal(Modal::Kick(id.clone()), window, cx))));
            }
            if facts.ban {
                let id = user_id.to_owned();
                items = items.child(self.plain(menu_item_danger("tiny-person-ban", Some("icons/ban.svg"), "Ban…"), cx).on_click(cx.listener(move |this, _, window, cx| this.tiny_open_modal(Modal::Ban(id.clone()), window, cx))));
            }
        }
        if !facts.me && page.community.has(protocol::TINY_FEATURE_ABUSE_REPORTS) {
            let account = page.account.clone();
            let id = user_id.to_owned();
            let label = name.clone();
            items = items.child(menu_separator()).child(
                self.plain(menu_item_danger("tiny-person-report", Some("icons/triangle-alert.svg"), "Report…"), cx)
                    .on_click(cx.listener(move |this, _, window, cx| this.tiny_open_report(account.clone(), "member", id.clone(), label.clone(), None, window, cx))),
            );
        }
        let copy = user_id.to_owned();
        let copy_name = (name != "Someone").then(|| name.clone());
        items = items.child(menu_separator());
        if let Some(copy_name) = copy_name {
            items = items.child(self.plain(menu_item("tiny-person-copy-name", Some("icons/copy.svg"), "Copy name", None), cx).on_click(cx.listener(move |this, _, _, cx| {
                this.tiny_close_float(cx);
                this.tiny_copy(copy_name.clone(), "Name copied", cx);
            })));
        }
        items.child(self.plain(menu_item("tiny-person-copy", Some("icons/copy.svg"), "Copy user ID", None), cx).on_click(cx.listener(move |this, _, _, cx| {
            this.tiny_close_float(cx);
            this.tiny_copy(copy.clone(), "User ID copied", cx);
        })))
    }

    /// The submenu beside the person menu's item.
    pub(super) fn tiny_person_sub(&self, page: &Page, user_id: &str, sub: Sub, cx: &mut Context<Self>) -> Div {
        let facts = model::person_menu(page.community, user_id);
        let mut items = menu().min_w(px(200.));
        match sub {
            Sub::Move => {
                for (ix, (room_id, name)) in facts.move_to.iter().enumerate() {
                    let (user, room) = (user_id.to_owned(), room_id.clone());
                    let count = page.community.rooms.iter().find(|r| r.id == *room_id).map(model::occupancy).unwrap_or_default();
                    items = items.child(
                        menu_item(("tiny-move", ix), Some("icons/volume-2.svg"), name.clone(), None)
                            .child(div().type_small().text_color(theme::text_faint()).child(count))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.tiny_close_float(cx);
                                this.tiny_move(user.clone(), room.clone(), cx);
                            })),
                    );
                }
            }
            Sub::Timeout => {
                if facts.timed_out {
                    let user = user_id.to_owned();
                    items = items.child(menu_item("tiny-timeout-end-sub", Some("icons/x.svg"), "Remove timeout", None).on_click(cx.listener(move |this, _, _, cx| {
                        this.tiny_close_float(cx);
                        this.tiny_timeout(user.clone(), None, cx);
                    }))).child(menu_separator());
                }
                for (ix, (words, secs)) in model::TIMEOUTS.iter().enumerate() {
                    let (user, secs) = (user_id.to_owned(), *secs);
                    items = items.child(menu_item(("tiny-timeout", ix), Some("icons/timer.svg"), *words, None).on_click(cx.listener(move |this, _, _, cx| {
                        this.tiny_close_float(cx);
                        this.tiny_timeout(user.clone(), Some(secs), cx);
                    })));
                }
            }
            Sub::Roles => {
                for (ix, role) in facts.roles.iter().enumerate() {
                    let (user, role_id) = (user_id.to_owned(), role.id.clone());
                    let dot = role.color.map(gpui::rgb).unwrap_or(theme::text_faint());
                    items = items.child(
                        menu_item_check(("tiny-role", ix), role.on, role.name.clone(), None)
                            .child(div().size(px(10.)).rounded_full().bg(dot))
                            .on_click(cx.listener(move |this, _, _, cx| this.tiny_toggle_role(user.clone(), role_id.clone(), cx))),
                    );
                }
                for (ix, (role, on)) in facts.legacy_roles.iter().enumerate() {
                    let (user, role, on) = (user_id.to_owned(), *role, *on);
                    items = items.child(menu_item_check(("tiny-legacy-role", ix), on, model::role_word(role), None).on_click(cx.listener(move |this, _, _, cx| {
                        if !on {
                            this.tiny_close_float(cx);
                            this.tiny_legacy_role(user.clone(), role, cx);
                        }
                    })));
                }
            }
        }
        items
    }

    pub(super) fn tiny_channel_menu(&self, page: &Page, room_id: &str, cx: &mut Context<Self>) -> Div {
        let Some(room) = page.community.rooms.iter().find(|room| room.id == room_id) else {
            return menu();
        };
        let may = page.may;
        let mine = page.mine == Some(room_id);
        let mut items = menu().w(px(220.)).child(menu_label(room.name.clone()));
        if mine {
            items = items.child(self.plain(menu_item("tiny-channel-leave", Some("icons/phone-off.svg"), "Leave call", None), cx).on_click(cx.listener(|this, _, _, cx| {
                this.tiny_close_float(cx);
                this.tiny_leave(cx);
            })));
        } else if page.community.allowed("community.calls.join") {
            let id = room.id.clone();
            items = items.child(self.plain(menu_item("tiny-channel-join", Some("icons/volume-2.svg"), "Join", None), cx).on_click(cx.listener(move |this, _, _, cx| {
                this.tiny_close_float(cx);
                this.tiny_join(id.clone(), cx);
            })));
        }
        let modern = page.community.has(protocol::TINY_FEATURE_CATEGORIES);
        if may.edit_room {
            let id = room.id.clone();
            items = if modern {
                items.child(self.plain(menu_item("tiny-channel-edit", Some("icons/pencil.svg"), "Edit channel", None), cx).on_click(cx.listener(move |this, _, window, cx| {
                    this.tiny_open_settings(super::settings::Page::Channels, Some(id.clone()), window, cx);
                })))
            } else {
                items.child(self.plain(menu_item("tiny-channel-rename", Some("icons/pencil.svg"), "Rename channel…", None), cx).on_click(cx.listener(move |this, _, window, cx| this.tiny_open_modal(Modal::RenameRoom(id.clone()), window, cx))))
            };
        }
        let link = protocol::room_link(&page.community.origin, &room.id)
            .unwrap_or_else(|| format!("tinyclient://room?server={}&id={}", protocol::join_host(&page.community.origin), room.id));
        items = items.child(self.plain(menu_item("tiny-channel-copy", Some("icons/link.svg"), "Copy channel link", None), cx).on_click(cx.listener(move |this, _, _, cx| {
            this.tiny_close_float(cx);
            this.tiny_copy(link.clone(), "Channel link copied", cx);
        })));
        if page.community.has(protocol::TINY_FEATURE_ABUSE_REPORTS) {
            let account = page.account.clone();
            let id = room.id.clone();
            let label = room.name.clone();
            items = items.child(menu_separator()).child(
                self.plain(menu_item_danger("tiny-channel-report", Some("icons/triangle-alert.svg"), "Report…"), cx)
                    .on_click(cx.listener(move |this, _, window, cx| this.tiny_open_report(account.clone(), "channel", id.clone(), label.clone(), None, window, cx))),
            );
        }
        if may.delete_room {
            let id = room.id.clone();
            items = items.child(menu_separator()).child(self.plain(menu_item_danger("tiny-channel-delete", Some("icons/trash-2.svg"), "Delete channel…"), cx).on_click(cx.listener(move |this, _, window, cx| this.tiny_open_modal(Modal::DeleteRoom(id.clone()), window, cx))));
        }
        items
    }

    pub(super) fn tiny_text_channel_menu(&self, page: &Page, channel_id: &str, cx: &mut Context<Self>) -> Option<Div> {
        let (name, _) = self.tiny_text_channel_info(channel_id);
        let title = if name.is_empty() { channel_id.to_owned() } else { format!("#{name}") };
        let can_manage = self.tiny_text_channel_can_manage(page, channel_id);
        let unread_key = self
            .tiny_chats()
            .into_iter()
            .find(|chat| chat.key.id == channel_id && chat.unread > 0)
            .map(|chat| chat.key.clone());
        if !can_manage && unread_key.is_none() {
            return None;
        }
        let mut items = menu().w(px(220.)).child(menu_label(title));
        if let Some(key) = unread_key {
            items = items.child(
                self.plain(menu_item("tiny-text-channel-read", Some("icons/check.svg"), "Mark as read", None), cx)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.tiny_close_float(cx);
                        this.mark_conversation_read(key.clone(), cx);
                    })),
            );
            if can_manage {
                items = items.child(menu_separator());
            }
        }
        if can_manage {
            let edit_id = channel_id.to_owned();
            let delete_id = channel_id.to_owned();
            let modern = page.community.has(protocol::TINY_FEATURE_ROLES) || page.community.has(protocol::TINY_FEATURE_CATEGORIES);
            items = items
                .child(
                    self.plain(menu_item("tiny-text-channel-edit", Some("icons/pencil.svg"), "Edit channel…", None), cx)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            if modern {
                                this.tiny_open_settings(super::settings::Page::Channels, Some(edit_id.clone()), window, cx);
                            } else {
                                this.tiny_open_modal(Modal::EditChannel(edit_id.clone()), window, cx);
                            }
                        })),
                )
                .child(menu_separator())
                .child(
                    self.plain(menu_item_danger("tiny-text-channel-delete", Some("icons/trash-2.svg"), "Delete channel…"), cx)
                        .on_click(cx.listener(move |this, _, window, cx| this.tiny_open_modal(Modal::DeleteChannel(delete_id.clone()), window, cx))),
                );
        }
        Some(items)
    }

    pub(super) fn tiny_category_menu(&self, page: &Page, key: &str, cx: &mut Context<Self>) -> Div {
        let may = page.may;
        let category = page.community.categories.iter().find(|category| category.id == key);
        let title: SharedString = category.map(|category| category.name.clone()).unwrap_or_else(|| "Voice channels".to_owned()).into();
        let folded = self.tiny_state.folded.contains(key);
        let fold = key.to_owned();
        let mut items = menu().w(px(220.)).child(menu_label(title)).child(
            self.plain(menu_item("tiny-category-fold", Some(if folded { "icons/chevron-down.svg" } else { "icons/chevron-right.svg" }), if folded { "Expand" } else { "Collapse" }, None), cx).on_click(cx.listener(move |this, _, _, cx| {
                this.tiny_close_float(cx);
                this.tiny_fold(fold.clone(), cx);
            })),
        );
        if may.make_room {
            let id = category.map(|category| category.id.clone());
            items = items.child(self.plain(menu_item("tiny-category-channel", Some("icons/plus.svg"), "Create channel", None), cx).on_click(cx.listener(move |this, _, window, cx| this.tiny_open_modal(Modal::NewChannel { category: id.clone(), kind: super::NewChannelKind::Text, e2ee: false }, window, cx))));
        }
        if let (Some(category), true) = (category, may.categories) {
            items = items.child(self.plain(menu_item("tiny-category-edit", Some("icons/pencil.svg"), "Edit categories", None), cx).on_click(cx.listener(|this, _, window, cx| this.tiny_open_settings(super::settings::Page::Channels, None, window, cx))));
            let id = category.id.clone();
            items = items.child(menu_separator()).child(self.plain(menu_item_danger("tiny-category-delete", Some("icons/trash-2.svg"), "Delete category…"), cx).on_click(cx.listener(move |this, _, window, cx| this.tiny_open_modal(Modal::DeleteCategory(id.clone()), window, cx))));
        }
        items
    }
}
