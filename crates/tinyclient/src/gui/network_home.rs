//! A network's (or Space's) home when no conversation is open: what is happening now, what needs
//! me, and the whole activity timeline of the network by day. Parallel to `tiny/home.rs`, which
//! draws a Tiny server's own home; this one is every other network's.
//!
//! What goes in the timeline is decided by pure functions below (`scoped`, `matches`,
//! `by_day`, `happening`), so the merge, the scoping, the filter and the day groups are tested
//! without a window.

use super::chrome::{self, End};
use super::components::{button, button_with_icon, ended_soon_words, glyph, network_icon, scroll::scroll_page, tip, ButtonKind};
use super::layout::{drags_window, TOP_BAR};
use super::sidebar::inbox::{days_ago, Day};
use super::sidebar::Mode;
use super::state::{Shell, Snapshot};
use super::theme::{self, Type};
use crate::client::ask;
use gpui::{div, prelude::*, px, AnyElement, Context, Div, MouseButton, SharedString, Window};
use protocol::{AccountStatus, CallSupport, Conversation, ConversationKind, EventStatus, Key, Link, Network, Request, Response, Special};
use std::collections::HashSet;
use std::rc::Rc;

/// The home's column is at most this wide, so lines stay readable in a wide window.
const READABLE: f32 = 760.;
/// "Needs attention" lists this many before "Show all".
const ATTENTION_SHOWN: usize = 6;

/// What the timeline lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TimelineFilter {
    #[default]
    Personalized,
    All,
    Mentions,
    Unread,
    Channels,
    Directs,
}

impl TimelineFilter {
    fn label(self) -> &'static str {
        match self {
            TimelineFilter::Personalized => "Personalized",
            TimelineFilter::All => "All",
            TimelineFilter::Mentions => "Mentions",
            TimelineFilter::Unread => "Unread",
            TimelineFilter::Channels => "Channels",
            TimelineFilter::Directs => "DMs",
        }
    }
}

/// What the home remembers while it is on show.
#[derive(Debug, Default)]
pub(super) struct State {
    pub filter: TimelineFilter,
    /// The network whose home was last logged as shown, and whether its timeline had anything,
    /// so the log says it once per visit and again when the timeline fills.
    pub logged: std::cell::Cell<Option<(Network, bool)>>,
}

// ---- What is listed: pure ----------------------------------------------------------------

/// Every conversation of `network` (and of `space`, when one is on show) that the sources hold,
/// each once, newest first. Hidden, archived and request rows are left out; the first source
/// to hold a conversation wins, so a fresher copy goes first in `sources`.
fn scoped(sources: &[&[Rc<Conversation>]], network: Network, space: Option<&Key>) -> Vec<Rc<Conversation>> {
    let mut seen: HashSet<Key> = HashSet::new();
    let mut rows = Vec::new();
    for c in sources.iter().flat_map(|source| source.iter()) {
        if c.key.network != network || c.hidden || c.archived || c.special == Special::Request {
            continue;
        }
        if let Some(space) = space {
            if c.key.account != space.account || c.space.as_deref() != Some(space.id.as_str()) {
                continue;
            }
        }
        if seen.insert(c.key.clone()) {
            rows.push(c.clone());
        }
    }
    rows.sort_by(|a, b| b.updated.cmp(&a.updated).then_with(|| a.title.cmp(&b.title)));
    rows
}

/// What belongs in the timeline: a place that has had a message within the window. Voice rooms
/// and threads are not conversations in time; they are in "Happening now" and under their channel.
/// Older is history: search and the sidebar still hold it.
const WINDOW: i64 = 14 * 86_400;

/// Header unread and mention counts across all non-voice/non-thread conversations in scope,
/// matching what "Mark all read" clears — including older unread mentions outside the 14-day
/// timeline window and mentions inside muted channels.
fn header_counts(rows: &[Rc<Conversation>]) -> (u32, u32) {
    let countable = rows.iter().filter(|c| !matches!(c.kind, ConversationKind::Voice | ConversationKind::Thread));
    let unread = countable.clone().filter(|c| !c.muted).map(|c| c.unread.max(c.mentions)).sum();
    let mentions = countable.map(|c| c.mentions).sum();
    (unread, mentions)
}

fn in_timeline(c: &Conversation, now: i64) -> bool {
    c.updated > 0
        && c.updated >= now - WINDOW
        && !matches!(c.kind, ConversationKind::Voice | ConversationKind::Thread)
}

