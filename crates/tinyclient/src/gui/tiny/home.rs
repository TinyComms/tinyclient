//! The server's home: what the pane shows with no channel picked, and where the server opens.
//! Four things, top to bottom, each sized to what this account may see:
//!
//! 1. A compact header: icon, name and the role this account holds, description, the counts, and
//!    Join / Invite / Settings; the welcome its admins wrote, in two lines at most.
//! 2. "Happening now", only while someone is in a call: voice channels and group direct messages.
//! 3. "Needs you", only when something does: the conversations that mention me and the direct
//!    messages I have not read, then a moderator's timeouts and bans that end soon, an admin's
//!    invites about to lapse, an owner's unfinished setup. Every row goes straight to where it is
//!    dealt with.
//! 4. What else happened, newest first and grouped by day: channels' latest words, who joined,
//!    and, for those who may read the audit log, what moderators and admins did. Sign-in and setup
//!    rows (passkeys, devices, the server setup) are only under Admin, and a repeat folds into "×N".
//!
//! The filter is over 2 to 4: All is the whole of it, any other is one list of what it names. Its
//! column, tabs and rows are the other networks' home's (`gui/network_home.rs`).
//!
//! What each list holds is worked out by plain functions below the drawing, and tested there.

use super::model::{self, May, RoleTier};
use super::said;
use super::settings::{audit_collapse, audit_icon, audit_marked, Page as SettingsPage};
use super::Page;
use crate::gui::components::{button, button_disabled, button_with_icon, glyph, icon_button, row_badge, section_label, tip, Avatar, ButtonKind, Shape};
use crate::gui::network_home as parts;
use crate::gui::state::Shell;
use crate::gui::phone::{self, tokens};
use crate::gui::sidebar::chat::row_time;
use crate::gui::theme::{self, Type};
use crate::gui::time;
use gpui::{div, prelude::*, px, AnyElement, Context, Div, MouseButton, SharedString, Window};
use protocol::{Conversation, ConversationKind, Key, TinyAudit, TinyCommunity, TinyMember, TinyRoom};
use std::collections::HashSet;
use std::rc::Rc;

/// The activity timeline shows this many rows, newest first.
const TIMELINE_CAP: usize = 40;
/// A temporary ban or a timeout "needs attention" when it ends within this long.
const BAN_WINDOW: i64 = 72 * 3600;
/// An invite does when it lapses within this long.
const INVITE_WINDOW: i64 = 24 * 3600;

// ---------------------------------------------------------------------------------------------
// What is shown, without drawing it.

/// Which activity the timeline shows. The chips on offer depend on what this account may see.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::gui) enum Filter {
    #[default]
    All,
    Channels,
    People,
    Moderation,
    Admin,
}

impl Filter {
    fn label(self) -> &'static str {
        match self {
            Filter::All => "All",
            Filter::Channels => "Channels",
            Filter::People => "People",
            Filter::Moderation => "Moderation",
            Filter::Admin => "Admin",
        }
    }

    /// All is what people did; sign-in and setup chatter is only under Admin.
    fn matches(self, class: Class) -> bool {
        match self {
            Filter::All => class != Class::Security,
            Filter::Channels => class == Class::Channels,
            Filter::People => class == Class::People,
            Filter::Moderation => class == Class::Moderation,
            Filter::Admin => matches!(class, Class::Admin | Class::Security),
        }
    }
}

/// What an item is about, which a filter keeps or drops.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Class {
    Channels,
    People,
    Moderation,
    Admin,
    /// Passkeys, sign-ins, devices and setup: the admins' to read, never in All.
    Security,
}

/// The chips this account is offered: Moderation and Admin only with the right to read the audit
/// log, Admin only for admins and owners.
fn filters_for(may: &May, tier: RoleTier) -> Vec<Filter> {
    let mut chips = vec![Filter::All, Filter::Channels, Filter::People];
    if may.read_audit {
        chips.push(Filter::Moderation);
        if tier >= RoleTier::Admin {
            chips.push(Filter::Admin);
        }
    }
    chips
}

/// A filter chosen earlier that this account is no longer offered (its role changed) is All.
fn clamp_filter(filter: Filter, offered: &[Filter]) -> Filter {
    if offered.contains(&filter) {
        filter
    } else {
        Filter::All
    }
}

/// Where a row leads.
#[derive(Clone, Debug, PartialEq)]
enum Target {
    /// A text channel or direct message, opened in the pane.
    Chat { key: Key, title: String },
    /// Someone here: my conversation with them.
    Person(String),
    /// A page of Server Settings.
    Settings(SettingsPage),
}

