//! Audit log: what was done on the server, newest first, each as a sentence with names ("Mara
//! Okafor gave Leila Haddad new roles."), a glyph for its kind, how long ago and the exact time,
//! and the reason when one was given. Filter by who did it and by kind; older entries come a
//! page at a time (`TinyAudit`). The server setup's rows (one per owner invite it printed) read as
//! one line.
//!
//! On a server older than audit queries, the entries the page was read with are all there is:
//! no filters, no paging.

use super::kit::{self, card};
use super::page_head;
use crate::client::ask;
use crate::gui::components::place::{anchor, placed, Layer, Place};
use crate::gui::components::{button, button_disabled, menu, menu_item_check, ButtonKind};
use crate::gui::state::Shell;
use crate::gui::theme::{self, Type};
use crate::gui::time;
use crate::gui::tiny::{model, said};
use crate::gui::tiny::Page as Facts;
use gpui::{canvas, div, prelude::*, px, AnyElement, Bounds, Context, Pixels, SharedString, Window};
use protocol::{Request, Response, TinyAudit, TinyAuditFilter, TinyCommunity, TINY_FEATURE_AUDIT_QUERY};
use serde_json::Value;
use std::cell::Cell;
use std::rc::Rc;

/// Rows read per page.
pub(in crate::gui) const PAGE: u32 = 50;

/// The kinds the filter offers, with the action prefix each asks for.
pub(in crate::gui) const KINDS: [(&str, &str); 9] = [
    ("Everything", ""),
    ("Members", "member."),
    ("Roles", "role."),
    ("Invites", "invite."),
    ("Voice channels", "room."),
    ("Text channels", "channel."),
    ("Categories", "category."),
    ("Voice moderation", "call."),
    ("Server", "server."),
];

/// Which filter list is open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::gui) enum Pick {
    Person,
    Kind,
}

/// The entries read so far for the filters chosen, and where the reading is.
#[derive(Default)]
pub(in crate::gui) struct Draft {
    pub rows: Vec<TinyAudit>,
    pub loading: bool,
    /// The first page has been asked for.
    pub asked: bool,
    /// The last page read was short: there is nothing older.
    pub end: bool,
    pub error: Option<String>,
    pub actor: Option<String>,
    pub kind: &'static str,
    pub open: Option<Pick>,
    /// Bumped when the filters change, so an answer for old filters is dropped.
    pub epoch: u64,
    pub person_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    pub kind_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
}

/// Rows with the server setup's run of rows read as one: each row and how many it stands for.
pub(in crate::gui) fn collapse(rows: &[TinyAudit]) -> Vec<(&TinyAudit, usize)> {
    let mut out: Vec<(&TinyAudit, usize)> = Vec::new();
    for row in rows {
        match out.last_mut() {
            Some((last, count)) if last.action == "bootstrap" && row.action == "bootstrap" => *count += 1,
            _ => out.push((row, 1)),
        }
    }
    out
}

/// Who did it: the name the server sent, else theirs on the page, else the server itself.
fn actor(community: &TinyCommunity, row: &TinyAudit) -> String {
    let id = row.actor_id.as_deref().filter(|id| !id.is_empty());
    match (row.actor_name.trim(), id) {
        ("", None) => "Server setup".to_owned(),
        ("", Some(id)) => said::person(id, &model::name_by_id(community, id)),
        (name, id) => said::person(id.unwrap_or_default(), name),
    }
}

/// To whom: the name the server sent, else theirs on the page, else from the detail.
fn subject_id<'a>(row: &'a TinyAudit, detail: &'a Value) -> &'a str {
    row.subject_user_id.as_deref().or_else(|| detail.get("user_id").and_then(Value::as_str)).unwrap_or_default()
}

fn subject(community: &TinyCommunity, row: &TinyAudit, detail: &Value) -> Option<String> {
    let id = subject_id(row, detail);
    if !row.subject_name.trim().is_empty() {
        return Some(said::person(id, row.subject_name.trim()));
    }
    community.member(id).map(|member| said::person(id, &model::name_of(member)))
}

fn place(role: &str) -> &'static str {
    match role.to_ascii_lowercase().as_str() {
        "owner" => "an owner",
        "admin" => "an admin",
        _ => "a member",
    }
}

/// "A", "A and B", "A, B and C".
fn list(names: &[String]) -> String {
    match names {
        [] => String::new(),
        [one] => one.clone(),
        [most @ .., last] => format!("{} and {last}", most.join(", ")),
    }
}

/// " until 11:42 AM" while it is still `on`, else " for 10 minutes": how long after the row was
/// written `until` is. Nothing without both times.
fn lasting(row: &TinyAudit, until: Option<&str>, on: bool, now: i64) -> String {
    if let Some(ends) = until.filter(|_| on).and_then(protocol::tiny_unix).filter(|ends| *ends > now) {
        return format!(" until {}", if time::same_day(now, ends) { time::clock(ends) } else { time::date(ends) });
    }
    let Some(minutes) = until.and_then(protocol::tiny_unix).zip(protocol::tiny_unix(&row.created_at)).map(|(until, from)| (until - from + 30) / 60).filter(|minutes| *minutes > 0) else {
        return String::new();
    };
    let (count, unit) = match minutes {
        ..60 => (minutes, "minute"),
        60..1_440 => ((minutes + 30) / 60, "hour"),
        _ => ((minutes + 720) / 1_440, "day"),
    };
    format!(" for {count} {unit}{}", if count == 1 { "" } else { "s" })
}

/// What one row says, as plain words.
pub(in crate::gui) fn sentence(community: &TinyCommunity, row: &TinyAudit, count: usize) -> String {
    said::plain(&marked(community, row, count))
}

