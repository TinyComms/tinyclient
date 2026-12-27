//! The People drawer, at the right of a Tiny server's screens (home, a voice or text channel, a
//! direct message), and the whole pane where there is no room beside it. Pinned at its top is one
//! search over both lists. Under it, the direct messages of this server, newest first; then the
//! members, grouped under the roles shown separately in the role's colour, then the rest online,
//! then Offline. Hovering a member shows their card (roles, joined, last seen, and their email to
//! those who manage people); right-clicking opens the person menu. I am marked "You".

use super::{model, Float, Modal, Page};
use crate::gui::chrome::{self, End};
use crate::gui::components::{field_on, glyph, icon_button, list_row, pane_title, row_badge, section_header, tip, Avatar};
use crate::gui::layout::{drags_window, TOP_BAR};
use crate::gui::phone::{self, tokens};
use crate::gui::state::Shell;
use crate::gui::theme::{self, Type};
use gpui::{canvas, div, prelude::*, px, AnyElement, Context, Div, Focusable, MouseButton, MouseDownEvent, SharedString, Stateful, Window};
use protocol::{Call, CallState, CallSupport, Content, Conversation, ConversationKind, TinyCommunity, TinyMember, TinyRoom, TinySeat, TINY_FEATURE_DIRECT_CALLS};
use std::rc::Rc;

pub(in crate::gui) const MEMBERS_WIDTH: f32 = 248.;

/// How many direct conversations are shown before "Show all".
const DIRECT_CAP: usize = 8;

/// The direct conversations the drawer lists, and what the list says about itself.
#[derive(Debug)]
struct Directs {
    rows: Vec<Rc<Conversation>>,
    /// How many there are in all, for "Show all (N)".
    total: usize,
    /// The toggle's state: `Some(expanded)` when there are more than the cap and no search is
    /// narrowing the list, else there is no toggle.
    toggle: Option<bool>,
}

/// Direct and group conversations on this server, newest first by last activity. A search shows
/// every match, uncapped; with none, the newest [`DIRECT_CAP`] unless `expanded`.
fn directs_in_server(chats: &[Rc<Conversation>], community: &TinyCommunity, query: &str, expanded: bool) -> Directs {
    let searching = !query.trim().is_empty();
    let mut rows: Vec<Rc<Conversation>> = chats
        .iter()
        .filter(|chat| matches!(chat.kind, ConversationKind::Direct | ConversationKind::Group))
        .filter(|chat| direct_matches(chat, community, query))
        .cloned()
        .collect();
    rows.sort_by(|a, b| b.updated.cmp(&a.updated).then_with(|| a.title.cmp(&b.title)));
    let total = rows.len();
    let toggle = (!searching && total > DIRECT_CAP).then_some(expanded);
    if !searching && !expanded {
        rows.truncate(DIRECT_CAP);
    }
    Directs { rows, total, toggle }
}

/// A conversation answers a search by its title, and, a 1:1, by the other person's display name or
/// email on this server.
fn direct_matches(chat: &Conversation, community: &TinyCommunity, query: &str) -> bool {
    let query = query.trim().to_lowercase();
    if query.is_empty() || chat.title.to_lowercase().contains(&query) {
        return true;
    }
    chat.kind == ConversationKind::Direct
        && chat
            .peer
            .as_deref()
            .and_then(|id| community.member(id))
            .is_some_and(|member| model::name_of(member).to_lowercase().contains(&query) || member.email.to_lowercase().contains(&query))
}

/// Quick call action shown on hover for a direct or group row in the Tiny server column.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DirectCallAction {
    Call,
    Join,
}

/// Live-call metadata derived for a Tiny direct or group conversation row.
#[derive(Clone, Debug, PartialEq, Eq)]
struct DirectRowCall {
    live: bool,
    mine: bool,
    /// How many are in its call. 0 while a call I am starting has no one yet.
    count: u32,
    quick_action: Option<DirectCallAction>,
}

fn is_group_direct(chat: &Conversation) -> bool {
    chat.kind == ConversationKind::Group
}