/// One line under "Needs you" that is not a conversation.
#[derive(Clone, Debug, PartialEq)]
struct AttentionItem {
    id: &'static str,
    icon: &'static str,
    text: String,
    target: Target,
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// The conversations that need this account: channels that mention it and direct messages not
/// read, newest first within each. Muted ones stay quiet.
fn attention_chats(chats: &[Rc<Conversation>]) -> Vec<Rc<Conversation>> {
    let mut heard: Vec<Rc<Conversation>> = chats.iter().filter(|chat| !chat.muted).cloned().collect();
    heard.sort_by(|a, b| b.updated.cmp(&a.updated));
    parts::needs_attention(&heard)
}

/// What else needs this account, by what it is: a moderator the timeouts and temporary bans about
/// to end; an admin the invites about to lapse; an owner the setup nobody finished. Each is there
/// only with the permission to act on it.
fn build_attention(community: &TinyCommunity, may: &May, tier: RoleTier, now: i64) -> Vec<AttentionItem> {
    let mut out = Vec::new();
    if tier >= RoleTier::Moderator {
        if community.allowed("community.members.timeout") {
            let ends: Vec<i64> = community.members.iter().filter_map(|member| member.timeout_until.as_deref().and_then(protocol::tiny_unix)).filter(|until| *until > now).collect();
            if let Some(soonest) = ends.iter().min() {
                let text = format!("{} timed out · next ends {}", plural(ends.len(), "member", "members"), model::relative(now, *soonest));
                out.push(AttentionItem { id: "timeouts", icon: "icons/timer.svg", text, target: Target::Settings(SettingsPage::Members) });
            }
        }
        if may.read_bans {
            let ending = community
                .bans
                .iter()
                .filter_map(|ban| ban.expires_at.as_deref().and_then(protocol::tiny_unix))
                .filter(|until| *until > now && *until - now <= BAN_WINDOW)
                .count();
            if ending > 0 {
                let text = format!("{} {} within 3 days", plural(ending, "temporary ban", "temporary bans"), if ending == 1 { "ends" } else { "end" });
                out.push(AttentionItem { id: "bans", icon: "icons/ban.svg", text, target: Target::Settings(SettingsPage::Bans) });
            }
        }
    }

    if tier >= RoleTier::Admin && may.read_invites {
        let lapsing = community
            .invites
            .iter()
            .filter(|invite| invite.accepted_at.is_none() && invite.max_uses.is_none_or(|max| invite.uses < max))
            .filter_map(|invite| protocol::tiny_unix(&invite.expires_at))
            .filter(|until| *until > now && *until - now <= INVITE_WINDOW)
            .count();
        if lapsing > 0 {
            let text = format!("{} {} within a day", plural(lapsing, "invite", "invites"), if lapsing == 1 { "expires" } else { "expire" });
            out.push(AttentionItem { id: "invites", icon: "icons/user-plus.svg", text, target: Target::Settings(SettingsPage::Invites) });
        }
    }

    if tier == RoleTier::Owner {
        let unclaimed = community.invites.iter().any(|invite| {
            invite.role.eq_ignore_ascii_case("owner") && invite.accepted_at.is_none() && invite.uses == 0 && protocol::tiny_unix(&invite.expires_at).is_none_or(|until| until > now)
        });
        if unclaimed {
            out.push(AttentionItem {
                id: "owner-invite",
                icon: "icons/crown.svg",
               
                text: "The owner invite from setup hasn't been used yet".to_owned(),
                target: Target::Settings(SettingsPage::Invites),
            });
        }
        let unfinished = crate::tiny_setup::may_choose(community) && community.server.as_ref().is_some_and(|server| server.setup_completed_at.is_empty());
        if unfinished {
            out.push(AttentionItem {
                id: "privacy-setup",
                icon: "icons/lock.svg",
               
                text: "Privacy setup isn't finished".to_owned(),
                target: Target::Settings(SettingsPage::Privacy),
            });
        }
    }
    out
}

/// What one timeline row says.
#[derive(Clone, Debug, PartialEq)]
enum Entry {
    /// A text channel's latest message.
    Channel(Rc<Conversation>),
    Joined { user_id: String, name: String },
    /// One row of the audit log: its action (for the glyph), the sentence with its names marked
    /// (`said`), the reason given, and how many of the same in a row it stands for.
    Audit { action: String, said: String, reason: String, count: usize },
}

#[derive(Clone, Debug, PartialEq)]
struct TimelineItem {
    id: String,
    at: i64,
    class: Class,
    entry: Entry,
    target: Target,
}

/// Which part of the log an action is. A server older than this client has actions it does not
/// know; those are the admins'.
fn class_of(action: &str) -> Class {
    let under = |prefixes: &[&str]| prefixes.iter().any(|prefix| action.starts_with(prefix));
    match action {
        "invite.accept" | "member.join" | "account.avatar" | "account.rename" => Class::People,
        "member.timeout" | "member.ban" | "member.unban" | "member.remove" | "member.kick" | "message.delete" => Class::Moderation,
        "message.pin" | "message.unpin" => Class::Channels,
        "bootstrap" | "account.delete" => Class::Security,
        _ if under(&["call.", "report."]) => Class::Moderation,
        _ if under(&["channel.", "room.", "category.", "layout."]) => Class::Channels,
        _ if under(&["passkey.", "recovery.", "identity.", "session.", "setup.", "group."]) => Class::Security,
        _ => Class::Admin,
    }
}

/// Rows that say the same again: one person doing one thing to one person, one after another.
fn repeats(a: &TinyAudit, b: &TinyAudit) -> bool {
    a.action == b.action && a.actor_id == b.actor_id && a.subject_user_id == b.subject_user_id && a.action != "bootstrap"
}

/// Who the row is about: the one named, else the one in its detail.
fn subject_of(row: &TinyAudit) -> Option<String> {
    row.subject_user_id.clone().filter(|id| !id.is_empty()).or_else(|| {
        let detail: serde_json::Value = serde_json::from_str(&row.detail).ok()?;
        detail.get("user_id")?.as_str().filter(|id| !id.is_empty()).map(str::to_owned)
    })
}

/// Who an acceptance or a new picture is of: the subject, else the one who did it.
fn person_of(row: &TinyAudit) -> Option<String> {
    subject_of(row).or_else(|| row.actor_id.clone().filter(|id| !id.is_empty()))
}

fn audit_target(community: &TinyCommunity, row: &TinyAudit) -> Target {
    let action = row.action.as_str();
    let page = |page| Target::Settings(page);
    if action.starts_with("member.") || action.starts_with("call.") || matches!(action, "invite.accept" | "account.avatar" | "account.rename") {
        return person_of(row).filter(|id| community.member(id).is_some()).map_or(page(SettingsPage::Audit), Target::Person);
    }
    match action {
        _ if action.starts_with("role.") => page(SettingsPage::Roles),
        _ if action.starts_with("invite.") => page(SettingsPage::Invites),
        _ if action.starts_with("server.") || action == "bootstrap" => page(SettingsPage::Overview),
        _ if action.starts_with("emoji.") => page(SettingsPage::Emoji),
        _ if ["channel.", "room.", "category.", "layout."].iter().any(|prefix| action.starts_with(prefix)) => page(SettingsPage::Channels),
        _ => page(SettingsPage::Audit),
    }
}

/// The activity this account may see, newest first, kept to `filter` and to [`TIMELINE_CAP`]:
/// each text channel's latest words, each member's join (once, though the audit log may say it
/// too), and, with the right to read the log, its rows, the admins' only for admins.
fn build_timeline(community: &TinyCommunity, chats: &[Rc<Conversation>], may: &May, tier: RoleTier, filter: Filter) -> Vec<TimelineItem> {
    let mut items = Vec::new();
    for chat in chats.iter().filter(|chat| chat.kind == ConversationKind::Channel && chat.updated > 0) {
        // A channel nobody has written in says what it is for.
        let topic = community.channels.iter().find(|channel| channel.id == chat.key.id).map(|channel| channel.topic.trim()).filter(|_| chat.preview.trim().is_empty());
        let chat = topic.map_or_else(|| chat.clone(), |topic| Rc::new(Conversation { preview: topic.to_owned(), preview_from: String::new(), ..Conversation::clone(chat) }));
        items.push(TimelineItem {
            id: format!("c-{}", chat.key.id),
            at: chat.updated,
            class: Class::Channels,
            entry: Entry::Channel(chat.clone()),
            target: Target::Chat { key: chat.key.clone(), title: chat.title.clone() },
        });
    }
    let mut joined: HashSet<&str> = HashSet::new();
    for member in &community.members {
        if let Some(at) = protocol::tiny_unix(&member.created_at) {
            joined.insert(member.user_id.as_str());
            items.push(TimelineItem {
                id: format!("j-{}", member.user_id),
                at,
                class: Class::People,
                entry: Entry::Joined { user_id: member.user_id.clone(), name: model::name_of(member) },
                target: Target::Person(member.user_id.clone()),
            });
        }
    }
    if may.read_audit {
        let mut last: Option<&TinyAudit> = None;
        for (row, count) in audit_collapse(&community.audit) {
            let Some(at) = protocol::tiny_unix(&row.created_at) else {
                continue;
            };
            let class = class_of(&row.action);
            if matches!(class, Class::Admin | Class::Security) && tier < RoleTier::Admin {
                continue;
            }
            if matches!(row.action.as_str(), "invite.accept" | "member.join") && person_of(row).is_some_and(|id| joined.contains(id.as_str())) {
                continue;
            }
            // The same again, older: the newer row stands for it with "×2".
            if last.is_some_and(|newer| repeats(newer, row)) {
                if let Some(Entry::Audit { count, .. }) = items.last_mut().map(|item| &mut item.entry) {
                    *count += 1;
                }
                continue;
            }
            last = Some(row);
            let said = audit_marked(community, row, count);
            items.push(TimelineItem {
                id: format!("a-{}", row.id),
                at,
                class,
                // A feed line, as "Mo joined" is: no full stop.
                entry: Entry::Audit { action: row.action.clone(), said: said.strip_suffix('.').unwrap_or(&said).to_owned(), reason: row.reason.trim().to_owned(), count: 1 },
                target: audit_target(community, row),
            });
        }
    }
    items.retain(|item| filter.matches(item.class));
    items.sort_by(|a, b| b.at.cmp(&a.at).then_with(|| a.id.cmp(&b.id)));
    items.truncate(TIMELINE_CAP);
    items
}

/// The conversations that do not already stand under "Needs you".
fn not_above(chats: &[Rc<Conversation>], above: &[Rc<Conversation>]) -> Vec<Rc<Conversation>> {
    chats.iter().filter(|chat| !above.iter().any(|one| one.key == chat.key)).cloned().collect()
}

/// One day's items under its words ("Today", "Yesterday", a date).
struct DayGroup {
    label: String,
    items: Vec<TimelineItem>,
}

/// The items, already newest first, in a group for each calendar day. `same_day` and `label` are
/// the local clock's, passed in so the grouping can be tested without one.
fn group_by_day_with(items: Vec<TimelineItem>, same_day: impl Fn(i64, i64) -> bool, label: impl Fn(i64) -> String) -> Vec<DayGroup> {
    let mut groups: Vec<DayGroup> = Vec::new();
    let mut last_at = 0;
    for item in items {
        match groups.last_mut() {
            Some(group) if same_day(last_at, item.at) => group.items.push(item),
            _ => groups.push(DayGroup { label: label(item.at), items: vec![item] }),
        }
        last_at = groups.last().and_then(|group| group.items.last()).map_or(0, |item| item.at);
    }
    groups
}

fn group_by_day(items: Vec<TimelineItem>, now: i64) -> Vec<DayGroup> {
    group_by_day_with(items, time::same_day, |at| time::divider(now, at))
}

fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |since| since.as_secs() as i64)
}