/// What one row says, as a sentence whose names are marked (`tiny::said`). `count` is how many
/// setup rows it stands for.
pub(in crate::gui::tiny) fn marked(community: &TinyCommunity, row: &TinyAudit, count: usize) -> String {
    let detail: Value = serde_json::from_str(&row.detail).unwrap_or(Value::Null);
    let text = |key: &str| detail.get(key).and_then(Value::as_str).map(said::clean).filter(|text| !text.is_empty());
    let flag = |key: &str| detail.get(key).and_then(Value::as_bool);
    let now = kit::now();
    let target = subject_id(row, &detail);
    let who = actor(community, row);
    let about = subject(community, row, &detail);
    let whom = about.clone().unwrap_or_else(|| "someone".to_owned());
    let named = |what: &str| text("name").map_or_else(|| format!("a {what}"), |name| format!("the {what} {name}"));
    // The log keeps ids, and a name only for some acts; the page knows the name of what is still here.
    let role_by = |id: &str| community.roles.iter().find(|role| role.id == id).map(|role| if role.default { "everyone".to_owned() } else { said::role(id, &role.name) });
    let role = || match (text("id"), text("name")) {
        (id, Some(name)) => format!("the role {}", said::role(&id.unwrap_or_default(), &name)),
        (Some(id), None) => role_by(&id).map_or_else(|| "a role".to_owned(), |role| format!("the role {role}")),
        _ => "a role".to_owned(),
    };
    let room_by = |id: &str| community.rooms.iter().find(|room| room.id == id).map(|room| said::room(id, &room.name));
    let room = || text("name").map(|name| said::room(&text("id").unwrap_or_default(), &name)).or_else(|| text("id").and_then(|id| room_by(&id))).unwrap_or_else(|| "a voice channel".to_owned());
    let chat_by = |id: &str| community.channels.iter().find(|channel| channel.id == id).map(|channel| said::chat(id, &channel.name));
    let chat = || text("name").map(|name| said::chat(&text("id").unwrap_or_default(), &name)).or_else(|| text("id").and_then(|id| chat_by(&id))).unwrap_or_else(|| "a text channel".to_owned());
    let in_chat = || text("channel_id").and_then(|id| chat_by(&id)).map(|chat| format!(" in {chat}")).unwrap_or_default();
    let in_room = || text("room_id").and_then(|id| room_by(&id)).map(|room| format!(" in {room}")).unwrap_or_default();
    let access = |place: String| match text("role_id").and_then(|id| role_by(&id)) {
        Some(role) => format!("{who} changed what {role} can do in {place}."),
        None => format!("{who} changed who may do what in {place}."),
    };
    // The one thing a change was of, when it was one.
    let only = |changes: Option<&Value>| {
        let mut keys = changes.and_then(Value::as_object)?.keys().map(String::as_str);
        keys.next().filter(|_| keys.next().is_none()).map(str::to_owned)
    };
    match row.action.as_str() {
        "bootstrap" if count > 1 => {
            format!("The server was set up, and {count} owner invites were printed.")
        }
        "bootstrap" => "The server was set up, and an owner invite was printed.".to_owned(),
        "server.update" => match only(Some(&detail)).as_deref() {
            Some("name") => format!("{who} renamed the server to {}.", text("name").unwrap_or_else(|| "a new name".to_owned())),
            Some("description") => format!("{who} changed the server's description."),
            Some("welcome") => format!("{who} changed the server's welcome message."),
            Some("image_max_bytes" | "file_max_bytes") => format!("{who} changed how large a file may be."),
            _ => format!("{who} changed the server's settings."),
        },
        "server.icon" => format!("{who} changed the server's icon."),
        "account.avatar" => format!("{who} changed their picture."),
        "role.create" => format!("{who} created {}.", role()),
        "role.update" => {
            let now = said::role(&text("id").unwrap_or_default(), &text("name").unwrap_or_default());
            let was = detail.get("was").and_then(Value::as_object).filter(|_| text("name").is_some());
            let changed: Vec<&str> = was.map(|was| was.iter().filter(|(key, old)| detail.get(key.as_str()) != Some(*old)).map(|(key, _)| key.as_str()).collect()).unwrap_or_default();
            match changed[..] {
                ["name"] => format!("{who} renamed the role {} to {now}.", said::clean(was.and_then(|was| was.get("name")).and_then(Value::as_str).unwrap_or_default())),
                ["color"] => format!("{who} changed the colour of {now}."),
                ["permissions"] => format!("{who} changed what {now} can do."),
                _ => format!("{who} changed {}.", role()),
            }
        }
        "role.delete" => format!("{who} deleted {}.", role()),
        "role.order" => format!("{who} reordered the roles."),
        "member.roles" => {
            let roles = |key: &str| -> Vec<String> {
                let ids = detail.get(key).and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
                ids.iter().filter_map(Value::as_str).filter_map(role_by).collect()
            };
            match (list(&roles("added")), list(&roles("removed"))) {
                (added, removed) if added.is_empty() && removed.is_empty() => format!("{who} changed {whom}'s roles."),
                (added, removed) if removed.is_empty() => format!("{who} gave {whom} {added}."),
                (added, removed) if added.is_empty() => format!("{who} took {removed} from {whom}."),
                (added, removed) => format!("{who} gave {whom} {added} and took {removed}."),
            }
        }
        "member.role" => match text("role") {
            Some(role) => format!("{who} made {whom} {}.", place(&role)),
            None => format!("{who} changed {whom}'s role."),
        },
        "member.owner" => match flag("owner") {
            Some(false) => format!("{who} took ownership from {whom}."),
            _ => format!("{who} made {whom} an owner."),
        },
        "member.timeout" => match detail.get("until") {
            Some(Value::Null) => format!("{who} ended {whom}'s timeout."),
            until => format!("{who} timed out {whom}{}.", lasting(row, until.and_then(Value::as_str), community.member(target).is_some_and(|member| member.timeout_until.is_some()), now)),
        },
        "member.ban" => format!("{who} banned {whom}{}.", lasting(row, text("expires_at").as_deref(), community.bans.iter().any(|ban| ban.user_id == target), now)),
        "member.unban" => format!("{who} unbanned {whom}."),
        "member.remove" | "member.kick" => format!("{who} kicked {whom}."),
        "invite.create" => match text("label") {
            Some(label) => format!("{who} created an invite: “{label}”."),
            None => format!("{who} created an invite."),
        },
        "invite.revoke" => format!("{who} revoked an invite."),
        "invite.accept" => {
            let joined = if row.subject_name.is_empty() && row.subject_user_id.is_none() { who } else { whom };
            format!("{joined} joined with an invite.")
        }
        "category.create" => format!("{who} created {}.", named("category")),
        "category.update" | "category.rename" => format!("{who} renamed {}.", named("category")),
        "category.delete" => format!("{who} deleted {}.", named("category")),
        "layout.update" => format!("{who} rearranged the channels."),
        "room.create" => format!("{who} created {}.", room()),
        "room.rename" => format!("{who} renamed a voice channel to {}.", room()),
        "room.update" => match only(detail.get("changes")).as_deref() {
            Some("name") => format!("{who} renamed a voice channel to {}.", room()),
            Some("topic") => format!("{who} changed the topic of {}.", room()),
            Some("user_limit") => format!("{who} changed how many can join {}.", room()),
            Some("bitrate_kbps") => format!("{who} changed the sound quality of {}.", room()),
            Some("category_id" | "position") => format!("{who} moved {}.", room()),
            _ => format!("{who} changed {}.", room()),
        },
        "room.delete" => format!("{who} deleted {}.", room()),
        "room.override" => access(room()),
        "channel.create" => format!("{who} created {}.", chat()),
        "channel.update" => format!("{who} changed {}.", chat()),
        "channel.delete" => format!("{who} deleted {}.", chat()),
        "channel.override" => access(chat()),
        // The server writes deafening as `call.server_mute` with only `server_deafened` set.
        "call.server_mute" if flag("server_muted").is_none() && flag("server_deafened").is_some() => match flag("server_deafened") {
            Some(false) => format!("{who} let {whom} hear again{}.", in_room()),
            _ => format!("{who} server-deafened {whom}{}.", in_room()),
        },
        "call.server_mute" => match flag("server_muted") {
            Some(false) => format!("{who} let {whom} speak again{}.", in_room()),
            _ => format!("{who} server-muted {whom}{}.", in_room()),
        },
        "call.server_deafen" => match flag("server_deafened") {
            Some(false) => format!("{who} let {whom} hear again{}.", in_room()),
            _ => format!("{who} server-deafened {whom}{}.", in_room()),
        },
        // `room_id` is where they were, `to_room_id` where they are.
        "call.move" => format!("{who} moved {whom} to {}.", text("to_room_id").and_then(|id| room_by(&id)).unwrap_or_else(|| "another voice channel".to_owned())),
        "call.kick" | "call.disconnect" => format!("{who} disconnected {whom} from {}.", text("room_id").and_then(|id| room_by(&id)).unwrap_or_else(|| "a call".to_owned())),
        "call.share_end" => format!("{who} stopped {whom}'s screen share{}.", in_room()),
        "member.join" => format!("{who} joined."),
        "account.rename" => match text("display_name") {
            Some(name) => format!("{who} changed their name to {name}."),
            None => format!("{who} changed their name."),
        },
        "account.delete" => format!("{who} deleted their account."),
        "passkey.add" => format!("{who} added a passkey."),
        "passkey.claim" => format!("{who} claimed their passkey."),
        "passkey.claim_link" if about.is_some() && whom != who => format!("{who} created a sign-in link for {whom}."),
        "passkey.claim_link" => format!("{who} created a sign-in link."),
        "password.add" => format!("{who} set a password."),
        "password.change" => format!("{who} changed their password."),
        "passkey.link" => format!("{who} created a link to add a passkey."),
        "passkey.remove" => format!("{who} removed a passkey."),
        "passkey.flag" => format!("{who}'s passkey was flagged: it may have been copied."),
        "passkey.recover" => format!("{who} signed in with a recovery code."),
        "recovery.regenerate" => format!("{who} made new recovery codes."),
        "identity.relink" => format!("{whom}'s sign-in was moved to a new account at their provider."),
        "identity.retire" => format!("{whom} switched from their old sign-in to a passkey."),
        "session.logout" => format!("{who} signed out."),
        "session.close_all" => format!("{who} signed out everywhere."),
        "session.handoff_issued" => format!("{who} started adding a device."),
        "session.handoff_redeemed" => match text("device_label") {
            Some(label) => format!("{who} added a device: {label}."),
            None => format!("{who} added a device."),
        },
        "setup.apply" => format!("{who} changed the server's privacy settings."),
        "setup.password_rules" => format!("{who} changed the rules for new passwords."),
        "setup.device_handoff" => match flag("device_handoff") {
            Some(false) => format!("{who} turned off adding devices with a code."),
            _ => format!("{who} turned on adding devices with a code."),
        },
        "bot.create" => format!("{who} added {}.", named("bot")),
        "bot.revoke" => format!("{who} removed a bot."),
        "emoji.create" => format!("{who} added {}.", text("name").map_or_else(|| "an emoji".to_owned(), |name| format!(":{name}:"))),
        "emoji.update" => match (text("old_name"), text("name")) {
            (Some(old), Some(name)) => format!("{who} renamed :{old}: to :{name}:."),
            _ => format!("{who} changed an emoji."),
        },
        "emoji.delete" => format!("{who} removed {}.", text("name").map_or_else(|| "an emoji".to_owned(), |name| format!(":{name}:"))),
        "message.delete" => format!("{who} deleted a message by {whom}{}.", in_chat()),
        "message.pin" => format!("{who} pinned a message{}.", in_chat()),
        "message.unpin" => format!("{who} unpinned a message{}.", in_chat()),
        "group.create" => format!("{who} started a group conversation."),
        "group.rename" => match text("name") {
            Some(name) => format!("{who} renamed a group conversation to {name}."),
            None => format!("{who} renamed a group conversation."),
        },
        "group.add" => format!("{who} added someone to a group conversation."),
        "group.leave" => format!("{who} left a group conversation."),
        "group.delete" => format!("{who} deleted a group conversation."),
        "report.create" => format!("Someone reported {whom}."),
        "report.triage" => match text("to").as_deref() {
            Some("actioned") => format!("{who} acted on a report about {whom}."),
            Some("dismissed") => format!("{who} dismissed a report about {whom}."),
            _ => format!("{who} reviewed a report about {whom}."),
        },
        "report.annotate" => format!("{who} added a note to a report."),
        "report.link" => format!("{who} linked a report to the log."),
        "report.preserve" => format!("{who} kept a report's evidence."),
        "report.unpreserve" => format!("{who} let a report's evidence expire."),
        "report.expire" => "A report's evidence expired.".to_owned(),
        other => fallback(&who, other),
    }
}