fn direct_row_call(chat: &Conversation, active_call: Option<&Call>, direct_calls_supported: bool) -> DirectRowCall {
    let mine = active_call.is_some_and(|call| call.conversation == chat.key && !matches!(call.state, CallState::Failed { .. }));
    let occupants = chat.occupants.as_ref().map_or(0, |occupants| occupants.total);
    let live = mine || occupants > 0;
    let count = occupants.max(active_call.filter(|_| mine).map_or(0, |call| call.participants.len() as u32));
    let can_call = match chat.call {
        CallSupport::Native | CallSupport::Handoff => true,
        CallSupport::Restricted => false,
        CallSupport::None => direct_calls_supported,
    };
    let quick_action = if mine || chat.call == CallSupport::Restricted {
        None
    } else if live {
        Some(DirectCallAction::Join)
    } else if can_call {
        Some(DirectCallAction::Call)
    } else {
        None
    };
    DirectRowCall { live, mine, count, quick_action }
}

/// How many are in a conversation's call, when one is up.
pub(super) fn live_count(chat: &Conversation, active_call: Option<&Call>, direct_calls_supported: bool) -> Option<u32> {
    let call = direct_row_call(chat, active_call, direct_calls_supported);
    call.live.then_some(call.count)
}

/// The pill of a conversation whose call is up: a speaker and how many are in it.
pub(in crate::gui) fn live_pill(count: u32) -> Div {
    div()
        .flex_none()
        .px(px(5.))
        .h(px(16.))
        .rounded(px(theme::R_CHIP))
        .bg(theme::positive_soft())
        .flex()
        .items_center()
        .gap(px(3.))
        .child(glyph("icons/volume-2.svg", 11., theme::positive()))
        .child(div().type_micro().font_weight(theme::SEMIBOLD).text_color(theme::positive()).child(if count > 0 { count.to_string() } else { "Live".to_owned() }))
}

fn direct_live_tooltip(chat: &Conversation, mine: bool) -> String {
    let count = chat.occupants.as_ref().map_or(0, |occupants| occupants.total);
    if mine {
        if count > 1 {
            format!("You're in this call · {count} in call")
        } else {
            "You're in this call".to_owned()
        }
    } else if count > 0 {
        format!("{count} in call · Click to open")
    } else {
        "Active call".to_owned()
    }
}

