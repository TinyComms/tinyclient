//! Settings › Accounts, each Tiny server's own rows: the name, and signing out of every device.
//! They show only while that account is connected. The account is named by its host, so the name
//! shown here is read from the server's member list. There is no password here: the server's
//! sign-in provider keeps it.

use super::controls::{rule, row, wide_row};
use super::{Confirm, SettingsWindow};
use crate::gui::components::{button, button_disabled, field, ButtonKind};
use crate::gui::input::{InputEvent, InputKey, TextInput};
use crate::gui::theme::{self, Type};
use gpui::{div, prelude::*, px, Context, Div, Entity, Focusable, Subscription, Window};
use protocol::{AccountKey, AccountStatus, Link, Network, Request, Response};
use std::collections::HashMap;

const NAME_SIZE: &str = "A name is 1 to 80 characters.";

#[derive(Clone, Default)]
struct TinyInfo {
    display_name: String,
    provider: String,
}

pub(super) struct TinyAccount {
    name: Entity<TextInput>,
    /// The account whose name field is open.
    naming: Option<AccountKey>,
    /// Each connected server's display name and sign-in provider for this account, once the
    /// server said. `None` while it is being asked. Asked again when Accounts is opened.
    info: HashMap<AccountKey, Option<TinyInfo>>,
    /// Saved server origins for all local Tiny accounts (including expired ones), read once
    /// when Accounts is opened so expired rows never lose their host name.
    origins: HashMap<AccountKey, String>,
    origins_asked: bool,
    busy: bool,
    /// Under the card: a failed rename or sign-out, or what just changed.
    line: Option<(String, bool)>,
}

impl TinyAccount {
    pub(super) fn new(window: &mut Window, cx: &mut Context<SettingsWindow>) -> (TinyAccount, Vec<Subscription>) {
        let name = cx.new(|cx| TextInput::new("Name", cx));
        let subscriptions = vec![
            cx.subscribe_in(&name, window, |this, _, event: &InputEvent, _, cx| match event {
                InputEvent::Submit => this.save_tiny_name(cx),
                InputEvent::Changed => {
                    this.tiny.line = None;
                    cx.notify();
                }
            }),
            cx.subscribe_in(&name, window, |this, _, event: &InputKey, _, cx| {
                if *event == InputKey::Escape {
                    this.tiny.naming = None;
                    cx.notify();
                }
            }),
        ];
        let account = TinyAccount {
            name,
            naming: None,
            info: HashMap::new(),
            origins: HashMap::new(),
            origins_asked: false,
            busy: false,
            line: None,
        };
        (account, subscriptions)
    }

    /// Forgets the names read, so opening Accounts asks each server again.
    pub(super) fn forget_names(&mut self) {
        self.info.clear();
        self.origins_asked = false;
    }

    /// Saved origin for a local Tiny account, if read.
    pub(super) fn origin(&self, account: &AccountKey) -> Option<&str> {
        self.origins.get(account).map(String::as_str)
    }
}

/// Subtitle for the Sign-in & passkeys row in Settings › Accounts, naming the provider when known.
fn passkeys_row_copy(provider: Option<&str>) -> String {
    match provider.map(str::trim).filter(|name| !name.is_empty()) {
        Some(name) => format!("Manage passkeys, recovery codes, and sign-in with {name}."),
        None => "Manage your passkeys, recovery codes, and server sign-in settings.".to_owned(),
    }
}

