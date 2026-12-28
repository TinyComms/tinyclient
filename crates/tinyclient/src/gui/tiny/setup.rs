//! First-run setup, drawn: the screen an owner is shown the first time they open a server nobody
//! has set up, and the form that screen shares with Server Settings › Privacy. What is shown and
//! sent is decided in `crate::tiny_setup`; the words are the server's, read from `GET /v1/setup`.
//!
//! Nothing here is kept. The server says whether setup is needed, and what it keeps now; what
//! this window holds is the form the owner is filling in, and "Later" only lasts until the server
//! is opened again. Nothing is applied until the owner says so, and nothing blocks the app.

use super::settings::{card, check_box, provider_words, section, LinkFrom, Page as SettingsPage};
use super::{Modal, Page};
use crate::client::ask;
use crate::gui::components::{button, button_disabled, glyph, spoken, ButtonKind};
use crate::gui::phone::{self, tokens};
use crate::gui::state::Shell;
use crate::gui::theme::{self, Type};
use crate::tiny_setup::{self, Action, Checklist, Form, Hint, Remedy, StepState};
use gpui::{div, prelude::*, px, AnyElement, Context, Div, ElementId, SharedString, Stateful, Window};
use protocol::{Request, Response, TinyPasswordRules, TinySetup, TinySetupApply, TinySetupRefusal};

/// What the window holds of setup, for the server on show.
#[derive(Default)]
pub(super) struct State {
    /// `GET /v1/setup` as last read. `None` until read, and always for anyone but an owner.
    pub(super) data: Option<TinySetup>,
    /// A read is out.
    pub(super) reading: bool,
    /// Why the last read failed, in words, for the page that wanted it.
    pub(super) read_error: Option<String>,
    read_epoch: u64,
    /// The form the owner is filling in.
    pub(super) form: Form,
    /// The first-run screen is up.
    pub(super) prompt: bool,
    /// "Later" was chosen: not asked again until this server is opened again.
    put_off: bool,
    /// The choices are open under the presets.
    customizing: bool,
    /// The Privacy page shows the form, not only what is chosen.
    pub(super) changing: bool,
    /// An answer is with the server.
    pub(super) sending: bool,
    send_epoch: u64,
    /// The server would not apply it, and said what to do.
    refusal: Option<TinySetupRefusal>,
    /// Anything else it said no to, in words.
    error: Option<String>,
    /// A passkey link is being asked for.
    pub(super) linking: bool,
    /// What happened with the link, in words.
    pub(super) link_note: Option<String>,
    /// The first-run screen's scroll.
    pub(super) scroll: gpui::ScrollHandle,
}

/// What an answer is made of when it is sent.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Answer {
    /// What the form holds.
    Form,
    /// "Keep what I have": nothing changes and setup is done.
    Keep,
}

impl State {
    /// The form back to what the server keeps now.
    pub(super) fn reset_form(&mut self) {
        self.form = self.data.as_ref().map(Form::starting).unwrap_or_default();
        self.refusal = None;
        self.error = None;
        self.link_note = None;
    }

    /// The server is being opened: what was put off with "Later" is asked again.
    pub(super) fn put_off_ends(&mut self) {
        self.put_off = false;
    }

    /// The owner changed the form: whatever the server said to the last answer is out of date.
    fn touched(&mut self) {
        self.refusal = None;
        self.error = None;
        self.link_note = None;
    }

    /// Server Settings has something to save.
    pub(super) fn dirty(&self) -> bool {
        self.data.as_ref().is_some_and(|setup| self.form.unsaved(setup))
    }
}

/// A selectable card: lit when chosen, faint and quiet when it cannot be.
pub(super) fn pick_card(id: impl Into<ElementId>, on: bool, enabled: bool) -> Stateful<Div> {
    div()
        .id(id)
        .w_full()
        .p(px(14.))
        .rounded(px(theme::R_CARD))
        .bg(if on { theme::accent_wash() } else { theme::raised() })
        .border_1()
        .border_color(if on { theme::accent() } else { theme::hairline() })
        .flex()
        .items_start()
        .gap(px(12.))
        .when(enabled, |card| card.cursor_pointer().when(!on, |card| card.hover(|style| style.border_color(theme::border_strong()))))
        .when(!enabled, |card| card.opacity(0.5))
}

/// A round mark, filled when it is the one picked.
pub(super) fn radio(on: bool) -> Div {
    let ring = div().flex_none().mt(px(2.)).size(px(14.)).rounded(px(7.)).flex().items_center().justify_center();
    if on {
        ring.bg(theme::accent()).child(div().size(px(6.)).rounded(px(3.)).bg(theme::on_accent()))
    } else {
        ring.border_1().border_color(theme::text_faint())
    }
}

fn title(words: impl Into<SharedString>) -> Div {
    div().type_ui().font_weight(theme::MEDIUM).text_color(theme::text()).child(words.into())
}

fn about(words: impl Into<SharedString>) -> Div {
    div().whitespace_normal().type_small().text_color(theme::text_soft()).child(words.into())
}

/// A quiet card of words: a glyph, then words that wrap.
fn aside(icon: &'static str, tone: gpui::Rgba, words: impl Into<SharedString>) -> Div {
    div()
        .w_full()
        .p(px(12.))
        .rounded(px(theme::R_CARD))
        .bg(theme::raised())
        .border_1()
        .border_color(theme::hairline())
        .flex()
        .items_start()
        .gap(px(10.))
        .child(div().pt(px(2.)).child(glyph(icon, 16., tone)))
        .child(div().flex_1().min_w_0().whitespace_normal().type_ui().text_color(theme::text_soft()).child(words.into()))
}

impl Shell {
    // What arrives.

