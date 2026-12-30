//! The Inbox as the rows of one list (`design/polish/04-unified.md` §2): what I pinned as faces,
//! then every conversation, newest first, apps folded into one row, and an end line. Which
//! conversations are in it is chatd's; the faces, the fold and the held order are the shell's.

use protocol::{Badge, Conversation, InboxFilter, Key};
use std::collections::HashMap;
use std::rc::Rc;

/// App conversations listed under an open Apps row before "Show n more".
pub const APPS_SHOWN: usize = 8;

#[derive(Clone, Copy, PartialEq, Eq, Debug, PartialOrd, Ord)]
pub enum Day {
    Today,
    Yesterday,
    /// The five days before yesterday.
    Week,
    Earlier,
}

impl Day {
    pub fn label(self) -> &'static str {
        match self {
            Day::Today => "Today",
            Day::Yesterday => "Yesterday",
            Day::Week => "This week",
            Day::Earlier => "Earlier",
        }
    }

    /// The group of a row last active `days_ago` calendar days back.
    pub fn of(days_ago: u32) -> Day {
        match days_ago {
            0 => Day::Today,
            1 => Day::Yesterday,
            2..=6 => Day::Week,
            _ => Day::Earlier,
        }
    }
}

/// How many local calendar days before `now` the instant `at` falls; 7 for anything older.
pub fn days_ago(now: i64, at: i64) -> u32 {
    (0..7).find(|days| crate::gui::time::same_day(now - i64::from(*days) * 86_400, at)).unwrap_or(7)
}

/// The one Apps row: the bots and apps of the list, newest first.
#[derive(Clone, PartialEq, Debug)]
pub struct Apps {
    pub members: Vec<Rc<Conversation>>,
    pub open: bool,
}

impl Apps {
    pub fn unread(&self) -> bool {
        self.members.iter().any(|app| app.badge() != Badge::None)
    }

    /// An app that names me raises a mention; nothing else in here counts.
    pub fn mentions(&self) -> u32 {
        self.members.iter().filter(|app| !app.muted).map(|app| app.mentions).sum()
    }

    pub fn newest(&self) -> i64 {
        self.members.first().map_or(0, |app| app.updated)
    }

    /// "Deploybot, Ticketly, Workbot +2".
    pub fn names(&self) -> String {
        let names: Vec<&str> = self.members.iter().take(3).map(|app| app.title.as_str()).collect();
        match self.members.len().saturating_sub(3) {
            0 => names.join(", "),
            more => format!("{} +{more}", names.join(", ")),
        }
    }
}

#[derive(Clone, PartialEq, Debug)]
pub enum Item {
    /// What I pinned, as faces to press. Each is also a row, in its own place.
    Pins(Vec<Rc<Conversation>>),
    Row(Rc<Conversation>),
    Apps(Rc<Apps>),
    App(Rc<Conversation>),
    /// "Show 3 more" under the open Apps row.
    AppsMore(usize),
    /// "Older conversations are in Discord · Slack".
    End,
}

/// Pinned faces in one line of the list, at any width a sidebar has.
pub const PINS_ACROSS: usize = 4;

/// One line of pinned faces, from its face to the gap under its name.
pub const PIN_LINE: f32 = 92.;

impl Item {
    pub fn height(&self) -> f32 {
        match self {
            Item::Pins(pins) => pins.len().div_ceil(PINS_ACROSS) as f32 * PIN_LINE,
            Item::App(_) | Item::AppsMore(_) => 28.,
            Item::Row(_) | Item::Apps(_) => 48.,
            Item::End => 56.,
        }
    }

    pub fn conversation(&self) -> Option<&Rc<Conversation>> {
        match self {
            Item::Row(conversation) | Item::App(conversation) => Some(conversation),
            _ => None,
        }
    }

    /// Every conversation it draws: what is watched while it is on screen.
    pub fn drawn(&self) -> &[Rc<Conversation>] {
        match self {
            Item::Pins(pins) => pins,
            Item::Row(conversation) | Item::App(conversation) => std::slice::from_ref(conversation),
            _ => &[],
        }
    }

