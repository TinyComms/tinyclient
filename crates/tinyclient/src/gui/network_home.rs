//! A network's (or Space's) home when no conversation is open: what is happening now, what needs
//! me, and what else happened there by day. A Tiny server has its own home (`tiny/home.rs`),
//! drawn from the same column, tabs and rows, which are here; People borrows them too
//! (`people/list.rs`).
//!
//! What goes where is decided by pure functions below (`scoped`, `matches`, `split`, `by_day`,
//! `happening`), so the merge, the scoping, the filter, the two lists having nothing in common
//! and the day groups are tested without a window.

use super::chrome::{self, End};
use super::components::{button, ended_soon_words, glyph, icon_button, network_icon, row_badge, row_tone, scroll::scroll_page, spoken, tip, Avatar, ButtonKind};
use super::layout::{drags_window, TOP_BAR};
use super::phone::{self, tokens};
use super::sidebar::chat::{self, row_time};
use super::sidebar::home::Drill;
use super::sidebar::inbox::{days_ago, Day};
use super::sidebar::Mode;
use super::state::{Shell, Snapshot};
use super::theme::{self, Type};
use super::components::scroll::gutter;
use super::time;
use crate::client::ask;
use gpui::{div, prelude::*, px, AnyElement, Context, Div, MouseButton, SharedString, Stateful, Window};
use protocol::{AccountStatus, CallSupport, Conversation, ConversationKind, EventStatus, Key, Link, Network, Request, Response, Special};
use std::collections::HashSet;
use std::path::PathBuf;
use std::rc::Rc;

/// Where a home's words start, from the pane's edge.
pub(super) const WORDS: f32 = theme::PANE_PAD + PAD;

/// The column with the pane's edges, as a desktop has it.
pub(super) const fn column_width() -> f32 {
    READABLE + 2. * theme::PANE_PAD
}