impl SettingsWindow {
    /// One Tiny account's rows under its account row. `ix` keeps the ids apart.
    pub(super) fn tiny_rows(&mut self, account: &AccountStatus, ix: usize, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let busy = self.tiny.busy;
        let info = self.tiny.info.get(&account.key).cloned().flatten();
        let known = info.as_ref().map(|i| i.display_name.clone()).filter(|name| !name.is_empty());
        let provider = info.as_ref().map(|i| i.provider.as_str());
        let name_row = if self.tiny.naming.as_ref() == Some(&account.key) {
            let focused = self.tiny.name.focus_handle(cx).is_focused(window);
            let save = if busy {
                button_disabled("Save").into_any_element()
            } else {
                super::controls::touch(button(("tiny-name-save", ix), ButtonKind::Primary, "Save")).on_click(cx.listener(|this, _, _, cx| this.save_tiny_name(cx))).into_any_element()
            };
            let touch = crate::gui::phone::active();
            wide_row(
                "Name",
                None,
                div()
                    .flex()
                    .when(touch, |line| line.flex_1())
                    .items_center()
                    .gap(px(8.))
                    .child(field(focused).w(px(200.)).when(touch, |field| field.flex_1().w_auto().h(px(40.))).child(self.tiny.name.clone()))
                    .child(super::controls::touch(button(("tiny-name-cancel", ix), ButtonKind::Secondary, "Cancel")).on_click(cx.listener(|this, _, _, cx| {
                        this.tiny.naming = None;
                        cx.notify();
                    })))
                    .child(save),
            )
        } else {
            let key = account.key.clone();
            let shown = known.clone().unwrap_or_default();
            row(
                "Name",
                Some(known.unwrap_or_else(|| "What people on this server see.".to_owned()).into()),
                super::controls::touch(button(("tiny-name-edit", ix), ButtonKind::Secondary, "Change…")).on_click(cx.listener(move |this, _, window, cx| {
                    this.tiny.naming = Some(key.clone());
                    this.tiny.line = None;
                    this.tiny.name.update(cx, |input, cx| input.set_text(&shown, cx));
                    window.focus(&this.tiny.name.focus_handle(cx), cx);
                    cx.notify();
                })),
            )
        };
        let avatar_key = account.key.clone();
        let remove_key = account.key.clone();
        let passkeys_key = account.key.clone();
        let everywhere = Box::new(account.clone());
        let delete_account = Box::new(account.clone());
        div()
            .flex()
            .flex_col()
            .child(rule())
            .child(name_row)
            .child(rule())
            .child(row(
                "Picture",
                Some("Your avatar shown on this Tiny server.".into()),
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(super::controls::touch(button(("tiny-avatar-pick", ix), ButtonKind::Secondary, "Change…")).on_click(cx.listener(move |this, _, _, cx| {
                        this.pick_tiny_avatar(avatar_key.clone(), cx);
                    })))
                    .child(super::controls::touch(button(("tiny-avatar-remove", ix), ButtonKind::Ghost, "Remove")).on_click(cx.listener(move |this, _, _, cx| {
                        this.send_tiny_avatar(remove_key.clone(), None, cx);
                    }))),
            ))
            .child(rule())
            .child(row(
                "Sign-in & passkeys",
                Some(passkeys_row_copy(provider).into()),
                super::controls::touch(button(("tiny-passkeys-manage", ix), ButtonKind::Secondary, "Manage…")).on_click(cx.listener(move |this, _, window, cx| {
                    this.open_tiny_signin_settings(passkeys_key.clone(), window, cx);
                })),
            ))
            .child(rule())
            .child(row(
                "Sign out everywhere",
                Some("Every device signed in as you, this one too.".into()),
                super::controls::touch(button(("tiny-everywhere", ix), ButtonKind::Ghost, if crate::gui::phone::active() { "Sign out…" } else { "Sign out everywhere…" })).on_click(cx.listener(move |this, _, _, cx| {
                    this.tiny.line = None;
                    this.confirm = Some(Confirm::TinyEverywhere(everywhere.clone()));
                    cx.notify();
                })),
            ))
            .child(rule())
            .child(row(
                "Delete account",
                Some("Permanently remove your account, sessions, passkeys, and avatar from this server.".into()),
                super::controls::touch(button(("tiny-delete-account", ix), ButtonKind::Danger, "Delete account…")).on_click(cx.listener(move |this, _, _, cx| {
                    this.tiny.line = None;
                    this.confirm = Some(Confirm::TinyDeleteAccount(delete_account.clone()));
                    cx.notify();
                })),
            ))
    }

    /// Jumps straight to this Tiny server's Server Settings › Sign-in page (passkeys & recovery codes).
    fn open_tiny_signin_settings(&mut self, account: AccountKey, window: &mut Window, cx: &mut Context<Self>) {
        let _ = self.shell.update(cx, |shell, cx| shell.tiny_open_account_signin(account, cx));
        if self.phone {
            self.shown = false;
            cx.refresh_windows();
        } else {
            self.stop_test(cx);
            self.stop_recording(cx);
            window.remove_window();
            cx.activate(true);
            cx.refresh_windows();
        }
    }

