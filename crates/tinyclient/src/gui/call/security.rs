//! How a Tiny call is protected (`Call::security`): the call header's security indicator, and
//! the panel it opens. It is the one slot where a call says how it is protected, and every call
//! header asks this file, so it is drawn the same everywhere it appears:
//!
//! - the dock's title row, at its right, beside the call health bars (`dock.rs`),
//! - the compact "Voice connected" bar of a Tiny server's column (`dock.rs`),
//! - a Tiny channel's top bar, after its chips, while I am in that channel's call
//!   (`tiny/channel.rs`).
//!
//! Each place leaves room for a 24 × 24 element and draws nothing for a call that says nothing
//! about its protection. A Tiny server and a Discord call both fill it. The panel opens beside
//! the indicator that was clicked: over the dock's card, over the compact bar, or under the top bar.
//!
//! On a Tiny call the panel leads with four emojis derived from the call code: everyone in the
//! call sees the same four, so reading them out loud checks that you share one encrypted group.
//! Discord shows the voice privacy code instead, and a verification code for each person. A Go
//! Live leg has its own code. Pairwise numbers and what the server can still see sit under
//! "More about this call". Each other member can be marked verified.
//!
//! It never says more than holds. "End-to-end encrypted" and the green lock appear while mediad
//! says the group has keys, and also when you are the only person in the call: there is nobody
//! to finish a group with, and the panel says the microphone stays off until someone joins. A
//! call that is only encrypted to the server says so, and why. While other people are already
//! in the call and the keys are not ready, the clock stays. A key that changed since it was
//! verified, or someone in the encrypted group the server does not list in the call, turns the
//! lock into a warning.

use super::{in_call, Menu};
use crate::gui::components::place::{anchor, placed, Layer, Place as OverlayPlace};
use crate::gui::components::{glyph, tip};
use crate::gui::state::Shell;
use crate::gui::theme::{self, Type};
use gpui::{canvas, deferred, div, prelude::*, px, AnyElement, Context, Div, FontWeight, MouseButton, Rgba, Stateful, Window};
use protocol::{Call, CallSecurity, Request, SecureMember, SecurityMode, Trust};

/// Where the indicator is drawn: the panel it opens is placed by it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::gui) enum Place {
    #[default]
    Dock,
    TinyBar,
    TopBar,
}

/// What the indicator says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Badge {
    /// Only the people in the call hold the keys.
    EndToEnd,
    /// End to end is on, and nobody else is in the call yet, so there is no group to finish.
    Alone,
    /// Other people are in the call and the keys are not ready.
    Pending,
    /// Encrypted between each app and the server only.
    Transport,
    /// End to end, but a verified key changed or the group holds someone the call does not.
    Check,
    /// The server turned encryption off. Nothing is sent or played until the person chooses to
    /// carry on unencrypted, which a `required` call does not offer. Not the shield of
    /// `Transport`: that call carries on.
    Blocked,
}

/// Something in the encrypted group is not as it should be: a key changed since it was
/// verified, a member the server does not list in the call, or one person in it twice (the
/// server could add a key of its own under someone's name).
pub(super) fn alarming(security: &CallSecurity) -> bool {
    security.mode == SecurityMode::EndToEnd && security.members.iter().any(|member| suspect(security, member))
}

/// This member is a reason to look twice.
pub(super) fn suspect(security: &CallSecurity, member: &SecureMember) -> bool {
    member.trust == Trust::Changed || member.user_id.is_empty() || twice(security, member)
}

/// The same person holds more than one place in the group.
fn twice(security: &CallSecurity, member: &SecureMember) -> bool {
    security.members.iter().filter(|other| other.user_id == member.user_id).count() > 1
}

pub(super) fn badge(security: &CallSecurity, alone: bool) -> Badge {
    match security.mode {
        SecurityMode::EndToEnd if alarming(security) => Badge::Check,
        SecurityMode::EndToEnd => Badge::EndToEnd,
        // One person has nobody to exchange keys with. The clock would sit there until someone
        // joined, which reads as encryption being stuck.
        SecurityMode::Pending if alone => Badge::Alone,
        SecurityMode::Pending => Badge::Pending,
        SecurityMode::Transport => Badge::Transport,
        SecurityMode::Blocked => Badge::Blocked,
    }
}

pub(super) fn badge_words(badge: Badge) -> &'static str {
    match badge {
        Badge::EndToEnd | Badge::Alone => "End-to-end encrypted",
        Badge::Pending => "Setting up encryption…",
        Badge::Transport => "Encrypted to the server",
        Badge::Check => "Check security",
        Badge::Blocked => "Encryption was turned off",
    }
}

pub(super) fn badge_look(badge: Badge) -> (&'static str, Rgba) {
    match badge {
        Badge::EndToEnd | Badge::Alone => ("icons/lock.svg", theme::positive()),
        Badge::Pending => ("icons/clock.svg", theme::text_faint()),
        // Not a lock: the server could hear it. Not alarming either: it is what most calls are.
        Badge::Transport => ("icons/shield.svg", theme::text_faint()),
        Badge::Check | Badge::Blocked => ("icons/triangle-alert.svg", theme::warning()),
    }
}

