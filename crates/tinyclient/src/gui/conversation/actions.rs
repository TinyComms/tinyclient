//! Acting on a message: the toolbar over the row under the pointer, the context menu, the
//! reaction picker and the delete dialog, and the requests they send. Nothing changes on screen
//! until chatd says so, except a reaction, which chatd itself shows at once.

use super::emoji::{self, Picker, PickerEvent};
use super::icons::{icon, Icon};
use super::rows::Item;
use super::{Pane, PaneEvent};
use crate::client::ask;
use crate::gui::components::place::{max_height, placed, Layer, Place};
use crate::gui::components::{
    accessible_modal as modal, button, fade_in, menu, menu_info_row, menu_item, menu_item_danger, menu_item_more, menu_item_more_detail, menu_label,
    menu_person_row, menu_separator, menu_step, modal_body, modal_buttons, popover, tip, Avatar, ButtonKind,
};
use crate::gui::theme::{self, Type};
use crate::gui::time;
use gpui::{
    anchored, canvas, deferred, div, point, prelude::*, px, AnyElement, Bounds, ClipboardItem, Context, Div, ElementId, Entity,
    KeyDownEvent, MouseButton, MouseDownEvent, Pixels, Point, SharedString, Stateful, Subscription, Window,
};
use protocol::{
    AppCommand, Capabilities, CommandKind, ConversationKind, ConversationRights, ErrorCode, Message, MessageKind, Network,
    ReactionRules, Request, Response, SendState,
};
use std::rc::Rc;

/// Pending confirmation sheet for spending Telegram Stars on a paid reaction (#517).
#[derive(Clone)]
pub(super) struct PaidReactConfirm {
    pub conversation: protocol::Key,
    pub message_id: String,
    pub count: u32,
    pub anonymous: bool,
    pub already_mine: bool,
    pub balance: Option<i64>,
    pub loading_balance: bool,
    pub sending: bool,
}

/// How far the toolbar rises above its row, and how wide the strip it can occupy is.
/// High enough that the row's time, at the right of its first line, can still be read and rested on.
const TOOLBAR_RISE: f32 = 24.;
const TOOLBAR_REACH: f32 = 320.;
/// How long a phone's press must hold still before the message's actions come up. Long enough
/// that a scroll never reads as one, short enough that the actions feel like an answer.
pub(super) const LONG_PRESS: std::time::Duration = std::time::Duration::from_millis(450);

/// The names one reaction's `who` spells, for a tooltip and a sheet row: me first as "You",
/// then up to three more resolved ("Someone" where a name is not known yet), then how many
/// are left out of `total` (the reaction's count, which may be larger than the people named).
/// `mine` says I reacted even where `who` does not list me. `None` for a reaction the network
/// kept to a count, which names nobody.
pub(super) fn reactor_words(
    who: &[String],
    total: u32,
    mine: bool,
    me: &str,
    mut name: impl FnMut(&str) -> String,
) -> Option<String> {
    let is_me = |id: &str| !me.is_empty() && id == me;
    let others: Vec<String> = who
        .iter()
        .filter(|id| !is_me(id))
        .map(|id| match name(id) {
            one if one.is_empty() => "Someone".to_owned(),
            one => one,
        })
        .collect();
    let mut names: Vec<String> = Vec::with_capacity(others.len() + 1);
    if mine || who.iter().any(|id| is_me(id)) {
        names.push("You".to_owned());
    }
    names.extend(others);
    if names.is_empty() {
        return None;
    }
    let shown = names.len().min(3);
    let left = (total as usize).max(names.len()) - shown;
    let head = &names[..shown];
    let people = match (left, head) {
        (0, [one]) => one.clone(),
        (0, [first, second]) => format!("{first} and {second}"),
        (0, [first, second, third]) => format!("{first}, {second} and {third}"),
        (1, _) => format!("{} and 1 other", head.join(", ")),
        (left, _) => format!("{} and {left} others", head.join(", ")),
    };
    Some(format!("{people} reacted"))
}

/// A people list fetched for one reaction no longer fits the message: it has gone up or down
/// since, or the reaction is gone. A list the network cut short (`more`) cannot be told apart.
pub(super) fn reactors_stale(message: &Message, emoji: &str, burst: bool, shown: usize, more: bool) -> bool {
    let Some(reaction) = message.reactions.iter().find(|one| one.file.as_ref().map_or(one.emoji.as_str(), |file| file.id.as_str()) == emoji) else {
        return true;
    };
    let total = if burst { reaction.burst } else { reaction.count } as usize;
    total == 0 || (!more && total != shown)
}

const TOOLBAR_H: f32 = 30.;

/// Top of the toolbar within its row. Negative sits above the row. When that rise would
/// leave the viewport, the bar starts at the viewport's top edge, inside the row.
pub(super) fn toolbar_offset(row_top: f32, viewport_top: f32) -> f32 {
    if row_top - TOOLBAR_RISE >= viewport_top {
        -TOOLBAR_RISE
    } else {
        (viewport_top - row_top).max(0.)
    }
}

fn toolbar_box(row: Bounds<Pixels>, viewport: Bounds<Pixels>) -> Bounds<Pixels> {
    let offset = toolbar_offset(f32::from(row.top()), f32::from(viewport.top()));
    let top = row.top() + px(offset);
    let bottom = if offset < 0. {
        row.top() + px(TOOLBAR_H - TOOLBAR_RISE + 8.)
    } else {
        top + px(TOOLBAR_H)
    };
    Bounds::from_corners(
        point(row.right() - px(TOOLBAR_REACH), top),
        point(row.right(), bottom),
    )
}

/// Hover ownership is geometric: the toolbar occludes the pane's hitbox, but
/// crossing onto its buttons must keep the current hover owner.
fn pointed_row(position: Point<Pixels>, viewport: Bounds<Pixels>, seen: &[(usize, Bounds<Pixels>)], held: Option<usize>) -> Option<usize> {
    if !viewport.contains(&position) { return None; }
    let toolbar = held.and_then(|held| seen.iter().find(|(ix, bounds)|
        *ix == held && toolbar_box(*bounds, viewport).contains(&position)));
    toolbar.or_else(|| seen.iter().find(|(_, bounds)| bounds.contains(&position))).map(|(ix, _)| *ix)
}

/// The context menu of a message, where the pointer was.
pub struct Menu {
    popup: crate::gui::menu_popup::Popup,
    pub message: Rc<Message>,
    pub at: Point<Pixels>,
    focus_before: Option<gpui::FocusHandle>,
    /// Which actionable row the keyboard has selected.
    pub cursor: usize,
    /// The reaction whose reactors the menu lists, by its place on the message and whether it is a super reaction.
    /// `None` for the message's own menu.
    pub reactor: Option<(usize, bool)>,
    /// The submenu open beside this menu, if any.
    pub sub: Option<Submenu>,
    /// Which row of the open submenu the keyboard has selected.
    pub sub_cursor: usize,
    /// When the reminder on this message is due, once chatd has said there is one.
    pub reminder: Option<i64>,
}

/// What opens beside a message menu: who saw it, when to be reminded, or the Discord apps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Submenu {
    SeenBy,
    Remind,
    Apps,
}

impl Menu {
    fn new(message: Rc<Message>, at: Point<Pixels>, focus_before: Option<gpui::FocusHandle>, reactor: Option<(usize, bool)>) -> Menu {
        Menu { popup: Default::default(), message, at, focus_before, cursor: 0, reactor, sub: None, sub_cursor: 0, reminder: None }
    }
}

/// When a reminder fires, as the submenu offers it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemindIn {
    Minutes20,
    Hour1,
    Hours3,
    Tomorrow,
    Cancel,
}

impl RemindIn {
    pub(in crate::gui) const CHOICES: [RemindIn; 4] = [RemindIn::Minutes20, RemindIn::Hour1, RemindIn::Hours3, RemindIn::Tomorrow];

    pub(in crate::gui) fn label(self) -> &'static str {
        match self {
            RemindIn::Minutes20 => "In 20 minutes",
            RemindIn::Hour1 => "In 1 hour",
            RemindIn::Hours3 => "In 3 hours",
            RemindIn::Tomorrow => "Tomorrow at 9:00",
            RemindIn::Cancel => "Cancel reminder",
        }
    }

    /// The unix second this fires at, `now` being the current one. `None` to cancel (or when
    /// tomorrow morning cannot be worked out).
    pub(in crate::gui) fn at(self, now: i64) -> Option<i64> {
        match self {
            RemindIn::Minutes20 => Some(now.saturating_add(20 * 60)),
            RemindIn::Hour1 => Some(now.saturating_add(3600)),
            RemindIn::Hours3 => Some(now.saturating_add(3 * 3600)),
            RemindIn::Tomorrow => crate::gui::composer::schedule::presets(now).into_iter().find(|moment| moment.label.starts_with("Tomorrow")).map(|moment| moment.at),
            RemindIn::Cancel => None,
        }
    }
}

/// The rows of the Remind me submenu: the four moments, then Cancel where one is already set.
fn remind_rows(reminder: Option<i64>) -> Vec<RemindIn> {
    let mut rows = RemindIn::CHOICES.to_vec();
    if reminder.is_some() {
        rows.push(RemindIn::Cancel);
    }
    rows
}

/// The forward / copy-to picker, open for one message.
pub struct Forwarding {
    pub message: Rc<Message>,
    /// True when the account supports native `Request::Forward`; false for "Copy to…" fallback.
    pub native: bool,
    /// Same-account candidate conversations from chatd's switcher list (`Request::Find`).
    pub candidates: Vec<protocol::Conversation>,
    /// Chosen target conversations, capped at [`protocol::FORWARD_LIMIT`].
    pub selected: Vec<protocol::Key>,
    /// Optional note sent along with the forwarded message.
    pub note: String,
}

/// The announcement Follow picker: choose a channel where this account has Manage Webhooks,
/// then explicitly confirm before creating a webhook in the target server.
pub struct Following {
    pub source: protocol::Key,
    pub source_title: String,
    /// `(space_name, channel)` candidates where `rights.manage_webhooks` is true.
    pub candidates: Vec<(String, protocol::Conversation)>,
    pub selected: Option<protocol::Key>,
    pub loading: bool,
}

/// The reaction picker, open for a message.
pub struct Picking {
    pub message: String,
    pub at: Point<Pixels>,
    pub picker: Entity<Picker>,
    /// When true, the chosen emoji is sent as a Discord Nitro super / burst reaction.
    pub burst: bool,
    _listening: Subscription,
}

/// What may be done to a message, decided apart from any drawing.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Can {
    /// It is on the network: the toolbar shows and it can be acted on.
    pub act: bool,
    /// Reactions may be added to this message (`Capabilities::reactions`).
    pub react: bool,
    pub reply: bool,
    pub thread: bool,
    pub edit: bool,
    /// Either delete-for-everyone, delete-for-me, or discarding an unsent message is offered.
    pub delete: bool,
    /// Pin or unpin this message (`Capabilities::pins` and `ConversationRights::pin`).
    pub pin: bool,
    /// Publish (crosspost) an announcement-channel message to following servers.
    pub publish: bool,
    /// Suppress link previews / embeds on a message (own message or moderator on Discord).
    pub suppress_embeds: bool,
    /// Forward this message natively (`Capabilities::forward`).
    pub forward: bool,
    /// May delete this message for everyone (own message or moderator with `rights.delete_others`).
    pub delete_everyone: bool,
    /// May delete this message on this user's side only (Telegram DM/group, Signal, Google Messages).
    pub delete_me: bool,
    /// Google Messages / Slack Later: message can be starred or saved for later.
    pub star: bool,
    /// Slack Later: message can have a reminder set on it.
    pub remind: bool,
    /// Never left: deleting it is local, and it can be sent again.
    pub unsent: bool,
    /// May report this message to the server's moderators (Tiny `abuse_reports`, other people's messages).
    pub report: bool,
    /// Moderator may remove reactions from this message (`rights.delete_others` and non-empty reactions).
    pub clear_reactions: bool,
    /// May translate this message inline on demand (`Capabilities::translate`, non-E2EE, non-empty text).
    pub translate: bool,
    /// My own sent message where the network says who read it (`Capabilities::read_by`).
    pub seen_by: bool,
    /// The sender protected it (`Message::protected`): no copy, save, share or forward.
    pub protected: bool,
}

/// The reaction's people are asked of the network: the account can list them, and the message
/// names none of them or (Telegram's few recent reactors) fewer than reacted.
pub(super) fn reactors_asked(reaction: &protocol::Reaction, burst: bool, can_reactors: bool) -> bool {
    can_reactors && (burst || (reaction.who.len() as u32) < reaction.count.max(1))
}

/// What a message menu says about who has seen my message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum SeenView {
    /// One muted line in the menu, no row: "Seen 4:12 PM", "Not seen yet", "Checking…".
    Line(String),
    /// A row that opens the list of people, with `detail` ("3", "Checking…") on its right.
    List { label: &'static str, detail: String },
}

/// Telegram and Teams: what the menu says once chatd's answer is in (`None`: not yet).
/// A private chat has one other person, so a line says it; a group opens a list.
/// An answer that is a refusal (the other side keeps their read status private) is the line.
pub(super) fn seen_view(direct: bool, answer: Option<&Result<Vec<protocol::ReadBy>, String>>, now: i64) -> SeenView {
    match answer {
        None if direct => SeenView::Line("Checking…".to_owned()),
        None => SeenView::List { label: "Seen by", detail: "Checking…".to_owned() },
        Some(Err(why)) => SeenView::Line(why.clone()),
        Some(Ok(readers)) if readers.is_empty() => SeenView::Line("Not seen yet".to_owned()),
        Some(Ok(readers)) if direct => match readers[0].at {
            0 => SeenView::Line("Seen".to_owned()),
            at => SeenView::Line(format!("Seen {}", crate::gui::time::stamp(now, at))),
        },
        Some(Ok(readers)) => SeenView::List { label: "Seen by", detail: readers.len().to_string() },
    }
}

/// How far one person's copy of my Signal message got, best first. Failed is last.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Stage {
    Read,
    Viewed,
    Delivered,
    Sent,
    Failed,
}

impl Stage {
    fn label(self) -> &'static str {
        match self {
            Stage::Read => "Read",
            Stage::Viewed => "Viewed",
            Stage::Delivered => "Delivered",
            Stage::Sent => "Sent",
            Stage::Failed => "Failed",
        }
    }
}

/// One recipient's stage, and when they got there (0 where it is not known).
fn stage_of(delivery: &protocol::Delivery) -> (Stage, i64) {
    if !delivery.failed.is_empty() {
        (Stage::Failed, 0)
    } else if let Some(at) = delivery.viewed {
        (Stage::Viewed, at)
    } else if let Some(at) = delivery.read {
        (Stage::Read, at)
    } else if let Some(at) = delivery.delivered {
        (Stage::Delivered, at)
    } else {
        (Stage::Sent, 0)
    }
}

/// The recipients grouped Read, Viewed, Delivered, Sent, Failed (each in the order they came).
fn delivery_rows(deliveries: &[protocol::Delivery]) -> Vec<(Stage, &protocol::Delivery, i64)> {
    let mut rows: Vec<_> = deliveries.iter().map(|delivery| { let (stage, at) = stage_of(delivery); (stage, delivery, at) }).collect();
    rows.sort_by_key(|(stage, ..)| *stage);
    rows
}

/// Signal reports who got my message with the message itself, so no question is sent. A private
/// chat says its one recipient's stage as a line; a group opens a list. `None` where the message
/// carries no receipts and no note.
pub(super) fn delivery_view(direct: bool, message: &Message, now: i64) -> Option<SeenView> {
    if !message.outgoing {
        return None;
    }
    let Some(first) = message.deliveries.first() else {
        return (!message.receipt_note.is_empty()).then(|| SeenView::Line(message.receipt_note.clone()));
    };
    if direct {
        let (stage, at) = stage_of(first);
        let line = match stage {
            Stage::Failed => format!("Failed: {}", first.failed),
            Stage::Sent => "Sent".to_owned(),
            _ if at > 0 => format!("{} {}", stage.label(), crate::gui::time::stamp(now, at)),
            _ => stage.label().to_owned(),
        };
        return Some(SeenView::Line(line));
    }
    let read = message.deliveries.iter().filter(|delivery| matches!(stage_of(delivery).0, Stage::Read | Stage::Viewed)).count();
    Some(SeenView::List { label: "Delivery status", detail: format!("{read} of {}", message.deliveries.len()) })
}

/// One person in the Seen by or Delivery status list.
pub(super) struct SeenRow {
    pub key: protocol::Key,
    pub name: String,
    /// When they saw it, or what went wrong. May be empty.
    pub detail: String,
    pub avatar: Option<protocol::MediaFile>,
    /// The heading the row sits under ("Read", "Delivered"); empty for a list with none.
    pub group: &'static str,
}

fn now_secs() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |since| since.as_secs() as i64)
}

/// What the menu and the toolbar call this message's thread.
pub fn thread_label(message: &Message) -> &'static str {
    if message.thread.is_some() { "Open thread" } else { "Reply in thread" }
}

/// A message a first reply can hang off. A reply already shown in the channel belongs to its
/// parent's thread, which this row does not name.
fn thread_root(message: &Message) -> bool {
    message.state == SendState::Sent
        && message.reply_to.is_none()
        && !message.deleted
        && matches!(message.kind, MessageKind::Normal | MessageKind::Unsupported { .. })
}

/// Whether this message can start a thread that does not exist yet, driven by account
/// capabilities (`Capabilities::threads` and `Capabilities::direct_threads`).
pub(super) fn starts_thread(message: &Message, caps: &Capabilities, kind: ConversationKind) -> bool {
    if !caps.threads
        || !thread_root(message)
        || matches!(kind, ConversationKind::Thread | ConversationKind::Voice | ConversationKind::Forum)
    {
        return false;
    }
    caps.direct_threads || matches!(kind, ConversationKind::Channel | ConversationKind::Announcement)
}

/// Whether `message` is still within `caps.edit_window` at unix second `now`.
/// Telegram's 48-hour edit window does not apply to Saved Messages or own channel posts.
fn within_edit_window(
    message: &Message,
    network: Network,
    kind: ConversationKind,
    special: protocol::Special,
    caps: &Capabilities,
    now: i64,
) -> bool {
    if network == Network::Telegram
        && (special == protocol::Special::Saved
            || matches!(kind, ConversationKind::Channel | ConversationKind::Announcement))
    {
        return true;
    }
    caps.edit_window == 0
        || now <= 0
        || message.sent <= 0
        || now.saturating_sub(message.sent) <= caps.edit_window as i64
}

/// `in_thread`: the row is in the thread pane, where a thread cannot be opened again.
/// `now`: current unix seconds, for checking `Capabilities::edit_window` (0 skips the window check).
pub fn can(
    message: &Message,
    caps: &Capabilities,
    rights: ConversationRights,
    kind: ConversationKind,
    in_thread: bool,
    now: i64,
) -> Can {
    can_with_network(message, Network::Tiny, caps, rights, kind, in_thread, now)
}

/// Like [`can`], taking the network into account for delete-for-me scope while deriving
/// default capabilities for `network`.
pub fn can_with_rights(
    message: &Message,
    network: Network,
    kind: ConversationKind,
    in_thread: bool,
    rights: ConversationRights,
) -> Can {
    can_with_network(message, network, &network_caps(network), rights, kind, in_thread, 0)
}

/// What a network's account is taken to do where chatd has not said (tests, and callers with no
/// open conversation).
pub fn network_caps(network: Network) -> Capabilities {
    Capabilities {
        reply: !matches!(network, Network::Slack | Network::Mattermost),
        edit: network != Network::Messages,
        delete: network != Network::Messages,
        delete_for_me: matches!(network, Network::Signal | Network::Messages | Network::Telegram),
        threads: matches!(network, Network::Discord | Network::Slack | Network::Teams | Network::Tiny | Network::Mattermost),
        direct_threads: matches!(network, Network::Slack | Network::Mattermost),
        pins: network != Network::Messages,
        forward: network != Network::Messages,
        reactions: true,
        announcement_follow: network == Network::Discord,
        ..Capabilities::default()
    }
}

/// Same as [`can_with_rights`], with the conversation's topic (used to tell RCS from SMS on
/// Google Messages) and the account's `edit_window` in seconds (0 = no limit).
pub fn can_in(
    message: &Message,
    network: Network,
    kind: ConversationKind,
    in_thread: bool,
    topic: &str,
    edit_window: u32,
    now: i64,
) -> Can {
    let caps = Capabilities {
        reply: !matches!(network, Network::Slack | Network::Mattermost),
        edit: true,
        edit_window,
        delete: network != Network::Messages,
        delete_for_me: matches!(network, Network::Signal | Network::Messages | Network::Telegram),
        threads: matches!(network, Network::Discord | Network::Slack | Network::Teams | Network::Tiny | Network::Mattermost),
        direct_threads: matches!(network, Network::Slack | Network::Mattermost),
        pins: network != Network::Messages,
        forward: network != Network::Messages,
        reactions: true,
        announcement_follow: network == Network::Discord,
        ..Capabilities::default()
    };
    can_with_network_topic(message, network, &caps, ConversationRights::default(), kind, in_thread, topic, now)
}

/// Full capability + network + rights check used by the conversation pane.
pub fn can_with_network(
    message: &Message,
    network: Network,
    caps: &Capabilities,
    rights: ConversationRights,
    kind: ConversationKind,
    in_thread: bool,
    now: i64,
) -> Can {
    can_with_network_topic(message, network, caps, rights, kind, in_thread, "", now)
}

/// Full capability + network + rights + topic check used by the conversation pane.
pub fn can_with_network_topic(
    message: &Message,
    network: Network,
    caps: &Capabilities,
    rights: ConversationRights,
    kind: ConversationKind,
    in_thread: bool,
    topic: &str,
    now: i64,
) -> Can {
    can_with_network_context(message, network, caps, rights, kind, protocol::Special::None, in_thread, topic, now)
}

/// Menu, keyboard shortcut and Save must agree, including when the edit window has elapsed.
pub(in crate::gui) fn message_edit_allowed(
    message: &Message,
    network: Network,
    caps: &Capabilities,
    kind: ConversationKind,
    special: protocol::Special,
    topic: &str,
    now: i64,
) -> bool {
    message.state == SendState::Sent
        && !message.deleted
        && !message.saved_history
        && !(network == Network::Slack && message.id.starts_with("scheduled:"))
        && match message.can_edit {
            Some(allowed) => allowed,
            None => message.outgoing
                && message.kind == MessageKind::Normal
                && caps.edit
                && (network != Network::Messages || topic.starts_with("RCS message"))
                && within_edit_window(message, network, kind, special, caps, now),
        }
}

/// Full capability + network + rights + topic + special-role check used by the conversation pane.
pub fn can_with_network_context(
    message: &Message,
    network: Network,
    caps: &Capabilities,
    rights: ConversationRights,
    kind: ConversationKind,
    special: protocol::Special,
    in_thread: bool,
    topic: &str,
    now: i64,
) -> Can {
    let sent = message.state == SendState::Sent;
    let said = matches!(message.kind, MessageKind::Normal | MessageKind::Unsupported { .. }) && !message.deleted;
    let act = sent && said;
    let own = message.outgoing && message.kind == MessageKind::Normal && !message.deleted;
    let messages_rcs = network != Network::Messages || topic.starts_with("RCS message");
    let edit = message_edit_allowed(message, network, caps, kind, special, topic, now);
    let delete_everyone = !message.deleted
        && sent
        && match message.can_delete {
            Some(allowed) => allowed,
            // My own message of a kind this app cannot draw (Unsupported) can still be removed.
            None => caps.delete && said && (message.outgoing || rights.delete_others),
        };
    // A channel's post is one copy for everyone, so there is none of my own to remove.
    let delete_me = act && caps.delete_for_me && !matches!(kind, ConversationKind::Channel | ConversationKind::Announcement);
    let unsent = !sent && message.outgoing;
    let delete = delete_everyone || delete_me || (!message.deleted && unsent && own);
    let publish = act
        && kind == ConversationKind::Announcement
        && caps.announcement_follow
        && !message.published
        && (own || rights.delete_others);
    Can {
        act,
        react: act && caps.reactions,
        // A Messages text chat (SMS/MMS) cannot carry a quote, so Reply is not offered there.
        reply: act && caps.reply && messages_rcs,
        thread: !in_thread && ((sent && message.thread.is_some()) || starts_thread(message, caps, kind)),
        edit,
        delete,
        pin: act && caps.pins && rights.pin,
        publish,
        suppress_embeds: act && network == Network::Discord && caps.suppress_embeds && (own || rights.delete_others),
        forward: act && caps.forward && !message.protected,
        delete_everyone,
        delete_me,
        star: act && (network == Network::Messages || caps.save_messages),
        // chatd keeps a reminder itself where the network has none, so every network has it.
        remind: act,
        unsent,
        report: act && !message.outgoing && caps.abuse_reports,
        clear_reactions: act && network == Network::Discord && caps.reactions && rights.delete_others && !message.reactions.is_empty(),
        translate: act && caps.translate && network != Network::Signal && !message.text.trim().is_empty(),
        // Telegram counts readers in private chats and small groups, never in a channel.
        seen_by: act && caps.read_by && message.outgoing && !matches!(kind, ConversationKind::Channel | ConversationKind::Announcement),
        protected: message.protected,
    }
}

fn tool(id: impl Into<ElementId>, child: impl IntoElement) -> Stateful<Div> {
    div()
        .id(id)
        .w(px(26.))
        .h(px(24.))
        .flex_none()
        .rounded(px(theme::R_CONTROL))
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .hover(|style| style.bg(theme::selected()))
        .active(|style| style.bg(theme::pressed()))
        // A press here is not a press on the row under it.
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .child(child)
}

/// How many quick reactions a phone's action sheet shows in a window `width` wide: 44 pt discs
/// 8 apart inside 16 pt gutters, one kept for the picker when more may be added; one to six.
fn sheet_quick(width: f32, adds: bool) -> usize {
    let discs = ((width - 32. + 8.) / 52.).floor().max(0.) as usize;
    discs.saturating_sub(usize::from(adds)).clamp(1, 6)
}

/// A landscape window still keeps reactions and actions within thumb reach.
fn sheet_width(width: f32, left: f32, right: f32) -> f32 {
    (width - left - right).clamp(0., 480.)
}

fn glyph_of(emoji: &str) -> Div {
    div().text_size(px(15.)).line_height(px(20.)).child(SharedString::from(emoji::display(emoji)))
}

/// When the reminder on the message `id` is due, if it has one.
fn reminder_due(reminders: &[protocol::MessageReminder], id: &str) -> Option<i64> {
    reminders.iter().find(|reminder| reminder.message_id == id).map(|reminder| reminder.due)
}

/// One row of a message menu that a click or a key can run. The order is [`menu_acts`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MenuAct {
    Retry,
    Copy,
    /// An unsent message, removed here without asking.
    Drop,
    /// One of the quick reactions in the strip. A click or a number key; Up and Down skip the strip.
    Quick(usize),
    Reply,
    Thread,
    React,
    Edit,
    /// Pin or unpin a message when `can.pin` is true.
    Pin,
    /// Who read my message: opens the Seen by (or Signal Delivery status) submenu. A private
    /// chat's answer is a line in the menu, not a row.
    SeenBy,
    /// Publish (crosspost) an announcement-channel message to following servers.
    Publish,
    /// Remove the link previews of a message (`can.suppress_embeds`).
    SuppressEmbeds,
    /// Forward natively (`can.forward`) or "Copy to…" fallback (`can.act && !can.forward`).
    Forward,
    Link,
    Open,
    /// A file attachment that is already on disk.
    SaveAs,
    /// Save an animated GIF attachment to the account's saved GIFs (`Capabilities::save_gif`).
    SaveGif,
    /// Favourite a Discord GIF by its page address.
    FavouriteGif,
    /// This message becomes the first unread one.
    Unread,
    /// Enter multi-message selection mode with this message ticked.
    Select,
    /// Star or unstar a message (Google Messages) / Save for later (Slack, Teams).
    Star,
    /// Opens the Remind me submenu.
    Remind,
    /// One choice in the Remind me submenu.
    RemindWith(RemindIn),
    /// Opens the Discord Apps submenu.
    Apps,
    /// Report another person's message to the network's moderators.
    Report,
    /// Moderator: remove all reactions from a message.
    ClearReactions,
    /// Translate this message inline, or hide its translation.
    Translate,
    /// A sent message: ask, unless the click held Shift.
    Delete,
    /// The messages loaded in this chat, one request. Not the live Premium bar.
    TranslateChat,
}

