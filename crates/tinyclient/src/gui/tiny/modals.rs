//! The modals: inviting people (and the code that comes of it, shown once), kicking and banning
//! with a reason, deleting a channel or a category, naming a channel or a category, someone's
//! profile, and signing out of the server; and Server Settings' confirmations: deleting a role,
//! kicking several people, unbanning, revoking invites, handing over the server and signing out
//! everywhere. The most dangerous ask for the server's name to be typed. Each is the system's modal (`components::modal`):
//! a title, what it does in words, Cancel and the action last. And setup's passkey links for
//! members, shown once; Sign-in's removal of one of your passkeys, and your new recovery codes,
//! shown once.

use super::{model, Modal, NewChannelKind, Page};
use crate::gui::components::{button, button_disabled, field, glyph, modal, ButtonKind};
use crate::gui::input::TextInput;
use crate::gui::state::Shell;
use crate::gui::theme::{self, Type};
use gpui::{div, prelude::*, px, AnyElement, Context, Div, Entity, Focusable, SharedString, Window};

/// A control's height: `desktop`, or a thumb's on a phone.
fn tall(desktop: f32) -> gpui::Pixels {
    px(if crate::gui::phone::active() { crate::gui::phone::tokens::TOUCH } else { desktop })
}

fn segmented() -> Div {
    crate::gui::components::segmented().when(crate::gui::phone::active(), |track| track.h(px(crate::gui::phone::tokens::TOUCH + 4.)))
}

fn segment(id: impl Into<gpui::ElementId>, label: impl Into<SharedString>, selected: bool) -> gpui::Stateful<Div> {
    crate::gui::components::segment(id, label, selected).h(tall(24.))
}

fn words(text: impl Into<SharedString>) -> Div {
    div().mt(px(8.)).whitespace_normal().type_ui().text_color(theme::text_soft()).child(text.into())
}

fn label(text: &'static str) -> Div {
    crate::gui::components::section_label(text, None).mt(px(16.)).mb(px(6.))
}

fn step(number: usize, text: &'static str) -> Div {
    div()
        .flex()
        .items_center()
        .gap(px(10.))
        .child(
            div()
                .flex_none()
                .size(px(20.))
                .rounded_full()
                .bg(theme::accent_soft())
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(11.))
                .font_weight(theme::SEMIBOLD)
                .text_color(theme::accent_text())
                .child(number.to_string()),
        )
        .child(div().type_ui().text_color(theme::text()).child(text))
}

impl Shell {
    fn input_box(&self, input: &Entity<TextInput>, window: &Window, cx: &mut Context<Self>) -> Div {
        let focused = input.focus_handle(cx).is_focused(window);
        field(focused).w_full().child(div().flex_1().min_w_0().child(input.clone()))
    }

    /// Cancel, then the action; the action is quiet while the request is out.
    fn buttons(&self, verb: &'static str, kind: ButtonKind, cx: &mut Context<Self>, act: impl Fn(&mut Shell, &mut Context<Shell>) + 'static) -> Div {
        let action = if self.tiny_state.quiet() {
            button_disabled(verb).h(tall(32.)).into_any_element()
        } else {
            button("tiny-modal-do", kind, verb).h(tall(32.)).on_click(cx.listener(move |this, _, _, cx| act(this, cx))).into_any_element()
        };
        div()
            .mt(px(20.))
            .flex()
            .justify_end()
            .gap(px(8.))
            .child(button("tiny-modal-cancel", ButtonKind::Secondary, "Cancel").h(tall(32.)).on_click(cx.listener(|this, _, _, cx| this.close_modal(cx))))
            .child(action)
    }

    fn modal_error(&self) -> Option<Div> {
        self.tiny_state.modal_error.clone().map(|detail| div().mt(px(12.)).whitespace_normal().type_small().text_color(theme::danger()).child(detail))
    }

    fn new_direct_modal(&self, page: &Page, window: &Window, cx: &mut Context<Self>) -> Div {
        let query = self.tiny_state.new_direct_input.read(cx).text().trim().to_lowercase();
        let mut members: Vec<&protocol::TinyMember> = page
            .community
            .members
            .iter()
            .filter(|m| m.user_id != page.me)
            .filter(|m| {
                if query.is_empty() {
                    return true;
                }
                model::name_of(m).to_lowercase().contains(&query) || m.email.to_lowercase().contains(&query)
            })
            .collect();
        members.sort_by(|a, b| model::name_of(a).to_lowercase().cmp(&model::name_of(b).to_lowercase()));
        let mut list = div().id("tiny-new-direct-list").mt(px(12.)).max_h(px(260.)).overflow_y_scroll().flex().flex_col().gap(px(2.));
        if members.is_empty() {
            list = list.child(div().py(px(16.)).flex().justify_center().type_small().text_color(theme::text_faint()).child("No matching members"));
        } else {
            for member in members {
                let name = model::name_of(member);
                let id = member.user_id.clone();
                let mut avatar = crate::gui::components::Avatar::new(&page.key(&member.user_id), &name, 24.).image_at(page.picture(&member.user_id));
                if let Some(presence) = page.online(&member.user_id) {
                    avatar = avatar.presence(presence, theme::overlay());
                }
                list = list.child(
                    div()
                        .id(SharedString::from(format!("tiny-new-dm-{}", member.user_id)))
                        .h(tall(36.))
                        .px(px(8.))
                        .rounded(px(theme::R_CONTROL))
                        .flex()
                        .items_center()
                        .gap(px(10.))
                        .cursor_pointer()
                        .hover(|style| style.bg(theme::hover()))
                        .on_click(cx.listener(move |this, _, _, cx| this.tiny_message(id.clone(), cx)))
                        .child(avatar.build())
                        .child(div().flex_1().min_w_0().truncate().type_ui().text_color(theme::text()).child(name)),
                );
            }
        }
        modal("New direct message")
            .child(words("Choose someone on this server to message."))
            .child(div().mt(px(12.)).child(self.input_box(&self.tiny_state.new_direct_input, window, cx)))
            .child(list)
            .child(
                div()
                    .mt(px(16.))
                    .flex()
                    .justify_end()
                    .child(button("tiny-modal-cancel", ButtonKind::Secondary, "Close").h(tall(32.)).on_click(cx.listener(|this, _, _, cx| this.close_modal(cx)))),
            )
    }