    /// Asks each connected Tiny server, once, for the name and provider this account goes by there,
    /// and reads saved local Tiny server origins so expired rows always show their host.
    pub(super) fn read_tiny_names(&mut self, cx: &mut Context<Self>) {
        if !self.tiny.origins_asked {
            self.tiny.origins_asked = true;
            self.off_thread(cx, || crate::client::ask(&Request::TinyLocalServers), |this, answer, cx| {
                if let Ok(Response::TinyLocalServers { servers }) = answer {
                    this.tiny.origins = servers.into_iter().collect();
                    cx.notify();
                }
            });
        }
        let connected = self.tiny_accounts(cx);
        self.tiny.info.retain(|key, _| connected.contains(key));
        for account in connected {
            if self.tiny.info.contains_key(&account) {
                continue;
            }
            self.tiny.info.insert(account.clone(), None);
            self.read_tiny_name(account, cx);
        }
    }

    fn read_tiny_name(&mut self, account: AccountKey, cx: &mut Context<Self>) {
        let request = Request::TinyCommunity { account: account.clone(), cached: false };
        self.off_thread(cx, move || crate::client::ask(&request), move |this, answer, cx| {
            let info = match answer {
                Ok(Response::TinyCommunity { community }) => {
                    let display_name = community
                        .members
                        .into_iter()
                        .find(|member| member.user_id == account.account)
                        .map(|member| member.display_name)
                        .unwrap_or_default();
                    TinyInfo { display_name, provider: community.provider }
                }
                _ => TinyInfo::default(),
            };
            // An empty entry is kept, so a server that did not answer is not asked on every redraw.
            this.tiny.info.insert(account, Some(info));
            cx.notify();
        });
    }

    /// Words under the Tiny card, when there are any.
    pub(super) fn tiny_line(&self) -> Option<Div> {
        self.tiny.line.as_ref().map(|(words, bad)| {
            let color = if *bad { theme::danger() } else { theme::text_soft() };
            div().pt(px(6.)).px(px(12.)).type_small().text_color(color).child(words.clone())
        })
    }

    /// The connected Tiny accounts, in the shell's order.
    pub(super) fn tiny_accounts(&self, cx: &Context<Self>) -> Vec<AccountKey> {
        let Some(shell) = self.shell.upgrade() else {
            return Vec::new();
        };
        let shell = shell.read(cx);
        let Some(snapshot) = shell.snapshot.as_ref() else {
            return Vec::new();
        };
        snapshot
            .accounts
            .iter()
            .filter(|status| status.key.network == Network::Tiny && status.link == Link::Connected)
            .map(|status| status.key.clone())
            .collect()
    }

    fn save_tiny_name(&mut self, cx: &mut Context<Self>) {
        if self.tiny.busy {
            return;
        }
        let Some(account) = self.tiny.naming.clone() else {
            return;
        };
        let typed = self.tiny.name.read(cx).text().to_owned();
        let Some(display_name) = protocol::tiny_name(&typed).map(str::to_owned) else {
            self.tiny.line = Some((NAME_SIZE.to_owned(), true));
            cx.notify();
            return;
        };
        self.tiny.busy = true;
        cx.notify();
        let request = Request::TinyRename { account: account.clone(), display_name: display_name.clone() };
        self.off_thread(cx, move || crate::client::ask(&request), move |this, answer, cx| {
            this.tiny.busy = false;
            match answer {
                Ok(Response::Ok) => {
                    this.tiny.naming = None;
                    let mut entry = this.tiny.info.get(&account).cloned().flatten().unwrap_or_default();
                    entry.display_name = display_name;
                    this.tiny.info.insert(account, Some(entry));
                    this.tiny.line = Some(("Your name is changed.".to_owned(), false));
                }
                other => this.tiny.line = Some((failure(other), true)),
            }
            cx.notify();
        });
    }

    fn send_tiny_everywhere(&mut self, account: AccountKey, cx: &mut Context<Self>) {
        self.confirm = None;
        self.tiny.busy = true;
        cx.notify();
        let request = Request::TinySignOutEverywhere { account };
        self.off_thread(cx, move || crate::client::ask(&request), |this, answer, cx| {
            this.tiny.busy = false;
            if !matches!(answer, Ok(Response::Status { .. })) {
                this.tiny.line = Some((failure(answer), true));
            }
            let _ = this.shell.update(cx, |shell, cx| {
                shell.load_status(cx);
                shell.reload_all(cx);
            });
            cx.notify();
        });
    }