    /// What the list keeps its place by when the rows change under it.
    pub fn anchor(&self) -> Option<Key> {
        match self {
            Item::Row(conversation) | Item::App(conversation) => Some(conversation.key.clone()),
            _ => None,
        }
    }
}

/// chatd lists what I pinned first; the Inbox shows those as faces, and its rows by time alone.
pub fn newest_first(rows: &mut [Rc<Conversation>]) {
    rows.sort_by_key(|c| std::cmp::Reverse(c.updated));
}

/// The Inbox's rows as drawn, in the order given. Only All has the faces and the end line;
/// Unread and Mentions are triage lists. `apps_open` and `apps_all` are the fold's state.
pub fn items(rows: &[Rc<Conversation>], filter: InboxFilter, apps_open: bool, apps_all: bool) -> Vec<Item> {
    let all = matches!(filter, InboxFilter::All | InboxFilter::Directs);
    // An app that names me is a mention like any other, and is listed as one.
    let folded = |c: &Conversation| c.bot && !c.starred && !(c.mentions > 0 && filter == InboxFilter::Mentions);
    let mut members: Vec<Rc<Conversation>> = rows.iter().filter(|c| folded(c)).cloned().collect();
    members.sort_by_key(|app| std::cmp::Reverse(app.updated));
    let mut apps = Some(Apps { members, open: apps_open }).filter(|apps| apps.open || apps.unread());

    let mut out = Vec::with_capacity(rows.len() + 8);
    if all {
        let mut pins: Vec<Rc<Conversation>> = rows.iter().filter(|c| c.starred).cloned().collect();
        // By name, so a face stays where the hand knows it when a message arrives.
        pins.sort_by(|a, b| a.title.to_lowercase().cmp(&b.title.to_lowercase()).then_with(|| a.key.id.cmp(&b.key.id)));
        if !pins.is_empty() {
            out.push(Item::Pins(pins));
        }
    }
    for row in rows {
        if !folded(row) {
            out.push(Item::Row(row.clone()));
        } else if let Some(apps) = apps.take() {
            // The one Apps row stands where the first of them would.
            let members = apps.members.clone();
            out.push(Item::Apps(Rc::new(apps)));
            if apps_open {
                let shown = if apps_all { members.len() } else { APPS_SHOWN.min(members.len()) };
                out.extend(members.iter().take(shown).cloned().map(Item::App));
                if members.len() > shown {
                    out.push(Item::AppsMore(members.len() - shown));
                }
            }
        }
    }
    if all && !out.is_empty() {
        out.push(Item::End);
    }
    out
}

/// The Inbox while its order is held: the rows stay where they are drawn, each showing what is
/// new about it; rows that newly belong in it wait. Answers the drawn rows and how many have
/// news that would move them, for the "n new" pill.
///
/// `read_missing` is the Unread and Mentions chips. A row that left the fresh query was read,
/// so it stays put with its badge cleared. The chip change is what lets it leave.
pub fn hold(drawn: &[Rc<Conversation>], fresh: &[Rc<Conversation>], read_missing: bool) -> (Vec<Rc<Conversation>>, usize) {
    let by_key: HashMap<&Key, &Rc<Conversation>> = fresh.iter().map(|row| (&row.key, row)).collect();
    let mut waiting = 0;
    let kept = drawn
        .iter()
        .map(|row| match by_key.get(&row.key) {
            Some(now) => {
                if now.updated > row.updated {
                    waiting += 1;
                }
                Rc::clone(now)
            }
            // Gone from the list: it stays until the order is let go.
            None => {
                if read_missing && (row.unread > 0 || row.mentions > 0) {
                    let mut cleared = (**row).clone();
                    cleared.unread = 0;
                    cleared.mentions = 0;
                    Rc::new(cleared)
                } else {
                    Rc::clone(row)
                }
            }
        })
        .collect();
    let drawn_keys: std::collections::HashSet<&Key> = drawn.iter().map(|row| &row.key).collect();
    waiting += fresh.iter().filter(|row| !drawn_keys.contains(&row.key)).count();
    (kept, waiting)
}