/// Maximum number of messages that can be selected at once (matches Telegram's 100-message cap).
pub const MULTI_SELECT_CAP: usize = 100;

/// Multi-message selection mode state for a conversation pane.
#[derive(Debug, Default, Clone)]
pub struct MultiSelect {
    pub active: bool,
    pub ids: std::collections::HashSet<String>,
    pub anchor: Option<String>,
    /// True when the bulk-delete confirmation dialog is open.
    pub confirm_delete: bool,
}

impl MultiSelect {
    pub fn enter(&mut self, id: &str) {
        self.active = true;
        self.ids.clear();
        self.ids.insert(id.to_owned());
        self.anchor = Some(id.to_owned());
        self.confirm_delete = false;
    }

    pub fn clear(&mut self) {
        self.active = false;
        self.ids.clear();
        self.anchor = None;
        self.confirm_delete = false;
    }

    pub fn count(&self) -> usize {
        self.ids.len()
    }

    pub fn contains(&self, id: &str) -> bool {
        self.ids.contains(id)
    }

    /// Toggles one message id, respecting [`MULTI_SELECT_CAP`]. Returns true if selected after toggle.
    pub fn toggle(&mut self, id: &str) -> bool {
        self.active = true;
        if self.ids.remove(id) {
            self.anchor = Some(id.to_owned());
            false
        } else if self.ids.len() < MULTI_SELECT_CAP {
            self.ids.insert(id.to_owned());
            self.anchor = Some(id.to_owned());
            true
        } else {
            false
        }
    }

    /// Selects the inclusive range between `anchor` and `to_id` in `ordered_ids`, capped at [`MULTI_SELECT_CAP`].
    pub fn toggle_range(&mut self, ordered_ids: &[&str], to_id: &str) {
        self.active = true;
        let Some(anchor) = self.anchor.as_deref() else {
            self.toggle(to_id);
            return;
        };
        let Some(a) = ordered_ids.iter().position(|id| *id == anchor) else {
            self.toggle(to_id);
            return;
        };
        let Some(b) = ordered_ids.iter().position(|id| *id == to_id) else {
            return;
        };
        let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
        for id in &ordered_ids[lo..=hi] {
            if self.ids.len() >= MULTI_SELECT_CAP {
                break;
            }
            self.ids.insert((*id).to_owned());
        }
        self.anchor = Some(to_id.to_owned());
    }
}

/// Formats selected messages in chronological order with sender and time for clipboard copy.
pub fn format_selected_messages(messages: &[&Message]) -> String {
    let mut ordered: Vec<&Message> = messages.to_vec();
    ordered.sort_by_key(|m| m.rank());
    ordered
        .into_iter()
        .map(|m| {
            let body = if m.text.is_empty() { "[Attachment]" } else { m.text.as_str() };
            format!("[{}] {}: {}", time::clock(m.sent), m.shown_sender(), body)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Returns the selected messages that may be deleted in bulk, along with their [`protocol::DeleteScope`].
/// Bulk delete is intentionally omitted on Discord to avoid enforcement triggers.
pub fn deletable_selected<'a>(
    messages: &[&'a Message],
    network: Network,
    caps: &Capabilities,
    kind: ConversationKind,
    in_thread: bool,
    rights: protocol::ConversationRights,
) -> Vec<(&'a Message, protocol::DeleteScope)> {
    if network == Network::Discord {
        return Vec::new();
    }
    let mut ordered: Vec<&'a Message> = messages.to_vec();
    ordered.sort_by_key(|m| m.rank());
    ordered
        .into_iter()
        .filter_map(|m| {
            let allowed = can_with_network(m, network, caps, rights, kind, in_thread, 0);
            if allowed.delete_everyone {
                Some((m, protocol::DeleteScope::Everyone))
            } else if allowed.delete_me {
                Some((m, protocol::DeleteScope::Me))
            } else {
                None
            }
        })
        .collect()
}

/// A Telegram secret chat: `e` and digits. `Who` does not parse that prefix.
fn secret_id(id: &str) -> bool {
    id.strip_prefix('e').is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|byte| byte.is_ascii_digit()))
}

/// What a message menu's keyboard walks, in the order it is drawn: five groups, each apart
/// from the next. The quick reactions are a strip beside this order (a click, or a number key),
/// not rows in it. An unsent message ignores the rest.
/// `seen_by`: the Seen by (or Delivery status) row opens a submenu; `apps`: so does Apps.
fn menu_acts(
    can: Can,
    failed: bool,
    adds: bool,
    has_text: bool,
    has_link: bool,
    can_open_link: bool,
    can_save: bool,
    can_save_gif: bool,
    favourite_gif: bool,
    translate_chat: bool,
    seen_by: bool,
    apps: bool,
) -> Vec<MenuAct> {
    if can.unsent {
        let mut acts = Vec::new();
        if failed {
            acts.push(MenuAct::Retry);
        }
        acts.push(MenuAct::Copy);
        acts.push(MenuAct::Drop);
        return acts;
    }
    let mut acts = Vec::new();
    // Respond.
    if can.reply {
        acts.push(MenuAct::Reply);
    }
    if can.thread {
        acts.push(MenuAct::Thread);
    }
    if can.react && adds {
        acts.push(MenuAct::React);
    }
    if can.act && !can.protected {
        acts.push(MenuAct::Forward);
    }
    // Message.
    if can.edit {
        acts.push(MenuAct::Edit);
    }
    if can.pin {
        acts.push(MenuAct::Pin);
    }
    if can.publish {
        acts.push(MenuAct::Publish);
    }
    if can.suppress_embeds {
        acts.push(MenuAct::SuppressEmbeds);
    }
    if can.star {
        acts.push(MenuAct::Star);
    }
    if can.remind {
        acts.push(MenuAct::Remind);
    }
    // Copy and media.
    if has_text && !can.protected {
        acts.push(MenuAct::Copy);
    }
    if has_link {
        acts.push(MenuAct::Link);
        if can_open_link {
            acts.push(MenuAct::Open);
        }
    }
    if can_save {
        acts.push(MenuAct::SaveAs);
    }
    if can_save_gif {
        acts.push(MenuAct::SaveGif);
    }
    if favourite_gif {
        acts.push(MenuAct::FavouriteGif);
    }
    if can.translate {
        acts.push(MenuAct::Translate);
    }
    if translate_chat {
        acts.push(MenuAct::TranslateChat);
    }
    // Status and tools.
    if seen_by {
        acts.push(MenuAct::SeenBy);
    }
    if can.act {
        acts.push(MenuAct::Unread);
        acts.push(MenuAct::Select);
    }
    if apps {
        acts.push(MenuAct::Apps);
    }
    // Moderation and danger: always last.
    if can.report {
        acts.push(MenuAct::Report);
    }
    if can.clear_reactions {
        acts.push(MenuAct::ClearReactions);
    }
    if can.delete {
        acts.push(MenuAct::Delete);
    }
    acts
}

/// Lays out a menu's groups with one rule between each pair, leaving out any group with nothing in it.
fn join_sections<T>(sections: Vec<Vec<T>>, rule: impl Fn() -> T) -> Vec<T> {
    let mut rows = Vec::new();
    for group in sections.into_iter().filter(|group| !group.is_empty()) {
        if !rows.is_empty() {
            rows.push(rule());
        }
        rows.extend(group);
    }
    rows
}

/// The words of a Star row: Slack and Teams save a message, Google Messages stars it.
/// (Not "Later": what is saved here is not listed in Slack's own Later or To-dos.)
fn star_words(network: Network, starred: bool) -> &'static str {
    match (matches!(network, Network::Slack | Network::Teams), starred) {
        (true, true) => "Remove from Saved",
        (true, false) => "Save message",
        (false, true) => "Unstar message",
        (false, false) => "Star message",
    }
}