// ---------------------------------------------------------------------------------------------
// Drawing.

impl Shell {
    pub(super) fn tiny_home(&self, page: &Page, _: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let chats = self.tiny_chats();
        let tier = model::role_tier(page.community);
        let offered = filters_for(&page.may, tier);
        let filter = clamp_filter(self.tiny_state.home_filter, &offered);
        let at = now();

        let mut column = parts::column().pt(px(if phone::active() { 8. } else { 24. })).child(self.tiny_home_header(page, tier, cx));
        // A device of the person that this one did not add: said here too, where it is seen.
        if let Some(notice) = super::settings::linking::added_notice("tiny-home-added", &page.community.new_devices, cx) {
            column = column.child(parts::level(div()).child(notice));
        }
        column = column.child(parts::tabs("tiny-home-filters").children(offered.iter().map(|choice| {
            let choice = *choice;
            parts::tab(format!("tiny-home-filter-{}", choice.label()), choice.label(), choice == filter).on_click(cx.listener(move |this, _, _, cx| {
                this.tiny_state.home_filter = choice;
                cx.notify();
            }))
        })));

        let mut above = Vec::new();
        if filter == Filter::All {
            column = column.children(self.tiny_happening_now(page, &chats, cx));
            above = attention_chats(&chats);
            let notices = build_attention(page.community, &page.may, tier, at);
            if !above.is_empty() || !notices.is_empty() {
                column = column.child(
                    parts::section("Needs you", None)
                        .children(above.iter().map(|chat| self.tiny_home_chat("tiny-home-attention", chat, row_time(at, chat.updated), cx)))
                        .children(notices.into_iter().map(|item| {
                            let target = item.target;
                            parts::notice(format!("tiny-home-attention-{}", item.id), item.icon, item.text)
                                .on_click(cx.listener(move |this, _, window, cx| this.tiny_home_go(target.clone(), window, cx)))
                        })),
                );
            }
        }
        let items = build_timeline(page.community, &not_above(&chats, &above), &page.may, tier, filter);
        log_shown(filter, &items);
        if items.is_empty() && above.is_empty() {
            column = column.child(parts::nothing(if filter == Filter::All { "Nothing here yet. Messages, joins and calls will show up as they happen." } else { "Nothing here right now." }));
        }
        for group in group_by_day(items, at) {
            column = column.child(parts::section(group.label, None).children(group.items.iter().map(|item| self.tiny_timeline_row(page, item, cx))));
        }
        if page.may.read_audit {
            column = column.child(
                div().flex().child(
                    button("tiny-home-audit-log", ButtonKind::Ghost, "Open full audit log")
                        .when(phone::active(), |button| button.h(px(tokens::TOUCH)))
                        .on_click(cx.listener(|this, _, window, cx| this.tiny_open_settings(SettingsPage::Audit, None, window, cx))),
                ),
            );
        }
        parts::page("tiny-home", column).into_any_element()
    }

    /// Where a row on the home leads. A Settings page this account cannot see opens Overview,
    /// which every member may read.
    fn tiny_home_go(&mut self, target: Target, window: &mut Window, cx: &mut Context<Self>) {
        match target {
            Target::Chat { key, title } => self.select(key, &title, cx),
            Target::Person(user_id) => self.tiny_open_person(user_id, window, cx),
            Target::Settings(wanted) => {
                let shown = self.tiny_page_facts().is_some_and(|facts| wanted.visible(&facts));
                self.tiny_open_settings(if shown { wanted } else { SettingsPage::Overview }, None, window, cx);
            }
        }
    }