    pub(super) fn tiny_modal(&self, page: &Page, modal_on_show: &Modal, window: &Window, cx: &mut Context<Self>) -> Div {
        match modal_on_show {
            Modal::Share => self.tiny_share_modal(cx),
            Modal::NewDirect => self.new_direct_modal(page, window, cx),
            Modal::Invite => self.invite_modal(page, window, cx),
            Modal::Code { paste, origin, terms, role } => self.code_modal(page, paste, origin, terms, role, cx),
            Modal::Kick(user_id) => {
                let name = model::name_by_id(page.community, user_id);
                let modern = page.community.access.is_some();
                let id = user_id.clone();
                modal(format!("Kick {name}?"))
                    .child(words(if modern {
                        format!("{name} is signed out of {} and leaves its calls. They can come back with a new invite.", page.name)
                    } else {
                        format!("Remove {name} from this server? They are signed out at once.")
                    }))
                    .when(modern, |panel| panel.child(label("Reason")).child(self.input_box(&self.tiny_state.reason_input, window, cx)))
                    .children(self.modal_error())
                    .child(self.buttons("Kick", ButtonKind::Danger, cx, move |this, cx| this.tiny_send_kick(id.clone(), cx)))
            }
            Modal::Ban(user_id) => {
                let name = model::name_by_id(page.community, user_id);
                let id = user_id.clone();
                let mut lengths = segmented();
                for (ix, (words, days)) in model::BANS.iter().enumerate() {
                    let days = *days;
                    lengths = lengths.child(segment(("tiny-ban-days", ix), *words, self.tiny_state.ban_days == days).on_click(cx.listener(move |this, _, _, cx| {
                        this.tiny_state.ban_days = days;
                        cx.notify();
                    })));
                }
                modal(format!("Ban {name}?"))
                    .child(words(format!("{name} is removed and can't come back: not with an invite, not by signing in again, and not through sign-in groups.")))
                    .child(label("Reason"))
                    .child(self.input_box(&self.tiny_state.reason_input, window, cx))
                    .child(label("For"))
                    .child(lengths)
                    .children(self.modal_error())
                    .child(self.buttons("Ban", ButtonKind::Danger, cx, move |this, cx| this.tiny_send_ban(id.clone(), cx)))
            }
            Modal::DeleteRoom(room_id) => {
                let name = page.community.rooms.iter().find(|room| room.id == *room_id).map(|room| room.name.clone()).unwrap_or_default();
                let id = room_id.clone();
                modal(format!("Delete {name}?"))
                    .child(words("Anyone in its call leaves it. This can't be undone."))
                    .children(self.modal_error())
                    .child(self.buttons("Delete channel", ButtonKind::Danger, cx, move |this, cx| this.tiny_delete_room(id.clone(), cx)))
            }
            Modal::DeleteChannel(channel_id) => {
                let (name, _) = self.tiny_text_channel_info(channel_id);
                let id = channel_id.clone();
                modal(format!("Delete #{name}?"))
                    .child(words("Its messages and files are deleted for everyone. This can't be undone."))
                    .children(self.modal_error())
                    .child(self.buttons("Delete channel", ButtonKind::Danger, cx, move |this, cx| this.tiny_delete_channel(id.clone(), cx)))
            }
            Modal::DeleteCategory(category_id) => {
                let name = page.community.categories.iter().find(|category| category.id == *category_id).map(|category| category.name.clone()).unwrap_or_default();
                let id = category_id.clone();
                modal(format!("Delete {name}?"))
                    .child(words("Its channels stay, at the top of the list with no category."))
                    .children(self.modal_error())
                    .child(self.buttons("Delete category", ButtonKind::Danger, cx, move |this, cx| this.tiny_delete_category(id.clone(), cx)))
            }
            Modal::NewChannel { category, kind, e2ee } => {
                let place = category.as_ref().and_then(|id| page.community.categories.iter().find(|category| category.id == *id)).map(|category| category.name.clone());
                let category_btn = category.clone();
                let kind_now = *kind;
                let e2ee_now = *e2ee;
                let picker = segmented()
                    .child(segment("tiny-new-kind-text", "Text", kind_now == NewChannelKind::Text).on_click(cx.listener(|this, _, _, cx| {
                        if let Some(Modal::NewChannel { kind, .. }) = this.tiny_state.modal.as_mut() {
                            *kind = NewChannelKind::Text;
                            this.tiny_state.modal_error = None;
                            cx.notify();
                        }
                    })))
                    .child(segment("tiny-new-kind-voice", "Voice", kind_now == NewChannelKind::Voice).on_click(cx.listener(|this, _, _, cx| {
                        if let Some(Modal::NewChannel { kind, .. }) = this.tiny_state.modal.as_mut() {
                            *kind = NewChannelKind::Voice;
                            this.tiny_state.modal_error = None;
                            cx.notify();
                        }
                    })));
                let description = match (kind_now, place) {
                    (NewChannelKind::Text, Some(place)) => format!("In {place}. Send messages, files and threads."),
                    (NewChannelKind::Text, None) => "Send messages, files and threads.".to_owned(),
                    (NewChannelKind::Voice, Some(place)) => format!("In {place}. People join and leave it as they like."),
                    (NewChannelKind::Voice, None) => "People join and leave it as they like.".to_owned(),
                };
                let mut panel = modal("Create channel")
                    .child(div().mt(px(12.)).child(picker))
                    .child(words(description))
                    .child(label("Channel name"))
                    .child(self.input_box(&self.tiny_state.name_input, window, cx));
                if kind_now == NewChannelKind::Text {
                    panel = panel
                        .child(label("Topic"))
                        .child(self.input_box(&self.tiny_state.topic_input, window, cx));
                    if page.community.has(protocol::TINY_FEATURE_E2EE_TEXT) {
                        if let Some(status) = self.tiny_e2ee_status_for(page.account) {
                            let ready = status.device == protocol::DeviceState::Ready;
                            match status.mode.as_str() {
                                "optional" => {
                                    let on = e2ee_now && ready;
                                    let row = div()
                                        .mt(px(14.))
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .gap(px(12.))
                                        .child(
                                            div()
                                                .flex()
                                                .flex_col()
                                                .gap(px(2.))
                                                .child(div().type_ui().text_color(theme::text()).child("End-to-end encrypted"))
                                                .child(div().type_small().text_color(theme::text_soft()).child(if ready {
                                                    "Can't be turned off later."
                                                } else {
                                                    "Set up encryption on this device first"
                                                })),
                                        )
                                        .child(
                                            crate::gui::settings::controls::switch("tiny-new-channel-e2ee", "End-to-end encrypted", on)
                                                .when(!ready, |el| el.opacity(0.45))
                                                .when(ready, |el| {
                                                    el.on_click(cx.listener(|this, _, _, cx| {
                                                        if let Some(Modal::NewChannel { e2ee, .. }) = this.tiny_state.modal.as_mut() {
                                                            *e2ee = !*e2ee;
                                                            cx.notify();
                                                        }
                                                    }))
                                                }),
                                        );
                                    panel = panel.child(row);
                                }
                                "new_required" | "required" => {
                                    panel = panel.child(words("End-to-end encrypted. This server requires it."));
                                }
                                _ => {}
                            }
                        }
                    }
                }
                panel
                    .children(self.modal_error())
                    .child(self.buttons("Create channel", ButtonKind::Primary, cx, move |this, cx| match kind_now {
                        NewChannelKind::Voice => this.tiny_create_room(category_btn.clone(), cx),
                        NewChannelKind::Text => this.tiny_create_channel(category_btn.clone(), e2ee_now, cx),
                    }))
            }
            Modal::RenameRoom(room_id) => {
                let id = room_id.clone();
                modal("Rename channel")
                    .child(label("Channel name"))
                    .child(self.input_box(&self.tiny_state.name_input, window, cx))
                    .children(self.modal_error())
                    .child(self.buttons("Save", ButtonKind::Primary, cx, move |this, cx| this.tiny_rename_room(id.clone(), cx)))
            }
            Modal::EditChannel(channel_id) => {
                let id = channel_id.clone();
                modal("Edit channel")
                    .child(label("Channel name"))
                    .child(self.input_box(&self.tiny_state.name_input, window, cx))
                    .child(label("Topic"))
                    .child(self.input_box(&self.tiny_state.topic_input, window, cx))
                    .children(self.modal_error())
                    .child(self.buttons("Save", ButtonKind::Primary, cx, move |this, cx| this.tiny_update_channel(id.clone(), cx)))
            }
            Modal::NewCategory => modal("Create category")
                .child(words("A category holds channels and folds away in the list."))
                .child(label("Category name"))
                .child(self.input_box(&self.tiny_state.name_input, window, cx))
                .children(self.modal_error())
                .child(self.buttons("Create category", ButtonKind::Primary, cx, |this, cx| this.tiny_create_category(cx))),
            Modal::Profile(user_id) => match page.community.member(user_id) {
                Some(member) => {
                    let mine = user_id == page.me;
                    let id = user_id.clone();
                    let pictured = member.avatar.is_some();
                    let phone = crate::gui::phone::active();
                    let call = phone && model::person_menu(page.community, user_id).call && !model::in_call_with(self.tiny_call().as_ref(), page.account, user_id);
                    let mut actions = div().mt(px(20.)).flex().justify_end().gap(px(8.));
                    if mine {
                        actions = actions.child(button("tiny-profile-picture", ButtonKind::Secondary, "Change picture").h(tall(32.)).on_click(cx.listener(|this, _, _, cx| {
                            this.close_modal(cx);
                            this.tiny_pick_avatar(cx);
                        })));
                        if pictured {
                            actions = actions.child(button("tiny-profile-picture-remove", ButtonKind::Ghost, "Remove picture").h(tall(32.)).on_click(cx.listener(|this, _, _, cx| {
                                this.close_modal(cx);
                                this.tiny_send_avatar(None, cx);
                            })));
                        }
                    } else {
                        let ring = user_id.clone();
                        actions = actions
                            .child(button("tiny-profile-message", ButtonKind::Primary, "Message").h(tall(32.)).on_click(cx.listener(move |this, _, _, cx| this.tiny_message(id.clone(), cx))))
                            .when(call, |actions| {
                                actions.child(button("tiny-profile-call", ButtonKind::Secondary, "Call").h(tall(32.)).on_click(cx.listener(move |this, _, _, cx| this.tiny_call_person(ring.clone(), cx))))
                            });
                    }
                    actions = actions.child(button("tiny-profile-close", ButtonKind::Secondary, "Close").h(tall(32.)).on_click(cx.listener(|this, _, _, cx| this.close_modal(cx))));
                    modal("Profile").w(px(400.)).child(div().mt(px(16.)).child(self.tiny_person_card(page, member, true))).child(actions)
                }
                None => modal("Profile")
                    .child(words("They are no longer on this server."))
                    .child(
                        div()
                            .mt(px(16.))
                            .flex()
                            .justify_end()
                            .child(button("tiny-profile-missing-close", ButtonKind::Secondary, "Close").h(tall(32.)).on_click(cx.listener(|this, _, _, cx| this.close_modal(cx)))),
                    ),
            },
            Modal::SignOut { erase } => {
                let erase = *erase;
                let choice = |ix: usize, on: bool, title: &'static str, about: &'static str| {
                    super::setup::pick_card(("tiny-sign-out-keep", ix), on, true)
                        .child(super::setup::radio(on))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap(px(2.))
                                .child(div().type_ui().font_weight(theme::MEDIUM).text_color(theme::text()).child(title))
                                .child(div().whitespace_normal().type_small().text_color(theme::text_soft()).child(about)),
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.tiny_state.modal = Some(Modal::SignOut { erase: ix == 1 });
                            cx.notify();
                        }))
                };
                modal(format!("Sign out of {}?", page.name))
                    .child(words("Your sign-in here is forgotten on this computer. You can join again with an invite or by signing in."))
                    .child(
                        div()
                            .mt(px(16.))
                            .flex()
                            .flex_col()
                            .gap(px(8.))
                            .child(choice(0, !erase, "Keep my messages on this device", "Encrypted messages stay here, locked. They show again when you sign in to this server here."))
                            .child(choice(1, erase, "Erase", "Encrypted messages you read here are deleted from this device. This can't be undone.")),
                    )
                    .child(self.buttons("Sign out", ButtonKind::Danger, cx, move |this, cx| this.tiny_sign_out(erase, cx)))
            }
            Modal::DeleteRole(role_id) => {
                let role = page.community.roles.iter().find(|role| role.id == *role_id);
                let name = role.map(|role| role.name.clone()).unwrap_or_default();
                let count = role.map_or(0, |role| role.member_count);
                let id = role_id.clone();
                modal(format!("Delete {name}?"))
                    .child(words(match count {
                        0 => "Nobody has this role. This can't be undone.".to_owned(),
                        1 => "1 person has this role and loses it, with what it allowed them. This can't be undone.".to_owned(),
                        n => format!("{n} people have this role and lose it, with what it allowed them. This can't be undone."),
                    }))
                    .children(self.modal_error())
                    .child(self.buttons("Delete role", ButtonKind::Danger, cx, move |this, cx| this.tiny_delete_role(id.clone(), cx)))
            }
            Modal::KickMany(user_ids) => {
                let ids = user_ids.clone();
                let names: Vec<String> = user_ids.iter().map(|id| model::name_by_id(page.community, id)).collect();
                modal(format!("Kick {} people?", user_ids.len()))
                    .child(words(format!("{} are signed out of {} and leave its calls. They can come back with a new invite.", list_names(&names), page.name)))
                    .child(label("Reason"))
                    .child(self.input_box(&self.tiny_state.reason_input, window, cx))
                    .children(self.modal_error())
                    .child(self.buttons("Kick them", ButtonKind::Danger, cx, move |this, cx| this.tiny_send_kicks(ids.clone(), cx)))
            }
            Modal::Unban(user_id) => {
                let name = page.community.bans.iter().find(|ban| ban.user_id == *user_id).map(super::settings::banned_name).unwrap_or_else(|| "them".to_owned());
                let id = user_id.clone();
                modal(format!("Unban {name}?"))
                    .child(words(format!("{name} can join again with an invite, or through sign-in groups. They don't come back on their own.")))
                    .children(self.modal_error())
                    .child(self.buttons("Unban", ButtonKind::Primary, cx, move |this, cx| this.tiny_unban(id.clone(), cx)))
            }
            Modal::RevokeInvites { typed } => {
                let count = page.community.invites.iter().filter(|invite| super::settings::revocable(page.community, invite)).count();
                let panel = modal(format!("Revoke {count} invites?")).child(words("Every code still out there stops working at once. People who already joined stay."));
                if *typed {
                    self.tiny_typed_confirm(panel, page, "Revoke all", window, cx, |this, cx| this.tiny_revoke_all(cx))
                } else {
                    panel.children(self.modal_error()).child(self.buttons("Revoke all", ButtonKind::Danger, cx, |this, cx| this.tiny_revoke_all(cx)))
                }
            }
            Modal::Transfer(user_id) => {
                let name = model::name_by_id(page.community, user_id);
                let step_down = self.tiny_state.settings.as_ref().is_some_and(|overlay| overlay.danger.step_down);
                let panel = modal(format!("Make {name} an owner?")).child(words(if step_down {
                    format!("{name} can do everything on {}, including taking ownership from others. Then you stop being an owner, and only another owner can make you one again.", page.name)
                } else {
                    format!("{name} can do everything on {}, including taking ownership from others. You stay an owner too.", page.name)
                }));
                self.tiny_typed_confirm(panel, page, "Transfer ownership", window, cx, |this, cx| this.tiny_transfer(cx))
            }
            Modal::PasskeyLinks { picked, links, busy, error } => self.passkey_links_modal(page, picked, links, *busy, error.as_deref(), cx),
            Modal::RecoveryCodes(codes) => self.recovery_codes_modal(codes, cx),
            Modal::RemovePasskey { id, label } => {
                let id = id.clone();
                let last = self.tiny_state.passkeys.list.as_ref().is_some_and(|list| list.passkeys.len() == 1);
                let action = if self.tiny_state.passkeys.busy {
                    button_disabled("Remove passkey").h(tall(32.)).into_any_element()
                } else {
                    button("tiny-signin-passkey-remove-do", ButtonKind::Danger, "Remove passkey").h(tall(32.)).on_click(cx.listener(move |this, _, _, cx| this.tiny_passkey_remove(id.clone(), cx))).into_any_element()
                };
                modal(format!("Remove {label}?"))
                    .child(words(if last {
                        "It is your last passkey. After this you sign in with a recovery code, or another way this server allows, until you add a new one."
                    } else {
                        "You can't sign in with it any more. Your other passkeys keep working."
                    }))
                    .children(self.modal_error())
                    .child(
                        div()
                            .mt(px(20.))
                            .flex()
                            .justify_end()
                            .gap(px(8.))
                            .child(button("tiny-signin-passkey-remove-cancel", ButtonKind::Secondary, "Cancel").h(tall(32.)).on_click(cx.listener(|this, _, _, cx| this.close_modal(cx))))
                            .child(action),
                    )
            }
            Modal::SignOutEverywhere => modal("Sign out everywhere?")
                .child(words(format!("Every session of yours on {} ends, on every computer, this one too. Sign in again with your provider when you want back in.", page.name)))
                .children(self.modal_error())
                .child(self.buttons("Sign out everywhere", ButtonKind::Danger, cx, |this, cx| this.tiny_sign_out_everywhere(cx))),
            Modal::DeleteAccount => {
                let last_owner = self.tiny_state.modal_error.as_deref() == Some("You're the only owner. Hand the server to someone first.");
                let panel = modal(format!("Delete your account on {}?", page.name))
                    .w(px(460.))
                    .child(words(
                        "Every message you wrote is emptied and its files are deleted; others see “Deleted user”. Your membership, sessions, sign-in identity, reactions, read marks, bots, and unused invites are deleted, and your encryption devices are revoked. A ban on you survives, and reports you filed lose your name. Backups and copies already stored on other devices are not reached. This can't be undone.",
                    ))
                    .when(last_owner, |panel| {
                        panel.child(
                            div().mt(px(12.)).child(
                                button("tiny-delete-account-danger", ButtonKind::Secondary, "Open Danger zone").h(tall(30.)).on_click(cx.listener(|this, _, window, cx| {
                                    this.close_modal(cx);
                                    this.tiny_open_settings(super::settings::Page::Danger, None, window, cx);
                                })),
                            ),
                        )
                    });
                self.tiny_typed_confirm(panel, page, "Delete my account", window, cx, |this, cx| this.tiny_delete_account(cx))
            }
            Modal::Report { kind, label, message_text, category, include_evidence, .. } => {
                self.tiny_report_modal(kind, label, message_text.as_deref(), *category, *include_evidence, window, cx)
            }
        }
    }

    /// Abuse report modal for a message, member, or channel on a Tiny server.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn tiny_report_modal(
        &self,
        kind: &str,
        target_label: &str,
        message_text: Option<&str>,
        category: &'static str,
        include_evidence: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Div {
        const CATEGORIES: [(&str, &str); 8] = [
            ("spam", "Spam"),
            ("harassment", "Harassment"),
            ("hate", "Hate speech"),
            ("violence", "Violence"),
            ("sexual", "Sexual content"),
            ("illegal", "Illegal"),
            ("impersonation", "Impersonation"),
            ("other", "Other"),
        ];
        let title = match kind {
            "message" => "Report message".to_owned(),
            "channel" => format!("Report #{target_label}"),
            _ => format!("Report {target_label}"),
        };
        let mut chips = div().flex().flex_wrap().gap(px(6.));
        for (ix, (wire, name)) in CATEGORIES.into_iter().enumerate() {
            let on = category == wire;
            chips = chips.child(
                div()
                    .id(("tiny-report-cat", ix))
                    .h(tall(28.))
                    .px(px(10.))
                    .rounded_full()
                    .border_1()
                    .border_color(if on { theme::accent() } else { theme::border() })
                    .bg(if on { theme::accent_soft() } else { theme::hover() })
                    .flex()
                    .items_center()
                    .cursor_pointer()
                    .type_small()
                    .text_color(if on { theme::accent_text() } else { theme::text() })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(Modal::Report { category, .. }) = this.tiny_state.modal.as_mut() {
                            *category = wire;
                            cx.notify();
                        }
                    }))
                    .child(name),
            );
        }
        let mut panel = modal(title)
            .w(px(460.))
            .child(label("Category"))
            .child(chips)
            .child(label("Note (optional)"))
            .child(self.input_box(&self.tiny_state.reason_input, window, cx));
        if kind == "message" && message_text.is_some() {
            panel = panel
                .child(
                    div()
                        .id("tiny-report-evidence")
                        .mt(px(14.))
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .cursor_pointer()
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let Some(Modal::Report { include_evidence, .. }) = this.tiny_state.modal.as_mut() {
                                *include_evidence = !*include_evidence;
                                cx.notify();
                            }
                        }))
                        .child(super::settings::check_box("tiny-report-evidence-box", Some(include_evidence), true))
                        .child(div().type_ui().text_color(theme::text()).child("Include this message's text")),
                )
                .child(
                    div()
                        .mt(px(4.))
                        .pl(px(24.))
                        .whitespace_normal()
                        .type_small()
                        .text_color(theme::text_soft())
                        .child("Moderators will see the text you send. The server cannot check it is genuine."),
                );
        }
        panel
            .children(self.modal_error())
            .child(self.buttons("Report", ButtonKind::Danger, cx, |this, cx| this.tiny_send_report(cx)))
            .child(
                div()
                    .mt(px(10.))
                    .whitespace_normal()
                    .type_small()
                    .text_color(theme::text_faint())
                    .child("The moderators of this server will see that you reported this. The person you report is not told."),
            )
    }

    /// A dangerous modal's end: the server's name to type, and the action quiet until it is.
    fn tiny_typed_confirm(&self, panel: Div, page: &Page, verb: &'static str, window: &Window, cx: &mut Context<Self>, act: impl Fn(&mut Shell, &mut Context<Shell>) + 'static) -> Div {
        let confirm = &self.tiny_state.settings_fields.confirm;
        let ready = super::settings::confirmed(confirm.read(cx).text(), &page.name);
        let action = if self.tiny_state.quiet() || !ready {
            button_disabled(verb).h(tall(32.)).into_any_element()
        } else {
            button("tiny-modal-do", ButtonKind::Danger, verb).h(tall(32.)).on_click(cx.listener(move |this, _, _, cx| act(this, cx))).into_any_element()
        };
        panel
            .child(div().mt(px(16.)).mb(px(6.)).type_small().text_color(theme::text_soft()).child(format!("Type “{}” to go on.", page.name)))
            .child(self.input_box(confirm, window, cx))
            .children(self.modal_error())
            .child(
                div()
                    .mt(px(20.))
                    .flex()
                    .justify_end()
                    .gap(px(8.))
                    .child(button("tiny-modal-cancel", ButtonKind::Secondary, "Cancel").h(tall(32.)).on_click(cx.listener(|this, _, _, cx| this.close_modal(cx))))
                    .child(action),
            )
    }

    /// Passkey links for members who have none: who to make them for, then each link to copy and
    /// send. They are shown once and go when this closes. A server that can't make them (an older
    /// one) is said in a note where the list was.
    fn passkey_links_modal(&self, page: &Page, picked: &[String], links: &[protocol::TinyClaimLink], busy: bool, error: Option<&str>, cx: &mut Context<Self>) -> Div {
        let panel = modal("Sign-in links").w(px(520.));
        let close = |label: &'static str, kind: ButtonKind| button("tiny-setup-links-done", kind, label).h(tall(32.)).on_click(cx.listener(|this, _, _, cx| this.close_modal(cx)));
        if let Some(detail) = error {
            return panel
                .child(div().mt(px(16.)).child(super::settings::note("icons/triangle-alert.svg", theme::warning(), detail.to_owned())))
                .child(div().mt(px(20.)).flex().justify_end().child(close("Close", ButtonKind::Secondary)));
        }
        let rows = div().id("tiny-setup-links-list").mt(px(16.)).max_h(px(320.)).overflow_y_scroll();
        let mut list = super::settings::card();
        if links.is_empty() {
            let me = page.me;
            let members = self.tiny_state.setup.data.as_ref().map(|setup| setup.members.as_slice()).unwrap_or_default();
            for (ix, member) in members.iter().filter(|member| member.user_id != me).enumerate() {
                let on = picked.contains(&member.user_id);
                let id = member.user_id.clone();
                list = list.child(
                    div()
                        .id(("tiny-setup-links-member", ix))
                        .px(px(14.))
                        .py(px(10.))
                        .flex()
                        .items_center()
                        .gap(px(10.))
                        .when(ix > 0, |row| row.border_t_1().border_color(theme::hairline()))
                        .when(!busy, |row| row.cursor_pointer().on_click(cx.listener(move |this, _, _, cx| this.tiny_setup_tick_link(&id, cx))))
                        .child(super::settings::check_box(("tiny-setup-links-tick", ix), Some(on), !busy))
                        .child(div().flex_1().min_w_0().truncate().type_ui().text_color(theme::text()).child(member.display_name.clone()))
                        .children(has(member).map(|words| div().flex_none().type_small().text_color(theme::text_faint()).child(words))),
                );
            }
            let make = if busy {
                button_disabled("Making links…").h(tall(32.)).into_any_element()
            } else if picked.is_empty() {
                button_disabled("Make links").h(tall(32.)).into_any_element()
            } else {
                button("tiny-setup-links-make", ButtonKind::Primary, "Make links").h(tall(32.)).on_click(cx.listener(|this, _, _, cx| this.tiny_setup_make_links(cx))).into_any_element()
            };
            return panel
                .child(words("Make a link for each member ticked. They open it in a browser to set up a new way to sign in. Use it for someone who is locked out, too."))
                .child(rows.child(list))
                .child(div().mt(px(20.)).flex().justify_end().gap(px(8.)).child(close("Cancel", ButtonKind::Secondary)).child(make));
        }
        for (ix, link) in links.iter().enumerate() {
            let url = link.url.clone();
            list = list.child(
                div()
                    .px(px(14.))
                    .py(px(10.))
                    .flex()
                    .items_center()
                    .gap(px(12.))
                    .when(ix > 0, |row| row.border_t_1().border_color(theme::hairline()))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .child(div().truncate().type_ui().text_color(theme::text()).child(link.display_name.clone()))
                            .child(div().truncate().type_small().text_color(theme::text_faint()).child(link.url.clone())),
                    )
                    .child(button(("tiny-setup-links-copy", ix), ButtonKind::Secondary, "Copy").h(tall(theme::CONTROL)).on_click(cx.listener(move |_, _, _, cx| cx.write_to_clipboard(gpui::ClipboardItem::new_string(url.clone()))))),
            );
        }
        let all = links.iter().map(|link| format!("{}\t{}", link.display_name, link.url)).collect::<Vec<_>>().join("\n");
        let copied = self.tiny_state.copied;
        panel
            .child(words("Each link works once, for 14 days. Whoever opens it gets into that account, so be sure who you send it to. The server does not send it."))
            .child(rows.child(list))
            .child(
                div()
                    .mt(px(20.))
                    .flex()
                    .justify_end()
                    .gap(px(8.))
                    .child(close("Done", ButtonKind::Ghost))
                    .child(button("tiny-setup-links-copy-all", ButtonKind::Secondary, if copied { "Copied" } else { "Copy all" }).h(tall(32.)).on_click(cx.listener(move |this, _, _, cx| {
                        cx.write_to_clipboard(gpui::ClipboardItem::new_string(all.clone()));
                        this.tiny_state.copied = true;
                        cx.notify();
                    }))),
            )
    }

    /// A fresh set of recovery codes, shown once: in two columns of monospace, with Copy and Done.
    /// They go when this closes.
    fn recovery_codes_modal(&self, codes: &[String], cx: &mut Context<Self>) -> Div {
        let half = codes.len().div_ceil(2);
        let column = |part: &[String]| div().flex_1().flex().flex_col().gap(px(4.)).children(part.iter().map(|code| div().type_code().text_color(theme::text()).child(code.clone())));
        let (left, right) = codes.split_at(half.min(codes.len()));
        let all = codes.join("\n");
        let copied = self.tiny_state.copied;
        modal("New recovery codes")
            .w(px(440.))
            .child(words("Each code works once. Keep them somewhere that is not this computer."))
            .child(words("The codes you had before no longer work."))
            .child(div().id("tiny-codes").mt(px(16.)).px(px(16.)).py(px(12.)).rounded(px(theme::R_CARD)).bg(theme::raised()).border_1().border_color(theme::hairline()).flex().gap(px(16.)).child(column(left)).child(column(right)))
            .child(
                div()
                    .mt(px(20.))
                    .flex()
                    .justify_end()
                    .gap(px(8.))
                    .child(button("tiny-signin-codes-copy", ButtonKind::Secondary, if copied { "Copied" } else { "Copy" }).h(tall(32.)).on_click(cx.listener(move |this, _, _, cx| {
                        cx.write_to_clipboard(gpui::ClipboardItem::new_string(all.clone()));
                        this.tiny_state.copied = true;
                        cx.notify();
                    })))
                    .child(button("tiny-signin-codes-done", ButtonKind::Primary, "Done").h(tall(32.)).on_click(cx.listener(|this, _, _, cx| this.close_modal(cx)))),
            )
    }

    fn invite_modal(&self, page: &Page, window: &Window, cx: &mut Context<Self>) -> Div {
        let draft = &self.tiny_state.invite;
        let host = protocol::join_host(&page.community.origin);
        let mut panel = modal(format!("Invite people to {}", page.name))
            .w(px(480.))
            .child(words("They paste one code into their own tinyclient and sign in through their browser. The code holds the server, so nobody types an address."));
        if page.may.invite_options {
            if page.may.invite_roles {
                let assignable: Vec<_> = {
                    let mut roles: Vec<_> = page.community.roles.iter().filter(|role| !role.default && page.community.access.as_ref().is_some_and(|access| access.may_assign(role))).collect();
                    roles.sort_by_key(|role| std::cmp::Reverse(role.position));
                    roles
                };
                if !assignable.is_empty() {
                    let mut chips = div().flex().flex_wrap().gap(px(6.));
                    for (ix, role) in assignable.into_iter().enumerate() {
                        let on = draft.roles.contains(&role.id);
                        let id = role.id.clone();
                        let dot = role.color.as_deref().and_then(model::hex).map(gpui::rgb).unwrap_or(theme::text_faint());
                        chips = chips.child(
                            div()
                                .id(("tiny-invite-role", ix))
                                .h(tall(28.))
                                .px(px(10.))
                                .rounded_full()
                                .border_1()
                                .border_color(if on { theme::accent() } else { theme::border() })
                                .bg(if on { theme::accent_soft() } else { theme::hover() })
                                .flex()
                                .items_center()
                                .gap(px(6.))
                                .cursor_pointer()
                                .hover(|style| style.border_color(theme::border_strong()))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    let roles = &mut this.tiny_state.invite.roles;
                                    if let Some(at) = roles.iter().position(|role| *role == id) {
                                        roles.remove(at);
                                    } else {
                                        roles.push(id.clone());
                                    }
                                    cx.notify();
                                }))
                                .when(on, |chip| chip.child(glyph("icons/check.svg", 12., theme::accent_text())))
                                .when(!on, |chip| chip.child(div().size(px(8.)).rounded_full().bg(dot)))
                                .child(div().type_ui().text_color(theme::text()).child(role.name.clone())),
                        );
                    }
                    panel = panel.child(label("Roles they join with")).child(chips);
                }
            }
            let mut uses = segmented();
            for (ix, (words, value)) in model::USES.iter().enumerate() {
                let value = *value;
                uses = uses.child(segment(("tiny-invite-uses", ix), *words, draft.uses == value).on_click(cx.listener(move |this, _, _, cx| {
                    this.tiny_state.invite.uses = value;
                    cx.notify();
                })));
            }
            let mut expiry = segmented();
            for (ix, (words, value)) in model::EXPIRIES.iter().enumerate() {
                if value.is_none() && !page.may.invite_forever {
                    continue;
                }
                let value = *value;
                expiry = expiry.child(segment(("tiny-invite-expiry", ix), *words, draft.expiry == value).on_click(cx.listener(move |this, _, _, cx| {
                    this.tiny_state.invite.expiry = value;
                    cx.notify();
                })));
            }
            panel = panel
                .child(label("Label"))
                .child(self.input_box(&self.tiny_state.label_input, window, cx))
                .child(label("Max uses"))
                .child(uses)
                .child(label("Expires after"))
                .child(expiry);
        } else {
            let role = draft.legacy_role;
            panel = panel.child(label("They join as")).child(
                segmented()
                    .child(segment("tiny-invite-member", "Member", role != "admin").on_click(cx.listener(|this, _, _, cx| {
                        this.tiny_state.invite.legacy_role = "member";
                        cx.notify();
                    })))
                    .child(segment("tiny-invite-admin", "Admin", role == "admin").on_click(cx.listener(|this, _, _, cx| {
                        this.tiny_state.invite.legacy_role = "admin";
                        cx.notify();
                    }))),
            );
        }
        if !host.is_empty() {
            panel = panel.child(div().mt(px(16.)).flex().items_center().gap(px(6.)).child(glyph("icons/link.svg", 14., theme::text_faint())).child(div().type_small().text_color(theme::text_faint()).child(format!("The code opens {host}."))));
        }
        panel.children(self.modal_error()).child(self.buttons("Create invite", ButtonKind::Primary, cx, |this, cx| this.tiny_send_invite(cx)))
    }

    fn code_modal(&self, page: &Page, paste: &str, origin: &str, terms: &str, role: &str, cx: &mut Context<Self>) -> Div {
        let (opens, makes) = handoff_facts(if origin.is_empty() { &page.community.origin } else { origin }, role, !page.community.has(protocol::TINY_FEATURE_INVITE_OPTIONS));
        let copy = paste.to_owned();
        let copied = self.tiny_state.copied;
        modal("Share this invite link")
            .w(px(480.))
            .child(words("Copy this link and send it to the person you want to invite. Anyone with it can use it."))
            .child(
                div()
                    .mt(px(16.))
                    .p(px(16.))
                    .rounded(px(theme::R_CARD))
                    .bg(theme::raised())
                    .flex()
                    .flex_col()
                    .gap(px(10.))
                    .child(step(1, "Open the invite link"))
                    .child(step(2, "Install Tiny if needed, then return to the invite page"))
                    .child(step(3, "Open Tiny and confirm the server"))
                    .child(step(4, "Continue in the browser that opens")),
            )
            .child(label("Invite link"))
            .child(
                div()
                    .w_full()
                    .px(px(14.))
                    .py(px(10.))
                    .rounded(px(theme::R_CARD))
                    .bg(theme::field())
                    .border_1()
                    .border_color(theme::border())
                    .flex()
                    .items_center()
                    .gap(px(12.))
                    .overflow_hidden()
                    .child(div().flex_1().min_w_0().truncate().type_code().text_color(theme::text()).child(paste.to_owned()))
                    .child(
                        button("tiny-code-copy", if copied { ButtonKind::Secondary } else { ButtonKind::Primary }, if copied { "Copied" } else { "Copy" }).h(tall(theme::CONTROL)).on_click(cx.listener(move |this, _, _, cx| {
                            cx.write_to_clipboard(gpui::ClipboardItem::new_string(copy.clone()));
                            this.tiny_state.copied = true;
                            cx.notify();
                        })),
                    ),
            )
            .child(
                div()
                    .mt(px(12.))
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .child(div().whitespace_normal().type_small().text_color(theme::text()).child(opens))
                    .children(makes.map(|makes| div().type_small().text_color(theme::text_soft()).child(makes)))
                    .child(div().whitespace_normal().type_small().text_color(theme::text_soft()).child(terms.to_owned())),
            )
            .child(div().mt(px(20.)).flex().justify_end().child(button("tiny-code-done", ButtonKind::Secondary, "Done").h(tall(32.)).on_click(cx.listener(|this, _, _, cx| this.close_modal(cx)))))
    }
}

