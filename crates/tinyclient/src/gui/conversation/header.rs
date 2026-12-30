//! The strip above the messages: where this is, and the few controls that act on the whole
//! conversation. The buttons belong to the slices that own what they do; this places them.

use crate::gui::pane::Layer;
use crate::gui::components::place::{placed, Layer as OverlayLayer, Place};
use crate::gui::components::{glyph, icon_button, menu, menu_item, menu_separator, network_mark, spoken, tip, Avatar, Shape};
use super::tokens::{Metrics, MEASURE};
use crate::gui::chrome::{self, End};
use crate::gui::layout::drags_window;
use crate::gui::state::Shell;
use crate::gui::theme::{self, Type};
use gpui::{canvas, div, prelude::*, px, AnyElement, Context, Div, MouseButton, Window};
use protocol::{Conversation, ConversationKind, Key, Link, Mark, MediaFile, Network, Request, Response};
use std::time::{Duration, Instant};

/// How long a group's head count stands before it is asked for again.
const COUNT_EVERY: Duration = Duration::from_secs(60);

/// The strip's height: room for a picture with a name and a line beside it.
const STRIP: f32 = 68.;
const FACE: f32 = 42.;
/// The strip's own buttons, larger and quieter than a toolbar's, and what stands between two.
const ACTION: f32 = 36.;
const ACTION_GAP: f32 = 8.;

/// A button of the strip: a bare glyph until its pane is open, then on a raised square.
fn strip_button(id: &'static str, icon: &'static str, lit: bool) -> gpui::Stateful<Div> {
    div()
        .id(id)
        .role(gpui::Role::Button)
        .flex_none()
        .size(px(ACTION))
        .rounded(px(theme::R_FLOAT))
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .tab_index(0)
        .when(lit, |button| button.bg(theme::raised()))
        .hover(|style| style.bg(theme::hover()))
        .active(|style| style.bg(theme::pressed()))
        .focus_visible(|style| style.bg(theme::over(theme::hover(), theme::canvas())).shadow(theme::focus_ring()))
        .child(glyph(icon, 19., if lit { theme::text() } else { theme::text_soft() }))
}

// Space between the avatar and the window controls. No history buttons live here.
fn header_room(width: f32, end_pad: f32, has_toggle: bool) -> f32 {
    let panel = if has_toggle { theme::CONTROL + 12. } else { 0. };
    (width - Metrics::FULL.inset - panel - FACE - 12. - end_pad).max(0.)
}

/// Reserve the title and More first. Search has priority over Members.
fn inline_actions(room: f32, reserved: f32) -> (bool, bool) {
    let free = room - reserved - 96. - (8. + ACTION);
    let action = ACTION + ACTION_GAP;
    (free >= action, free >= 2. * action)
}

fn header_action(
    inline: bool,
    id: &'static str,
    icon: &'static str,
    label: &'static str,
    shortcut: Option<&'static str>,
    lit: bool,
) -> gpui::Stateful<Div> {
    if inline {
        strip_button(id, icon, lit).aria_label(label).tooltip(tip(label, shortcut))
    } else {
        menu_item(id, Some(icon), label, shortcut).when(lit, |row| row.bg(theme::selected()))
    }
}

impl Shell {
    pub(in crate::gui) fn close_header_overflow(&self) -> bool {
        self.conversation_state.header_overflow.replace(false)
    }

    /// The picture of a conversation: its own, or for a direct one the other person's as the
    /// people hub knows it. Asked for when it is not on disk.
    pub(super) fn conversation_picture(&self, open: &Conversation, cx: &mut Context<Self>) -> Option<MediaFile> {
        let hub = self.people_state.hub();
        let peer = open.peer.as_ref().map(|peer| Key { id: peer.clone(), ..open.key.clone() });
        let file = open.avatar.clone().or_else(|| peer.and_then(|peer| hub.person(&peer)).and_then(|person| person.avatar));
        hub.avatar(&open.key.account(), file.as_ref(), cx)
    }

    /// Where that picture is on disk. A Tiny member's picture, already fetched for the server
    /// page, is used when the people hub has none. The bytes are not logged.
    pub(in crate::gui) fn conversation_face(&self, open: &Conversation, cx: &mut Context<Self>) -> Option<std::path::PathBuf> {
        if let Some(path) = self.conversation_picture(open, cx).and_then(|file| file.path).filter(|path| !path.is_empty()) {
            return Some(std::path::PathBuf::from(path));
        }
        let id = open.peer.as_deref().filter(|id| !id.is_empty())?;
        self.tiny_member_picture(&open.key.account(), id)
    }

    /// My own picture on the account a conversation belongs to.
    pub(super) fn own_picture(&self, conversation: &Key) -> Option<MediaFile> {
        let account = conversation.account();
        let accounts = self.snapshot.iter().flat_map(|snapshot| &snapshot.accounts);
        accounts.filter(|status| status.key == account).find_map(|status| status.avatar.clone())
    }