/// Digits in groups of `size`, a space between: `12345 67890`.
pub(super) fn grouped(digits: &str, size: usize) -> String {
    let chars: Vec<char> = digits.chars().filter(|c| !c.is_whitespace()).collect();
    chars.chunks(size.max(1)).map(|chunk| chunk.iter().collect::<String>()).collect::<Vec<_>>().join(" ")
}

/// `grouped` in lines of `per_line` groups, for a narrow panel.
pub(super) fn grouped_lines(digits: &str, size: usize, per_line: usize) -> Vec<String> {
    let groups: Vec<String> = grouped(digits, size).split(' ').filter(|g| !g.is_empty()).map(str::to_owned).collect();
    groups.chunks(per_line.max(1)).map(|line| line.join(" ")).collect()
}

/// Four emojis from the call code (`protocol::safety_emojis`).
pub(super) fn call_emojis(code: &str) -> Vec<&'static str> {
    protocol::safety_emojis(code)
}

/// Verification emojis to show in the security panel: explicit emojis (Telegram's 333-emoji
/// table) when present, otherwise Tiny's digit-derived safety emojis.
pub(super) fn security_emojis(security: &CallSecurity) -> Vec<String> {
    if !security.emojis.is_empty() {
        return security.emojis.clone();
    }
    call_emojis(&security.code).into_iter().map(str::to_owned).collect()
}

/// Formats a Signal 60-digit safety number as 3 lines of 4 five-digit groups, or `None` when
/// the call is not a Signal E2EE call with a safety number.
pub(super) fn signal_safety_lines(call: &Call) -> Option<Vec<String>> {
    if call.conversation.network != protocol::Network::Signal {
        return None;
    }
    let security = call.security.as_ref()?;
    if security.mode != SecurityMode::EndToEnd || security.code.is_empty() {
        return None;
    }
    let lines = grouped_lines(&security.code, 5, 4);
    (!lines.is_empty()).then_some(lines)
}

/// Four verification emoji shown inline in the call header for a confirmed Telegram 1:1 E2EE call.
/// Returns `None` for non-Telegram calls, unconfirmed/non-E2EE calls, or group video chats.
pub(super) fn telegram_header_emojis(call: &Call) -> Option<String> {
    if call.conversation.network != protocol::Network::Telegram {
        return None;
    }
    let security = call.security.as_ref()?;
    if security.mode != SecurityMode::EndToEnd || security.emojis.len() != 4 {
        return None;
    }
    Some(security.emojis.join(" "))
}

/// A member's name as the call's roster has it. Someone the server does not list in the call
/// is said to be exactly that.
pub(super) fn member_name(call: &Call, user_id: &str) -> String {
    if user_id.is_empty() {
        return "Someone the server doesn't list".to_owned();
    }
    call.participants
        .iter()
        .find(|who| who.id == user_id)
        .map(|who| who.name.clone())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "Someone".to_owned())
}

fn first_name(name: &str) -> &str {
    name.split_whitespace().next().unwrap_or(name)
}

/// Headline and sentence for a Discord call. The privacy code is the group's, not four emojis.
pub(super) fn discord_line(security: &CallSecurity, alone: bool) -> (&'static str, &'static str) {
    match badge(security, alone) {
        Badge::EndToEnd | Badge::Alone => ("End-to-end encrypted", "Only people in this call can hear it. Discord cannot."),
        Badge::Pending => ("Setting up end-to-end encryption", "Your microphone waits until it's done. Discord cannot hear this call."),
        _ => summary(security, alone),
    }
}

/// The headline and the sentence under it.
pub(super) fn summary(security: &CallSecurity, alone: bool) -> (&'static str, &'static str) {
    match badge(security, alone) {
        Badge::EndToEnd => ("End-to-end encrypted", "Only people in this call can hear it."),
        Badge::Alone => ("End-to-end encrypted", "You're the only one in this call. Your microphone stays off until someone joins, so nothing you say reaches the server unlocked."),
        Badge::Check => ("Check who is in this call", "The call is end-to-end encrypted, but something about who holds its keys changed. Read below before you trust it."),
        Badge::Pending => ("Setting up end-to-end encryption", "Your microphone waits until it's done, so nothing you say reaches the server unlocked."),
        Badge::Transport => ("Encrypted to the server", "Encrypted between each app and the server. The server could hear this call."),
        Badge::Blocked if security.required && security.server_lacks => (
            "Call security check failed",
            "The conference state could not be verified, so nothing is sent or played. Leave the call.",
        ),
        Badge::Blocked if security.required => (
            "Encryption was turned off",
            "This call only goes on end-to-end encrypted, and the server turned encryption off, so nothing is sent or played. Leave the call.",
        ),
        Badge::Blocked => (
            "Encryption was turned off",
            "The server turned encryption off, so nothing is sent or played. Leave, or carry on knowing the server could hear the call.",
        ),
    }
}

/// The one button that turns a blocked call to clear.
pub(super) const CARRY_ON: &str = "Carry on without encryption";

