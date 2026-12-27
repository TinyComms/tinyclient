//! A conversation pushed over the list: the desktop strip with a 44 pt back chevron in place of
//! its travel buttons. Its body is the desktop pane (`conversation::Pane`) at `Metrics::PHONE`.
//! The connection's state is a banner under the strip, never in it, so the title keeps the
//! width it needs.

use crate::gui::components::{banner, banner_action, ended_soon_words, glyph, icon_button, network_icon, Tone};
use crate::gui::phone::tokens::{self, PhoneType};
use crate::gui::state::Shell;
use crate::gui::theme;
use gpui::{div, prelude::*, px, Context, Div, MouseButton, Window};
use protocol::{Conversation, ConversationKind, Link};

/// What the connection says under the strip, when it says anything: the words, the tone, and
/// whether the one thing to do about it is to sign in again. A session the network ended within
/// a minute of the sign-in that made it (#1121) is said so, as the desktop says it:
/// `ended_soon` names that network.
pub fn trouble(link: Link, ended_soon: Option<&str>) -> Option<(String, Tone, bool)> {
    match link {
        Link::Connected => None,
        Link::Offline => Some(("Reconnecting".to_owned(), Tone::Warning, false)),
        Link::Expired => match ended_soon {
            Some(network) => Some((
                ended_soon_words(network, "this session"),
                Tone::Attention,
                true,
            )),
            None => Some((
                "Signed out by the network".to_owned(),
                Tone::Attention,
                true,
            )),
        },
        Link::SignedOut => Some(("Signed out".to_owned(), Tone::Attention, true)),
    }
}

/// The strip's line about encryption, short enough to share a 360 pt strip with the place's
/// name: "Not end-to-end encrypted" was cut to "Not end-to-…" beside a room's server. The
/// longer words are on the Encryption page the line opens.
pub fn phone_words(encryption: protocol::Encryption) -> &'static str {
    match encryption {
        protocol::Encryption::Unknown => "",
        protocol::Encryption::Plain => "Server can read",
        protocol::Encryption::EndToEnd | protocol::Encryption::EndToEndAfterPlain => "Encrypted",
    }
}