impl Shell {
    /// The drawer, `width` wide, once the page has loaded. `replaces`: it is the whole pane, so it
    /// has a way back and no edge of its own.
    pub(in crate::gui) fn tiny_members_drawer(&self, width: f32, replaces: bool, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let page = self.tiny_page_facts()?;
        let query = self.tiny_state.search_input.read(cx).text().to_owned();
        let searching = !query.trim().is_empty();
        let groups = model::groups(page.community, page.live, &query);
        let directs = directs_in_server(&self.tiny_chats(), page.community, &query, self.tiny_state.directs_expanded);
        let focused = self.tiny_state.search_input.focus_handle(cx).is_focused(window);
        let phone = phone::active();

        let mut list = div().id("tiny-members").flex_1().min_h_0().overflow_y_scroll().pb(px(12.)).flex().flex_col();
        // With words typed, a section with no match is not shown; with none, Direct messages stays
        // where it is, saying so when it is empty.
        if !searching || !directs.rows.is_empty() {
            list = self.direct_section(list, &page, &directs, cx);
        }
        if groups.is_empty() && directs.rows.is_empty() && searching {
            list = list.child(div().px(px(theme::PANE_PAD)).pt(px(12.)).whitespace_normal().type_ui().text_color(theme::text_soft()).child(format!("Nobody called “{}”", query.trim())));
        }
        if !groups.is_empty() && !directs.rows.is_empty() {
            list = list.child(div().flex_none().mx(px(theme::PANE_PAD)).mt(px(8.)).h(px(1.)).bg(theme::hairline()));
        }
        for group in &groups {
            let color = group.color.map(gpui::rgb).unwrap_or(theme::text_faint());
            list = list.child(
                div()
                    .flex_none()
                    .h(px(theme::SECTION + 4.))
                    .px(px(theme::PANE_PAD))
                    .pb(px(4.))
                    .flex()
                    .items_end()
                    .gap(px(6.))
                    .type_micro()
                    .text_color(theme::text_faint())
                    .when(group.color.is_some(), |header| header.child(div().flex_none().mb(px(4.)).size(px(8.)).rounded_full().bg(color)))
                    .child(div().flex_1().min_w_0().truncate().child(if phone { group.title.clone() } else { format!("{} — {}", group.title.to_uppercase(), group.people.len()) })),
            );
            for user_id in &group.people {
                if let Some(member) = page.community.member(user_id) {
                    list = list.child(self.tiny_member_row(&page, member, group.offline, cx));
                }
            }
        }

        let back = replaces.then(|| {
            icon_button("tiny-drawer-back", "icons/chevron-left.svg", false)
                .when(phone, |back| back.size(px(tokens::TOUCH)).aria_label("Back"))
                .tooltip(tip("Back", None))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(|this, _, _, cx| {
                    this.tiny_state.drawer_asked = false;
                    cx.notify();
                }))
        });
        let strip = drags_window(div())
            .h(px(if phone { tokens::NAV } else { TOP_BAR }))
            .flex_none()
            .overflow_hidden()
            .pl(px(if phone { 4. } else { 12. }))
            .pr(px(chrome::end_pad(End::Right, 12.)))
            .border_b_1()
            .border_color(theme::hairline())
            .flex()
            .items_center()
            .gap(px(8.))
            .children(back)
            .child(pane_title("People"))
            // The window's own buttons sit over this strip's right end: a hairline keeps the title
            // off them, as the pane's top bar does.
            .when(chrome::end_pad(End::Right, 12.) > 12., |strip| strip.child(div().flex_none().w(px(1.)).h(px(16.)).bg(theme::hairline())));
        Some(
            div()
                .relative()
                .w(px(width))
                .h_full()
                .flex_none()
                .flex()
                .flex_col()
                .bg(if phone { theme::canvas() } else { theme::sidebar() })
                .when(!replaces, |drawer| drawer.border_l_1().border_color(theme::hairline()))
                .child(strip)
                .child(
                    div()
                        .flex_none()
                        .px(px(12.))
                        .pt(px(12.))
                        .pb(px(4.))
                        .child(field_on(focused, theme::canvas()).when(phone, |field| field.h(px(super::messages::field_height()))).child(glyph("icons/search.svg", 14., theme::text_faint())).child(div().flex_1().min_w_0().child(self.tiny_state.search_input.clone()))),
                )
                .child(div().flex_1().min_h_0().child(crate::gui::components::scroll::scroll_page("tiny-members-scroll-frame", list)))
                .child(
                    canvas(|bounds, _, _| super::layer::note_members_bounds(bounds), |_, _, _, _| {})
                        .absolute()
                        .top_0()
                        .left_0()
                        .size_full(),
                )
                .into_any_element(),
        )
    }

    /// Direct messages of this server, newest first: the header with its New button, the rows, and
    /// "Show all (N)" / "Show fewer" under them.
    fn direct_section(&self, mut list: Stateful<Div>, page: &Page, directs: &Directs, cx: &mut Context<Self>) -> Stateful<Div> {
        let phone = phone::active();
        // In capitals and on the same edge as the role groups under it.
        let header = section_header(if phone { "Direct messages" } else { "DIRECT MESSAGES" }, true)
            .pr(px(theme::PANE_PAD - 4.))
            .when(phone, |header| header.h(px(tokens::TOUCH)).items_center().pb(px(0.)).pr(px(4.)))
            .child(div().flex_1())
            .child(
                div()
                    .id("tiny-direct-add")
                    .role(gpui::Role::Button)
                    .aria_label("New direct message")
                    .size(px(if phone { tokens::TOUCH } else { 18. }))
                    .rounded(px(theme::R_CHIP))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .tab_index(0)
                    .hover(|style| style.bg(theme::hover()))
                    .focus_visible(|style| style.shadow(theme::focus_ring()))
                    .tooltip(tip("New direct message", None))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.tiny_open_modal(Modal::NewDirect, window, cx);
                    }))
                    .child(glyph("icons/plus.svg", if phone { 18. } else { 14. }, theme::text_soft())),
            );
        list = list.child(header);
        if directs.rows.is_empty() {
            return list.child(div().px(px(theme::PANE_PAD)).pb(px(4.)).type_small().text_color(theme::text_faint()).child("No direct messages yet"));
        }
        for chat in &directs.rows {
            list = list.child(if phone { self.tiny_message_row("tiny-people-message", page, chat, cx) } else { self.direct_row(page, chat, cx) });
        }
        if let Some(expanded) = directs.toggle {
            let label = if expanded { "Show fewer".to_owned() } else { format!("Show all ({})", directs.total) };
            let more = div()
                .gap(px(8.))
                .child(div().size(px(20.)).flex_none().flex().items_center().justify_center().child(glyph(if expanded { "icons/chevron-up.svg" } else { "icons/ellipsis.svg" }, 14., theme::text_faint())))
                .child(div().flex_1().min_w_0().truncate().type_ui().text_color(theme::text_faint()).child(label));
            list = list.child(
                list_row("tiny-direct-show-all", theme::row_height(theme::ROW_ONE), false, false, more).on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        this.tiny_state.directs_expanded = !this.tiny_state.directs_expanded;
                        cx.notify();
                    }),
                ),
            );
        }
        list
    }

    /// A direct or group conversation row: picture (or group badge), presence dot, live-call pill,
    /// hover quick Call/Join button, unread badge, and context menu.
    fn direct_row(&self, page: &Page, chat: &Rc<Conversation>, cx: &mut Context<Self>) -> Stateful<Div> {
        let selected = self.open.as_ref().is_some_and(|open| open == &chat.key);
        let badge = row_badge(chat);
        let unread = badge.is_some();
        let active_call = self.snapshot.as_ref().and_then(|snapshot| snapshot.call.as_ref());
        let call_info = direct_row_call(chat, active_call, page.community.has(TINY_FEATURE_DIRECT_CALLS));
        let group_chat = is_group_direct(chat);
        let tone = if selected || unread || call_info.live { theme::text() } else { theme::text_soft() };
        let peer_id = chat.peer.as_deref();
        let avatar_key = peer_id.map(|id| page.key(id)).unwrap_or_else(|| chat.key.clone());
        let picture = peer_id
            .and_then(|id| page.picture(id))
            .or_else(|| chat.avatar.as_ref().and_then(|file| file.path.as_deref()).map(std::path::PathBuf::from));
        let has_picture = picture.is_some();
        let avatar_el: AnyElement = if group_chat && !has_picture {
            div()
                .size(px(20.))
                .flex_none()
                .rounded_full()
                .bg(theme::hover())
                .flex()
                .items_center()
                .justify_center()
                .child(glyph("icons/users.svg", 12., theme::text_soft()))
                .into_any_element()
        } else {
            let mut avatar = Avatar::new(&avatar_key, &chat.title, 20.).image_at(picture);
            if let Some(presence) = peer_id.and_then(|id| page.online(id)) {
                avatar = avatar.presence(presence, theme::row_surface(selected));
            }
            avatar.build().into_any_element()
        };
        let row_group: SharedString = format!("tiny-direct-row-{}", chat.key.id).into();
        let live_pill = call_info.live.then(|| {
            live_pill(call_info.count)
                .id(SharedString::from(format!("tiny-direct-live-{}", chat.key.id)))
                .tooltip(tip(direct_live_tooltip(chat, call_info.mine), None))
        });
        let quick_button = call_info.quick_action.map(|action| {
            let call_key = chat.key.clone();
            let join = action == DirectCallAction::Join;
            let tip_words = if join {
                format!("Join call in {}", chat.title)
            } else {
                format!("Call {}", chat.title)
            };
            div()
                .id(SharedString::from(format!("tiny-direct-call-{}", chat.key.id)))
                .role(gpui::Role::Button)
                .aria_label(tip_words.clone())
                .flex_none()
                .size(px(22.))
                .rounded(px(theme::R_CHIP))
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .invisible()
                .group_hover(row_group.clone(), |style| style.visible())
                .when(join, |btn| {
                    btn.bg(theme::positive_soft())
                        .hover(|style| style.bg(theme::over(theme::hover(), theme::positive_soft())))
                })
                .when(!join, |btn| btn.hover(|style| style.bg(theme::selected())))
                .tooltip(tip(tip_words, None))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.call_start(call_key.clone(), cx);
                }))
                .child(glyph("icons/phone.svg", 13., if join { theme::positive() } else { theme::text_soft() }))
        });
        let content = div()
            .gap(px(8.))
            .child(avatar_el)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .type_ui()
                            .when(unread || call_info.live, |name| name.font_weight(theme::MEDIUM))
                            .text_color(tone)
                            .child(chat.title.clone()),
                    )
                    .when(group_chat && has_picture, |title| {
                        title.child(
                            div()
                                .id(SharedString::from(format!("tiny-direct-group-{}", chat.key.id)))
                                .flex_none()
                                .tooltip(tip("Group chat", None))
                                .child(glyph("icons/users.svg", 12., theme::text_faint())),
                        )
                    }),
            )
            .children(live_pill)
            .children(quick_button)
            .children(badge);
        let key = chat.key.clone();
        let title = chat.title.clone();
        let menu_member = peer_id.filter(|id| page.community.member(id).is_some()).map(str::to_owned);
        let menu_chat = Rc::clone(chat);
        list_row(SharedString::from(format!("tiny-direct-{}", key.id)), theme::row_height(theme::ROW_ONE), selected, false, content)
            .group(row_group)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, _, cx| this.select(key.clone(), &title, cx)),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                    if let Some(user_id) = menu_member.clone() {
                        this.tiny_open_float(Float::Person { user_id, at: event.position }, cx);
                    } else {
                        this.open_menu(crate::gui::layout::Menu::Row(Rc::clone(&menu_chat), event.position), cx);
                    }
                }),
            )
    }

    fn member_seat<'a>(&self, page: &'a Page<'a>, member: &TinyMember) -> Option<(&'a TinyRoom, TinySeat)> {
        let (room, raw) = model::seat_of(page.community, &member.user_id)?;
        let me = member.user_id == page.me;
        let call = self.tiny_call().filter(|call| call.conversation.id == room.id);
        let mut seat = super::channel::as_heard(raw, me, call.as_ref());
        if me {
            if let Some(call) = call.as_ref().filter(|call| call.state == CallState::Joined) {
                seat.sharing |= crate::gui::call::stage::sending(call, Content::Share);
                seat.camera |= crate::gui::call::stage::sending(call, Content::Camera);
            }
        }
        Some((room, seat))
    }

    fn tiny_member_row(&self, page: &Page, member: &TinyMember, offline: bool, cx: &mut Context<Self>) -> AnyElement {
        let name = model::name_of(member);
        let me = member.user_id == page.me;
        let mut avatar = Avatar::new(&page.key(&member.user_id), &name, 32.).image_at(page.picture(&member.user_id));
        if let Some(presence) = page.online(&member.user_id) {
            avatar = avatar.presence(presence, theme::sidebar());
        }
        let color = model::color_of(page.community, member)
            .map(|c| theme::role_color_on(c, theme::sidebar(), 4.5))
            .unwrap_or(theme::text());
        let seat = self.member_seat(page, member);
        let second: Option<AnyElement> = if member.timeout_until.is_some() {
            Some(div().min_w_0().truncate().type_small().text_color(theme::warning()).child("Timed out").into_any_element())
        } else if let Some((room, heard)) = seat {
            let glyphs = super::column::seat_glyphs(&heard);
            let speaking = heard.speaking && !heard.server_muted;
            Some(
                div()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .child(glyph("icons/volume-2.svg", 11., if speaking { theme::positive() } else { theme::text_faint() }))
                    .child(div().min_w_0().truncate().type_small().text_color(theme::text_soft()).child(format!("In {}", room.name)))
                    .when(!glyphs.is_empty(), |row| {
                        row.child(div().flex_none().flex().items_center().gap(px(3.)).children(glyphs.into_iter().map(|(icon, tone, words)| {
                            div()
                                .id(SharedString::from(format!("tiny-member-glyph-{}-{icon}", member.user_id)))
                                .tooltip(tip(words, None))
                                .child(glyph(icon, 12., tone))
                        })))
                    })
                    .into_any_element(),
            )
        } else {
            None
        };
        let hovered = self.tiny_state.card.as_ref().is_some_and(|(id, _)| *id == member.user_id);
        let (hover_id, menu_id, open_id) = (member.user_id.clone(), member.user_id.clone(), member.user_id.clone());
        div()
            .id(SharedString::from(format!("tiny-member-{}", member.user_id)))
            .flex_none()
            .w_full()
            .h(px(theme::row_height(44.)))
            .px(px(theme::INSET))
            .cursor_pointer()
            .child(
                div()
                    .size_full()
                    .px(px(8.))
                    .rounded(px(theme::R_CONTROL))
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .when(hovered, |row| row.bg(theme::hover()))
                    .when(offline, |row| row.opacity(0.45))
                    .child(avatar.build())
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .min_w_0()
                                    .flex()
                                    .items_center()
                                    .gap(px(6.))
                                    .child(div().flex_initial().min_w_0().truncate().type_ui().font_weight(theme::MEDIUM).text_color(color).child(name))
                                    .when(model::is_owner(member), |row| row.child(glyph("icons/crown.svg", 12., theme::warning())))
                                    .when(me, |row| row.child(super::channel::chip("You", theme::text_soft(), theme::hover()))),
                            )
                            .children(second),
                    ),
            )
            .map(|row| {
                // A finger does not hover: it rests on the row for their sheet.
                if phone::active() {
                    return row.relative().child(self.tiny_person_hold(hover_id, cx));
                }
                row.on_hover(cx.listener(move |this, over: &bool, window, cx| {
                    let y = f32::from(window.mouse_position().y);
                    this.tiny_hover_card(&hover_id, *over, y, cx);
                }))
            })
            .on_click(cx.listener(move |this, _, window, cx| this.tiny_open_modal(super::Modal::Profile(open_id.clone()), window, cx)))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event: &MouseDownEvent, _, cx| this.tiny_open_float(Float::Person { user_id: menu_id.clone(), at: event.position }, cx)),
            )
            .into_any_element()
    }

    /// The card beside a hovered member: who they are here.
    pub(super) fn tiny_person_card(&self, page: &Page, member: &TinyMember, wide: bool) -> Div {
        let name = model::name_of(member);
        let mut avatar = Avatar::new(&page.key(&member.user_id), &name, if wide { 72. } else { 56. }).image_at(page.picture(&member.user_id));
        if let Some(presence) = page.online(&member.user_id) {
            avatar = avatar.presence(presence, theme::overlay());
        }
        let color = model::color_of(page.community, member)
            .map(|c| theme::role_color_on(c, theme::overlay(), 4.5))
            .unwrap_or(theme::text());
        let roles = model::roles_of(page.community, member);
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |since| since.as_secs() as i64);
        let joined = protocol::tiny_unix(&member.created_at).map(crate::gui::time::date);
        let online = page.online(&member.user_id) == Some(protocol::Presence::Online);
        let seen = if online {
            Some("Online now".to_owned())
        } else {
            member.last_seen_at.as_deref().and_then(protocol::tiny_unix).map(|at| format!("Last seen {}", model::relative(now, at)))
        };
        let timeout = member.timeout_until.as_deref().and_then(protocol::tiny_unix).filter(|until| *until > now).map(|until| format!("Timed out, ends {}", model::relative(now, until)));
        let fact = |label: &'static str, value: String| {
            div().flex().flex_col().gap(px(2.)).child(div().type_micro().text_color(theme::text_faint()).child(if phone::active() { label.to_owned() } else { label.to_uppercase() })).child(div().type_ui().text_color(theme::text()).child(value))
        };
        let legacy_role = page.community.roles.is_empty().then(|| model::role_word(&member.role));
        let mut card = div()
            .w(px(if wide { 340. } else { 280. }))
            .max_w_full()
            .flex()
            .flex_col()
            .gap(px(12.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(12.))
                    .child(avatar.build())
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(6.))
                                    .child(div().min_w_0().truncate().type_title().text_color(color).child(name))
                                    .when(model::is_owner(member), |row| row.child(glyph("icons/crown.svg", 14., theme::warning()))),
                            )
                            .when(member.user_id == page.me, |column| column.child(div().type_small().text_color(theme::text_faint()).child("This is you")))
                            .when(page.may.see_email && !member.email.is_empty(), |column| {
                                column.child(div().min_w_0().truncate().type_small().text_color(theme::text_soft()).child(member.email.clone()))
                            }),
                    ),
            );
        if !roles.is_empty() || legacy_role.is_some() {
            let mut chips = div().flex().flex_wrap().gap(px(4.));
            for role in roles {
                let tone = role.color.as_deref().and_then(model::hex).map(gpui::rgb).unwrap_or(theme::text_faint());
                chips = chips.child(
                    div()
                        .h(px(22.))
                        .px(px(8.))
                        .rounded(px(11.))
                        .bg(theme::hover())
                        .border_1()
                        .border_color(theme::hairline())
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .child(div().size(px(8.)).rounded_full().bg(tone))
                        .child(div().type_small().text_color(theme::text()).child(role.name.clone())),
                );
            }
            if let Some(word) = legacy_role {
                chips = chips.child(super::channel::chip(word, theme::text(), theme::hover()));
            }
            card = card.child(div().flex().flex_col().gap(px(6.)).child(div().type_micro().text_color(theme::text_faint()).child(if phone::active() { "Roles" } else { "ROLES" })).child(chips));
        }
        let mut facts = div().flex().gap(px(24.));
        if let Some(joined) = joined {
            facts = facts.child(fact("Joined", joined));
        }
        if let Some(seen) = seen {
            facts = facts.child(fact("Seen", seen));
        }
        card = card.child(facts);
        if let Some((room, heard)) = self.member_seat(page, member) {
            let glyphs = super::column::seat_glyphs(&heard);
            card = card.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(glyph("icons/volume-2.svg", 14., theme::positive()))
                    .child(div().flex_1().min_w_0().truncate().type_small().text_color(theme::text_soft()).child(format!("In {}", room.name)))
                    .when(!glyphs.is_empty(), |row| {
                        row.child(div().flex_none().flex().items_center().gap(px(4.)).children(glyphs.into_iter().map(|(icon, tone, words)| {
                            div()
                                .id(SharedString::from(format!("tiny-card-glyph-{}-{icon}", member.user_id)))
                                .tooltip(tip(words, None))
                                .child(glyph(icon, 13., tone))
                        })))
                    }),
            );
        }
        if let Some(timeout) = timeout {
            card = card.child(div().flex().items_center().gap(px(6.)).child(glyph("icons/timer.svg", 14., theme::warning())).child(div().type_small().text_color(theme::warning()).child(timeout)));
        }
        card
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::{AccountKey, Key, Network};

    fn account() -> AccountKey {
        AccountKey { network: Network::Tiny, account: "host".into() }
    }

    fn direct(id: &str, title: &str, kind: ConversationKind, updated: i64, peer: Option<&str>) -> Rc<Conversation> {
        let mut chat = Conversation::new(Key::new(&account(), id), kind, title);
        chat.updated = updated;
        chat.peer = peer.map(str::to_owned);
        Rc::new(chat)
    }

    fn people() -> TinyCommunity {
        let mut community = model::blank_community();
        community.members = vec![
            TinyMember { user_id: "ada".into(), display_name: "Ada Lovelace".into(), email: "ada@analytical.example".into(), ..TinyMember::default() },
            TinyMember { user_id: "bo".into(), display_name: "Bo".into(), email: "bo@tiny.example".into(), ..TinyMember::default() },
        ];
        community
    }

    fn twelve() -> Vec<Rc<Conversation>> {
        let mut chats: Vec<Rc<Conversation>> = (0..12).map(|i| direct(&format!("d-{i}"), &format!("User {i:02}"), ConversationKind::Direct, i as i64 * 100, None)).collect();
        chats.push(direct("c", "general", ConversationKind::Channel, 9_999, None));
        chats
    }

    #[test]
    fn directs_are_newest_first_and_capped_with_a_toggle() {
        let shown = directs_in_server(&twelve(), &people(), "", false);
        assert_eq!(shown.total, 12);
        assert_eq!(shown.rows.len(), DIRECT_CAP);
        assert_eq!(shown.rows[0].title, "User 11");
        assert_eq!(shown.rows[DIRECT_CAP - 1].title, "User 04");
        assert_eq!(shown.toggle, Some(false), "Show all (12)");
        assert!(shown.rows.iter().all(|chat| chat.kind != ConversationKind::Channel), "text channels are not direct messages");
    }

    #[test]
    fn the_toggle_shows_every_direct_and_back() {
        let all = directs_in_server(&twelve(), &people(), "", true);
        assert_eq!(all.rows.len(), 12);
        assert_eq!(all.toggle, Some(true), "Show fewer");
        let few = directs_in_server(&twelve()[..5], &people(), "", false);
        assert_eq!(few.rows.len(), 5);
        assert_eq!(few.toggle, None, "nothing to expand under the cap");
    }

    #[test]
    fn a_search_is_uncapped_and_has_no_toggle() {
        let found = directs_in_server(&twelve(), &people(), "user", false);
        assert_eq!(found.rows.len(), 12, "every match, not the newest eight");
        assert_eq!(found.toggle, None);
        let one = directs_in_server(&twelve(), &people(), "User 03", false);
        assert_eq!(one.rows.len(), 1);
        assert!(directs_in_server(&twelve(), &people(), "zzz", false).rows.is_empty());
    }

    #[test]
    fn a_search_finds_a_one_to_one_by_the_members_name_or_email() {
        let chats = vec![
            direct("1", "Direct chat", ConversationKind::Direct, 2, Some("ada")),
            direct("2", "Direct chat", ConversationKind::Direct, 1, Some("bo")),
            direct("3", "Crew", ConversationKind::Group, 3, None),
        ];
        let community = people();
        let by_name = directs_in_server(&chats, &community, "lovelace", false);
        assert_eq!(by_name.rows.iter().map(|chat| chat.key.id.as_str()).collect::<Vec<_>>(), ["1"]);
        let by_email = directs_in_server(&chats, &community, "BO@tiny", false);
        assert_eq!(by_email.rows.iter().map(|chat| chat.key.id.as_str()).collect::<Vec<_>>(), ["2"]);
        let group = directs_in_server(&chats, &community, " crew ", false);
        assert_eq!(group.rows.len(), 1);
        assert!(is_group_direct(&group.rows[0]));
    }

    #[test]
    fn direct_row_call_reports_live_occupants_and_quick_actions() {
        let account = account();
        let mut dm = Conversation::new(Key::new(&account, "dm-1"), ConversationKind::Direct, "Ada");
        dm.call = CallSupport::Native;
        assert!(!is_group_direct(&dm));
        let idle = direct_row_call(&dm, None, true);
        assert!(!idle.live);
        assert_eq!(live_count(&dm, None, true), None);
        assert_eq!(idle.quick_action, Some(DirectCallAction::Call));

        let mut group = Conversation::new(Key::new(&account, "grp-1"), ConversationKind::Group, "Crew");
        group.occupants = Some(protocol::Occupants { people: Vec::new(), total: 3, ..protocol::Occupants::default() });
        assert!(is_group_direct(&group));
        let live = direct_row_call(&group, None, true);
        assert!(live.live);
        assert!(!live.mine);
        assert_eq!(live_count(&group, None, true), Some(3));
        assert_eq!(live.quick_action, Some(DirectCallAction::Join));

        dm.call = CallSupport::Restricted;
        let restricted = direct_row_call(&dm, None, true);
        assert_eq!(restricted.quick_action, None);
    }
}