/// Whether a Space's badge can have moved. A preview, a receipt, or a reorder that
/// leaves unread, mentions, and mute alone does not. Direct chats have no Space.
pub fn attention_moved(before: &[Rc<Conversation>], after: &[Rc<Conversation>]) -> bool {
    fn badge(c: &Conversation) -> (u32, u32, bool) {
        (c.unread, c.mentions, c.muted)
    }
    let mut prev = HashMap::new();
    for c in before.iter().filter(|c| c.space.is_some()) {
        prev.insert(&c.key, badge(c));
    }
    let mut next = HashMap::new();
    for c in after.iter().filter(|c| c.space.is_some()) {
        next.insert(&c.key, badge(c));
    }
    prev != next
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::ConversationKind;

    const NOW: i64 = 1_760_000_000;

    fn row(id: &str, updated: i64) -> Rc<Conversation> {
        let mut c = crate::gui::sidebar::tests::row(id, ConversationKind::Direct);
        c.updated = updated;
        Rc::new(c)
    }

    fn with(c: &Rc<Conversation>, change: impl FnOnce(&mut Conversation)) -> Rc<Conversation> {
        let mut c = (**c).clone();
        change(&mut c);
        Rc::new(c)
    }

    fn shape(items: &[Item]) -> Vec<String> {
        items
            .iter()
            .map(|item| match item {
                Item::Pins(pins) => format!("[{}]", pins.iter().map(|c| c.key.id.as_str()).collect::<Vec<_>>().join(" ")),
                Item::Row(conversation) => conversation.key.id.clone(),
                Item::Apps(apps) => format!("Apps({})", apps.names()),
                Item::App(app) => format!(".{}", app.key.id),
                Item::AppsMore(more) => format!("+{more}"),
                Item::End => "end".to_owned(),
            })
            .collect()
    }

    #[test]
    fn days_count_back_from_today_and_a_week_ends_in_earlier() {
        assert_eq!([0, 1, 2, 6, 7, 30].map(Day::of), [Day::Today, Day::Yesterday, Day::Week, Day::Week, Day::Earlier, Day::Earlier]);
        assert_eq!(days_ago(NOW, NOW), 0);
        assert_eq!(days_ago(NOW, NOW - 86_400), 1);
        assert_eq!(days_ago(NOW, NOW - 4 * 86_400), 4);
        assert_eq!(days_ago(NOW, NOW - 40 * 86_400), 7);
    }

    #[test]
    fn what_i_pinned_is_a_face_on_top_and_a_row_in_its_own_time() {
        let mut rows = [
            with(&row("star", NOW - 60), |c| (c.starred, c.title) = (true, "Yusuf".into())),
            with(&row("old-star", NOW - 20 * 86_400), |c| (c.starred, c.title) = (true, "ana".into())),
            row("a", NOW),
            row("old", NOW - 9 * 86_400),
        ];
        newest_first(&mut rows);
        assert_eq!(shape(&items(&rows, InboxFilter::All, false, false)), ["[old-star star]", "a", "star", "old", "old-star", "end"]);
        // Unread and Mentions are triage lists: no faces, no end line, the order given.
        assert_eq!(shape(&items(&rows, InboxFilter::Unread, false, false)), ["a", "star", "old", "old-star"]);
        assert_eq!(shape(&items(&rows[..1], InboxFilter::All, false, false)), ["a", "end"], "no pins, no empty line for them");
        let many = Item::Pins(vec![rows[0].clone(); PINS_ACROSS + 1]);
        assert_eq!((many.height(), many.drawn().len()), (2. * PIN_LINE, 5));
    }

    #[test]
    fn apps_fold_into_one_row_shown_only_while_unread_where_the_newest_of_them_was() {
        let app = |id: &str, updated, unread| with(&row(id, updated), |c| (c.bot, c.unread) = (true, unread));
        let rows = [
            row("ines", NOW),
            app("deploybot", NOW - 30, 2),
            row("mara", NOW - 35),
            app("ticketly", NOW - 40, 0),
        ];
        let got = shape(&items(&rows, InboxFilter::All, false, false));
        assert_eq!(got, ["ines", "Apps(deploybot, ticketly)", "mara", "end"]);

        // All read: no Apps row at all, unless the user opened it.
        let read: Vec<_> = rows.iter().map(|c| with(c, |c| c.unread = 0)).collect();
        assert_eq!(shape(&items(&read, InboxFilter::All, false, false)), ["ines", "mara", "end"]);
        let open = shape(&items(&read, InboxFilter::All, true, false));
        assert_eq!(open, ["ines", "Apps(deploybot, ticketly)", ".deploybot", ".ticketly", "mara", "end"]);

        // An app never raises a number; one that names me does, and Mentions lists it as a row.
        let named = with(&rows[3], |c| (c.mentions, c.unread) = (1, 1));
        let apps = Apps { members: vec![rows[1].clone(), named.clone()], open: false };
        assert_eq!((apps.unread(), apps.mentions()), (true, 1));
        assert_eq!(shape(&items(&[named], InboxFilter::Mentions, false, false)), ["ticketly"]);
    }

    #[test]
    fn open_apps_show_eight_then_more() {
        let apps: Vec<_> = (0..11).map(|n| with(&row(&format!("app{n}"), NOW - 3 * 86_400 - n), |c| (c.bot, c.unread) = (true, 1))).collect();
        let mut rows = vec![row("ines", NOW)];
        rows.extend(apps);
        let got = shape(&items(&rows, InboxFilter::All, true, false));
        assert_eq!(got[..2], ["ines", "Apps(app0, app1, app2 +8)"]);
        assert_eq!(got[got.len() - 2..], ["+3", "end"]);
        assert_eq!(got.len(), 2 + 8 + 2);
        assert_eq!(items(&rows, InboxFilter::All, true, true).len(), 2 + 11 + 1);
    }

    #[test]
    fn a_held_list_changes_rows_in_place_and_counts_what_waits() {
        let drawn = vec![row("a", 10), row("b", 9), row("c", 8)];
        // b spoke, d is new, c left the list.
        let fresh = vec![row("b", 20), row("d", 15), row("a", 10)];
        let (kept, waiting) = hold(&drawn, &fresh, false);
        let order: Vec<(&str, i64)> = kept.iter().map(|c| (c.key.id.as_str(), c.updated)).collect();
        assert_eq!(order, [("a", 10), ("b", 20), ("c", 8)]);
        assert_eq!(waiting, 2);
        assert_eq!(hold(&fresh, &fresh, false).1, 0);
    }

    #[test]
    fn a_row_that_leaves_the_unread_chip_keeps_its_place_and_loses_its_badge() {
        let drawn = vec![with(&row("a", 10), |c| c.unread = 1)];
        let fresh = vec![row("b", 20)];
        let (kept, _) = hold(&drawn, &fresh, true);
        assert_eq!(kept[0].key.id, "a");
        assert_eq!((kept[0].unread, kept[0].mentions), (0, 0));
        let (kept, _) = hold(&drawn, &fresh, false);
        assert_eq!(kept[0].unread, 1);
    }

    #[test]
    fn a_preview_does_not_move_a_space_badge_and_an_unread_does() {
        let channel = |id: &str, unread: u32, preview: &str| {
            with(&row(id, NOW), |c| {
                c.kind = ConversationKind::Channel;
                c.space = Some("srv".into());
                c.unread = unread;
                c.preview = preview.into();
            })
        };
        let before = vec![channel("general", 1, "earlier"), row("mara", NOW)];
        let preview = vec![channel("general", 1, "just now"), row("mara", NOW)];
        assert!(!attention_moved(&before, &preview));
        let unread = vec![channel("general", 2, "just now"), row("mara", NOW)];
        assert!(attention_moved(&before, &unread));
        // A direct chat arriving or leaving is not a Space.
        assert!(!attention_moved(&before, &[before[0].clone()]));
        assert!(attention_moved(&before, &[]));
    }
}