    /// A server page has just been read. The first read of a server resets what was held of
    /// another; an owner's is asked for the outline and, if setup is still needed, shown it. Later
    /// reads (the live socket said something changed) only refresh it when the server now says
    /// something else, which also puts the first-run screen away if another device finished it.
    pub(super) fn tiny_setup_page_loaded(&mut self, first: bool, cx: &mut Context<Self>) {
        if first {
            self.tiny_state.setup = State::default();
        }
        let Some(community) = self.tiny_state.community.as_ref() else {
            return;
        };
        let held = &self.tiny_state.setup;
        let now = tiny_setup::Held { data: held.data.as_ref(), busy: held.reading || held.sending, prompt: held.prompt, put_off: held.put_off };
        match tiny_setup::after_page_read(community, &now) {
            tiny_setup::Next::Nothing => {}
            // Not an owner, or not on a server with setup (any more): none of it is kept.
            tiny_setup::Next::Forget => self.tiny_state.setup = State::default(),
            tiny_setup::Next::Read { prompt } => self.tiny_setup_read(prompt, cx),
            tiny_setup::Next::Prompt => {
                let held = &mut self.tiny_state.setup;
                held.prompt = true;
                held.customizing = false;
                cx.notify();
            }
        }
    }
    /// Reads the outline. With `prompt`, the first-run screen opens if the server says setup is
    /// needed.
    pub(super) fn tiny_setup_read(&mut self, prompt: bool, cx: &mut Context<Self>) {
        let Some(account) = self.tiny_state.account.clone() else {
            return;
        };
        if !self.tiny_state.community.as_ref().is_some_and(tiny_setup::may_choose) {
            return;
        }
        let state = &mut self.tiny_state.setup;
        state.reading = true;
        state.read_error = None;
        state.read_epoch += 1;
        let epoch = state.read_epoch;
        let wanted = account.clone();
        self.off_thread(cx, move || ask(&Request::TinySetupRead { account }), move |this, answer, cx| {
            if this.tiny_state.setup.read_epoch != epoch || this.tiny_state.account.as_ref() != Some(&wanted) {
                return;
            }
            this.tiny_state.setup.reading = false;
            match answer {
                Ok(Response::TinySetup { setup }) => this.tiny_setup_loaded(setup, prompt),
                Ok(Response::Error { detail, .. }) => this.tiny_state.setup.read_error = Some(detail),
                Ok(_) => this.tiny_state.setup.read_error = Some(crate::client::OTHER_ANSWER.to_owned()),
                Err(err) => this.tiny_state.setup.read_error = Some(crate::client::trouble_words("tiny", &err)),
            }
            cx.notify();
        });
    }

    fn tiny_setup_loaded(&mut self, setup: TinySetup, prompt: bool) {
        let ask_now = prompt && self.tiny_state.community.as_ref().is_some_and(|community| tiny_setup::asks_now(community, &setup, self.tiny_state.setup.put_off));
        let state = &mut self.tiny_state.setup;
        // What the owner has already picked stays; a form they have not touched follows the server.
        let touched = state.data.as_ref().is_some_and(|data| state.form.answers(data));
        if !touched {
            state.form = Form::starting(&setup);
        }
        // Another device answered while this screen was up.
        if !setup.needed {
            state.prompt = false;
        }
        if ask_now {
            state.prompt = true;
            state.customizing = false;
        }
        state.data = Some(setup);
    }

    // What the owner does.

    fn tiny_setup_pick_preset(&mut self, id: &str, cx: &mut Context<Self>) {
        let state = &mut self.tiny_state.setup;
        let Some(setup) = state.data.as_ref() else {
            return;
        };
        if state.form.pick_preset(setup, id) {
            state.touched();
        }
        cx.notify();
    }

    fn tiny_setup_pick_option(&mut self, choice: &str, option: &str, cx: &mut Context<Self>) {
        let state = &mut self.tiny_state.setup;
        let Some(setup) = state.data.as_ref() else {
            return;
        };
        if state.form.pick_option(setup, choice, option) {
            state.touched();
        }
        cx.notify();
    }

    fn tiny_setup_toggle_erase(&mut self, cx: &mut Context<Self>) {
        let state = &mut self.tiny_state.setup;
        state.form.erase_emails = !state.form.erase_emails;
        state.touched();
        cx.notify();
    }

    fn tiny_setup_toggle_device_handoff(&mut self, cx: &mut Context<Self>) {
        let state = &mut self.tiny_state.setup;
        if let Some(on) = state.form.device_handoff {
            state.form.device_handoff = Some(!on);
            state.touched();
            cx.notify();
        }
    }

    /// Changes the rules for a new password in the form.
    fn tiny_setup_password_rules(&mut self, change: impl FnOnce(&mut Form), cx: &mut Context<Self>) {
        let state = &mut self.tiny_state.setup;
        change(&mut state.form);
        state.touched();
        cx.notify();
    }

    /// "Change" on the Privacy page.
    pub(super) fn tiny_privacy_change(&mut self, cx: &mut Context<Self>) {
        self.tiny_state.setup.changing = true;
        cx.notify();
    }

    fn tiny_setup_toggle_customize(&mut self, cx: &mut Context<Self>) {
        let state = &mut self.tiny_state.setup;
        state.customizing = !state.customizing;
        cx.notify();
    }

    /// "Later": the first-run screen goes, and comes again the next time this server is opened.
    pub(super) fn tiny_setup_later(&mut self, cx: &mut Context<Self>) {
        let state = &mut self.tiny_state.setup;
        state.prompt = false;
        state.put_off = true;
        cx.notify();
    }