    /// The strip above the messages (07 §1): optional panel button, picture, title, then
    /// the primary action and as many secondary actions as fit beside More.
    /// The encryption chip carries an icon, so the row centers instead of sharing a text
    /// baseline: a baseline puts that chip below the name and the presence word.
    pub(super) fn strip(&self, open: &Conversation, link: Link, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let direct = open.kind == ConversationKind::Direct;
        let teams_channel = open.key.network == protocol::Network::Teams && open.kind == ConversationKind::Channel;
        let saved = open.special == protocol::Special::Saved && open.key.network == protocol::Network::Telegram;
        let picture = match open.kind {
            ConversationKind::Direct | ConversationKind::Group => Avatar::new(&open.key, &open.title, FACE),
            ConversationKind::Voice => Avatar::channel("icons/volume-2.svg", FACE),
            ConversationKind::Announcement => Avatar::channel("icons/megaphone.svg", FACE),
            ConversationKind::Thread | ConversationKind::Forum => Avatar::channel("icons/messages-square.svg", FACE),
            ConversationKind::Channel if open.private => Avatar::channel("icons/lock.svg", FACE),
            ConversationKind::Channel => Avatar::channel("icons/hash.svg", FACE),
        };
        let shape = if open.kind.is_direct() { Shape::Person } else { Shape::Place };
        let picture = picture.shape(shape).image_at(self.conversation_face(open, cx));
        // A direct conversation and a group share one face with their row: the picture, and
        // for a person the presence dot.
        let face = if direct || open.kind == ConversationKind::Group || teams_channel {
            let base = self.conversation_avatar(open, FACE, theme::canvas(), cx);
            let story_peer = direct
                .then(|| open.peer.as_ref().map(|peer| Key { id: peer.clone(), ..open.key.clone() }))
                .flatten();
            if let Some((peer_key, ring)) = story_peer.and_then(|k| self.story_ring_for(&k).map(|r| (k, r.clone()))) {
                let wrapped = crate::gui::stories::wrap_avatar_ring(base, FACE, ring.has_unseen(), ring.close_friends);
                div()
                    .id("header-story-avatar")
                    .cursor_pointer()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.open_story_viewer(peer_key.clone(), None, cx);
                    }))
                    .child(wrapped)
                    .into_any_element()
            } else {
                base.into_any_element()
            }
        } else if saved {
            Avatar::channel("icons/bookmark.svg", FACE).build().into_any_element()
        } else {
            picture.build().into_any_element()
        };
        let trouble = match link {
            Link::Connected => None,
            Link::Offline => Some("Reconnecting"),
            Link::Expired => Some("Signed out by the network"),
            Link::SignedOut => Some("Signed out"),
        };
        // The network's mark follows a title only where there is more than one to tell apart.
        let mixed = self.snapshot.as_ref().is_some_and(|s| s.signed_in().len() >= 2);
        let panel = self.panel_button(window, cx);
        let sidebar_shown = self.sidebar_docked(window);
        let has_toggle = panel.is_some();
        let raw_room = self.conversation_room();
        let room = if raw_room > 0. { raw_room } else { f32::from(window.viewport_size().width) };
        let end_pad = chrome::end_pad(End::Conversation, theme::PANE_PAD);
        let usable = header_room(room, end_pad, has_toggle);
        // Two breakpoints. Below `compact` the call pill is an icon; below `tiny` the passive
        // lock and clock glyphs go too.
        let compact = usable < 480.;
        let tiny = usable < 380.;
        let beside = self.beside(open, cx);
        // When the sidebar is visible, the call dock already shows the active call; only show the
        // top-bar live-call hint when the sidebar is collapsed/hidden.
        let live_hint = self.snapshot.as_ref().filter(|_| !sidebar_shown).and_then(|snapshot| {
            if compact {
                self.call_live_hint_sized(snapshot, true, cx)
            } else {
                self.call_live_hint(snapshot, cx)
            }
        });
        let call = self.snapshot.as_ref().and_then(|snapshot| self.call_pill(snapshot, compact, cx)).map(|call| {
            div().flex_none().ml(px(8.)).child(call.whitespace_nowrap()).into_any_element()
        });
        let stage_pill = self.snapshot.as_ref().and_then(|snapshot| self.call_return_stage_pill(snapshot, cx)).map(|pill| {
            if !compact {
                return pill;
            }
            let key = open.key.clone();
            icon_button("call-return-stage", "icons/phone.svg", true)
                .aria_label("Show call")
                .tooltip(tip("Show call", None))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.call_state.stage_dismissed_for = None;
                    this.call_open_view(key.clone(), cx);
                }))
                .into_any_element()
        });
        // One primary live/call action. On Teams the official app's hand-off lives in the More
        // menu, so "Meet" is the single button instead of "Open in Teams ↗" beside it.
        let meet = self.meeting_button(open, link, compact, cx).map(|meet| meet.into_any_element());
        let primary = stage_pill.map(|pill| div().flex_none().ml(px(8.)).child(pill).into_any_element()).or_else(|| {
            if open.key.network == Network::Teams {
                meet.or(call)
            } else {
                call
            }
        });
        let mark = mark(open);
        let warning = !open.encryption.is_unknown() && !open.encryption.is_sealed();
        let reserved = if primary.is_some() { 36. } else { 0. }
            + if live_hint.is_some() { 36. } else { 0. }
            + if warning { 28. } else { 0. }
            + if mark.is_some() { 68. } else { 0. };
        let (search_inline, members_inline) = inline_actions(usable, reserved);
        let search = header_action(
            search_inline, "search", "icons/search.svg", "Search in conversation", Some("⌘F"),
            self.pane_shows(|layer| matches!(layer, Layer::Search)),
        )
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(cx.listener(|this, _, window, cx| {
            this.close_header_overflow();
            this.toggle_conversation_search(window, cx);
        }));
        // Lit means "this kind is in the pane now". Beside a Tiny conversation the button is the
        // Tiny drawer, even on a direct one. In a channel Members and Details are two values of
        // one switch; beside a direct conversation Details is the other person.
        let tiny_drawer = self.tiny_drawer_context_for(open);
        let members = if tiny_drawer {
            let lit = self.tiny_drawer_visible(window);
            Some(
                header_action(members_inline, "members", "icons/users.svg", "People", None, lit)
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.close_header_overflow();
                        this.tiny_toggle_drawer(Some(window), cx);
                    })),
            )
        } else {
            (!direct && !teams_channel).then(|| {
                // A small group's Details lists all its people, so there the button is Details'.
                let whole = open.kind == ConversationKind::Group && self.head_count(open, cx).is_none_or(|(count, _)| count <= crate::gui::people::INLINE_MEMBERS);
                let lit = self.pane_shows(if whole { |layer| matches!(layer, Layer::Details(_)) } else { |layer| matches!(layer, Layer::Members(_)) });
                header_action(members_inline, "members", "icons/users.svg", if whole { "People" } else { "Members" }, None, lit)
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.close_header_overflow();
                        if whole {
                            this.toggle_details(cx);
                        } else {
                            this.toggle_member_list(cx);
                        }
                    }))
            })
        };
        // A quiet icon that opens the network's own app stands 4 from its neighbours, as they do;
        // a labelled Call keeps 8.
        let quiet_call = open.call == protocol::CallSupport::Handoff && primary.is_some() && open.key.network != Network::Teams && crate::gui::call::running_huddle(open).is_none();
        let mut actions = div().flex_none().ml(px(if quiet_call { 4. } else { 8. })).flex().gap(px(ACTION_GAP));
        let mut secondary = Vec::new();
        for (inline, button) in [(search_inline, Some(search)), (members_inline, members)] {
            if let Some(button) = button {
                if inline {
                    actions = actions.child(button);
                } else {
                    secondary.push(button);
                }
            }
        }
        let mut meeting = self.meeting_chip(open, compact && !tiny, cx);
        if tiny {
            secondary.extend(meeting.take());
        }
        // Always there: secondary and network-specific actions live behind it.
        let overflow_open = self.conversation_state.header_overflow.get();
        let overflow_btn = {
            let anchor = self.conversation_state.header_overflow_anchor.clone();
            strip_button("header-overflow", "icons/ellipsis.svg", overflow_open)
                .relative()
                .aria_label("More conversation actions")
                .aria_expanded(overflow_open)
                .when(!overflow_open, |button| button.tooltip(tip("More actions", None)))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(|this, _, _, cx| {
                    let next = !this.conversation_state.header_overflow.get();
                    this.conversation_state.header_overflow.set(next);
                    cx.notify();
                }))
                .child(
                    canvas(move |bounds, _, _| anchor.set(Some(bounds)), |_, _, _, _| {})
                        .absolute()
                        .top_0()
                        .left_0()
                        .size_full(),
                )
        };
        let overflow_menu = overflow_open
            .then(|| self.header_overflow_menu(open, secondary, window, cx))
            .flatten();
        // The title keeps 96 (48 when narrow), or its whole width when shorter, so a short name is
        // not padded away from its marks.
        let account = self.discord_account_label(&open.key);
        let title_tip = if direct { format!("Open profile for {}", open.title) } else { open.title.clone() };
        let title_cap = if compact { 48. } else { 96. };
        let title = div()
            .id("conversation-title")
            .role(if direct { gpui::Role::Button } else { gpui::Role::Heading })
            .aria_label(if direct { format!("Open profile for {}", open.title) } else { open.title.clone() })
            .flex_initial()
            .min_w(title_floor(&open.title, window, title_cap))
            .truncate()
            .text_size(theme::sized(18.))
            .line_height(theme::sized(23.))
            .font_weight(theme::SEMIBOLD)
            .tooltip(tip(title_tip, direct.then_some("⌘.")))
            .child(open.title.clone());
        let title = if direct {
            title
                .px(px(4.))
                .mx(px(-4.))
                .rounded(px(theme::R_CONTROL))
                .tab_index(0)
                .focus_visible(|style| style.shadow(theme::focus_ring()))
                .cursor_pointer()
                .hover(|style| style.underline())
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(|this, _, _, cx| this.toggle_details(cx)))
        } else {
            title
        };
        let space = open.space.clone().map(|id| Key { id, ..open.key.clone() });
        let line = beside.map(|beside| match beside {
            Beside::Activity(words) => div()
                .min_w_0()
                .truncate()
                .text_color(theme::accent_text())
                .child(words)
                .into_any_element(),
            Beside::Plain(words) => div().min_w_0().truncate().child(words).into_any_element(),
            Beside::Path(subtitle) => div()
                .id("reveal")
                .min_w_0()
                .truncate()
                .hover(|style| style.text_color(theme::text_soft()))
                .cursor_pointer()
                .tooltip(tip("Reveal in sidebar", None))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                // CONTRACT: the sidebar has no "reveal this row" hook (slice B); its Space is shown.
                .on_click(cx.listener(move |this, _, _, cx| match space.clone() {
                    Some(space) => this.go(crate::gui::sidebar::Mode::Space(space), cx),
                    None => this.go(crate::gui::sidebar::Mode::Inbox, cx),
                }))
                .child(subtitle)
                .into_any_element(),
        });
        // Under the title, faint: what is wrong with the connection, whose account this is, then
        // who is typing, how they are, how many are here or where this is.
        let aside = |words: String| div().flex_none().max_w(px(160.)).truncate().child(words).into_any_element();
        let under: Vec<AnyElement> = trouble.map(|words| aside(words.to_owned())).into_iter().chain(account.map(aside)).chain(line).collect();
        drags_window(div())
            .h(px(STRIP))
            .flex_none()
            .overflow_hidden()
            .pl(px(Metrics::FULL.inset))
            .pr(px(end_pad))
            .flex()
            .items_center()
            .children(panel)
            .child(
                div()
                    .id("conversation-face")
                    .flex_none()
                    .when(has_toggle, |face| face.ml(px(12.)))
                    .mr(px(12.))
                    .when_some(self.presence_words(open), |face, words| face.tooltip(tip(words, None)))
                    .child(face),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    // Nothing in this block draws over the call or the buttons, however narrow.
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .child(title)
                            .children((mixed && !tiny).then(|| network_mark(open.key.network, 15., theme::text_faint())))
                            .children(self.encryption_chip(open, compact, tiny, cx))
                            .children(mark)
                            .children(self.disappearing_chip(open, tiny, cx))
                            .children(meeting),
                    )
                    .when(!under.is_empty(), |block| {
                        let mut row = div()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .text_size(theme::sized(11.))
                            .line_height(theme::sized(15.))
                            .text_color(theme::text_faint());
                        for (at, part) in under.into_iter().enumerate() {
                            row = row.children((at > 0).then(|| div().flex_none().child("·"))).child(part);
                        }
                        block.child(row)
                    }),
            )
            .children(live_hint.map(|hint| div().flex_none().ml(px(8.)).child(hint)))
            .children(primary)
            .child(actions.child(overflow_btn))
            .children(overflow_menu)
    }

    /// The phone strip's line under the title, and whether it is said of this moment: who is
    /// typing, how a person is, else where the conversation is or how many are in it. Never
    /// empty, as it is what says the title opens something.
    pub(in crate::gui) fn phone_subtitle(&self, open: &Conversation) -> (String, bool) {
        let typists = self.people_state.hub().typists_in(&open.key);
        if let Some(words) = crate::gui::composer::typing_preview_for(&typists, open.kind != ConversationKind::Direct) {
            return (words, true);
        }
        let words = match open.kind {
            ConversationKind::Direct => self.header_status(&open.key).map(String::from).unwrap_or_default(),
            // A Tiny group's topic is how many are in it, as its adapter writes it.
            ConversationKind::Group if open.key.network == Network::Tiny => open.topic.clone(),
            _ => open.space_title.trim().to_owned(),
        };
        (if words.is_empty() { open.key.network.label().to_owned() } else { words }, false)
    }

    /// Whether the strip's More is open: the desktop's menu, or the phone's sheet.
    pub(in crate::gui) fn header_more_open(&self) -> bool {
        self.conversation_state.header_overflow.get()
    }

    pub(in crate::gui) fn set_header_more(&mut self, open: bool, cx: &mut Context<Self>) {
        self.conversation_state.header_overflow.set(open);
        cx.notify();
    }

    /// The phone strip's More as a bottom sheet: the desktop menu's items, with Search first
    /// (the desktop has it as its own button) and no "Open in New Window".
    pub(in crate::gui) fn phone_more_sheet(&self, window: &Window, cx: &mut Context<Self>) -> Option<Div> {
        if !self.header_more_open() {
            return None;
        }
        let open = self.snapshot.as_ref()?.open.clone()?;
        let body = div()
            .w_full()
            .flex()
            .flex_col()
            .child(crate::gui::phone::sheet_title(open.title.clone()))
            .child(self.header_overflow_items(&open, div().id("phone-actions").w_full().flex().flex_col(), true, cx));
        let close = cx.listener(|this, _: &gpui::MouseDownEvent, _, cx| this.set_header_more(false, cx));
        Some(crate::gui::phone::sheet("phone-more-sheet", f32::from(window.viewport_size().height), body, close))
    }

    fn header_overflow_menu(
        &self,
        open: &Conversation,
        secondary: Vec<gpui::Stateful<Div>>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let anchor = self.conversation_state.header_overflow_anchor.get()?;
        let max_w = (f32::from(window.viewport_size().width) - 16.).max(180.);
        let items = menu()
            .id("conversation-actions")
            .role(gpui::Role::Menu)
            .aria_label("Conversation actions")
            .w(px(240.0_f32.min(max_w)))
            .children(secondary);
        let mut items = self.header_overflow_items(open, items, false, cx);
        let pop_key = open.key.clone();
        items = items.child(menu_item("header-ov-popout", Some("icons/external-link.svg"), "Open in New Window", None).on_click(
            cx.listener(move |this, _, _, cx| {
                this.conversation_state.header_overflow.set(false);
                this.pop_out_conversation(pop_key.clone(), cx);
            }),
        ));
        let items = items
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_down_out(cx.listener(move |this, event: &gpui::MouseDownEvent, _, cx| {
                // Let the trigger's click toggle it once, instead of closing and immediately reopening.
                if !anchor.contains(&event.position) && this.close_header_overflow() {
                    cx.notify();
                }
            }));
        Some(placed("header-overflow-menu", Place::Below(anchor), OverlayLayer::Menu, window, items))
    }

    fn header_overflow_items(
        &self,
        open: &Conversation,
        mut items: gpui::Stateful<Div>,
        phone: bool,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<Div> {
        let direct = open.kind == ConversationKind::Direct;
        let can_add = self.can_add_people(open);
        let can_threads = open.key.network == Network::Discord
            && matches!(open.kind, ConversationKind::Channel | ConversationKind::Announcement);
        let can_thread_settings = open.key.network == Network::Discord
            && open.kind == ConversationKind::Thread
            && (open.rights.manage_threads || open.rights.rename);
        let can_setup = open.key.network == Network::Discord && open.space.is_some();
        if phone {
            items = items.child(menu_item("header-ov-search", Some("icons/search.svg"), "Search in conversation", None).on_click(cx.listener(
                |this, _, window, cx| {
                    this.close_header_overflow();
                    this.toggle_conversation_search(window, cx);
                },
            )));
            if !open.encryption.is_unknown() {
                let (key, sealed) = (open.key.clone(), open.encryption.is_sealed());
                let icon = if sealed { "icons/lock.svg" } else { "icons/triangle-alert.svg" };
                items = items.child(menu_item("header-ov-encryption", Some(icon), "Encryption", None).on_click(cx.listener(move |this, _, window, cx| {
                    this.close_header_overflow();
                    this.tiny_open_encryption(&key, sealed, window, cx);
                })));
            }
        }
        // Details (Profile beside a person) and the pinned messages over it.
        items = items.child(
            menu_item("header-ov-details", Some("icons/info.svg"), if direct { "Profile" } else { "Details" }, (!phone).then_some("⌘.")).on_click(
                cx.listener(|this, _, _, cx| {
                    this.conversation_state.header_overflow.set(false);
                    this.toggle_details(cx);
                }),
            ),
        );
        if self.snapshot.as_ref().and_then(|s| s.account(&open.key.account())).is_some_and(|a| a.can.pins) {
            items = items.child(menu_item("header-ov-pins", Some("icons/pin.svg"), "Pinned messages", None).on_click(cx.listener(
                |this, _, _, cx| {
                    this.conversation_state.header_overflow.set(false);
                    this.open_pins(cx);
                },
            )));
        }
        if can_threads {
            items = items.child(menu_item("header-ov-threads", Some("icons/messages-square.svg"), "Threads", None).on_click(
                cx.listener(|this, _, _, cx| {
                    this.conversation_state.header_overflow.set(false);
                    this.toggle_channel_threads(cx);
                }),
            ));
        }
        let can_follow = open.kind == ConversationKind::Announcement
            && self.snapshot.as_ref().and_then(|s| s.account(&open.key.account())).is_some_and(|a| a.can.announcement_follow);
        let discord_thread = open.key.network == Network::Discord && open.kind == ConversationKind::Thread;
        if can_add || can_follow || discord_thread || can_thread_settings || can_setup {
            items = items.child(menu_separator());
        }
        if can_add {
            let conversation = open.clone();
            items = items.child(menu_item("header-ov-add", Some("icons/user-plus.svg"), "Add people", None).on_click(
                cx.listener(move |this, _, window, cx| {
                    this.conversation_state.header_overflow.set(false);
                    this.open_add_people(&conversation, window, cx);
                }),
            ));
        }
        if can_follow {
            let conversation = open.clone();
            items = items.child(menu_item("header-ov-follow", Some("icons/megaphone.svg"), "Follow channel", None).on_click(
                cx.listener(move |this, _, window, cx| {
                    this.conversation_state.header_overflow.set(false);
                    this.open_follow(&conversation, window, cx);
                }),
            ));
        }
        if discord_thread {
            let key = open.key.clone();
            let joined = open.followed;
            let (icon, label) = if joined { ("icons/log-out.svg", "Leave thread") } else { ("icons/log-in.svg", "Join thread") };
            items = items.child(menu_item("header-ov-thread-follow", Some(icon), label, None).on_click(cx.listener(move |this, _, _, cx| {
                this.conversation_state.header_overflow.set(false);
                this.toggle_follow_thread(key.clone(), !joined, cx);
            })));
        }
        if can_thread_settings {
            items = items.child(menu_item("header-ov-thread-settings", Some("icons/pencil.svg"), "Thread settings", None).on_click(
                cx.listener(|this, _, _, cx| {
                    this.conversation_state.header_overflow.set(false);
                    this.composer_toggle_thread_settings(cx);
                }),
            ));
        }
        if can_setup {
            let space = Key { id: open.space.clone().unwrap_or_default(), ..open.key.clone() };
            items = items.child(menu_item("header-ov-setup", Some("icons/list.svg"), "Server setup", None).on_click(
                cx.listener(move |this, _, _, cx| {
                    this.conversation_state.header_overflow.set(false);
                    this.open_server_gate(space.clone(), cx);
                }),
            ));
        }
        // The official app, for a network whose call lives there. Teams' primary button is "Meet";
        // a phone's strip has no room to send people away.
        let elsewhere = (phone || open.key.network == Network::Teams) && open.call == protocol::CallSupport::Handoff;
        if !phone || elsewhere {
            items = items.child(menu_separator());
        }
        if elsewhere {
            let key = open.key.clone();
            let words = crate::gui::call::handoff_label(open.key.network);
            items = items.child(menu_item("header-ov-open-in", Some("icons/arrow-up-right.svg"), words, None).on_click(
                cx.listener(move |this, _, _, cx| {
                    this.conversation_state.header_overflow.set(false);
                    this.call_handoff(key.clone(), cx);
                }),
            ));
        }
        items
    }

    /// The Discord account's name, when two Discord accounts are signed in.
    fn discord_account_label(&self, key: &Key) -> Option<String> {
        if key.network != Network::Discord {
            return None;
        }
        let snapshot = self.snapshot.as_ref()?;
        let signed: Vec<_> = snapshot.accounts.iter().filter(|account| account.key.network == Network::Discord && account.link != Link::SignedOut).collect();
        if signed.len() < 2 {
            return None;
        }
        signed.iter().find(|account| account.key == key.account()).and_then(|account| (!account.name.is_empty()).then(|| account.name.clone()))
    }

    /// Whether the conversation is end-to-end encrypted, where its network says. Sealed is a quiet
    /// 12px green lock with no words (its tooltip says what it means, a click opens Encryption
    /// where the safety numbers are) and goes when the row is `tiny`. A plaintext conversation
    /// keeps its amber warning for good, words included while there is room; it is never called
    /// encrypted.
    fn encryption_chip(&self, open: &Conversation, compact: bool, tiny: bool, cx: &mut Context<Self>) -> Option<gpui::Stateful<Div>> {
        if open.encryption.is_unknown() {
            return None;
        }
        let sealed = open.encryption.is_sealed();
        if sealed && tiny {
            return None;
        }
        let (icon, tone) = if sealed { ("icons/lock.svg", theme::online()) } else { ("icons/triangle-alert.svg", theme::warning()) };
        let show_words = !sealed && !compact;
        let conversation = open.key.clone();
        Some(
            div()
                .id("conversation-encryption")
                .flex_none()
                .self_center()
                .h(px(20.))
                .when(!show_words, |el| el.w(px(20.)).justify_center())
                .when(show_words, |el| el.px(px(5.)).gap(px(4.)))
                .rounded(px(theme::R_CONTROL))
                .flex()
                .items_center()
                .cursor_pointer()
                .type_micro()
                .font_weight(theme::MEDIUM)
                .text_color(tone)
                .hover(|style| style.bg(theme::hover()).text_color(theme::text()))
                .tooltip(tip(open.encryption.explained(), None))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |this, _, window, cx| this.tiny_open_encryption(&conversation, sealed, window, cx)))
                .child(glyph(icon, 12., tone))
                .when(show_words, |el| el.child("Not encrypted")),
        )
    }

    /// The conversation's disappearing-messages timer, drawn quietly inline: a 12px clock and the
    /// duration in faint text, no border and no fill. A click opens Details. Goes when `tiny`.
    fn disappearing_chip(&self, open: &Conversation, tiny: bool, cx: &mut Context<Self>) -> Option<gpui::Stateful<Div>> {
        if tiny {
            return None;
        }
        let secs = open.disappearing.filter(|&s| s > 0)?;
        let label = protocol::format_disappearing(secs);
        let tip_words = if open.key.network == Network::Telegram {
            format!("Auto-delete: {label} · Click to manage")
        } else {
            format!("Disappearing messages: {label} · Click to manage")
        };
        Some(
            div()
                .id("conversation-disappearing")
                .flex_none()
                .self_center()
                .h(px(20.))
                .gap(px(3.))
                .flex()
                .items_center()
                .cursor_pointer()
                .type_micro()
                .text_color(theme::text_faint())
                .hover(|style| style.text_color(theme::text_soft()))
                .tooltip(tip(tip_words, None))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(|this, _, _, cx| this.toggle_details(cx)))
                .child(glyph("icons/clock.svg", 12., theme::text_faint()))
                .child(label),
        )
    }

    /// Today's meeting for this chat: the time, and Join when the link is https.
    fn meeting_chip(&self, open: &Conversation, compact: bool, cx: &mut Context<Self>) -> Option<gpui::Stateful<Div>> {
        if open.key.network != Network::Teams {
            return None;
        }
        let event = self.sidebar_state.home.upcoming.iter().find(|event| {
            event.conversation == open.key.id && (self.sidebar_state.home.upcoming_account.is_empty() || self.sidebar_state.home.upcoming_account == open.key.account)
        })?;
        let base_label = crate::gui::time::meeting_display(event, crate::view::now());
        let join = event.join_url.clone();
        let can_join = join.starts_with("https://");
        let full_label = if can_join { format!("{base_label} · Join") } else { base_label.clone() };
        let shown_label = if compact { base_label } else { full_label.clone() };
        Some(
            div()
                .id("conversation-meeting")
                .flex_none()
                .self_center()
                .h(px(20.))
                .px(px(7.))
                .rounded_full()
                .bg(theme::raised())
                .flex()
                .items_center()
                .gap(px(4.))
                .type_micro()
                .font_weight(theme::MEDIUM)
                .text_color(theme::text_soft())
                .tooltip(tip(full_label, None))
                .when(can_join, |chip| {
                    chip.cursor_pointer()
                        .hover(|style| style.text_color(theme::text()))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.close_header_overflow();
                            let pane = this.pane(cx);
                            pane.update(cx, |pane, cx| pane.open_external_link(&join, window, cx));
                        }))
                })
                .child(glyph("icons/calendar.svg", 12., theme::text_soft()))
                .child(shown_label),
        )
    }

    /// How many are in a conversation and how many of them are here now, asked for when its strip
    /// is first drawn and again once a minute while it stays. `None` until the network has said.
    fn head_count(&self, open: &Conversation, cx: &mut Context<Self>) -> Option<(u32, Option<u32>)> {
        let counts = &self.conversation_state.head_counts;
        let held = counts.borrow().get(&open.key).copied();
        if held.is_none_or(|(asked, _)| asked.elapsed() >= COUNT_EVERY) {
            counts.borrow_mut().insert(open.key.clone(), (Instant::now(), held.and_then(|(_, count)| count)));
            let (key, this) = (open.key.clone(), cx.weak_entity());
            crate::gui::people::ask_later(cx, Request::ConversationInfo { conversation: key.clone() }, move |answer, cx| {
                let Ok(Response::ConversationInfo { info }) = answer else { return };
                let Some(members) = info.members else { return };
                let _ = this.update(cx, |this, cx| {
                    this.conversation_state.head_counts.borrow_mut().insert(key, (Instant::now(), Some((members, info.online))));
                    cx.notify();
                });
            });
        }
        held.and_then(|(_, count)| count)
    }

    /// The line under the title (07 §1): active typing/recording status first, then of a direct
    /// conversation the person's presence and status; of a group how many are in it; elsewhere
    /// where it is (`Space › group`) and its topic.
    fn beside(&self, open: &Conversation, cx: &mut Context<Self>) -> Option<Beside> {
        let typists = self.people_state.hub().typists_in(&open.key);
        if let Some(words) = crate::gui::composer::typing_preview_for(&typists, open.kind != ConversationKind::Direct) {
            return Some(Beside::Activity(words));
        }
        if open.kind == ConversationKind::Direct {
            if let Some(mut line) = self.peer_line(&open.key) {
                // A call the strip's own Join pill or our active call already shows is not said twice.
                let call_already_shown = (open.call == protocol::CallSupport::Native
                    && open.occupants.as_ref().is_some_and(|o| o.total > 0 || o.live))
                    || self.snapshot.as_ref().and_then(|s| s.call.as_ref()).is_some_and(|c| {
                        c.state == protocol::CallState::Joined
                            && open.peer.as_deref().is_some_and(|p| c.participants.iter().any(|u| u.id == p))
                    });
                if call_already_shown && line.word == "In a call" {
                    line.word = "";
                }
                let words = [line.word, line.extra.as_str()].into_iter().filter(|part| !part.is_empty()).collect::<Vec<_>>().join(" · ");
                return (!words.is_empty()).then_some(Beside::Plain(words));
            }
        }
        // A Tiny group sits with the direct messages, which is no place to name: it says how many
        // people are in it (its topic, as the adapter writes it).
        if open.kind == ConversationKind::Group && open.key.network == Network::Tiny && !open.topic.is_empty() {
            return Some(Beside::Plain(open.topic.clone()));
        }
        // A group is in no place either.
        if open.kind == ConversationKind::Group {
            let (members, online) = self.head_count(open, cx)?;
            return Some(Beside::Plain(people_line(members, online)));
        }
        let path = if open.key.network == Network::Tiny && matches!(open.kind, ConversationKind::Channel | ConversationKind::Voice) {
            let mut logged = self.conversation_state.tiny_line_logged.borrow_mut();
            if logged.as_ref() != Some(&open.key) {
                *logged = Some(open.key.clone());
                // No names in the log: only that the line left chatd's "Rooms" bucket out.
                tracing::info!("tinyclient: header: a Tiny channel says its server and topic");
            }
            tiny_channel_line(&open.space_title, &open.topic)
        } else {
            path_line(&open.subtitle())
        };
        (!path.is_empty()).then_some(Beside::Path(path))
    }
}

