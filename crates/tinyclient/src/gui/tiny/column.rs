//! The server's column, in the sidebar: the header with the server's name and menu, then the
//! channel list. Categories fold; each voice channel shows who is in its call underneath, with a
//! speaking ring and what is true of each seat in small glyphs. A click shows a channel, a
//! double click joins it. With the right to, a person is dragged onto another channel to move
//! them, and channels and categories are dragged into a new order.

use super::model::{self, Line};
use super::{look, said, Dragged, Float, Page};
use crate::gui::components::{badge_look, glyph, list_row, network_icon, tip, Avatar};
use crate::gui::network_home as parts;
use crate::gui::phone::{self, tokens};
use crate::gui::state::Shell;
use crate::gui::theme::{self, Type};
use gpui::{canvas, div, prelude::*, px, AnyElement, Context, Div, MouseButton, MouseDownEvent, Render, SharedString, Stateful, Window};
use protocol::{Conversation, ConversationKind, Key, Network, TinyLayoutItem, TinyLayoutItemKind, TinyRoom, TinySeat, TINY_FEATURE_CHANNEL_LAYOUT};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

/// The server's block at the top of its column.
pub(in crate::gui) const HEADER: f32 = 56.;

/// Text channels and direct (or group) conversations of the server. The column lists the channels;
/// the People drawer lists the direct ones.
fn in_the_server(chats: &[Rc<Conversation>]) -> Vec<Rc<Conversation>> {
    chats
        .iter()
        .filter(|chat| matches!(chat.kind, ConversationKind::Channel | ConversationKind::Direct | ConversationKind::Group))
        .cloned()
        .collect()
}

/// Text channels only, in the tree's order.
fn channels_in_server(chats: &[Rc<Conversation>]) -> Vec<Rc<Conversation>> {
    chats.iter().filter(|chat| chat.kind == ConversationKind::Channel).cloned().collect()
}

/// A category's row: its label stands clear of the rows above it.
pub(super) fn category_height(phone: bool) -> f32 {
    if phone { tokens::TOUCH } else { f32::from(theme::line(15.)) + 21. }
}

pub(super) fn directory_row_height() -> f32 {
    // The list-row face has a point of padding above and below its controls.
    theme::row_height(theme::ROW_ONE) + 2.
}

/// A seat's row: closer together than the channels, as they are of the room over them.
pub(super) fn seat_height() -> f32 {
    theme::row_height(theme::ROW_ONE) - if phone::active() { 4. } else { 0. }
}

fn seat_face() -> f32 {
    if phone::active() { 28. } else { 24. }
}

/// On a desktop the list's scrollbar already keeps the rows off the column's end.
fn in_column(row: Stateful<Div>) -> Stateful<Div> {
    if phone::active() { row.flex_none() } else { row.pr(px(0.)) }
}

/// Room for the system's bar under a phone's list, which scrolls behind it.
pub(super) fn list_end() -> f32 {
    12. + if phone::active() { tokens::safe_bottom() } else { 0. }
}

/// A text channel row. Picking it opens the conversation pane in place; right-clicking opens its
/// menu. With `draggable`, it is a drag source and a drop target for mixed channel/room layout.
pub(super) fn text_row(shell: &Shell, chat: &Rc<Conversation>, draggable: bool, cx: &mut Context<Shell>) -> Stateful<Div> {
    let selected = shell.open.as_ref() == Some(&chat.key);
    let badge = look::badge(badge_look(chat));
    let unread = !chat.muted && (chat.unread > 0 || badge.is_some());
    // A phone has no room beside the list to say what is new: the row does.
    let news = (unread && phone::active()).then(|| shell.tiny_newest(chat)).flatten();
    let icon = if chat.kind == ConversationKind::Direct { "icons/user.svg" } else { "icons/hash.svg" };
    let tone = if selected || unread {
        theme::text()
    } else if chat.muted {
        theme::text_faint()
    } else {
        theme::text_soft()
    };
    let height = if news.is_some() { theme::row_height(theme::ROW_TWO) } else { directory_row_height() };
    let content = div()
        .w_full()
        .flex()
        .items_center()
        .gap(px(look::GAP))
        .child(glyph(icon, look::kind_size(), if selected { tone } else { theme::text_faint() }).relative().top(px(1.)))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .child(
                    look::name(div().min_w_0().truncate())
                        .when(!unread, |el| el.font_weight(theme::REGULAR))
                        .text_color(tone)
                        .child(chat.title.clone()),
                )
                .children(news),
        )
        .children(badge);
    let key = chat.key.clone();
    let title = chat.title.clone();
    let row = in_column(list_row(SharedString::from(format!("tiny-chat-{}", key.id)), height, selected, false, content));
    if phone::active() {
        let token = phone::token(&["tiny-text", &key.account, &key.id]);
        return shell.tap(row, token, Some(chat.clone()), move |this, _, cx| this.select(key.clone(), &title, cx), cx);
    }
    let menu_id = key.id.clone();
    let mut row = row
        .on_mouse_down(MouseButton::Left, cx.listener(move |this, _, window, cx| {
            this.select(key.clone(), &title, cx);
            this.focus_picked_chat(&key, window, cx);
        }))
        .on_mouse_down(MouseButton::Right, cx.listener(move |this, event: &MouseDownEvent, _, cx| {
            this.tiny_open_float(Float::TextChannel { id: menu_id.clone(), at: event.position }, cx);
        }));
    if draggable {
        let drag_id = chat.key.id.clone();
        let drag_name = chat.title.clone();
        let drop_id = chat.key.id.clone();
        row = row
            .on_drag(Dragged::Channel { channel_id: drag_id, name: drag_name }, |dragged, _, _, cx| cx.new(|_| Ghost(dragged.label())))
            .drag_over::<Dragged>(|style, _, _, _| style.bg(theme::accent_soft()).rounded(px(theme::R_CONTROL)))
            .on_drop(cx.listener(move |this, dragged: &Dragged, _, cx| this.tiny_dropped_on_channel(drop_id.clone(), dragged, cx)));
    }
    row
}