    /// Sends the form, or "Keep what I have". Nothing is applied until this.
    fn tiny_setup_send(&mut self, what: Answer, cx: &mut Context<Self>) {
        let Some(account) = self.tiny_state.account.clone() else {
            return;
        };
        // "Switch anyway" was pressed: the owner has seen who would be locked out, so the server
        // is not asked to refuse for it first. `Form::apply_for` decides it.
        let steps = self.tiny_state.setup.data.as_ref().and_then(|setup| self.tiny_setup_steps(setup));
        let state = &mut self.tiny_state.setup;
        let Some(setup) = state.data.as_ref() else {
            return;
        };
        if state.sending {
            return;
        }
        let apply: TinySetupApply = match what {
            Answer::Keep => tiny_setup::keep(),
            // Only this answer carries it: the form keeps what the owner picked, nothing more.
            Answer::Form => state.form.apply_for(setup, steps.as_ref()),
        };
        state.sending = true;
        state.touched();
        state.send_epoch += 1;
        let epoch = state.send_epoch;
        let wanted = account.clone();
        if let Some(overlay) = self.tiny_state.settings.as_mut().filter(|overlay| overlay.page == SettingsPage::Privacy) {
            overlay.saving = true;
            overlay.error = None;
        }
        cx.notify();
        self.off_thread(cx, move || ask(&Request::TinySetupApply { account, apply }), move |this, answer, cx| {
            if this.tiny_state.setup.send_epoch != epoch || this.tiny_state.account.as_ref() != Some(&wanted) {
                return;
            }
            this.tiny_setup_answered(wanted, answer, cx);
        });
    }

    fn tiny_setup_answered(&mut self, account: protocol::AccountKey, answer: std::io::Result<Response>, cx: &mut Context<Self>) {
        self.tiny_state.setup.sending = false;
        match answer {
            Ok(Response::TinySetupApplied { applied }) => {
                // The server is the source of truth: what it holds is read again, and this window
                // keeps nothing of the answer but the words it shows once.
                let state = &mut self.tiny_state.setup;
                state.prompt = false;
                state.put_off = false;
                state.changing = false;
                state.reset_form();
                self.toast(Some(("icons/check.svg", theme::text_soft())), tiny_setup::applied_words(&applied), cx);
                self.tiny_settings_saved(cx);
                self.fetch(account, None, cx);
                self.tiny_setup_read(false, cx);
            }
            Ok(Response::TinySetupRefused { refusal }) => {
                self.tiny_state.setup.refusal = Some(refusal);
                self.tiny_settings_unsaved();
            }
            Ok(Response::Error { detail, .. }) => self.tiny_setup_failed(detail),
            Ok(_) => self.tiny_setup_failed(crate::client::OTHER_ANSWER.to_owned()),
            Err(err) => self.tiny_setup_failed(crate::client::trouble_words("tiny", &err)),
        }
        cx.notify();
    }

    /// Said under the form; on Server Settings it is also in the bar that holds Save.
    fn tiny_setup_failed(&mut self, detail: String) {
        self.tiny_settings_failed(&detail);
        self.tiny_state.setup.error = Some(detail);
    }

    fn tiny_setup_remedy(&mut self, remedy: Remedy, cx: &mut Context<Self>) {
        match remedy {
            Remedy::AddPasskey => self.tiny_passkey_link(LinkFrom::Setup, cx),
            Remedy::DoItAnyway => {
                self.tiny_state.setup.form.allow_lockout = true;
                self.tiny_setup_send(Answer::Form, cx);
            }
        }
    }

    /// The owner has added a passkey (or says so): what the server counts is read again.
    fn tiny_setup_check_again(&mut self, cx: &mut Context<Self>) {
        let state = &mut self.tiny_state.setup;
        state.link_note = None;
        state.refusal = None;
        self.tiny_setup_read(false, cx);
        cx.notify();
    }

    /// "Reset a member's sign-in…": the same modal with nobody ticked, for someone who lost their
    /// passkey or forgot their password.
    pub(super) fn tiny_setup_reset_links(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.tiny_open_modal(Modal::PasskeyLinks { picked: Vec::new(), links: Vec::new(), busy: false, error: None }, window, cx);
    }

    /// "Send links…": the modal opens with every member who could not sign in under the choice
    /// picked ticked.
    fn tiny_setup_open_links(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(setup) = self.tiny_state.setup.data.as_ref() else {
            return;
        };
        let me = self.tiny_state.community.as_ref().map(|community| community.me.as_str()).unwrap_or_default();
        let picked = setup.members.iter().filter(|member| tiny_setup::lacks(member, &self.tiny_state.setup.form.picked.sign_in_methods) && member.user_id != me).map(|member| member.user_id.clone()).collect();
        self.tiny_open_modal(Modal::PasskeyLinks { picked, links: Vec::new(), busy: false, error: None }, window, cx);
    }

    /// A member ticked or not, before the links are made.
    pub(super) fn tiny_setup_tick_link(&mut self, user_id: &str, cx: &mut Context<Self>) {
        if let Some(Modal::PasskeyLinks { picked, links, busy: false, error: None }) = self.tiny_state.modal.as_mut() {
            if links.is_empty() {
                match picked.iter().position(|id| id == user_id) {
                    Some(at) => {
                        picked.remove(at);
                    }
                    None => picked.push(user_id.to_owned()),
                }
                cx.notify();
            }
        }
    }

    /// "Make links": one link for each member ticked. They are held only by the modal, which
    /// drops them when it closes; an answer that comes after it closed is dropped too.
    pub(super) fn tiny_setup_make_links(&mut self, cx: &mut Context<Self>) {
        let Some(account) = self.tiny_state.account.clone() else {
            return;
        };
        let Some(Modal::PasskeyLinks { picked, busy, error, .. }) = self.tiny_state.modal.as_mut() else {
            return;
        };
        if *busy || picked.is_empty() {
            return;
        }
        *busy = true;
        *error = None;
        let user_ids = picked.clone();
        let wanted = account.clone();
        cx.notify();
        self.off_thread(cx, move || ask(&Request::TinySetupClaimLinks { account, user_ids }), move |this, answer, cx| {
            if this.tiny_state.account.as_ref() != Some(&wanted) {
                return;
            }
            let Some(Modal::PasskeyLinks { links, busy: busy @ true, error, .. }) = this.tiny_state.modal.as_mut() else {
                return;
            };
            *busy = false;
            match answer {
                Ok(Response::TinyClaimLinks { links: made }) if !made.is_empty() => *links = made,
                Ok(Response::TinyClaimLinks { .. }) => *error = Some("The server made no links.".to_owned()),
                Ok(Response::Error { detail, .. }) => *error = Some(detail),
                Ok(_) => *error = Some(crate::client::OTHER_ANSWER.to_owned()),
                Err(err) => *error = Some(crate::client::trouble_words("tiny", &err)),
            }
            cx.notify();
        });
    }