impl Shell {
    /// What leads a conversation's first message: its picture, its name and one line of what is
    /// already known about it, on the message rows' own left edge.
    pub(super) fn conversation_start(&self, key: &Key, metrics: Metrics, cx: &mut Context<Self>) -> Option<Div> {
        let open = self.snapshot.as_ref()?.open.as_ref().filter(|open| &open.key == key)?;
        let person = open.peer.as_ref().and_then(|peer| self.people_state.hub().person(&Key { id: peer.clone(), ..key.clone() }));
        let facts = start_facts(open, person.as_ref().map_or("", |person| person.handle.as_str()));
        // A Tiny group's topic is its head count, which the facts already say.
        let counted = open.kind == ConversationKind::Group && open.key.network == Network::Tiny;
        let topic = (open.kind != ConversationKind::Direct && !counted && !open.topic.trim().is_empty()).then(|| open.topic.trim().to_owned());
        Some(
            div()
                .w_full()
                .px(px(metrics.inset))
                .pt(px(32.))
                .pb(px(8.))
                .flex()
                .flex_col()
                .items_start()
                .child(self.conversation_avatar(open, 64., theme::canvas(), cx))
                .child(
                    spoken(gpui::Role::Heading, open.title.clone())
                        .mt(px(12.))
                        .max_w_full()
                        .truncate()
                        .type_headline()
                        .text_color(theme::text())
                        .child(open.title.clone()),
                )
                .child(div().mt(px(2.)).max_w_full().type_ui().text_color(theme::text_soft()).child(facts))
                .children(topic.map(|topic| div().mt(px(8.)).max_w(px(MEASURE)).line_clamp(3).type_ui().text_color(theme::text_soft()).child(topic))),
        )
    }
}