/// A sentence for an action this client does not know yet: "Mara created a widget.", else
/// "Mara changed the widget settings.", never the raw action.
fn fallback(who: &str, action: &str) -> String {
    let (noun, verb) = action.split_once('.').unwrap_or((action, ""));
    let noun = said::clean(noun).replace('_', " ");
    let past = match verb {
        "create" | "add" => Some("added"),
        "update" | "change" | "edit" => Some("changed"),
        "delete" | "remove" => Some("removed"),
        "rename" => Some("renamed"),
        "revoke" => Some("revoked"),
        "enable" => Some("turned on"),
        "disable" => Some("turned off"),
        _ => None,
    };
    let article = if noun.starts_with(['a', 'e', 'i', 'o', 'u']) { "an" } else { "a" };
    match past {
        Some(past) if !noun.is_empty() => format!("{who} {past} {article} {noun}."),
        _ if !noun.is_empty() => format!("{who} changed the {noun} settings."),
        _ => format!("{who} made a change."),
    }
}

/// The glyph for a row's kind, and its tone.
pub(in crate::gui) fn icon(action: &str) -> (&'static str, gpui::Rgba) {
    match action {
        "bootstrap" => ("icons/badge-check.svg", theme::accent_text()),
        "member.ban" | "member.unban" => ("icons/ban.svg", theme::danger()),
        "member.remove" | "member.kick" => ("icons/user-x.svg", theme::danger()),
        "member.timeout" => ("icons/timer.svg", theme::warning()),
        "member.owner" => ("icons/crown.svg", theme::warning()),
        "call.move" => ("icons/arrow-right-left.svg", theme::text_soft()),
        "call.server_deafen" => ("icons/headphone-off.svg", theme::warning()),
        "member.join" => ("icons/user-plus.svg", theme::positive()),
        "passkey.flag" => ("icons/triangle-alert.svg", theme::danger()),
        "passkey.recover" | "recovery.regenerate" => ("icons/lock.svg", theme::text_soft()),
        "account.delete" => ("icons/user-x.svg", theme::text_soft()),
        "account.rename" | "account.avatar" | "group.rename" => ("icons/pencil.svg", theme::text_soft()),
        "call.share_end" => ("icons/monitor-off.svg", theme::warning()),
        "message.delete" => ("icons/trash-2.svg", theme::warning()),
        "message.pin" | "message.unpin" => ("icons/pin.svg", theme::text_soft()),
        "report.create" => ("icons/triangle-alert.svg", theme::warning()),
        "setup.apply" | "setup.password_rules" => ("icons/lock.svg", theme::accent_text()),
        _ if action.starts_with("passkey.") || action.starts_with("identity.") => ("icons/key.svg", theme::text_soft()),
        _ if action.starts_with("session.handoff") || action == "setup.device_handoff" => ("icons/smartphone.svg", theme::text_soft()),
        _ if action.starts_with("session.") => ("icons/log-out.svg", theme::text_soft()),
        _ if action.starts_with("bot.") => ("icons/bot.svg", theme::text_soft()),
        _ if action.starts_with("emoji.") => ("icons/smile.svg", theme::text_soft()),
        _ if action.starts_with("group.") => ("icons/messages-square.svg", theme::text_soft()),
        _ if action.starts_with("report.") => ("icons/shield.svg", theme::text_soft()),
        _ if action.starts_with("call.")=> ("icons/mic-off.svg", theme::warning()),
        _ if action.starts_with("member.") => ("icons/users.svg", theme::text_soft()),
        _ if action.starts_with("role.") => ("icons/shield.svg", theme::accent_text()),
        _ if action.starts_with("invite.") => ("icons/user-plus.svg", theme::positive()),
        _ if action.starts_with("channel.") => ("icons/hash.svg", theme::text_soft()),
        _ if action.starts_with("room.") => ("icons/volume-2.svg", theme::text_soft()),
        _ if action.starts_with("category.") || action.starts_with("layout.") => ("icons/list-ordered.svg", theme::text_soft()),
        _ if action.starts_with("server.") => ("icons/server.svg", theme::text_soft()),
        _ => ("icons/list.svg", theme::text_faint()),
    }
}