    // What Server Settings › Privacy asks of it.

    /// The page comes on show: an owner's is the server's outline, read if it is not held.
    pub(super) fn tiny_privacy_enter(&mut self, cx: &mut Context<Self>) {
        let held = &self.tiny_state.setup;
        if held.data.is_none() && !held.reading && self.tiny_state.community.as_ref().is_some_and(tiny_setup::may_choose) {
            self.tiny_setup_read(false, cx);
        }
    }

    pub(super) fn tiny_privacy_reset(&mut self) {
        self.tiny_state.setup.reset_form();
    }

    pub(super) fn tiny_privacy_dirty(&self) -> bool {
        self.tiny_state.community.as_ref().is_some_and(tiny_setup::may_choose) && self.tiny_state.setup.dirty()
    }

    pub(super) fn tiny_privacy_save(&mut self, cx: &mut Context<Self>) {
        self.tiny_setup_send(Answer::Form, cx);
    }

    /// "Keep what I have", from the page: an empty answer, and setup is done.
    pub(super) fn tiny_privacy_keep(&mut self, cx: &mut Context<Self>) {
        self.tiny_setup_send(Answer::Keep, cx);
    }

    /// Reads the outline again, from "Try again".
    pub(super) fn tiny_privacy_reread(&mut self, cx: &mut Context<Self>) {
        self.tiny_setup_read(false, cx);
        cx.notify();
    }

    // What is drawn.

    /// The community's name for its sign-in provider, for words that name it.
    fn tiny_setup_provider(&self) -> String {
        match self.tiny_state.community.as_ref().map(|community| provider_words(&community.provider)) {
            Some((name, false)) => name,
            _ => "the sign-in provider".to_owned(),
        }
    }

    /// What stands between the owner and the sign-in method the form picked.
    fn tiny_setup_steps(&self, setup: &TinySetup) -> Option<Checklist> {
        tiny_setup::checklist(setup, &self.tiny_state.setup.form, &self.tiny_setup_provider())
    }

    /// The button that sends the form, on the first-run screen and in the Privacy page's
    /// unsaved-changes bar: "Switch anyway", and dangerous, when the owner's own step is done and
    /// members would be locked out.
    pub(super) fn tiny_setup_apply_button(&self, setup: &TinySetup) -> (SharedString, ButtonKind) {
        let state = &self.tiny_state.setup;
        if self.tiny_setup_steps(setup).is_some_and(|steps| steps.anyway) {
            return ("Switch anyway".into(), ButtonKind::Danger);
        }
        if !state.prompt {
            return ("Save changes".into(), ButtonKind::Primary);
        }
        let label = match state.form.preset.as_deref().and_then(|id| setup.presets.iter().find(|preset| preset.id == id)) {
            Some(preset) if !state.customizing => format!("Use {}", preset.title).into(),
            _ => "Apply".into(),
        };
        (label, ButtonKind::Primary)
    }

    /// The steps for the sign-in method picked, drawn under it: each done or still open, with
    /// what the owner can press for it. `None` when it is not a switch, or nothing is in the way.
    fn tiny_setup_checklist(&self, prefix: &'static str, setup: &TinySetup, cx: &mut Context<Self>) -> Option<Div> {
        let steps = self.tiny_setup_steps(setup)?;
        if steps.steps.is_empty() {
            return None;
        }
        let linking = self.tiny_state.setup.linking;
        let mut list = card();
        for (ix, step) in steps.steps.iter().enumerate() {
            let (icon, tone) = match step.state {
                StepState::Done => ("icons/check.svg", theme::positive()),
                StepState::Open => ("icons/circle-alert.svg", theme::warning()),
            };
            let action = match step.action {
                Some(Action::AddPasskey) if linking => Some(button_disabled(tiny_setup::remedy_label(Remedy::AddPasskey)).into_any_element()),
                Some(Action::AddPasskey) => Some(
                    button(SharedString::from(format!("{prefix}-step-passkey")), ButtonKind::Secondary, tiny_setup::remedy_label(Remedy::AddPasskey))
                        .on_click(cx.listener(|this, _, _, cx| this.tiny_passkey_link(LinkFrom::Setup, cx)))
                        .into_any_element(),
                ),
                Some(Action::SetPassword) if linking => Some(button_disabled("Set a password for me").into_any_element()),
                Some(Action::SetPassword) => Some(
                    button(SharedString::from(format!("{prefix}-step-password")), ButtonKind::Secondary, "Set a password for me")
                        .on_click(cx.listener(|this, _, _, cx| this.tiny_passkey_link(LinkFrom::Setup, cx)))
                        .into_any_element(),
                ),
                Some(Action::SendLinks) => Some(
                    button(SharedString::from(format!("{prefix}-step-links")), ButtonKind::Secondary, "Send links…")
                        .on_click(cx.listener(|this, _, window, cx| this.tiny_setup_open_links(window, cx)))
                        .into_any_element(),
                ),
                // The client cannot sign in through the provider for them: the words say to.
                Some(Action::SignInWithProvider) | None => None,
            };
            list = list.child(
                div()
                    .px(px(14.))
                    .py(px(10.))
                    .min_h(px(48.))
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .when(ix > 0, |row| row.border_t_1().border_color(theme::hairline()))
                    .child(glyph(icon, 16., tone))
                    .child(div().flex_1().min_w_0().whitespace_normal().type_ui().text_color(theme::text()).child(step.words.clone()))
                    .children(action),
            );
        }
        Some(list)
    }