/// "Direct message on Discord · yusuf.demirci", "Channel in Moss & Lichen": only what the
/// conversation's row and the person's card already say.
fn start_facts(open: &Conversation, handle: &str) -> String {
    let network = open.key.network.label();
    let what = match open.kind {
        _ if open.special == protocol::Special::Saved => "Your own notes",
        ConversationKind::Direct => "Direct message",
        ConversationKind::Group => "Group",
        ConversationKind::Voice => "Voice channel",
        ConversationKind::Announcement => "Announcement channel",
        ConversationKind::Forum => "Forum",
        ConversationKind::Thread => "Thread",
        ConversationKind::Channel if open.private => "Private channel",
        ConversationKind::Channel => "Channel",
    };
    let space = open.space_title.trim();
    let place = if open.kind.is_direct() || space.is_empty() { format!("{what} on {network}") } else { format!("{what} in {space}") };
    let more = match open.kind {
        ConversationKind::Direct => handle.trim_start_matches('@').trim(),
        ConversationKind::Group if open.key.network == Network::Tiny => open.topic.trim(),
        _ => "",
    };
    if more.is_empty() { place } else { format!("{place} · {more}") }
}

/// The most a title holds on to as the row narrows: `cap`, or all of it when it is shorter.
fn title_floor(title: &str, window: &Window, cap: f32) -> gpui::Pixels {
    let mut style = window.text_style();
    style.font_weight = theme::SEMIBOLD;
    let run = style.to_run(title.len());
    let width = window.text_system().shape_line(title.to_owned().into(), theme::sized(18.), &[run]).width;
    width.ceil().min(px(cap))
}

