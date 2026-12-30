//! Drawing the Inbox (`design/polish/04-unified.md` §2) and holding its order.

use super::chat::{row_time, Look};
use super::inbox::{self, Item};
use super::{on_screen, respliced, Mode};
use crate::gui::components::{badge_dot, badge_look, badge_mention, badge_pill, button, empty_state, empty_state_with, glyph, list_row, list_row_fit, section_header, sensitive_cover, skeleton, Avatar, BadgeLook, ButtonKind, Shape};
use crate::gui::layout::Menu;
use crate::gui::state::Shell;
use crate::gui::theme::{self, Type};
use crate::view::now;
use gpui::{div, list, prelude::*, px, AnyElement, Context, Div, MouseButton, Stateful, Window};
use protocol::{Badge, Conversation, InboxCounts, InboxFilter, Network};
use std::rc::Rc;
use std::time::{Duration, Instant};

fn inbox_guidance(signed_in: bool) -> &'static str {
    if signed_in { "Recent chats from your networks will appear here." } else { "Sign in to a network to see your chats." }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MentionsView {
    Loading,
    Failed,
    Empty,
    List,
}

/// Unread conversations and network history arrive independently.
fn mentions_view(has_rows: bool, inbox_pending: bool, history_pending: bool, failed: bool, more: bool) -> MentionsView {
    if has_rows || more {
        MentionsView::List
    } else if history_pending {
        MentionsView::Loading
    } else if failed {
        MentionsView::Failed
    } else if inbox_pending {
        MentionsView::Loading
    } else {
        MentionsView::Empty
    }
}

impl Shell {
    /// The Inbox's items again, from the rows held. The list keeps its place by the first
    /// visible row's key.
    pub(in crate::gui) fn rebuild_inbox(&mut self, cx: &mut Context<Self>) {
        let state = &mut self.sidebar_state;
        let items = inbox::items(state.inbox.all(), state.filter, state.apps_open, state.apps_all);
        if *state.inbox_items != items {
            let anchor = |item: &Item| item.anchor().map(|key| format!("{}/{}/{}", key.network.label(), key.account, key.id));
            respliced(&state.inbox_list, &state.inbox_items, &items, anchor, |item| item.height());
            state.inbox_items = Rc::new(items);
            cx.notify();
        }
    }

    /// The whole Inbox as chatd has it now. While the list is held, rows change in place and
    /// the new order waits behind the pill.
    pub(in crate::gui) fn inbox_read(&mut self, epoch: u64, rows: Vec<Conversation>, total: u32, counts: InboxCounts, cx: &mut Context<Self>) {
        // Reject an old filter before it can replace counts or queue rows behind the pill.
        // The queued rows would otherwise be applied later under the current epoch.
        if epoch != self.sidebar_state.inbox.epoch() {
            return;
        }
        let mut fresh: Vec<Rc<Conversation>> = rows.into_iter().map(Rc::new).collect();
        if self.sidebar_state.filter == InboxFilter::All {
            inbox::newest_first(&mut fresh);
        }
        let before = self.sidebar_state.inbox.all().to_vec();
        let state = &mut self.sidebar_state;
        if state.filter == InboxFilter::All {
            state.last_seen = fresh.iter().find(|c| !c.bot).map(|c| (c.title.clone(), c.updated));
            // A muted mention is already in Unread; the rest wait behind the empty state's button.
            state.muted_news = fresh.iter().filter(|c| c.muted && c.unread > 0 && c.mentions == 0 && !c.bot).cloned().collect();
        }
        state.counts = counts;
        let held = !state.inbox.fresh && state.mode == Mode::Inbox && state.hold.holding(Instant::now());
        let applied = if held {
            let triage = matches!(state.filter, InboxFilter::Unread | InboxFilter::Mentions);
            let (kept, waiting) = inbox::hold(state.inbox.all(), &fresh, triage);
            let kept_total = kept.len() as u32;
            state.pill = waiting;
            state.waiting = Some(fresh);
            if waiting > 0 {
                state.hold.held_back();
            }
            let applied = state.inbox.fill(epoch, kept, kept_total);
            if let Some(wait) = state.hold.free_in(Instant::now()) {
                self.settle_later(wait, cx);
            }
            applied
        } else {
            state.pill = 0;
            state.waiting = None;
            state.inbox.fill(epoch, fresh, total)
        };
        if applied {
            self.rebuild_inbox(cx);
            self.catch_up_rows();
            cx.notify();
        }
        if applied && inbox::attention_moved(&before, self.sidebar_state.inbox.all()) {
            self.load_spaces_soon(cx);
        }
        self.restore_conversation_windows(cx);
    }