    /// The form both the first-run screen and the Privacy page draw: the two presets, Customize
    /// with each choice and option, the facts that always hold, what a choice would touch and the
    /// switch for erasing the addresses on file, and what the server said no to. `prefix` names
    /// the elements, so the same form can be on two screens.
    pub(super) fn tiny_setup_form(&self, prefix: &'static str, presets_label: &'static str, setup: &TinySetup, cx: &mut Context<Self>) -> Div {
        let state = &self.tiny_state.setup;
        let form = &state.form;
        let id = |part: &str, ix: usize| SharedString::from(format!("{prefix}-{part}-{ix}"));
        let mut body = div().w_full().flex().flex_col().gap(px(24.));

        // The presets: the main choice.
        let mut presets = section(presets_label).gap(px(10.));
        for (ix, preset) in setup.presets.iter().enumerate() {
            let on = form.preset.as_deref() == Some(preset.id.as_str());
            let preset_id = preset.id.clone();
            let mut words = div().flex_1().min_w_0().flex().flex_col().gap(px(3.)).child(title(preset.title.clone()));
            // What each preset means is said on its card, so there is something to choose on.
            words = words.child(about(preset.summary.clone()));
            // Only an older server says a preset cannot be chosen: one line, in its words.
            if !preset.available && !preset.unavailable.is_empty() {
                words = words.child(div().truncate().type_small().text_color(theme::warning()).child(preset.unavailable.clone()));
            }
            let card = pick_card(id("preset", ix), on, preset.available).child(radio(on)).child(words);
            presets = presets.child(if preset.available { card.on_click(cx.listener(move |this, _, _, cx| this.tiny_setup_pick_preset(&preset_id, cx))) } else { card });
            // With the choices folded away, what the preset's sign-in method needs is said under it.
            if on && !state.customizing {
                presets = presets.children(self.tiny_setup_checklist(prefix, setup, cx));
            }
        }
        body = body.child(presets);

        // Customize: every choice with its options, as the server words them.
        let customizing = state.customizing;
        body = body.child(
            div().flex().child(
                button(SharedString::from(format!("{prefix}-customize")), ButtonKind::Secondary, if customizing { "Hide the choices" } else { "Customize" })
                    .on_click(cx.listener(|this, _, _, cx| this.tiny_setup_toggle_customize(cx))),
            ),
        );
        if customizing {
            let mut choices = div().w_full().flex().flex_col().gap(px(16.));
            for (cx_ix, choice) in setup.choices.iter().enumerate() {
                let mut card = div().w_full().flex().flex_col().gap(px(8.)).when(!choice.relevant, |card| card.opacity(0.6));
                card = card.child(div().flex().flex_col().gap(px(2.)).child(title(choice.title.clone())).child(about(choice.question.clone())));
                if !choice.relevant {
                    card = card.child(div().type_small().text_color(theme::text_faint()).child("This doesn't apply to this server."));
                }
                for (ix, option) in choice.options.iter().enumerate() {
                    let on = form.is_picked(&choice.id, &option.id);
                    let blocked = tiny_setup::blocked(setup, &option.needs);
                    let (choice_id, option_id) = (choice.id.clone(), option.id.clone());
                    let mut words = div().flex_1().min_w_0().flex().flex_col().gap(px(3.)).child(title(option.title.clone()));
                    if on {
                        words = words.child(about(option.effect.clone()));
                    }
                    // The sign-in method picked has its steps under it, the owner's passkey among them.
                    let steps = if on && choice.id == "sign_in_methods" { self.tiny_setup_checklist(prefix, setup, cx) } else { None };
                    if let Some(why) = blocked {
                        words = words.child(div().whitespace_normal().type_small().text_color(theme::warning()).child(why));
                    } else if on && steps.is_none() && tiny_setup::hint(setup, &option.needs) == Some(Hint::AddPasskey) {
                        let hint = div().whitespace_normal().type_small().text_color(theme::warning()).child(tiny_setup::ADD_PASSKEY_WORDS);
                        let add = if state.linking {
                            button_disabled(tiny_setup::remedy_label(Remedy::AddPasskey)).into_any_element()
                        } else {
                            button(SharedString::from(format!("{prefix}-hint-link")), ButtonKind::Secondary, tiny_setup::remedy_label(Remedy::AddPasskey))
                                .on_click(cx.listener(|this, _, _, cx| this.tiny_passkey_link(LinkFrom::Setup, cx)))
                                .into_any_element()
                        };
                        words = words.child(hint).child(div().mt(px(4.)).flex().child(add));
                    }
                    let row = pick_card(id(&format!("choice{cx_ix}"), ix), on, blocked.is_none()).child(radio(on)).child(words);
                    card = card.child(if blocked.is_none() { row.on_click(cx.listener(move |this, _, _, cx| this.tiny_setup_pick_option(&choice_id, &option_id, cx))) } else { row });
                    card = card.children(steps);
                }
                choices = choices.child(card);
            }
            body = body.child(choices);
        }

        // What always holds, what a choice would touch and the switch for erasing the addresses on
        // file: with the choices, so the first screen stays two cards.
        if customizing && !setup.always.is_empty() {
            let mut always = div().w_full().flex().flex_col().gap(px(8.));
            for line in &setup.always {
                always = always.child(aside("icons/info.svg", theme::text_faint(), line.clone()));
            }
            body = body.child(always);
        }

        // What a choice would touch, before the owner commits, and the one thing it can erase.
        let counts = tiny_setup::counts_words(setup);
        let erasable = setup.counts.emails_stored > 0;
        if customizing && (!counts.is_empty() || erasable) {
            let mut touch = section("What this touches").gap(px(8.));
            for line in counts {
                touch = touch.child(div().whitespace_normal().type_ui().text_color(theme::text()).child(line));
            }
            if erasable {
                let on = form.erase_emails;
                touch = touch.child(
                    div()
                        .id(SharedString::from(format!("{prefix}-erase")))
                        .mt(px(4.))
                        .flex()
                        .items_start()
                        .gap(px(10.))
                        .cursor_pointer()
                        .on_click(cx.listener(|this, _, _, cx| this.tiny_setup_toggle_erase(cx)))
                        .child(div().mt(px(2.)).child(check_box(SharedString::from(format!("{prefix}-erase-box")), Some(on), true)))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap(px(2.))
                                .child(title(tiny_setup::ERASE_LABEL))
                                .child(div().whitespace_normal().type_small().text_color(if on { theme::danger() } else { theme::text_soft() }).child(tiny_setup::ERASE_WARNING)),
                        ),
                );
            }
            body = body.child(touch);
        }