/// What stands under the title. Only a place reveals the sidebar.
enum Beside {
    Activity(String),
    Plain(String),
    Path(String),
}

/// "4 people, 3 online".
fn people_line(members: u32, online: Option<u32>) -> String {
    let noun = if members == 1 { "person" } else { "people" };
    let members = crate::gui::people::thousands(members);
    match online.filter(|online| *online > 0) {
        Some(online) => format!("{members} {noun}, {} online", crate::gui::people::thousands(online)),
        None => format!("{members} {noun}"),
    }
}

/// A Tiny channel's line: its server and topic. chatd files every channel under one "Rooms"
/// group, which is not a place worth naming.
fn tiny_channel_line(server: &str, topic: &str) -> String {
    [server.trim(), topic.trim()].into_iter().filter(|part| !part.is_empty()).collect::<Vec<_>>().join(" · ")
}

/// One path glyph everywhere: `›`.
// CONTRACT: `Conversation::subtitle` joins with " > "; the protocol could say "›" itself.
pub(super) fn path_line(subtitle: &str) -> String {
    subtitle.replace(" > ", " › ")
}

/// What the network says the other side is, as a tag after the title. A verified account is
/// a badge-check; the rest are words, red where they warn. A bot with no mark of its own gets the
/// row's word for one (`chat::name_mark`).
fn mark(c: &Conversation) -> Option<Div> {
    let (words, color) = match c.mark {
        Some(Mark::Verified) => return Some(div().flex_none().self_center().child(glyph("icons/badge-check.svg", 14., theme::accent_text()))),
        Some(Mark::Scam) => ("Scam", theme::danger()),
        Some(Mark::Fake) => ("Fake", theme::danger()),
        Some(Mark::Guest) => ("Guest", theme::text_soft()),
        Some(Mark::External) => ("External", theme::text_soft()),
        Some(Mark::Deactivated) => ("Deactivated", theme::text_faint()),
        None if c.bot => (if c.key.network == Network::Telegram { "bot" } else { "App" }, theme::text_soft()),
        None => return None,
    };
    Some(
        div()
            .flex_none()
            .self_center()
            .h(px(20.))
            .px(px(6.))
            .rounded(px(theme::R_CHIP))
            .border_1()
            .border_color(color)
            .flex()
            .items_center()
            .type_micro()
            .font_weight(theme::MEDIUM)
            .text_color(color)
            .child(words),
    )
}