/// How long ago, in the words a log uses: as `model::relative` for the last two months, then in
/// months and years.
pub(in crate::gui) fn ago(now: i64, then: i64) -> String {
    let days = (now - then) / 86_400;
    match days {
        ..60 => model::relative(now, then),
        60..365 => format!("{} months ago", days / 30),
        365..730 => "a year ago".to_owned(),
        _ => format!("{} years ago", days / 365),
    }
}

/// The filter the next page is read with.
pub(in crate::gui) fn filter(draft: &Draft, more: bool) -> TinyAuditFilter {
    TinyAuditFilter { limit: PAGE, before: if more { draft.rows.last().map(|row| row.id) } else { None }, actor: draft.actor.clone(), action: draft.kind.to_owned() }
}

impl Shell {
    /// Reads the first page for the filters chosen, or with `more` the page after the last row.
    pub(in crate::gui) fn tiny_audit_load(&mut self, more: bool, cx: &mut Context<Self>) {
        let (Some(account), Some(community)) = (self.tiny_state.account.clone(), self.tiny_state.community.as_ref()) else {
            return;
        };
        let queries = community.has(TINY_FEATURE_AUDIT_QUERY);
        let Some(overlay) = self.tiny_state.settings.as_mut() else {
            return;
        };
        let draft = &mut overlay.audit;
        draft.asked = true;
        if !queries {
            // Older servers render the latest community snapshot directly, including retries.
            draft.end = true;
            cx.notify();
            return;
        }
        if more && (draft.loading || draft.end) {
            return;
        }
        if !more {
            draft.rows.clear();
            draft.end = false;
            draft.epoch += 1;
        }
        draft.loading = true;
        draft.error = None;
        let (epoch, filter) = (draft.epoch, filter(draft, more));
        cx.notify();
        self.off_thread(
            cx,
            move || ask(&Request::TinyAudit { account, filter }),
            move |this, answer, cx| {
                let Some(draft) = this.tiny_state.settings.as_mut().map(|overlay| &mut overlay.audit).filter(|draft| draft.epoch == epoch) else {
                    return;
                };
                draft.loading = false;
                match answer {
                    Ok(Response::TinyAudit { audit }) => {
                        draft.end = (audit.len() as u32) < PAGE;
                        let known: std::collections::HashSet<i64> = draft.rows.iter().map(|row| row.id).collect();
                        draft.rows.extend(audit.into_iter().filter(|row| !known.contains(&row.id)));
                    }
                    Ok(Response::Error { detail, .. }) => draft.error = Some(detail),
                    Ok(_) => draft.error = Some(crate::client::OTHER_ANSWER.to_owned()),
                    Err(err) => draft.error = Some(crate::client::trouble_words("tiny", &err)),
                }
                cx.notify();
            },
        );
    }