    fn tiny_home_header(&self, page: &Page, tier: RoleTier, cx: &mut Context<Self>) -> Div {
        let server = page.community.server.as_ref();
        let description = server.map(|server| server.description.trim().to_owned()).filter(|words| !words.is_empty());
        let welcome = server.map(|server| server.welcome.trim().to_owned()).filter(|words| !words.is_empty());
        let compact = phone::active();

        // The role this account holds here, its dot in the role's colour, leading the counts.
        let held = page.community.member(page.me).and_then(|me| model::header_role(page.community, me));
        let (role_name, role_color) = match held {
            Some(role) => (role.name, role.color.map(|color| theme::role_color_on(color, theme::canvas(), 4.5))),
            None => (tier.label().to_owned(), None),
        };
        // One run of words, so a line that wraps on a phone never starts with a dot.
        let facts = div()
            .min_w_0()
            .flex()
            .items_center()
            .gap(px(6.))
            .type_small()
            .text_color(theme::text_faint())
            .children(role_color.map(|color| div().size(px(8.)).flex_none().rounded_full().bg(color)))
            .child(div().min_w_0().map(|words| if compact { words.whitespace_normal() } else { words.truncate() }).child(format!("{role_name} · {}", counts(page))));

        let mut actions = div().flex_none().flex().items_center().gap(px(4.));
        let mut join = None;
        if let Some(default) = server.and_then(|server| server.default_room_id.as_ref()).and_then(|id| page.community.rooms.iter().find(|room| room.id == *id)) {
            if page.mine != Some(default.id.as_str()) && page.community.allowed("community.calls.join") {
                let room_id = default.id.clone();
                join = Some(
                    button_with_icon("tiny-home-default", ButtonKind::Secondary, "icons/volume-2.svg", format!("Join {}", default.name))
                        .when(compact, |button| button.h(px(tokens::TOUCH)).max_w_full().truncate())
                        .on_click(cx.listener(move |this, _, _, cx| this.tiny_join(room_id.clone(), cx))),
                );
            }
        }
        if page.may.invite {
            let invite = if compact {
                icon_button("tiny-home-invite", "icons/user-plus.svg", false).size(px(tokens::TOUCH)).aria_label("Invite")
            } else {
                button_with_icon("tiny-home-invite", ButtonKind::Ghost, "icons/user-plus.svg", "Invite")
            };
            actions = actions.child(invite.on_click(cx.listener(|this, _, window, cx| this.tiny_open_modal(super::Modal::Invite, window, cx))));
        }
        actions = actions.child(
            icon_button("tiny-home-settings", "icons/settings.svg", false)
                .aria_label("Server settings")
                .when(compact, |button| button.size(px(tokens::TOUCH)))
                .tooltip(tip("Server settings", None))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(|this, _, window, cx| this.tiny_open_settings(SettingsPage::Overview, None, window, cx))),
        );
        // On phones the server switcher above the tabs already names this server, and Join has a
        // line of its own: its name can be long.
        let identity = if compact {
            div()
                .flex()
                .flex_col()
                .gap(px(8.))
                .child(div().flex().items_center().gap(px(8.)).child(facts.flex_1()).child(actions.mr(px(-14.))))
                .children(join.map(|join| div().flex().child(join)))
        } else {
            div()
                .flex()
                .items_center()
                .gap(px(12.))
                .child(Avatar::named(&page.name, 48.).shape(Shape::Place).image_at(page.icon()).build())
                .child(div().flex_1().min_w_0().flex().flex_col().gap(px(2.)).child(div().min_w_0().truncate().type_headline().text_color(theme::text()).child(page.name.clone())).child(facts))
                .children(join)
                .child(actions)
        };
        parts::level(div())
            .flex()
            .flex_col()
            .gap(px(12.))
            .child(identity)
            .children(description.map(|words| div().id("tiny-home-description").when(!compact, |label| label.line_clamp(2).tooltip(tip(words.clone(), None))).type_ui().text_color(theme::text_soft()).child(words)))
            .children(welcome.map(home_welcome))
    }

    /// The calls with someone in them, a row each: voice channels, then group direct messages.
    fn tiny_happening_now(&self, page: &Page, chats: &[Rc<Conversation>], cx: &mut Context<Self>) -> Option<Div> {
        let mut rows: Vec<AnyElement> = page.community.rooms.iter().filter(|room| !room.participants.is_empty()).map(|room| self.tiny_voice_row(page, room, cx)).collect();
        let calls = chats.iter().filter(|chat| chat.kind == ConversationKind::Group && chat.occupants.as_ref().is_some_and(|occupants| occupants.total > 0));
        rows.extend(calls.map(|chat| self.tiny_group_call_row(chat, cx)));
        (!rows.is_empty()).then(|| parts::section("Happening now", None).children(rows))
    }

    fn tiny_voice_row(&self, page: &Page, room: &TinyRoom, cx: &mut Context<Self>) -> AnyElement {
        let mine = page.mine == Some(room.id.as_str());
        let active_call = self.tiny_call().filter(|call| call.conversation.id == room.id && call.state == protocol::CallState::Joined);
        let sharing = room.participants.iter().any(|seat| seat.sharing) || active_call.as_ref().is_some_and(|call| call.video.iter().any(|stream| stream.content == protocol::Content::Share));
        let camera = room.participants.iter().any(|seat| seat.camera)
            || active_call.as_ref().is_some_and(|call| call.video.iter().any(|stream| matches!(stream.content, protocol::Content::Camera | protocol::Content::Speaker)));
        let names: Vec<String> = room.participants.iter().map(|seat| model::name_by_id(page.community, &seat.user_id)).collect();
        let faces = parts::faces(room.participants.iter().zip(&names).map(|(seat, name)| (page.key(&seat.user_id), name.clone(), page.picture(&seat.user_id))));
        let line = parts::names_line(&names.iter().map(String::as_str).collect::<Vec<_>>(), names.len());
        let end: AnyElement = if mine {
            here()
        } else if model::full(room) {
            button_disabled("Full").into_any_element()
        } else if self.tiny_state.call_busy || !page.community.allowed("community.calls.join") {
            button_disabled("Join").into_any_element()
        } else {
            let room_id = room.id.clone();
            parts::live_button(format!("tiny-home-join-{}", room.id), "Join", &room.name)
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.tiny_join(room_id.clone(), cx);
                }))
                .into_any_element()
        };
        let mark = |id: &str, icon, words: &'static str| {
            div().id(SharedString::from(format!("{id}-{}", room.id))).flex_none().tooltip(tip(words, None)).child(glyph(icon, 16., theme::text_soft()))
        };
        let end = div()
            .flex()
            .items_center()
            .gap(px(8.))
            .when(sharing, |end| end.child(mark("tiny-home-sharing", "icons/monitor-up.svg", "Someone is sharing their screen")))
            .when(camera, |end| end.child(mark("tiny-home-camera", "icons/video.svg", "Camera on")))
            .child(end);
        // The number is only news where there is a limit: the line under it says who.
        let place = if room.user_limit > 0 { model::occupancy(room) } else { String::new() };
        let room_id = room.id.clone();
        parts::live(format!("tiny-home-room-{}", room.id), "icons/volume-2.svg", room.name.clone(), place, faces, line, end)
            .aria_label(room.name.clone())
            .on_click(cx.listener(move |this, _, _, cx| this.tiny_pick_channel(Some(room_id.clone()), cx)))
            .into_any_element()
    }

    fn tiny_group_call_row(&self, chat: &Rc<Conversation>, cx: &mut Context<Self>) -> AnyElement {
        let people = chat.occupants.as_ref().map(|occupants| occupants.people.as_slice()).unwrap_or_default();
        let total = chat.occupants.as_ref().map_or(0, |occupants| occupants.total) as usize;
        let faces = parts::faces(people.iter().map(|person| {
            (person.person.clone(), person.name.clone(), person.avatar.as_ref().and_then(|file| file.path.as_deref()).map(std::path::PathBuf::from))
        }));
        let line = parts::names_line(&people.iter().map(|person| person.name.as_str()).collect::<Vec<_>>(), total);
        let mine = self.snapshot.as_ref().and_then(|snapshot| snapshot.call.as_ref()).is_some_and(|call| call.conversation == chat.key);
        let end: AnyElement = if mine {
            here()
        } else {
            let key = chat.key.clone();
            parts::live_button(format!("tiny-home-group-join-{}", chat.key.id), "Join", &chat.title)
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.call_start(key.clone(), cx);
                }))
                .into_any_element()
        };
        let (key, title) = (chat.key.clone(), chat.title.clone());
        parts::live(format!("tiny-home-group-{}", chat.key.id), "icons/phone.svg", chat.title.clone(), String::new(), faces, line, end)
            .aria_label(chat.title.clone())
            .on_click(cx.listener(move |this, _, _, cx| this.select(key.clone(), &title, cx)))
            .into_any_element()
    }

    /// A conversation of this server: every one is here, so a channel shows its hash.
    fn tiny_home_chat(&self, prefix: &'static str, chat: &Rc<Conversation>, time: String, cx: &mut Context<Self>) -> AnyElement {
        self.home_conversation(prefix, chat, parts::Shown { mark: false, one_place: true, place: String::new(), time }, cx).into_any_element()
    }

    /// A channel's latest words, as whose they are: their face, "Mara in #general", what they said.
    fn tiny_last_words(&self, page: &Page, chat: &Rc<Conversation>, member: &TinyMember, time: String, cx: &mut Context<Self>) -> AnyElement {
        let name = model::name_of(member);
        let said = format!("{} in {}", said::person(&member.user_id, &name), said::chat(&chat.key.id, &chat.title));
        let words = self.catch_up_preview(&Conversation { preview_from: String::new(), preview_mine: false, ..Conversation::clone(chat) });
        let badge = row_badge(chat);
        let tone = if badge.is_some() { theme::text() } else { theme::text_soft() };
        let picked = chat.clone();
        parts::row(
            format!("tiny-home-item-c-{}", chat.key.id),
            Avatar::new(&page.key(&member.user_id), &name, theme::row_avatar()).image_at(page.picture(&member.user_id)).build(),
            div()
                .child(self.tiny_said(SharedString::from(format!("tiny-home-said-c-{}", chat.key.id)), page, &said, theme::canvas(), cx))
                .when(!words.is_empty(), |lines| lines.child(div().min_w_0().truncate().type_small().text_color(tone).child(words))),
            Some(parts::end(time, Some(badge.unwrap_or_else(div)))),
        )
        .aria_label(said::plain(&said))
        .on_click(cx.listener(move |this, _, _, cx| this.pick_row(&picked, cx)))
        .into_any_element()
    }

    fn tiny_timeline_row(&self, page: &Page, item: &TimelineItem, cx: &mut Context<Self>) -> AnyElement {
        let time = time::clock(item.at);
        let line_id = SharedString::from(format!("tiny-home-said-{}", item.id));
        let (said, action, reason, count) = match &item.entry {
            Entry::Channel(chat) => {
                return match last_writer(page, chat) {
                    Some(member) => self.tiny_last_words(page, chat, member, time, cx),
                    None => self.tiny_home_chat("tiny-home-item", chat, time, cx),
                }
            }
            Entry::Joined { user_id, name } => (format!("{} joined", said::person(user_id, name)), "member.join", "", 1),
            Entry::Audit { action, said, reason, count } => (said.clone(), action.as_str(), reason.as_str(), *count),
        };
        let words = div()
            .child(
                div()
                    .flex()
                    .items_baseline()
                    .gap(px(6.))
                    .child(self.tiny_said(line_id, page, &said, theme::canvas(), cx))
                    .when(count > 1, |line| line.child(div().flex_none().type_small().text_color(theme::text_faint()).child(format!("×{count}")))),
            )
            .when(!reason.is_empty(), |words| words.child(div().min_w_0().truncate().type_small().text_color(theme::text_faint()).child(reason.to_owned())));
        let target = item.target.clone();
        // Whoever the row leads to has their menu under the right button, as in the People list.
        let person = match &item.target {
            Target::Person(id) if page.community.member(id).is_some() => Some(id.clone()),
            _ => None,
        };
        parts::row(format!("tiny-home-item-{}", item.id), said::lead(page, &said, audit_icon(action), theme::canvas()), words, Some(parts::end(time, (!reason.is_empty()).then(div))))
            // One line with a small face: closer together than the conversations' two.
            .min_h(px(theme::row_height(theme::ROW_MID) + 4.))
            .aria_label(said::plain(&said))
            .on_click(cx.listener(move |this, _, window, cx| this.tiny_home_go(target.clone(), window, cx)))
            .when_some(person, |row, user_id| {
                row.on_mouse_down(
                    MouseButton::Right,
                    cx.listener(move |this, event: &gpui::MouseDownEvent, _, cx| this.tiny_open_float(super::Float::Person { user_id: user_id.clone(), at: event.position }, cx)),
                )
            })
            .into_any_element()
    }
}