#[cfg(test)]
mod tests {
    use super::{header_room, inline_actions, path_line, people_line, start_facts, tiny_channel_line};
    use protocol::{ConversationKind, Network};

    #[test]
    fn the_narrow_windows_header_keeps_the_chat_name_and_warning_clear_of_the_caption() {
        // Three 46 pt caption buttons and their 8 pt clearance. A 392 pt
        // conversation occurs both beside the sidebar and in Discord's split view.
        let room = header_room(392., 146., false);
        assert_eq!(room, 168.);
        assert_eq!(inline_actions(room, 0.), (false, false)); // Both are in More.
        assert!(room - 36. - 28. - 44. >= 48.); // Call, warning and More leave the title its floor.
    }

    #[test]
    fn the_header_spends_only_the_space_taken_by_visible_controls() {
        // No caption buttons when the right pane is beside the conversation.
        let room = header_room(392., 16., false);
        assert_eq!(room, 298.);
        assert_eq!(inline_actions(room, 36. + 28.), (true, true));
        assert_eq!(header_room(392., 16., true), room - 40.); // Sidebar button and gap.
        assert_eq!(inline_actions(228., 0.), (true, true));
        assert_eq!(inline_actions(227., 0.), (true, false));
        assert_eq!(inline_actions(183., 0.), (false, false));
    }