    fn tiny_audit_filter(&mut self, change: impl FnOnce(&mut Draft), cx: &mut Context<Self>) {
        if let Some(overlay) = self.tiny_state.settings.as_mut() {
            change(&mut overlay.audit);
            overlay.audit.open = None;
        }
        self.tiny_audit_load(false, cx);
    }

    fn tiny_audit_open(&mut self, pick: Option<Pick>, cx: &mut Context<Self>) {
        if let Some(overlay) = self.tiny_state.settings.as_mut() {
            overlay.audit.open = pick;
        }
        cx.notify();
    }
}

fn dropdown<E: InteractiveElement + Styled + IntoElement + 'static>(
    id: &'static str,
    bounds: Option<Bounds<Pixels>>,
    window: &Window,
    list: E,
    cx: &mut Context<Shell>,
) -> AnyElement {
    let max_w = (f32::from(window.viewport_size().width) - 16.).max(180.);
    let list = list
        .max_w(px(max_w))
        .max_h(px(360.))
        .on_mouse_down_out(cx.listener(|this, _, _, cx| this.tiny_audit_open(None, cx)));
    let at = bounds.unwrap_or_else(|| anchor(16., 120., 200., 32.));
    placed(id, Place::Below(at), Layer::Menu, window, list)
}

pub(in crate::gui::tiny) fn audit(shell: &Shell, facts: &Facts, window: &mut Window, cx: &mut Context<Shell>) -> AnyElement {
    let community = facts.community;
    let Some(overlay) = shell.tiny_state.settings.as_ref() else {
        return div().into_any_element();
    };
    let draft = &overlay.audit;
    let queries = community.has(TINY_FEATURE_AUDIT_QUERY);
    let mut page = div().flex().flex_col().gap(px(20.)).child(page_head("What was done on this server, by whom, and why."));
    if queries {
        let person = draft.actor.as_ref().map_or("Anyone".to_owned(), |id| model::name_by_id(community, id));
        let kind = KINDS.iter().find(|(_, prefix)| *prefix == draft.kind).map_or("Everything", |(words, _)| *words);
        let open = draft.open;
        let person_bounds = draft.person_bounds.clone();
        let mut people = div().flex().flex_col().child(
            kit::picker("tiny-audit-person", "icons/user.svg", person, open == Some(Pick::Person), 200.)
                .relative()
                .child(
                    canvas(move |bounds, _, _| person_bounds.set(Some(bounds)), |_, _, _, _| {})
                        .absolute()
                        .top_0()
                        .left_0()
                        .size_full(),
                )
                .on_click(cx.listener(move |this, _, _, cx| this.tiny_audit_open(if open == Some(Pick::Person) { None } else { Some(Pick::Person) }, cx))),
        );
        if open == Some(Pick::Person) {
            let mut list = menu()
                .id("tiny-audit-people")
                .overflow_y_scroll()
                .w(px(240.))
                .child(menu_item_check("tiny-audit-anyone", draft.actor.is_none(), "Anyone", None).on_click(cx.listener(|this, _, _, cx| this.tiny_audit_filter(|draft| draft.actor = None, cx))));
            let mut members: Vec<_> = community.members.iter().collect();
            members.sort_by_key(|member| model::name_of(member).to_lowercase());
            for (ix, member) in members.into_iter().enumerate() {
                let id = member.user_id.clone();
                list = list.child(menu_item_check(("tiny-audit-actor", ix), draft.actor.as_deref() == Some(member.user_id.as_str()), model::name_of(member), None).on_click(cx.listener(
                    move |this, _, _, cx| {
                        let id = id.clone();
                        this.tiny_audit_filter(|draft| draft.actor = Some(id), cx)
                    },
                )));
            }
            people = people.child(dropdown("tiny-audit-people-menu", draft.person_bounds.get(), window, list, cx));
        }
        let kind_bounds = draft.kind_bounds.clone();
        let mut kinds = div().flex().flex_col().child(
            kit::picker("tiny-audit-kind", "icons/list.svg", kind, open == Some(Pick::Kind), 200.)
                .relative()
                .child(
                    canvas(move |bounds, _, _| kind_bounds.set(Some(bounds)), |_, _, _, _| {})
                        .absolute()
                        .top_0()
                        .left_0()
                        .size_full(),
                )
                .on_click(cx.listener(move |this, _, _, cx| this.tiny_audit_open(if open == Some(Pick::Kind) { None } else { Some(Pick::Kind) }, cx))),
        );
        if open == Some(Pick::Kind) {
            let mut list = menu().w(px(220.));
            for (ix, (words, prefix)) in KINDS.iter().enumerate() {
                let prefix: &'static str = prefix;
                list = list.child(
                    menu_item_check(("tiny-audit-kinds", ix), draft.kind == prefix, *words, None).on_click(cx.listener(move |this, _, _, cx| this.tiny_audit_filter(|draft| draft.kind = prefix, cx))),
                );
            }
            kinds = kinds.child(dropdown("tiny-audit-kind-menu", draft.kind_bounds.get(), window, list, cx));
        }
        page = page.child(div().flex().flex_wrap().items_center().gap(px(8.)).child(people).child(kinds));
    }
    if let Some(error) = &draft.error {
        page = page.child(kit::note("icons/circle-alert.svg", theme::danger(), error.clone()));
    }
    let rows = collapse(if queries { &draft.rows } else { &community.audit });
    if rows.is_empty() {
        let words = if draft.loading || !draft.asked {
            "Reading the log…"
        } else if draft.actor.is_some() || !draft.kind.is_empty() {
            "Nothing matches these filters."
        } else {
            "Nothing has been done yet."
        };
        return page.child(kit::empty("icons/list.svg", words)).into_any_element();
    }
    let now = kit::now();
    let mut list = card();
    let last = rows.len();
    for (ix, (row, count)) in rows.into_iter().enumerate() {
        let said = marked(community, row, count);
        let at = protocol::tiny_unix(&row.created_at);
        let when = at.map(|at| ago(now, at)).unwrap_or_default();
        let exact = at.map(|at| format!("{} at {}", crate::gui::time::date(at), crate::gui::time::clock(at))).unwrap_or_else(|| row.created_at.clone());
        list = list.child(
            div()
                .id(SharedString::from(format!("tiny-audit-row-{}", row.id)))
                .px(px(14.))
                .py(px(12.))
                .flex()
                .items_start()
                .gap(px(12.))
                .when(ix + 1 < last, |row| row.border_b_1().border_color(theme::hairline()))
                .child(said::lead(facts, &said, icon(&row.action), theme::raised()))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .child(shell.tiny_said(SharedString::from(format!("tiny-audit-said-{}", row.id)), facts, &said, theme::raised(), cx))
                        .when(!row.reason.trim().is_empty(), |column| {
                            column.child(
                                div()
                                    .flex()
                                    .items_start()
                                    .gap(px(6.))
                                    .child(div().type_small().text_color(theme::text_faint()).child("Reason:"))
                                    .child(div().flex_1().whitespace_normal().type_small().text_color(theme::text_soft()).child(row.reason.clone())),
                            )
                        })
                        .child(div().type_small().text_color(theme::text_faint()).child(format!("{when} · {exact}"))),
                ),
        );
    }
    page = page.child(list);
    if draft.loading {
        page = page.child(div().flex().justify_center().child(button_disabled("Reading…")));
    } else if !draft.end {
        page = page
            .child(div().flex().justify_center().child(button("tiny-audit-more", ButtonKind::Secondary, "Load older entries").on_click(cx.listener(|this, _, _, cx| this.tiny_audit_load(true, cx)))));
    } else if queries {
        page = page.child(div().flex().justify_center().type_small().text_color(theme::text_faint()).child("That's everything."));
    }
    page.into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: i64, actor: Option<&str>, action: &str) -> TinyAudit {
        TinyAudit { id, actor_id: actor.map(str::to_owned), action: action.into(), ..TinyAudit::default() }
    }

    fn community() -> TinyCommunity {
        serde_json::from_value(serde_json::json!({"role":"owner","members":[{"user_id":"m","display_name":"Mara"},{"user_id":"l","display_name":"Leila"}],"invites":[],"audit":[]})).unwrap()
    }

    #[test]
    fn the_setup_rows_read_as_one_and_nothing_else_collapses() {
        let rows = [row(9, Some("m"), "role.create"), row(3, None, "bootstrap"), row(2, None, "bootstrap"), row(1, None, "bootstrap"), row(0, Some("m"), "role.create")];
        let collapsed: Vec<_> = collapse(&rows).into_iter().map(|(row, count)| (row.id, count)).collect();
        assert_eq!(collapsed, [(9, 1), (3, 3), (0, 1)]);
        let community = community();
        assert_eq!(sentence(&community, &rows[1], 3), "The server was set up, and 3 owner invites were printed.");
    }

    #[test]
    fn a_row_is_a_sentence_with_names() {
        let community = community();
        let with = |action: &str, detail: &str| TinyAudit { actor_id: Some("m".into()), subject_user_id: Some("l".into()), action: action.into(), detail: detail.into(), ..TinyAudit::default() };
        assert_eq!(sentence(&community, &with("member.roles", ""), 1), "Mara changed Leila's roles.");
        assert_eq!(sentence(&community, &with("member.owner", r#"{"owner":false}"#), 1), "Mara took ownership from Leila.");
        assert_eq!(sentence(&community, &with("member.timeout", r#"{"until":null}"#), 1), "Mara ended Leila's timeout.");
        assert_eq!(sentence(&community, &with("role.create", r#"{"name":"Raid crew"}"#), 1), "Mara created the role Raid crew.");
        assert_eq!(sentence(&community, &with("room.delete", ""), 1), "Mara deleted a voice channel.");
        assert_eq!(sentence(&community, &with("member.role", r#"{"role":"admin"}"#), 1), "Mara made Leila an admin.");
        let named = TinyAudit { actor_name: "Robin Vale".into(), subject_name: "Pavel Orlov".into(), ..with("member.ban", "") };
        assert_eq!(sentence(&community, &named, 1), "Robin Vale banned Pavel Orlov.");
        let system = TinyAudit { actor_id: None, ..with("invite.create", r#"{"label":"Owner"}"#) };
        assert_eq!(sentence(&community, &system, 1), "Server setup created an invite: “Owner”.");
        assert_eq!(sentence(&community, &with("weird.thing", ""), 1), "Mara changed the weird settings.");
        assert_eq!(sentence(&community, &with("widget.create", ""), 1), "Mara added a widget.");
        assert_eq!(sentence(&community, &with("emoji_pack.delete", ""), 1), "Mara removed an emoji pack.");
        assert_eq!(icon("member.ban").0, "icons/ban.svg");
        assert_eq!(icon("role.order").0, "icons/shield.svg");
    }

    /// Every action tinyserver writes to its audit log (its migrations and `db` crate), as of 2026-12.
    const SERVER_ACTIONS: &[&str] = &[
        "account.avatar", "account.delete", "account.rename", "bootstrap", "bot.create", "bot.revoke", "call.kick", "call.move", "call.server_mute", "call.share_end",
        "category.create", "category.delete", "category.update", "channel.create", "channel.delete", "channel.override", "channel.update",
        "emoji.create", "emoji.delete", "emoji.update", "group.add", "group.create", "group.delete", "group.leave", "group.rename",
        "identity.relink", "identity.retire", "invite.accept", "invite.create", "invite.revoke", "layout.update", "member.ban", "member.join",
        "member.owner", "member.remove", "member.role", "member.roles", "member.timeout", "member.unban", "message.delete", "message.pin",
        "message.unpin", "passkey.add", "passkey.claim", "passkey.claim_link", "passkey.flag", "passkey.link", "passkey.recover", "passkey.remove",
        "recovery.regenerate", "report.annotate", "report.create", "report.expire", "report.link", "report.preserve", "report.triage",
        "report.unpreserve", "role.create", "role.delete", "role.order", "role.update", "room.create", "room.delete", "room.override",
        "room.rename", "room.update", "server.icon", "server.update", "session.close_all", "session.handoff_issued", "session.handoff_redeemed",
        "session.logout", "setup.apply", "setup.device_handoff", "setup.password_rules",
    ];

    #[test]
    fn every_server_action_reads_as_a_sentence_with_its_own_glyph() {
        let community = community();
        for action in SERVER_ACTIONS {
            let row = TinyAudit { actor_id: Some("m".into()), subject_user_id: Some("l".into()), action: (*action).into(), ..TinyAudit::default() };
            let said = sentence(&community, &row, 1);
            assert!(!said.contains(" did ") && !said.contains(action) && !said.contains('_'), "{action}: {said}");
            assert!(said.ends_with('.') && said.starts_with(char::is_uppercase), "{action}: {said}");
            assert_ne!(icon(action).0, "icons/list.svg", "{action} has no glyph of its own");
        }
    }

    #[test]
    fn security_and_account_rows_say_what_happened() {
        let community = community();
        let with = |actor: Option<&str>, action: &str, detail: &str| TinyAudit { actor_id: actor.map(str::to_owned), subject_user_id: Some("l".into()), action: action.into(), detail: detail.into(), ..TinyAudit::default() };
        assert_eq!(sentence(&community, &with(Some("m"), "passkey.add", ""), 1), "Mara added a passkey.");
        assert_eq!(sentence(&community, &with(Some("l"), "passkey.claim", ""), 1), "Leila claimed their passkey.");
        assert_eq!(sentence(&community, &with(None, "passkey.claim_link", r#"{"days":7}"#), 1), "Server setup created a sign-in link for Leila.");
        assert_eq!(sentence(&community, &with(Some("l"), "passkey.claim_link", ""), 1), "Leila created a sign-in link.");
        assert_eq!(sentence(&community, &with(Some("m"), "session.handoff_redeemed", r#"{"device_label":"Pixel 9"}"#), 1), "Mara added a device: Pixel 9.");
        assert_eq!(sentence(&community, &with(Some("m"), "call.server_mute", r#"{"server_muted":null,"server_deafened":true}"#), 1), "Mara server-deafened Leila.");
        assert_eq!(sentence(&community, &with(Some("m"), "call.server_mute", r#"{"server_muted":false,"server_deafened":null}"#), 1), "Mara let Leila speak again.");
        assert_eq!(sentence(&community, &with(Some("m"), "emoji.update", r#"{"old_name":"cat","name":"kitty"}"#), 1), "Mara renamed :cat: to :kitty:.");
        assert_eq!(sentence(&community, &with(None, "report.create", ""), 1), "Someone reported Leila.");
        assert_eq!(icon("passkey.add").0, "icons/key.svg");
        assert_eq!(icon("passkey.flag").0, "icons/triangle-alert.svg");
    }

    #[test]
    fn text_channel_audit_entries_have_sentences_hash_icon_and_filter() {
        let community = community();
        let with = |action: &str, detail: &str| TinyAudit { actor_id: Some("m".into()), action: action.into(), detail: detail.into(), ..TinyAudit::default() };
        assert_eq!(sentence(&community, &with("channel.create", r#"{"id":"c1","name":"general","e2ee":true}"#), 1), "Mara created #general.");
        assert_eq!(sentence(&community, &with("channel.update", r#"{"id":"c1","name":"general"}"#), 1), "Mara changed #general.");
        assert_eq!(sentence(&community, &with("channel.update", r#"{"id":"c1"}"#), 1), "Mara changed a text channel.");
        assert_eq!(sentence(&community, &with("channel.delete", r#"{"id":"c1"}"#), 1), "Mara deleted a text channel.");
        assert_eq!(sentence(&community, &with("channel.override", r#"{"id":"c1","name":"general"}"#), 1), "Mara changed who may do what in #general.");
        assert_eq!(sentence(&community, &with("channel.override", r#"{"id":"c1"}"#), 1), "Mara changed who may do what in a text channel.");
        assert_eq!(icon("channel.create").0, "icons/hash.svg");
        assert_eq!(icon("channel.delete").0, "icons/hash.svg");
        assert!(KINDS.contains(&("Voice channels", "room.")));
        assert!(KINDS.contains(&("Text channels", "channel.")));
        assert!(!KINDS.iter().any(|(label, _)| *label == "Channels"));
    }

    /// The details are what tinyserver writes: ids, and a name only for some acts.
    #[test]
    fn a_row_says_which_role_which_channel_and_how_long() {
        let mut community = community();
        community.roles = serde_json::from_value(serde_json::json!([{"id":"e","name":"@everyone","default":true},{"id":"r1","name":"Moderator"},{"id":"r2","name":"Raid crew"}])).unwrap();
        community.rooms = serde_json::from_value(serde_json::json!([{"id":"v1","name":"Lounge"},{"id":"v2","name":"Raid night"}])).unwrap();
        community.channels = serde_json::from_value(serde_json::json!([{"id":"c1","name":"general"}])).unwrap();
        let says = |action: &str, detail: &str| {
            let row = TinyAudit { actor_id: Some("m".into()), subject_user_id: Some("l".into()), action: action.into(), detail: detail.into(), created_at: "2026-12-01T12:00:00Z".into(), ..TinyAudit::default() };
            sentence(&community, &row, 1)
        };
        assert_eq!(says("member.roles", r#"{"user_id":"l","added":["r1","r2"],"removed":[]}"#), "Mara gave Leila Moderator and Raid crew.");
        assert_eq!(says("member.roles", r#"{"user_id":"l","added":[],"removed":["r2"]}"#), "Mara took Raid crew from Leila.");
        assert_eq!(says("member.roles", r#"{"user_id":"l","added":["r1"],"removed":["r2"]}"#), "Mara gave Leila Moderator and took Raid crew.");
        assert_eq!(says("member.roles", r#"{"user_id":"l","added":["gone"],"removed":[]}"#), "Mara changed Leila's roles.", "a role since deleted has no name");
        assert_eq!(says("channel.override", r#"{"id":"c1","role_id":"r1","allow":4,"deny":0}"#), "Mara changed what Moderator can do in #general.");
        assert_eq!(says("room.override", r#"{"id":"v1","role_id":"e","allow":4,"deny":0}"#), "Mara changed what everyone can do in Lounge.");
        assert_eq!(says("channel.update", r#"{"id":"c1"}"#), "Mara changed #general.");
        assert_eq!(says("room.update", r#"{"id":"v1","name":"Lounge","changes":{"user_limit":8}}"#), "Mara changed how many can join Lounge.");
        assert_eq!(says("call.move", r#"{"to_room_id":"v2","room_id":"v1","user_id":"l"}"#), "Mara moved Leila to Raid night.", "where to, not where from");
        assert_eq!(says("call.kick", r#"{"room_id":"v1","user_id":"l"}"#), "Mara disconnected Leila from Lounge.");
        assert_eq!(says("call.share_end", r#"{"room_id":"v1","user_id":"l"}"#), "Mara stopped Leila's screen share in Lounge.");
        assert_eq!(says("member.timeout", r#"{"user_id":"l","until":"2026-12-01T13:00:00Z"}"#), "Mara timed out Leila for 1 hour.");
        assert_eq!(says("member.ban", r#"{"user_id":"l","expires_at":"2026-12-08T12:00:00Z"}"#), "Mara banned Leila for 7 days.");
        // While it runs, when it ends is what matters; ended early, it is how long it was for.
        let row = TinyAudit { created_at: "2026-12-01T12:00:00Z".into(), ..TinyAudit::default() };
        let (now, ends) = (protocol::tiny_unix("2026-12-01T12:10:00Z").unwrap(), "2026-12-01T12:20:00Z");
        assert_eq!(lasting(&row, Some(ends), true, now), format!(" until {}", time::clock(protocol::tiny_unix(ends).unwrap())));
        assert_eq!(lasting(&row, Some(ends), false, now), " for 20 minutes");
        assert_eq!(lasting(&row, Some(ends), true, now + 3_600), " for 20 minutes");
        assert_eq!(says("member.ban", r#"{"user_id":"l","expires_at":null}"#), "Mara banned Leila.");
        assert_eq!(says("role.update", r#"{"id":"r1","name":"Moderator","color":null,"permissions":5,"hoist":true,"mentionable":false,"was":{"name":"Moderator","color":null,"permissions":4,"hoist":true,"mentionable":false}}"#), "Mara changed what Moderator can do.");
        assert_eq!(says("role.update", r#"{"id":"r1","name":"Moderator","was":{"name":"Mod"}}"#), "Mara renamed the role Mod to Moderator.");
        assert_eq!(says("server.update", r#"{"welcome":true}"#), "Mara changed the server's welcome message.");
    }

    #[test]
    fn old_entries_are_months_and_years_ago() {
        let day = 86_400;
        assert_eq!(ago(100 * day, 99 * day), "1 day ago");
        assert_eq!(ago(400 * day, 300 * day), "3 months ago");
        assert_eq!(ago(800 * day, 300 * day), "a year ago");
        assert_eq!(ago(1200 * day, 300 * day), "2 years ago");
    }

    #[test]
    fn the_next_page_starts_after_the_last_row_with_the_filters_chosen() {
        let draft = Draft { rows: vec![row(40, None, "x"), row(31, None, "x")], actor: Some("m".into()), kind: "member.", ..Draft::default() };
        let next = filter(&draft, true);
        assert_eq!((next.before, next.actor.as_deref(), next.action.as_str(), next.limit), (Some(31), Some("m"), "member.", PAGE));
        assert_eq!(filter(&draft, false).before, None);
    }
}