/// A home's rows are at most this wide, as Catch up's are, so lines stay readable.
const READABLE: f32 = 720.;
/// A row's fill reaches this far past its words, on both sides.
const PAD: f32 = 12.;
/// Around each word of [`tabs`] on a phone: a short one is still as wide as a thumb.
pub(super) const TAB_PAD: f32 = 11.;
/// Faces drawn on a call's row; the names after them say how many more.
const FACES: usize = 4;
const FACE: f32 = 18.;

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
            TimelineFilter::Personalized => "For you",
            TimelineFilter::All => "All",
            TimelineFilter::Mentions => "Mentions",
            TimelineFilter::Unread => "Unread",
            TimelineFilter::Channels => "Channels",
            TimelineFilter::Directs => "DMs",
        }
    }

    /// Its name in the log, which the lab reads.
    fn word(self) -> &'static str {
        match self {
            TimelineFilter::Personalized => "personalized",
            TimelineFilter::All => "all",
            TimelineFilter::Mentions => "mentions",
            TimelineFilter::Unread => "unread",
            TimelineFilter::Channels => "channels",
            TimelineFilter::Directs => "dms",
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

/// The newest line of a row, led by who spoke in a channel or group; a direct row's title already
/// names the person.
pub(super) fn activity_line(c: &Conversation) -> String {
    let words = chat::one_line(&c.preview);
    match chat::sender(c).filter(|_| !words.is_empty()) {
        Some(who) => format!("{who}: {words}"),
        None => words.into_owned(),
    }
}

/// The conversations that need me: mentions first, then unread people, each once.
pub(super) fn needs_attention(rows: &[Rc<Conversation>]) -> Vec<Rc<Conversation>> {
    let mentioned = rows.iter().filter(|c| c.mentions > 0);
    let people = rows.iter().filter(|c| c.mentions == 0 && c.kind.is_direct() && !c.muted && !c.bot && c.unread > 0);
    mentioned.chain(people).cloned().collect()
}

/// The two lists of the page: what needs me, then the rest the filter keeps. Nothing is in both.
/// Only the view the home opens on has the first; any other is one list of what it names.
fn split(filter: TimelineFilter, timeline: &[Rc<Conversation>]) -> (Vec<Rc<Conversation>>, Vec<Rc<Conversation>>) {
    let first = if filter == TimelineFilter::Personalized { needs_attention(timeline) } else { Vec::new() };
    let above: HashSet<&Key> = first.iter().map(|c| &c.key).collect();
    let rest = timeline.iter().filter(|c| matches(filter, c) && !above.contains(&c.key)).cloned().collect();
    (first, rest)
}

/// "Halvard", "Halvard and Leila", "Halvard, Leila and 3 more": who is in a call, by first name
/// once there are two. `total` counts the ones nobody named.
pub(super) fn names_line(names: &[&str], total: usize) -> String {
    let short = |name: &str| name.split_whitespace().next().unwrap_or(name).to_owned();
    match names {
        [] if total == 1 => "1 person".to_owned(),
        [] => format!("{total} people"),
        [only] if total <= 1 => (*only).to_owned(),
        [one, two] if total <= 2 => format!("{} and {}", short(one), short(two)),
        [one] => format!("{} and {} more", short(one), total - 1),
        [one, two, ..] => format!("{}, {} and {} more", short(one), short(two), total.max(names.len()) - 2),
    }
}

/// One thing going on now, and what pressing it does.
#[derive(Debug, Clone, PartialEq)]
struct Live {
    id: String,
    icon: &'static str,
    title: String,
    /// Where it is, or what kind of thing, after the title.
    place: String,
    /// Who is in it, or when it is.
    line: String,
    faces: Vec<(Key, String, Option<PathBuf>)>,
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
                ("icons/volume-2.svg", "")
            } else if c.key.network == Network::Slack {
                ("icons/headphones.svg", "Huddle")
            } else {
                ("icons/phone.svg", "Call")
            };
            let names: Vec<&str> = inside.people.iter().map(|person| person.name.as_str()).collect();
            let place = [noun, c.space_title.as_str()].into_iter().filter(|part| !part.is_empty()).collect::<Vec<_>>().join(" · ");
            let action = match c.call {
                CallSupport::Native => LiveAction::Join(c.key.clone()),
                CallSupport::Handoff => LiveAction::Handoff(c.key.clone()),
                _ => LiveAction::Open(c.key.clone(), c.title.clone()),
            };
            Some(Live {
                id: c.key.id.clone(),
                icon,
                title: c.title.clone(),
                place,
                line: names_line(&names, inside.total as usize),
                faces: inside
                    .people
                    .iter()
                    .take(FACES)
                    .map(|person| (person.person.clone(), person.name.clone(), person.avatar.as_ref().and_then(|file| file.path.as_deref()).map(PathBuf::from)))
                    .collect(),
                action,
            })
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

// ---- Pieces the homes share ----------------------------------------------------------------

/// The scrolling page of a home: one centred column of sections, with nothing drawn around it.
pub(super) fn page(id: &'static str, column: Div) -> Div {
    // The scrollbar's room is on both sides, so the column is centred as the pane's head is.
    div()
        .size_full()
        .pl(px(gutter()))
        .child(scroll_page((id, 0usize), div().id(id).size_full().overflow_y_scroll().flex().flex_col().items_center().child(column)))
}

/// The column. Its rows' fill reaches [`PAD`] past the words, so on a phone the words stand at
/// the shared gutter.
pub(super) fn column() -> Div {
    let edge = if phone::active() { tokens::GUTTER - PAD } else { theme::PANE_PAD - gutter() };
    div().w_full().max_w(px(READABLE + 2. * edge)).px(px(edge)).pt(px(8.)).pb(px(32.)).flex().flex_col().gap(px(20.))
}

/// What stands level with the rows' words and has no fill of its own.
pub(super) fn level(content: Div) -> Div {
    content.px(px(PAD))
}

/// A named list of the column. Its rows follow as children.
pub(super) fn section(label: impl Into<SharedString>) -> Div {
    let label: SharedString = label.into();
    let head = spoken(gpui::Role::Heading, label.clone()).text_size(theme::sized(18.)).line_height(theme::sized(23.)).font_weight(theme::SEMIBOLD).text_color(theme::text());
    div().flex().flex_col().child(level(div()).pb(px(4.)).child(head.child(label)))
}

/// The page's one filter: words on the page, nothing drawn around or under them. It scrolls
/// sideways where they do not fit.
pub(super) fn tabs(id: &'static str) -> Stateful<Div> {
    let bar = div().id(id).flex_none().min_w_0().overflow_x_scroll().flex().items_center();
    // On a phone the space between two words is theirs to press, and the first word still starts
    // on the page's edge.
    if phone::active() { bar.mx(px(PAD - TAB_PAD)) } else { bar.mx(px(PAD)).gap(px(18.)) }
}

/// One word of [`tabs`]; the chosen one is `text`.
pub(super) fn tab(id: impl Into<SharedString>, label: &'static str, on: bool) -> Stateful<Div> {
    let phone = phone::active();
    div()
        .id(id.into())
        .role(gpui::Role::Tab)
        .aria_label(label)
        .aria_selected(on)
        .tab_index(0)
        .flex_none()
        .h(px(if phone { tokens::TOUCH } else { theme::CONTROL }))
        .when(phone, |tab| tab.px(px(TAB_PAD)))
        .flex()
        .items_center()
        .gap(px(5.))
        .rounded(px(theme::R_CHIP))
        .cursor_pointer()
        .type_ui()
        .font_weight(theme::SEMIBOLD)
        .text_color(if on { theme::text() } else { theme::text_faint() })
        .hover(|tab| tab.text_color(theme::text()))
        .focus_visible(|tab| tab.shadow(theme::focus_ring_inset()))
        .child(label)
}

/// One plain line where a list has nothing.
pub(super) fn nothing(words: &'static str) -> Div {
    level(div()).py(px(8.)).type_ui().text_color(theme::text_soft()).child(words)
}

/// A row of a home: 48 at least, its lead, one or two lines, and what stands at its end.
pub(super) fn row(id: impl Into<SharedString>, lead: impl IntoElement, words: Div, end: Option<Div>) -> Stateful<Div> {
    div()
        .id(id.into())
        .role(gpui::Role::Button)
        .tab_index(0)
        .w_full()
        .min_h(px(theme::row_height(theme::ROW_TWO)))
        .px(px(PAD))
        .py(px(4.))
        .rounded(px(theme::R_MODAL))
        .flex()
        .items_center()
        .gap(px(14.))
        .cursor_pointer()
        .map(|row| if phone::active() { row } else { row.hover(|style| style.bg(theme::hover())) })
        .active(|style| style.bg(theme::pressed()))
        .focus_visible(|style| style.shadow(theme::focus_ring_inset()))
        .child(lead)
        .child(words.flex_1().min_w_0().flex().flex_col().gap(px(1.)))
        .children(end.map(|end| end.flex_none()))
}

/// The time on the title's line and the badge on the second, as a conversation row has them. A
/// row of two lines with no badge passes an empty one, or its time would sit between the lines.
pub(super) fn end(time: String, badge: Option<Div>) -> Div {
    div()
        .flex()
        .flex_col()
        .items_end()
        .gap(px(1.))
        .child(div().h(theme::line(19.)).flex().items_center().type_micro().font_weight(theme::REGULAR).text_color(theme::text_faint()).child(time))
        .children(badge.map(|badge| div().h(theme::line(18.)).flex().items_center().child(badge)))
}

/// The lead of a row that is neither a person nor a place: the glyph alone, in the avatar's box.
pub(super) fn glyph_lead(icon: &'static str) -> Div {
    div().size(px(theme::row_avatar())).flex_none().flex().items_center().justify_center().child(glyph(icon, 16., theme::text_soft()))
}

/// Something to deal with that is not a conversation: what it is, and a chevron to where.
pub(super) fn notice(id: impl Into<SharedString>, icon: &'static str, words: String) -> Stateful<Div> {
    row(
        id,
        glyph_lead(icon),
        div().type_ui().text_color(theme::text()).child(words),
        Some(div().child(glyph("icons/chevron-right.svg", 14., theme::text_faint()))),
    )
}

/// The faces of a call's second line, over one another, each clear of the next by 2 of the page.
pub(super) fn faces(people: impl IntoIterator<Item = (Key, String, Option<PathBuf>)>) -> Option<Div> {
    let people: Vec<_> = people.into_iter().take(FACES).collect();
    (!people.is_empty()).then(|| {
        div().flex_none().flex().items_center().children(people.into_iter().enumerate().map(|(ix, (key, name, picture))| {
            div()
                .rounded_full()
                .p(px(2.))
                .bg(theme::canvas())
                .when(ix > 0, |face| face.ml(px(-8.)))
                .child(Avatar::new(&key, &name, FACE).image_at(picture).build())
        }))
    })
}

/// A call that is up. The green speaker is the whole of what says live; under the name, who is
/// in it, so the name has the row to itself however large the text.
pub(super) fn live(id: impl Into<SharedString>, icon: &'static str, title: String, place: String, faces: Option<Div>, line: String, action: impl IntoElement) -> Stateful<Div> {
    let lead = div()
        .size(px(theme::row_avatar()))
        .flex_none()
        .rounded(px((theme::row_avatar() * 0.25).round()))
        .bg(theme::raised())
        .flex()
        .items_center()
        .justify_center()
        .child(glyph(icon, 16., theme::positive()));
    let words = div().child(named(title, place)).child(
        div()
            .flex()
            .items_center()
            .gap(px(4.))
            .children(faces.map(|faces| faces.ml(px(-2.))))
            .child(div().min_w_0().truncate().type_small().text_color(theme::text_soft()).child(line)),
    );
    row(id, lead, words, Some(div().child(action)))
}

/// A title and, after it, where it is. The title keeps the room it needs; the place gives way.
pub(super) fn named(title: String, place: String) -> Div {
    div()
        .flex()
        .items_center()
        .gap(px(6.))
        .child(div().min_w_0().truncate().text_size(theme::sized(14.)).line_height(theme::sized(19.)).font_weight(theme::SEMIBOLD).text_color(theme::text()).child(title))
        .when(!place.is_empty(), |line| line.child(div().flex_1().min_w_0().truncate().type_small().text_color(theme::text_faint()).child(place)))
}

/// A button that is only a raised fill: what a page offers without asking for it.
pub(super) fn raised_button(id: impl Into<SharedString>, icon: Option<&'static str>, label: impl Into<SharedString>) -> Stateful<Div> {
    let label: SharedString = label.into();
    div()
        .id(id.into())
        .role(gpui::Role::Button)
        .aria_label(label.clone())
        .tab_index(0)
        .flex_none()
        .h(theme::sized(29.))
        .px(px(14.))
        .rounded(px(theme::R_FLOAT))
        .bg(theme::raised())
        .flex()
        .items_center()
        .justify_center()
        .gap(px(8.))
        .cursor_pointer()
        .type_ui()
        .font_weight(theme::SEMIBOLD)
        .text_color(theme::text())
        .map(|button| if phone::active() { button } else { button.hover(|style| style.bg(theme::over(theme::selected(), theme::raised()))) })
        .active(|style| style.bg(theme::over(theme::pressed(), theme::raised())))
        .focus_visible(|style| style.shadow(theme::focus_ring()))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .children(icon.map(|icon| glyph(icon, 16., theme::text())))
        .child(div().min_w_0().truncate().child(label))
}

/// Join, or Open where there is nothing to join. On a phone its face stands in a thumb's 44.
pub(super) fn live_button(id: impl Into<SharedString>, label: &'static str, of: &str) -> Stateful<Div> {
    let id: SharedString = id.into();
    let said = format!("{label} {of}");
    if !phone::active() {
        return raised_button(id, None, label).aria_label(said);
    }
    div()
        .id(id)
        .role(gpui::Role::Button)
        .aria_label(said)
        .flex_none()
        .h(px(tokens::TOUCH))
        .flex()
        .items_center()
        .group("home-join")
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .child(
            div()
                .h(theme::sized(29.))
                .min_w(px(tokens::TOUCH))
                .px(px(14.))
                .rounded(px(theme::R_FLOAT))
                .bg(theme::raised())
                .id("pill")
                .group_active("home-join", |style| style.bg(theme::pressed()))
                .flex()
                .items_center()
                .justify_center()
                .type_ui()
                .font_weight(theme::SEMIBOLD)
                .text_color(theme::text())
                .child(label),
        )
}

/// How a home draws one conversation.
pub(super) struct Shown {
    /// The list mixes networks: its mark leads the title.
    pub mark: bool,
    /// Every row is of one server or workspace, so a channel is its hash and not that place's icon.
    pub one_place: bool,
    /// Where it is, after the title.
    pub place: String,
    pub time: String,
}

/// The time of a row under its day: the clock where the day is already said, else which day.
fn time_under(day: Day, now: i64, at: i64) -> String {
    match day {
        Day::Today | Day::Yesterday => time::clock(at),
        _ => row_time(now, at),
    }
}

// ---- The window ----------------------------------------------------------------------------

impl Shell {
    /// The strip of a home: its mark, its name and the numbers after it, then what the caller adds.
    pub(super) fn home_strip(&self, lead: Option<AnyElement>, title: impl Into<SharedString>, facts: String, actions: Vec<AnyElement>, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let end_pad = chrome::end_pad(End::Conversation, 12.);
        drags_window(div())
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
            .children(lead)
            .child(div().flex_shrink_1().min_w_0().truncate().type_title().text_color(theme::text()).child(title.into()))
            .child(div().flex_1().min_w_0().truncate().type_small().text_color(theme::text_faint()).child(facts))
            .children(actions)
            .when(end_pad > 12., |bar| bar.child(div().flex_none().w(px(1.)).h(px(16.)).bg(theme::hairline())))
    }

    /// One conversation of a home, in the Inbox's own look: face, name and where it is, the
    /// newest line, when, and what is unread. One press opens it.
    pub(super) fn home_conversation(&self, prefix: &'static str, c: &Rc<Conversation>, shown: Shown, cx: &mut Context<Self>) -> Stateful<Div> {
        let Shown { mark, one_place, place, time } = shown;
        // Rows of one server would all wear its icon.
        let lead = if one_place && !c.kind.is_direct() {
            Avatar::channel(super::sidebar::kind_glyph(c.kind, c.private, c.call), theme::row_avatar()).build()
        } else {
            self.conversation_avatar(c, theme::row_avatar(), theme::canvas(), cx)
        };
        let tone = row_tone(c, false, false);
        let title = named(super::catch_up::shown_title(c), place);
        let title = if mark { div().flex().items_center().gap(px(6.)).child(chat::mark(c.key.network, 14., theme::text_soft())).child(title.flex_1().min_w_0()) } else { title };
        let line = self.catch_up_preview(c);
        let two_lines = !line.is_empty();
        let picked = c.clone();
        row(
            format!("{prefix}-{}-{}", c.key.account, c.key.id),
            lead,
            div().child(title).when(!line.is_empty(), |words| words.child(div().min_w_0().truncate().type_ui().text_color(tone.preview).child(line))),
            Some(end(time, row_badge(c).or_else(|| two_lines.then(div)))),
        )
        .aria_label(c.title.clone())
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(cx.listener(move |this, _, _, cx| this.pick_row(&picked, cx)))
    }

    /// The unified home for the network (or Space) on show: what is happening now, what needs me,
    /// and what else happened. The caller mounts it when no conversation is open.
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
        let online = if network == Network::Discord && space.is_none() { home.online } else { 0 };
        let facts = [(accounts.len(), 2, "account", "accounts"), (unread as usize, 1, "unread", "unread"), (mentions as usize, 1, "mention", "mentions"), (online, 1, "online", "online")]
            .into_iter()
            .filter(|(count, least, ..)| count >= least)
            .map(|(count, _, one, many)| format!("{count} {}", if count == 1 { one } else { many }))
            .collect::<Vec<_>>()
            .join(" · ");
        let mut actions = Vec::new();
        if unread > 0 || mentions > 0 {
            let space = space.clone();
            actions.push(
                button("nh-mark-read", ButtonKind::Ghost, "Mark all read")
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |this, _, _, cx| this.network_home_mark_read(network, space.clone(), cx)))
                    .into_any_element(),
            );
        }
        actions.push(
            icon_button("nh-new-message", "icons/square-pen.svg", false)
                .aria_label("New message")
                .tooltip(tip("New message", None))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(|this, _, window, cx| this.open_switcher("", window, cx)))
                .into_any_element(),
        );
        let lead = network_icon(network, 16.).into_any_element();
        let bar = self.home_strip(Some(lead), title, facts, actions, window, cx);

        let has_channels = timeline.iter().any(|c| !c.kind.is_direct());
        // A Channels filter carried over from a network that had channels reads as All here.
        let filter = match self.network_home_state.filter {
            TimelineFilter::Channels if !has_channels => TimelineFilter::All,
            other => other,
        };
        let mut choices = tabs("nh-filters");
        for candidate in [TimelineFilter::Personalized, TimelineFilter::All, TimelineFilter::Mentions, TimelineFilter::Unread, TimelineFilter::Channels, TimelineFilter::Directs] {
            if candidate == TimelineFilter::Channels && !has_channels {
                continue;
            }
            choices = choices.child(
                tab(format!("nh-filter-{}", candidate.word()), candidate.label(), candidate == filter)
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.network_home_state.filter = candidate;
                        cx.notify();
                    })),
            );
        }
        let mut column = column();
        for account in &accounts {
            column = column.children(self.network_home_trouble(account, cx));
        }
        column = column.child(choices);

        let (attention, rest) = split(filter, &timeline);
        self.network_home_log(network, filter, &timeline, &attention, &rest);
        // One server's name on every row says nothing.
        let many = rows.iter().map(|c| c.space_title.as_str()).filter(|title| !title.is_empty()).collect::<HashSet<_>>().len() > 1;
        let look = |c: &Conversation, time: String| match space {
            Some(_) => Shown { mark: false, one_place: true, place: c.group_title.clone(), time },
            None => Shown { mark: false, one_place: false, place: if many { c.space_title.clone() } else { String::new() }, time },
        };
        let mut said = false;
        if filter == TimelineFilter::Personalized {
            let live = self.network_home_happening(&rows, network, space.as_ref(), now);
            if !live.is_empty() {
                said = true;
                column = column.child(section("Happening now").children(live.into_iter().map(|item| self.network_home_live(item, cx))));
            }
            // Requests are the network's, not one server's.
            let requests: Vec<(&'static str, u32)> = if matches!(mode, Mode::Network(_)) { vec![("message", home.requests), ("friend", home.friend_requests)] } else { Vec::new() };
            let requests: Vec<_> = requests.into_iter().filter(|(_, count)| *count > 0).collect();
            if !attention.is_empty() || !requests.is_empty() {
                said = true;
                column = column.child(
                    section("Needs you")
                        .children(attention.iter().map(|c| self.home_conversation("nh-attn", c, look(c, row_time(now, c.updated)), cx)))
                        .children(requests.into_iter().map(|(kind, count)| {
                            let icon = if kind == "friend" { "icons/user-plus.svg" } else { "icons/mail.svg" };
                            notice(format!("nh-{kind}-requests"), icon, format!("{count} {kind} {}", if count == 1 { "request" } else { "requests" }))
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .on_click(cx.listener(move |this, _, window, cx| this.network_home_requests(kind == "friend", window, cx)))
                        })),
                );
            }
        }
        if rest.is_empty() && !said {
            column = column.child(nothing(if !timeline.is_empty() {
                "Nothing here right now."
            } else if accounts.iter().any(|account| account.link != Link::Connected) {
                "Messages will show up here once this network is connected."
            } else {
                "Nothing here yet. New messages will show up as they arrive."
            }));
        }
        for (day, members) in by_day(&rest, |at| Day::of(days_ago(now, at))) {
            column = column.child(section(day.label()).children(members.iter().map(|c| self.home_conversation("nh-row", c, look(c, time_under(day, now, c.updated)), cx))));
        }
        div().size_full().flex().flex_col().child(bar).child(div().flex_1().min_h_0().child(page("network-home", column)))
    }

    /// Says once per visit, and again when the timeline fills, what the home lists: for the lab
    /// and for a bug report.
    fn network_home_log(&self, network: Network, filter: TimelineFilter, timeline: &[Rc<Conversation>], attention: &[Rc<Conversation>], rest: &[Rc<Conversation>]) {
        let seen = Some((network, !timeline.is_empty()));
        if self.network_home_state.logged.replace(seen) == seen {
            return;
        }
        let shown = attention.iter().chain(rest);
        let listed = attention.len() + rest.len();
        let twice = listed - shown.clone().map(|c| &c.key).collect::<HashSet<_>>().len();
        let named = shown.filter(|c| !c.preview.is_empty() && chat::sender(c).is_some()).count();
        let (network, filter) = (network.word(), filter.word());
        tracing::info!("tinyclient: network home: {network} with {} in its timeline", timeline.len());
        tracing::info!("tinyclient: network home: {network} under {filter} shows {listed} of {} in its timeline", timeline.len());
        tracing::info!("tinyclient: network home: {network} under {filter} names who spoke on {named} of {listed} rows");
        tracing::info!("tinyclient: network home: {network} lists {} that need me and {} more, {twice} of them twice", attention.len(), rest.len());
    }

    /// An account that is not connected: why, and the one thing to do about it.
    fn network_home_trouble(&self, account: &AccountStatus, cx: &mut Context<Self>) -> Option<Div> {
        let words = account_trouble(account)?;
        let key = account.key.clone();
        let id = SharedString::from(format!("nh-trouble-{}", key.account));
        let action = match account.link {
            _ if !account.required.is_empty() => None,
            Link::Offline => Some(button(id, ButtonKind::Secondary, "Retry now").on_click(cx.listener(move |this, _, _, cx| this.retry_account(key.clone(), cx)))),
            Link::Expired => Some(button(id, ButtonKind::Secondary, "Sign in again").on_click(cx.listener(move |this, _, _, cx| this.sign_in_account(key.clone(), cx)))),
            _ => None,
        };
        Some(
            level(div())
                .pt(px(8.))
                .flex()
                .items_center()
                .gap(px(10.))
                .child(glyph("icons/triangle-alert.svg", 16., theme::warning()))
                .child(div().flex_1().min_w_0().whitespace_normal().type_ui().text_color(theme::text()).child(words))
                .children(action),
        )
    }

    /// Voice rooms the home read, calls in the tree, today's meetings, and Discord events that
    /// have started.
    fn network_home_happening(&self, rows: &[Rc<Conversation>], network: Network, space: Option<&Key>, now: i64) -> Vec<Live> {
        let home = &self.sidebar_state.home;
        let mut live = happening(rows);
        for event in home.upcoming.iter().filter(|event| network == Network::Teams && time::same_day(event.start, now)) {
            // Neither a join link nor a chat: nothing to press.
            if !event.join_url.starts_with("https://") && event.conversation.is_empty() {
                continue;
            }
            let link = event.join_url.starts_with("https://").then(|| event.join_url.clone());
            live.push(Live {
                id: event.id.clone(),
                icon: "icons/calendar.svg",
                title: event.title.clone(),
                place: String::new(),
                line: time::meeting_display(event, now),
                faces: Vec::new(),
                action: link.map_or_else(|| LiveAction::Open(Key { network, account: home.upcoming_account.clone(), id: event.conversation.clone() }, event.title.clone()), LiveAction::Link),
            });
        }
        let events = self.sidebar_state.space_events.iter().filter(|(key, _)| space.is_none_or(|space| *key == space)).flat_map(|(_, events)| events);
        for event in events.filter(|event| event.status == EventStatus::Active && event.key.network == network) {
            live.push(Live {
                id: event.key.id.clone(),
                icon: "icons/calendar.svg",
                title: event.name.clone(),
                place: "Event".to_owned(),
                line: if event.place.is_empty() { "Live now".to_owned() } else { event.place.clone() },
                faces: Vec::new(),
                action: event.conversation.clone().map_or_else(|| LiveAction::Space(event.space.clone()), |key| LiveAction::Open(key, event.name.clone())),
            });
        }
        live
    }

    /// Something on now: the button does its one thing, the row opens it where it has a page.
    fn network_home_live(&self, item: Live, cx: &mut Context<Self>) -> Stateful<Div> {
        let label = match &item.action {
            LiveAction::Join(_) | LiveAction::Handoff(_) | LiveAction::Link(_) => "Join",
            LiveAction::Open(..) | LiveAction::Space(_) => "Open",
        };
        let action = item.action.clone();
        let press = live_button(format!("nh-live-{}", item.id), label, &item.title).on_click(cx.listener(move |this, _, _, cx| {
            cx.stop_propagation();
            this.network_home_act(action.clone(), cx);
        }));
        let (title, opens) = (item.title.clone(), match item.action {
            LiveAction::Join(key) | LiveAction::Handoff(key) => LiveAction::Open(key, item.title.clone()),
            other => other,
        });
        live(format!("nh-live-row-{}", item.id), item.icon, item.title, item.place, faces(item.faces), item.line, press)
            .aria_label(title)
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |this, _, _, cx| this.network_home_act(opens.clone(), cx)))
    }

    fn network_home_act(&mut self, action: LiveAction, cx: &mut Context<Self>) {
        match action {
            LiveAction::Join(key) => self.call_start(key, cx),
            LiveAction::Handoff(key) => self.call_handoff(key, cx),
            LiveAction::Open(key, title) => self.select(key, &title, cx),
            LiveAction::Space(key) => self.go(Mode::Space(key), cx),
            LiveAction::Link(url) => cx.open_url(&url),
        }
    }

    /// Message requests are a list of the sidebar, which is brought back if it was put away;
    /// friend requests are Discord's part of People.
    fn network_home_requests(&mut self, friends: bool, window: &mut Window, cx: &mut Context<Self>) {
        if friends {
            self.go(Mode::People, cx);
            self.people_pending(cx);
        } else {
            self.drill(Drill::Requests, cx);
        }
        if !self.sidebar_docked(window) && !self.layout_state.floating {
            self.toggle_sidebar(window, cx);
        }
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
    fn a_conversation_that_needs_me_is_not_listed_again_with_the_rest() {
        let person = with(&row("p", ConversationKind::Direct, 9), |c| c.unread = 3);
        let quiet = row("q", ConversationKind::Channel, 8);
        let mention = with(&row("m", ConversationKind::Channel, 7), |c| c.mentions = 1);
        let muted = with(&row("x", ConversationKind::Channel, 6), |c| (c.unread, c.muted) = (3, true));
        let all = [person, quiet, mention, muted];
        let (first, rest) = split(TimelineFilter::Personalized, &all);
        assert_eq!((ids(&first), ids(&rest)), (vec!["m", "p"], vec!["q"]));
        // Any other filter is one list, newest first, of everything it names.
        let (first, rest) = split(TimelineFilter::All, &all);
        assert_eq!((ids(&first), ids(&rest)), (vec![], vec!["p", "q", "m", "x"]));
        assert_eq!(ids(&split(TimelineFilter::Mentions, &all).1), ["m"]);
    }

    #[test]
    fn who_is_in_a_call_reads_as_a_sentence() {
        assert_eq!(names_line(&["Halvard Eide"], 1), "Halvard Eide");
        assert_eq!(names_line(&["Halvard Eide", "Leila Haddad"], 2), "Halvard and Leila");
        assert_eq!(names_line(&["Halvard Eide", "Leila Haddad", "Wren"], 3), "Halvard, Leila and 1 more");
        // The network names only some of them.
        assert_eq!(names_line(&["Yusuf Demirci"], 2), "Yusuf and 1 more");
        assert_eq!(names_line(&["Halvard Eide", "Leila Haddad"], 9), "Halvard, Leila and 7 more");
        assert_eq!((names_line(&[], 1), names_line(&[], 4)), ("1 person".to_owned(), "4 people".to_owned()));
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
        assert_eq!((live[0].place.as_str(), live[0].line.as_str()), ("Huddle", "2 people"));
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