    #[test]
    fn a_groups_line_counts_its_people_and_only_a_known_number_online() {
        assert_eq!(people_line(4, Some(3)), "4 people, 3 online");
        assert_eq!(people_line(1_204, None), "1,204 people");
        assert_eq!(people_line(1, Some(0)), "1 person");
    }

    #[test]
    fn the_start_of_a_conversation_says_only_what_its_row_holds() {
        let mut row = crate::gui::sidebar::tests::row("1", ConversationKind::Direct);
        row.key.network = Network::Discord;
        assert_eq!(start_facts(&row, "@yusuf.demirci"), "Direct message on Discord · yusuf.demirci");
        assert_eq!(start_facts(&row, ""), "Direct message on Discord");
        row.kind = ConversationKind::Channel;
        row.space_title = "Moss & Lichen".into();
        assert_eq!(start_facts(&row, "ignored"), "Channel in Moss & Lichen");
        row.space_title = String::new();
        row.private = true;
        assert_eq!(start_facts(&row, ""), "Private channel on Discord");
    }

    #[test]
    fn the_path_reads_with_one_glyph() {
        assert_eq!(path_line("Moss & Lichen > Trail · Maps and routes"), "Moss & Lichen › Trail · Maps and routes");
        assert_eq!(path_line("a>b"), "a>b");
    }

    #[test]
    fn a_tiny_channel_names_its_server_and_topic_and_never_the_rooms_bucket() {
        assert_eq!(tiny_channel_line("Premier", "Say hi"), "Premier · Say hi");
        assert_eq!(tiny_channel_line("Premier", "  "), "Premier");
        assert_eq!(tiny_channel_line("", "Say hi"), "Say hi");
        assert_eq!(tiny_channel_line("", ""), "");
    }
}