/// What is drawn under the pointer while something is dragged.
pub(super) struct Ghost(pub(super) SharedString);

impl Render for Ghost {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .px(px(10.))
            .h(px(28.))
            .rounded(px(theme::R_CONTROL))
            .bg(theme::overlay())
            .border_1()
            .border_color(theme::overlay_edge())
            .shadow(theme::shadow_popover())
            .flex()
            .items_center()
            .font_family(theme::FONT)
            .type_ui()
            .text_color(theme::text())
            .child(self.0.clone())
    }
}

impl Dragged {
    pub(super) fn label(&self) -> SharedString {
        match self {
            Dragged::Person { name, .. } => name.clone().into(),
            Dragged::Room { name, .. } => name.clone().into(),
            Dragged::Channel { name, .. } => format!("#{name}").into(),
            Dragged::Category { name, .. } => name.clone().into(),
            Dragged::Role { name, .. } => name.clone().into(),
        }
    }
}

/// The small glyphs after a seated person's name, in the order TeamSpeak draws them: what the
/// server did to them first, in `danger`, then what they chose, in `text_faint`.
pub(super) fn seat_glyphs(seat: &TinySeat) -> Vec<(&'static str, gpui::Rgba, &'static str)> {
    let mut out = Vec::new();
    if seat.priority {
        out.push(("icons/megaphone.svg", theme::accent_text(), "Priority speaker"));
    }
    if seat.server_deafened {
        out.push(("icons/headphone-off.svg", theme::danger(), "Server deafened"));
    } else if seat.deafened {
        out.push(("icons/headphone-off.svg", theme::text_faint(), "Deafened"));
    }
    if seat.server_muted {
        out.push(("icons/mic-off.svg", theme::danger(), "Server muted"));
    } else if seat.suppressed {
        out.push(("icons/mic-off.svg", theme::warning(), "Can't speak in this channel"));
    } else if seat.muted && !seat.deafened {
        out.push(("icons/mic-off.svg", theme::text_faint(), "Muted"));
    }
    if seat.sharing {
        out.push(("icons/monitor-up.svg", theme::accent(), "Sharing their screen"));
    }
    if seat.camera {
        out.push(("icons/video.svg", theme::accent(), "Camera on"));
    }
    out
}

impl Shell {
    /// A conversation's newest words, whoever said them first and in their own ink. A direct
    /// message is all one person's, so it is only the words.
    pub(super) fn tiny_newest(&self, chat: &Conversation) -> Option<AnyElement> {
        let page = self.tiny_page_facts()?;
        let (said, tone) = self.tiny_newest_said(&page, chat)?;
        Some(div().min_w_0().truncate().type_ui().text_color(tone).child(said::styled(&page, &said, theme::pane()).0).into_any_element())
    }