impl Shell {
    /// The desktop strip at a phone's size: back where the desktop has its travel buttons, the
    /// conversation's picture and title, which open Details, the call, then Members and More.
    /// Under it the banner when the link is in trouble.
    pub(in crate::gui) fn phone_strip(&self, open: &Conversation, link: Link, window: &Window, cx: &mut Context<Self>) -> Div {
        let direct = open.kind == ConversationKind::Direct;
        let size = 28.;
        // The face its row in the sidebar wears, so the page and the row it came from match.
        let base_face = self.conversation_avatar(open, size, theme::canvas(), cx);
        let story_peer = direct
            .then(|| open.peer.as_ref().map(|peer| protocol::Key { id: peer.clone(), ..open.key.clone() }))
            .flatten();
        let face = if let Some((peer_key, ring)) = story_peer.and_then(|k| self.story_ring_for(&k).map(|r| (k, r.clone()))) {
            let wrapped = crate::gui::stories::wrap_avatar_ring(base_face, size, ring.has_unseen(), ring.close_friends);
            div()
                .id("phone-header-story-avatar")
                .cursor_pointer()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.open_story_viewer(peer_key.clone(), None, cx);
                }))
                .child(wrapped)
                .into_any_element()
        } else {
            base_face.into_any_element()
        };
        // The call is one of the strip's glyphs (`call_pill` draws it so on a phone): 44 pt, no
        // box, beside Members.
        // One that is only a way to the network's own app is in More.
        let elsewhere = open.call == protocol::CallSupport::Handoff && crate::gui::call::running_huddle(open).is_none();
        let call = self.snapshot.as_ref().filter(|_| !elsewhere).and_then(|snapshot| self.call_pill(snapshot, false, cx));
        let meeting = self.meeting_button(open, link, true, cx);
        let action = |id: &'static str, icon: &'static str| {
            icon_button(id, icon, false).size(px(tokens::TOUCH)).on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        };
        let mut members = (!direct).then(|| action("phone-members", "icons/users.svg").aria_label("Members")
            .on_click(cx.listener(|this, _, _, cx| this.toggle_member_list(cx))));
        // "Add people" on a Tiny direct message or group; the picker is the full-height sheet.
        let mut add_people = self.can_add_people(open).then(|| {
            let conversation = open.clone();
            action("phone-add-people", "icons/user-plus.svg")
                .aria_label("Add people")
                .on_click(cx.listener(move |this, _, window, cx| this.open_add_people(&conversation, window, cx)))
        });
        // Three actions at most, so the title stays readable: Add people goes first, then Members.
        // Both are in Details, and Add people in More.
        let count = |add: bool, mem: bool| usize::from(call.is_some()) + usize::from(meeting.is_some()) + usize::from(add) + usize::from(mem) + 1;
        if count(add_people.is_some(), members.is_some()) > 3 {
            add_people = None;
        }
        if count(add_people.is_some(), members.is_some()) > 3 {
            members = None;
        }
        // Search, pins, threads and the network's own actions: the desktop's More, as a sheet.
        let more = action("phone-more", "icons/ellipsis.svg")
            .aria_label("More conversation actions")
            .on_click(cx.listener(|this, _, window, cx| {
                // Back belongs to the visible sheet, even when the composer
                // underneath it was the last field to receive keyboard input.
                window.focus(&this.focus, cx);
                this.set_header_more(true, cx);
            }));
        // Under the title, one line: whether it is end-to-end encrypted and its timer where the
        // network says, then who or where it is. Encryption's page is in More.
        let encryption = (!open.encryption.is_unknown()).then(|| {
            let (icon, tone) = if open.encryption.is_sealed() { ("icons/lock.svg", theme::online()) } else { ("icons/triangle-alert.svg", theme::warning()) };
            div().flex_none().flex().items_center().gap(px(4.)).text_color(tone).child(glyph(icon, 11., tone)).child(phone_words(open.encryption))
        });
        let disappearing = open.disappearing.filter(|&s| s > 0).map(|secs| {
            div().flex_none().flex().items_center().gap(px(3.)).child(glyph("icons/clock.svg", 11., theme::text_faint())).child(protocol::format_disappearing(secs))
        });
        let (words, live) = self.phone_subtitle(open);
        let spoken = format!("{}, {}{words}. Details", open.title, encryption.as_ref().map_or(String::new(), |_| format!("{}, ", phone_words(open.encryption))));
        let words = div().min_w_0().truncate().when(live, |line| line.text_color(theme::accent_text())).child(words);
        let mut line = div().min_w_0().flex().items_center().gap(px(5.)).phone_stamp().font_weight(theme::REGULAR).text_color(theme::text_faint())
            // The network's icon leads the line where networks are mixed, as it leads the desktop's title.
            .children(open.space.is_none().then(|| div().flex_none().child(network_icon(open.key.network, 12.))));
        // Beside those the place goes rather than be cut to a letter or two.
        let actions = 1 + [call.is_some(), meeting.is_some(), add_people.is_some(), members.is_some()].into_iter().filter(|&shown| shown).count();
        let room = f32::from(window.viewport_size().width) - tokens::safe_left() - tokens::safe_right() - 6. - size - 10. - tokens::TOUCH * (1 + actions) as f32
            - if encryption.is_some() { tokens::scaled(124.) } else { 0. }
            - if disappearing.is_some() { tokens::scaled(56.) } else { 0. };
        let words = (live || room >= tokens::scaled(56.)).then_some(words);
        for (ix, item) in encryption.into_iter().chain(disappearing).chain(words).enumerate() {
            line = line.children((ix > 0).then(|| div().flex_none().child("·"))).child(item);
        }
        let strip = div()
            .flex_none()
            .min_h(px(tokens::NAV))
            .py(px(3.))
            .pl(px(2.))
            .pr(px(4.))
            .flex()
            .items_center()
            .bg(theme::canvas())
            .border_b_1()
            .border_color(theme::hairline())
            .child(
                icon_button("phone-back", "icons/chevron-left.svg", false)
                    .aria_label("Back to conversations")
                    .size(px(tokens::TOUCH))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.phone_back(Some(window), cx);
                    })),
            )
            .child(div().flex_none().mr(px(10.)).child(face))
            // The title is the way to Details: the whole of it, at a thumb's height.
            .child(
                div()
                    .id("phone-conversation-title")
                    .role(gpui::Role::Button)
                    .aria_label(spoken)
                    .tab_index(0)
                    .focus_visible(|style| style.shadow(theme::focus_ring_inset()))
                    .flex_1()
                    .min_w_0()
                    .min_h(px(tokens::TOUCH))
                    .px(px(6.))
                    .mx(px(-6.))
                    .rounded(px(theme::R_CONTROL))
                    .active(|style| style.bg(theme::pressed()))
                    .flex()
                    .flex_col()
                    .justify_center()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_details(cx)))
                    .child(div().min_w_0().truncate().phone_title().child(open.title.clone()))
                    .child(line),
            )
            .children(call)
            .children(meeting)
            .children(add_people)
            .children(members)
            .child(more);
        let ended_soon = self.ended_soon_of(&open.key).then(|| open.key.network.label());
        let state = trouble(link, ended_soon).map(|(words, tone, sign_in)| {
            let row = banner(tone, words);
            let row = if sign_in {
                // The same sign-in entry the desktop's banner uses for an expired or signed-out
                // network: it opens that network's own window.
                let account = open.key.account();
                row.child(banner_action("phone-sign-in-again", "Sign in").h(px(tokens::TOUCH)).my(px(-6.)).px(px(12.)).on_click(cx.listener(move |this, _, _, cx| this.sign_in_account(account.clone(), cx))))
            } else {
                row
            };
            div().flex_none().px(px(8.)).pt(px(8.)).child(row)
        });
        div().flex_none().flex().flex_col().child(strip).children(state)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_link_in_trouble_gets_a_banner_and_only_a_signed_out_one_offers_sign_in() {
        assert!(trouble(Link::Connected, None).is_none());
        assert_eq!(trouble(Link::Offline, None).map(|said| said.0), Some("Reconnecting".to_owned()));
        assert!(!trouble(Link::Offline, None).unwrap().2);
        assert!(trouble(Link::SignedOut, None).unwrap().2);
        let expired = trouble(Link::Expired, None).unwrap();
        assert_eq!(expired.0, "Signed out by the network");
        assert!(expired.2);
    }

    #[test]
    fn a_session_the_network_ended_soon_after_a_sign_in_is_said_so_under_the_strip() {
        let (words, _, sign_in) = trouble(Link::Expired, Some("Discord")).unwrap();
        assert!(
            words.starts_with("Discord ended this session within a minute of the sign-in."),
            "what happened, and no cause: {words}"
        );
        assert!(sign_in, "the person can still try again");
        // Only an expired link says it: a link that is up says nothing of a sign-in.
        assert!(trouble(Link::Connected, Some("Discord")).is_none());
        assert_eq!(trouble(Link::Offline, Some("Discord")).unwrap().0, "Reconnecting");
    }
}