    /// The order waiting behind the pill goes in.
    fn apply_waiting(&mut self, cx: &mut Context<Self>) {
        let state = &mut self.sidebar_state;
        state.pill = 0;
        if let Some(fresh) = state.waiting.take() {
            let total = fresh.len() as u32;
            let epoch = state.inbox.epoch();
            state.inbox.fill(epoch, fresh, total);
            self.rebuild_inbox(cx);
        }
        cx.notify();
    }

    /// Looks again once the hold may have ended.
    pub(super) fn settle_later(&mut self, wait: Duration, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(wait + Duration::from_millis(20)).await;
            let _ = this.update(cx, |this, cx| {
                if this.sidebar_state.hold.settle(Instant::now()) {
                    this.apply_waiting(cx);
                }
            });
        })
        .detach();
    }

    pub(super) fn activate_inbox(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Some(item) = self.sidebar_state.inbox_items.get(ix).cloned() else {
            return;
        };
        match item {
            Item::Row(conversation) | Item::App(conversation) => self.pick_row(&conversation, cx),
            Item::Apps(_) => {
                self.sidebar_state.apps_open = !self.sidebar_state.apps_open;
                self.rebuild_inbox(cx);
            }
            Item::AppsMore(_) => {
                self.sidebar_state.apps_all = true;
                self.rebuild_inbox(cx);
            }
            Item::Pins(_) | Item::End => {}
        }
    }

    fn inbox_item(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let Some(item) = self.sidebar_state.inbox_items.get(ix).cloned() else {
            return div().into_any_element();
        };
        let focused = self.sidebar_state.cursor == Some(ix) && (self.sidebar_state.focus.is_focused(window) || self.focus.is_focused(window));
        let look = Look { mark: self.marks_shown(), context: true, time: true, ..Look::default() };
        match item {
            Item::Pins(pins) => self.pinned(&pins, cx).into_any_element(),
            Item::Row(conversation) => self.chat_row("inbox", &conversation, look, focused, cx).into_any_element(),
            Item::Apps(apps) => self.apps_row(ix, &apps, focused, cx).into_any_element(),
            Item::App(app) => self.app_row(ix, &app, look.mark, focused, cx).into_any_element(),
            Item::AppsMore(more) => self
                .action_row(("apps-more", ix), Some("icons/chevron-down.svg"), format!("Show {more} more").into(), false, None, focused)
                .map(|row| self.tap(row, crate::gui::phone::token(&["inbox-item", &ix.to_string()]), None, move |this, _, cx| this.activate_inbox(ix, cx), cx))
                .into_any_element(),
            Item::End => self.end_line(cx).into_any_element(),
        }
    }

    /// What I pinned, four faces across: who it is, whether they are here, what is new.
    fn pinned(&self, pins: &[Rc<Conversation>], cx: &mut Context<Self>) -> Div {
        let phone = crate::gui::phone::active();
        let face = if phone { 58. } else { 52. };
        let ground = theme::sidebar();
        let tile = |c: &Rc<Conversation>, cx: &mut Context<Self>| {
            let badge = match badge_look(c) {
                BadgeLook::None | BadgeLook::Quiet(_) => None,
                BadgeLook::Count(count) => Some(badge_pill(count).bg(theme::text()).text_color(ground)),
                BadgeLook::Mention(count) => Some(badge_mention(count)),
                BadgeLook::Dot => Some(badge_dot(10., theme::unread()).size(px(10.))),
            };
            let name = super::chat::row_title(c);
            let short = if c.kind.is_direct() { name.split_whitespace().next().unwrap_or(&name).to_owned() } else { name };
            let lit = badge.is_some() || self.open.as_ref() == Some(&c.key);
            let (picked, menu_row) = (c.clone(), c.clone());
            let tile = div()
                .id(super::row_id("pin", &c.key))
                .role(gpui::Role::Button)
                .aria_label(super::chat::conversation_label(c))
                .tab_index(0)
                .focus_visible(|style| style.shadow(theme::focus_ring_inset()))
                .w(gpui::relative(1. / inbox::PINS_ACROSS as f32))
                .flex_none()
                .h(px(inbox::PIN_LINE).max(px(face + 18.) + theme::line(16.)))
                .pt(px(6.))
                .px(px(2.))
                .rounded(px(theme::R_MODAL))
                .flex()
                .flex_col()
                .items_center()
                .gap(px(6.))
                .cursor_pointer()
                .map(|tile| if phone { tile.active(|style| style.bg(theme::pressed())) } else { tile.hover(|style| style.bg(theme::hover())) })
                .child(
                    div().relative().flex_none().child(self.conversation_avatar(c, face, ground, cx)).children(
                        badge.map(|badge| div().absolute().top(px(-6.)).right(px(-7.)).rounded_full().bg(ground).p(px(2.)).child(badge)),
                    ),
                )
                .child(
                    div()
                        .max_w_full()
                        .truncate()
                        .type_small()
                        .font_weight(if lit { theme::SEMIBOLD } else { theme::REGULAR })
                        .text_color(if lit { theme::text() } else { theme::text_soft() })
                        .child(super::chat::one_line(&short).into_owned()),
                );
            let token = crate::gui::phone::token(&["pin", c.key.network.label(), &c.key.account, &c.key.id]);
            self.tap(tile, token, Some(c.clone()), move |this, window, cx| this.click_chat(&picked, window, cx), cx).on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event: &gpui::MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    this.open_menu(Menu::Row(menu_row.clone(), event.position), cx);
                }),
            )
        };
        div().w_full().px(px(theme::INSET)).pb(px(4.)).flex().flex_wrap().children(pins.iter().map(|c| tile(c, cx)))
    }

    /// The one Apps row: the two newest apps' faces, "Apps", who is in it, a dot, never a count.
    fn apps_row(&self, ix: usize, apps: &inbox::Apps, focused: bool, cx: &mut Context<Self>) -> Stateful<Div> {
        let unread = apps.unread();
        let face = |c: &Conversation| Avatar::new(&c.key, &c.title, 21.).shape(Shape::Place).build();
        let mut faces = div().relative().size(px(32.)).flex_none();
        if let Some(back) = apps.members.get(1) {
            faces = faces.child(div().absolute().top_0().left_0().child(face(back)));
        }
        if let Some(front) = apps.members.first() {
            let hovered = theme::over(theme::hover(), theme::sidebar());
            faces = faces.child(
                div()
                    .absolute()
                    .right(px(-2.))
                    .bottom(px(-2.))
                    .rounded(px(7.))
                    .bg(theme::sidebar())
                    .border_2()
                    .border_color(theme::sidebar())
                    .group_hover("list-row", move |el| el.bg(hovered).border_color(hovered))
                    .child(face(front)),
            );
        }
        let badge = match (apps.mentions(), unread) {
            (0, false) => None,
            (0, true) => Some(badge_dot(8., theme::unread())),
            (count, _) => Some(badge_mention(count)),
        };
        let chevron = if apps.open { "icons/chevron-down.svg" } else { "icons/chevron-right.svg" };
        let content = div()
            .gap(px(10.))
            .child(faces)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .h(theme::line(18.)).flex_none().overflow_hidden()
                            .flex()
                            .items_center()
                            .gap(px(4.))
                            .child(div().type_ui().font_weight(if unread { theme::SEMIBOLD } else { theme::REGULAR }).text_color(theme::text()).child("Apps"))
                            .child(glyph(chevron, 12., theme::text_faint()))
                            .child(div().flex_1())
                            .child(div().flex_none().type_micro().text_color(theme::text_faint()).child(row_time(now(), apps.newest()))),
                    )
                    .child(
                        div()
                            .h(theme::line(16.)).flex_none().overflow_hidden()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .child(div().flex_1().min_w_0().truncate().type_small().text_color(if unread { theme::text() } else { theme::text_soft() }).child(super::chat::one_line(&apps.names()).into_owned()))
                            .children(badge),
                    ),
            );
        list_row(("apps", ix), theme::row_height(theme::ROW_TWO), false, focused, content)
            .map(|row| self.tap(row, crate::gui::phone::token(&["inbox-item", &ix.to_string()]), None, move |this, _, cx| this.activate_inbox(ix, cx), cx))
    }

    /// An app under the open Apps row, 28: its square, name, last line, time and dot.
    fn app_row(&self, ix: usize, app: &Rc<Conversation>, mark: bool, focused: bool, cx: &mut Context<Self>) -> Stateful<Div> {
        let selected = self.open.as_ref() == Some(&app.key);
        let unread = app.badge() != Badge::None;
        let faint = if selected { theme::text_soft() } else { theme::text_faint() };
        let picture = self.people_state.hub().avatar(&app.key.account(), app.avatar.as_ref(), cx).and_then(|file| file.path).map(std::path::PathBuf::from);
        let content = div()
            .gap(px(8.))
            .child(Avatar::new(&app.key, &app.title, 20.).shape(Shape::Place).image_at(picture).build())
            .children(mark.then(|| super::chat::mark(app.key.network, 12., faint)))
            .child(div().flex_none().max_w(px(110.)).truncate().type_ui().font_weight(if unread { theme::SEMIBOLD } else { theme::REGULAR }).text_color(theme::text()).child(super::chat::one_line(&app.title).into_owned()))
            // A4 off: the name and time only, as every other row.
            .child(div().flex_1().min_w_0().truncate().type_small().text_color(faint).when(crate::gui::app::prefs::choices().previews, |line| line.child(super::chat::one_line(&app.preview).into_owned())))
            .child(div().flex_none().type_micro().text_color(faint).child(row_time(now(), app.updated)))
            .children(super::super::components::row_badge(app));
        let picked = app.clone();
        list_row(("app", ix), theme::row_height(theme::ROW_ONE), selected, focused, content)
            .map(|row| self.tap(row, crate::gui::phone::token(&["row", picked.key.network.label(), &picked.key.account, &picked.key.id]), Some(picked.clone()), move |this, window, cx| this.click_chat(&picked, window, cx), cx))
    }

    /// "Older conversations are in Discord · Slack": each opens that network's home.
    fn end_line(&self, cx: &mut Context<Self>) -> Div {
        let networks: Vec<Network> = self.snapshot.as_ref().map(|snapshot| snapshot.signed_in()).unwrap_or_default();
        let mut line = div().w_full().pt(px(16.)).pb(px(24.)).px(px(theme::PANE_PAD)).flex().flex_wrap().items_center().gap(px(4.)).type_small().text_color(theme::text_faint()).child("Older conversations are in");
        let last = networks.len().saturating_sub(1);
        for (ix, network) in networks.into_iter().enumerate() {
            let link = div()
                .id(("older", network as usize))
                .cursor_pointer()
                .text_color(theme::text_soft())
                .hover(|style| style.text_color(theme::text()))
                .on_mouse_down(MouseButton::Left, cx.listener(move |this, _, _, cx| this.go(Mode::Network(network), cx)))
                .child(if last == 0 { format!("{} ›", network.label()) } else { network.label().to_owned() });
            line = line.child(link);
            if ix < last {
                line = line.child("·");
            }
        }
        line
    }

    /// A placeholder in a row's final geometry, for a list still on its way.
    fn inbox_placeholder(ix: usize) -> Div {
        let widths = [120., 90., 140., 100., 130., 80.];
        let avatar = theme::row_avatar();
        div().h(px(theme::row_height(theme::ROW_TWO))).px(px(16.)).flex().items_center().gap(px(10.)).child(div().size(px(avatar)).rounded(px(avatar / 2.)).bg(theme::hover())).child(
            div().flex().flex_col().gap(px(8.)).child(skeleton(widths[ix % widths.len()], 10.)).child(skeleton(widths[(ix + 2) % widths.len()] + 40., 8.)),
        )
    }

    fn inbox_empty(&self, cx: &mut Context<Self>) -> AnyElement {
        match self.sidebar_state.filter {
            InboxFilter::Unread => {
                let last = self.sidebar_state.last_seen.as_ref().map(|(name, at)| format!("Last: {name}, {}", row_time(now(), *at)));
                let muted = self.sidebar_state.muted_news.len();
                if muted == 0 {
                    return empty_state("icons/check.svg", "You're all caught up", last.as_deref().unwrap_or("")).px(px(24.)).into_any_element();
                }
                if self.sidebar_state.muted_open {
                    return crate::gui::components::scroll::scroll_page("muted-news-scroll-frame", self.muted_news(cx)).into_any_element();
                }
                let words = if muted == 1 { "1 muted conversation has new messages".to_owned() } else { format!("{muted} muted conversations have new messages") };
                let open = button("muted-news", ButtonKind::Secondary, words).h(px(28.)).on_click(cx.listener(|this, _, _, cx| {
                    this.sidebar_state.muted_open = true;
                    cx.notify();
                }));
                empty_state_with("icons/check.svg", "You're all caught up", last.as_deref().unwrap_or(""), open)
            }
            InboxFilter::Mentions => empty_state("icons/at-sign.svg", "No one's waiting on you", "Mentions from the last 30 days show here."),
            InboxFilter::Activity => empty_state("icons/bell.svg", "No recent activity", "Reactions to your messages, replies in followed threads and keyword hits show here."),
            InboxFilter::All | InboxFilter::Directs => {
                let signed_in = self.snapshot.as_ref().is_some_and(|s| !s.signed_in().is_empty());
                empty_state("icons/inbox.svg", "No conversations yet", inbox_guidance(signed_in))
            }
        }
        .px(px(24.))
        .into_any_element()
    }

    /// The muted conversations with new messages, under a `Muted` header, once asked for.
    fn muted_news(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        let look = Look { mark: self.marks_shown(), context: true, time: true, ..Look::default() };
        let rows: Vec<Rc<Conversation>> = self.sidebar_state.muted_news.clone();
        div()
            .id("muted-news-list")
            .pb(px(crate::gui::phone::tokens::safe_bottom()))
            .size_full()
            .overflow_y_scroll()
            .child(section_header("Muted", true))
            .children(rows.iter().map(|c| self.chat_row("muted", c, look, false, cx)))
    }

    pub(super) fn inbox_list(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let state = &self.sidebar_state;
        if state.filter == InboxFilter::Activity && (!state.activity_items.is_empty() || state.activity_loading || self.has_activity_feed()) {
            return self.activity_feed_view(cx);
        }
        if state.filter == InboxFilter::Mentions && (state.mentions_loading || !state.mentions_retry.is_empty()
            || !state.mentions_items.is_empty() || !state.mentions_more.is_empty() || self.has_mentions_history()) {
            return self.mentions_history_view(cx);
        }
        if state.inbox.failed {
            let retry = button("retry-inbox", ButtonKind::Secondary, "Retry")
                .h(px(if crate::gui::phone::active() { crate::gui::phone::tokens::TOUCH } else { 28. }))
                .on_click(cx.listener(|this, _, _, cx| this.retry_inbox(cx)));
            return empty_state_with("icons/circle-alert.svg", "Couldn't load conversations", "Try loading this list again.", retry)
                .px(px(24.)).into_any_element();
        }
        if state.inbox.fresh {
            return div().pt(px(4.)).children((0..6).map(Self::inbox_placeholder)).into_any_element();
        }
        if state.inbox_items.is_empty() {
            return self.inbox_empty(cx);
        }
        let items = state.inbox_items.clone();
        let visible = on_screen(&state.inbox_list, items.len(), |ix| items[ix].height());
        self.watch_rows(items[visible].iter().flat_map(Item::drawn), cx);
        let _ = window;
        let pill = (state.pill > 0).then(|| {
            div()
                .id("new-pill")
                .absolute()
                .top(px(8.))
                .left_0()
                .right_0()
                .flex()
                .justify_center()
                .child(
                    div()
                        .id("new-pill-button")
                        .h(px(24.))
                        .px(px(10.))
                        .rounded(px(12.))
                        .bg(theme::overlay())
                        .shadow(theme::shadow_popover())
                        .flex()
                        .items_center()
                        .gap(px(4.))
                        .cursor_pointer()
                        .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| {
                            cx.stop_propagation();
                            this.sidebar_state.hold.release();
                            this.apply_waiting(cx);
                            this.sidebar_state.inbox_list.scroll_to(gpui::ListOffset::default());
                        }))
                        .child(glyph("icons/chevron-up.svg", 12., theme::text()))
                        .child(div().type_small().font_weight(theme::MEDIUM).text_color(theme::text()).child(format!("{} new", state.pill))),
                )
        });
        div()
            .id("inbox-hold")
            .relative()
            .size_full()
            // Under the pointer the order holds; what arrived meanwhile goes in a second after.
            .on_hover(cx.listener(|this, over: &bool, _, cx| {
                let now = Instant::now();
                this.sidebar_state.hold.hover(*over, now);
                if !*over {
                    if let Some(wait) = this.sidebar_state.hold.free_in(now) {
                        this.settle_later(wait, cx);
                    }
                }
            }))
            .child(crate::gui::components::scroll_frame("inbox-scroll-frame", state.inbox_list.clone(), list(state.inbox_list.clone(), cx.processor(|this: &mut Shell, ix: usize, window, cx| this.inbox_item(ix, window, cx))).pb(px(crate::gui::phone::tokens::safe_bottom())).size_full()).keyboard(false))
            .children(pill)
            .into_any_element()
    }

    fn has_activity_feed(&self) -> bool {
        self.snapshot
            .as_ref()
            .is_some_and(|s| s.accounts.iter().any(|a| a.can.activity_feed))
    }

    fn has_mentions_history(&self) -> bool {
        self.snapshot
            .as_ref()
            .is_some_and(|s| s.accounts.iter().any(|a| a.can.mentions_history))
    }

    fn retry_inbox(&mut self, cx: &mut Context<Self>) {
        self.sidebar_state.inbox.reset();
        self.load_inbox(vec![0], cx);
        cx.notify();
    }

    fn mentions_history_view(&self, cx: &mut Context<Self>) -> AnyElement {
        let state = &self.sidebar_state;
        let toggle_chip = |id: &'static str, label: &'static str, on: bool| {
            div()
                .id(id)
                .px(px(8.))
                .py(px(3.))
                .rounded(px(theme::R_CONTROL))
                .bg(if on { theme::selected() } else { theme::raised() })
                .border_1()
                .border_color(if on { gpui::rgba(0) } else { theme::hairline() })
                .type_small()
                .text_color(if on { theme::text() } else { theme::text_soft() })
                .cursor_pointer()
                .when(!on, |s| s.hover(|s| s.bg(theme::hover())))
                .child(label)
        };
        let bar = div()
            .flex_none()
            .px(px(12.))
            .py(px(6.))
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(6.))
            .child(
                toggle_chip("mentions-everyone", "Include @everyone", state.mentions_everyone)
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_mentions_everyone(cx))),
            )
            .child(
                toggle_chip("mentions-roles", "Include role mentions", state.mentions_roles)
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_mentions_roles(cx))),
            );

        let failed = state.inbox.failed || !state.mentions_retry.is_empty();
        let view = mentions_view(
            !state.mentions_items.is_empty() || !state.inbox_items.is_empty(),
            state.inbox.fresh,
            state.mentions_loading,
            failed,
            !state.mentions_more.is_empty(),
        );
        let page_button = |retry: bool, cx: &mut Context<Self>| {
            let (id, label) = if retry { ("mentions-retry", "Retry") } else { ("mentions-more", "Load more") };
            button(id, ButtonKind::Secondary, label)
                .h(px(if crate::gui::phone::active() { crate::gui::phone::tokens::TOUCH } else { 28. }))
                .on_click(cx.listener(move |this, _, _, cx| {
                    if retry && this.sidebar_state.inbox.failed {
                        this.retry_inbox(cx);
                    }
                    if !retry || !this.sidebar_state.mentions_retry.is_empty() {
                        this.load_more_mentions(retry, cx);
                    }
                }))
        };
        let body: AnyElement = if view == MentionsView::Loading {
            div().pt(px(4.)).children((0..5).map(Self::inbox_placeholder)).into_any_element()
        } else if view == MentionsView::Failed {
            empty_state_with("icons/circle-alert.svg", "Couldn't load mentions", "Check your connection and try again.", page_button(true, cx))
                .into_any_element()
        } else if view == MentionsView::Empty {
            self.inbox_empty(cx)
        } else {
            let mut list_box = div().id("mentions-history-list").pb(px(crate::gui::phone::tokens::safe_bottom())).size_full().overflow_y_scroll().flex().flex_col();
            if !state.inbox_items.is_empty() {
                let look = Look { mark: self.marks_shown(), context: true, time: true, ..Look::default() };
                for item in state.inbox_items.iter() {
                    if let Some(conv) = item.conversation() {
                        list_box = list_box.child(self.chat_row("mention-unread", conv, look, false, cx));
                    }
                }
            }
            if !state.mentions_items.is_empty() {
                list_box = list_box.child(section_header("Recent mentions", state.inbox_items.is_empty()));
                for (ix, hit) in state.mentions_items.iter().enumerate() {
                    let place = match (hit.space_title.as_str(), hit.title.as_str()) {
                        ("", "") => String::new(),
                        ("", ch) => ch.to_owned(),
                        (sp, "") => sp.to_owned(),
                        (sp, ch) => format!("{sp} · #{ch}"),
                    };
                    let header_line = if place.is_empty() {
                        hit.sender.clone()
                    } else {
                        format!("{} · {place}", hit.sender)
                    };
                    let snippet = super::chat::one_line(&hit.text).into_owned();
                    let picked = hit.clone();
                    let dismiss_account = hit.conversation.account();
                    let dismiss_id = hit.message_id.clone();
                    let content = div()
                        .w_full()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .items_start()
                        .gap(px(2.))
                        .child(
                            div()
                                .w_full()
                                .min_w_0()
                                .flex()
                                .items_center()
                                .gap(px(6.))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .type_ui()
                                        .font_weight(theme::MEDIUM)
                                        .text_color(theme::text())
                                        .child(header_line),
                                )
                                .child(div().flex_none().type_micro().text_color(theme::text_faint()).child(row_time(now(), hit.sent)))
                                .child(
                                    div()
                                        .id(("mention-dismiss", ix))
                                        .flex_none()
                                        .size(px(24.))
                                        .rounded(px(theme::R_CONTROL))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .cursor_pointer()
                                        .hover(|s| s.bg(theme::hover()))
                                        .child(glyph("icons/x.svg", 12., theme::text_faint()))
                                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            cx.stop_propagation();
                                            this.dismiss_mention_hit(dismiss_account.clone(), dismiss_id.clone(), cx);
                                        })),
                                ),
                        )
                        .when(!snippet.is_empty(), |col| {
                            col.child(div().w_full().min_w_0().truncate().type_small().text_color(theme::text_soft()).child(snippet))
                        });
                    list_box = list_box.child(
                        list_row(("mention-hit", ix), theme::row_height(theme::ROW_TWO), false, false, content)
                            .on_click(cx.listener(move |this, _, _, cx| this.open_mention_hit(picked.clone(), cx))),
                    );
                }
            }
            if state.mentions_loading {
                list_box = list_box.child(div().flex_none().py(px(8.)).flex().justify_center().type_small()
                    .text_color(theme::text_soft()).child("Loading mentions…"));
            } else if failed || !state.mentions_more.is_empty() {
                list_box = list_box.child(
                    div()
                        .flex_none()
                        .py(px(8.))
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap(px(6.))
                        .children(failed.then(|| div().type_small().text_color(theme::text_soft()).child("Some mentions couldn't load.")))
                        .children(failed.then(|| page_button(true, cx)))
                        .children((!state.mentions_more.is_empty()).then(|| page_button(false, cx))),
                );
            }
            crate::gui::components::scroll::scroll_page("mentions-scroll-frame", list_box).into_any_element()
        };

        div().size_full().flex().flex_col().child(bar).child(div().flex_1().min_h_0().child(body)).into_any_element()
    }

    fn activity_feed_view(&self, cx: &mut Context<Self>) -> AnyElement {
        use protocol::ActivityItemKind;
        let state = &self.sidebar_state;
        let current = state.activity_filter;
        let chips: [(&str, Option<ActivityItemKind>); 6] = [
            ("All", None),
            ("Mentions", Some(ActivityItemKind::Mention)),
            ("Threads", Some(ActivityItemKind::ThreadReply)),
            ("Reactions", Some(ActivityItemKind::Reaction)),
            ("Calls", Some(ActivityItemKind::MissedCall)),
            ("Apps", Some(ActivityItemKind::App)),
        ];
        let mut bar = div().flex_none().px(px(12.)).py(px(6.)).flex().flex_wrap().items_center().gap(px(6.));
        for (ix, (label, kind)) in chips.into_iter().enumerate() {
            let active = current == kind;
            bar = bar.child(
                div()
                    .id(("act-chip", ix))
                    .px(px(8.))
                    .py(px(3.))
                    .rounded(px(theme::R_CONTROL))
                    .bg(if active { theme::selected() } else { theme::raised() })
                    .border_1()
                    .border_color(if active { gpui::rgba(0) } else { theme::hairline() })
                    .type_small()
                    .text_color(if active { theme::text() } else { theme::text_soft() })
                    .cursor_pointer()
                    .when(!active, |s| s.hover(|s| s.bg(theme::hover())))
                    .on_click(cx.listener(move |this, _, _, cx| this.set_activity_filter(kind, cx)))
                    .child(label),
            );
        }

        let body: AnyElement = if state.activity_loading && state.activity_items.is_empty() {
            div().pt(px(4.)).children((0..5).map(Self::inbox_placeholder)).into_any_element()
        } else if let Some(why) = state.activity_error.as_deref().filter(|_| state.activity_items.is_empty()) {
            empty_state("icons/bell.svg", "Couldn't load activity", why).px(px(24.)).into_any_element()
        } else if state.activity_items.is_empty() && state.activity_cursor.is_none() {
            self.inbox_empty(cx)
        } else {
            let revealed = state.activity_revealed.clone();
            let mut list_box = div().id("activity-feed-list").pb(px(crate::gui::phone::tokens::safe_bottom())).size_full().overflow_y_scroll().flex().flex_col();
            if state.activity_items.is_empty() {
                list_box = list_box.child(
                    div()
                        .px(px(16.))
                        .pt(px(16.))
                        .pb(px(4.))
                        .type_small()
                        .text_color(theme::text_soft())
                        .child("No matching activity on this page."),
                );
            }
            for (ix, item) in state.activity_items.iter().enumerate() {
                let kind_word = match item.kind {
                    ActivityItemKind::Mention => "mentioned you".to_owned(),
                    ActivityItemKind::ThreadReply => "replied in a thread".to_owned(),
                    ActivityItemKind::Reaction => {
                        if item.emoji.is_empty() {
                            "reacted to your message".to_owned()
                        } else {
                            format!("reacted {}", item.emoji)
                        }
                    }
                    ActivityItemKind::MissedCall => "missed call".to_owned(),
                    ActivityItemKind::App => "app notification".to_owned(),
                    ActivityItemKind::Invite => "invited you".to_owned(),
                    ActivityItemKind::Other => "activity".to_owned(),
                };
                let who = if item.actor.is_empty() { kind_word } else { format!("{} {kind_word}", item.actor) };
                let snippet = super::chat::one_line(&item.text).into_owned();
                let hide = crate::gui::streamer::is_active()
                    && crate::gui::streamer::contains_sensitive(&item.text)
                    && !revealed.contains(&item.id);
                let picked = item.clone();
                let content = div()
                    .w_full()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .items_start()
                    .gap(px(2.))
                    .child(
                        div()
                            .w_full()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .type_ui()
                                    .font_weight(if item.unread { theme::SEMIBOLD } else { theme::REGULAR })
                                    .text_color(theme::text())
                                    .child(who),
                            )
                            .child(div().flex_none().type_micro().text_color(theme::text_faint()).child(row_time(now(), item.time)))
                            .children(item.unread.then(|| badge_dot(8., if item.kind == ActivityItemKind::Mention { theme::mention() } else { theme::unread() }))),
                    )
                    .when(hide, |col| {
                        let id = item.id.clone();
                        col.child(
                            sensitive_cover(
                                gpui::SharedString::from(format!("reveal-activity-{}", item.id)),
                                cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.sidebar_state.activity_revealed.insert(id.clone());
                                    cx.notify();
                                }),
                            )
                            .w_full(),
                        )
                    })
                    .when(!hide && !snippet.is_empty(), |col| {
                        col.child(
                            div()
                                .w_full()
                                .min_w_0()
                                .truncate()
                                .type_small()
                                .text_color(if item.unread { theme::text() } else { theme::text_soft() })
                                .child(snippet),
                        )
                    });
                let height = theme::row_height(theme::ROW_TWO);
                let row = if hide {
                    list_row_fit(("activity-row", ix), height, false, false, content)
                } else {
                    list_row(("activity-row", ix), height, false, false, content)
                };
                if ix > 0 {
                    list_box = list_box.child(div().flex_none().h(px(1.)).mx(px(theme::INSET + 8.)).bg(theme::hairline()));
                }
                list_box = list_box.child(
                    row.on_click(cx.listener(move |this, _, _, cx| this.open_activity_item(picked.clone(), cx))),
                );
            }
            if state.activity_cursor.is_some() {
                list_box = list_box.child(
                    div()
                        .py(px(8.))
                        .flex()
                        .justify_center()
                        .child(
                            button("activity-more", ButtonKind::Secondary, "Load more")
                                .h(px(28.))
                                .on_click(cx.listener(|this, _, _, cx| this.load_more_activity(cx))),
                        ),
                );
            }
            crate::gui::components::scroll::scroll_page("activity-scroll-frame", list_box).into_any_element()
        };

        div().size_full().flex().flex_col().child(bar).child(div().flex_1().min_h_0().child(body)).into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inbox_empty_guidance_only_asks_signed_out_users_to_sign_in() {
        assert!(!inbox_guidance(true).contains("Sign in"));
        assert!(inbox_guidance(false).contains("Sign in"));
    }

    #[test]
    fn mentions_wait_for_both_sources_and_show_failures_before_empty() {
        assert_eq!(mentions_view(false, true, false, false, false), MentionsView::Loading);
        assert_eq!(mentions_view(false, false, true, false, false), MentionsView::Loading);
        assert_eq!(mentions_view(false, false, false, true, false), MentionsView::Failed);
        assert_eq!(mentions_view(false, true, false, true, false), MentionsView::Failed);
        assert_eq!(mentions_view(false, false, true, true, false), MentionsView::Loading);
        assert_eq!(mentions_view(true, false, false, true, false), MentionsView::List);
        assert_eq!(mentions_view(false, false, false, false, true), MentionsView::List);
        assert_eq!(mentions_view(false, false, false, true, true), MentionsView::List);
        assert_eq!(mentions_view(false, false, false, false, false), MentionsView::Empty);
    }
}