        // What a new password must be, while the choice picked takes passwords.
        if let Some(rules) = form.password_rules.filter(|_| (!state.prompt || customizing) && tiny_setup::takes_password(&form.picked.sign_in_methods)) {
            let step = |part: &str, icon: &'static str, words: &'static str, by: i8, cx: &mut Context<Self>| {
                div()
                    .id(SharedString::from(format!("{prefix}-{part}")))
                    .size(px(if phone::active() { tokens::TOUCH } else { 28. }))
                    .tab_index(0)
                    .focus_visible(|style| style.shadow(theme::focus_ring_inset()))
                    .rounded(px(theme::R_CONTROL))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .role(gpui::Role::Button)
                    .aria_label(words)
                    .hover(|style| style.bg(theme::hover()))
                    .child(glyph(icon, 14., theme::text_soft()))
                    .on_click(cx.listener(move |this, _, _, cx| this.tiny_setup_password_rules(|form| form.step_length(by), cx)))
            };
            let length = format!("{} characters", rules.min_length);
            let mut passwords = section("Password rules").gap(px(8.)).child(about("For the next password someone sets. Passwords already set keep working.")).child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(2.))
                    .child(div().flex_1().min_w_0().child(title("Shortest password")))
                    .child(step("shorter", "icons/minus.svg", "Shorter", -1, cx))
                    .child(spoken(gpui::Role::Status, length.clone()).min_w(px(96.)).flex_none().flex().justify_center().type_ui().font_weight(theme::MEDIUM).child(length))
                    .child(step("longer", "icons/plus.svg", "Longer", 1, cx)),
            );
            let needs: [(&str, &'static str, bool, fn(&mut TinyPasswordRules)); 3] = [
                ("mixed", "Upper and lower case letters", rules.mixed_case, |rules| rules.mixed_case = !rules.mixed_case),
                ("number", "A number", rules.number, |rules| rules.number = !rules.number),
                ("symbol", "A symbol", rules.symbol, |rules| rules.symbol = !rules.symbol),
            ];
            for (part, words, on, flip) in needs {
                passwords = passwords.child(
                    div()
                        .id(SharedString::from(format!("{prefix}-password-{part}")))
                        .flex()
                        .items_center()
                        .gap(px(10.))
                        .when(phone::active(), |row| row.min_h(px(tokens::TOUCH)))
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| this.tiny_setup_password_rules(|form| form.password_rules.iter_mut().for_each(flip), cx)))
                        .child(check_box(SharedString::from(format!("{prefix}-password-{part}-box")), Some(on), true).aria_label(words))
                        .child(title(words)),
                );
            }
            body = body.child(passwords);
        }

        if (!state.prompt || customizing) && setup.device_handoff.is_some()
            && form.device_handoff.is_some()
        {
            let handoff = form.device_handoff.unwrap_or(true);
            let transfer = section("Device transfer").gap(px(8.)).child(
                div()
                    .id(SharedString::from(format!("{prefix}-handoff")))
                    .flex()
                    .items_start()
                    .gap(px(10.))
                    .cursor_pointer()
                    .on_click(cx.listener(|this, _, _, cx| this.tiny_setup_toggle_device_handoff(cx)))
                    .child(div().mt(px(2.)).child(check_box(
                        SharedString::from(format!("{prefix}-handoff-box")),
                        Some(handoff),
                        true,
                    )))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .child(title("Allow device sign-in handoff"))
                            .child(
                                div()
                                    .whitespace_normal()
                                    .type_small()
                                    .text_color(theme::text_soft())
                                    .child("Let signed-in members transfer their session to a new device without signing in again."),
                            ),
                    ),
            );
            body = body.child(transfer);
        }

        // What the server said no to, and what can be done.
        if let Some(refusal) = &state.refusal {
            body = body.child(self.tiny_setup_refusal(prefix, refusal, cx));
        }
        if let Some(detail) = &state.error {
            body = body.child(aside("icons/circle-alert.svg", theme::danger(), detail.clone()));
        }
        // What came of asking for a passkey link, with a way to read what the server counts again.
        if let Some(note) = &state.link_note {
            body = body.child(
                div().w_full().flex().flex_col().gap(px(10.)).child(aside("icons/info.svg", theme::text_faint(), note.clone())).child(
                    div().flex().child(
                        button(SharedString::from(format!("{prefix}-check")), ButtonKind::Secondary, "Check again").on_click(cx.listener(|this, _, _, cx| this.tiny_setup_check_again(cx))),
                    ),
                ),
            );
        }
        body
    }

    fn tiny_setup_refusal(&self, prefix: &'static str, refusal: &TinySetupRefusal, cx: &mut Context<Self>) -> Div {
        let state = &self.tiny_state.setup;
        let panel = div().w_full().flex().flex_col().gap(px(10.)).child(aside("icons/triangle-alert.svg", theme::warning(), tiny_setup::refusal_words(refusal, &self.tiny_setup_provider())));
        let mut actions = div().flex().gap(px(8.));
        if let Some(remedy) = tiny_setup::remedy(refusal) {
            let label = tiny_setup::remedy_label(remedy);
            let busy = state.sending || (remedy == Remedy::AddPasskey && state.linking);
            actions = actions.child(if busy {
                button_disabled(label).into_any_element()
            } else {
                button(SharedString::from(format!("{prefix}-remedy")), if remedy == Remedy::DoItAnyway { ButtonKind::Danger } else { ButtonKind::Primary }, label)
                    .on_click(cx.listener(move |this, _, _, cx| this.tiny_setup_remedy(remedy, cx)))
                    .into_any_element()
            });
        }
        panel.child(actions)
    }

    /// The first-run screen: a full-window page over the server, as Server Settings is, so it has
    /// the room to say what each choice does. "Later" and Escape put it away.
    pub(super) fn tiny_setup_overlay(&self, page: &Page, cx: &mut Context<Self>) -> AnyElement {
        let state = &self.tiny_state.setup;
        let Some(setup) = state.data.as_ref() else {
            return div().into_any_element();
        };
        let heading = div()
            .flex()
            .flex_col()
            .gap(px(6.))
            .child(div().type_headline().text_color(theme::text()).child(format!("Set up {}", page.name)))
            .child(about("Choose what this server keeps about its members. You can change it later in Server Settings › Privacy."));
        let (apply_label, apply_kind) = self.tiny_setup_apply_button(setup);
        let apply = if state.sending {
            button_disabled("Applying…").into_any_element()
        } else if !state.form.answers(setup) {
            button_disabled(apply_label).into_any_element()
        } else {
            button("tiny-setup-apply", apply_kind, apply_label).on_click(cx.listener(|this, _, _, cx| this.tiny_setup_send(Answer::Form, cx))).into_any_element()
        };
        let keep = if state.sending {
            button_disabled("Keep what I have").into_any_element()
        } else {
            button("tiny-setup-keep", ButtonKind::Secondary, "Keep what I have").on_click(cx.listener(|this, _, _, cx| this.tiny_setup_send(Answer::Keep, cx))).into_any_element()
        };
        let footer = div()
            .flex_none()
            .w_full()
            .px(px(40.))
            .py(px(14.))
            .border_t_1()
            .border_color(theme::hairline())
            .bg(theme::sidebar())
            .flex()
            .justify_center()
            .child(
                div()
                    .w_full()
                    .max_w(px(680.))
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(button("tiny-setup-later", ButtonKind::Ghost, "Later").on_click(cx.listener(|this, _, _, cx| this.tiny_setup_later(cx))))
                    .child(div().flex_1())
                    .child(keep)
                    .child(apply),
            );
        div()
            .id("tiny-setup")
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .bg(theme::canvas())
            .occlude()
            .flex()
            .flex_col()
            .font_family(theme::FONT)
            .text_color(theme::text())
            .child(
                // Main's scrollbar frame, on the screen's own handle so a shot can scroll it (`--tiny-scroll`).
                div().flex_1().min_h_0().child(crate::gui::components::scroll::scroll_frame("tiny-setup-scroll-frame", state.scroll.clone(), div().id("tiny-setup-scroll").size_full().min_h_0().w_full().overflow_y_scroll().track_scroll(&state.scroll).flex().flex_col().items_center().child(
                    div().w_full().max_w(px(760.)).px(px(40.)).pt(px(64.)).pb(px(32.)).flex().flex_col().gap(px(28.)).child(heading).child(self.tiny_setup_form("tiny-setup", "Start from", setup, cx)),
                ))),
            )
            .child(footer)
            .into_any_element()
    }
}