fn matches(filter: TimelineFilter, c: &Conversation) -> bool {
    match filter {
        TimelineFilter::All => true,
        // All without the muted; a mention still shows, as on Unread.
        TimelineFilter::Personalized => !c.muted || c.mentions > 0,
        TimelineFilter::Mentions => c.mentions > 0,
        // A muted channel is quiet here; a mention still shows, because someone waits on me.
        TimelineFilter::Unread => (!c.muted && c.unread > 0) || c.mentions > 0,
        TimelineFilter::Channels => !c.kind.is_direct(),
        TimelineFilter::Directs => c.kind.is_direct(),
    }
}

/// Rows under their day, in the order given. `day_of` says which day an `updated` falls in.
fn by_day(rows: &[Rc<Conversation>], day_of: impl Fn(i64) -> Day) -> Vec<(Day, Vec<Rc<Conversation>>)> {
    let mut groups: Vec<(Day, Vec<Rc<Conversation>>)> = Vec::new();
    for row in rows {
        let day = day_of(row.updated);
        match groups.last_mut() {
            Some((last, members)) if *last == day => members.push(row.clone()),
            _ => groups.push((day, vec![row.clone()])),
        }
    }
    groups
}

/// The newest line of a timeline row, led by who spoke in a channel or group; a direct row's
/// title already names the person.
fn activity_line(c: &Conversation) -> String {
    if c.preview.is_empty() {
        return String::new();
    }
    match super::sidebar::chat::sender(c) {
        Some(who) => format!("{who}: {}", c.preview),
        None => c.preview.clone(),
    }
}

/// The conversations that need me: mentions first, then unread people, each once.
fn needs_attention(rows: &[Rc<Conversation>]) -> Vec<Rc<Conversation>> {
    let mentioned = rows.iter().filter(|c| c.mentions > 0);
    let people = rows.iter().filter(|c| c.mentions == 0 && c.kind.is_direct() && !c.muted && !c.bot && c.unread > 0);
    mentioned.chain(people).cloned().collect()
}

/// One thing going on now, and what pressing it does.
#[derive(Debug, Clone, PartialEq)]
struct Live {
    id: String,
    icon: &'static str,
    title: String,
    detail: String,
    action: LiveAction,
}

#[derive(Debug, Clone, PartialEq)]
enum LiveAction {
    /// Join the call from here.
    Join(Key),
    /// Hand the call to the network's own app (a Slack huddle).
    Handoff(Key),
    /// Open the conversation.
    Open(Key, String),
    /// Open a server or workspace (an event with no channel of its own).
    Space(Key),
    /// Open a link (a meeting's join URL).
    Link(String),
}

/// Calls and streams running in these conversations: a Discord voice room or stage, a Slack
/// huddle, a Telegram or Signal call. One per conversation.
fn happening(rows: &[Rc<Conversation>]) -> Vec<Live> {
    let mut live: Vec<Live> = rows
        .iter()
        .filter_map(|c| {
            let inside = c.occupants.as_ref().filter(|inside| inside.total > 0 || inside.live)?;
            let (icon, noun) = if inside.stage {
                ("icons/radio.svg", "Stage")
            } else if c.kind == ConversationKind::Voice {
                ("icons/volume-2.svg", "Voice")
            } else if c.key.network == Network::Slack {
                ("icons/headphones.svg", "Huddle")
            } else {
                ("icons/phone.svg", "Call")
            };
            let who = match inside.people.as_slice() {
                [] => format!("{} in it", inside.total),
                [one] if inside.total <= 1 => one.name.clone(),
                [first, ..] => format!("{} and {} more", first.name, inside.total.saturating_sub(1)),
            };
            let place = if c.space_title.is_empty() { String::new() } else { format!(" · {}", c.space_title) };
            let action = match c.call {
                CallSupport::Native => LiveAction::Join(c.key.clone()),
                CallSupport::Handoff => LiveAction::Handoff(c.key.clone()),
                _ => LiveAction::Open(c.key.clone(), c.title.clone()),
            };
            Some(Live { id: c.key.id.clone(), icon, title: c.title.clone(), detail: format!("{noun} · {who}{place}"), action })
        })
        .collect();
    live.sort_by(|a, b| a.title.cmp(&b.title));
    live
}