    fn pick_tiny_avatar(&mut self, account: AccountKey, cx: &mut Context<Self>) {
        let asked = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Use as your picture".into()),
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = asked.await {
                if let Some(path) = paths.into_iter().next() {
                    let _ = this.update(cx, |this, cx| {
                        this.send_tiny_avatar(account, Some(path.to_string_lossy().into_owned()), cx);
                    });
                }
            }
        })
        .detach();
    }

    fn send_tiny_avatar(&mut self, account: AccountKey, path: Option<String>, cx: &mut Context<Self>) {
        if self.tiny.busy {
            return;
        }
        self.tiny.busy = true;
        self.tiny.line = None;
        cx.notify();
        let removed = path.is_none();
        let request = Request::TinyAvatar { account, path };
        self.off_thread(cx, move || crate::client::ask(&request), move |this, answer, cx| {
            this.tiny.busy = false;
            match answer {
                Ok(Response::Ok) => {
                    this.tiny.line = Some((if removed { "Your picture was removed." } else { "Your picture was updated." }.to_owned(), false));
                    let _ = this.shell.update(cx, |shell, cx| shell.reload_all(cx));
                }
                other => this.tiny.line = Some((failure(other), true)),
            }
            cx.notify();
        });
    }

    fn send_tiny_delete_account(&mut self, account: AccountKey, cx: &mut Context<Self>) {
        self.confirm = None;
        self.tiny.busy = true;
        cx.notify();
        let request = Request::TinyDeleteAccount { account };
        self.off_thread(cx, move || crate::client::ask(&request), |this, answer, cx| {
            this.tiny.busy = false;
            match answer {
                Ok(Response::Status { .. }) | Ok(Response::Ok) => {
                    this.tiny.line = Some(("Your account was deleted.".to_owned(), false));
                    let _ = this.shell.update(cx, |shell, cx| {
                        shell.load_status(cx);
                        shell.reload_all(cx);
                    });
                }
                other => this.tiny.line = Some((failure(other), true)),
            }
            cx.notify();
        });
    }

    pub(super) fn tiny_everywhere_modal(&self, account: &AccountStatus, cx: &mut Context<Self>) -> gpui::AnyElement {
        let key = account.key.clone();
        // The account is named by its host.
        let host = if account.name.is_empty() { "this Tiny server".to_owned() } else { account.name.clone() };
        super::modal_panel(
            "Sign out everywhere?",
            vec![
                format!("Every device signed in to {host} as you is signed out, this one too."),
                "You can sign in again when you want back in.".to_owned(),
            ],
            button("tiny-everywhere-confirm", ButtonKind::Danger, "Sign out everywhere")
                .on_click(cx.listener(move |this, _, _, cx| this.send_tiny_everywhere(key.clone(), cx))),
            cx,
        )
    }

    pub(super) fn tiny_delete_account_modal(&self, account: &AccountStatus, cx: &mut Context<Self>) -> gpui::AnyElement {
        let key = account.key.clone();
        let host = if account.name.is_empty() { "this Tiny server".to_owned() } else { account.name.clone() };
        super::modal_panel(
            format!("Delete your account on {host}?"),
            vec![
                "Your sessions, passkeys, recovery codes, picture, and membership on this server are permanently deleted.".to_owned(),
                "If you are the last owner, transfer ownership first.".to_owned(),
            ],
            button("tiny-delete-account-confirm", ButtonKind::Danger, "Delete account")
                .on_click(cx.listener(move |this, _, _, cx| this.send_tiny_delete_account(key.clone(), cx))),
            cx,
        )
    }
}

fn failure(answer: std::io::Result<Response>) -> String {
    match answer {
        Ok(Response::Error { detail, .. }) => detail,
        Ok(_) => crate::client::OTHER_ANSWER.to_owned(),
        Err(err) => crate::client::trouble_words("tiny", &err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passkeys_row_copy_names_provider_when_known() {
        assert_eq!(
            passkeys_row_copy(Some("Pocket ID")),
            "Manage passkeys, recovery codes, and sign-in with Pocket ID."
        );
        assert_eq!(
            passkeys_row_copy(Some("  ")),
            "Manage your passkeys, recovery codes, and server sign-in settings."
        );
        assert_eq!(
            passkeys_row_copy(None),
            "Manage your passkeys, recovery codes, and server sign-in settings."
        );
    }
}