/// The outline a server with passkeys and one sign-in provider would send, with an owner who has
/// no passkey yet and three of its eight members who have none, for `--tiny-setup`. As the server
/// sends it, the owner is not in `members` nor in its counts; their own state is `owner_has_*`.
#[cfg(feature = "gui-shot")]
const SHOT_OUTLINE: &str = r#"{
  "needed": true, "completed_at": null,
  "current": {"provider_profile": "full", "activity_visibility": "everyone", "sign_in_methods": "provider"},
  "deployment": {"passkeys": true, "sso": true},
  "counts": {"members": 8, "members_without_passkey": 3, "emails_stored": 8, "owner_has_passkey": false, "members_without_provider": 0, "owner_has_provider": true},
  "members": [
    {"user_id": "halvard", "display_name": "Halvard Eide", "passkey": true, "provider": true},
    {"user_id": "ana", "display_name": "Ana Ruiz", "passkey": false, "provider": true},
    {"user_id": "dayo", "display_name": "Dayo Adeyemi", "passkey": true, "provider": true},
    {"user_id": "mei", "display_name": "Mei Tanaka", "passkey": false, "provider": true},
    {"user_id": "jonas", "display_name": "Jonas Berg", "passkey": true, "provider": true},
    {"user_id": "priya", "display_name": "Priya Nair", "passkey": true, "provider": true},
    {"user_id": "tomas", "display_name": "Tomás Silva", "passkey": false, "provider": true},
    {"user_id": "lena", "display_name": "Lena Fischer", "passkey": true, "provider": true}
  ],
  "presets": [
    {"id": "convenience", "title": "Convenience", "summary": "Easiest to run, and how the server worked before this setup. Names and email addresses from sign-in are kept, everyone sees when others were last online, and members sign in through the provider.",
     "choices": {"provider_profile": "full", "activity_visibility": "everyone", "sign_in_methods": "provider"}, "available": true},
    {"id": "privacy", "title": "Privacy", "summary": "Keeps the least about members. Nothing is kept from a sign-in provider, nobody's last-online time is recorded, and members sign in with passkeys only.",
     "choices": {"provider_profile": "none", "activity_visibility": "nobody", "sign_in_methods": "passkey"}, "available": true}
  ],
  "choices": [
    {"id": "provider_profile", "title": "What to keep from a sign-in provider", "question": "When someone first joins through the sign-in provider, what should the server keep from their account there?", "relevant": true,
     "options": [
       {"id": "full", "title": "Name and email address", "effect": "Keeps the name and email address the provider gives. People who manage the server can see members' email addresses."},
       {"id": "name", "title": "Name only", "effect": "Keeps the name and never an email address."},
       {"id": "none", "title": "Nothing", "effect": "Keeps neither. New members start as \u201cMember\u201d and choose their own name."}]},
    {"id": "activity_visibility", "title": "Who sees when members were last online", "question": "Should members, or only admins, see when someone was last online and how they joined (by invite or through a group)?", "relevant": true,
     "options": [
       {"id": "everyone", "title": "Every member", "effect": "Everyone sees when others were last online and how they joined."},
       {"id": "admins", "title": "Admins only", "effect": "Only people who manage the server see it."},
       {"id": "nobody", "title": "Nobody", "effect": "The server stops recording when anyone was last online and clears what it has. No one sees how a member joined."}]},
    {"id": "sign_in_methods", "title": "How members sign in", "question": "Which ways of signing in should the server accept?", "relevant": true,
     "options": [
       {"id": "provider", "title": "Through Pocket ID only", "effect": "Members sign in through Pocket ID and nothing else. A passkey alone does not get in.", "needs": ["owner_has_provider"]},
       {"id": "any", "title": "Passkeys, or through Pocket ID", "effect": "Members sign in with a passkey, or through Pocket ID."},
       {"id": "passkey", "title": "Passkeys only", "effect": "Members sign in with a passkey and nothing else. People who only have a Pocket ID account cannot sign in until you give them a link to add a passkey. Sessions already open carry on.", "needs": ["passkeys", "owner_has_passkey"]}]}
  ],
  "always": ["There are no usernames. A member has a display name, which is not unique, and signs in with a passkey or through the sign-in provider.", "The server sends no analytics or crash reports anywhere."]
}"#;