/// Who wrote a channel's latest words. The preview has their name alone, so two people who share
/// one are neither.
fn last_writer<'a>(page: &Page<'a>, chat: &Conversation) -> Option<&'a TinyMember> {
    let community = page.community;
    if chat.preview_mine {
        return community.member(page.me);
    }
    let from = chat.preview_from.trim();
    let mut named = community.members.iter().filter(|member| !from.is_empty() && model::name_of(member) == from);
    named.next().filter(|_| named.next().is_none())
}

/// In place of Join on the call I am in.
fn here() -> AnyElement {
    div().flex_none().type_small().text_color(theme::positive()).child("You're here").into_any_element()
}

/// "8 members · 3 online · 2 in voice", leaving out a call nobody is in.
fn counts(page: &Page) -> String {
    let members = page.community.members.len();
    let online = if page.live { page.community.online.len() } else { members };
    let in_voice: usize = page.community.rooms.iter().map(|room| room.participants.len()).sum();
    let mut words = format!("{} · {online} online", plural(members, "member", "members"));
    if in_voice > 0 {
        words.push_str(&format!(" · {in_voice} in voice"));
    }
    words
}

/// What the server's admins wrote to new people, under the header: two lines at most, the whole
/// of it on hover, with a rule rather than a box.
fn home_welcome(welcome: String) -> gpui::Stateful<Div> {
    div()
        .id("tiny-home-welcome")
        .pl(px(12.))
        .border_l_2()
        .border_color(theme::border())
        .flex()
        .flex_col()
        .gap(px(2.))
        .tooltip(tip(welcome.clone(), None))
        .child(section_label("Welcome", None))
        .child(div().line_clamp(2).type_ui().text_color(theme::text_soft()).child(welcome))
}