impl Pane {
    fn network_label(&self) -> &'static str {
        self.open.as_ref().map_or("", |open| open.key.network.label())
    }

    /// The open conversation's rights with what its moderator and pin flags add: what menus and
    /// bulk actions both go by.
    pub(super) fn effective_rights(&self) -> ConversationRights {
        let Some(open) = self.open.as_ref() else {
            return ConversationRights::default();
        };
        let mut rights = open.rights;
        if open.moderate {
            rights.delete_others = true;
        }
        if open.can_pin {
            rights.pin = true;
        }
        rights
    }

    pub(super) fn can(&self, message: &Message) -> Can {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);
        match self.open.as_ref() {
            Some(open) => {
                let mut allowed = can_with_network_context(
                    message,
                    open.key.network,
                    &open.can,
                    self.effective_rights(),
                    open.kind,
                    open.special,
                    self.is_thread(),
                    &open.topic,
                    now,
                );
                if open.encrypted {
                    allowed.translate = false;
                }
                allowed
            }
            None => can_with_network(
                message,
                Network::Tiny,
                &Capabilities::default(),
                ConversationRights::default(),
                ConversationKind::Thread,
                self.is_thread(),
                now,
            ),
        }
    }

    // Reactions.

    /// What the open conversation takes as reactions, when chatd said.
    pub(super) fn rules(&self) -> Option<&ReactionRules> {
        self.open.as_ref().and_then(|open| open.reactions.as_ref())
    }

    /// Something may be added to this message: the add affordances are drawn.
    pub(super) fn adds(&self, message: &Message) -> bool {
        self.rules().is_none_or(|rules| rules.adds(&message.reactions))
    }

    /// Why this reaction cannot be added to this message, or `None` when it can (or nothing is
    /// known to say otherwise). Taking mine back is always allowed.
    pub(super) fn refusal(&self, message: &Message, emoji: &str) -> Option<String> {
        self.refusal_kind(message, emoji, false)
    }

    /// Like [`Self::refusal`], also checking super / burst reaction permission when `burst` is true.
    pub(super) fn refusal_kind(&self, message: &Message, emoji: &str, burst: bool) -> Option<String> {
        // A custom emoji is named by an id or `:name:`, which are plain text; a Unicode one never is.
        let custom = emoji.is_ascii() || message.reactions.iter().any(|have| have.emoji == emoji && have.file.is_some());
        self.rules()?.check_kind(&message.reactions, emoji, custom, burst).err()
    }

    /// Asks what the open conversation takes as reactions; chatd keeps the answer five minutes.
    /// When it lands an open picker is narrowed to it.
    pub(super) fn ask_reactions(&mut self, cx: &mut Context<Self>) {
        let Some(conversation) = self.key().cloned() else {
            return;
        };
        let request = Request::Reactions { conversation: conversation.clone() };
        cx.spawn(async move |this, cx| {
            let answer = cx.background_executor().spawn(async move { ask(&request) }).await;
            let rules = match answer {
                Ok(Response::Reactions { rules, .. }) => Some(rules),
                _ => None,
            };
            let _ = this.update(cx, |this, cx| {
                let Some(open) = this.open.as_mut().filter(|open| open.key == conversation) else {
                    return;
                };
                open.reactions = rules.clone();
                let space = this.space(cx);
                if let Some(picking) = &this.picker {
                    picking.picker.update(cx, |picker, cx| picker.set_rules(rules, space, cx));
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// The open conversation's Space, where its custom emoji come from.
    fn space(&self, cx: &Context<Self>) -> Option<protocol::Key> {
        let shell = self.shell.upgrade()?;
        let shell = shell.read(cx);
        let open = shell.snapshot.as_ref()?.open.as_ref()?;
        Some(protocol::Key::new(&open.key.account(), open.space.clone()?))
    }

    // The pointer.

    /// Notes which message the pointer is over. Drawn again only when that changes. On a phone
    /// there is no resting pointer: a finger's movement never shows the toolbar, a long press does.
    pub(super) fn point_at(&mut self, position: Point<Pixels>, cx: &mut Context<Self>) {
        if crate::gui::phone::active() {
            return;
        }
        // A menu or the picker belongs to a message: the toolbar stays with it.
        if self.menu.is_some()
            || self.picker.is_some()
            || self.confirm.is_some()
            || self.forward.is_some()
            || self.follow.is_some()
            || self.action_confirm.is_some()
            || self.open_select.is_some()
            || self.interaction_modal.is_some()
            || self.link_ask.is_some()
            || self.viewer.is_some()
            || self.text_viewer.is_some()
        {
            return;
        }
        #[cfg(feature = "gui-shot")]
        if self.script.holds_hover() {
            return;
        }
        let over = {
            let seen = self.seen.borrow();
            let held = self.hover.as_ref().and_then(|id| seen.iter().find(|(ix, _)| self.items.get(*ix).and_then(Item::message).is_some_and(|m| m.id == *id))).map(|(ix, _)| *ix);
            pointed_row(position, self.list.viewport_bounds(), &seen, held)
                .and_then(|ix| self.items.get(ix)).and_then(Item::message)
                .filter(|m| self.can(m).act).map(|m| m.id.clone())
        };
        if over != self.hover {
            self.hover = over;
            cx.notify();
        }
    }

    // The toolbar.

    /// A menu, picker, dialog, viewer or a window-level layer is up: no toolbar shows.
    pub(super) fn overlay_up(&self, cx: &Context<Self>) -> bool {
        let own = self.menu.is_some()
            || self.picker.is_some()
            || self.confirm.is_some()
            || self.forward.is_some()
            || self.follow.is_some()
            || self.action_confirm.is_some()
            || self.open_select.is_some()
            || self.interaction_modal.is_some()
            || self.link_ask.is_some()
            || self.viewer.is_some()
            || self.text_viewer.is_some();
        own || self.shell.upgrade().is_some_and(|shell| {
            let shell = shell.read(cx);
            shell.layout_state.menu.is_some() || shell.layout_state.floating || shell.sidebar_state.switcher.is_some() || shell.pane_card_open(cx)
        })
    }

    /// The message whose menu, picker or delete dialog is open: its row keeps `selected`.
    pub(super) fn owns_overlay(&self, id: &str) -> bool {
        self.menu.as_ref().is_some_and(|menu| menu.message.id == id)
            || self.picker.as_ref().is_some_and(|picking| picking.message == id)
            || self.confirm.as_ref().is_some_and(|message| message.id == id)
            || self.action_confirm.as_ref().is_some_and(|pending| pending.message_id == id)
            || self.open_select.as_ref().is_some_and(|open| open.message_id == id)
    }

    /// A phone's press on a message went down: the actions come up if it holds still for
    /// [`LONG_PRESS`]. Any other press clears the ones showing, so a tap elsewhere dismisses them.
    pub(super) fn press_message(&mut self, id: &str, at: Point<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        self.hover = None;
        let id = id.to_owned();
        let task = cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(LONG_PRESS).await;
            let _ = this.update_in(cx, |this, window, cx| this.hold_message(&id, at, window, cx));
        });
        self.press = Some((task, (f32::from(at.x), f32::from(at.y))));
    }

    /// A press on a message held: its actions come up as a sheet, as the desktop's right-click
    /// menu does, for one that can be acted on or that did not go.
    pub(super) fn hold_message(&mut self, id: &str, at: Point<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        self.hover = None;
        let Some(message) = self.find(id) else {
            return;
        };
        let can = self.can(&message);
        if can.act || can.unsent {
            self.open_menu(message, at, window, cx);
        }
    }

    /// The pointer moved during a press. Past the slop it was a scroll, so nothing will show.
    pub(super) fn drag_message(&mut self, at: Point<Pixels>) {
        let to = (f32::from(at.x), f32::from(at.y));
        if self.press.as_ref().is_some_and(|(_, from)| !crate::gui::phone::tokens::within_slop(*from, to)) {
            self.press = None;
        }
    }

    /// The finger lifted before the press became a long one.
    pub(super) fn release_message(&mut self) {
        self.press = None;
    }

    /// Back on a phone, over the messages: the picture viewer, the delete question, the
    /// message's sheet or the reaction picker closes before the conversation does. False when
    /// none of them was up.
    pub(in crate::gui) fn phone_back(&mut self, cx: &mut Context<Self>) -> bool {
        if self.text_viewer.is_some() {
            self.close_text_viewer(cx);
        } else if self.viewer.is_some() {
            self.close_viewer(cx);
        } else if self.confirm.is_some() {
            self.confirm = None;
            cx.notify();
        } else if self.follow.is_some() {
            self.follow = None;
        } else if self.interaction_modal.is_some() {
            self.interaction_modal = None;
            cx.notify();
        } else if self.action_confirm.is_some() {
            self.action_confirm = None;
            cx.notify();
        } else if self.open_select.is_some() {
            self.open_select = None;
            cx.notify();
        } else if self.link_ask.is_some() {
            self.close_link_ask(cx);
        } else if self.multi_select.confirm_delete {
            self.multi_select.confirm_delete = false;
            cx.notify();
        } else if self.multi_select.active {
            self.multi_select.clear();
            cx.notify();
        } else if self.menu.is_some() || self.picker.is_some() {
            self.close_menu(cx);
            self.close_picker(cx);
        } else {
            return false;
        }
        true
    }

    /// Where this row's toolbar sits. Above the row when the rise stays in the viewport,
    /// and at the viewport's top edge inside the row when it would not.
    fn toolbar_rise(&self, message: &Message) -> f32 {
        let seen = self.seen.borrow();
        let row = seen.iter().find(|(ix, _)| {
            self.items
                .get(*ix)
                .and_then(Item::message)
                .is_some_and(|row| row.id == message.id)
        });
        match row {
            Some((_, bounds)) => toolbar_offset(
                f32::from(bounds.top()),
                f32::from(self.list.viewport_bounds().top()),
            ),
            None => -TOOLBAR_RISE,
        }
    }

    /// The toolbar of the row under the pointer: one instance, straddling the row's top edge.
    pub(super) fn toolbar(&self, message: &Rc<Message>, cx: &mut Context<Self>) -> Option<AnyElement> {
        // Not while text is being selected: it would sit under the drag. Never over a menu or
        // under a scrim (polish/01 §2): the row that owns a menu is lit instead.
        // A phone has no toolbar: its actions are the long-press sheet.
        if crate::gui::phone::active() || self.hover.as_deref() != Some(message.id.as_str()) || self.dragging || self.overlay_up(cx) {
            return None;
        }
        let can = self.can(message);
        if !can.act {
            return None;
        }
        // On a touch screen a tooltip has no pointer to rest under: it is dropped there.
        let phone = crate::gui::phone::active();
        let mut bar = div()
            .absolute()
            .top(px(self.toolbar_rise(message)))
            .right(px(16.))
            .h(px(30.))
            .p(px(2.))
            .rounded(px(theme::R_CARD))
            .bg(theme::overlay())
            .border_1()
            .border_color(theme::hairline())
            .shadow(theme::shadow_tooltip())
            .flex()
            .items_center()
            .occlude();
        // Only reactions the conversation takes, and none at all where it takes none.
        let quick = if can.react { emoji::quick(self.rules(), &message.reactions, 3) } else { Vec::new() };
        for (slot, quick) in quick.iter().enumerate() {
            let (id, react) = (message.id.clone(), quick.clone());
            let tip_words = format!("React with {}", emoji::display(&react));
            bar = bar.child(
                tool(("quick", slot), glyph_of(quick))
                    .when(!phone, |t| t.tooltip(tip(tip_words, None)))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.react_toggle(&id, &react, cx);
                    })),
            );
        }
        let adds = can.react && self.adds(message);
        if !quick.is_empty() {
            bar = bar.child(div().w(px(1.)).h(px(16.)).mx(px(3.)).bg(theme::hairline()));
        }
        if adds {
            let id = message.id.clone();
            bar = bar.child(
                tool("add", icon(Icon::SmilePlus, 16., theme::text_soft()))
                    .when(!phone, |t| t.tooltip(tip("Add reaction", None)))
                    .on_click(cx.listener(move |this, event: &gpui::ClickEvent, window, cx| {
                        this.open_picker(&id, event.position(), window, cx);
                    })),
            );
        }
        if can.reply {
            let reply = message.clone();
            bar = bar.child(
                tool("reply", icon(Icon::Reply, 16., theme::text_soft()))
                    .when(!phone, |t| t.tooltip(tip("Reply", None)))
                    .on_click(cx.listener(move |this, _, window, cx| this.reply(&reply, window, cx))),
            );
        }
        if can.thread {
            let root = message.clone();
            bar = bar.child(
                tool("thread", icon(Icon::Thread, 16., theme::text_soft()))
                    .when(!phone, |t| t.tooltip(tip(thread_label(message), None)))
                    .on_click(cx.listener(move |_, _, _, cx| cx.emit(PaneEvent::OpenThread(root.clone())))),
            );
        }
        if can.edit {
            let edit = message.clone();
            bar = bar.child(
                tool("edit", icon(Icon::Pencil, 16., theme::text_soft()))
                    .when(!phone, |t| t.tooltip(tip("Edit", None)))
                    .on_click(cx.listener(move |this, _, window, cx| this.edit(&edit, window, cx))),
            );
        }
        let more = message.clone();
        bar = bar.child(
            tool("more", icon(Icon::More, 16., theme::text_soft()))
                .when(!phone, |t| t.tooltip(tip("More", None)))
                .on_click(cx.listener(move |this, event: &gpui::ClickEvent, window, cx| {
                    this.open_menu(more.clone(), event.position(), window, cx);
                })),
        );
        Some(bar.into_any_element())
    }

    // Requests.

    pub(super) fn say(&self, words: String, cx: &mut Context<Self>) {
        let _ = self.shell.update(cx, |shell, cx| shell.toast(Some(("icons/circle-alert.svg", theme::danger())), words, cx));
    }

    /// Sends a request that changes a message and says so if the network refuses. What it
    /// changed arrives as a `Messages` change, like anything else.
    fn act(&mut self, request: Request, refused: &'static str, cx: &mut Context<Self>) {
        self.act_then(request, refused, |_, _| {}, cx);
    }

    /// The same, doing `then` after a refusal.
    fn act_then(&mut self, request: Request, refused: &'static str, then: impl FnOnce(&mut Pane, &mut Context<Pane>) + 'static, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let answer = cx.background_executor().spawn(async move { ask(&request) }).await;
            let why = match answer {
                Ok(Response::Error { code: ErrorCode::Unsupported, .. }) => Some(format!("{refused}: not supported on this network yet.")),
                Ok(Response::Error { detail, .. }) => Some(format!("{refused}: {detail}")),
                Ok(_) => None,
                Err(err) => Some(format!("{refused}: {}", crate::client::trouble_words("send", &err))),
            };
            if let Some(why) = why {
                let _ = this.update(cx, |this, cx| {
                    this.say(why, cx);
                    then(this, cx);
                });
            }
        })
        .detach();
    }

    /// Adds my reaction, or takes it back. One the conversation's rules refuse says why and
    /// is never sent. chatd shows it at once and takes it back if the network refuses, and
    /// then the rules are asked again: they may be what changed.
    pub(super) fn react(&mut self, message_id: &str, emoji: &str, on: bool, cx: &mut Context<Self>) {
        self.react_with(message_id, emoji, on, false, cx);
    }

    /// Sends a reaction, optionally with `big` (`burst: true` on Telegram for the full animation).
    pub(super) fn react_with(&mut self, message_id: &str, emoji: &str, on: bool, big: bool, cx: &mut Context<Self>) {
        let burst = big && on && self.open.as_ref().is_some_and(|open| open.can.burst_reactions);
        self.react_kind(message_id, emoji, on, burst, cx);
    }

    pub(super) fn react_kind(&mut self, message_id: &str, emoji: &str, on: bool, burst: bool, cx: &mut Context<Self>) {
        let Some(conversation) = self.key().cloned() else {
            return;
        };
        // Guard: paid Star reactions must never fire through the ordinary React path.
        if conversation.network == Network::Telegram && protocol::bare_emoji(emoji) == "⭐" {
            self.say("Paid Star reactions must be confirmed before spending Stars.".to_owned(), cx);
            return;
        }
        if on {
            if let Some(why) = self.find(message_id).and_then(|message| self.refusal_kind(&message, emoji, burst)) {
                self.say(format!("Couldn't react: {why}"), cx);
                return;
            }
            // A custom one's id is no glyph to offer again.
            if !emoji.is_ascii() || emoji.starts_with(':') {
                emoji::used(emoji);
            }
        }
        let request = Request::React { conversation, message_id: message_id.to_owned(), emoji: emoji.to_owned(), on, burst };
        self.act_then(request, "Couldn't react", |this, cx| this.ask_reactions(cx), cx);
        cx.notify();
    }

    /// Opens the paid Star reaction confirmation dialog and fetches the current Stars balance.
    pub(super) fn open_paid_react(&mut self, message_id: &str, already_mine: bool, cx: &mut Context<Self>) {
        let Some(conversation) = self.key().cloned() else {
            return;
        };
        let account = conversation.account();
        self.paid_react = Some(PaidReactConfirm {
            conversation,
            message_id: message_id.to_owned(),
            count: 1,
            anonymous: false,
            already_mine,
            balance: None,
            loading_balance: true,
            sending: false,
        });
        cx.notify();
        cx.spawn(async move |this, cx| {
            let answer = cx.background_executor().spawn(async move { ask(&Request::StarsBalance { account }) }).await;
            let _ = this.update(cx, |this, cx| {
                if let Some(dialog) = &mut this.paid_react {
                    dialog.loading_balance = false;
                    if let Ok(Response::StarsBalance { balance, .. }) = answer {
                        dialog.balance = Some(balance);
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Submits a confirmed paid Star reaction (`messages.sendPaidReaction`).
    fn confirm_paid_react(&mut self, cx: &mut Context<Self>) {
        let Some(dialog) = self.paid_react.as_mut() else {
            return;
        };
        if dialog.sending {
            return;
        }
        dialog.sending = true;
        let request = Request::SendPaidReaction {
            conversation: dialog.conversation.clone(),
            message_id: dialog.message_id.clone(),
            count: dialog.count,
            anonymous: dialog.anonymous,
        };
        cx.notify();
        cx.spawn(async move |this, cx| {
            let answer = cx.background_executor().spawn(async move { ask(&request) }).await;
            let _ = this.update(cx, |this, cx| {
                this.paid_react = None;
                match answer {
                    Ok(Response::Ok) => {}
                    Ok(Response::Error { detail, .. }) => this.say(format!("Couldn't send Star reaction: {detail}"), cx),
                    Ok(_) => {}
                    Err(err) => this.say(format!("Couldn't send Star reaction: {}", crate::client::trouble_words("send", &err)), cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Toggles public/anonymous privacy for our existing paid Star reaction on this message.
    fn toggle_paid_react_privacy(&mut self, cx: &mut Context<Self>) {
        let Some(dialog) = self.paid_react.as_ref() else {
            return;
        };
        let request = Request::TogglePaidReactionPrivacy {
            conversation: dialog.conversation.clone(),
            message_id: dialog.message_id.clone(),
            anonymous: dialog.anonymous,
        };
        let label = if dialog.anonymous { "Your Star reaction is now anonymous." } else { "Your Star reaction is now shown on the leaderboard." };
        self.paid_react = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let answer = cx.background_executor().spawn(async move { ask(&request) }).await;
            let _ = this.update(cx, |this, cx| {
                match answer {
                    Ok(Response::Ok) => this.say(label.to_owned(), cx),
                    Ok(Response::Error { detail, .. }) => this.say(format!("Couldn't update Star privacy: {detail}"), cx),
                    Ok(_) => {}
                    Err(err) => this.say(format!("Couldn't update Star privacy: {}", crate::client::trouble_words("send", &err)), cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// A reaction chosen where the message may already carry it: mine toggles off.
    fn react_toggle(&mut self, message_id: &str, emoji: &str, cx: &mut Context<Self>) {
        self.react_toggle_kind(message_id, emoji, false, cx);
    }

    fn react_toggle_kind(&mut self, message_id: &str, emoji: &str, burst: bool, cx: &mut Context<Self>) {
        let same = |have: &protocol::Reaction| {
            have.emoji == emoji || have.file.as_ref().is_some_and(|file| file.id == emoji) || protocol::bare_emoji(&have.emoji) == protocol::bare_emoji(emoji)
        };
        let mine = self.find(message_id).is_some_and(|message| {
            message.reactions.iter().any(|have| (if burst { have.mine_burst } else { have.mine }) && same(have))
        });
        self.react_kind(message_id, emoji, !mine, burst, cx);
    }

    /// Replying and editing happen in the composer, which is the composer's owner's: this
    /// hands it the message and the caret.
    pub(super) fn reply(&mut self, message: &Rc<Message>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(key) = self.key().cloned() else {
            return;
        };
        let message = message.clone();
        let _ = self.shell.update(cx, |shell, cx| shell.composer_reply(&key, &message, window, cx));
    }

    pub(super) fn edit(&mut self, message: &Rc<Message>, window: &mut Window, cx: &mut Context<Self>) {
        if message.saved_history { return; }
        let Some(key) = self.key().cloned() else {
            return;
        };
        let message = message.clone();
        let _ = self.shell.update(cx, |shell, cx| shell.composer_edit(&key, &message, window, cx));
    }

    /// Deletes a message. `at_once` is a Shift-click, which does not ask. A message that
    /// never left is only ever here, so removing it asks nothing either.
    pub(super) fn delete(&mut self, message: &Rc<Message>, at_once: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(conversation) = self.key().cloned() else {
            return;
        };
        if message.state != SendState::Sent {
            let client_id = message.client_id.clone().unwrap_or_else(|| message.id.clone());
            let _ = self.shell.update(cx, |shell, cx| shell.discard_send(conversation, client_id, cx));
            return;
        }
        let allowed = self.can(message);
        if !at_once || (allowed.delete_everyone && allowed.delete_me) {
            self.confirm = Some(message.clone());
            window.focus(&self.focus, cx);
            cx.notify();
            return;
        }
        let scope = if allowed.delete_everyone {
            protocol::DeleteScope::Everyone
        } else {
            protocol::DeleteScope::Me
        };
        self.delete_scoped(message, scope, cx);
    }

    pub(super) fn delete_scoped(&mut self, message: &Rc<Message>, scope: protocol::DeleteScope, cx: &mut Context<Self>) {
        let Some(conversation) = self.key().cloned() else {
            return;
        };
        self.confirm = None;
        self.act(Request::Delete { conversation, message_id: message.id.clone(), scope }, "Couldn't delete", cx);
        cx.notify();
    }

    fn copy_text(&mut self, message: &Message, cx: &mut Context<Self>) {
        let selected = self.selection.as_ref().is_some_and(|selection| selection.message == message.id);
        let text = selected.then(|| self.selected_text()).flatten().or_else(|| self.message_text(&message.id));
        if let Some(text) = text {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        }
    }

    // The menu.

    /// Asks chatd whether the menu's message has a reminder, so the menu can offer to cancel it.
    fn ask_reminder(&mut self, message: &Rc<Message>, cx: &mut Context<Self>) {
        let Some(conversation) = self.key().cloned() else {
            return;
        };
        let id = message.id.clone();
        cx.spawn(async move |this, cx| {
            let request = Request::Reminders { conversation };
            let answer = cx.background_executor().spawn(async move { ask(&request) }).await;
            let Ok(Response::Reminders { reminders, .. }) = answer else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                if let Some(menu) = this.menu.as_mut().filter(|menu| menu.message.id == id) {
                    menu.reminder = reminder_due(&reminders, &id);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Sets, moves or (with `None`) cancels the reminder on a message, and says what happened:
    /// nothing else on screen shows it.
    fn remind(&mut self, message: &Message, remind_at: Option<i64>, cx: &mut Context<Self>) {
        let Some(conversation) = self.key().cloned() else {
            return;
        };
        let request = Request::Remind { conversation, message_id: message.id.clone(), remind_at };
        cx.spawn(async move |this, cx| {
            let answer = cx.background_executor().spawn(async move { ask(&request) }).await;
            let _ = this.update(cx, |this, cx| match answer {
                Ok(Response::Ok) => {
                    let words = match remind_at {
                        Some(due) => format!("Reminder set for {}.", crate::gui::time::tooltip(due)),
                        None => "Reminder cancelled.".to_owned(),
                    };
                    let _ = this.shell.update(cx, |shell, cx| shell.toast(None, words, cx));
                }
                Ok(Response::Error { detail, .. }) => this.say(detail, cx),
                Ok(_) => {}
                Err(err) => this.say(crate::client::trouble_words("set the reminder", &err), cx),
            });
        })
        .detach();
    }

    pub(super) fn open_menu(&mut self, message: Rc<Message>, at: Point<Pixels>,
        window: &mut Window, cx: &mut Context<Self>) {
        self.close_picker(cx);
        self.revisions = None;
        self.hover = Some(message.id.clone());
        self.sub_anchor.set(None);
        self.sub_menu.set(None);
        self.menu = Some(Menu::new(message.clone(), at, window.focused(cx), None));
        self.ask_reminder(&message, cx);
        self.ask_read_by(&message, cx);
        if let Some(key) = self.key().filter(|key| key.network == Network::Discord).cloned() {
            let _ = self.shell.update(cx, |shell, cx| shell.ask_app_commands(key, CommandKind::Message, cx));
        }
        window.focus(&self.focus, cx);
        cx.notify();
    }

    /// The people behind one reaction, where the pointer was. When the message payload did not
    /// carry names and the account supports `Capabilities::reactors`, fetches them on demand and
    /// caches them for the session.
    pub(super) fn open_reactors(&mut self, message: Rc<Message>, reaction: usize, burst: bool, at: Point<Pixels>,
        window: &mut Window, cx: &mut Context<Self>) {
        self.close_picker(cx);
        self.revisions = None;
        self.hover = Some(message.id.clone());
        let can_reactors = self.open.as_ref().is_some_and(|open| open.can.reactors);
        let needs_fetch = message.reactions.get(reaction).and_then(|r| {
            if reactors_asked(r, burst, can_reactors) {
                let emoji = r.file.as_ref().map_or_else(|| r.emoji.clone(), |file| file.id.clone());
                Some((message.id.clone(), emoji))
            } else {
                None
            }
        });
        if let Some((msg_id, emoji)) = needs_fetch {
            self.fetch_reactors((msg_id, emoji, burst), 100, None, cx);
        }
        self.sub_anchor.set(None);
        self.sub_menu.set(None);
        self.menu = Some(Menu::new(message, at, window.focused(cx), Some((reaction, burst))));
        window.focus(&self.focus, cx);
        cx.notify();
    }

    /// Asks the network who read my message, so the menu can say so as it opens. Signal's
    /// answer is on the message itself and is never asked. The last answer stays up while the
    /// fresh one is on its way, and a refusal is kept as the words the menu shows.
    fn ask_read_by(&mut self, message: &Message, cx: &mut Context<Self>) {
        let Some(open) = self.open.as_ref() else {
            return;
        };
        let signal = message.outgoing && (!message.deliveries.is_empty() || !message.receipt_note.is_empty());
        if signal || !self.can(message).seen_by {
            return;
        }
        let cache_key = (open.key.clone(), message.id.clone());
        if !self.read_by_loading.insert(cache_key.clone()) {
            return;
        }
        let request = Request::ReadBy { conversation: cache_key.0.clone(), message_id: cache_key.1.clone() };
        cx.spawn(async move |this, cx| {
            let answer = cx.background_executor().spawn(async move { ask(&request) }).await;
            let _ = this.update(cx, |this, cx| {
                this.read_by_loading.remove(&cache_key);
                let result = match answer {
                    Ok(Response::ReadBy { readers }) => Ok(readers),
                    Ok(Response::Error { detail, .. }) => Err(detail),
                    Ok(_) => return,
                    Err(err) => Err(crate::client::trouble_words("read who saw this", &err)),
                };
                this.fetched_read_by.insert(cache_key, result);
                cx.notify();
            });
        })
        .detach();
    }

    /// Asks the network for the people behind one reaction, `after` the last one already held
    /// when this is the next page. The answer is cached for the session by `(message, emoji, burst)`.
    pub(super) fn fetch_reactors(&mut self, cache_key: (String, String, bool), limit: u32, after: Option<String>, cx: &mut Context<Self>) {
        let held = self.fetched_reactors.contains_key(&cache_key);
        if (held && after.is_none()) || self.reactors_loading.as_ref() == Some(&cache_key) {
            return;
        }
        let Some(conversation) = self.key().cloned() else {
            return;
        };
        self.reactors_loading = Some(cache_key.clone());
        let request = Request::Reactors {
            conversation: conversation.clone(),
            message_id: cache_key.0.clone(),
            emoji: cache_key.1.clone(),
            burst: cache_key.2,
            after: after.clone(),
            limit,
        };
        cx.spawn(async move |this, cx| {
            let answer = cx.background_executor().spawn(async move { ask(&request) }).await;
            let _ = this.update(cx, |this, cx| {
                if this.reactors_loading.as_ref() == Some(&cache_key) {
                    this.reactors_loading = None;
                }
                if this.key() == Some(&conversation) {
                    match answer {
                        Ok(Response::Reactors { reactors, more, .. }) => {
                            let entry = this.fetched_reactors.entry(cache_key).or_insert_with(|| (Vec::new(), false));
                            if after.is_none() {
                                entry.0.clear();
                            }
                            entry.0.extend(reactors);
                            entry.1 = more;
                        }
                        Ok(Response::Error { detail, .. }) if after.is_some() => this.say(detail, cx),
                        // Remembered as empty, so a hover does not ask again every time it rests.
                        _ if after.is_none() => {
                            this.fetched_reactors.entry(cache_key).or_insert_with(|| (Vec::new(), false));
                        }
                        _ => {}
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// The next page of people for a reaction whose list the network cut short.
    fn load_more_reactors(&mut self, message_id: String, emoji: String, burst: bool, cx: &mut Context<Self>) {
        let key = (message_id, emoji, burst);
        let last = self.fetched_reactors.get(&key).and_then(|(held, _)| held.last()).map(|last| last.key.id.clone());
        if let Some(last) = last {
            self.fetch_reactors(key, 100, Some(last), cx);
            cx.notify();
        }
    }

    /// The pointer is on a reaction chip (or has left it). Once it has rested 250 ms, the people
    /// behind it are fetched for its tooltip, 25 of them; leaving, or moving to another chip, cancels the wait.
    pub(super) fn hover_reactors(&mut self, over: bool, key: (String, String, bool), cx: &mut Context<Self>) {
        self.hover_reactors_task = None;
        if !over || self.fetched_reactors.contains_key(&key) || self.reactors_loading.as_ref() == Some(&key) {
            return;
        }
        self.hover_reactors_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(std::time::Duration::from_millis(250)).await;
            let _ = this.update(cx, |this, cx| this.fetch_reactors(key, 25, None, cx));
        }));
    }

    /// What the menu says about who saw this message, if it says anything.
    fn seen_view_of(&self, message: &Message) -> Option<SeenView> {
        let open = self.open.as_ref()?;
        let can = self.can(message);
        if !can.act {
            return None;
        }
        let (direct, now) = (open.kind == ConversationKind::Direct, now_secs());
        if message.outgoing && (!message.deliveries.is_empty() || !message.receipt_note.is_empty()) {
            return delivery_view(direct, message, now);
        }
        can.seen_by.then(|| seen_view(direct, self.fetched_read_by.get(&(open.key.clone(), message.id.clone())), now))
    }

    /// The people the Seen by or Delivery status submenu lists, grouped as Signal groups them.
    fn seen_rows(&self, message: &Message) -> Vec<SeenRow> {
        let Some(open) = self.open.as_ref() else {
            return Vec::new();
        };
        let now = now_secs();
        if message.outgoing && !message.deliveries.is_empty() {
            return delivery_rows(&message.deliveries)
                .into_iter()
                .map(|(stage, delivery, at)| {
                    let key = self.person(&delivery.person).unwrap_or_else(|| open.key.clone());
                    SeenRow {
                        key,
                        name: if delivery.name.is_empty() { "Someone".to_owned() } else { delivery.name.clone() },
                        detail: match stage {
                            Stage::Failed => delivery.failed.clone(),
                            _ if at > 0 => crate::gui::time::stamp(now, at),
                            _ => String::new(),
                        },
                        avatar: None,
                        group: stage.label(),
                    }
                })
                .collect();
        }
        match self.fetched_read_by.get(&(open.key.clone(), message.id.clone())) {
            Some(Ok(readers)) => readers
                .iter()
                .map(|reader| SeenRow {
                    key: reader.person.clone(),
                    name: if reader.name.is_empty() { "Someone".to_owned() } else { reader.name.clone() },
                    detail: if reader.at > 0 { crate::gui::time::stamp(now, reader.at) } else { String::new() },
                    avatar: reader.avatar.clone(),
                    group: "",
                })
                .collect(),
            _ => Vec::new(),
        }
    }

    /// Pins or unpins a message on the network. Never mutates `message.pinned` optimistically:
    /// chatd emits `Change::Messages` and the pins pane reloads once the network confirms.
    fn toggle_pin(&mut self, message: &Message, cx: &mut Context<Self>) {
        let Some(conversation) = self.key().cloned() else {
            return;
        };
        let pinned = !message.pinned;
        let request = Request::Pin {
            conversation: conversation.clone(),
            message_id: message.id.clone(),
            pinned,
            // A pin from the menu does not notify the whole group: there is no box to ask in.
            notify: false,
            me_only: false,
        };
        cx.spawn(async move |this, cx| {
            let answer = cx.background_executor().spawn(async move { ask(&request) }).await;
            let _ = this.update(cx, |this, cx| {
                match answer {
                    Ok(Response::Ok) => {
                        this.refresh_pin_bar(cx);
                        let _ = this.shell.update(cx, |shell, cx| shell.refresh_pins(&conversation, cx));
                    }
                    Ok(Response::Error { detail, .. }) => {
                        this.say(detail, cx);
                    }
                    Err(err) => {
                        let why = crate::client::trouble_words(if pinned { "pin" } else { "unpin" }, &err);
                        this.say(why, cx);
                    }
                    _ => {}
                }
            });
        })
        .detach();
    }

    /// Opens the delete confirmation dialog for `message_id` (used when an edit leaves a message empty).
    pub(super) fn confirm_delete_by_id(&mut self, message_id: &str, cx: &mut Context<Self>) {
        let Some(message) = self.find(message_id) else {
            return;
        };
        self.confirm = Some(message);
        self.wants_focus = true;
        cx.notify();
    }

    /// Suppresses embeds / link previews on `message_id` via `Request::Edit { suppress_embeds: true }`.
    pub(super) fn suppress_message_embeds(&mut self, message_id: &str, cx: &mut Context<Self>) {
        let Some(conversation) = self.key().cloned() else {
            return;
        };
        let request = Request::Edit {
            conversation,
            message_id: message_id.to_owned(),
            text: String::new(),
            spans: Vec::new(),
            suppress_embeds: true,
            keep_attachments: None,
        };
        self.act(request, "Couldn't remove preview", cx);
    }

    /// Publishes (crossposts) an announcement-channel message to all following servers.
    /// Surfaces Discord's refusal (such as the 10/hour channel rate limit) verbatim.
    pub(super) fn publish_message(&mut self, message: &Message, cx: &mut Context<Self>) {
        let Some(conversation) = self.key().cloned() else {
            return;
        };
        let request = Request::Publish {
            conversation,
            message_id: message.id.clone(),
        };
        self.act(request, "Couldn't publish", cx);
    }

    fn close_menu(&mut self, cx: &mut Context<Self>) {
        if self.menu.take().is_some() {
            cx.notify();
        }
    }

    /// The actionable rows of the open menu, and which one the keyboard has selected.
    fn menu_state(&self, cx: &Context<Self>) -> Option<(Vec<MenuAct>, usize)> {
        let menu = self.menu.as_ref()?;
        // A list of reactors has no rows to act on: the keyboard only closes it.
        if menu.reactor.is_some() {
            return None;
        }
        let message = &menu.message;
        let can = self.can(message);
        let has_link = self.link_of(message, cx).is_some();
        let acts = menu_acts(
            can,
            matches!(message.state, SendState::Failed { .. }),
            self.adds(message),
            !message.text.is_empty(),
            has_link,
            has_link && self.open.as_ref().is_some_and(|open| open.key.network != Network::Tiny),
            self.saveable_file(message).is_some(),
            self.saveable_gif(message).is_some(),
            self.favourite_gif_page(message).is_some(),
            self.can_translate_chat(cx),
            matches!(self.seen_view_of(message), Some(SeenView::List { .. })),
            !can.unsent && !self.message_app_commands(cx).is_empty(),
        );
        let cursor = if acts.is_empty() {
            0
        } else {
            menu.cursor.min(acts.len() - 1)
        };
        Some((acts, cursor))
    }

    /// How many rows the open submenu has, for the keyboard.
    fn sub_len(&self, cx: &Context<Self>) -> usize {
        let Some(menu) = self.menu.as_ref() else {
            return 0;
        };
        match menu.sub {
            Some(Submenu::Remind) => remind_rows(menu.reminder).len(),
            Some(Submenu::SeenBy) => self.seen_rows(&menu.message).len(),
            Some(Submenu::Apps) => self.message_app_commands(cx).len(),
            None => 0,
        }
    }

    /// Opens a submenu beside the menu. Its row is measured while painting, so the list is
    /// placed on the next frame.
    fn show_sub(&mut self, sub: Submenu, cx: &mut Context<Self>) {
        let Some(menu) = self.menu.as_mut() else {
            return;
        };
        if menu.sub == Some(sub) {
            return;
        }
        menu.sub = Some(sub);
        menu.sub_cursor = 0;
        self.sub_anchor.set(None);
        self.sub_menu.set(None);
        cx.notify();
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(std::time::Duration::from_millis(16)).await;
            let _ = this.update(cx, |_, cx| cx.notify());
        })
        .detach();
    }

    fn hide_sub(&mut self, cx: &mut Context<Self>) {
        if let Some(menu) = self.menu.as_mut().filter(|menu| menu.sub.is_some()) {
            menu.sub = None;
            self.sub_anchor.set(None);
            self.sub_menu.set(None);
            cx.notify();
        }
    }

    /// Does row `index` of the open submenu: a reminder moment, a person's card, an app command.
    fn run_sub(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(menu) = self.menu.as_ref() else {
            return;
        };
        let (sub, message) = (menu.sub, menu.message.clone());
        match sub {
            Some(Submenu::Remind) => {
                if let Some(when) = remind_rows(menu.reminder).get(index).copied() {
                    self.run_act(MenuAct::RemindWith(when), false, window, cx);
                }
            }
            Some(Submenu::SeenBy) => {
                if let Some(row) = self.seen_rows(&message).into_iter().nth(index) {
                    self.close_menu(cx);
                    let at = window.mouse_position();
                    let _ = self.shell.update(cx, |shell, cx| shell.open_profile(row.key, at, cx));
                }
            }
            Some(Submenu::Apps) => {
                if let Some(command) = self.message_app_commands(cx).into_iter().nth(index) {
                    self.run_message_app(command, message.id.clone(), cx);
                }
            }
            None => {}
        }
    }

    /// Does the row the keyboard has selected. A click on Delete passes Shift through as `at_once`.
    fn run_act(
        &mut self,
        act: MenuAct,
        at_once: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // These open a list beside the menu, which stays up.
        if let MenuAct::SeenBy | MenuAct::Remind | MenuAct::Apps = act {
            let sub = match act {
                MenuAct::SeenBy => Submenu::SeenBy,
                MenuAct::Remind => Submenu::Remind,
                _ => Submenu::Apps,
            };
            self.show_sub(sub, cx);
            return;
        }
        let Some(menu) = self.menu.as_ref() else {
            return;
        };
        let message = menu.message.clone();
        let at = menu.at;
        let focus_before = menu.focus_before.clone();
        let emoji = match act {
            MenuAct::Quick(slot) => emoji::quick(self.rules(), &message.reactions, 6)
                .get(slot)
                .cloned(),
            _ => None,
        };
        let link = match act {
            MenuAct::Link => self.link_of(&message, cx),
            MenuAct::Open => self.open_link_of(&message, cx),
            _ => None,
        };
        self.close_menu(cx);
        if let Some(focus_before) = focus_before {
            window.focus(&focus_before, cx);
        }
        match act {
            MenuAct::Retry => {
                let (Some(conversation), client_id) = (
                    self.key().cloned(),
                    message
                        .client_id
                        .clone()
                        .unwrap_or_else(|| message.id.clone()),
                ) else {
                    return;
                };
                let _ = self.shell.update(cx, |shell, cx| {
                    shell.retry_send(conversation, client_id, cx)
                });
            }
            MenuAct::Copy => self.copy_text(&message, cx),
            MenuAct::Drop => self.delete(&message, true, window, cx),
            MenuAct::Quick(_) => {
                if let Some(emoji) = emoji {
                    self.react_toggle(&message.id, &emoji, cx);
                }
            }
            MenuAct::Reply => self.reply(&message, window, cx),
            MenuAct::Thread => cx.emit(PaneEvent::OpenThread(message)),
            MenuAct::React => self.open_picker(&message.id, at, window, cx),
            MenuAct::Edit => self.edit(&message, window, cx),
            MenuAct::Pin => self.toggle_pin(&message, cx),
            MenuAct::SeenBy | MenuAct::Remind | MenuAct::Apps => {}
            MenuAct::SuppressEmbeds => self.suppress_message_embeds(&message.id, cx),
            MenuAct::Publish => self.publish_message(&message, cx),
            MenuAct::Forward if message.protected => {}
            MenuAct::Forward => {
                let native = self.can(&message).forward;
                self.open_forward(message, native, window, cx);
            }
            MenuAct::Link => {
                if let Some(link) = link {
                    cx.write_to_clipboard(ClipboardItem::new_string(link));
                }
            }
            MenuAct::Open => {
                if let Some(link) = link {
                    cx.open_url(&link);
                }
            }
            MenuAct::SaveAs => {
                if let Some((path, name)) = self.saveable_file(&message) {
                    self.save_attachment_as(path, name, cx);
                }
            }
            MenuAct::SaveGif => {
                if let (Some(open), Some(id)) = (self.open.as_ref(), self.saveable_gif(&message)) {
                    let request = Request::SaveGif { account: open.key.account(), id, unsave: false };
                    self.act(request, "Couldn't save GIF", cx);
                }
            }
            MenuAct::FavouriteGif => {
                if let Some(page) = self.favourite_gif_page(&message) {
                    self.favourite_posted_gif(&page, cx);
                }
            }
            MenuAct::Unread => self.mark_message_unread(&message, cx),
            MenuAct::Select => {
                self.multi_select.enter(&message.id);
                window.focus(&self.focus, cx);
                cx.notify();
            }
            MenuAct::Star => self.star_message(&message, cx),
            // A moment from the Remind me list, or taking the reminder back.
            MenuAct::RemindWith(when) => self.remind_in(&message, when, cx),
            MenuAct::Report => self.report_message(&message, window, cx),
            MenuAct::ClearReactions => self.clear_reactions(&message.id, None, None, cx),
            MenuAct::Translate => self.translate_message(&message, cx),
            MenuAct::Delete => self.delete(&message, at_once, window, cx),
            MenuAct::TranslateChat => self.translate_chat(cx),
        }
    }

    /// Stars or unstars a message (Google Messages), or saves it for later (Slack, Teams), and
    /// says so if the network refuses.
    fn star_message(&mut self, message: &Message, cx: &mut Context<Self>) {
        let Some(conversation) = self.key().cloned() else {
            return;
        };
        let request = Request::StarMessage { conversation, message_id: message.id.clone(), starred: !message.starred };
        let refused = if message.starred { "Couldn't remove it" } else { "Couldn't save it" };
        self.act(request, refused, cx);
    }

    /// Sets the reminder on a message for one of the Remind me moments, or takes it back.
    fn remind_in(&mut self, message: &Message, when: RemindIn, cx: &mut Context<Self>) {
        match (when, when.at(crate::view::now())) {
            (RemindIn::Cancel, _) => self.remind(message, None, cx),
            (_, Some(at)) => self.remind(message, Some(at), cx),
            (_, None) => {}
        }
    }

    /// Reports another person's message: Tiny has its own sheet, the other networks one in the shell.
    fn report_message(&mut self, message: &Message, window: &mut Window, cx: &mut Context<Self>) {
        let Some(open) = self.open.as_ref() else {
            return;
        };
        let account = open.key.account();
        let id = message.id.clone();
        let text = (!message.text.is_empty()).then(|| message.text.clone());
        let conversation = open.key.clone();
        let _ = self.shell.update(cx, |shell, cx| {
            if conversation.network == Network::Tiny {
                shell.tiny_open_report(account, "message", id, String::new(), text, window, cx);
            } else {
                shell.open_message_report(conversation, id, cx);
            }
        });
    }

    /// Moderator removal of all reactions, all of one emoji, or one person's reaction.
    fn clear_reactions(&mut self, message_id: &str, emoji: Option<String>, user_id: Option<String>, cx: &mut Context<Self>) {
        let Some(conversation) = self.key().cloned() else {
            return;
        };
        let mid = message_id.to_owned();
        let evict_emoji = emoji.clone();
        let request = Request::ClearReactions {
            conversation,
            message_id: mid.clone(),
            emoji,
            user_id,
        };
        cx.spawn(async move |this, cx| {
            let answer = cx.background_executor().spawn(async move { ask(&request) }).await;
            let _ = this.update(cx, |this, cx| match answer {
                Ok(Response::Ok) => {
                    match evict_emoji {
                        Some(emoji) => {
                            // A moderator's removal takes the ordinary and the super reaction alike.
                            this.fetched_reactors.retain(|(id, kept, _), _| !(id == &mid && kept == &emoji));
                            if this.reactors_loading.as_ref().is_some_and(|(id, kept, _)| id == &mid && kept == &emoji) {
                                this.reactors_loading = None;
                            }
                        }
                        None => {
                            this.fetched_reactors.retain(|(id, _, _), _| id != &mid);
                            if this.reactors_loading.as_ref().is_some_and(|(id, _, _)| id == &mid) {
                                this.reactors_loading = None;
                            }
                        }
                    }
                    cx.notify();
                }
                Ok(Response::Error { detail, .. }) => this.say(detail, cx),
                Err(err) => this.say(crate::client::trouble_words("remove reactions", &err), cx),
                _ => {}
            });
        })
        .detach();
    }
    /// Telegram, and not a sealed or secret chat. Missing the open row counts as sealed: nothing is sent.
    fn translation_blocked(&self, cx: &Context<Self>) -> bool {
        let Some(open) = self.open.as_ref() else {
            return true;
        };
        if open.key.network != Network::Telegram || secret_id(&open.key.id) {
            return true;
        }
        let Some(shell) = self.shell.upgrade() else {
            return true;
        };
        let shell = shell.read(cx);
        match shell.snapshot.as_ref().and_then(|snap| snap.open.as_ref()) {
            Some(row) if row.key == open.key => row.encryption.is_sealed(),
            _ => true,
        }
    }

    fn can_translate_chat(&self, cx: &Context<Self>) -> bool {
        !self.translation_blocked(cx)
            && self.items.iter().filter_map(Item::message).any(|message| !message.deleted && !message.text.trim().is_empty())
    }

    /// shortcut: one request of the messages on screen, not Telegram's Premium live bar (`togglePeerTranslations`).
    fn translate_chat(&mut self, cx: &mut Context<Self>) {
        let mut ids: Vec<String> = self
            .items
            .iter()
            .filter_map(Item::message)
            .filter(|message| !message.deleted && !message.text.trim().is_empty())
            .map(|message| message.id.clone())
            .collect();
        if ids.len() > 100 {
            ids.drain(0..ids.len() - 100);
        }
        self.translate_ids(ids, cx);
    }

    fn translate_ids(&mut self, message_ids: Vec<String>, cx: &mut Context<Self>) {
        if self.translation_blocked(cx) {
            self.say("A sealed or secret chat is not translated.".into(), cx);
            return;
        }
        if message_ids.is_empty() {
            self.say("Choose a message to translate.".into(), cx);
            return;
        }
        let Some(conversation) = self.key().cloned() else {
            return;
        };
        // The language Settings chose, the same one a single message is translated into.
        let to = crate::gui::app::prefs::values().translate_target();
        let target_lang = to.clone();
        let watched = conversation.clone();
        let request = Request::TranslateMessages { conversation, message_ids, to };
        cx.spawn(async move |this, cx| {
            let answer = cx.background_executor().spawn(async move { ask(&request) }).await;
            let _ = this.update(cx, |this, cx| {
                // The chat changed while Telegram answered. Those ids belong to the chat that asked.
                if this.key() != Some(&watched) {
                    return;
                }
                match answer {
                    Ok(Response::TranslatedMessages { items }) => {
                        for item in items {
                            if !item.text.is_empty() {
                                let translation = protocol::Translation { text: item.text, source_lang: None, target_lang: target_lang.clone() };
                                this.translations.insert(item.message_id, translation);
                            }
                        }
                        cx.notify();
                    }
                    Ok(Response::Error { detail, .. }) => this.say(detail, cx),
                    Err(err) => this.say(crate::client::trouble_words("translate", &err), cx),
                    _ => {}
                }
            });
        })
        .detach();
    }

    /// Translates one message inline on demand, or clears its translation when already shown.
    /// Never runs on end-to-end encrypted conversations (Signal or sealed Tiny rooms).
    pub(super) fn translate_message(&mut self, message: &Message, cx: &mut Context<Self>) {
        if self.translations.remove(&message.id).is_some() {
            self.translating.remove(&message.id);
            cx.notify();
            return;
        }
        if self.translating.contains(&message.id) {
            return;
        }
        let Some(open) = self.open.as_ref() else {
            return;
        };
        if open.encrypted || open.key.network == Network::Signal || !open.can.translate || message.text.trim().is_empty() {
            return;
        }
        let conversation = open.key.clone();
        let message_id = message.id.clone();
        let to = crate::gui::app::prefs::values().translate_target();
        self.translating.insert(message_id.clone());
        cx.notify();
        let request = Request::Translate {
            conversation: conversation.clone(),
            message_id: message_id.clone(),
            to,
        };
        cx.spawn(async move |this, cx| {
            let answer = cx.background_executor().spawn(async move { ask(&request) }).await;
            let _ = this.update(cx, |this, cx| {
                if this.key() != Some(&conversation) {
                    return;
                }
                this.translating.remove(&message_id);
                match answer {
                    Ok(Response::Translated { translation, .. }) => {
                        this.translations.insert(message_id, translation);
                    }
                    Ok(Response::Error { detail, .. }) => this.say(detail, cx),
                    Err(err) => this.say(crate::client::trouble_words("translate", &err), cx),
                    _ => {}
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// A file attachment already on disk, as `(path, name)`, for Save as….
    fn saveable_file(&self, message: &Message) -> Option<(String, String)> {
        if message.protected {
            return None;
        }
        message.attachments.iter().find_map(|attachment| {
            if super::media::shape(attachment) != super::media::Shape::File {
                return None;
            }
            let path = attachment.file.path.clone().or_else(|| self.known.get(&attachment.file.id).cloned())?;
            Some((path, super::media::disk_name(attachment)))
        })
    }

    /// A Discord GIF's page address, when the message still has one.
    fn favourite_gif_page(&self, message: &Message) -> Option<String> {
        if !self.open.as_ref().is_some_and(|open| open.key.network == Network::Discord) {
            return None;
        }
        message.attachments.iter().find_map(|attachment| {
            let page = attachment.page.as_str();
            (page.starts_with("https://") || page.starts_with("http://")).then(|| page.to_owned())
        })
    }

    /// Adds a posted GIF to the account's favourites. The page address is what Discord stores.
    pub(super) fn favourite_posted_gif(&mut self, page: &str, cx: &mut Context<Self>) {
        let Some(account) = self.open.as_ref().map(|open| open.key.account()) else {
            return;
        };
        let request = Request::Favourite {
            account,
            kind: protocol::CatalogKind::Gifs,
            id: page.to_owned(),
            on: true,
        };
        self.act(request, "Couldn't favourite GIF", cx);
    }

    /// A GIF attachment's network document id when the account supports saving GIFs.
    fn saveable_gif(&self, message: &Message) -> Option<String> {
        if !self.open.as_ref().is_some_and(|open| open.can.save_gif) {
            return None;
        }
        message.attachments.iter().find_map(|attachment| {
            if super::media::shape(attachment) == super::media::Shape::Gif && !attachment.file.id.is_empty() {
                Some(attachment.file.id.clone())
            } else {
                None
            }
        })
    }

    /// Where a message leads in the network's own app (or in tinyclient for Tiny).
    fn link_of(&self, message: &Message, cx: &Context<Self>) -> Option<String> {
        let shell = self.shell.upgrade()?;
        let shell = shell.read(cx);
        let open = shell.snapshot.as_ref()?.open.as_ref()?;
        let key = match (&self.open, open.key.network) {
            (Some(mine), protocol::Network::Discord) => &mine.key,
            _ => &open.key,
        };
        if key.network == Network::Tiny {
            let origin = shell.tiny_origin(&key.account());
            return super::links::message_link(key, origin.as_deref(), message);
        }
        super::links::message_link_for(self.open.as_ref().map(|mine| &mine.key), open, message)
    }

    fn open_link_of(&self, message: &Message, cx: &Context<Self>) -> Option<String> {
        let shell = self.shell.upgrade()?;
        let shell = shell.read(cx);
        let open = shell.snapshot.as_ref()?.open.as_ref()?;
        let key = match (&self.open, open.key.network) {
            (Some(mine), protocol::Network::Discord) => &mine.key,
            _ => &open.key,
        };
        super::links::open_in_app_link(key, open.space.as_deref(), message)
    }

    /// A phone's message menu: a sheet from the bottom with the message it is about, the quick
    /// reactions as a row of 44 pt discs, then the desktop menu's groups as 48 pt rows.
    /// Reminder choices expand in place so Copy and Select stay near the top.
    fn menu_sheet(&self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        use crate::gui::composer::picker::{sheet_panel, sheet_room, sheet_scrim};
        use crate::gui::phone::tokens::{self, PhoneType};
        let Menu { message, at, reminder, sub, sub_cursor, .. } = self.menu.as_ref()?;
        let expanded = *sub == Some(Submenu::Remind);
        let width = sheet_width(f32::from(window.viewport_size().width), tokens::safe_left(), tokens::safe_right());
        let reminder = *reminder;
        let can = self.can(message);
        let network = self.network_label();
        let net = self.open.as_ref().map_or(Network::Tiny, |open| open.key.network);
        let row_height = (tokens::scaled(22.) + 26.).max(48.);
        let row = |id: ElementId, icon: &'static str, words: SharedString, danger: bool| {
            let tone = if danger { theme::danger() } else { theme::text() };
            div()
                .id(id)
                .role(gpui::Role::Button)
                .aria_label(words.clone())
                .flex_none()
                .h(px(row_height))
                .mx(px(8.))
                .px(px(12.))
                .rounded(px(theme::R_CARD))
                .flex()
                .items_center()
                .gap(px(14.))
                .cursor_pointer()
                .hover(|style| style.bg(theme::hover()))
                .active(|style| style.bg(theme::pressed()))
                .child(crate::gui::components::glyph(icon, 20., if danger { theme::danger() } else { theme::text_soft() }))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(px(tokens::scaled(16.)))
                        .line_height(px(tokens::scaled(22.)))
                        .text_color(tone)
                        .child(words),
                )
        };
        let rule = || div().flex_none().h(px(1.)).mx(px(20.)).my(px(4.)).bg(theme::hairline()).into_any_element();
        let then = |act: fn(&mut Pane, &Rc<Message>, &mut Window, &mut Context<Pane>)| {
            let message = message.clone();
            cx.listener(move |this: &mut Pane, _: &gpui::ClickEvent, window, cx| {
                this.close_menu(cx);
                act(this, &message, window, cx);
            })
        };
        // What it is about: who said it, when, and its first words.
        let who = message.shown_sender().to_owned();
        let said = if message.text.trim().is_empty() { "Attachment".to_owned() } else { message.text.replace('\n', " ") };
        let about = div()
            .flex_none()
            .px(px(20.))
            .pt(px(4.))
            .pb(px(10.))
            .flex()
            .flex_col()
            .gap(px(2.))
            .child(
                div()
                    .flex()
                    .items_baseline()
                    .gap(px(8.))
                    .child(div().min_w_0().truncate().phone_row().font_weight(theme::SEMIBOLD).child(who))
                    .child(div().flex_none().phone_stamp().text_color(theme::text_faint()).child(time::clock(message.sent))),
            )
            .child(div().line_clamp(2).phone_preview().text_color(theme::text_soft()).child(said));
        let mut sections: Vec<Vec<AnyElement>> = Vec::new();
        if can.unsent {
            let mut first = Vec::new();
            if matches!(message.state, SendState::Failed { .. }) {
                first.push(
                    row("sheet-retry".into(), "icons/refresh-cw.svg", "Retry".into(), false)
                        .on_click(then(|this, message, _, cx| {
                            let (Some(conversation), client_id) = (this.key().cloned(), message.client_id.clone().unwrap_or_else(|| message.id.clone())) else {
                                return;
                            };
                            let _ = this.shell.update(cx, |shell, cx| shell.retry_send(conversation, client_id, cx));
                        }))
                        .into_any_element(),
                );
            }
            first.push(row("sheet-copy".into(), "icons/copy.svg", "Copy text".into(), false).on_click(then(|this, message, _, cx| this.copy_text(message, cx))).into_any_element());
            sections.push(first);
            sections.push(vec![row("sheet-delete".into(), "icons/trash-2.svg", "Delete".into(), true)
                .on_click(then(|this, message, window, cx| this.delete(message, true, window, cx)))
                .into_any_element()]);
        } else {
            // Respond. The quick reactions and the picker are the discs above.
            let mut respond = Vec::new();
            if can.reply {
                respond.push(row("sheet-reply".into(), "icons/corner-up-left.svg", "Reply".into(), false).on_click(then(|this, message, window, cx| this.reply(message, window, cx))).into_any_element());
            }
            if can.thread {
                respond.push(
                    row("sheet-thread".into(), "icons/message-square.svg", thread_label(message).into(), false)
                        .on_click(then(|_, message, _, cx| cx.emit(PaneEvent::OpenThread(message.clone()))))
                        .into_any_element(),
                );
            }
            if can.act && !message.protected {
                let label = if can.forward { "Forward…" } else { "Copy to…" };
                respond.push(
                    row("sheet-forward".into(), "icons/send-horizontal.svg", label.into(), false)
                        .on_click(then(|this, message, window, cx| {
                            let native = this.can(message).forward;
                            this.open_forward(message.clone(), native, window, cx);
                        }))
                        .into_any_element(),
                );
            }
            sections.push(respond);
            // The message itself.
            let mut own = Vec::new();
            if can.edit {
                own.push(row("sheet-edit".into(), "icons/pencil.svg", "Edit".into(), false).on_click(then(|this, message, window, cx| this.edit(message, window, cx))).into_any_element());
            }
            if can.pin {
                own.push(
                    row("sheet-pin".into(), "icons/pin.svg", (if message.pinned { "Unpin" } else { "Pin" }).into(), false)
                        .on_click(then(|this, message, _, cx| this.toggle_pin(message, cx)))
                        .into_any_element(),
                );
            }
            if can.publish {
                own.push(row("sheet-publish".into(), "icons/megaphone.svg", "Publish".into(), false).on_click(then(|this, message, _, cx| this.publish_message(message, cx))).into_any_element());
            }
            if can.suppress_embeds {
                own.push(
                    row("sheet-suppress-embeds".into(), "icons/eye-off.svg", "Remove link preview".into(), false)
                        .on_click(then(|this, message, _, cx| this.suppress_message_embeds(&message.id, cx)))
                        .into_any_element(),
                );
            }
            if can.star {
                own.push(
                    row("sheet-star".into(), "icons/star.svg", star_words(net, message.starred).into(), false)
                        .on_click(then(|this, message, _, cx| this.star_message(message, cx)))
                        .into_any_element(),
                );
            }
            if can.remind {
                let title = if reminder.is_some() { "Change reminder" } else { "Remind me" };
                let chevron = if expanded { "icons/chevron-up.svg" } else { "icons/chevron-down.svg" };
                own.push(
                    row("sheet-reminder".into(), "icons/clock.svg", title.into(), false)
                        .aria_expanded(expanded)
                        .child(crate::gui::components::glyph(chevron, 16., theme::text_faint()))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if expanded {
                                this.hide_sub(cx);
                            } else {
                                this.show_sub(Submenu::Remind, cx);
                            }
                        }))
                        .into_any_element(),
                );
                for (ix, when) in remind_rows(reminder).into_iter().enumerate().filter(|_| expanded) {
                    own.push(
                        row(("sheet-remind", ix).into(), "icons/clock.svg", when.label().into(), false)
                            .pl(px(36.))
                            .when(*sub_cursor == ix, |choice| choice.bg(theme::selected()))
                            .on_click({
                                let target = message.clone();
                                cx.listener(move |this, _, _, cx| {
                                    this.close_menu(cx);
                                    this.remind_in(&target, when, cx);
                                })
                            })
                            .into_any_element(),
                    );
                }
            }
            sections.push(own);
            // Copy and media.
            let mut copy = Vec::new();
            if !message.text.is_empty() && !message.protected {
                copy.push(row("sheet-copy".into(), "icons/copy.svg", "Copy text".into(), false).on_click(then(|this, message, _, cx| this.copy_text(message, cx))).into_any_element());
            }
            if let Some(link) = self.link_of(message, cx) {
                copy.push(
                    row("sheet-link".into(), "icons/link.svg", "Copy link".into(), false)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.close_menu(cx);
                            cx.write_to_clipboard(ClipboardItem::new_string(link.clone()));
                        }))
                        .into_any_element(),
                );
            }
            if let Some(open) = self.open_link_of(message, cx).filter(|_| net != Network::Tiny) {
                copy.push(
                    row("sheet-open-in".into(), "icons/external-link.svg", format!("Open in {network}").into(), false)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.close_menu(cx);
                            cx.open_url(&open);
                        }))
                        .into_any_element(),
                );
            }
            if let Some((path, name)) = self.saveable_file(message) {
                #[cfg(any(target_os = "android", target_os = "ios"))]
                copy.push(
                    row("sheet-share-file".into(), "icons/external-link.svg", "Share file…".into(), false)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.close_menu(cx);
                            crate::mobile_share::share_file(&path, &name);
                        }))
                        .into_any_element(),
                );
                #[cfg(not(any(target_os = "android", target_os = "ios")))]
                copy.push(
                    row("sheet-save-as".into(), "icons/folder-plus.svg", "Save as…".into(), false)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.close_menu(cx);
                            this.save_attachment_as(path.clone(), name.clone(), cx);
                        }))
                        .into_any_element(),
                );
            }
            if let Some(gif_id) = self.saveable_gif(message) {
                let account = self.open.as_ref().map(|open| open.key.account());
                copy.push(
                    row("sheet-save-gif".into(), "icons/star.svg", "Save GIF".into(), false)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.close_menu(cx);
                            if let Some(account) = account.clone() {
                                this.act(Request::SaveGif { account, id: gif_id.clone(), unsave: false }, "Couldn't save GIF", cx);
                            }
                        }))
                        .into_any_element(),
                );
            }
            if let Some(page) = self.favourite_gif_page(message) {
                copy.push(
                    row("sheet-favourite-gif".into(), "icons/star.svg", "Favourite GIF".into(), false)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.close_menu(cx);
                            this.favourite_posted_gif(&page, cx);
                        }))
                        .into_any_element(),
                );
            }
            if can.translate {
                let label = if self.translations.contains_key(&message.id) { "Show original" } else { "Translate" };
                copy.push(
                    row("sheet-translate".into(), "icons/arrow-right-left.svg", label.into(), false)
                        .on_click(then(|this, message, _, cx| this.translate_message(message, cx)))
                        .into_any_element(),
                );
            }
            if self.can_translate_chat(cx) {
                copy.push(row("sheet-translate-chat".into(), "icons/messages-square.svg", "Translate chat".into(), false).on_click(then(|this, _, _, cx| this.translate_chat(cx))).into_any_element());
            }
            sections.push(copy);
            // Status and tools.
            let mut status = Vec::new();
            match self.seen_view_of(message) {
                Some(SeenView::Line(words)) => status.push(menu_info_row("icons/check-check.svg", words, "").mx(px(8.)).into_any_element()),
                Some(SeenView::List { label, detail }) => {
                    status.push(menu_info_row("icons/check-check.svg", label, detail).mx(px(8.)).into_any_element());
                    for (ix, one) in self.seen_rows(message).into_iter().take(8).enumerate() {
                        let picture = one
                            .avatar
                            .as_ref()
                            .and_then(|file| file.path.clone().or_else(|| self.known.get(&file.id).cloned()))
                            .map(std::path::PathBuf::from);
                        let face = Avatar::new(&one.key, &one.name, 20.).image_at(picture).build();
                        let key = one.key.clone();
                        status.push(
                            menu_person_row(("sheet-seen", ix), face, one.name, one.detail, false)
                                .mx(px(8.))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.close_menu(cx);
                                    let at = window.mouse_position();
                                    let _ = this.shell.update(cx, |shell, cx| shell.open_profile(key.clone(), at, cx));
                                }))
                                .into_any_element(),
                        );
                    }
                }
                None => {}
            }
            if can.act {
                status.push(row("sheet-unread".into(), "icons/mail.svg", "Mark unread".into(), false).on_click(then(|this, message, _, cx| this.mark_message_unread(message, cx))).into_any_element());
                status.push(
                    row("sheet-select".into(), "icons/check.svg", "Select".into(), false)
                        .on_click(then(|this, message, window, cx| {
                            this.multi_select.enter(&message.id);
                            window.focus(&this.focus, cx);
                            cx.notify();
                        }))
                        .into_any_element(),
                );
            }
            let apps = self.message_app_commands(cx);
            if !apps.is_empty() {
                status.push(
                    div()
                        .px(px(20.))
                        .py(px(6.))
                        .text_size(px(tokens::scaled(13.)))
                        .text_color(theme::text_faint())
                        .child("Apps")
                        .into_any_element(),
                );
                for (ix, command) in apps.into_iter().enumerate() {
                    let words = if command.app_name.is_empty() { command.name.clone() } else { format!("{} · {}", command.app_name, command.name) };
                    let target = message.id.clone();
                    status.push(
                        row(("sheet-app", ix).into(), "icons/bot.svg", words.into(), false)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.run_message_app(command.clone(), target.clone(), cx);
                            }))
                            .into_any_element(),
                    );
                }
            }
            sections.push(status);
            // Moderation and danger: always the last group.
            let mut grave = Vec::new();
            if can.report {
                grave.push(
                    row("sheet-report".into(), "icons/triangle-alert.svg", "Report…".into(), true)
                        .on_click(then(|this, message, window, cx| this.report_message(message, window, cx)))
                        .into_any_element(),
                );
            }
            if can.clear_reactions {
                grave.push(
                    row("sheet-clear-reactions".into(), "icons/trash-2.svg", "Remove all reactions".into(), true)
                        .on_click(then(|this, message, _, cx| this.clear_reactions(&message.id, None, None, cx)))
                        .into_any_element(),
                );
            }
            if can.delete {
                grave.push(
                    row("sheet-delete".into(), "icons/trash-2.svg", "Delete…".into(), true)
                        .on_click(then(|this, message, window, cx| this.delete(message, false, window, cx)))
                        .into_any_element(),
                );
            }
            sections.push(grave);
        }
        let rows = join_sections(sections, rule);
        // The quick reactions, then the whole picker: one row of discs a thumb can find.
        let quick_row = (can.react).then(|| {
            let adds = self.adds(message);
            // As many 44 pt discs as fit 8 apart inside the 16 pt gutters: six and the picker at
            // 390, five and the picker at 360.
            let fit = sheet_quick(width, adds);
            let quick = emoji::quick(self.rules(), &message.reactions, fit);
            let disc = |id: ElementId| {
                div()
                    .id(id)
                    .size(px(44.))
                    .flex_none()
                    .rounded_full()
                    .bg(theme::hover())
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .active(|style| style.bg(theme::pressed()))
            };
            let mut strip = div().flex_none().px(px(16.)).py(px(6.)).flex().items_center().justify_between();
            for (slot, quick) in quick.into_iter().enumerate() {
                let (id, react) = (message.id.clone(), quick.clone());
                let mine = message.reactions.iter().any(|have| have.mine && protocol::bare_emoji(&have.emoji) == protocol::bare_emoji(&quick));
                strip = strip.child(
                    disc(("sheet-quick", slot).into())
                        .when(mine, |disc| disc.bg(theme::accent_soft()).border_1().border_color(theme::accent()))
                        .child(glyph_of(&quick).text_size(px(22.)).line_height(px(28.)))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.close_menu(cx);
                            this.react_toggle(&id, &react, cx);
                        })),
                );
            }
            if adds {
                let (id, at) = (message.id.clone(), *at);
                strip = strip.child(
                    disc("sheet-react".into()).child(icon(Icon::SmilePlus, 22., theme::text_soft())).on_click(cx.listener(move |this, _, window, cx| {
                        this.close_menu(cx);
                        this.open_picker(&id, at, window, cx);
                    })),
                );
            }
            strip
        });
        // Who each reaction came from, where the network said. A chip that is only a count
        // names nobody and is left out.
        let me = self.open.as_ref().map(|open| open.me.clone()).unwrap_or_default();
        let reacted_by: Vec<AnyElement> = message
            .reactions
            .iter()
            .filter(|one| !one.who.is_empty())
            .take(3)
            .map(|one| {
                let names = reactor_words(&one.who, one.count, one.mine, &me, |id| match self.person(id) {
                    Some(person) => self.who(&person, cx).0,
                    None => String::new(),
                })
                .unwrap_or_default();
                div()
                    .flex_none()
                    .px(px(20.))
                    .py(px(4.))
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .child(glyph_of(&one.emoji).text_size(px(tokens::scaled(18.))).line_height(px(tokens::scaled(24.))))
                    .child(div().min_w_0().truncate().phone_preview().text_color(theme::text_soft()).child(names))
                    .into_any_element()
            })
            .collect();
        // Keep the grab handle still. Scroll everything else together, including
        // previews and reactions that can fill a short screen on their own.
        let contents = div()
            .id("sheet-rows")
            .flex_initial()
            .min_h_0()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .child(about)
            .child(div().flex_none().h(px(1.)).bg(theme::hairline()))
            .children(quick_row.map(|strip| div().flex_none().flex().flex_col().child(strip).child(div().h(px(1.)).mt(px(4.)).bg(theme::hairline()))))
            .children(reacted_by)
            .children(rows);
        let panel = sheet_panel()
            .w(px(width))
            .self_center()
            .max_h(px((f32::from(window.viewport_size().height) * 0.85).min(sheet_room(window))))
            .child(contents);
        let scrim = sheet_scrim(window)
            .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| this.close_menu(cx)))
            .child(panel);
        Some(deferred(anchored().position(point(px(0.), px(0.))).child(fade_in("message-sheet", 160, scrim))).priority(Layer::Modal as usize).into_any_element())
    }

    /// Discord message commands for the open conversation, apps then names.
    fn message_app_commands(&self, cx: &Context<Self>) -> Vec<AppCommand> {
        let Some(key) = self.key().filter(|key| key.network == Network::Discord) else {
            return Vec::new();
        };
        let mut commands = self
            .shell
            .upgrade()
            .and_then(|shell| shell.read(cx).message_commands.get(key).cloned())
            .unwrap_or_default();
        commands.retain(|command| command.kind == CommandKind::Message && !command.application_id.is_empty());
        commands.sort_by(|a, b| {
            a.app_name
                .to_ascii_lowercase()
                .cmp(&b.app_name.to_ascii_lowercase())
                .then(a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
        });
        commands
    }

    fn run_message_app(&mut self, command: AppCommand, target: String, cx: &mut Context<Self>) {
        let Some(conversation) = self.key().cloned() else {
            return;
        };
        self.close_menu(cx);
        let _ = self.shell.update(cx, |shell, cx| shell.run_app_command(conversation, command, target, cx));
    }

    /// Commands that focus a field or open a dialog need the chat's window.
    /// Release the pane borrow before entering the other window, and ignore a
    /// queued click if the menu closed or was replaced in the meantime.
    fn in_menu_window(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        run: impl FnOnce(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) {
        let Some(menu) = self.menu.as_ref() else { return };
        let Some(owner) = menu.popup.owner().filter(|owner| *owner != window.window_handle()) else {
            run(self, window, cx);
            return;
        };
        let pane = cx.weak_entity();
        let message = menu.message.clone();
        cx.defer(move |cx| {
            let _ = cx.update_window(owner, |_, window, cx| {
                let _ = pane.update(cx, |this, cx| {
                    if this.menu.as_ref().is_some_and(|menu| menu.popup.owner() == Some(owner) && Rc::ptr_eq(&menu.message, &message)) {
                        run(this, window, cx);
                    }
                });
            });
        });
    }

    /// The list beside the menu that its Seen by, Remind me or Apps row opened.
    fn submenu_layer(&self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let menu_state = self.menu.as_ref()?;
        let sub = menu_state.sub?;
        let popup = menu_state.popup.owner().is_some();
        let place = if popup { Place::Pointer(menu_state.at) } else { Place::Submenu(self.sub_anchor.get()?) };
        let (message, cursor, reminder) = (menu_state.message.clone(), menu_state.sub_cursor, menu_state.reminder);
        let mark = self.sub_menu.clone();
        let mut list = menu().w(px(if popup || sub == Submenu::SeenBy { 248. } else { 220. })).relative();
        if popup {
            list = list.min_h_full()
                .child(menu_item("message-menu-back", Some("icons/chevron-left.svg"), "Back", None)
                    .on_click(cx.listener(|this, _, _, cx| this.hide_sub(cx))))
                .child(menu_separator());
        } else {
            list = list.child(canvas(move |bounds, _, _| mark.set(Some(bounds)), |_, _, _, _| {}).absolute().top_0().left_0().size_full());
        }
        match sub {
            Submenu::Remind => {
                for (ix, when) in remind_rows(reminder).into_iter().enumerate() {
                    let label = match (when, reminder) {
                        (RemindIn::Cancel, Some(due)) => format!("Cancel reminder ({})", time::tooltip(due)),
                        _ => when.label().to_owned(),
                    };
                    list = list.child(
                        menu_item(("remind", ix), Some("icons/clock.svg"), label, None)
                            .when(cursor == ix, |row| row.bg(theme::selected()))
                            .on_click(cx.listener(move |this: &mut Pane, _: &gpui::ClickEvent, window, cx| {
                                this.in_menu_window(window, cx, move |this, window, cx| {
                                    this.run_act(MenuAct::RemindWith(when), false, window, cx)
                                })
                            })),
                    );
                }
            }
            Submenu::SeenBy => {
                let rows = self.seen_rows(&message);
                if rows.is_empty() {
                    let words = match self.seen_view_of(&message) {
                        Some(SeenView::List { detail, .. }) if detail == "Checking…" => "Checking…",
                        _ => "Not seen yet",
                    };
                    list = list.child(menu_info_row("icons/check-check.svg", words, ""));
                }
                let mut group = "";
                for (ix, row) in rows.into_iter().enumerate() {
                    if row.group != group {
                        group = row.group;
                        if ix > 0 {
                            list = list.child(menu_separator());
                        }
                        list = list.child(menu_label(group));
                    }
                    let picture = row
                        .avatar
                        .as_ref()
                        .and_then(|file| file.path.clone().or_else(|| self.known.get(&file.id).cloned()))
                        .map(std::path::PathBuf::from);
                    let face = Avatar::new(&row.key, &row.name, 20.).image_at(picture).build();
                    let key = row.key.clone();
                    list = list.child(menu_person_row(("seen", ix), face, row.name, row.detail, cursor == ix).on_click(cx.listener(
                        move |this: &mut Pane, _: &gpui::ClickEvent, window, cx| {
                            let key = key.clone();
                            this.in_menu_window(window, cx, move |this, window, cx| {
                                this.close_menu(cx);
                                let at = window.mouse_position();
                                let _ = this.shell.update(cx, |shell, cx| shell.open_profile(key, at, cx));
                            });
                        },
                    )));
                }
            }
            Submenu::Apps => {
                let commands = self.message_app_commands(cx);
                if commands.is_empty() && !popup {
                    return None;
                }
                let mut last = String::new();
                for (ix, command) in commands.iter().enumerate() {
                    if !command.app_name.is_empty() && command.app_name != last {
                        if !last.is_empty() {
                            list = list.child(menu_separator());
                        }
                        list = list.child(menu_label(command.app_name.clone()));
                        last = command.app_name.clone();
                    }
                    let (chosen, target) = (command.clone(), message.id.clone());
                    list = list.child(
                        menu_item(("app-cmd", ix), None, command.name.clone(), None)
                            .when(cursor == ix, |row| row.bg(theme::selected()))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                let (chosen, target) = (chosen.clone(), target.clone());
                                this.in_menu_window(window, cx, move |this, _, cx| this.run_message_app(chosen, target, cx));
                            })),
                    );
                }
            }
        }
        Some(if popup {
            menu_state.popup.placed("message-submenu", place, Layer::Submenu, window, list)
        } else {
            placed("message-submenu", place, Layer::Submenu, window, list)
        })
    }

    fn menu_layer(&self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let shown = self.menu.as_ref()?;
        let message = shown.message.clone();
        let at = shown.at;
        let (sub, reminder) = (shown.sub, shown.reminder);
        if let Some(reactor) = shown.reactor {
            return self.reactors_layer(&message, reactor, at, window, cx);
        }
        if shown.popup.show_with_key(
            at, window, cx,
            |this, window, cx| this.menu_layer(window, cx),
            |this, cx| this.close_menu(cx),
            |this, event, window, cx| {
                let event = event.clone();
                this.in_menu_window(window, cx, move |this, window, cx| {
                    this.action_key(&event, window, cx);
                });
                true
            },
        ) {
            return None;
        }
        let popup = shown.popup.owner().is_some();
        if popup && sub.is_some() {
            return self.submenu_layer(window, cx);
        }
        let can = self.can(&message);
        let network = self.network_label();
        let net = self.open.as_ref().map_or(Network::Tiny, |open| open.key.network);
        let chosen = self
            .menu_state(cx)
            .and_then(|(acts, cursor)| acts.get(cursor).copied());
        let lit = |act: MenuAct| chosen == Some(act);
        let mut items = menu().id("message-actions-menu").role(gpui::Role::Menu).aria_label("Message actions").w(px(248.));
        let go = |act: MenuAct| {
            cx.listener(move |this: &mut Pane, _: &gpui::ClickEvent, window, cx| {
                this.in_menu_window(window, cx, move |this, window, cx| this.run_act(act, false, window, cx));
            })
        };
        let item = |id: &'static str, icon: &'static str, label: SharedString, shortcut: Option<&'static str>, act: MenuAct| -> AnyElement {
            menu_item(id, Some(icon), label, shortcut)
                .when(lit(act), |row| row.bg(theme::selected()))
                .on_click(go(act))
                .into_any_element()
        };
        let danger = |id: &'static str, icon: &'static str, label: SharedString, act: MenuAct| -> AnyElement {
            menu_item_danger(id, Some(icon), label)
                .when(lit(act), |row| row.bg(theme::danger_soft()))
                .on_click(go(act))
                .into_any_element()
        };
        // A row that opens a list beside the menu on hover or click, and says where it is
        // while that list shows.
        let opener = |row: Stateful<Div>, which: Submenu| -> AnyElement {
            let row = row
                .on_hover(cx.listener(move |this: &mut Pane, over: &bool, _, cx| {
                    // A popup replaces the menu with the list. Only switch on
                    // click or Right, never while crossing a row on the way down.
                    if *over && !popup {
                        this.show_sub(which, cx);
                    }
                }))
                .on_click(cx.listener(move |this: &mut Pane, _: &gpui::ClickEvent, _, cx| this.show_sub(which, cx)));
            if sub != Some(which) {
                return row.into_any_element();
            }
            let anchor = self.sub_anchor.clone();
            row.relative()
                .child(canvas(move |bounds, _, _| anchor.set(Some(bounds)), |_, _, _, _| {}).absolute().top_0().left_0().size_full())
                .into_any_element()
        };
        if can.unsent {
            // A row that did not go: send it again, copy it, or drop it.
            let mut sections: Vec<Vec<AnyElement>> = vec![Vec::new(), Vec::new()];
            if matches!(message.state, SendState::Failed { .. }) {
                sections[0].push(item("retry", "icons/refresh-cw.svg", "Retry".into(), None, MenuAct::Retry));
            }
            sections[0].push(item("copy", "icons/copy.svg", "Copy text".into(), None, MenuAct::Copy));
            sections[1].push(danger("delete", "icons/trash-2.svg", "Delete".into(), MenuAct::Drop));
            items = items.children(join_sections(sections, || menu_separator().into_any_element()));
        } else {
            // The quick reactions are a strip of their own: Up and Down never visit them.
            let mut quick_strip = Vec::new();
            let quick = if can.react { emoji::quick(self.rules(), &message.reactions, 6) } else { Vec::new() };
            if !quick.is_empty() {
                let mut strip = div().h(px(36.)).px(px(2.)).flex().items_center().justify_between();
                for (slot, quick) in quick.into_iter().enumerate() {
                    strip = strip.child(tool(("menu-quick", slot), glyph_of(&quick).text_size(px(18.))).size(px(32.)).on_click(go(MenuAct::Quick(slot))));
                }
                quick_strip.push(strip.into_any_element());
            }
            // Respond.
            let mut respond = Vec::new();
            if can.reply {
                respond.push(item("reply", "icons/corner-up-left.svg", "Reply".into(), None, MenuAct::Reply));
            }
            if can.thread {
                respond.push(item("thread", "icons/message-square.svg", thread_label(&message).into(), None, MenuAct::Thread));
            }
            if can.react && self.adds(&message) {
                respond.push(item("react", "icons/smile-plus.svg", "Add reaction".into(), None, MenuAct::React));
            }
            if can.act && !message.protected {
                let label = if can.forward { "Forward…" } else { "Copy to…" };
                respond.push(item("forward", "icons/send-horizontal.svg", label.into(), None, MenuAct::Forward));
            }
            // The message itself.
            let mut own = Vec::new();
            if can.edit {
                own.push(item("edit", "icons/pencil.svg", "Edit".into(), None, MenuAct::Edit));
            }
            if can.pin {
                own.push(item("pin", "icons/pin.svg", (if message.pinned { "Unpin" } else { "Pin" }).into(), None, MenuAct::Pin));
            }
            if can.publish {
                own.push(item("publish", "icons/megaphone.svg", "Publish".into(), None, MenuAct::Publish));
            }
            if can.suppress_embeds {
                own.push(item("suppress-embeds", "icons/eye-off.svg", "Remove link preview".into(), None, MenuAct::SuppressEmbeds));
            }
            if can.star {
                own.push(item("star", "icons/star.svg", star_words(net, message.starred).into(), None, MenuAct::Star));
            }
            if can.remind {
                let row = menu_item_more_detail("remind", Some("icons/clock.svg"), "Remind me", if reminder.is_some() { "Set" } else { "" }, sub == Some(Submenu::Remind), lit(MenuAct::Remind));
                own.push(opener(row, Submenu::Remind));
            }
            // Copy and media.
            let mut copy = Vec::new();
            let selected = self.selection.as_ref().is_some_and(|selection| selection.message == message.id && selection.head.is_some());
            if !message.text.is_empty() && !message.protected {
                copy.push(item("copy", "icons/copy.svg", (if selected { "Copy selection" } else { "Copy text" }).into(), Some("⌘C"), MenuAct::Copy));
            }
            if self.link_of(&message, cx).is_some() {
                copy.push(item("link", "icons/link.svg", "Copy link".into(), None, MenuAct::Link));
                if self.open.as_ref().is_some_and(|open| open.key.network != Network::Tiny) {
                    copy.push(item("open-in", "icons/external-link.svg", format!("Open in {network}").into(), None, MenuAct::Open));
                }
            }
            if self.saveable_file(&message).is_some() {
                copy.push(item("save-as", "icons/folder-plus.svg", "Save as…".into(), None, MenuAct::SaveAs));
            }
            if self.saveable_gif(&message).is_some() {
                copy.push(item("save-gif", "icons/star.svg", "Save GIF".into(), None, MenuAct::SaveGif));
            }
            if self.favourite_gif_page(&message).is_some() {
                copy.push(item("favourite-gif", "icons/star.svg", "Favourite GIF".into(), None, MenuAct::FavouriteGif));
            }
            if can.translate {
                let label = if self.translations.contains_key(&message.id) { "Show original" } else { "Translate" };
                copy.push(item("translate", "icons/arrow-right-left.svg", label.into(), None, MenuAct::Translate));
            }
            if self.can_translate_chat(cx) {
                copy.push(item("translate-chat", "icons/messages-square.svg", "Translate chat".into(), None, MenuAct::TranslateChat));
            }
            // Status and tools.
            let mut status = Vec::new();
            match self.seen_view_of(&message) {
                Some(SeenView::Line(words)) => status.push(menu_info_row("icons/check-check.svg", words, "").into_any_element()),
                Some(SeenView::List { label, detail }) => {
                    let row = menu_item_more_detail("seen-by", Some("icons/check-check.svg"), label, detail, sub == Some(Submenu::SeenBy), lit(MenuAct::SeenBy));
                    status.push(opener(row, Submenu::SeenBy));
                }
                None => {}
            }
            if can.act {
                status.push(item("unread", "icons/mail.svg", "Mark unread".into(), None, MenuAct::Unread));
                status.push(item("select", "icons/check.svg", "Select".into(), None, MenuAct::Select));
            }
            if !self.message_app_commands(cx).is_empty() {
                let row = menu_item_more("apps", Some("icons/bot.svg"), "Apps", sub == Some(Submenu::Apps)).when(lit(MenuAct::Apps), |row| row.bg(theme::selected()));
                status.push(opener(row, Submenu::Apps));
            }
            // Moderation and danger: always the last group.
            let mut grave = Vec::new();
            if can.report {
                grave.push(danger("report", "icons/triangle-alert.svg", "Report…".into(), MenuAct::Report));
            }
            if can.clear_reactions {
                grave.push(danger("clear-reactions", "icons/trash-2.svg", "Remove all reactions".into(), MenuAct::ClearReactions));
            }
            if can.delete {
                grave.push(
                    menu_item_danger("delete", Some("icons/trash-2.svg"), "Delete…")
                        .when(lit(MenuAct::Delete), |row| row.bg(theme::danger_soft()))
                        .on_click(cx.listener(|this, event: &gpui::ClickEvent, window, cx| {
                            let shift = event.modifiers().shift;
                            this.in_menu_window(window, cx, move |this, window, cx| this.run_act(MenuAct::Delete, shift, window, cx));
                        }))
                        .into_any_element(),
                );
            }
            items = items.children(join_sections(vec![quick_strip, respond, own, copy, status, grave], || menu_separator().into_any_element()));
        }
        let (row_at, menu_at) = (self.sub_anchor.clone(), self.sub_menu.clone());
        let items = items.on_mouse_down_out(cx.listener(move |this, event: &MouseDownEvent, _, cx| {
            let at = event.position;
            let on_sub = row_at.get().is_some_and(|bounds| bounds.contains(&at)) || menu_at.get().is_some_and(|bounds| bounds.contains(&at));
            if !on_sub {
                this.close_menu(cx);
            }
        }));
        let main = shown.popup.placed(
            "message-menu-scroll",
            Place::Pointer(at),
            Layer::Menu,
            window,
            fade_in("message-menu", 120, items),
        );
        if popup {
            return Some(main);
        }
        let submenu = self.submenu_layer(window, cx);
        Some(div().child(main).children(submenu).into_any_element())
    }

    /// Who one reaction came from, where the pointer was: a header with the emoji and how many
    /// reacted, then each person with their picture ("(You)" for me), scrolling past 20, and
    /// "Load more" where the network has more than it sent. A row opens the person's card; a
    /// person the shell does not know yet reads Someone and opens nothing.
    fn reactors_layer(&self, message: &Rc<Message>, reactor: (usize, bool), at: Point<Pixels>,
        window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let (index, burst) = reactor;
        let reaction = message.reactions.get(index)?;
        let open = self.open.as_ref()?;
        let me = open.me.as_str();
        let can_mod = open.key.network == Network::Discord && (open.rights.delete_others || open.moderate);
        let emoji_key = reaction.file.as_ref().map_or_else(|| reaction.emoji.clone(), |file| file.id.clone());
        let total = if burst { reaction.burst } else { reaction.count };
        let asked = reactors_asked(reaction, burst, open.can.reactors);
        let cache_key = (message.id.clone(), emoji_key.clone(), burst);
        let loading = self.reactors_loading.as_ref() == Some(&cache_key);
        // Who is listed: the message's own names, or the answer to asking for them.
        struct One {
            key: Option<protocol::Key>,
            name: String,
            avatar: Option<protocol::MediaFile>,
            me: bool,
        }
        let mut people: Vec<One> = Vec::new();
        let mut more = false;
        let mut fetched = false;
        if !asked && !reaction.who.is_empty() {
            for id in &reaction.who {
                let key = self.person(id);
                let (name, avatar) = key.as_ref().map(|key| self.who(key, cx)).unwrap_or_default();
                people.push(One { key, name, avatar, me: !me.is_empty() && id == me });
            }
        } else if let Some((reactors, kept_back)) = self.fetched_reactors.get(&cache_key) {
            fetched = true;
            more = *kept_back;
            for person in reactors {
                people.push(One { key: Some(person.key.clone()), name: person.name.clone(), avatar: person.avatar.clone(), me: !me.is_empty() && person.key.id == me });
            }
        }
        let slot = can_mod.then_some(crate::gui::components::NO_GLYPH);
        let picture = reaction
            .file
            .as_ref()
            .and_then(|file| file.path.clone().or_else(|| self.known.get(&file.id).cloned()));
        let emoji_face = match picture {
            Some(path) => gpui::img(std::path::PathBuf::from(path)).size(px(18.)).flex_none().into_any_element(),
            None => div().text_size(px(15.)).line_height(px(20.)).child(emoji::display(&reaction.emoji)).into_any_element(),
        };
        let header = div()
            .flex_none()
            .h(px(28.))
            .px(px(8.))
            .flex()
            .items_center()
            .gap(px(6.))
            .when(burst, |row| row.child(div().type_micro().text_color(theme::accent()).child("✦")))
            .child(emoji_face)
            .child(div().type_small().font_weight(theme::SEMIBOLD).text_color(theme::text_soft()).child(total.to_string()));
        let mut list = menu().w(px(248.)).child(header).child(menu_separator());
        let mut rows = div().id("reactors-rows").flex().flex_col().max_h(px(20. * theme::row_height(theme::ROW_ONE))).overflow_y_scroll();
        if people.is_empty() {
            let words = if loading { "Loading…" } else { "No reactions found" };
            rows = rows.child(menu_info_row("icons/smile.svg", words, ""));
        }
        for (ix, one) in people.into_iter().enumerate() {
            let words = match (one.name.is_empty(), one.me) {
                (true, true) => "You".to_owned(),
                (true, false) => "Someone".to_owned(),
                (false, true) => format!("{} (You)", one.name),
                (false, false) => one.name.clone(),
            };
            let picture = one
                .avatar
                .as_ref()
                .and_then(|file| file.path.clone().or_else(|| self.known.get(&file.id).cloned()))
                .map(std::path::PathBuf::from);
            let face = match &one.key {
                Some(key) => Avatar::new(key, &words, 20.),
                None => Avatar::named(&words, 20.),
            }
            .image_at(picture)
            .build();
            let card = one.key.clone();
            let row = menu_person_row(("reactor", ix), face, words, "", false).when_some(card, |row, key| {
                row.on_click(cx.listener(move |this: &mut Pane, _: &gpui::ClickEvent, window, cx| {
                    this.close_menu(cx);
                    let at = window.mouse_position();
                    let _ = this.shell.update(cx, |shell, cx| shell.open_profile(key.clone(), at, cx));
                }))
            });
            match (can_mod, one.key) {
                (true, Some(key)) => {
                    let (mid, em, uid) = (message.id.clone(), emoji_key.clone(), key.id.clone());
                    rows = rows.child(
                        div()
                            .flex()
                            .items_center()
                            .child(div().flex_1().min_w_0().child(row))
                            .child(
                                div()
                                    .id(("reactor-rm", ix))
                                    .px(px(6.))
                                    .py(px(4.))
                                    .rounded(px(theme::R_CONTROL))
                                    .cursor_pointer()
                                    .type_small()
                                    .text_color(theme::text_faint())
                                    .hover(|style| style.text_color(theme::danger()).bg(theme::danger_soft()))
                                    .tooltip(tip("Remove reaction", None))
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.close_menu(cx);
                                        this.clear_reactions(&mid, Some(em.clone()), Some(uid.clone()), cx);
                                    }))
                                    .child("×"),
                            ),
                    );
                }
                _ => rows = rows.child(row),
            }
        }
        if fetched && more {
            rows = if loading {
                rows.child(menu_info_row("icons/smile.svg", "Loading…", ""))
            } else {
                let (mid, em) = (message.id.clone(), emoji_key.clone());
                rows.child(menu_item("reactors-load-more", slot, "Load more", None).on_click(cx.listener(move |this, _, _, cx| {
                    this.load_more_reactors(mid.clone(), em.clone(), burst, cx);
                })))
            };
        }
        list = list.child(rows);
        if can_mod {
            let mid = message.id.clone();
            let em = emoji_key;
            list = list.child(menu_separator()).child(
                menu_item_danger("clear-emoji-reactions", Some("icons/trash-2.svg"), "Remove all of this reaction")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.close_menu(cx);
                        this.clear_reactions(&mid, Some(em.clone()), None, cx);
                    })),
            );
        }
        let list = list.on_mouse_down_out(cx.listener(|this, _, _, cx| this.close_menu(cx)));
        Some(placed(
            "reactors-menu-scroll",
            Place::Pointer(at),
            Layer::Menu,
            window,
            fade_in("reactors-menu", 120, list),
        ))
    }

    /// Earlier wordings of the message whose edited mark was clicked.
    fn revisions_layer(&self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let open = self.revisions.as_ref()?;
        let at = open.at;
        let lines: Vec<String> = if !open.ready {
            vec!["Looking…".to_owned()]
        } else if open.rows.is_empty() {
            vec!["Nothing earlier is kept.".to_owned()]
        } else {
            open.rows.iter().map(|row| super::revision_line(row.at, &row.text)).collect()
        };
        let panel = popover()
            .id("earlier-versions")
            .w(px(280.))
            .max_h(px(280.))
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap(px(6.))
            .children(lines.into_iter().map(|line| div().type_small().text_color(theme::text()).child(line)))
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                this.revisions = None;
                cx.notify();
            }));
        Some(placed("revisions", Place::Pointer(at), Layer::Menu, window, panel))
    }

    // The picker.

    pub(super) fn open_picker(&mut self, message_id: &str, at: Point<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        self.close_picker(cx);
        let custom = self.custom_emoji();
        let (rules, account, space) = (self.rules().cloned(), self.key().map(protocol::Key::account), self.space(cx));
        let picker = cx.new(|cx| Picker::new(custom, rules, account, space, window, cx));
        let listening = cx.subscribe_in(&picker, window, |this, _, event: &PickerEvent, window, cx| {
            let picked = this.picker.as_ref().map(|picking| (picking.message.clone(), picking.burst));
            match (event, picked) {
                (PickerEvent::Picked(emoji), Some((target, burst))) => this.react_toggle_kind(&target, emoji, burst, cx),
                (PickerEvent::OpenUrl(url), _) => this.open_external_link(url, window, cx),
                _ => {}
            }
            // A refresh refetches in place; the picker stays open for it.
            if !matches!(event, PickerEvent::Refreshed) {
                this.close_picker(cx);
                window.focus(&this.focus, cx);
            }
        });
        self.hover = Some(message_id.to_owned());
        self.picker = Some(Picking { message: message_id.to_owned(), at, picker, burst: false, _listening: listening });
        cx.notify();
    }

    fn super_react_toggle(&self, active: bool, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.rules().is_some_and(|rules| rules.burst) {
            return None;
        }
        let bar = div()
            .px(px(10.))
            .py(px(6.))
            .border_b_1()
            .border_color(theme::border())
            .flex()
            .items_center()
            .justify_between()
            .child(div().type_small().text_color(theme::text_soft()).child("Super React"))
            .child(
                div()
                    .id("picker-super-toggle")
                    .h(px(24.))
                    .px(px(10.))
                    .rounded_full()
                    .border_1()
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .cursor_pointer()
                    .type_micro()
                    .font_weight(theme::SEMIBOLD)
                    .when(active, |pill| {
                        let super_color = theme::role_color(0x8b5cf6);
                        pill.bg(theme::tinted_chip(0x8b5cf6, true))
                            .border_color(super_color)
                            .text_color(super_color)
                    })
                    .when(!active, |pill| {
                        pill.bg(theme::raised())
                            .border_color(theme::border())
                            .text_color(theme::text_soft())
                    })
                    .on_click(cx.listener(|this, _, _, cx| {
                        if let Some(picking) = this.picker.as_mut() {
                            picking.burst = !picking.burst;
                            cx.notify();
                        }
                    }))
                    .child(if active { "✦ Super ON" } else { "✦ Super" }),
            );
        Some(bar.into_any_element())
    }

    pub(super) fn close_picker(&mut self, cx: &mut Context<Self>) {
        if self.picker.take().is_some() {
            cx.notify();
        }
    }

    /// The custom emoji this conversation has shown, by `:name:`: what its messages and
    /// reactions carry.
    // CONTRACT: no request lists a Space's custom emoji, so the picker offers the ones the
    // messages held have used, which is where their images are known.
    fn custom_emoji(&self) -> Vec<(String, protocol::MediaFile)> {
        let mut found: Vec<(String, protocol::MediaFile)> = Vec::new();
        let mut add = |name: &str, file: &protocol::MediaFile| {
            if name.starts_with(':') && !found.iter().any(|(held, _)| held == name) {
                let mut file = file.clone();
                file.path = file.path.or_else(|| self.known.get(&file.id).cloned());
                found.push((name.to_owned(), file));
            }
        };
        for message in &self.window.messages {
            for span in &message.spans {
                if let (protocol::Style::Emoji { file }, Some(name)) = (&span.style, message.text.get(span.start as usize..span.end as usize)) {
                    add(name, file);
                }
            }
            for reaction in &message.reactions {
                if let Some(file) = &reaction.file {
                    add(&reaction.emoji, file);
                }
            }
        }
        found
    }

    /// A phone's reaction picker: a sheet the window's width, the emoji grid centred in it.
    fn picker_sheet(&self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        use crate::gui::composer::picker::{sheet_height, sheet_panel, sheet_scrim};
        let picking = self.picker.as_ref()?;
        let (wide, tall) = (f32::from(window.viewport_size().width), sheet_height(window));
        picking.picker.update(cx, |picker, cx| {
            picker.set_width(wide, cx);
            picker.set_height(tall, cx);
        });
        let toggle = self.super_react_toggle(picking.burst, cx);
        let panel = sheet_panel().children(toggle).child(picking.picker.clone());
        let scrim = sheet_scrim(window).on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| this.close_picker(cx))).child(panel);
        Some(deferred(anchored().position(point(px(0.), px(0.))).child(fade_in("picker-sheet", 160, scrim))).priority(Layer::Modal as usize).into_any_element())
    }

    fn picker_layer(&self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let picking = self.picker.as_ref()?;
        let place = Place::Pointer(picking.at);
        let viewport = window.viewport_size();
        let width = emoji::WIDTH.min((f32::from(viewport.width) - 16.).max(200.));
        let room = max_height(
            place,
            (f32::from(viewport.width), f32::from(viewport.height)),
        );
        picking.picker.update(cx, |picker, cx| {
            picker.set_width(width, cx);
            picker.set_height(room.min(emoji::HEIGHT), cx)
        });
        let toggle = self.super_react_toggle(picking.burst, cx);
        let panel = popover()
            .p(px(0.))
            .w(px(width))
            .max_w(px(width))
            .flex()
            .flex_col()
            .children(toggle)
            .child(picking.picker.clone())
            .on_mouse_down_out(cx.listener(|this, _, _, cx| this.close_picker(cx)));
        Some(placed(
            "reaction-picker-scroll",
            place,
            Layer::Popover,
            window,
            fade_in("picker", 120, panel),
        ))
    }

    // The delete dialog.

    fn confirm_layer(&self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let message = self.confirm.as_ref()?;
        let open = self.open.as_ref()?;
        let allowed = self.can(message);
        let network = open.key.network.label();
        let sender = message.shown_sender();
        let heading = if !message.outgoing {
            format!("Delete {sender}'s message?")
        } else {
            "Delete this message?".to_owned()
        };
        let consequence = if allowed.delete_me && !allowed.delete_everyone {
            format!("It is removed on your side only. Other people on {network} still see it.")
        } else if !message.outgoing {
            format!("This removes {sender}'s message for everyone in {}. {network} cannot bring it back.", open.title)
        } else if open.kind.is_direct() {
            format!("It is removed for both of you. {network} cannot bring it back.")
        } else {
            format!("It is removed for everyone in {}. {network} cannot bring it back.", open.title)
        };
        let words = if message.text.is_empty() { "Attachment".to_owned() } else { message.text.clone() };
        let quoted = div()
            .mt(px(12.))
            .p(px(10.))
            .rounded(px(theme::R_CARD))
            .bg(theme::raised())
            .flex()
            .flex_col()
            .gap(px(2.))
            .child(
                div()
                    .flex()
                    .items_baseline()
                    .gap(px(8.))
                    .child(div().type_ui().font_weight(theme::SEMIBOLD).child(sender.to_owned()))
                    .child(div().type_micro().text_color(theme::text_faint()).child(time::clock(message.sent))),
            )
            .child(div().line_clamp(2).type_ui().text_color(theme::text_soft()).child(words));
        let mut buttons = modal_buttons().child(button("cancel", ButtonKind::Secondary, "Cancel").on_click(cx.listener(|this, _, _, cx| {
            this.confirm = None;
            cx.notify();
        })));
        if allowed.delete_me {
            let target_me = message.clone();
            let kind = if allowed.delete_everyone { ButtonKind::Secondary } else { ButtonKind::Danger };
            buttons = buttons.child(button("delete-me", kind, "Delete for me").on_click(cx.listener(move |this, _, _, cx| {
                this.delete_scoped(&target_me, protocol::DeleteScope::Me, cx);
            })));
        }
        if allowed.delete_everyone {
            let target_all = message.clone();
            let label = if allowed.delete_me { "Delete for everyone" } else { "Delete" };
            buttons = buttons.child(button("delete", ButtonKind::Danger, label).on_click(cx.listener(move |this, _, _, cx| {
                this.delete_scoped(&target_all, protocol::DeleteScope::Everyone, cx);
            })));
        }
        let size = window.viewport_size();
        let max_w = (f32::from(size.width) - 32.).max(200.);
        let max_h = (f32::from(size.height) - 32.).max(200.);
        let panel = modal(heading)
            .id("confirm-card")
            .w(px(400.0_f32.min(max_w)))
            .max_w_full()
            .max_h(px(max_h))
            .overflow_y_scroll()
            .child(modal_body(consequence))
            .child(quoted)
            .child(buttons.flex_wrap())
            // A press on the panel is not a press on the scrim behind it.
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());
        let scrim = div()
            .id("confirm")
            .w(size.width)
            .h(size.height)
            .p(px(16.))
            .bg(theme::scrim())
            .occlude()
            .flex()
            .items_center()
            .justify_center()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.confirm = None;
                    cx.notify();
                }),
            )
            .child(fade_in("confirm-panel", 160, panel));
        Some(deferred(anchored().position(point(px(0.), px(0.))).child(scrim)).priority(Layer::Modal as usize).into_any_element())
    }

    /// Opens the Forward / Copy-to conversation picker, loading same-account conversations
    /// from chatd's quick switcher list (`Request::Find`).
    fn open_forward(&mut self, message: Rc<Message>, native: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(from) = self.key().cloned() else {
            return;
        };
        let account = from.account();
        self.forward = Some(Forwarding {
            message,
            native,
            candidates: Vec::new(),
            selected: Vec::new(),
            note: String::new(),
        });
        window.focus(&self.focus, cx);
        cx.notify();
        // A native forward stays on its account. A copy is a new message, so it may go anywhere.
        let request = Request::Find {
            network: native.then_some(from.network),
            query: String::new(),
            limit: protocol::PAGE_LIMIT,
        };
        cx.spawn(async move |this, cx| {
            let answer = cx.background_executor().spawn(async move { ask(&request) }).await;
            if let Ok(Response::Conversations { conversations, .. }) = answer {
                let same_account: Vec<protocol::Conversation> = conversations
                    .into_iter()
                    .filter(|c| (!native || c.key.account() == account) && !c.read_only)
                    .collect();
                let _ = this.update(cx, |this, cx| {
                    if let Some(fwd) = this.forward.as_mut() {
                        fwd.candidates = same_account;
                        cx.notify();
                    }
                });
            }
        })
        .detach();
    }

    fn toggle_forward_target(&mut self, key: protocol::Key, cx: &mut Context<Self>) {
        let Some(fwd) = self.forward.as_mut() else {
            return;
        };
        if let Some(ix) = fwd.selected.iter().position(|k| *k == key) {
            fwd.selected.remove(ix);
        } else if fwd.selected.len() < protocol::FORWARD_LIMIT {
            fwd.selected.push(key);
        }
        cx.notify();
    }

    fn submit_forward(&mut self, cx: &mut Context<Self>) {
        let Some(from) = self.key().cloned() else {
            return;
        };
        let Some(fwd) = self.forward.take() else {
            return;
        };
        cx.notify();
        if fwd.selected.is_empty() {
            return;
        }
        if fwd.native {
            let request = Request::Forward {
                from,
                message_ids: vec![fwd.message.id.clone()],
                to: fwd.selected,
                note: fwd.note,
            };
            cx.spawn(async move |this, cx| {
                let answer = cx.background_executor().spawn(async move { ask(&request) }).await;
                let _ = this.update(cx, |this, cx| match answer {
                    Ok(Response::Forwarded { results }) => {
                        let failed: Vec<String> = results.into_iter().filter_map(|r| r.error).collect();
                        if let Some(first) = failed.first() {
                            this.say(format!("Couldn't forward: {first}"), cx);
                        }
                    }
                    Ok(Response::Error { detail, .. }) => this.say(detail, cx),
                    Err(err) => this.say(crate::client::trouble_words("forward", &err), cx),
                    _ => {}
                });
            })
            .detach();
        } else {
            // "Copy to…" fallback: re-send text and cached on-disk files as a new message per target.
            let files: Vec<protocol::OutgoingFile> = fwd
                .message
                .attachments
                .iter()
                .filter_map(|att| {
                    let path = att.file.path.clone().or_else(|| self.known.get(&att.file.id).cloned())?;
                    Some(protocol::OutgoingFile { path, name: att.name.clone(), ..protocol::OutgoingFile::default() })
                })
                .collect();
            let text = if fwd.note.trim().is_empty() {
                fwd.message.text.clone()
            } else if fwd.message.text.is_empty() {
                fwd.note.trim().to_owned()
            } else {
                format!("{}\n{}", fwd.note.trim(), fwd.message.text)
            };
            let targets = fwd.selected;
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_millis());
            cx.spawn(async move |this, cx| {
                for (ix, target) in targets.into_iter().enumerate() {
                    let req = Request::Send {
                        conversation: target,
                        client_id: format!("copy-{now}-{ix}"),
                        text: text.clone(),
                        reply_to: None,
                        with: protocol::Outgoing { files: files.clone(), ..protocol::Outgoing::default() },
                    };
                    let answer = cx.background_executor().spawn(async move { ask(&req) }).await;
                    if let Ok(Response::Error { detail, .. }) = answer {
                        let _ = this.update(cx, |this, cx| this.say(detail, cx));
                    }
                }
            })
            .detach();
        }
    }

    fn forward_layer(&self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let fwd = self.forward.as_ref()?;
        let heading = if fwd.native { "Forward message" } else { "Copy message to…" };
        let count = fwd.selected.len();
        let action_label = if fwd.native {
            if count > 1 { format!("Forward ({count})") } else { "Forward".to_owned() }
        } else if count > 1 {
            format!("Copy ({count})")
        } else {
            "Copy".to_owned()
        };
        let rows = fwd.candidates.iter().map(|conv| {
            let key = conv.key.clone();
            let picked = fwd.selected.contains(&key);
            let title = if conv.title.is_empty() { conv.key.id.clone() } else { conv.title.clone() };
            // A copy lists every account, so each row says which network it is on.
            let title = if fwd.native { title } else { format!("{title} · {}", conv.key.network.label()) };
            div()
                .id(ElementId::Name(format!("fwd-{}-{}-{}", conv.key.network.label(), conv.key.account, conv.key.id).into()))
                .px(px(10.))
                .py(px(6.))
                .rounded(px(theme::R_CONTROL))
                .flex()
                .items_center()
                .justify_between()
                .cursor_pointer()
                .when(picked, |d| d.bg(theme::selected()))
                .hover(|s| s.bg(theme::hover()))
                .child(div().min_w_0().truncate().type_ui().text_color(theme::text()).child(title))
                .when(picked, |d| d.child(div().type_micro().text_color(theme::accent_text()).child("Selected")))
                .on_click(cx.listener(move |this, _, _, cx| this.toggle_forward_target(key.clone(), cx)))
        });
        let size = window.viewport_size();
        let max_w = (f32::from(size.width) - 32.).max(200.);
        let max_h = (f32::from(size.height) - 32.).max(200.);
        let panel = modal(heading)
            .id("forward-card")
            .w(px(400.0_f32.min(max_w)))
            .max_w_full()
            .max_h(px(max_h))
            .overflow_y_scroll()
            .child(modal_body(format!(
                "Choose up to {} conversations{}.",
                protocol::FORWARD_LIMIT,
                if fwd.native { " on this account" } else { "" }
            )))
            .child(
                div()
                    .id("forward-candidates")
                    .mt(px(8.))
                    .max_h(px(260.))
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .children(rows),
            )
            .child(
                modal_buttons()
                    .flex_wrap()
                    .child(button("forward-cancel", ButtonKind::Secondary, "Cancel").on_click(cx.listener(|this, _, _, cx| {
                        this.forward = None;
                        cx.notify();
                    })))
                    .child(
                        button("forward-go", ButtonKind::Primary, action_label)
                            .when(count > 0, |b| b.on_click(cx.listener(|this, _, _, cx| this.submit_forward(cx)))),
                    ),
            )
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());
        let scrim = div()
            .id("forward-scrim")
            .w(size.width)
            .h(size.height)
            .p(px(16.))
            .bg(theme::scrim())
            .occlude()
            .flex()
            .items_center()
            .justify_center()
            .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| {
                this.forward = None;
                cx.notify();
            }))
            .child(fade_in("forward-panel", 160, panel));
        Some(deferred(anchored().position(point(px(0.), px(0.))).child(scrim)).priority(Layer::Modal as usize).into_any_element())
    }

    /// Opens the Follow announcement channel picker, loading channels across the account's
    /// servers where this account has `ConversationRights::manage_webhooks`.
    pub(super) fn open_follow(
        &mut self,
        source: protocol::Key,
        source_title: String,
        spaces: Vec<protocol::Space>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.follow = Some(Following {
            source: source.clone(),
            source_title,
            candidates: Vec::new(),
            selected: None,
            loading: true,
        });
        window.focus(&self.focus, cx);
        cx.notify();
        cx.spawn(async move |this, cx| {
            let candidates: Vec<(String, protocol::Conversation)> = cx
                .background_executor()
                .spawn(async move {
                    let mut out = Vec::new();
                    for space in spaces {
                        let req = Request::Tree {
                            space: space.key.clone(),
                            offset: 0,
                            limit: 500,
                            peek: false,
                        };
                        if let Ok(Response::Tree { conversations, .. }) = ask(&req) {
                            for conv in conversations {
                                if conv.rights.manage_webhooks
                                    && conv.key != source
                                    && matches!(
                                        conv.kind,
                                        ConversationKind::Channel | ConversationKind::Announcement
                                    )
                                {
                                    out.push((space.name.clone(), conv));
                                }
                            }
                        }
                    }
                    out
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Some(follow) = this.follow.as_mut() {
                    follow.candidates = candidates;
                    follow.loading = false;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn submit_follow(&mut self, cx: &mut Context<Self>) {
        let Some(follow) = self.follow.take() else {
            return;
        };
        cx.notify();
        let Some(into) = follow.selected else {
            return;
        };
        let target_label = follow
            .candidates
            .iter()
            .find(|(_, c)| c.key == into)
            .map(|(space, c)| {
                if space.is_empty() {
                    format!("#{}", c.title)
                } else {
                    format!("#{} ({space})", c.title)
                }
            })
            .unwrap_or_else(|| into.id.clone());
        let request = Request::Follow {
            conversation: follow.source,
            into,
        };
        cx.spawn(async move |this, cx| {
            let answer = cx.background_executor().spawn(async move { ask(&request) }).await;
            let _ = this.update(cx, |this, cx| match answer {
                Ok(Response::Ok) => {
                    let _ = this.shell.update(cx, |shell, cx| {
                        shell.toast(
                            Some(("icons/check.svg", theme::text_soft())),
                            format!("Following in {target_label}"),
                            cx,
                        );
                    });
                }
                Ok(Response::Error { detail, .. }) => this.say(format!("Couldn't follow: {detail}"), cx),
                Err(err) => this.say(format!("Couldn't follow: {}", crate::client::trouble_words("follow", &err)), cx),
                _ => {}
            });
        })
        .detach();
    }

    fn follow_layer(&self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let follow = self.follow.as_ref()?;
        let selected_label = follow.selected.as_ref().and_then(|sel| {
            follow.candidates.iter().find(|(_, c)| &c.key == sel).map(|(space, c)| {
                if space.is_empty() {
                    format!("#{}", c.title)
                } else {
                    format!("#{} in {space}", c.title)
                }
            })
        });
        let body = match &selected_label {
            Some(target) => format!(
                "Follow #{} into {target}? This creates a webhook in the target server.",
                follow.source_title
            ),
            None => format!(
                "Choose a channel where you have Manage Webhooks to receive posts from #{}.",
                follow.source_title
            ),
        };
        let list_el = if follow.loading {
            div()
                .py(px(12.))
                .type_ui()
                .text_color(theme::text_faint())
                .child("Loading channels…")
                .into_any_element()
        } else if follow.candidates.is_empty() {
            div()
                .py(px(12.))
                .type_ui()
                .text_color(theme::text_faint())
                .child("No channels where you have Manage Webhooks.")
                .into_any_element()
        } else {
            let rows = follow.candidates.iter().take(60).map(|(space, conv)| {
                let key = conv.key.clone();
                let picked = follow.selected.as_ref() == Some(&key);
                let title = if conv.title.is_empty() { conv.key.id.clone() } else { conv.title.clone() };
                let label = if space.is_empty() { format!("#{title}") } else { format!("#{title} · {space}") };
                div()
                    .id(ElementId::Name(format!("follow-{}", conv.key.id).into()))
                    .px(px(10.))
                    .py(px(6.))
                    .rounded(px(theme::R_CONTROL))
                    .flex()
                    .items_center()
                    .justify_between()
                    .cursor_pointer()
                    .when(picked, |d| d.bg(theme::selected()))
                    .hover(|s| s.bg(theme::hover()))
                    .child(div().min_w_0().truncate().type_ui().text_color(theme::text()).child(label))
                    .when(picked, |d| d.child(div().type_micro().text_color(theme::accent_text()).child("Selected")))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(f) = this.follow.as_mut() {
                            f.selected = Some(key.clone());
                            cx.notify();
                        }
                    }))
            });
            div()
                .id("follow-candidates")
                .mt(px(8.))
                .max_h(px(260.))
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .gap(px(2.))
                .children(rows)
                .into_any_element()
        };
        let can_confirm = follow.selected.is_some();
        let size = window.viewport_size();
        let max_w = (f32::from(size.width) - 32.).max(200.);
        let max_h = (f32::from(size.height) - 32.).max(200.);
        let panel = modal(format!("Follow #{}", follow.source_title))
            .id("follow-card")
            .w(px(420.0_f32.min(max_w)))
            .max_w_full()
            .max_h(px(max_h))
            .overflow_y_scroll()
            .child(modal_body(body))
            .child(list_el)
            .child(
                modal_buttons()
                    .flex_wrap()
                    .child(button("follow-cancel", ButtonKind::Secondary, "Cancel").on_click(cx.listener(|this, _, _, cx| {
                        this.follow = None;
                        cx.notify();
                    })))
                    .child(
                        button("follow-confirm", ButtonKind::Primary, "Follow")
                            .when(!can_confirm, |b| b.opacity(0.45).cursor_default())
                            .when(can_confirm, |b| b.on_click(cx.listener(|this, _, _, cx| this.submit_follow(cx)))),
                    ),
            )
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());
        let scrim = div()
            .id("follow-scrim")
            .w(size.width)
            .h(size.height)
            .p(px(16.))
            .bg(theme::scrim())
            .occlude()
            .flex()
            .items_center()
            .justify_center()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.follow = None;
                    cx.notify();
                }),
            )
            .child(fade_in("follow-panel", 160, panel));
        Some(deferred(anchored().position(point(px(0.), px(0.))).child(scrim)).priority(Layer::Modal as usize).into_any_element())
    }

    fn select_menu_layer(&self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let open = self.open_select.as_ref()?;
        let multi = open.max_values > 1 || open.element_type.starts_with("multi_");
        let max_w = (f32::from(window.viewport_size().width) - 16.).max(180.);
        let mut list = menu().w(px(260.0_f32.min(max_w)));
        for (ix, opt) in open.options.iter().enumerate() {
            let active = if multi {
                open.multi_selected.iter().any(|v| v == &opt.value)
            } else {
                open.selected.as_deref() == Some(opt.value.as_str())
            };
            let conversation = open.conversation.clone();
            let msg_id = open.message_id.clone();
            let block_id = open.block_id.clone();
            let action_id = open.action_id.clone();
            let element_type = open.element_type.clone();
            let val = opt.value.clone();
            let confirm = open.confirm.clone();
            let mut row = div()
                .id(SharedString::from(format!("ctrl-opt-{ix}")))
                .px(px(10.))
                .py(px(6.))
                .rounded(px(theme::R_CONTROL))
                .cursor_pointer()
                .when(active, |d| d.bg(theme::selected()))
                .hover(|s| s.bg(theme::hover()))
                .flex()
                .flex_col()
                .gap(px(2.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .child(if active {
                            crate::gui::components::glyph("icons/check.svg", 13., theme::accent_text()).into_any_element()
                        } else {
                            div().size(px(13.)).flex_none().into_any_element()
                        })
                        .child(div().flex_1().min_w_0().truncate().type_small().text_color(theme::text()).child(opt.label.clone())),
                );
            if !opt.description.is_empty() {
                row = row.child(
                    div()
                        .type_micro()
                        .text_color(theme::text_soft())
                        .child(opt.description.clone()),
                );
            }
            if multi {
                let max = if open.max_values > 0 { open.max_values as usize } else { usize::MAX };
                row = row.on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    if let Some(open) = this.open_select.as_mut() {
                        if open.multi_selected.iter().any(|v| v == &val) {
                            open.multi_selected.retain(|v| v != &val);
                        } else if open.multi_selected.len() < max {
                            open.multi_selected.push(val.clone());
                        }
                        cx.notify();
                    }
                }));
            } else {
                row = row.on_click(cx.listener(move |this, _, window, cx| {
                    this.trigger_control(
                        conversation.clone(),
                        msg_id.clone(),
                        block_id.clone(),
                        action_id.clone(),
                        element_type.clone(),
                        val.clone(),
                        vec![val.clone()],
                        confirm.clone(),
                        window,
                        cx,
                    );
                }));
            }
            list = list.child(row);
        }
        if multi {
            let min = open.min_values as usize;
            let count = open.multi_selected.len();
            let can_submit = count >= min && (min == 0 || count > 0);
            let conversation = open.conversation.clone();
            let msg_id = open.message_id.clone();
            let block_id = open.block_id.clone();
            let action_id = open.action_id.clone();
            let element_type = open.element_type.clone();
            let values = open.multi_selected.clone();
            let confirm = open.confirm.clone();
            list = list.child(menu_separator()).child(
                div()
                    .px(px(6.))
                    .py(px(4.))
                    .flex()
                    .justify_end()
                    .child(
                        button(
                            "ctrl-multi-apply",
                            ButtonKind::Primary,
                            if count == 0 { "Apply".to_owned() } else { format!("Apply ({count})") },
                        )
                        .when(!can_submit, |b| b.opacity(0.5))
                        .when(can_submit, |b| {
                            b.on_click(cx.listener(move |this, _, window, cx| {
                                let first = values.first().cloned().unwrap_or_default();
                                this.trigger_control(
                                    conversation.clone(),
                                    msg_id.clone(),
                                    block_id.clone(),
                                    action_id.clone(),
                                    element_type.clone(),
                                    first,
                                    values.clone(),
                                    confirm.clone(),
                                    window,
                                    cx,
                                );
                            }))
                        }),
                    ),
            );
        }
        let list = list.on_mouse_down_out(cx.listener(|this, _, _, cx| {
            this.open_select = None;
            cx.notify();
        }));
        Some(placed(
            "control-select-menu",
            Place::Pointer(open.at),
            Layer::Menu,
            window,
            fade_in("control-select", 120, list),
        ))
    }

    fn interaction_modal_layer(&self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let active = self.interaction_modal.as_ref()?;
        let title = if active.modal.title.is_empty() {
            "Form".to_owned()
        } else {
            active.modal.title.clone()
        };
        let mut fields_col = div().flex().flex_col().gap(px(10.)).pt(px(4.));
        for (field, input) in active.modal.fields.iter().zip(&active.inputs) {
            let label = if field.required {
                format!("{} *", field.label)
            } else {
                field.label.clone()
            };
            let box_el = div()
                .rounded(px(theme::R_CONTROL))
                .bg(theme::canvas())
                .border_1()
                .border_color(super::tokens::border_strong())
                .px(px(8.))
                .py(px(6.))
                .when(field.multiline, |d| d.min_h(px(72.)))
                .child(input.clone());
            fields_col = fields_col.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .child(div().type_small().font_weight(theme::MEDIUM).text_color(theme::text_soft()).child(label))
                    .child(box_el),
            );
        }
        let error_line = active.error.as_ref().map(|err| {
            div()
                .pt(px(6.))
                .type_small()
                .text_color(theme::danger())
                .child(err.clone())
        });
        let size = window.viewport_size();
        let max_w = (f32::from(size.width) - 32.).max(200.);
        let max_h = (f32::from(size.height) - 32.).max(200.);
        let submitting = active.submitting;
        let panel = modal(title)
            .id("interaction-modal-card")
            .w(px(440.0_f32.min(max_w)))
            .max_w_full()
            .max_h(px(max_h))
            .overflow_y_scroll()
            .child(fields_col)
            .children(error_line)
            .child(
                modal_buttons()
                    .flex_wrap()
                    .child(button("interaction-modal-cancel", ButtonKind::Secondary, "Cancel").on_click(cx.listener(|this, _, _, cx| {
                        this.interaction_modal = None;
                        cx.notify();
                    })))
                    .child(
                        button(
                            "interaction-modal-submit",
                            ButtonKind::Primary,
                            if submitting { "Submitting…" } else { "Submit" },
                        )
                        .when(submitting, |b| b.opacity(0.6))
                        .when(!submitting, |b| {
                            b.on_click(cx.listener(|this, _, _, cx| {
                                this.submit_modal(cx);
                            }))
                        }),
                    ),
            )
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());
        let scrim = div()
            .id("interaction-modal-scrim")
            .w(size.width)
            .h(size.height)
            .p(px(16.))
            .bg(theme::scrim())
            .occlude()
            .flex()
            .items_center()
            .justify_center()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.interaction_modal = None;
                    cx.notify();
                }),
            )
            .child(fade_in("interaction-modal-panel", 160, panel));
        Some(deferred(anchored().position(point(px(0.), px(0.))).child(scrim)).priority(Layer::Modal as usize).into_any_element())
    }

    fn action_confirm_layer(&self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let pending = self.action_confirm.as_ref()?;
        let title = if pending.confirm.title.is_empty() {
            "Confirm action".to_owned()
        } else {
            pending.confirm.title.clone()
        };
        let body = pending.confirm.text.clone();
        let deny = if pending.confirm.deny.is_empty() { "Cancel".to_owned() } else { pending.confirm.deny.clone() };
        let ok = if pending.confirm.confirm.is_empty() { "Confirm".to_owned() } else { pending.confirm.confirm.clone() };
        let to_run = pending.clone();
        let size = window.viewport_size();
        let max_w = (f32::from(size.width) - 32.).max(200.);
        let max_h = (f32::from(size.height) - 32.).max(200.);
        let panel = modal(title)
            .id("action-confirm-card")
            .w(px(400.0_f32.min(max_w)))
            .max_w_full()
            .max_h(px(max_h))
            .overflow_y_scroll()
            .when(!body.is_empty(), |m| m.child(modal_body(body)))
            .child(
                modal_buttons()
                    .flex_wrap()
                    .child(button("ctrl-confirm-cancel", ButtonKind::Secondary, deny).on_click(cx.listener(|this, _, _, cx| {
                        this.action_confirm = None;
                        cx.notify();
                    })))
                    .child(button("ctrl-confirm-ok", ButtonKind::Primary, ok).on_click(cx.listener(move |this, _, window, cx| {
                        this.action_confirm = None;
                        if let Some(url) = &to_run.open_url {
                            if this.key() == Some(&to_run.conversation) {
                                if super::links::telegram_app_link(url) {
                                    cx.open_url(url);
                                } else {
                                    this.open_external_link(url, window, cx);
                                }
                            }
                            cx.notify();
                        } else {
                            this.execute_control(
                                to_run.conversation.clone(),
                                to_run.message_id.clone(),
                                to_run.block_id.clone(),
                                to_run.action_id.clone(),
                                to_run.element_type.clone(),
                                to_run.value.clone(),
                                to_run.values.clone(),
                                window,
                                cx,
                            );
                        }
                    }))),
            )
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());
        let scrim = div()
            .id("action-confirm-scrim")
            .w(size.width)
            .h(size.height)
            .p(px(16.))
            .bg(theme::scrim())
            .occlude()
            .flex()
            .items_center()
            .justify_center()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.action_confirm = None;
                    cx.notify();
                }),
            )
            .child(fade_in("action-confirm-panel", 160, panel));
        Some(deferred(anchored().position(point(px(0.), px(0.))).child(scrim)).priority(Layer::Modal as usize).into_any_element())
    }

    fn paid_react_layer(&self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let dialog = self.paid_react.as_ref()?;
        let balance_line = if dialog.loading_balance {
            "Checking your Telegram Stars balance…".to_owned()
        } else if let Some(bal) = dialog.balance {
            format!("Your balance: {bal} ⭐")
        } else {
            "Balance unavailable (Telegram will verify before spending).".to_owned()
        };
        let presets: &[u32] = &[1, 5, 10, 50];
        let mut preset_row = div().mt(px(10.)).flex().items_center().gap(px(6.));
        for &n in presets {
            let active = dialog.count == n;
            preset_row = preset_row.child(
                button(
                    ("paid-star-count", n as usize),
                    if active { ButtonKind::Primary } else { ButtonKind::Secondary },
                    format!("{n} ⭐"),
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(d) = &mut this.paid_react {
                        d.count = n;
                        cx.notify();
                    }
                })),
            );
        }
        let anon_label = if dialog.anonymous { "☑ Send anonymously (hidden from top senders)" } else { "☐ Send anonymously (hidden from top senders)" };
        let anon_row = div()
            .id("paid-star-anon")
            .mt(px(10.))
            .type_small()
            .text_color(theme::text_soft())
            .cursor_pointer()
            .on_click(cx.listener(|this, _, _, cx| {
                if let Some(d) = &mut this.paid_react {
                    d.anonymous = !d.anonymous;
                    cx.notify();
                }
            }))
            .child(anon_label);
        let mut buttons = modal_buttons().child(button("paid-star-cancel", ButtonKind::Secondary, "Cancel").on_click(cx.listener(|this, _, _, cx| {
            this.paid_react = None;
            cx.notify();
        })));
        if dialog.already_mine {
            buttons = buttons.child(button("paid-star-privacy", ButtonKind::Secondary, "Save privacy").on_click(cx.listener(|this, _, _, cx| {
                this.toggle_paid_react_privacy(cx);
            })));
        }
        let send_label = if dialog.sending { "Sending…".to_owned() } else { format!("Send {} ⭐", dialog.count) };
        buttons = buttons.child(button("paid-star-confirm", ButtonKind::Primary, send_label).on_click(cx.listener(|this, _, _, cx| {
            this.confirm_paid_react(cx);
        })));
        let size = window.viewport_size();
        let max_w = (f32::from(size.width) - 32.).max(200.);
        let max_h = (f32::from(size.height) - 32.).max(200.);
        let panel = modal("Send Star reaction?")
            .id("paid-star-card")
            .w(px(400.0_f32.min(max_w)))
            .max_w_full()
            .max_h(px(max_h))
            .overflow_y_scroll()
            .child(modal_body(format!(
                "This spends {} Telegram Star{} on this post. {}",
                dialog.count,
                if dialog.count == 1 { "" } else { "s" },
                balance_line,
            )))
            .child(preset_row.flex_wrap())
            .child(anon_row)
            .child(buttons.flex_wrap())
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());
        let scrim = div()
            .id("paid-star-scrim")
            .w(size.width)
            .h(size.height)
            .p(px(16.))
            .bg(theme::scrim())
            .occlude()
            .flex()
            .items_center()
            .justify_center()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.paid_react = None;
                    cx.notify();
                }),
            )
            .child(fade_in("paid-star-panel", 160, panel));
        Some(deferred(anchored().position(point(px(0.), px(0.))).child(scrim)).priority(Layer::Modal as usize).into_any_element())
    }

    fn action_result_layer(&self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let result = self.action_result.as_ref()?;
        let title = if result.title.is_empty() { "Details".to_owned() } else { result.title.clone() };
        let body = result.text.clone();
        let fields = result.fields.clone();
        let url = result.url.clone();
        let url_label = if result.url_label.is_empty() { "Open".to_owned() } else { result.url_label.clone() };
        let follow = (!result.follow_action.is_empty()).then(|| (result.follow_action.clone(), result.follow_value.clone()));
        let origin = self.action_origin.clone();
        let size = window.viewport_size();
        let max_w = (f32::from(size.width) - 32.).max(200.);
        let max_h = (f32::from(size.height) - 32.).max(200.);
        let field_rows = (!fields.is_empty()).then(|| {
            div().mt(px(8.)).flex().flex_col().gap(px(4.)).children(fields.into_iter().map(|(label, value)| {
                div()
                    .flex()
                    .gap(px(8.))
                    .child(div().w(px(96.)).flex_none().type_small().text_color(theme::text_faint()).child(label))
                    .child(div().flex_1().min_w_0().type_small().text_color(theme::text()).child(value))
            }))
        });
        let open = url.clone();
        let panel = modal(title)
            .id("action-result-card")
            .w(px(400.0_f32.min(max_w)))
            .max_w_full()
            .max_h(px(max_h))
            .overflow_y_scroll()
            .when(!body.is_empty(), |m| m.child(modal_body(body)))
            .children(field_rows)
            .child(
                modal_buttons()
                    .flex_wrap()
                    .child(button("action-result-close", ButtonKind::Secondary, "Close").on_click(cx.listener(|this, _, _, cx| {
                        this.action_result = None;
                        this.action_origin = None;
                        cx.notify();
                    })))
                    .when(follow.is_some() && origin.is_some(), |row| {
                        let Some((action_id, value)) = follow.clone() else {
                            return row;
                        };
                        let Some((conversation, message_id)) = origin.clone() else {
                            return row;
                        };
                        row.child(button("action-result-allow", ButtonKind::Primary, "Allow").on_click(cx.listener(
                            move |this, _, window, cx| {
                                this.action_result = None;
                                this.action_origin = None;
                                this.execute_control(
                                    conversation.clone(),
                                    message_id.clone(),
                                    String::new(),
                                    action_id.clone(),
                                    "telegram_login".to_owned(),
                                    value.clone(),
                                    Vec::new(),
                                    window,
                                    cx,
                                );
                            },
                        )))
                    })
                    .when(open.is_some() && follow.is_none(), |row| {
                        let target = open.clone().unwrap_or_default();
                        row.child(button("action-result-open", ButtonKind::Primary, url_label.clone()).on_click(
                            cx.listener(move |this, _, window, cx| {
                                this.action_result = None;
                                this.action_origin = None;
                                this.open_external_link(&target, window, cx);
                            }),
                        ))
                    }),
            )
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());
        let scrim = div()
            .id("action-result-scrim")
            .w(size.width)
            .h(size.height)
            .p(px(16.))
            .bg(theme::scrim())
            .occlude()
            .flex()
            .items_center()
            .justify_center()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.action_result = None;
                    this.action_origin = None;
                    cx.notify();
                }),
            )
            .child(fade_in("action-result-panel", 160, panel));
        Some(deferred(anchored().position(point(px(0.), px(0.))).child(scrim)).priority(Layer::Modal as usize).into_any_element())
    }

    pub(super) fn action_layers(&self, window: &mut Window, cx: &mut Context<Self>) -> Vec<AnyElement> {
        if crate::gui::phone::active() {
            return [
                self.menu_sheet(window, cx),
                self.select_menu_layer(window, cx),
                self.revisions_layer(window, cx),
                self.picker_sheet(window, cx),
                self.confirm_layer(window, cx),
                self.paid_react_layer(window, cx),
                self.action_confirm_layer(window, cx),
                self.interaction_modal_layer(window, cx),
                self.action_result_layer(window, cx),
                self.bulk_confirm_layer(window, cx),
                self.forward_layer(window, cx),
                self.follow_layer(window, cx),
                self.link_layer(window, cx),
            ]
            .into_iter()
            .flatten()
            .collect();
        }
        [
            self.menu_layer(window, cx),
            self.select_menu_layer(window, cx),
            self.revisions_layer(window, cx),
            self.picker_layer(window, cx),
            self.confirm_layer(window, cx),
            self.paid_react_layer(window, cx),
            self.action_confirm_layer(window, cx),
            self.interaction_modal_layer(window, cx),
            self.action_result_layer(window, cx),
            self.bulk_confirm_layer(window, cx),
            self.forward_layer(window, cx),
            self.follow_layer(window, cx),
            self.link_layer(window, cx),
        ]
        .into_iter()
        .flatten()
        .collect()
    }

    pub(super) fn toggle_selected_row(&mut self, id: &str, shift: bool, cx: &mut Context<Self>) {
        if shift {
            let ordered: Vec<&str> = self.window.messages.iter().map(|m| m.id.as_str()).collect();
            self.multi_select.toggle_range(&ordered, id);
        } else {
            self.multi_select.toggle(id);
        }
        if self.multi_select.count() == 0 {
            self.multi_select.clear();
        }
        cx.notify();
    }

    fn selected_messages(&self) -> Vec<&Message> {
        self.window
            .messages
            .iter()
            .filter(|m| self.multi_select.contains(&m.id))
            .map(Rc::as_ref)
            .collect()
    }

    pub(super) fn copy_selected(&mut self, cx: &mut Context<Self>) {
        let mut msgs = self.selected_messages();
        msgs.retain(|message| !message.protected);
        if msgs.is_empty() {
            return;
        }
        let text = format_selected_messages(&msgs);
        let count = msgs.len();
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.multi_select.clear();
        let _ = self.shell.update(cx, |shell, cx| {
            shell.toast(Some(("icons/check.svg", theme::text_soft())), format!("Copied {count} messages"), cx);
        });
        cx.notify();
    }

    pub(super) fn delete_selected_confirmed(&mut self, cx: &mut Context<Self>) {
        let Some(open) = self.open.as_ref() else {
            return;
        };
        let conversation = open.key.clone();
        let kind = open.kind;
        let caps = open.can;
        let rights = self.effective_rights();
        let targets: Vec<(String, protocol::DeleteScope)> = deletable_selected(
            &self.selected_messages(),
            conversation.network,
            &caps,
            kind,
            self.is_thread(),
            rights,
        )
        .into_iter()
        .map(|(m, scope)| (m.id.clone(), scope))
        .collect();
        self.multi_select.clear();
        cx.notify();
        if targets.is_empty() {
            return;
        }
        // Batch deletes by scope so networks like Telegram delete all selected messages in one RPC.
        let mut everyone: Vec<String> = Vec::new();
        let mut me_only: Vec<String> = Vec::new();
        for (message_id, scope) in targets {
            match scope {
                protocol::DeleteScope::Everyone => everyone.push(message_id),
                protocol::DeleteScope::Me => me_only.push(message_id),
            }
        }
        cx.spawn(async move |_, cx| {
            for (scope, ids) in [(protocol::DeleteScope::Everyone, everyone), (protocol::DeleteScope::Me, me_only)] {
                if ids.is_empty() {
                    continue;
                }
                for chunk in ids.chunks(100) {
                    let req = Request::DeleteMany {
                        conversation: conversation.clone(),
                        message_ids: chunk.to_vec(),
                        scope,
                    };
                    let _ = cx.background_executor().spawn(async move { crate::client::ask(&req) }).await;
                }
            }
        })
        .detach();
    }

    pub(super) fn selection_bar(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.multi_select.active {
            return None;
        }
        let open = self.open.as_ref()?;
        let count = self.multi_select.count();
        let deletable = deletable_selected(
            &self.selected_messages(),
            open.key.network,
            &open.can,
            open.kind,
            self.is_thread(),
            self.effective_rights(),
        )
        .len();
        let mut bar = div()
            .id("selection-bar")
            .absolute()
            .left(px(12.))
            .right(px(12.))
            .bottom(px(12.))
            .px(px(12.))
            .py(px(8.))
            .rounded(px(theme::R_CARD))
            .bg(theme::overlay())
            .border_1()
            .border_color(super::tokens::border_strong())
            .shadow(theme::shadow_popover())
            .flex()
            .items_center()
            .gap(px(8.))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(div().flex_1().type_ui().font_weight(theme::SEMIBOLD).child(format!("{count} selected")))
            .child(
                button("sel-copy", ButtonKind::Secondary, "Copy")
                    .h(px(28.))
                    .px(px(10.))
                    .on_click(cx.listener(|this, _, _, cx| this.copy_selected(cx))),
            );
        if deletable > 0 {
            bar = bar.child(
                button("sel-delete", ButtonKind::Danger, format!("Delete ({deletable})"))
                    .h(px(28.))
                    .px(px(10.))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.multi_select.confirm_delete = true;
                        cx.notify();
                    })),
            );
        }
        bar = bar.child(
            button("sel-cancel", ButtonKind::Ghost, "Cancel")
                .h(px(28.))
                .px(px(8.))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.multi_select.clear();
                    cx.notify();
                })),
        );
        Some(bar.into_any_element())
    }

    fn bulk_confirm_layer(&self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.multi_select.confirm_delete {
            return None;
        }
        let open = self.open.as_ref()?;
        let deletable = deletable_selected(
            &self.selected_messages(),
            open.key.network,
            &open.can,
            open.kind,
            self.is_thread(),
            self.effective_rights(),
        )
        .len();
        if deletable == 0 {
            return None;
        }
        let size = window.viewport_size();
        let max_w = (f32::from(size.width) - 32.).max(200.);
        let max_h = (f32::from(size.height) - 32.).max(200.);
        let panel = modal(format!("Delete {deletable} messages?"))
            .id("bulk-confirm-card")
            .w(px(400.0_f32.min(max_w)))
            .max_w_full()
            .max_h(px(max_h))
            .overflow_y_scroll()
            .child(modal_body(format!("This removes {deletable} selected messages. This cannot be undone.")))
            .child(
                modal_buttons()
                    .flex_wrap()
                    .child(button("bulk-cancel", ButtonKind::Secondary, "Cancel").on_click(cx.listener(|this, _, _, cx| {
                        this.multi_select.confirm_delete = false;
                        cx.notify();
                    })))
                    .child(button("bulk-delete", ButtonKind::Danger, format!("Delete {deletable}")).on_click(cx.listener(|this, _, _, cx| {
                        this.delete_selected_confirmed(cx);
                    }))),
            )
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());
        let scrim = div()
            .id("bulk-confirm")
            .w(size.width)
            .h(size.height)
            .p(px(16.))
            .bg(theme::scrim())
            .occlude()
            .flex()
            .items_center()
            .justify_center()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.multi_select.confirm_delete = false;
                    cx.notify();
                }),
            )
            .child(fade_in("bulk-confirm-panel", 160, panel));
        Some(deferred(anchored().position(point(px(0.), px(0.))).child(scrim)).priority(Layer::Modal as usize).into_any_element())
    }

    /// Keys for whatever floats over the messages. True when the key was theirs.
    /// A menu takes Up, Down, Enter and Escape. Anything else, including Copy, is left alone.
    pub(super) fn action_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let key = event.keystroke.key.as_str();
        if self.link_key(event, cx) {
            return true;
        }
        if key == "escape" && self.open_select.is_some() {
            self.open_select = None;
            cx.notify();
            return true;
        }
        if key == "escape" && self.interaction_modal.is_some() {
            self.interaction_modal = None;
            cx.notify();
            return true;
        }
        if key == "escape" && self.action_confirm.is_some() {
            self.action_confirm = None;
            cx.notify();
            return true;
        }
        if key == "escape" && self.forward.is_some() {
            self.forward = None;
            cx.notify();
            return true;
        }
        if key == "escape" && self.follow.is_some() {
            self.follow = None;
            cx.notify();
            return true;
        }
        if key == "escape" && self.multi_select.confirm_delete {
            self.multi_select.confirm_delete = false;
            cx.notify();
            return true;
        }
        if key == "escape" && self.multi_select.active {
            self.multi_select.clear();
            cx.notify();
            return true;
        }
        if key == "escape" && self.revisions.is_some() {
            self.revisions = None;
            cx.notify();
            return true;
        }
        if let Some(message) = self.confirm.clone() {
            match key {
                "enter" => self.delete(&message, true, window, cx),
                "escape" => {
                    self.confirm = None;
                    cx.notify();
                }
                _ => {}
            }
            return true;
        }
        if self.menu.is_some() {
            let bare = !event.keystroke.modifiers.modified();
            let sub_open = self.menu.as_ref().is_some_and(|menu| menu.sub.is_some());
            let lit = self.menu_state(cx).and_then(|(acts, cursor)| acts.get(cursor).copied());
            match key {
                // A list beside the menu closes first; the menu on the next press.
                "escape" if sub_open => {
                    self.hide_sub(cx);
                    return true;
                }
                "escape" => {
                    let focus_before = self.menu.as_ref().and_then(|menu| menu.focus_before.clone());
                    self.close_menu(cx);
                    self.close_picker(cx);
                    if let Some(focus_before) = focus_before {
                        window.focus(&focus_before, cx);
                    }
                    return true;
                }
                "left" if bare && sub_open => {
                    self.hide_sub(cx);
                    return true;
                }
                "up" | "down" if bare && sub_open => {
                    let len = self.sub_len(cx);
                    if let Some(menu) = self.menu.as_mut() {
                        menu.sub_cursor = menu_step(len, menu.sub_cursor, key == "down");
                    }
                    cx.notify();
                    return true;
                }
                "enter" if bare && sub_open => {
                    let at = self.menu.as_ref().map_or(0, |menu| menu.sub_cursor);
                    self.run_sub(at, window, cx);
                    return true;
                }
                "right" if bare => {
                    // Right opens the list behind the row the keyboard is on, where it has one.
                    if let (false, Some(act @ (MenuAct::SeenBy | MenuAct::Remind | MenuAct::Apps))) = (sub_open, lit) {
                        self.run_act(act, false, window, cx);
                    }
                    return true;
                }
                "up" | "down" if bare => {
                    let len = self.menu_state(cx).map(|(acts, _)| acts.len()).unwrap_or(0);
                    if let Some(menu) = self.menu.as_mut() {
                        menu.cursor = menu_step(len, menu.cursor, key == "down");
                    }
                    cx.notify();
                    return true;
                }
                "enter" if bare => {
                    if let Some(act) = lit {
                        self.run_act(act, false, window, cx);
                    }
                    return true;
                }
                // 1 to 6: the quick reactions in the strip, which Up and Down do not visit.
                "1" | "2" | "3" | "4" | "5" | "6" if bare => {
                    let slot = key.parse::<usize>().map_or(0, |number| number - 1);
                    let offered = self.menu.as_ref().filter(|menu| menu.reactor.is_none()).is_some_and(|menu| {
                        self.can(&menu.message).react && emoji::quick(self.rules(), &menu.message.reactions, 6).len() > slot
                    });
                    if offered {
                        self.run_act(MenuAct::Quick(slot), false, window, cx);
                        return true;
                    }
                    return false;
                }
                _ => return false,
            }
        }
        if key == "escape" && self.picker.is_some() {
            self.close_picker(cx);
            return true;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(who: &[&str]) -> Vec<String> {
        who.iter().map(|id| (*id).to_owned()).collect()
    }

    #[test]
    fn a_reaction_names_who_it_can_and_a_count_only_one_names_nobody() {
        let known = |id: &str| if id == "u-ghost" { String::new() } else { format!("name of {id}") };
        // A count-only reaction names nobody: no list, no words.
        assert_eq!(reactor_words(&[], 4, false, "me", known), None);
        assert_eq!(reactor_words(&ids(&["u-1"]), 1, false, "me", known).as_deref(), Some("name of u-1 reacted"));
        assert_eq!(
            reactor_words(&ids(&["u-1", "u-2"]), 2, false, "me", known).as_deref(),
            Some("name of u-1 and name of u-2 reacted")
        );
        // A person the shell does not know yet is Someone, never a bare id.
        assert_eq!(reactor_words(&ids(&["u-ghost"]), 1, false, "me", known).as_deref(), Some("Someone reacted"));
        assert_eq!(
            reactor_words(&ids(&["u-1", "u-ghost"]), 2, false, "me", known).as_deref(),
            Some("name of u-1 and Someone reacted")
        );
    }

    #[test]
    fn a_reactions_words_count_the_people_left_out_and_say_you_for_me() {
        let known = |id: &str| format!("n-{id}");
        // Exactly three people: all named, never "and 0 others".
        assert_eq!(reactor_words(&ids(&["a", "b", "c"]), 3, false, "me", known).as_deref(), Some("n-a, n-b and n-c reacted"));
        // One left out is "1 other", more are "others".
        assert_eq!(reactor_words(&ids(&["a", "b", "c", "d"]), 4, false, "me", known).as_deref(), Some("n-a, n-b, n-c and 1 other reacted"));
        assert_eq!(reactor_words(&ids(&["a", "b", "c", "d", "e"]), 5, false, "me", known).as_deref(), Some("n-a, n-b, n-c and 2 others reacted"));
        // A partial list (Telegram's few recent reactors) counts the rest from the total.
        assert_eq!(reactor_words(&ids(&["a", "b"]), 9, false, "me", known).as_deref(), Some("n-a, n-b and 7 others reacted"));
        assert_eq!(reactor_words(&ids(&["a"]), 2, false, "me", known).as_deref(), Some("n-a and 1 other reacted"));
        // I am "You", first, wherever the network put me.
        assert_eq!(reactor_words(&ids(&["a", "me"]), 2, true, "me", known).as_deref(), Some("You and n-a reacted"));
        assert_eq!(reactor_words(&ids(&["me"]), 1, true, "me", known).as_deref(), Some("You reacted"));
        // Mine, but the network did not list me: still "You", and nobody is counted twice.
        assert_eq!(reactor_words(&[], 1, true, "me", known).as_deref(), Some("You reacted"));
        assert_eq!(reactor_words(&[], 5, true, "me", known).as_deref(), Some("You and 4 others reacted"));
        assert_eq!(reactor_words(&ids(&["a"]), 2, true, "me", known).as_deref(), Some("You and n-a reacted"));
        // No id of mine is known: a stranger is never "You".
        assert_eq!(reactor_words(&ids(&["a"]), 1, false, "", known).as_deref(), Some("n-a reacted"));
    }

    #[test]
    fn fetched_people_go_stale_when_the_reaction_moves() {
        let mut message = Message::plain("1", "Mara", "hello", 1, false);
        message.reactions = vec![protocol::Reaction { emoji: "🔥".into(), count: 3, burst: 2, ..protocol::Reaction::default() }];
        assert!(!reactors_stale(&message, "🔥", false, 3, false));
        assert!(reactors_stale(&message, "🔥", false, 2, false), "someone joined or left");
        assert!(!reactors_stale(&message, "🔥", false, 25, true), "a cut-short list cannot be told apart");
        assert!(!reactors_stale(&message, "🔥", true, 2, false));
        assert!(reactors_stale(&message, "🎉", false, 3, false), "the reaction is gone");
        message.reactions[0].burst = 0;
        assert!(reactors_stale(&message, "🔥", true, 2, false));
    }

    #[test]
    fn message_sheet_keeps_reactions_in_the_usable_width() {
        assert_eq!(sheet_width(390., 0., 0.), 390.);
        assert_eq!(sheet_width(760., 36., 36.), 480.);
        assert_eq!(sheet_width(390., 12., 18.), 360.);
        assert_eq!(sheet_quick(sheet_width(390., 12., 18.), true), 5);
    }

    #[test]
    fn a_menu_groups_hold_one_rule_between_them_and_none_for_an_empty_group() {
        assert_eq!(join_sections(vec![vec![1, 2], vec![], vec![3], vec![]], || 0), vec![1, 2, 0, 3]);
        assert_eq!(join_sections(vec![vec![], vec![7]], || 0), vec![7]);
        assert!(join_sections::<i32>(vec![vec![], vec![]], || 0).is_empty());
    }

    #[test]
    fn the_remind_menu_offers_four_moments_and_cancel_only_once_one_is_set() {
        assert_eq!(remind_rows(None), vec![RemindIn::Minutes20, RemindIn::Hour1, RemindIn::Hours3, RemindIn::Tomorrow]);
        assert_eq!(remind_rows(Some(9)).last(), Some(&RemindIn::Cancel));
        assert_eq!(RemindIn::Minutes20.at(1_000), Some(2_200));
        assert_eq!(RemindIn::Hour1.at(1_000), Some(4_600));
        assert_eq!(RemindIn::Hours3.at(1_000), Some(11_800));
        assert_eq!(RemindIn::Cancel.at(1_000), None);
        assert!(RemindIn::Tomorrow.at(1_700_000_000).is_some_and(|at| at > 1_700_000_000));
    }

    #[test]
    fn slack_and_teams_save_a_message_and_google_messages_stars_it() {
        assert_eq!(star_words(Network::Teams, false), "Save message");
        assert_eq!(star_words(Network::Teams, true), "Remove from Saved");
        assert_eq!(star_words(Network::Slack, false), "Save message");
        assert_eq!(star_words(Network::Messages, false), "Star message");
        assert_eq!(star_words(Network::Messages, true), "Unstar message");
    }

    #[test]
    fn seen_by_says_a_line_in_a_private_chat_and_a_list_in_a_group() {
        let reader = |name: &str, at: i64| protocol::ReadBy {
            person: protocol::Key { network: Network::Telegram, account: "7001".into(), id: "u7002".into() },
            name: name.into(),
            avatar: None,
            at,
        };
        let now = 1_700_000_100;
        assert_eq!(seen_view(true, None, now), SeenView::Line("Checking…".into()));
        assert_eq!(seen_view(false, None, now), SeenView::List { label: "Seen by", detail: "Checking…".into() });
        assert_eq!(seen_view(true, Some(&Ok(vec![])), now), SeenView::Line("Not seen yet".into()));
        assert_eq!(seen_view(false, Some(&Ok(vec![])), now), SeenView::Line("Not seen yet".into()));
        assert_eq!(seen_view(true, Some(&Ok(vec![reader("Odalys", 0)])), now), SeenView::Line("Seen".into()));
        match seen_view(true, Some(&Ok(vec![reader("Odalys", now - 50)])), now) {
            SeenView::Line(words) => assert!(words.starts_with("Seen ") && !words.contains("Odalys"), "{words}"),
            other => panic!("{other:?}"),
        }
        assert_eq!(seen_view(false, Some(&Ok(vec![reader("A", 1), reader("B", 2)])), now), SeenView::List { label: "Seen by", detail: "2".into() });
        // A refusal (their read status is private) is the line itself.
        assert_eq!(seen_view(true, Some(&Err("Their read status is private.".into())), now), SeenView::Line("Their read status is private.".into()));
    }

    #[test]
    fn signal_delivery_is_read_from_the_message_with_no_question_asked() {
        let delivery = |name: &str, delivered: Option<i64>, read: Option<i64>, viewed: Option<i64>, failed: &str| protocol::Delivery {
            person: name.to_lowercase(),
            name: name.into(),
            delivered,
            read,
            viewed,
            failed: failed.into(),
        };
        let mut message = Message::plain("1", "Me", "hi", 1, true);
        // Nothing to say: no receipts, no note.
        assert_eq!(delivery_view(true, &message, 100), None);
        // Receipts are off: the note is the line.
        message.receipt_note = "Read receipts are off".into();
        assert_eq!(delivery_view(true, &message, 100), Some(SeenView::Line("Read receipts are off".into())));
        // A private chat says its one recipient's stage.
        message.deliveries = vec![delivery("Ada", Some(50), None, None, "")];
        match delivery_view(true, &message, 100) {
            Some(SeenView::Line(words)) => assert!(words.starts_with("Delivered"), "{words}"),
            other => panic!("{other:?}"),
        }
        message.deliveries = vec![delivery("Ada", None, None, None, "")];
        assert_eq!(delivery_view(true, &message, 100), Some(SeenView::Line("Sent".into())));
        message.deliveries = vec![delivery("Ada", None, None, None, "Unregistered")];
        assert_eq!(delivery_view(true, &message, 100), Some(SeenView::Line("Failed: Unregistered".into())));
        // A group opens a list, with how many have read it.
        message.deliveries = vec![
            delivery("Ada", Some(1), None, None, ""),
            delivery("Bo", Some(1), Some(2), None, ""),
            delivery("Cy", Some(1), Some(2), Some(3), ""),
            delivery("Di", None, None, None, "No session"),
        ];
        assert_eq!(delivery_view(false, &message, 100), Some(SeenView::List { label: "Delivery status", detail: "2 of 4".into() }));
        // Grouped Read, Viewed, Delivered, Sent, Failed, each in the order it came.
        let stages: Vec<(&str, &str)> = delivery_rows(&message.deliveries).into_iter().map(|(stage, one, _)| (stage.label(), one.name.as_str())).collect();
        assert_eq!(stages, vec![("Read", "Bo"), ("Viewed", "Cy"), ("Delivered", "Ada"), ("Failed", "Di")]);
        // Someone else's message has none of it.
        let theirs = Message::plain("2", "Ada", "yo", 1, false);
        assert_eq!(delivery_view(false, &theirs, 100), None);
    }

    #[test]
    fn reporting_is_up_to_the_account_not_the_network_and_my_own_unsupported_message_can_be_deleted() {
        let theirs = Message::plain("1", "Mara", "hello", 1, false);
        let mine = Message::plain("2", "Robin", "hi", 2, true);
        let caps = Capabilities { abuse_reports: true, ..telegram_caps() };
        let rights = ConversationRights::default();
        assert!(can_with_network(&theirs, Network::Telegram, &caps, rights, ConversationKind::Group, false, 10).report);
        assert!(!can_with_network(&mine, Network::Telegram, &caps, rights, ConversationKind::Group, false, 10).report);
        assert!(!can_with_network(&theirs, Network::Telegram, &telegram_caps(), rights, ConversationKind::Group, false, 10).report);
        let mut odd = Message::plain("3", "Robin", "", 3, true);
        odd.kind = MessageKind::Unsupported { link: String::new() };
        let can = can_with_network(&odd, Network::Slack, &slack_caps(), rights, ConversationKind::Channel, false, 10);
        assert!(can.delete_everyone && can.delete, "{can:?}");
        // Someone else's unsupported message stays theirs, unless I moderate.
        odd.outgoing = false;
        assert!(!can_with_network(&odd, Network::Slack, &slack_caps(), rights, ConversationKind::Channel, false, 10).delete_everyone);
    }

    #[test]
    fn crossing_onto_toolbar_buttons_keeps_the_same_message() {
        let viewport = Bounds::from_corners(point(px(0.), px(0.)), point(px(800.), px(600.)));
        let seen = [
            (0, Bounds::from_corners(point(px(0.), px(100.)), point(px(800.), px(150.)))),
            (1, Bounds::from_corners(point(px(0.), px(150.)), point(px(800.), px(200.)))),
        ];
        let mut held = pointed_row(point(px(400.), px(175.)), viewport, &seen, None);
        assert_eq!(held, Some(1));
        for position in [point(px(700.), px(151.)), point(px(700.), px(140.)), point(px(760.), px(140.))] {
            // The latter points are above the message, in the occluding toolbar.
            held = pointed_row(position, viewport, &seen, held);
            assert_eq!(held, Some(1));
            assert_eq!(pointed_row(position, viewport, &seen, held), held, "stationary redraw/press keeps the button's owner");
        }
        assert_eq!(pointed_row(point(px(100.), px(140.)), viewport, &seen, held), Some(0));
        assert_eq!(pointed_row(point(px(801.), px(140.)), viewport, &seen, held), None);
        assert_eq!(pointed_row(point(px(700.), px(-1.)), viewport, &seen, held), None
        );
    }

    #[test]
    fn a_toolbar_flush_with_the_viewport_moves_into_the_row() {
        let viewport = Bounds::from_corners(point(px(0.), px(0.)), point(px(800.), px(600.)));
        let flush = [(
            0,
            Bounds::from_corners(point(px(0.), px(0.)), point(px(800.), px(80.))),
        )];
        assert_eq!(toolbar_offset(0., 0.), 0.);
        assert_eq!(
            pointed_row(point(px(700.), px(10.)), viewport, &flush, Some(0)),
            Some(0)
        );
        assert_eq!(
            pointed_row(point(px(700.), px(-2.)), viewport, &flush, Some(0)),
            None
        );
        // A few points down: the gap above the row is inside the window and is not the toolbar.
        let near = [(
            0,
            Bounds::from_corners(point(px(0.), px(8.)), point(px(800.), px(80.))),
        )];
        assert_eq!(toolbar_offset(8., 0.), 0.);
        assert_eq!(
            pointed_row(point(px(700.), px(2.)), viewport, &near, Some(0)),
            None
        );
        assert_eq!(
            pointed_row(point(px(700.), px(12.)), viewport, &near, Some(0)),
            Some(0)
        );
    }

    fn discord_caps() -> Capabilities {
        Capabilities {
            reply: true,
            edit: true,
            delete: true,
            threads: true,
            pins: true,
            forward: true,
            polls: Some(protocol::PollCapabilities::default()),
            reactions: true,
            suppress_embeds: true,
            announcement_follow: true,
            ..Capabilities::default()
        }
    }

    fn slack_caps() -> Capabilities {
        Capabilities {
            edit: true,
            delete: true,
            threads: true,
            direct_threads: true,
            pins: true,
            forward: true,
            reactions: true,
            ..Capabilities::default()
        }
    }

    fn teams_caps() -> Capabilities {
        Capabilities {
            reply: true,
            edit: true,
            delete: true,
            threads: true,
            pins: true,
            forward: true,
            reactions: true,
            ..Capabilities::default()
        }
    }

    fn telegram_caps() -> Capabilities {
        Capabilities {
            reply: true,
            edit: true,
            delete: true,
            delete_for_me: true,
            edit_window: 48 * 3_600,
            pins: true,
            forward: true,
            polls: Some(protocol::PollCapabilities::default()),
            reactions: true,
            ..Capabilities::default()
        }
    }

    fn messages_caps() -> Capabilities {
        Capabilities {
            reactions: true,
            ..Capabilities::default()
        }
    }

    fn tiny_caps() -> Capabilities {
        Capabilities {
            reply: true,
            edit: true,
            delete: true,
            pins: true,
            reactions: true,
            ..Capabilities::default()
        }
    }

    #[test]
    fn a_menu_lists_what_the_message_can_do_in_five_groups_and_danger_comes_last() {
        let channel = ConversationKind::Channel;
        let rights = ConversationRights::default();
        let said = Message::plain("1", "Mara", "hello", 1, false);
        let on = can(&said, &discord_caps(), rights, channel, false, 10);
        // Respond, the message, copy and media, status and tools. The quick reactions are a
        // strip of their own, so Up and Down never pass through them.
        assert_eq!(
            menu_acts(on, false, true, true, true, true, false, false, false, false, false, false),
            vec![
                MenuAct::Reply,
                MenuAct::Thread,
                MenuAct::React,
                MenuAct::Forward,
                // chatd keeps reminders itself, so every network's menu has them.
                MenuAct::Remind,
                MenuAct::Copy,
                MenuAct::Link,
                MenuAct::Open,
                MenuAct::Unread,
                MenuAct::Select,
            ]
        );
        // Tiny has Copy link without Open in Tiny.
        let tiny_acts = menu_acts(on, false, true, false, true, false, false, false, false, false, false, false);
        assert!(tiny_acts.contains(&MenuAct::Link) && !tiny_acts.contains(&MenuAct::Open));
        let mut mine = Message::plain("2", "Robin", "on it", 2, true);
        mine.state = SendState::Failed {
            reason: "Slow mode".into(),
        };
        let failed = can(&mine, &discord_caps(), rights, channel, false, 10);
        assert_eq!(
            menu_acts(failed, true, true, true, false, false, true, false, false, false, false, false),
            vec![MenuAct::Retry, MenuAct::Copy, MenuAct::Drop]);
        assert_eq!(
            menu_acts(on, false, false, false, false, false, true, false, false, false, false, false),
            vec![MenuAct::Reply, MenuAct::Thread, MenuAct::Forward, MenuAct::Remind, MenuAct::SaveAs, MenuAct::Unread, MenuAct::Select],
        );
        assert!(menu_acts(on, false, false, false, false, false, false, false, true, false, false, false).contains(&MenuAct::FavouriteGif));
        // Translate follows the saves and GIFs, in the copy group, before the status group.
        let translated = menu_acts(Can { translate: true, ..on }, false, false, true, true, true, false, false, false, true, true, true);
        let at = |act: MenuAct| translated.iter().position(|one| *one == act).unwrap();
        assert!(at(MenuAct::Copy) < at(MenuAct::Link) && at(MenuAct::Link) < at(MenuAct::Translate));
        assert_eq!(translated[at(MenuAct::Translate) + 1], MenuAct::TranslateChat);
        assert!(at(MenuAct::TranslateChat) < at(MenuAct::SeenBy) && at(MenuAct::SeenBy) < at(MenuAct::Unread));
        assert!(at(MenuAct::Select) < at(MenuAct::Apps));
        // Translate appears only when the account supports it and the message has text.
        let mut t_caps = discord_caps();
        t_caps.translate = true;
        let translatable = can(&said, &t_caps, rights, channel, false, 10);
        assert!(translatable.translate);
        assert!(menu_acts(translatable, false, false, true, false, false, false, false, false, false, false, false).contains(&MenuAct::Translate));
        let empty = Message::plain("3", "Mara", "   ", 3, false);
        assert!(!can(&empty, &t_caps, rights, channel, false, 10).translate);
    }

    #[test]
    fn moderation_and_delete_are_always_the_last_group_with_apps_above_it() {
        let rights = ConversationRights { delete_others: true, ..ConversationRights::default() };
        let said = Message::plain("1", "Mara", "hello", 1, false);
        let can = Can { report: true, clear_reactions: true, ..can_with_network(&said, Network::Discord, &discord_caps(), rights, ConversationKind::Channel, false, 10) };
        let acts = menu_acts(can, false, true, true, false, false, false, false, false, false, true, true);
        let n = acts.len();
        assert_eq!(acts[n - 3..], [MenuAct::Report, MenuAct::ClearReactions, MenuAct::Delete]);
        assert_eq!(acts[n - 4], MenuAct::Apps);
        // A reaction strip is gated on reacting, not on acting: a read-only channel has none.
        let read_only = Can { react: false, ..can };
        assert!(!menu_acts(read_only, false, true, true, false, false, false, false, false, false, false, false).contains(&MenuAct::React));
    }

    #[test]
    fn a_protected_message_offers_no_copy_forward_or_copy_to() {
        let mut said = Message::plain("1", "Mara", "for your eyes", 1, false);
        said.protected = true;
        let rights = ConversationRights::default();
        // With native forwarding and without it (where "Copy to…" is the fallback).
        for forward in [true, false] {
            let mut caps = telegram_caps();
            caps.forward = forward;
            let can = can_with_network(&said, Network::Telegram, &caps, rights, ConversationKind::Channel, false, 10);
            assert!(can.protected && !can.forward);
            let acts = menu_acts(can, false, true, true, false, false, false, false, false, false, false, false);
            assert!(!acts.contains(&MenuAct::Copy) && !acts.contains(&MenuAct::Forward), "{acts:?}");
        }
        said.protected = false;
        let open = can_with_network(&said, Network::Telegram, &telegram_caps(), rights, ConversationKind::Channel, false, 10);
        let acts = menu_acts(open, false, true, true, false, false, false, false, false, false, false, false);
        assert!(acts.contains(&MenuAct::Copy) && acts.contains(&MenuAct::Forward));
    }

    #[test]
    fn translate_is_offered_for_telegram_and_never_for_signal() {
        let said = Message::plain("1", "Mara", "hola", 1, false);
        let mut caps = telegram_caps();
        caps.translate = true;
        let rights = ConversationRights::default();
        let offered = can_with_network(&said, Network::Telegram, &caps, rights, ConversationKind::Direct, false, 10);
        assert!(offered.translate);
        let acts = menu_acts(offered, false, true, true, false, false, false, false, false, false, false, false);
        let copy = acts.iter().position(|act| *act == MenuAct::Copy).unwrap();
        assert_eq!(acts.get(copy + 1), Some(&MenuAct::Translate));
        let signal = can_with_network(&said, Network::Signal, &caps, rights, ConversationKind::Direct, false, 10);
        assert!(!signal.translate);
        assert!(!menu_acts(signal, false, true, true, false, false, false, false, false, false, false, false).contains(&MenuAct::Translate));
        let blank = Message::plain("2", "Mara", "  ", 1, false);
        assert!(!can_with_network(&blank, Network::Telegram, &caps, rights, ConversationKind::Direct, false, 10).translate);
    }

    #[test]
    fn seen_by_is_offered_on_my_own_messages_where_the_network_says_who_read() {
        let caps = Capabilities { read_by: true, ..telegram_caps() };
        let rights = ConversationRights::default();
        let mine = Message::plain("1", "Me", "hello", 1, true);
        let theirs = Message::plain("2", "Mara", "hello", 1, false);
        let offered = can_with_network(&mine, Network::Telegram, &caps, rights, ConversationKind::Group, false, 10);
        assert!(offered.seen_by);
        assert!(menu_acts(offered, false, true, true, false, false, false, false, false, false, true, false).contains(&MenuAct::SeenBy));
        assert!(!can_with_network(&theirs, Network::Telegram, &caps, rights, ConversationKind::Group, false, 10).seen_by);
        assert!(!can_with_network(&mine, Network::Telegram, &caps, rights, ConversationKind::Channel, false, 10).seen_by);
        assert!(!can_with_network(&mine, Network::Telegram, &telegram_caps(), rights, ConversationKind::Group, false, 10).seen_by);
    }

    #[test]
    fn a_reactions_people_are_asked_when_the_message_names_fewer_than_reacted() {
        let reaction = |who: &[&str], count| protocol::Reaction { emoji: "+".into(), count, who: who.iter().map(|id| (*id).to_owned()).collect(), ..protocol::Reaction::default() };
        // Telegram sends the few most recent with the message; the rest are asked for.
        assert!(reactors_asked(&reaction(&["u1", "u2"], 9), false, true));
        assert!(reactors_asked(&reaction(&[], 2), false, true));
        // Everyone is already named, or the account cannot list them: the message's own list stands.
        assert!(!reactors_asked(&reaction(&["u1", "u2"], 2), false, true));
        assert!(!reactors_asked(&reaction(&["u1"], 9), false, false));
        assert!(reactors_asked(&reaction(&["u1"], 1), true, true));
    }

    #[test]
    fn the_action_sheet_fits_its_quick_reactions_to_the_phone() {
        assert_eq!(sheet_quick(390., true), 6);
        assert_eq!(sheet_quick(360., true), 5);
        assert_eq!(sheet_quick(360., false), 6);
        assert_eq!(sheet_quick(200., true), 2);
        assert_eq!(sheet_quick(40., true), 1);
    }

    #[test]
    fn what_a_message_offers_follows_capabilities_rights_and_edit_window() {
        let channel = ConversationKind::Channel;
        let none = ConversationRights::default();
        let theirs = Message::plain("1", "Mara", "hello", 1_000, false);

        // Discord fixture: inline reply + channel threads, no edit/delete on others without mod rights.
        let on = can(&theirs, &discord_caps(), none, channel, false, 1_100);
        assert_eq!((on.act, on.react, on.reply, on.edit, on.delete, on.thread, on.pin, on.forward), (true, true, true, false, false, true, false, true));
        assert_eq!(thread_label(&theirs), "Reply in thread");
        let discord_dm = can(&theirs, &discord_caps(), none, ConversationKind::Direct, false, 1_100);
        assert!(discord_dm.reply && !discord_dm.thread, "channel-only threads stay inline in DMs");
        assert!(!can(&theirs, &discord_caps(), none, ConversationKind::Voice, false, 1_100).thread);
        assert!(!can(&theirs, &discord_caps(), none, ConversationKind::Forum, false, 1_100).thread);

        // Moderator rights grant delete on others' messages, pin, and clearing reactions on Discord only.
        let mod_rights = ConversationRights { pin: true, delete_others: true, manage_members: true, ..ConversationRights::default() };
        let moderated = can_with_network(&theirs, Network::Discord, &discord_caps(), mod_rights, channel, false, 1_100);
        assert!(moderated.delete && moderated.delete_everyone && moderated.pin && !moderated.edit && !moderated.clear_reactions);
        let mut reacted = theirs.clone();
        reacted.reactions.push(protocol::Reaction { emoji: "👍".into(), file: None, count: 2, mine: false, who: Vec::new(), burst: 0, mine_burst: false, burst_colors: Vec::new() });
        assert!(can_with_network(&reacted, Network::Discord, &discord_caps(), mod_rights, channel, false, 1_100).clear_reactions);
        assert!(!can_with_network(&reacted, Network::Discord, &discord_caps(), none, channel, false, 1_100).clear_reactions);
        assert!(!can_with_network(&reacted, Network::Tiny, &tiny_caps(), mod_rights, channel, false, 1_100).clear_reactions);
        assert!(!can_with_rights(&reacted, Network::Telegram, ConversationKind::Group, false, mod_rights).clear_reactions);
        assert!(!can_with_rights(&reacted, Network::Signal, ConversationKind::Group, false, mod_rights).clear_reactions);

        // Slack fixture: no inline reply, threads in both channels and DMs.
        let slack = can(&theirs, &slack_caps(), none, channel, false, 1_100);
        assert!(!slack.reply && slack.thread);
        assert!(can(&theirs, &slack_caps(), none, ConversationKind::Direct, false, 1_100).thread);
        assert!(!can(&theirs, &slack_caps(), none, channel, true, 1_100).thread, "a thread does not open inside a thread");
        assert!(!can(&theirs, &slack_caps(), none, ConversationKind::Thread, false, 1_100).thread);
        let mut broadcast = theirs.clone();
        broadcast.reply_to = Some(protocol::ReplyTo {
            id: "parent".into(),
            sender: "Ana".into(),
            snippet: "earlier".into(),
            person: None,
            deleted: false,
            thumb: None,
            story: false,
        });
        assert!(!can(&broadcast, &slack_caps(), none, channel, false, 1_100).thread, "a channel copy of a reply belongs to its parent's thread");
        let mut pending = theirs.clone();
        pending.state = SendState::Pending;
        assert!(!can(&pending, &slack_caps(), none, channel, false, 1_100).thread);
        let mut joined = theirs.clone();
        joined.kind = MessageKind::System;
        assert!(!can(&joined, &slack_caps(), none, channel, false, 1_100).thread);

        // Teams fixture: inline reply + channel/announcement threads, not direct/group.
        let teams = can(&theirs, &teams_caps(), none, channel, false, 1_100);
        assert!(teams.reply && teams.thread);
        assert!(can(&theirs, &teams_caps(), none, ConversationKind::Announcement, false, 1_100).thread);
        assert!(!can(&theirs, &teams_caps(), none, ConversationKind::Direct, false, 1_100).thread);
        assert!(!can(&theirs, &teams_caps(), none, ConversationKind::Group, false, 1_100).thread);

        // Google Messages fixture: no reply, no edit, no delete, no thread, no pin, no forward; reactions only.
        let mut mine_sms = Message::plain("s1", "Me", "hey", 1_000, true);
        let sms = can(&mine_sms, &messages_caps(), mod_rights, ConversationKind::Direct, false, 1_100);
        assert!(sms.act && sms.react && !sms.reply && !sms.edit && !sms.delete && !sms.thread && !sms.pin && !sms.forward);
        // Reply is offered in an RCS chat only: a text chat cannot carry the quote.
        let quoting = protocol::Capabilities { reply: true, ..messages_caps() };
        let direct = ConversationKind::Direct;
        let in_chat = |topic| can_with_network_context(&theirs, Network::Messages, &quoting, none, direct, protocol::Special::None, false, topic, 1_100);
        assert!(in_chat("RCS message · Encrypted between phones").reply && !in_chat("Text message").reply);
        // Per-message override can still grant or deny edit/delete explicitly.
        mine_sms.can_edit = Some(true);
        mine_sms.can_delete = Some(true);
        let overridden = can(&mine_sms, &messages_caps(), none, ConversationKind::Direct, false, 1_100);
        assert!(overridden.edit && overridden.delete);

        // Telegram edit_window (48h): edit offered inside window, hidden past window in DMs/groups,
        // but Saved Messages and own channel posts stay editable indefinitely.
        let mine_tg = Message::plain("t1", "Me", "hi", 1_000, true);
        let past_48h = 1_000 + 48 * 3_600 + 1;
        assert!(can_with_network(&mine_tg, Network::Telegram, &telegram_caps(), none, ConversationKind::Direct, false, 1_000 + 3_600).edit);
        assert!(!can_with_network(&mine_tg, Network::Telegram, &telegram_caps(), none, ConversationKind::Direct, false, past_48h).edit);
        assert!(can_with_network(&mine_tg, Network::Telegram, &telegram_caps(), none, ConversationKind::Channel, false, past_48h).edit);
        assert!(
            can_with_network_context(
                &mine_tg,
                Network::Telegram,
                &telegram_caps(),
                none,
                ConversationKind::Direct,
                protocol::Special::Saved,
                false,
                "",
                past_48h,
            )
            .edit
        );

        let mut mine = Message::plain("2", "Robin", "on it", 2, true);
        let own = can(&mine, &discord_caps(), none, channel, false, 100);
        assert!(own.edit && own.delete && !own.unsent);
        mine.thread = Some(protocol::ThreadSummary { id: "t".into(), replies: 1, last: 3, participants: Vec::new(), unread: 0 });
        assert!(can(&mine, &discord_caps(), none, channel, false, 100).thread);
        assert_eq!(thread_label(&mine), "Open thread");
        assert!(can(&mine, &discord_caps(), none, ConversationKind::Direct, false, 100).thread, "a thread that exists still opens");
        assert!(!can(&mine, &discord_caps(), none, channel, true, 100).thread, "a thread does not open inside a thread");

        // Not on the network yet: no toolbar, nothing to edit, and deleting is local.
        mine.state = SendState::Failed { reason: "Slow mode".into() };
        let failed = can(&mine, &discord_caps(), none, channel, false, 100);
        assert_eq!((failed.act, failed.edit, failed.delete, failed.unsent), (false, false, true, true));

        // A tombstone and a system line say nothing that can be acted on.
        let mut gone = Message::plain("3", "Wren", "", 4, true);
        gone.tombstone();
        assert_eq!(can(&gone, &discord_caps(), none, channel, false, 100), Can::default());
        let mut joined = Message::plain("4", "Wren", "joined", 5, false);
        joined.kind = MessageKind::System;
        assert!(!can(&joined, &discord_caps(), none, channel, false, 100).act);
    }

    #[test]
    fn saved_history_cannot_offer_edits_but_keeps_the_owners_delete_action() {
        let mut saved = Message::plain("saved", "Ada", "past", 1, true);
        saved.saved_history = true;
        let actions = can(&saved, &tiny_caps(), ConversationRights::default(), ConversationKind::Direct, false, 10);
        assert!(!actions.edit);
        assert!(actions.delete && actions.reply);
        saved.outgoing = false;
        let neutral = can(&saved, &tiny_caps(), ConversationRights::default(), ConversationKind::Direct, false, 10);
        assert!(!neutral.edit && !neutral.delete);
    }

    #[test]
    fn moderator_can_delete_others_and_delete_for_me_follows_network() {
        let theirs = Message::plain("10", "Wren", "hello", 1, false);
        let mine = Message::plain("11", "Robin", "hi", 2, true);
        let mod_rights = protocol::ConversationRights { delete_others: true, ..protocol::ConversationRights::default() };
        let plain = protocol::ConversationRights::default();

        // Discord moderator sees Delete (for everyone) on another person's row; non-mod does not.
        let dc_mod = can_with_rights(&theirs, Network::Discord, ConversationKind::Channel, false, mod_rights);
        assert!(dc_mod.delete && dc_mod.delete_everyone && !dc_mod.delete_me);
        let dc_plain = can_with_rights(&theirs, Network::Discord, ConversationKind::Channel, false, plain);
        assert!(!dc_plain.delete && !dc_plain.delete_everyone && !dc_plain.delete_me);

        // Google Messages offers only delete-for-me (both on own and others' messages).
        let msg_own = can_with_rights(&mine, Network::Messages, ConversationKind::Direct, false, plain);
        assert!(msg_own.delete && msg_own.delete_me && !msg_own.delete_everyone && !msg_own.edit);
        let msg_theirs = can_with_rights(&theirs, Network::Messages, ConversationKind::Direct, false, plain);
        assert!(msg_theirs.delete && msg_theirs.delete_me && !msg_theirs.delete_everyone);

        // Telegram DM & Signal offer both delete-for-everyone and delete-for-me on own messages,
        // and only delete-for-me on others' messages unless moderator right is granted.
        let tg_own = can_with_rights(&mine, Network::Telegram, ConversationKind::Direct, false, plain);
        assert!(tg_own.delete && tg_own.delete_everyone && tg_own.delete_me);
        let tg_theirs = can_with_rights(&theirs, Network::Telegram, ConversationKind::Group, false, plain);
        assert!(tg_theirs.delete && !tg_theirs.delete_everyone && tg_theirs.delete_me);
        let tg_mod = can_with_rights(&theirs, Network::Telegram, ConversationKind::Group, false, mod_rights);
        assert!(tg_mod.delete && tg_mod.delete_everyone && tg_mod.delete_me);
        // Telegram broadcast channel: delete-for-everyone only.
        let tg_chan = can_with_rights(&theirs, Network::Telegram, ConversationKind::Channel, false, mod_rights);
        assert!(tg_chan.delete && tg_chan.delete_everyone && !tg_chan.delete_me);
    }

    #[test]
    fn multi_select_copies_three_rows_in_order_supports_shift_range_and_respects_cap_and_rights() {
        let m1 = Message::plain("1", "Mara", "first", 1_700_000_000, false);
        let m2 = Message::plain("2", "Robin", "second", 1_700_000_060, true);
        let m3 = Message::plain("3", "Wren", "third", 1_700_000_120, false);

        // Selecting three rows and copying produces three lines in chronological order.
        let copied = format_selected_messages(&[&m3, &m1, &m2]);
        let lines: Vec<&str> = copied.lines().collect();
        assert_eq!(lines.len(), 3);
        assert!(lines[0].contains("Mara: first"), "{copied}");
        assert!(lines[1].contains("Robin: second"), "{copied}");
        assert!(lines[2].contains("Wren: third"), "{copied}");

        // Shift-click range selection selects anchor..=target inclusively.
        let mut sel = MultiSelect::default();
        sel.enter("1");
        sel.toggle_range(&["1", "2", "3", "4"], "3");
        assert!(sel.active && sel.count() == 3 && sel.contains("1") && sel.contains("2") && sel.contains("3"));
        assert!(!sel.contains("4"));

        // Cap at MULTI_SELECT_CAP (100).
        let many: Vec<String> = (0..150).map(|i| format!("m{i}")).collect();
        let many_refs: Vec<&str> = many.iter().map(String::as_str).collect();
        sel.enter("m0");
        sel.toggle_range(&many_refs, "m149");
        assert_eq!(sel.count(), MULTI_SELECT_CAP);

        // Bulk delete respects rights & skips Discord.
        let plain = protocol::ConversationRights::default();
        let mod_rights = protocol::ConversationRights { delete_others: true, ..Default::default() };
        assert!(
            deletable_selected(&[&m1, &m2, &m3], Network::Discord, &network_caps(Network::Discord), ConversationKind::Channel, false, mod_rights).is_empty(),
            "Discord bulk delete stays disabled in selection mode"
        );
        let slack_plain = deletable_selected(&[&m1, &m2, &m3], Network::Slack, &network_caps(Network::Slack), ConversationKind::Channel, false, plain);
        assert_eq!(slack_plain.len(), 1);
        assert_eq!(slack_plain[0].0.id, "2");
        assert_eq!(slack_plain[0].1, protocol::DeleteScope::Everyone);

        let slack_mod = deletable_selected(&[&m1, &m2, &m3], Network::Slack, &network_caps(Network::Slack), ConversationKind::Channel, false, mod_rights);
        assert_eq!(slack_mod.len(), 3);

        let sms = deletable_selected(&[&m1, &m2], Network::Messages, &network_caps(Network::Messages), ConversationKind::Direct, false, plain);
        assert_eq!(sms.len(), 2);
        assert!(sms.iter().all(|(_, scope)| *scope == protocol::DeleteScope::Me));
    }

    #[test]
    fn tiny_moderator_can_delete_others_sent_message_but_not_edit_it() {
        let theirs = Message::plain("m1", "Mara", "hello", 1, false);
        let plain = can_with_rights(&theirs, Network::Tiny, ConversationKind::Channel, false, ConversationRights::default());
        assert!(!plain.delete && !plain.edit);
        let mod_rights = ConversationRights { delete_others: true, ..ConversationRights::default() };
        let mod_can = can_with_rights(&theirs, Network::Tiny, ConversationKind::Channel, false, mod_rights);
        assert!(mod_can.delete && !mod_can.edit);
        let mut gone = theirs.clone();
        gone.deleted = true;
        assert!(!can_with_rights(&gone, Network::Tiny, ConversationKind::Channel, false, mod_rights).delete);
    }

    #[test]
    fn messages_edit_is_only_offered_for_own_rcs_messages_inside_the_window() {
        let now = 1_791_893_000;
        let mine = Message::plain("m1", "Ada", "hi", now - 60, true);
        let theirs = Message::plain("m2", "Grace", "hi", now - 60, false);
        let old = Message::plain("m3", "Ada", "old", now - 1200, true);

        assert!(can_in(&mine, Network::Messages, ConversationKind::Direct, false, "RCS message", 900, now).edit);
        assert!(can_in(&mine, Network::Messages, ConversationKind::Direct, false, "RCS message · Encrypted between phones", 900, now).edit);
        assert!(!can_in(&theirs, Network::Messages, ConversationKind::Direct, false, "RCS message", 900, now).edit);
        assert!(!can_in(&old, Network::Messages, ConversationKind::Direct, false, "RCS message", 900, now).edit);
        assert!(!can_in(&mine, Network::Messages, ConversationKind::Direct, false, "Text message", 900, now).edit);
        assert!(!can_in(&mine, Network::Messages, ConversationKind::Direct, false, "", 900, now).edit);
    }

    #[test]
    fn announcement_publish_follows_rights_and_published_flag() {
        let caps = discord_caps();
        let plain = ConversationRights::default();
        let mod_rights = ConversationRights { delete_others: true, ..ConversationRights::default() };

        let mut mine = Message::plain("m1", "Me", "release notes", 10, true);
        let theirs = Message::plain("m2", "Mara", "patch notes", 11, false);

        // Own unpublished message in an announcement channel can be published.
        let mine_ann = can(&mine, &caps, plain, ConversationKind::Announcement, false, 20);
        assert!(mine_ann.publish);
        assert!(menu_acts(mine_ann, false, false, true, false, false, false, false, false, false, false, false).contains(&MenuAct::Publish));

        // Not offered in a regular text channel.
        assert!(!can(&mine, &caps, plain, ConversationKind::Channel, false, 20).publish);

        // Once published, no longer offered.
        mine.published = true;
        assert!(!can(&mine, &caps, plain, ConversationKind::Announcement, false, 20).publish);

        // Others' unpublished messages require Manage Messages (`delete_others`).
        assert!(!can(&theirs, &caps, plain, ConversationKind::Announcement, false, 20).publish);
        assert!(can(&theirs, &caps, mod_rights, ConversationKind::Announcement, false, 20).publish);
    }

    #[test]
    fn suppress_embeds_is_offered_on_own_messages_and_for_moderators_on_discord() {
        let caps = discord_caps();
        let plain = ConversationRights::default();
        let mod_rights = ConversationRights { delete_others: true, ..ConversationRights::default() };
        let mine = Message::plain("m1", "Me", "https://example.com", 10, true);
        let theirs = Message::plain("m2", "Mara", "https://example.com", 11, false);

        assert!(can_with_network(&mine, Network::Discord, &caps, plain, ConversationKind::Channel, false, 20).suppress_embeds);
        assert!(!can_with_network(&theirs, Network::Discord, &caps, plain, ConversationKind::Channel, false, 20).suppress_embeds);
        assert!(can_with_network(&theirs, Network::Discord, &caps, mod_rights, ConversationKind::Channel, false, 20).suppress_embeds);
        assert!(!can_with_network(&mine, Network::Slack, &caps, plain, ConversationKind::Channel, false, 20).suppress_embeds);
    }
}