#[cfg(feature = "gui-shot")]
impl Shell {
    /// `--tiny-setup first|custom|refused|checklist|links|privacy|change|change-anyway|member`: the first-run
    /// screen (`custom` with Privacy picked and the choices open, `refused` after a refusal,
    /// `checklist` with what switching to passkeys needs under the sign-in choice, `links` with
    /// two passkey links made over it), Server Settings › Privacy as an owner reads it (`change-anyway`
    /// with Privacy picked by an owner who has a passkey, so Save reads "Switch anyway"), or as a
    /// member does, over a made-up outline. Nothing is asked of a server.
    pub(super) fn tiny_shot_setup(&mut self, how: &str, window: &mut gpui::Window, cx: &mut Context<Self>) {
        let owner = how != "member";
        let first = matches!(how, "first" | "custom" | "refused" | "checklist" | "links");
        let Some(community) = self.tiny_state.community.as_mut() else {
            return;
        };
        community.capabilities.features.push(protocol::TINY_FEATURE_FIRST_RUN_SETUP.to_owned());
        community.provider = "Pocket ID".into();
        if owner {
            community.access = Some(protocol::TinyAccess { owner: true, ..community.access.clone().unwrap_or_default() });
        }
        if let Some(server) = community.server.as_mut() {
            server.provider_profile = if how == "member" { "name".into() } else { "full".into() };
            server.activity_visibility = if how == "member" { "admins".into() } else { "everyone".into() };
            server.sign_in_methods = if how == "member" { "passkey".into() } else { "provider".into() };
            server.setup_completed_at = if first { String::new() } else { "2026-10-30T09:00:00Z".into() };
        }
        let mut setup: TinySetup = serde_json::from_str(SHOT_OUTLINE).expect("the outline reads");
        setup.needed = first;
        // Switch anyway is offered only once the owner's own step is done: here they have a
        // passkey, and three members still have none.
        if how == "change-anyway" {
            setup.counts.owner_has_passkey = true;
        }
        let state = &mut self.tiny_state.setup;
        state.form = Form::starting(&setup);
        state.changing = matches!(how, "change" | "change-anyway");
        if matches!(how, "custom" | "refused" | "checklist" | "links") {
            state.form.pick_preset(&setup, "privacy");
            state.customizing = matches!(how, "custom" | "checklist" | "links");
        }
        if how == "refused" {
            state.refusal = Some(TinySetupRefusal::MembersWithoutPasskey { count: setup.counts.members_without_passkey });
        }
        let made: Vec<protocol::TinyClaimLink> = setup
            .members
            .iter()
            .filter(|member| !member.passkey)
            .take(2)
            .zip(["Hq7tW2mXc9LbR4pZ", "Vn3sK8dYf1QaJ6uE"])
            .map(|(member, token)| protocol::TinyClaimLink { user_id: member.user_id.clone(), display_name: member.display_name.clone(), url: format!("https://premier.example/claim/{token}") })
            .collect();
        state.data = Some(setup);
        state.prompt = first;
        if how == "links" {
            self.tiny_setup_open_links(window, cx);
            if let Some(Modal::PasskeyLinks { links, .. }) = self.tiny_state.modal.as_mut() {
                *links = made;
            }
        }
        if !first {
            self.tiny_open_settings(super::settings::Page::Privacy, None, window, cx);
        }
        // Opening Server Settings puts the form back, so Privacy is picked after it.
        if how == "change-anyway" {
            let state = &mut self.tiny_state.setup;
            if let Some(setup) = state.data.as_ref() {
                state.form.pick_preset(setup, "privacy");
            }
        }
    }
}