thread_local! {
    static LOGGED: std::cell::Cell<Option<(Filter, usize, usize)>> = const { std::cell::Cell::new(None) };
}

/// Says once what the Activity list shows, for the lab and for a bug report: how many rows, and
/// how many of them are sign-in or setup chatter (none, under All).
fn log_shown(filter: Filter, items: &[TimelineItem]) {
    let quiet = items.iter().filter(|item| item.class == Class::Security).count();
    let seen = Some((filter, items.len(), quiet));
    if LOGGED.with(|cell| cell.replace(seen)) != seen {
        tracing::info!("tinyclient: tiny home: {} activity shows {} rows, {quiet} of them sign-in or setup", filter.label(), items.len());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::{AccountKey, Network, TinyAccess, TinyBan, TinyInvite, TinyMember, TinyServerInfo, TINY_EVERYONE_DEFAULT};

    const NOW: i64 = 1_800_000_000;

    fn stamp(unix: i64) -> String {
        // `tiny_unix` reads `YYYY-MM-DDTHH:MM:SS`; days since the epoch, civil from days.
        let days = unix.div_euclid(86_400);
        let secs = unix.rem_euclid(86_400);
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z.rem_euclid(146_097);
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let day = doy - (153 * mp + 2) / 5 + 1;
        let month = if mp < 10 { mp + 3 } else { mp - 9 };
        let year = yoe + era * 400 + i64::from(month <= 2);
        format!("{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z", secs / 3600, secs % 3600 / 60, secs % 60)
    }

    fn account() -> AccountKey {
        AccountKey { network: Network::Tiny, account: "host".into() }
    }

    fn may_all() -> May {
        May {
            invite: true,
            invite_options: true,
            invite_roles: true,
            invite_forever: true,
            read_invites: true,
            make_room: true,
            edit_room: true,
            delete_room: true,
            categories: true,
            layout: true,
            edit_server: true,
            manage_roles: true,
            read_audit: true,
            read_bans: true,
            see_email: true,
            owner: true,
        }
    }

    fn may_none() -> May {
        May::default()
    }

    fn channel(id: &str, title: &str, updated: i64, unread: u32, mentions: u32) -> Rc<Conversation> {
        let mut chat = Conversation::new(Key::new(&account(), id), ConversationKind::Channel, title);
        chat.updated = updated;
        chat.unread = unread;
        chat.mentions = mentions;
        chat.preview = format!("last words in {title}");
        Rc::new(chat)
    }

    fn direct(id: &str, title: &str, unread: u32) -> Rc<Conversation> {
        let mut chat = Conversation::new(Key::new(&account(), id), ConversationKind::Direct, title);
        chat.updated = NOW - 60;
        chat.unread = unread;
        Rc::new(chat)
    }

    fn audit(id: i64, action: &str, at: i64) -> TinyAudit {
        TinyAudit { id, actor_id: Some("adm".into()), action: action.into(), subject: String::new(), detail: "{}".into(), created_at: stamp(at), actor_name: "Ada".into(), subject_user_id: Some("mem".into()), subject_name: "Mo".into(), reason: String::new() }
    }

    fn member(id: &str, name: &str, joined: i64) -> TinyMember {
        TinyMember { user_id: id.into(), display_name: name.into(), created_at: stamp(joined), ..TinyMember::default() }
    }

    fn community(tier_bits: Option<TinyAccess>) -> TinyCommunity {
        let mut community = model::blank_community();
        community.members = vec![member("adm", "Ada", NOW - 10 * 86_400), member("mem", "Mo", NOW - 3 * 3_600)];
        community.access = tier_bits;
        community
    }

    #[test]
    fn filters_follow_what_the_account_may_read() {
        assert_eq!(filters_for(&may_none(), RoleTier::Member), [Filter::All, Filter::Channels, Filter::People]);
        let mut moderator = may_none();
        moderator.read_audit = true;
        assert_eq!(filters_for(&moderator, RoleTier::Moderator), [Filter::All, Filter::Channels, Filter::People, Filter::Moderation]);
        assert_eq!(filters_for(&may_all(), RoleTier::Admin), [Filter::All, Filter::Channels, Filter::People, Filter::Moderation, Filter::Admin]);
        // Audit rights without admin power is no Admin chip.
        assert!(!filters_for(&moderator, RoleTier::Member).contains(&Filter::Admin));
    }

    #[test]
    fn a_filter_no_longer_offered_falls_back_to_all() {
        let offered = filters_for(&may_none(), RoleTier::Member);
        assert_eq!(clamp_filter(Filter::People, &offered), Filter::People);
        assert_eq!(clamp_filter(Filter::Admin, &offered), Filter::All);
        assert_eq!(clamp_filter(Filter::Moderation, &offered), Filter::All);
    }

    #[test]
    fn a_member_is_told_of_mentions_and_direct_messages_and_nothing_else() {
        let mut community = community(None);
        community.bans = vec![TinyBan { user_id: "x".into(), expires_at: Some(stamp(NOW + 3_600)), ..TinyBan::default() }];
        let chats = vec![channel("g", "general", NOW - 100, 4, 2), channel("q", "quiet", NOW - 200, 1, 0), direct("d", "Bo", 3)];
        assert_eq!(attention_chats(&chats).iter().map(|chat| chat.title.as_str()).collect::<Vec<_>>(), ["general", "Bo"]);
        assert!(build_attention(&community, &may_none(), RoleTier::Member, NOW).is_empty());
        // Muted conversations stay quiet.
        let mut muted = Conversation::new(Key::new(&account(), "m"), ConversationKind::Channel, "muted");
        muted.muted = true;
        muted.mentions = 5;
        assert!(attention_chats(&[Rc::new(muted)]).is_empty());
    }

    #[test]
    fn a_channel_that_mentions_me_is_not_listed_again_with_the_rest() {
        let community = community(None);
        let chats = vec![channel("g", "general", NOW - 100, 4, 2), channel("q", "quiet", NOW - 200, 1, 0)];
        let channels = |filter, above: &[Rc<Conversation>]| {
            let items = build_timeline(&community, &not_above(&chats, above), &may_none(), RoleTier::Member, filter);
            items.into_iter().filter(|item| item.class == Class::Channels).map(|item| item.id).collect::<Vec<_>>()
        };
        assert_eq!(channels(Filter::All, &attention_chats(&chats)), ["c-q"]);
        // Under Channels nothing stands above the list, so all of them are in it.
        assert_eq!(channels(Filter::Channels, &[]), ["c-g", "c-q"]);
    }

    #[test]
    fn moderators_see_timeouts_and_bans_that_end_soon() {
        let mut community = community(Some(TinyAccess { owner: false, roles: vec![], permissions: TINY_EVERYONE_DEFAULT | protocol::TINY_TIMEOUT_MEMBERS | protocol::TINY_BAN_MEMBERS, rank: 1 }));
        community.members[1].timeout_until = Some(stamp(NOW + 7_200));
        community.members[0].timeout_until = Some(stamp(NOW - 7_200));
        community.bans = vec![
            TinyBan { user_id: "a".into(), expires_at: Some(stamp(NOW + 2 * 86_400)), ..TinyBan::default() },
            TinyBan { user_id: "b".into(), expires_at: Some(stamp(NOW + 10 * 86_400)), ..TinyBan::default() },
            TinyBan { user_id: "c".into(), expires_at: None, ..TinyBan::default() },
        ];
        let mut may = may_none();
        may.read_bans = true;
        let items = build_attention(&community, &may, RoleTier::Moderator, NOW);
        let ids: Vec<_> = items.iter().map(|item| item.id).collect();
        assert_eq!(ids, ["timeouts", "bans"]);
        assert_eq!(items[0].text, "1 member timed out · next ends in 2 h");
        assert_eq!(items[1].text, "1 temporary ban ends within 3 days");
        // A plain member never sees them, even where the data is in hand.
        assert!(build_attention(&community, &may, RoleTier::Member, NOW).is_empty());
    }

    #[test]
    fn admins_see_lapsing_invites_and_owners_see_unfinished_setup() {
        let mut community = community(Some(TinyAccess { owner: true, roles: vec![], permissions: 0, rank: 9 }));
        let invite = |id: &str, role: &str, expires: i64, accepted: bool, uses: u32| TinyInvite {
            id: id.into(),
            role: role.into(),
            expires_at: stamp(expires),
            accepted_at: accepted.then(|| stamp(NOW - 5)),
            uses,
            ..TinyInvite::default()
        };
        community.invites = vec![invite("soon", "member", NOW + 3_600, false, 0), invite("later", "member", NOW + 3 * 86_400, false, 0), invite("used", "member", NOW + 3_600, true, 1), invite("own", "owner", NOW + 30 * 86_400, false, 0)];
        let mut may = may_all();
        may.owner = true;
        let items = build_attention(&community, &may, RoleTier::Admin, NOW);
        assert_eq!(items.iter().map(|item| item.id).collect::<Vec<_>>(), ["invites"], "an admin is not told of the owner's setup");
        assert_eq!(items[0].text, "1 invite expires within a day");
        let items = build_attention(&community, &may, RoleTier::Owner, NOW);
        assert_eq!(items.iter().map(|item| item.id).collect::<Vec<_>>(), ["invites", "owner-invite"]);
        assert_eq!(items[1].target, Target::Settings(SettingsPage::Invites));
        // Without the right to read invites, an admin sees no invite rows.
        let mut blind = may;
        blind.read_invites = false;
        assert!(build_attention(&community, &blind, RoleTier::Admin, NOW).is_empty());
    }

    #[test]
    fn the_timeline_is_newest_first_and_a_join_is_not_said_twice() {
        let mut community = community(None);
        // The audit log says Mo accepted an invite; the member list already says Mo joined.
        let mut accepted = audit(1, "invite.accept", NOW - 3 * 3_600);
        accepted.subject_user_id = Some("mem".into());
        // And someone who has since left: only the log remembers.
        let mut gone = audit(2, "invite.accept", NOW - 2 * 86_400);
        gone.subject_user_id = Some("gone".into());
        gone.subject_name = "Gus".into();
        community.audit = vec![accepted, gone, audit(3, "member.ban", NOW - 86_400)];
        let chats = vec![channel("g", "general", NOW - 600, 2, 0)];
        let mut may = may_none();
        may.read_audit = true;
        let items = build_timeline(&community, &chats, &may, RoleTier::Moderator, Filter::All);
        let ids: Vec<_> = items.iter().map(|item| item.id.as_str()).collect();
        assert_eq!(ids, ["c-g", "j-mem", "a-3", "a-2", "j-adm"]);
        assert!(matches!(&items[0].entry, Entry::Channel(chat) if chat.unread == 2));
        assert!(matches!(&items[2].entry, Entry::Audit { said, .. } if said::plain(said) == "Ada banned Mo"));
        // Without the right to read the log, only channels and joins are there.
        let plain = build_timeline(&community, &chats, &may_none(), RoleTier::Member, Filter::All);
        assert_eq!(plain.iter().map(|item| item.id.as_str()).collect::<Vec<_>>(), ["c-g", "j-mem", "j-adm"]);
    }

    #[test]
    fn filters_and_roles_scope_the_timeline() {
        let mut community = community(None);
        community.audit = vec![audit(1, "member.ban", NOW - 100), audit(2, "role.update", NOW - 200), audit(3, "channel.create", NOW - 300)];
        let chats = vec![channel("g", "general", NOW - 50, 0, 0)];
        let ids = |tier, filter| build_timeline(&community, &chats, &may_all(), tier, filter).into_iter().map(|item| item.id).collect::<Vec<_>>();
        assert_eq!(ids(RoleTier::Admin, Filter::Moderation), ["a-1"]);
        assert_eq!(ids(RoleTier::Admin, Filter::Admin), ["a-2"]);
        assert_eq!(ids(RoleTier::Admin, Filter::Channels), ["c-g", "a-3"]);
        assert_eq!(ids(RoleTier::Admin, Filter::People), ["j-mem", "j-adm"]);
        // A moderator's All leaves out what is the admins' to see.
        assert_eq!(ids(RoleTier::Moderator, Filter::All), ["c-g", "a-1", "a-3", "j-mem", "j-adm"]);
        assert!(ids(RoleTier::Moderator, Filter::Admin).is_empty());
    }

    #[test]
    fn sign_in_and_setup_chatter_stays_under_admin_and_repeats_fold() {
        let mut community = community(None);
        let mut by_setup = audit(4, "passkey.claim_link", NOW - 400);
        by_setup.actor_id = None;
        by_setup.actor_name = String::new();
        community.audit = vec![audit(1, "passkey.add", NOW - 100), audit(2, "passkey.add", NOW - 110), audit(3, "passkey.claim", NOW - 300), by_setup, audit(5, "member.ban", NOW - 500)];
        let ids = |tier, filter| build_timeline(&community, &[], &may_all(), tier, filter).into_iter().map(|item| item.id).collect::<Vec<_>>();
        // All is what people did: the ban and the joins, no passkeys.
        assert_eq!(ids(RoleTier::Owner, Filter::All), ["a-5", "j-mem", "j-adm"]);
        // Admin has them, the two passkeys Ada added one after the other as one row.
        assert_eq!(ids(RoleTier::Owner, Filter::Admin), ["a-1", "a-3", "a-4"]);
        let admin = build_timeline(&community, &[], &may_all(), RoleTier::Owner, Filter::Admin);
        assert!(matches!(&admin[0].entry, Entry::Audit { said, count: 2, .. } if said::plain(said) == "Ada added a passkey"));
        assert!(matches!(&admin[2].entry, Entry::Audit { said, count: 1, .. } if said::plain(said) == "Server setup created a passkey link for Mo"));
        // A moderator never sees them.
        assert!(ids(RoleTier::Moderator, Filter::All).iter().all(|id| id != "a-1" && id != "a-3"));
        // A ban of someone else is not a repeat.
        let mut other = audit(6, "member.ban", NOW - 501);
        other.subject_user_id = Some("adm".into());
        community.audit.push(other);
        let moderation: Vec<_> = build_timeline(&community, &[], &may_all(), RoleTier::Owner, Filter::Moderation).into_iter().map(|item| item.id).collect();
        assert_eq!(moderation, ["a-5", "a-6"]);
    }

    #[test]
    fn the_timeline_is_capped() {
        let mut community = community(None);
        // Each about someone else, so none folds into the one before.
        community.audit = (0..60).map(|i| TinyAudit { subject_user_id: Some(format!("u{i}")), ..audit(i, "member.ban", NOW - i * 60) }).collect();
        let items = build_timeline(&community, &[], &may_all(), RoleTier::Admin, Filter::All);
        assert_eq!(items.len(), TIMELINE_CAP);
        assert!(items.windows(2).all(|pair| pair[0].at >= pair[1].at));
    }

    #[test]
    fn rows_lead_where_they_are_dealt_with() {
        let community = community(None);
        assert_eq!(audit_target(&community, &audit(1, "member.ban", NOW)), Target::Person("mem".into()));
        assert_eq!(audit_target(&community, &audit(2, "role.update", NOW)), Target::Settings(SettingsPage::Roles));
        assert_eq!(audit_target(&community, &audit(3, "invite.create", NOW)), Target::Settings(SettingsPage::Invites));
        assert_eq!(audit_target(&community, &audit(4, "room.delete", NOW)), Target::Settings(SettingsPage::Channels));
        assert_eq!(audit_target(&community, &audit(5, "server.update", NOW)), Target::Settings(SettingsPage::Overview));
        let mut stranger = audit(6, "member.kick", NOW);
        stranger.subject_user_id = Some("nobody".into());
        assert_eq!(audit_target(&community, &stranger), Target::Settings(SettingsPage::Audit));
    }

    #[test]
    fn items_group_under_their_day() {
        let item = |id: &str, at: i64| TimelineItem { id: id.into(), at, class: Class::People, entry: Entry::Joined { user_id: id.into(), name: id.into() }, target: Target::Person(id.into()) };
        let items = vec![item("a", 3 * 86_400 + 500), item("b", 3 * 86_400 + 100), item("c", 86_400 + 5), item("d", 5)];
        let groups = group_by_day_with(items, |a, b| a / 86_400 == b / 86_400, |at| format!("day {}", at / 86_400));
        assert_eq!(groups.iter().map(|group| group.label.as_str()).collect::<Vec<_>>(), ["day 3", "day 1", "day 0"]);
        assert_eq!(groups.iter().map(|group| group.items.len()).collect::<Vec<_>>(), [2, 1, 1]);
        assert!(group_by_day_with(Vec::new(), |_, _| true, |_| String::new()).is_empty());
    }

    #[test]
    fn an_unfinished_setup_is_the_owners_to_hear() {
        // Setup is "offered" by the server's capability and unfinished while it has no completion time.
        let mut community = community(Some(TinyAccess { owner: true, roles: vec![], permissions: 0, rank: 9 }));
        community.capabilities.features.push(protocol::TINY_FEATURE_FIRST_RUN_SETUP.to_owned());
        community.server = Some(TinyServerInfo { setup_completed_at: String::new(), ..TinyServerInfo::default() });
        let items = build_attention(&community, &may_all(), RoleTier::Owner, NOW);
        assert!(items.iter().any(|item| item.id == "privacy-setup" && item.target == Target::Settings(SettingsPage::Privacy)));
        let finished = TinyServerInfo { setup_completed_at: stamp(NOW - 86_400), ..TinyServerInfo::default() };
        community.server = Some(finished);
        assert!(build_attention(&community, &may_all(), RoleTier::Owner, NOW).iter().all(|item| item.id != "privacy-setup"));
    }
}