/// Names as a sentence lists them: `Ann`, `Ann and Bea`, `Ann, Bea and 3 others`.
/// What a member has to sign in with already, for the list links are made from.
fn has(member: &protocol::TinySetupMember) -> Option<&'static str> {
    match (member.passkey, member.password) {
        (true, true) => Some("Has a passkey and a password"),
        (true, false) => Some("Has a passkey"),
        (false, true) => Some("Has a password"),
        (false, false) => None,
    }
}

fn list_names(names: &[String]) -> String {
    match names {
        [] => "They".to_owned(),
        [one] => one.clone(),
        [a, b] => format!("{a} and {b}"),
        [a, b, c] => format!("{a}, {b} and {c}"),
        [a, b, rest @ ..] => format!("{a}, {b} and {} others", rest.len()),
    }
}

/// Where a code opens, and who it makes. The host is plain: they do not type it. A newer
/// server's invite carries roles instead of a word, so only an admin invite is said.
fn handoff_facts(origin: &str, role: &str, legacy: bool) -> (String, Option<&'static str>) {
    let host = protocol::join_host(origin);
    let opens = if host.is_empty() { "It opens this server. They don't type that.".to_owned() } else { format!("It opens {host}. They don't type that.") };
    let makes = match role.to_ascii_lowercase().as_str() {
        "admin" => Some("This code makes them an admin."),
        _ if legacy => Some("This code makes them a member."),
        _ => None,
    };
    (opens, makes)
}