/// What the header says of an account that is not connected, or `None` when it is.
fn account_trouble(account: &AccountStatus) -> Option<String> {
    if !account.required.is_empty() {
        return Some(account.required.clone());
    }
    match account.link {
        Link::Connected => None,
        Link::Offline if !account.detail.is_empty() => Some(account.detail.clone()),
        Link::Offline if account.reconnecting => Some(format!("Reconnecting {}…", account.name)),
        Link::Offline => Some(format!("{} is offline", account.name)),
        // Ended within a minute of the sign-in that made it: said so, and no cause (#1121).
        Link::Expired if account.ended_soon_after_sign_in => {
            Some(ended_soon_words(account.key.network.label(), &format!("{}'s session", account.name)))
        }
        Link::Expired => Some(format!("{} was signed out by the network.", account.name)),
        Link::SignedOut => Some(format!("{} is signed out", account.name)),
    }
}

// ---- The window ----------------------------------------------------------------------------

impl Shell {
    /// The unified home for the network (or Space) on show: header, what is happening now, what
    /// needs me, and the timeline. The caller mounts it when no conversation is open.
    pub(super) fn network_home(&self, snapshot: &Snapshot, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let mode = self.sidebar_state.mode.clone();
        let Some(network) = mode.network() else {
            return div().size_full();
        };
        let space: Option<Key> = match &mode {
            Mode::Space(space) => Some(space.clone()),
            Mode::Network(Network::Slack) => self.sidebar_state.slack.clone(),
            Mode::Network(Network::Mattermost) => self.sidebar_state.mattermost.clone(),
            _ => None,
        };
        let now = crate::view::now();
        let home = &self.sidebar_state.home;
        let tree_rows: Vec<Rc<Conversation>> = self
            .trees
            .values()
            .filter(|tree| tree.conversations.first().is_none_or(|c| c.key.network == network))
            .flat_map(|tree| tree.conversations.iter().cloned())
            .collect();
        let rows = scoped(&[home.chats.as_slice(), home.in_voice.as_slice(), tree_rows.as_slice(), self.sidebar_state.inbox.all()], network, space.as_ref());
        let timeline: Vec<Rc<Conversation>> = rows.iter().filter(|c| in_timeline(c, now)).cloned().collect();

        let title: String = space
            .as_ref()
            .and_then(|space| rows.iter().find(|c| !c.space_title.is_empty() && c.space.as_deref() == Some(space.id.as_str())).map(|c| c.space_title.clone()))
            .unwrap_or_else(|| network.label().to_owned());
        let (unread, mentions) = header_counts(&rows);
        let accounts: Vec<_> = snapshot
            .accounts
            .iter()
            .filter(|account| account.key.network == network && space.as_ref().is_none_or(|space| account.key.account == space.account))
            .collect();
        let mut facts = vec![format!("{} {}", accounts.len(), if accounts.len() == 1 { "account" } else { "accounts" })];
        facts.push(format!("{unread} unread"));
        facts.push(format!("{mentions} {}", if mentions == 1 { "mention" } else { "mentions" }));
        if network == Network::Discord && home.online > 0 {
            facts.push(format!("{} online", home.online));
        }

        // The strip: where the window's buttons are, then the network.
        let end_pad = chrome::end_pad(End::Conversation, 12.);
        let window_buttons = end_pad > 12.;
        let bar = drags_window(div())
            .h(px(TOP_BAR))
            .flex_none()
            .pl(px(theme::PANE_PAD))
            .pr(px(end_pad))
            .border_b_1()
            .border_color(theme::hairline())
            .flex()
            .items_center()
            .gap(px(8.))
            .child(self.strip_controls(window, cx))
            .child(div().flex_none().ml(px(12.)).child(network_icon(network, 16.)))
            .child(div().flex_1().min_w_0().truncate().type_title().text_color(theme::text()).child(title.clone()))
            .when(window_buttons, |bar| bar.child(div().flex_none().w(px(1.)).h(px(16.)).bg(theme::hairline())));

        // Header: the numbers, the accounts that need a word, the two quick actions.
        let mut header = div().flex().flex_col().gap(px(10.)).child(
            div()
                .flex()
                .items_center()
                .gap(px(12.))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .child(div().min_w_0().truncate().type_headline().text_color(theme::text()).child(title))
                        .child(div().type_small().text_color(theme::text_faint()).child(facts.join(" · "))),
                )
                .child(
                    div()
                        .flex_none()
                        .flex()
                        .gap(px(8.))
                        .child(
                            button_with_icon("nh-new-message", ButtonKind::Primary, "icons/square-pen.svg", "New message")
                                .on_click(cx.listener(|this, _, window, cx| this.open_switcher("", window, cx))),
                        )
                        .when(unread > 0 || mentions > 0, |actions| {
                            let space = space.clone();
                            actions.child(
                                button_with_icon("nh-mark-read", ButtonKind::Secondary, "icons/check-check.svg", "Mark all read")
                                    .on_click(cx.listener(move |this, _, _, cx| this.network_home_mark_read(network, space.clone(), cx))),
                            )
                        }),
                ),
        );
        for account in &accounts {
            if let Some(words) = account_trouble(account) {
                let key = account.key.clone();
                let id = SharedString::from(format!("nh-trouble-{}", key.account));
                let action = match account.link {
                    _ if !account.required.is_empty() => None,
                    Link::Offline => Some(button(id, ButtonKind::Secondary, "Retry now").on_click(cx.listener(move |this, _, _, cx| this.retry_account(key.clone(), cx)))),
                    Link::Expired => Some(button(id, ButtonKind::Secondary, "Sign in again").on_click(cx.listener(move |this, _, _, cx| this.sign_in_account(key.clone(), cx)))),
                    _ => None,
                };
                header = header.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .px(px(12.))
                        .py(px(8.))
                        .rounded(px(theme::R_CONTROL))
                        .bg(theme::warning_soft())
                        .child(glyph("icons/triangle-alert.svg", 14., theme::warning()))
                        .child(div().flex_1().min_w_0().whitespace_normal().type_small().text_color(theme::text()).child(words))
                        .children(action),
                );
            }
        }

        let mut column = div().w_full().max_w(px(READABLE)).px(px(32.)).pt(px(24.)).pb(px(40.)).flex().flex_col().gap(px(24.)).child(header);

        // Happening now. Voice rooms the home read, calls in the tree, today's meetings and
        // Discord events that have started.
        let mut now_items = happening(&rows);
        for event in home.upcoming.iter().filter(|event| network == Network::Teams && super::time::same_day(event.start, now)) {
            // Neither a join link nor a chat: nothing to press.
            if !event.join_url.starts_with("https://") && event.conversation.is_empty() {
                continue;
            }
            let link = event.join_url.starts_with("https://").then(|| event.join_url.clone());
            now_items.push(Live {
                id: event.id.clone(),
                icon: "icons/calendar.svg",
                title: event.title.clone(),
                detail: super::time::meeting_display(event, now),
                action: link.map_or_else(|| LiveAction::Open(Key { network, account: home.upcoming_account.clone(), id: event.conversation.clone() }, event.title.clone()), LiveAction::Link),
            });
        }
        for event in self
            .sidebar_state
            .space_events
            .iter()
            .filter(|(key, _)| space.as_ref().is_none_or(|space| *key == space))
            .flat_map(|(_, events)| events)
            .filter(|event| event.status == EventStatus::Active && event.key.network == network)
        {
            now_items.push(Live {
                id: event.key.id.clone(),
                icon: "icons/calendar.svg",
                title: event.name.clone(),
                detail: if event.place.is_empty() { "Event · live now".to_owned() } else { format!("Event · {}", event.place) },
                action: event.conversation.clone().map_or_else(|| LiveAction::Space(event.space.clone()), |key| LiveAction::Open(key, event.name.clone())),
            });
        }
        if !now_items.is_empty() {
            let mut section = div().flex().flex_col().gap(px(8.)).child(heading("Happening now", Some(now_items.len())));
            for item in now_items {
                section = section.child(self.network_home_live(item, cx));
            }
            column = column.child(section);
        }

        // Needs attention.
        let attention = needs_attention(&timeline);
        let requests = home.requests + home.friend_requests;
        if !attention.is_empty() || requests > 0 {
            let total = attention.len();
            let mut section = div().flex().flex_col().gap(px(8.)).child(heading("Needs attention", Some(total)));
            for c in attention.iter().take(ATTENTION_SHOWN) {
                section = section.child(self.network_home_row("nh-attn", c, now, cx));
            }
            if total > ATTENTION_SHOWN {
                section = section.child(
                    div()
                        .id("nh-attn-all")
                        .px(px(8.))
                        .py(px(6.))
                        .type_small()
                        .text_color(theme::accent_text())
                        .cursor_pointer()
                        .hover(|style| style.underline())
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.network_home_state.filter = TimelineFilter::Unread;
                            cx.notify();
                        }))
                        .child(format!("Show all {total}")),
                );
            }
            if requests > 0 {
                let words = match (home.requests, home.friend_requests) {
                    (m, 0) => format!("{m} message {}", if m == 1 { "request" } else { "requests" }),
                    (0, f) => format!("{f} friend {}", if f == 1 { "request" } else { "requests" }),
                    (m, f) => format!("{m} message requests · {f} friend requests"),
                };
                section = section.child(div().px(px(8.)).type_small().text_color(theme::text_soft()).child(words));
            }
            column = column.child(section);
        }

        // The timeline.
        let has_channels = timeline.iter().any(|c| !c.kind.is_direct());
        // A Channels filter carried over from a network that had channels reads as All here.
        let filter = match self.network_home_state.filter {
            TimelineFilter::Channels if !has_channels => TimelineFilter::All,
            other => other,
        };
        let mut chips = div().flex().flex_wrap().gap(px(6.));
        for candidate in [TimelineFilter::Personalized, TimelineFilter::All, TimelineFilter::Mentions, TimelineFilter::Unread, TimelineFilter::Channels, TimelineFilter::Directs] {
            if candidate == TimelineFilter::Channels && !has_channels {
                continue;
            }
            let lit = candidate == filter;
            chips = chips.child(
                div()
                    .id(SharedString::from(format!("nh-filter-{}", candidate.label())))
                    .h(px(24.))
                    .px(px(10.))
                    .rounded_full()
                    .flex()
                    .items_center()
                    .type_small()
                    .cursor_pointer()
                    .border_1()
                    .when(lit, |chip| chip.bg(theme::accent_soft()).border_color(gpui::transparent_black()).text_color(theme::accent_text()))
                    .when(!lit, |chip| chip.bg(theme::raised()).border_color(theme::hairline()).text_color(theme::text_soft()).hover(|style| style.border_color(theme::border())))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.network_home_state.filter = candidate;
                        cx.notify();
                    }))
                    .child(candidate.label()),
            );
        }
        let shown: Vec<Rc<Conversation>> = timeline.iter().filter(|c| matches(filter, c)).cloned().collect();
        let seen = Some((network, !timeline.is_empty()));
        if self.network_home_state.logged.replace(seen) != seen {
            tracing::info!("tinyclient: network home: {} with {} in its timeline", network.word(), timeline.len());
            tracing::info!("tinyclient: network home: {} under {} shows {} of {} in its timeline", network.word(), filter.label().to_lowercase(), shown.len(), timeline.len());
            let named = shown.iter().filter(|c| !c.preview.is_empty() && super::sidebar::chat::sender(c).is_some()).count();
            tracing::info!("tinyclient: network home: {} under {} names who spoke on {named} of {} rows", network.word(), filter.label().to_lowercase(), shown.len());
        }
        let mut section = div().flex().flex_col().gap(px(8.)).child(heading("Activity", Some(shown.len()))).child(chips);
        if shown.is_empty() {
            section = section.child(
                div()
                    .p(px(16.))
                    .rounded(px(theme::R_CARD))
                    .bg(theme::raised())
                    .border_1()
                    .border_color(theme::hairline())
                    .type_ui()
                    .text_color(theme::text_soft())
                    .child(if !timeline.is_empty() {
                        "Nothing matches this filter."
                    } else if accounts.iter().any(|account| account.link != Link::Connected) {
                        "Messages will show up here once this network is connected."
                    } else {
                        "Nothing here yet. New messages will show up as they arrive."
                    }),
            );
        }
        for (day, members) in by_day(&shown, |at| Day::of(days_ago(now, at))) {
            section = section.child(div().pt(px(8.)).type_micro().text_color(theme::text_faint()).child(day.label().to_uppercase()));
            let mut card = div().flex().flex_col().rounded(px(theme::R_CARD)).bg(theme::raised()).border_1().border_color(theme::hairline()).overflow_hidden();
            for c in &members {
                card = card.child(self.network_home_row("nh-row", c, now, cx));
            }
            section = section.child(card);
        }
        column = column.child(section);

        div().size_full().flex().flex_col().child(bar).child(
            div().flex_1().min_h_0().child(scroll_page(
                "network-home-scroll-frame",
                div().id("network-home").size_full().overflow_y_scroll().flex().flex_col().items_center().child(column),
            )),
        )
    }

    /// One conversation of the timeline or the attention list: face, name and where it is, the
    /// newest line, how long ago, and what is unread. One press opens it.
    fn network_home_row(&self, prefix: &'static str, c: &Rc<Conversation>, now: i64, cx: &mut Context<Self>) -> AnyElement {
        let row = c.clone();
        let place = match (c.space_title.is_empty(), c.group_title.is_empty()) {
            (true, _) => String::new(),
            (false, true) => c.space_title.clone(),
            (false, false) => format!("{} › {}", c.space_title, c.group_title),
        };
        let badge = if c.mentions > 0 {
            Some((c.mentions.to_string(), true))
        } else if c.unread > 0 && !c.muted {
            Some((if c.unread > 99 { "99+".to_owned() } else { c.unread.to_string() }, false))
        } else {
            None
        };
        div()
            .id(SharedString::from(format!("{prefix}-{}-{}", c.key.account, c.key.id)))
            .flex()
            .items_center()
            .gap(px(12.))
            .px(px(12.))
            .py(px(8.))
            .cursor_pointer()
            .hover(|style| style.bg(theme::hover()))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |this, _, _, cx| this.pick_row(&row, cx)))
            .child(self.conversation_avatar(c, 32., theme::raised(), cx))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(1.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .type_ui()
                                    .font_weight(if badge.is_some() { theme::SEMIBOLD } else { gpui::FontWeight::NORMAL })
                                    .text_color(theme::text())
                                    .child(c.title.clone()),
                            )
                            .child(div().flex_1().min_w_0().truncate().type_small().text_color(theme::text_faint()).child(place)),
                    )
                    .when(!c.preview.is_empty(), |col| col.child(div().min_w_0().truncate().type_small().text_color(theme::text_soft()).child(activity_line(c)))),
            )
            .child(div().flex_none().type_small().text_color(theme::text_faint()).child(crate::view::age(now, c.updated)))
            .children(badge.map(|(count, mention)| {
                div()
                    .flex_none()
                    .min_w(px(18.))
                    .h(px(18.))
                    .px(px(5.))
                    .rounded_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .type_micro()
                    .font_weight(theme::SEMIBOLD)
                    .when(mention, |pill| pill.bg(theme::danger_fill()).text_color(theme::on_accent()))
                    .when(!mention, |pill| pill.bg(theme::accent_soft()).text_color(theme::accent_text()))
                    .child(count)
            }))
            .into_any_element()
    }

    /// A "Happening now" card with its one-press Join or Open.
    fn network_home_live(&self, item: Live, cx: &mut Context<Self>) -> Div {
        let (label, kind) = match &item.action {
            LiveAction::Join(_) | LiveAction::Handoff(_) | LiveAction::Link(_) => ("Join", ButtonKind::Secondary),
            LiveAction::Open(..) | LiveAction::Space(_) => ("Open", ButtonKind::Ghost),
        };
        let action = item.action.clone();
        let id = SharedString::from(format!("nh-live-{}", item.id));
        div()
            .flex()
            .items_center()
            .gap(px(12.))
            .px(px(12.))
            .py(px(10.))
            .rounded(px(theme::R_CARD))
            .bg(theme::raised())
            .border_1()
            .border_color(theme::hairline())
            .child(glyph(item.icon, 16., theme::positive()))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(div().min_w_0().truncate().type_ui().font_weight(theme::SEMIBOLD).text_color(theme::text()).child(item.title))
                    .child(div().min_w_0().truncate().type_small().text_color(theme::text_soft()).child(item.detail)),
            )
            .child(
                crate::gui::components::button(id, kind, label)
                    .tooltip(tip(label, None))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |this, _, _, cx| match action.clone() {
                        LiveAction::Join(key) => this.call_start(key, cx),
                        LiveAction::Handoff(key) => this.call_handoff(key, cx),
                        LiveAction::Open(key, title) => this.select(key, &title, cx),
                        LiveAction::Space(key) => this.go(Mode::Space(key), cx),
                        LiveAction::Link(url) => cx.open_url(&url),
                    })),
            )
    }

    /// Everything with a badge in this network (or Space) is read.
    fn network_home_mark_read(&mut self, network: Network, space: Option<Key>, cx: &mut Context<Self>) {
        let request = Request::MarkAllRead { network: Some(network), space, folder: None };
        self.off_thread(cx, move || ask(&request), |this, answer, cx| {
            match answer {
                Ok(Response::Ok) => this.toast(Some(("icons/check.svg", theme::text_soft())), "Marked as read", cx),
                Ok(Response::Error { detail, .. }) => this.toast(Some(("icons/circle-alert.svg", theme::danger())), detail, cx),
                Err(err) => this.toast(Some(("icons/circle-alert.svg", theme::danger())), crate::client::trouble_words("inbox", &err), cx),
                _ => {}
            }
            let pages = this.sidebar_state.inbox.stale();
            this.load_inbox(pages, cx);
        });
    }
}