/// A blocked call that may carry on unencrypted, if the person chooses. A `required` call may not:
/// the person's setting, an Incognito host, or a room that requires it.
pub(super) fn offers_carry_on(security: &CallSecurity) -> bool {
    security.mode == SecurityMode::Blocked && !security.required
}

/// Why a call is not end to end, one line each: only encrypted to the server, or blocked because
/// the server turned encryption off. For anything else there is nothing to explain.
pub(super) fn why_transport(call: &Call, security: &CallSecurity) -> Vec<String> {
    if !matches!(security.mode, SecurityMode::Transport | SecurityMode::Blocked) {
        return Vec::new();
    }
    if security.server_lacks {
        return vec!["This server doesn't support end-to-end encrypted calls.".to_owned()];
    }
    if security.unsupported.is_empty() {
        return vec!["Someone in this call uses an app that can't encrypt end to end.".to_owned()];
    }
    security
        .unsupported
        .iter()
        .map(|user| format!("{}'s app can't encrypt end to end.", first_name(&member_name(call, user))))
        .collect()
}

/// What a member's row says about their key.
pub(super) fn trust_words(member: &SecureMember) -> &'static str {
    // Comparing the call code does not find them: they hold this call's keys like anyone else.
    if member.user_id.is_empty() {
        return "Holds this call's keys but isn't in the call's list. Leave if nobody knows who it is.";
    }
    match member.trust {
        Trust::Verified => "Verified",
        Trust::Unverified => "Not verified",
        Trust::Changed => "Key changed",
    }
}

/// The loud line under a member whose verified key changed.
pub(super) fn changed_warning(call: &Call, member: &SecureMember) -> Option<String> {
    (member.trust == Trust::Changed).then(|| {
        let name = member_name(call, &member.user_id);
        format!("{name}'s key changed since you verified it. Verify again before trusting this call.")
    })
}

/// What the server can still see while it cannot hear.
const SERVER_SEES: [&str; 4] = [
    "Who is in the call, and when",
    "Who is speaking and how loud, for the speaking ring",
    "Roughly how much audio each person sends",
    "Network addresses",
];

fn label(text: &str) -> Div {
    div()
        .type_micro()
        .text_color(theme::text_faint())
        .child(text.to_owned())
}

fn words(text: String, color: Rgba) -> Div {
    div().type_small().text_color(color).child(text)
}

fn digits(lines: Vec<String>) -> Div {
    div()
        .flex()
        .flex_col()
        .type_code()
        .text_color(theme::text())
        .children(lines.into_iter().map(|line| div().child(line)))
}

impl Shell {
    /// The call header's security indicator at `place`, or nothing for a call that says nothing
    /// about its protection. 24 × 24, as the call health bars beside it.
    pub(in crate::gui) fn call_security(&self, call: &Call, place: Place, cx: &mut Context<Self>) -> Option<AnyElement> {
        self.call_security_in(call, place, None, cx)
    }