    pub(super) fn tiny_cached_name(&self) -> String {
        self.tiny_state.account.as_ref()
            .and_then(|key| self.snapshot.as_ref()?.account(key))
            .map(|status| status.name.clone())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| "Tiny server".to_owned())
    }

    fn tiny_retry_row(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let detail = self.tiny_state.error.clone()?;
        let account = self.tiny_state.account.clone()?;
        Some(div().px(px(theme::PANE_PAD)).py(px(8.)).flex().flex_col().gap(px(6.))
            .child(div().whitespace_normal().type_small().text_color(theme::danger()).child(detail))
            .child(crate::gui::components::button("tiny-refresh", crate::gui::components::ButtonKind::Secondary, "Retry")
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.tiny_state.retry_count = 0;
                    this.fetch(account.clone(), None, cx);
                    cx.notify();
                })))
            .into_any_element())
    }

    /// The local tree is independent of the community request. Keep the
    /// channels usable even if a slow server never returns its member list.
    pub(in crate::gui) fn tiny_cached_rows(&self, recent: bool, cx: &mut Context<Self>) -> Option<AnyElement> {
        if super::loading::shot_loading() { return None; }
        let mut channels = channels_in_server(&self.tiny_chats());
        if channels.is_empty() && self.tiny_state.error.is_none() { return None; }
        let mut list = div().id(if recent { "tiny-recent" } else { "tiny-local" })
            .size_full().overflow_y_scroll().pt(px(4.)).pb(px(list_end())).flex().flex_col();
        if recent {
            channels.sort_by_key(|row| std::cmp::Reverse(row.updated));
            channels.truncate(8);
            if !channels.is_empty() {
                list = list.child(div().px(px(theme::PANE_PAD)).py(px(12.)).type_title().child("Recent channels"));
            }
        } else {
            list = list.children(self.tiny_retry_row(cx));
        }
        for chat in &channels {
            list = list.child(text_row(self, chat, false, cx).flex_none());
        }
        if recent && channels.is_empty() { return None; }
        let id = if recent { "tiny-recent-frame" } else { "tiny-local-frame" };
        Some(crate::gui::components::scroll::scroll_page(id, list).into_any_element())
    }

    /// The head of a Tiny server's column: its picture and name on a raised block, which opens its
    /// menu. A phone has it bare at the top of the page, between the other buttons there.
    pub(in crate::gui) fn tiny_header(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        let page = self.tiny_page_facts();
        let name = page.as_ref().map(|page| page.name.clone()).unwrap_or_else(|| self.tiny_cached_name());
        let phone = phone::active();
        let size = if phone { 32. } else { f32::from(theme::sized(31.)) };
        // Before the server answers there is no icon to show: the network's mark stands in, as
        // the pane's splash wears it.
        let avatar = match page.as_ref() {
            Some(page) => Avatar::named(&name, size).image_at(page.icon()).build().into_any_element(),
            None => div().size(px(size)).flex_none().child(network_icon(Network::Tiny, size)).into_any_element(),
        };
        let open = self.tiny_state.float == Some(Float::Header);
        let rest = if phone { gpui::rgba(0) } else { theme::raised() };
        div()
            .id("tiny-header")
            .role(gpui::Role::Button)
            .aria_label(format!("{name} server menu"))
            .relative()
            .flex_1()
            .min_w_0()
            .ml(px(-8.))
            .px(px(8.))
            .map(|header| if phone { header.h(px(tokens::TOUCH)) } else { header.h(px(HEADER)).pl(px(10.)).mr(px(2.)) })
            .rounded(px(theme::R_MODAL))
            .bg(if open { theme::over(theme::selected(), theme::sidebar()) } else { rest })
            .flex()
            .items_center()
            .gap(px(10.))
            .cursor_pointer()
            .when(!open && !phone, |header| header.hover(|style| style.bg(theme::over(theme::hover(), theme::raised()))))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(|this, _, _, cx| {
                if this.tiny_state.float == Some(Float::Header) {
                    this.tiny_close_float(cx);
                } else {
                    this.tiny_open_float(Float::Header, cx);
                }
            }))
            .child(avatar)
            .child(look::name(div().min_w_0().truncate()).when(!phone, |name| name.flex_1()).text_size(theme::sized(18.)).line_height(theme::sized(23.)).text_color(theme::text()).child(name))
            .child(glyph(if open { "icons/x.svg" } else { "icons/chevron-down.svg" }, 16., theme::text_soft()))
            .child(
                canvas(|bounds, _, _| super::layer::note_header_bounds(bounds), |_, _, _, _| {})
                    .absolute()
                    .top_0()
                    .left_0()
                    .size_full(),
            )
    }

    /// The channel list. Loading shows the rows it will hold as shapes; a failure says so in its
    /// place.
    pub(in crate::gui) fn tiny_directory(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(page) = self.tiny_page_facts() else {
            return self.tiny_cached_rows(false, cx).unwrap_or_else(|| self.tiny_loading_column());
        };
        let chats = self.tiny_chats();
        let text_channels = channels_in_server(&chats);
        let unread_ids: HashSet<String> = text_channels
            .iter()
            .filter(|chat| chat.unread > 0)
            .map(|chat| chat.key.id.clone())
            .collect();
        let lines = model::directory_lines(
            page.community,
            &self.tiny_state.folded,
            &self.tiny_state.expanded_rooms,
            Some(page.me),
            &unread_ids,
            phone::active(),
        );
        let mut list = div().id("tiny-channels").size_full().overflow_y_scroll().pt(px(4.)).pb(px(list_end())).flex().flex_col();
        list = list.children(self.tiny_retry_row(cx));
        let channel_drag = page.may.layout && page.community.has(TINY_FEATURE_CHANNEL_LAYOUT);
        // Fallback for servers whose `TinyCommunity.channels` is empty while the store still has
        // text channels.
        if page.community.channels.is_empty() {
            for chat in &text_channels {
                list = list.child(text_row(self, chat, false, cx));
            }
        }
        if page.community.rooms.is_empty() && page.community.channels.is_empty() && text_channels.is_empty() {
            list = list.child(
                div()
                    .px(px(theme::PANE_PAD))
                    .pt(px(16.))
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .child(div().type_ui().text_color(theme::text()).child("No channels yet"))
                    .child(div().whitespace_normal().type_small().text_color(theme::text_soft()).child(if page.may.make_room {
                        "Make one from the server menu above."
                    } else {
                        "Channels this server makes show up here."
                    })),
            );
        }
        // Look each row up by id, rather than scanning the entire server for
        // every channel, voice room and participant while drawing the directory.
        let by_id: HashMap<_, _> = text_channels.iter().map(|chat| (chat.key.id.as_str(), chat)).collect();
        let rooms: HashMap<_, _> = page.community.rooms.iter().map(|room| (room.id.as_str(), room)).collect();
        let names: HashMap<_, _> = page.community.channels.iter()
            .filter(|channel| !by_id.contains_key(channel.id.as_str()))
            .map(|channel| (channel.id.as_str(), channel.name.as_str())).collect();
        for line in &lines {
            let row = match line {
                Line::Category { id, name, folded, key, channels } => self.category_row(&page, id.as_deref(), name, *folded, key, *channels, cx),
                Line::Channel { id } => {
                    let chat = by_id.get(id.as_str()).copied().cloned().unwrap_or_else(|| {
                        let title = names.get(id.as_str()).copied().unwrap_or(id.as_str());
                        Rc::new(Conversation::new(Key::new(page.account, id), ConversationKind::Channel, title))
                    });
                    text_row(self, &chat, channel_drag, cx).into_any_element()
                }
                Line::Room { id } => match rooms.get(id.as_str()) {
                    Some(room) => self.room_row(&page, room, cx),
                    None => continue,
                },
                Line::Seat { room, user } => {
                    let found = rooms.get(room.as_str()).and_then(|r| r.participants.iter().find(|seat| seat.user_id == *user));
                    match found {
                        Some(seat) => self.seat_row(&page, room, seat, cx),
                        None => continue,
                    }
                }
                Line::MoreSeats { room, hidden, expanded } => {
                    let toggle_id = room.clone();
                    let label = if *expanded { "Show fewer".to_owned() } else { format!("+{hidden} more") };
                    let content = div()
                        .pl(px(look::kind_size() + look::GAP))
                        .child(div().type_ui().text_color(theme::text_faint()).child(label));
                    in_column(list_row(SharedString::from(format!("tiny-more-seats-{room}")), seat_height(), false, false, content))
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if !this.tiny_state.expanded_rooms.remove(&toggle_id) {
                                this.tiny_state.expanded_rooms.insert(toggle_id.clone());
                            }
                            cx.notify();
                        }))
                        .into_any_element()
                }
            };
            list = list.child(row);
        }
        crate::gui::components::scroll::scroll_page("tiny-directory-scroll-frame", list).into_any_element()
    }

    /// Text channels and direct messages in this server's space.
    pub(super) fn tiny_chats(&self) -> Vec<Rc<Conversation>> {
        let Some(account) = self.tiny_state.account.as_ref() else {
            return Vec::new();
        };
        let Some(tree) = self.trees.get(&Key::new(account, "server")) else {
            return Vec::new();
        };
        in_the_server(&tree.conversations)
    }

    #[allow(clippy::too_many_arguments)]
    fn category_row(&self, page: &Page, id: Option<&str>, name: &str, folded: bool, key: &str, rooms: usize, cx: &mut Context<Self>) -> AnyElement {
        let fold_key = key.to_owned();
        let menu_key = key.to_owned();
        let phone = phone::active();
        // The name alone at rest; folded, the chevron stays to say there is more under it.
        let chevron = div()
            .flex_none()
            .child(glyph(if folded { "icons/chevron-right.svg" } else { "icons/chevron-down.svg" }, 12., theme::text_faint()))
            .when(!folded, |chevron| chevron.invisible().group_hover("tiny-cat", |style| style.visible()));
        let label = look::aside(div().flex_1().min_w_0())
            .font_weight(theme::SEMIBOLD)
            .flex()
            .items_center()
            .gap(px(4.))
            .child(div().min_w_0().truncate().child(name.to_owned()))
            .child(chevron);
        let mut row = div()
            .id(SharedString::from(format!("tiny-cat-{key}")))
            .group("tiny-cat")
            .role(gpui::Role::Button)
            .aria_label(name.to_owned())
            .aria_expanded(!folded)
            .flex_none()
            .w_full()
            .h(px(category_height(phone)))
            .pl(px(theme::PANE_PAD))
            .pr(px(8.))
            .pb(px(5.))
            .flex()
            .items_end()
            // The plus is centred in a thumb's 44: its end is on the rows' end.
            .when(phone, |row| row.items_center().pb(px(0.)).pr(px(3.)))
            .gap(px(4.))
            .cursor_pointer()
            .text_color(theme::text_faint())
            .hover(|style| style.text_color(theme::text_soft()))
            .on_click(cx.listener(move |this, _, _, cx| this.tiny_fold(fold_key.clone(), cx)))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event: &MouseDownEvent, _, cx| this.tiny_open_float(Float::Category { key: menu_key.clone(), at: event.position }, cx)),
            )
            .child(label)
            .when(folded && rooms > 0, |row| row.child(look::aside(div().flex_none()).text_color(theme::text_faint()).child(rooms.to_string())));
        if page.may.make_room {
            let category = id.map(str::to_owned);
            let voice = id.is_none() && key == model::PHONE_VOICE;
            row = row.child(
                div()
                    .id(SharedString::from(format!("tiny-cat-add-{key}")))
                    .role(gpui::Role::Button)
                    .aria_label("Create channel")
                    .size(px(if phone { tokens::TOUCH } else { 18. }))
                    .flex_none()
                    .rounded(px(theme::R_CHIP))
                    .flex()
                    .items_center()
                    .justify_center()
                    .when(!phone, |btn| btn.invisible().group_hover("tiny-cat", |style| style.visible()))
                    .hover(|style| style.bg(theme::hover()))
                    .tooltip(tip("Create channel", None))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        let kind = if voice { super::NewChannelKind::Voice } else { super::NewChannelKind::Text };
                        this.tiny_open_modal(super::Modal::NewChannel { category: category.clone(), kind, e2ee: false }, window, cx);
                    }))
                    .child(glyph("icons/plus.svg", if phone { 18. } else { 14. }, theme::text_soft())),
            );
        }
        if phone {
            let held = key.to_owned();
            let row = row.relative().child(phone::long_press(cx.listener(move |this, event: &gpui::LongPressEvent, _, cx| {
                this.phone_state.press_cancel();
                this.tiny_open_float(Float::Category { key: held.clone(), at: event.start_position }, cx);
            })));
            return row.into_any_element();
        }
        if let (Some(category_id), true) = (id, page.may.layout) {
            let dragged = Dragged::Category { category_id: category_id.to_owned(), name: name.to_owned() };
            let target = category_id.to_owned();
            row = row
                .on_drag(dragged, |dragged, _, _, cx| cx.new(|_| Ghost(dragged.label())))
                .drag_over::<Dragged>(|style, _, _, _| style.bg(theme::accent_soft()).rounded(px(theme::R_CONTROL)))
                .on_drop(cx.listener(move |this, dragged: &Dragged, _, cx| this.tiny_dropped_on_category(Some(target.clone()), dragged, cx)));
        } else if id.is_none() && page.may.layout && !page.community.categories.is_empty() {
            row = row
                .drag_over::<Dragged>(|style, _, _, _| style.bg(theme::accent_soft()))
                .on_drop(cx.listener(move |this, dragged: &Dragged, _, cx| this.tiny_dropped_on_category(None, dragged, cx)));
        }
        row.into_any_element()
    }

    pub(super) fn room_row(&self, page: &Page, room: &TinyRoom, cx: &mut Context<Self>) -> AnyElement {
        // A text channel or DM open in the pane holds the highlight, not the voice room last picked.
        let selected = self.open.is_none() && self.tiny_state.channel.as_deref() == Some(room.id.as_str());
        let mine = page.mine == Some(room.id.as_str());
        let phone = phone::active();
        // On a phone a room with someone in it stands at the top, and out.
        let live = phone && !room.participants.is_empty();
        let tone = if mine || selected || live { theme::text() } else { theme::text_soft() };
        let icon_tone = if mine || live { theme::positive() } else { theme::text_faint() };
        // The people inside are listed right under the row: only a limit needs a number there.
        let count = (room.user_limit > 0 && (live || !phone) || !room.participants.is_empty() && !phone).then(|| {
            look::aside(div().flex_none()).text_color(if model::full(room) { theme::warning() } else { theme::text_faint() }).child(model::occupancy(room))
        });
        let joinable = page.mine != Some(room.id.as_str()) && page.community.allowed("community.calls.join") && !(phone && (!live || model::full(room)));
        let join_btn = joinable.then(|| {
            let join_id = room.id.clone();
            if phone {
                // A quiet button in a thumb's reach: the row's own tap opens the room.
                let join = parts::live_button(format!("tiny-room-join-{}", room.id), "Join", &room.name).on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.tiny_join(join_id.clone(), cx);
                }));
                return div().flex_none().child(join);
            }
            let pill = div()
                .id(SharedString::from(format!("tiny-room-join-{}", room.id)))
                .role(gpui::Role::Button)
                .aria_label(format!("Join {}", room.name))
                .h(px(22.))
                .px(px(8.))
                .rounded(px(theme::R_CONTROL))
                .bg(theme::accent_soft())
                .hover(|style| style.bg(theme::accent()).text_color(theme::on_accent()))
                .flex()
                .items_center()
                .gap(px(4.))
                .cursor_pointer()
                .type_micro()
                .font_weight(theme::SEMIBOLD)
                .text_color(theme::accent_text())
                .tooltip(tip(format!("Join {}", room.name), None))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.tiny_join(join_id.clone(), cx);
                }))
                .child("Join");
            let row_bg = theme::over(if selected { theme::selected() } else { theme::hover() }, theme::sidebar());
            div()
                .absolute()
                .right_0()
                .top_0()
                .bottom_0()
                .pl(px(8.))
                .bg(row_bg)
                .flex()
                .items_center()
                .invisible()
                .group_hover("list-row", |style| style.visible())
                .child(pill)
        });
        let trailing = (room.ptt_only || count.is_some()).then(|| {
            div()
                .flex_none()
                .flex()
                .items_center()
                .gap(px(8.))
                .when(joinable && !phone, |el| el.group_hover("list-row", |style| style.invisible()))
                .when(room.ptt_only, |row| row.child(glyph("icons/radio.svg", 12., theme::text_faint())))
                .children(count)
        });
        let content = div()
            .relative()
            .gap(px(look::GAP))
            .child(glyph("icons/volume-2.svg", look::kind_size(), icon_tone).relative().top(px(1.)))
            .child(look::name(div().flex_1().min_w_0().truncate()).when(!mine && !live, |name| name.font_weight(theme::REGULAR)).text_color(tone).child(room.name.clone()))
            .when(phone && mine, |row| row.child(look::aside(div().flex_none()).text_color(theme::positive()).child("You're here")))
            .children(trailing)
            .children(join_btn);
        let (pick, join, menu) = (room.id.clone(), room.id.clone(), room.id.clone());
        let row = in_column(list_row(SharedString::from(format!("tiny-room-{}", room.id)), directory_row_height(), selected, false, content));
        if phone {
            let token = phone::token(&["tiny-room", &page.account.account, &room.id]);
            let held = room.id.clone();
            let row = row.relative().child(phone::long_press(cx.listener(move |this, event: &gpui::LongPressEvent, _, cx| {
                this.phone_state.press_cancel();
                this.tiny_open_float(Float::Channel { room_id: held.clone(), at: event.start_position }, cx);
            })));
            return self.tap(row, token, None, move |this, _, cx| this.tiny_pick_channel(Some(pick.clone()), cx), cx).into_any_element();
        }
        let mut row = row
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                    if event.click_count >= 2 && joinable {
                        this.tiny_join(join.clone(), cx);
                    } else {
                        this.tiny_pick_channel(Some(pick.clone()), cx);
                    }
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event: &MouseDownEvent, _, cx| this.tiny_open_float(Float::Channel { room_id: menu.clone(), at: event.position }, cx)),
            );
        if page.may.layout {
            row = row.on_drag(Dragged::Room { room_id: room.id.clone(), name: room.name.clone() }, |dragged, _, _, cx| cx.new(|_| Ghost(dragged.label())));
        }
        let target = room.id.clone();
        row.drag_over::<Dragged>(|style, _, _, _| style.bg(theme::accent_soft()).rounded(px(theme::R_CONTROL)))
            .on_drop(cx.listener(move |this, dragged: &Dragged, _, cx| this.tiny_dropped_on_room(target.clone(), dragged, cx)))
            .into_any_element()
    }

    fn seat_row(&self, page: &Page, room_id: &str, seat: &TinySeat, cx: &mut Context<Self>) -> AnyElement {
        let name = model::name_by_id(page.community, &seat.user_id);
        let me = seat.user_id == page.me;
        // My mute and my ring as my call has them, before the server echoes them back.
        let call = self.tiny_call().filter(|call| call.conversation.id == room_id);
        let seat = &super::channel::as_heard(seat, me, call.as_ref());
        let size = seat_face();
        let talking = seat.speaking && !seat.server_muted;
        let avatar = super::super::call::ringed(Avatar::new(&page.key(&seat.user_id), &name, size).image_at(page.picture(&seat.user_id)).build(), size, talking);
        let tone = look::ink(page, &seat.user_id, theme::sidebar()).unwrap_or(if talking { theme::text() } else { theme::text_soft() });
        let glyphs = seat_glyphs(seat);
        let content = div()
            // Under the room's name, not under its glyph.
            .pl(px(look::kind_size() + look::GAP))
            .gap(px(look::GAP))
            .child(avatar)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(div().min_w_0().truncate().type_ui().text_color(tone).child(name.clone()))
                    .when(me, |line| line.child(look::aside(div().flex_none()).text_color(theme::text_faint()).child("you"))),
            )
            .child(div().flex_none().flex().items_center().gap(px(4.)).children(glyphs.into_iter().map(|(icon, color, words)| {
                let id = SharedString::from(format!("tiny-seat-glyph-{}-{icon}", seat.user_id));
                if icon == "icons/monitor-up.svg" && !me {
                    let watch_id = seat.user_id.clone();
                    let open_room = room_id.to_owned();
                    let room_name = page
                        .community
                        .rooms
                        .iter()
                        .find(|r| r.id == room_id)
                        .map(|r| r.name.clone())
                        .unwrap_or_default();
                    let joined_call = call.clone().filter(|c| c.state == protocol::CallState::Joined);
                    tokens::reach(div().id(id).px(px(2.)).py(px(1.)), 14.)
                        .rounded(px(4.))
                        .cursor_pointer()
                        .hover(|s| s.bg(theme::accent_soft()))
                        .tooltip(tip(format!("Watch {name}'s screen"), None))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            if let Some(call) = joined_call.as_ref() {
                                this.call_watch_stream(call, watch_id.clone(), &room_name, cx);
                            } else {
                                this.tiny_pick_channel(Some(open_room.clone()), cx);
                            }
                        }))
                        .child(glyph(icon, 14., color))
                        .into_any_element()
                } else {
                    div().id(id).tooltip(tip(words, None)).child(glyph(icon, 14., color)).into_any_element()
                }
            })));
        let menu_id = seat.user_id.clone();
        let open_id = seat.user_id.clone();
        let hover_id = seat.user_id.clone();
        let mut row = in_column(list_row(SharedString::from(format!("tiny-seat-{room_id}-{}", seat.user_id)), seat_height(), false, false, content))
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, window, cx| this.tiny_open_person(open_id.clone(), window, cx)))
            .when(!phone::active(), |row| {
                row.on_hover(cx.listener(move |this, over: &bool, window, cx| {
                    let near = super::layer::Near::Seat(f32::from(window.mouse_position().y));
                    this.tiny_hover_card(&hover_id, *over, near, cx);
                }))
            })
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event: &MouseDownEvent, _, cx| this.tiny_open_float(Float::Person { user_id: menu_id.clone(), at: event.position }, cx)),
            );
        if phone::active() {
            let held = seat.user_id.clone();
            row = row.relative().child(phone::long_press(cx.listener(move |this, event: &gpui::LongPressEvent, _, cx| {
                this.phone_state.press_cancel();
                this.tiny_open_float(Float::Person { user_id: held.clone(), at: event.start_position }, cx);
            })));
        } else if !model::person_menu(page.community, &seat.user_id).move_to.is_empty() {
            row = row.cursor_grab().on_drag(Dragged::Person { user_id: seat.user_id.clone(), name }, |dragged, _, _, cx| cx.new(|_| Ghost(dragged.label())));
        }
        row.into_any_element()
    }

    pub(super) fn tiny_dropped_on_room(&mut self, room_id: String, dragged: &Dragged, cx: &mut Context<Self>) {
        let Some(community) = self.tiny_state.community.as_ref() else {
            return;
        };
        let target = TinyLayoutItem { kind: TinyLayoutItemKind::Room, id: room_id.clone() };
        let category = community.rooms.iter().find(|room| room.id == room_id).and_then(|room| room.category_id.clone());
        let category = category.filter(|id| community.categories.iter().any(|category| category.id == *id));
        match dragged {
            Dragged::Person { user_id, .. } => {
                if model::person_menu(community, user_id).move_to.iter().any(|(id, _)| *id == room_id) {
                    self.tiny_move(user_id.clone(), room_id, cx);
                }
            }
            Dragged::Room { room_id: moved, .. } if *moved != room_id => {
                let item = TinyLayoutItem { kind: TinyLayoutItemKind::Room, id: moved.clone() };
                let groups = model::move_item(model::layout_of(community), &item, category.as_deref(), Some(&target));
                self.tiny_layout(groups, cx);
            }
            Dragged::Channel { channel_id: moved, .. } if community.has(TINY_FEATURE_CHANNEL_LAYOUT) => {
                let item = TinyLayoutItem { kind: TinyLayoutItemKind::Channel, id: moved.clone() };
                let groups = model::move_item(model::layout_of(community), &item, category.as_deref(), Some(&target));
                self.tiny_layout(groups, cx);
            }
            _ => {}
        }
    }

    pub(super) fn tiny_dropped_on_channel(&mut self, channel_id: String, dragged: &Dragged, cx: &mut Context<Self>) {
        let Some(community) = self.tiny_state.community.as_ref() else {
            return;
        };
        if !community.has(TINY_FEATURE_CHANNEL_LAYOUT) {
            return;
        }
        let target = TinyLayoutItem { kind: TinyLayoutItemKind::Channel, id: channel_id.clone() };
        let category = community.channels.iter().find(|ch| ch.id == channel_id).and_then(|ch| ch.category_id.clone());
        let category = category.filter(|id| community.categories.iter().any(|category| category.id == *id));
        match dragged {
            Dragged::Channel { channel_id: moved, .. } if *moved != channel_id => {
                let item = TinyLayoutItem { kind: TinyLayoutItemKind::Channel, id: moved.clone() };
                let groups = model::move_item(model::layout_of(community), &item, category.as_deref(), Some(&target));
                self.tiny_layout(groups, cx);
            }
            Dragged::Room { room_id: moved, .. } => {
                let item = TinyLayoutItem { kind: TinyLayoutItemKind::Room, id: moved.clone() };
                let groups = model::move_item(model::layout_of(community), &item, category.as_deref(), Some(&target));
                self.tiny_layout(groups, cx);
            }
            _ => {}
        }
    }

    pub(super) fn tiny_dropped_on_category(&mut self, category: Option<String>, dragged: &Dragged, cx: &mut Context<Self>) {
        let Some(community) = self.tiny_state.community.as_ref() else {
            return;
        };
        match dragged {
            Dragged::Room { room_id, .. } => {
                let item = TinyLayoutItem { kind: TinyLayoutItemKind::Room, id: room_id.clone() };
                let groups = model::move_item(model::layout_of(community), &item, category.as_deref(), None);
                self.tiny_layout(groups, cx);
            }
            Dragged::Channel { channel_id, .. } if community.has(TINY_FEATURE_CHANNEL_LAYOUT) => {
                let item = TinyLayoutItem { kind: TinyLayoutItemKind::Channel, id: channel_id.clone() };
                let groups = model::move_item(model::layout_of(community), &item, category.as_deref(), None);
                self.tiny_layout(groups, cx);
            }
            Dragged::Category { category_id, .. } => {
                if let Some(before) = category.filter(|before| before != category_id) {
                    let groups = model::move_category(model::layout_of(community), category_id, &before);
                    self.tiny_layout(groups, cx);
                }
            }
            Dragged::Channel { .. } | Dragged::Person { .. } | Dragged::Role { .. } => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::AccountKey;
    use protocol::Network;

    #[test]
    fn a_phones_category_and_its_plus_fit_a_thumb() {
        assert!(category_height(true) >= tokens::TOUCH);
        assert!(category_height(false) < tokens::TOUCH);
    }

    #[test]
    fn the_column_lists_text_channels_only() {
        let account = AccountKey { network: Network::Tiny, account: "host".into() };
        let channel = Rc::new(Conversation::new(Key::new(&account, "c"), ConversationKind::Channel, "general"));
        let direct = Rc::new(Conversation::new(Key::new(&account, "d"), ConversationKind::Direct, "Ada"));
        let voice = Rc::new(Conversation::new(Key::new(&account, "v"), ConversationKind::Voice, "Lobby"));
        let shown = in_the_server(&[channel, direct, voice]);
        assert_eq!(shown.len(), 2, "channels and directs both belong to the server's chats");
        let channels = channels_in_server(&shown);
        assert_eq!(channels.len(), 1);
        assert_eq!(channels[0].title, "general");
    }
}