fn heading(words: &'static str, count: Option<usize>) -> Div {
    div()
        .flex()
        .items_center()
        .gap(px(6.))
        .type_micro()
        .text_color(theme::text_faint())
        .child(words.to_uppercase())
        .children(count.map(|count| div().text_color(theme::text_faint()).child(format!("— {count}"))))
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::Occupants;

    fn row(id: &str, kind: ConversationKind, updated: i64) -> Rc<Conversation> {
        let mut c = crate::gui::sidebar::tests::row(id, kind);
        c.key.network = Network::Slack;
        c.updated = updated;
        Rc::new(c)
    }

    fn with(c: &Rc<Conversation>, change: impl FnOnce(&mut Conversation)) -> Rc<Conversation> {
        let mut c = (**c).clone();
        change(&mut c);
        Rc::new(c)
    }

    fn ids(rows: &[Rc<Conversation>]) -> Vec<&str> {
        rows.iter().map(|c| c.key.id.as_str()).collect()
    }

    #[test]
    fn an_expired_account_whose_session_ended_soon_after_a_sign_in_is_said_so_in_the_header() {
        let mut account: AccountStatus = serde_json::from_value(serde_json::json!({
            "key": {"network": "discord", "account": "1000"}, "name": "Fernhill", "link": "expired", "attention": 0, "unread": false
        }))
        .unwrap();
        // Expired the ordinary way: today's words, to the letter.
        assert_eq!(account_trouble(&account).as_deref(), Some("Fernhill was signed out by the network."));
        account.ended_soon_after_sign_in = true;
        assert_eq!(
            account_trouble(&account).as_deref(),
            Some("Discord ended Fernhill's session within a minute of the sign-in. Signing in again at once usually ends the same way, and each attempt looks to Discord like a stolen token.")
        );
        // Only with `Expired`: an account that is up says nothing of a sign-in.
        account.link = Link::Connected;
        assert_eq!(account_trouble(&account), None);
    }

    #[test]
    fn a_conversation_held_by_two_sources_is_listed_once_newest_first() {
        let chat = row("a", ConversationKind::Direct, 100);
        let fresher = with(&chat, |c| c.updated = 300);
        let other = row("b", ConversationKind::Channel, 200);
        let (first, second) = (vec![fresher], vec![chat.clone(), other.clone()]);
        let rows = scoped(&[first.as_slice(), second.as_slice()], Network::Slack, None);
        assert_eq!(ids(&rows), ["a", "b"]);
        assert_eq!(rows[0].updated, 300, "the first source's copy is the one kept");
    }

    #[test]
    fn hidden_archived_requests_and_other_networks_are_left_out() {
        let ok = row("ok", ConversationKind::Direct, 10);
        let hidden = with(&ok, |c| (c.key.id, c.hidden) = ("hidden".into(), true));
        let archived = with(&ok, |c| (c.key.id, c.archived) = ("archived".into(), true));
        let request = with(&ok, |c| (c.key.id, c.special) = ("request".into(), Special::Request));
        let elsewhere = with(&ok, |c| (c.key.id, c.key.network) = ("elsewhere".into(), Network::Discord));
        let held = vec![ok.clone(), hidden, archived, request, elsewhere];
        let rows = scoped(&[held.as_slice()], Network::Slack, None);
        assert_eq!(ids(&rows), ["ok"]);
    }

    #[test]
    fn a_space_keeps_only_its_own_conversations() {
        let inside = with(&row("in", ConversationKind::Channel, 5), |c| c.space = Some("T1".into()));
        let beside = with(&inside, |c| (c.key.id, c.space) = ("beside".into(), Some("T2".into())));
        let direct = row("dm", ConversationKind::Direct, 9);
        let space = Key { network: Network::Slack, account: inside.key.account.clone(), id: "T1".into() };
        let held = vec![inside, beside, direct];
        let rows = scoped(&[held.as_slice()], Network::Slack, Some(&space));
        assert_eq!(ids(&rows), ["in"]);
    }

    #[test]
    fn filters_pick_what_they_say() {
        let direct = with(&row("d", ConversationKind::Direct, 1), |c| c.unread = 2);
        let channel = with(&row("c", ConversationKind::Channel, 1), |c| c.mentions = 1);
        let quiet = row("q", ConversationKind::Channel, 1);
        // A muted channel is quiet on the Unread filter; a mention still waits on me there.
        let muted = with(&row("m", ConversationKind::Channel, 1), |c| (c.unread, c.muted) = (3, true));
        let muted_ping = with(&row("n", ConversationKind::Channel, 1), |c| (c.unread, c.mentions, c.muted) = (3, 1, true));
        let all = [direct.clone(), channel.clone(), quiet.clone(), muted.clone(), muted_ping.clone()];
        let pick = |f| all.iter().filter(|c| matches(f, c)).map(|c| c.key.id.as_str()).collect::<Vec<_>>();
        assert_eq!(pick(TimelineFilter::All), ["d", "c", "q", "m", "n"]);
        assert_eq!(pick(TimelineFilter::Mentions), ["c", "n"]);
        assert_eq!(pick(TimelineFilter::Unread), ["d", "c", "n"]);
        assert_eq!(pick(TimelineFilter::Channels), ["c", "q", "m", "n"]);
        assert_eq!(pick(TimelineFilter::Directs), ["d"]);
        assert_eq!(pick(TimelineFilter::Personalized), ["d", "c", "q", "n"]);
        // The home opens on it: everything that is not muted, plus mentions anywhere.
        assert_eq!(TimelineFilter::default(), TimelineFilter::Personalized);
    }

    #[test]
    fn days_group_in_order_and_split_when_the_day_changes() {
        let rows = [row("a", ConversationKind::Direct, 900), row("b", ConversationKind::Direct, 800), row("c", ConversationKind::Direct, 100)];
        let groups = by_day(&rows, |at| if at >= 500 { Day::Today } else { Day::Earlier });
        assert_eq!(groups.iter().map(|(day, members)| (*day, ids(members))).collect::<Vec<_>>(), [(Day::Today, vec!["a", "b"]), (Day::Earlier, vec!["c"])]);
    }

    #[test]
    fn voice_rooms_and_threads_are_not_in_the_timeline() {
        let now = 2_000_000;
        assert!(in_timeline(&row("c", ConversationKind::Channel, now - 10), now));
        assert!(!in_timeline(&row("v", ConversationKind::Voice, now - 10), now));
        assert!(!in_timeline(&row("t", ConversationKind::Thread, now - 10), now));
        assert!(!in_timeline(&row("never", ConversationKind::Channel, 0), now));
        // The window keeps two weeks: the boundary day is kept, the day before it is history.
        assert!(in_timeline(&row("edge", ConversationKind::Channel, now - WINDOW), now));
        assert!(!in_timeline(&row("old", ConversationKind::Channel, now - WINDOW - 1), now));
    }

    #[test]
    fn mentions_come_before_unread_people_in_the_attention_list() {
        let person = with(&row("p", ConversationKind::Direct, 9), |c| c.unread = 3);
        let mention = with(&row("m", ConversationKind::Channel, 1), |c| c.mentions = 1);
        let muted = with(&row("x", ConversationKind::Direct, 9), |c| (c.unread, c.muted) = (3, true));
        assert_eq!(ids(&needs_attention(&[person, mention, muted])), ["m", "p"]);
    }

    #[test]
    fn a_running_huddle_is_happening_now_with_its_hand_off() {
        let huddle = with(&row("h", ConversationKind::Channel, 1), |c| {
            c.call = CallSupport::Handoff;
            c.occupants = Some(Occupants { total: 2, ..Occupants::default() });
        });
        let quiet = row("q", ConversationKind::Channel, 1);
        let live = happening(&[huddle.clone(), quiet]);
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].action, LiveAction::Handoff(huddle.key.clone()));
        assert_eq!(live[0].detail, "Huddle · 2 in it");
    }

    #[test]
    fn a_channel_row_names_who_spoke() {
        let channel = with(&row("c", ConversationKind::Channel, 1), |c| {
            c.preview = "Hello".into();
            c.preview_from = "Dita Novak".into();
        });
        assert_eq!(activity_line(&channel), "Dita: Hello");
        let mine = with(&channel, |c| {
            c.preview_mine = true;
            c.preview_from.clear();
        });
        assert_eq!(activity_line(&mine), "You: Hello");
        let direct = with(&row("d", ConversationKind::Direct, 1), |c| {
            c.preview = "Hello".into();
            c.preview_from = "Dita Novak".into();
        });
        assert_eq!(activity_line(&direct), "Hello", "a direct row's title already names the person");
        let silent = with(&channel, |c| c.preview.clear());
        assert_eq!(activity_line(&silent), "");
    }

    #[test]
    fn older_unread_mentions_still_count_for_header_and_mark_all_read() {
        let now = 2_000_000;
        // Older than the 14-day timeline window, with an unread mention in a muted channel.
        let old_mention = with(&row("old", ConversationKind::Channel, now - WINDOW - 10), |c| {
            c.unread = 2;
            c.mentions = 1;
            c.muted = true;
        });
        assert!(!in_timeline(&old_mention, now));
        let (unread, mentions) = header_counts(&[old_mention]);
        assert_eq!(unread, 0);
        assert_eq!(mentions, 1);
        // Header shows Mark all read whenever unread > 0 || mentions > 0.
        assert!(unread > 0 || mentions > 0);
    }
}