    /// Same as [`Self::call_security`], placing the popover through `placed(..., Layer::Popover, window, ...)`
    /// anchored to captured indicator bounds when `window` is provided.
    pub(in crate::gui) fn call_security_in(
        &self,
        call: &Call,
        place: Place,
        window: Option<&Window>,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let security = call.security.as_ref()?;
        let shown = badge(security, call.participants.is_empty());
        let (icon, color) = badge_look(shown);
        let open = self.call_security_open(place);
        let tg_emojis = telegram_header_emojis(call);
        let bounds_cell = self.call_state.security_bounds[place as usize].clone();
        let tracker = canvas(move |bounds, _, _| bounds_cell.set(Some(bounds)), |_, _, _, _| {})
            .absolute()
            .top_0()
            .left_0()
            .size_full();
        let mut indicator = if let Some(emojis) = tg_emojis {
            div()
                .id(("call-security", place as usize))
                .relative()
                .flex_none()
                .h(px(24.))
                .px(px(6.))
                .rounded(px(theme::R_CONTROL))
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .tab_index(0)
                .when(open, |el| el.bg(theme::selected()))
                .hover(|style| style.bg(theme::hover()))
                .focus_visible(|style| style.shadow(theme::focus_ring()))
                .type_ui()
                .child(emojis)
                .child(tracker)
                .tooltip(tip("End-to-end encrypted · compare these four emoji", None))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.call_state.security_at = place;
                    this.call_menu_toggle(Menu::Security, cx);
                }))
        } else {
            div()
                .id(("call-security", place as usize))
                .relative()
                .flex_none()
                .size(px(24.))
                .rounded(px(theme::R_CONTROL))
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .tab_index(0)
                .when(open, |el| el.bg(theme::selected()))
                .hover(|style| style.bg(theme::hover()))
                .focus_visible(|style| style.shadow(theme::focus_ring()))
                .child(glyph(icon, 14., color))
                .child(tracker)
                .tooltip(tip(badge_words(shown), None))
                // Stop the dock title's click (open conversation) on press, not only on click: a
                // parent that sees mouse_down first steals the gesture and the lock looks dead.
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.call_state.security_at = place;
                    this.call_menu_toggle(Menu::Security, cx);
                }))
        };
        // The dock's card places its own popovers; the other two place the panel relative to the
        // captured indicator bounds through `placed(..., Layer::Popover, window, ...)`.
        if open && place != Place::Dock {
            if let Some(window) = window {
                let viewport = window.viewport_size();
                let wide = f32::from(viewport.width);
                let tall = f32::from(viewport.height);
                let width = 320.0_f32.min((wide - 16.).max(200.));
                let fallback = if place == Place::TopBar {
                    anchor((wide - width - 16.).max(8.), 14., 24., 24.)
                } else {
                    anchor(crate::gui::layout::RAIL_WIDTH + 16., (tall - 96.).max(40.), 24., 24.)
                };
                let bounds = self.call_state.security_bounds[place as usize].get().unwrap_or(fallback);
                let placement = if place == Place::TopBar {
                    OverlayPlace::Below(bounds)
                } else {
                    OverlayPlace::Above(bounds)
                };
                let panel = div()
                    .id(("call-security-popover", place as usize))
                    .w(px(width))
                    .max_w_full()
                    .rounded(px(theme::R_FLOAT))
                    .bg(theme::overlay())
                    .border_1()
                    .border_color(theme::border())
                    .occlude()
                    .on_mouse_down_out(cx.listener(|this, _, _, cx| this.call_menu_close(cx)))
                    .child(self.call_security_panel(call, cx));
                indicator = indicator.child(placed(
                    ("call-security-layer", place as usize),
                    placement,
                    Layer::Popover,
                    window,
                    panel,
                ));
            } else {
                let panel = div()
                    .id(("call-security-popover", place as usize))
                    .absolute()
                    .w(px(320.))
                    .max_w_full()
                    .rounded(px(theme::R_FLOAT))
                    .bg(theme::overlay())
                    .border_1()
                    .border_color(theme::border())
                    .shadow(theme::shadow_popover())
                    .occlude()
                    .on_mouse_down_out(cx.listener(|this, _, _, cx| this.call_menu_close(cx)))
                    .child(self.call_security_panel(call, cx));
                let panel = if place == Place::TopBar {
                    panel.top(px(30.)).right(px(-4.))
                } else {
                    panel.bottom(px(30.)).left(px(-4.))
                };
                indicator = indicator.child(deferred(panel).priority(Layer::Popover as usize));
            }
        }
        Some(indicator.into_any_element())
    }

    /// The security panel is open, from the indicator at `place`.
    pub(in crate::gui) fn call_security_open(&self, place: Place) -> bool {
        #[cfg(feature = "gui-shot")]
        if let Some(at) = super::shot::security_at() {
            return at == place;
        }
        self.call_state.menu == Some(Menu::Security) && self.call_state.security_at == place
    }

    /// Remembers `member`'s key as verified on the call's account, or forgets it.
    fn call_verify(&mut self, call: &Call, member: &SecureMember, verified: bool, cx: &mut Context<Self>) {
        let request = Request::TinyVerify {
            account: call.conversation.account(),
            user_id: member.user_id.clone(),
            key: member.key.clone(),
            verified,
        };
        self.call_ask(request, cx);
    }

    /// The person chose to carry on without end-to-end encryption. Only ever from their click.
    fn call_carry_on_unencrypted(&mut self, cx: &mut Context<Self>) {
        self.call_ask(Request::CallCarryOnUnencrypted, cx);
    }

    /// The panel the lock opens.
    pub(super) fn call_security_panel(&self, call: &Call, cx: &mut Context<Self>) -> Stateful<Div> {
        let mut panel = div()
            .id("call-security-panel")
            .max_h(px(440.))
            .overflow_y_scroll()
            .p(px(12.))
            .flex()
            .flex_col()
            .gap(px(10.));
        let Some(security) = call.security.clone() else {
            return panel;
        };
        let discord = call.conversation.network == protocol::Network::Discord;
        let alone = call.participants.is_empty();
        let shown = badge(&security, alone);
        let (icon, color) = badge_look(shown);
        let (headline, sentence) = if discord { discord_line(&security, alone) } else { summary(&security, alone) };
        panel = panel
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(glyph(icon, 16., color))
                    .child(
                        div()
                            .type_ui()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme::text())
                            .child(headline),
                    ),
            )
            .child(words(sentence.to_owned(), theme::text_soft()))
            .children(why_transport(call, &security).into_iter().map(|line| words(line, theme::text_soft())));
        if let Some(code) = call.stream_security.as_ref().map(|stream| stream.code.as_str()).filter(|code| !code.is_empty()) {
            panel = panel.child(label("THIS STREAM'S CODE")).child(digits(grouped_lines(code, 5, 3)));
        }
        if offers_carry_on(&security) && in_call(call) {
            panel = panel.child(
                div()
                    .id("call-carry-on-unencrypted")
                    .flex_none()
                    .h(px(26.))
                    .px(px(10.))
                    .rounded(px(6.))
                    .bg(theme::hover())
                    .flex()
                    .items_center()
                    .justify_center()
                    .type_small()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme::warning())
                    .cursor_pointer()
                    .hover(|style| style.bg(theme::selected()))
                    .child(CARRY_ON)
                    .on_click(cx.listener(|this, _, _, cx| this.call_carry_on_unencrypted(cx))),
            );
        }
        if security.mode != SecurityMode::EndToEnd {
            return panel;
        }
        let is_telegram = call.conversation.network == protocol::Network::Telegram && !security.emojis.is_empty();
        let is_signal = call.conversation.network == protocol::Network::Signal;
        if discord && !security.code.is_empty() {
            panel = panel.child(label("VOICE PRIVACY CODE")).child(digits(grouped_lines(&security.code, 5, 3)));
        } else if let Some(lines) = signal_safety_lines(call) {
            panel = panel
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap(px(4.))
                        .rounded(px(10.))
                        .bg(theme::hover())
                        .px(px(10.))
                        .py(px(10.))
                        .children(lines.into_iter().map(|line| {
                            div()
                                .font_family(theme::MONO)
                                .type_small()
                                .text_color(theme::text())
                                .child(line)
                        })),
                )
                .child(words(
                    "Signal safety number. Compare these 60 digits with the other person to verify end-to-end encryption.".to_owned(),
                    theme::text_faint(),
                ));
        } else if !discord {
            let emojis = security_emojis(&security);
            if !emojis.is_empty() {
                let note = if is_telegram {
                    "If these four emoji match on the other person's screen, this call is end-to-end encrypted and nobody sits between you."
                } else {
                    "Same four on everyone's screen? You're in one encrypted call."
                };
                panel = panel
                    .child(
                        div()
                            .flex()
                            .justify_center()
                            .gap(px(8.))
                            .rounded(px(10.))
                            .bg(theme::hover())
                            .px(px(10.))
                            .py(px(12.))
                            .children(emojis.into_iter().enumerate().map(|(ix, glyph)| {
                                div()
                                    .id(("call-emoji", ix))
                                    .size(px(44.))
                                    .rounded(px(10.))
                                    .bg(theme::selected())
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_size(px(26.))
                                    .line_height(px(32.))
                                    .child(glyph)
                            })),
                    )
                    .child(words(note.to_owned(), theme::text_faint()));
            }
        }
        if is_telegram {
            return panel;
        }
        let _ = is_signal;
        let in_it = in_call(call);
        if !security.members.is_empty() {
            let mut people = div().flex().flex_col().gap(px(6.));
            for (ix, member) in security.members.iter().enumerate() {
                let name = member_name(call, &member.user_id);
                let ghost = member.user_id.is_empty();
                let loud = suspect(&security, member);
                let verified = member.trust == Trust::Verified;
                let button = (!ghost && in_it).then(|| {
                    let (call, member) = (call.clone(), member.clone());
                    div()
                        .id(("call-verify", ix))
                        .flex_none()
                        .h(px(22.))
                        .px(px(8.))
                        .rounded(px(6.))
                        .bg(theme::hover())
                        .flex()
                        .items_center()
                        .type_small()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme::text())
                        .cursor_pointer()
                        .hover(|style| style.bg(theme::selected()))
                        .child(if verified { "Unmark" } else { "Mark as verified" })
                        .on_click(cx.listener(move |this, _, _, cx| this.call_verify(&call, &member, !verified, cx)))
                });
                let mut row = div()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .type_ui()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(if ghost { theme::warning() } else { theme::text() })
                                    .child(name),
                            )
                            .when(verified && !loud, |row| {
                                row.child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(4.))
                                        .child(glyph("icons/badge-check.svg", 13., theme::positive()))
                                        .child(
                                            div()
                                                .type_small()
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(theme::positive())
                                                .child("Verified"),
                                        ),
                                )
                            })
                            .children(button),
                    );
                if loud {
                    row = row.child(words(trust_words(member).to_owned(), theme::warning()));
                }
                if let Some(warning) = changed_warning(call, member) {
                    row = row.child(words(warning, theme::warning()));
                }
                if discord && !member.safety.is_empty() {
                    row = row.child(digits(grouped_lines(&member.safety, 5, 3)));
                }
                people = people.child(row);
            }
            panel = panel.child(people);
        }
        let more_open = self.call_state.security_more;
        let more_label = if more_open { "Less about this call" } else { "More about this call" };
        panel = panel.child(
            div()
                .id("call-security-more")
                .flex()
                .items_center()
                .gap(px(4.))
                .pt(px(2.))
                .cursor_pointer()
                .child(
                    div()
                        .type_small()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme::text_faint())
                        .child(more_label),
                )
                .child(glyph(if more_open { "icons/chevron-down.svg" } else { "icons/chevron-right.svg" }, 12., theme::text_faint()))
                .on_click(cx.listener(|this, _, _, cx| {
                    cx.stop_propagation();
                    this.call_state.security_more = !this.call_state.security_more;
                    cx.notify();
                })),
        );
        if !more_open {
            return panel;
        }
        panel = panel.child(
            div()
                .flex()
                .flex_col()
                .gap(px(2.))
                .child(label("THE SERVER CAN STILL SEE"))
                .children(SERVER_SEES.iter().map(|seen| words(format!("· {seen}"), theme::text_soft())))
                .child(words("It cannot hear what is said.".to_owned(), theme::text_soft())),
        );
        if discord || security.members.is_empty() {
            return panel;
        }
        let mut detail = div().flex().flex_col().gap(px(8.)).child(label("SAFETY NUMBERS"));
        for member in &security.members {
            let name = member_name(call, &member.user_id);
            let mut row = div()
                .flex()
                .flex_col()
                .gap(px(3.))
                .child(
                    div()
                        .type_ui()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme::text())
                        .child(name),
                );
            if !member.safety.is_empty() {
                row = row.child(digits(grouped_lines(&member.safety, 5, 3)));
            }
            detail = detail.child(row);
        }
        let compare = if discord {
            "Compare a verification code with that person, in person or on another channel you trust. Both of you see the same number."
        } else {
            "Compare a safety number with that person, in person or on another channel you trust. Both of you see the same number."
        };
        panel.child(detail).child(words(compare.to_owned(), theme::text_faint()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::{CallState, Key, Network, Participant};

    fn call(security: CallSecurity) -> Call {
        Call {
            conversation: Key { network: Network::Tiny, account: "me".into(), id: "room".into() },
            state: CallState::Joined,
            participants: vec![
                Participant { id: "bea".into(), name: "Bea Lane".into(), ..Participant::default() },
                Participant { id: "cy".into(), name: "Cy".into(), ..Participant::default() },
            ],
            muted: false,
            deafened: false,
            server_muted: false,
            server_deafened: false,
            suppressed: false,
            joined: 0,
            input: String::new(),
            output: String::new(),
            engine_linked: true,
            video: Vec::new(),
            speaking: false,
            level: None,
            inputs: Vec::new(),
            outputs: Vec::new(),
            cameras: Vec::new(),
            camera_id: String::new(),
            output_level: None,
            input_id: String::new(),
            output_id: String::new(),
            device_notice: None,
            device_stuck: false,
            security: Some(security),
            picture: None,
            pictures: Vec::new(),
            watch_refused: Vec::new(),
            self_view: None,
            share_view: None,
            picture_source: None,
            video_allowed: true,
        ringing: Vec::new(),
        moved_from: None,
        move_notice: None,
        activity: None,
        stage_topic: String::new(),
        stage: false,
        request_to_speak: false,
        raised: Vec::new(),
        effect: None,
        incoming_video: false,
        title: String::new(),
        viewers: Vec::new(),
        stream_paused: false,
        stream_security: None,
        hand_raised: false,
        reaction: None,
        invite_link: None,
        join_muted: false,
        can_change_join_muted: false,
        participants_count: 0,
        joined_as: None,
        record_start_date: None,
        record_video_active: false,
        can_start_video: true,
        unmuted_video_count: 0,
        unmuted_video_limit: 0,
        rtmp_stream: false,
        rtmp_state: None,
        rtmp_quality: None,
        rtmp_qualities: Vec::new(),
        }
    }

    fn member(user: &str, trust: Trust) -> SecureMember {
        SecureMember { user_id: user.into(), key: "aa".into(), safety: "1".repeat(45), trust }
    }

    fn secure(members: Vec<SecureMember>) -> CallSecurity {
        CallSecurity { mode: SecurityMode::EndToEnd, code: "123456789012345678901234567890".into(), epoch: 2, members, ..CallSecurity::default() }
    }

    #[test]
    fn a_discord_call_names_its_privacy_code_not_four_emoji() {
        let security = secure(vec![member("bea", Trust::Unverified)]);
        let (headline, sentence) = discord_line(&security, false);
        assert_eq!(headline, "End-to-end encrypted");
        assert!(sentence.contains("Discord cannot"));
        let pending = CallSecurity { mode: SecurityMode::Pending, ..CallSecurity::default() };
        assert_eq!(discord_line(&pending, false).0, "Setting up end-to-end encryption");
        assert!(discord_line(&pending, false).1.contains("Discord cannot hear"));
        let lines = grouped_lines(&security.code, 5, 3);
        assert_eq!(lines, vec!["12345 67890 12345".to_owned(), "67890 12345 67890".to_owned()]);
    }

    #[test]
    fn the_badge_says_end_to_end_only_when_it_is() {
        assert_eq!(badge_words(badge(&secure(vec![member("bea", Trust::Unverified)]), false)), "End-to-end encrypted");
        let pending = CallSecurity { mode: SecurityMode::Pending, ..CallSecurity::default() };
        // Alone: the green lock, and the panel says why the microphone is still off.
        assert_eq!(badge(&pending, true), Badge::Alone);
        assert_eq!(badge_words(Badge::Alone), "End-to-end encrypted");
        assert_eq!(badge_look(Badge::Alone).0, "icons/lock.svg");
        assert_eq!(summary(&pending, true).0, "End-to-end encrypted");
        assert!(summary(&pending, true).1.contains("only one"));
        // Other people are already in the call: keys are actually being made.
        assert_eq!(badge_words(badge(&pending, false)), "Setting up encryption…");
        assert_ne!(badge_look(badge(&pending, false)).0, "icons/lock.svg");
        let transport = CallSecurity { mode: SecurityMode::Transport, ..CallSecurity::default() };
        assert_eq!(badge_words(badge(&transport, false)), "Encrypted to the server");
        assert_ne!(badge_look(badge(&transport, true)).0, "icons/lock.svg");
        assert!(!summary(&transport, true).0.contains("End-to-end encrypted"));
        let blocked = CallSecurity { mode: SecurityMode::Blocked, ..CallSecurity::default() };
        assert_eq!(badge(&blocked, true), Badge::Blocked);
        assert!(summary(&blocked, true).1.contains("nothing is sent or played"));
    }

    #[test]
    fn a_changed_key_or_an_unlisted_member_is_a_warning() {
        assert!(!alarming(&secure(vec![member("bea", Trust::Verified), member("cy", Trust::Unverified)])));
        assert_eq!(badge(&secure(vec![member("bea", Trust::Changed)]), false), Badge::Check);
        assert_eq!(badge(&secure(vec![member("", Trust::Unverified)]), false), Badge::Check);
        assert_eq!(badge_words(Badge::Check), "Check security");
        // One person twice in the group: someone else's key under their name.
        assert_eq!(badge(&secure(vec![member("bea", Trust::Unverified), member("bea", Trust::Unverified)]), false), Badge::Check);
        // A transport-only call has no group to be wrong about.
        let transport = CallSecurity { mode: SecurityMode::Transport, members: vec![member("", Trust::Changed)], ..CallSecurity::default() };
        assert_eq!(badge(&transport, false), Badge::Transport);
    }

    #[test]
    fn codes_are_shown_in_groups_of_five() {
        assert_eq!(grouped("123456789012345678901234567890", 5), "12345 67890 12345 67890 12345 67890");
        assert_eq!(grouped_lines("123456789012345678901234567890", 5, 3), ["12345 67890 12345", "67890 12345 67890"]);
        assert_eq!(grouped_lines(&"9".repeat(45), 5, 3).len(), 3, "a safety number is three lines");
        assert_eq!(grouped("", 5), "");
    }

    #[test]
    fn call_emojis_are_four_stable_glyphs_from_the_code() {
        assert!(call_emojis("").is_empty());
        assert!(call_emojis("abc").is_empty());
        let one = call_emojis("686286309597067940951489038115");
        assert_eq!(one.len(), 4);
        assert_eq!(one, call_emojis("686286309597067940951489038115"));
        assert_ne!(one, call_emojis("686286309597067940951489038116"));
    }

    #[test]
    fn members_are_named_from_the_roster_and_an_unlisted_one_says_so() {
        let call = call(secure(vec![]));
        assert_eq!(member_name(&call, "bea"), "Bea Lane");
        assert_eq!(member_name(&call, ""), "Someone the server doesn't list");
        assert_eq!(member_name(&call, "zed"), "Someone");
        let changed = member("bea", Trust::Changed);
        assert_eq!(changed_warning(&call, &changed).unwrap(), "Bea Lane's key changed since you verified it. Verify again before trusting this call.");
        assert_eq!(changed_warning(&call, &member("bea", Trust::Verified)), None);
        assert_eq!(trust_words(&member("cy", Trust::Verified)), "Verified");
        assert_eq!(trust_words(&member("cy", Trust::Unverified)), "Not verified");
    }

    #[test]
    fn transport_only_says_why() {
        let lacking = CallSecurity { mode: SecurityMode::Transport, server_lacks: true, ..CallSecurity::default() };
        let call_ = call(lacking.clone());
        assert_eq!(why_transport(&call_, &lacking), ["This server doesn't support end-to-end encrypted calls."]);
        let someone = CallSecurity { mode: SecurityMode::Transport, unsupported: vec!["bea".into()], ..CallSecurity::default() };
        assert_eq!(why_transport(&call_, &someone), ["Bea's app can't encrypt end to end."]);
        assert!(why_transport(&call_, &secure(vec![])).is_empty());
        assert!(summary(&someone, false).1.contains("The server could hear this call."));
    }

    #[test]
    fn a_blocked_call_says_what_happened_and_is_never_dressed_as_encrypted() {
        let blocked = CallSecurity { mode: SecurityMode::Blocked, unsupported: vec!["bea".into()], ..CallSecurity::default() };
        let refused = CallSecurity { required: true, ..blocked.clone() };
        // Alone or not, it is the same badge: the server turned it off, not the keys unfinished.
        for alone in [true, false] {
            assert_eq!(badge(&blocked, alone), Badge::Blocked);
            assert_eq!(badge(&refused, alone), Badge::Blocked);
            let (headline, sentence) = summary(&blocked, alone);
            assert_eq!(headline, "Encryption was turned off");
            assert!(sentence.contains("nothing is sent or played") && sentence.contains("could hear"), "{sentence}");
            let (headline, sentence) = summary(&refused, alone);
            assert_eq!(headline, "Encryption was turned off");
            assert!(sentence.contains("only goes on end-to-end encrypted") && sentence.contains("Leave"), "{sentence}");
        }
        // The way on unencrypted is offered only when the call allows it, and only when blocked.
        assert!(offers_carry_on(&blocked));
        assert!(!offers_carry_on(&refused));
        for mode in [SecurityMode::Transport, SecurityMode::Pending, SecurityMode::EndToEnd] {
            assert!(!offers_carry_on(&CallSecurity { mode, ..CallSecurity::default() }));
        }
        assert_eq!(badge_words(Badge::Blocked), "Encryption was turned off");
        // A warning, not a lock and not the transport shield: it is neither encrypted nor carrying on.
        assert_eq!(badge_look(Badge::Blocked).0, "icons/triangle-alert.svg");
        for other in [Badge::EndToEnd, Badge::Alone, Badge::Transport, Badge::Pending] {
            assert_ne!(badge_look(Badge::Blocked).0, badge_look(other).0);
            assert_ne!(badge_words(Badge::Blocked), badge_words(other));
        }
        assert!(!summary(&blocked, false).0.contains("End-to-end encrypted"));
        // It still says whose app could not do it, as a transport-only call does, and nothing
        // for a call that is encrypted or still being set up.
        let call_ = call(blocked.clone());
        assert_eq!(why_transport(&call_, &blocked), ["Bea's app can't encrypt end to end."]);
        let nobody = CallSecurity { mode: SecurityMode::Blocked, ..CallSecurity::default() };
        assert_eq!(why_transport(&call_, &nobody), ["Someone in this call uses an app that can't encrypt end to end."]);
        let pending = CallSecurity { mode: SecurityMode::Pending, unsupported: vec!["bea".into()], ..CallSecurity::default() };
        assert!(why_transport(&call_, &pending).is_empty());
        // A blocked call claims no keys: the panel shows none of an encrypted call's detail.
        assert!(!alarming(&CallSecurity { members: vec![member("", Trust::Changed)], ..blocked }));
    }

    #[test]
    fn telegram_call_verification_emojis_render_only_when_confirmed_e2ee() {
        let key = [0x01u8; 32];
        let g_a = [0x02u8; 32];
        let sec = CallSecurity::telegram_verified(&key, &g_a, true, true).unwrap();
        let mut tg_call = call(sec.clone());
        tg_call.conversation.network = protocol::Network::Telegram;
        let shown = telegram_header_emojis(&tg_call).expect("telegram confirmed e2ee shows 4 emoji");
        assert_eq!(shown.split(' ').count(), 4);
        assert_eq!(security_emojis(&sec), sec.emojis);

        // Non-Telegram call uses Tiny lock, not inline Telegram emoji.
        let tiny_call = call(sec.clone());
        assert!(telegram_header_emojis(&tiny_call).is_none());

        // Group video chat (security: None) or pending call shows no emoji.
        let mut group_call = tg_call.clone();
        group_call.security = None;
        assert!(telegram_header_emojis(&group_call).is_none());
        let mut pending = tg_call;
        pending.security = Some(CallSecurity { mode: SecurityMode::Pending, ..sec });
        assert!(telegram_header_emojis(&pending).is_none());
    }

    #[test]
    fn telegram_conference_header_emojis_update_on_membership_change_and_fail_closed() {
        let ep1 = CallSecurity::telegram_conference_verified(&[0x11; 32], 1, vec![member("u7002", Trust::Unverified)]);
        let ep2 = CallSecurity::telegram_conference_verified(
            &[0x22; 32],
            2,
            vec![member("u7002", Trust::Unverified), member("u7003", Trust::Unverified)],
        );
        let mut conf = call(ep1.clone());
        conf.conversation.network = protocol::Network::Telegram;
        conf.conversation.id = "conf:99001".into();
        // A conference is not end-to-end encrypted, so it shows no verification emoji and no
        // end-to-end badge, whatever its membership.
        assert!(telegram_header_emojis(&conf).is_none());
        assert_eq!(badge(&ep1, false), Badge::Transport);
        conf.security = Some(ep2);
        assert!(telegram_header_emojis(&conf).is_none());

        let blocked = CallSecurity::telegram_conference_blocked();
        assert!(!offers_carry_on(&blocked), "fail-closed conference must never allow unencrypted carry-on");
        conf.security = Some(blocked);
        assert!(telegram_header_emojis(&conf).is_none());
    }

    #[test]
    fn signal_call_security_formats_safety_number_and_shows_e2ee_badge() {
        let digits: String = (0..60).map(|i| char::from_digit((i % 10) as u32, 10).unwrap()).collect();
        let sec = CallSecurity {
            mode: SecurityMode::EndToEnd,
            code: digits,
            members: vec![member("grace", Trust::Verified)],
            required: true,
            ..CallSecurity::default()
        };
        let mut sg_call = call(sec.clone());
        sg_call.conversation.network = protocol::Network::Signal;
        assert_eq!(badge(&sec, false), Badge::EndToEnd);
        let lines = signal_safety_lines(&sg_call).expect("signal call formats 60-digit safety number");
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0], "01234 56789 01234 56789");
        assert!(telegram_header_emojis(&sg_call).is_none());
    }
}