/// A modal panel, centered over a scrim that closes it when `scrim_closes` (not for one that
/// holds secrets shown once: see [`super::Modal::holds_secrets`]).
pub(super) fn layer(panel: Div, scrim_closes: bool, window: &Window, cx: &mut Context<Shell>) -> AnyElement {
    let viewport = window.viewport_size();
    let max_h = (f32::from(viewport.height) - 32.).max(200.);
    let max_w = (f32::from(viewport.width) - 32.).max(200.);
    gpui::deferred(
        div()
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .child(
                div()
                    .id("tiny-modal-scrim")
                    .absolute()
                    .top_0()
                    .left_0()
                    .size_full()
                    .bg(theme::scrim())
                    .occlude()
                    .when(scrim_closes, |scrim| scrim.on_click(cx.listener(|this, _, _, cx| this.close_modal(cx)))),
            )
            .child(
                div()
                    .absolute()
                    .top_0()
                    .left_0()
                    .size_full()
                    .p(px(16.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        div()
                            .id("tiny-modal")
                            .max_w(px(max_w))
                            .max_h(px(max_h))
                            .overflow_hidden()
                            .overflow_y_scroll()
                            .rounded(px(theme::R_MODAL))
                            .occlude()
                            .on_click(|_, _, cx| cx.stop_propagation())
                            .child(crate::gui::components::fade_in("tiny-modal-fade", 160, panel.max_w(px(max_w)))),
                    ),
            ),
    )
    .priority(crate::gui::components::Layer::Modal as usize)
    .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::{handoff_facts, list_names, Modal};

    #[test]
    fn a_stray_click_does_not_close_what_is_shown_once() {
        assert!(Modal::RecoveryCodes(vec!["a1b2-c3d4".into()]).holds_secrets());
        let links = |links: Vec<protocol::TinyClaimLink>| Modal::PasskeyLinks { picked: Vec::new(), links, busy: false, error: None };
        assert!(!links(Vec::new()).holds_secrets(), "nothing made yet: the scrim closes it");
        let made = protocol::TinyClaimLink { user_id: "ana".into(), display_name: "Ana".into(), url: "https://premier.example/claim/x".into() };
        assert!(links(vec![made]).holds_secrets());
        assert!(!Modal::SignOut { erase: false }.holds_secrets());
    }

    #[test]
    fn several_names_read_as_a_sentence() {
        let names = |list: &[&str]| list.iter().map(|name| (*name).to_owned()).collect::<Vec<_>>();
        assert_eq!(list_names(&names(&["Ann"])), "Ann");
        assert_eq!(list_names(&names(&["Ann", "Bea"])), "Ann and Bea");
        assert_eq!(list_names(&names(&["Ann", "Bea", "Cy", "Di", "Ed"])), "Ann, Bea and 3 others");
    }

    #[test]
    fn a_code_says_where_it_opens_and_who_it_makes() {
        let (opens, makes) = handoff_facts("https://private.tinyclient.io", "member", true);
        assert_eq!(opens, "It opens private.tinyclient.io. They don't type that.");
        assert_eq!(makes, Some("This code makes them a member."));
        let (opens, makes) = handoff_facts("http://127.0.0.1:8080", "admin", true);
        assert_eq!(opens, "It opens 127.0.0.1:8080. They don't type that.");
        assert_eq!(makes, Some("This code makes them an admin."));
        let (opens, makes) = handoff_facts("", "member", false);
        assert_eq!(opens, "It opens this server. They don't type that.");
        assert_eq!(makes, None, "a newer server's invite says its roles, not a word");
    }
}
