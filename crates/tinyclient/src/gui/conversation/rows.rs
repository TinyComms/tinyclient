//! What the list holds: messages, and the lines between them. Which message starts a group and
//! where the dividers go is decided here, apart from any drawing.

use protocol::{Message, MessageKind};
use std::ops::Range;
use std::rc::Rc;

/// Messages from one sender this close together share a header.
pub const GROUP_SECONDS: i64 = 5 * 60;

#[derive(Clone, Debug)]
pub enum Item {
    /// Older messages exist and are being asked for.
    Older,
    /// Who or what this is, above the first message it ever had.
    Start,
    /// The message a thread hangs off, at the top of the thread pane.
    Root(Rc<Message>),
    /// "4 replies", under the root.
    Replies(u32),
    Day(i64),
    New,
    Message { message: Rc<Message>, head: bool },
    System(Rc<Message>),
}

impl PartialEq for Item {
    fn eq(&self, other: &Item) -> bool {
        let same = |a: &Rc<Message>, b: &Rc<Message>| Rc::ptr_eq(a, b) || a == b;
        match (self, other) {
            (Item::Older, Item::Older) | (Item::Start, Item::Start) | (Item::New, Item::New) => true,
            (Item::Replies(a), Item::Replies(b)) => a == b,
            (Item::Day(a), Item::Day(b)) => a == b,
            (Item::Root(a), Item::Root(b)) | (Item::System(a), Item::System(b)) => same(a, b),
            (Item::Message { message: a, head: x }, Item::Message { message: b, head: y }) => {
                x == y && same(a, b)
            }
            _ => false,
        }
    }
}

impl Item {
    pub fn message(&self) -> Option<&Rc<Message>> {
        match self {
            Item::Root(message) | Item::System(message) | Item::Message { message, .. } => Some(message),
            _ => None,
        }
    }

    /// The same thing before and after a change, whatever it now says.
    fn same_place(&self, other: &Item) -> bool {
        match (self.message(), other.message()) {
            (Some(a), Some(b)) => a.id == b.id,
            (None, None) => match (self, other) {
                (Item::Day(a), Item::Day(b)) => a == b,
                _ => std::mem::discriminant(self) == std::mem::discriminant(other),
            },
            _ => false,
        }
    }
}

pub struct Build<'a> {
    /// Where the user had read to when the conversation was opened.
    pub last_read: Option<&'a str>,
    pub older: bool,
    /// The network said the first message is the first there is.
    pub start: bool,
    /// The thread pane keeps its root and reply count above the messages.
    pub root: Option<(Rc<Message>, u32)>,
}

/// Whether two messages on the same calendar day belong to one group.
fn continues(before: &Message, message: &Message) -> bool {
    before.kind == MessageKind::Normal
        && message.kind == MessageKind::Normal
        && message.reply_to.is_none()
        // Pinned, starred, and command-invoked messages carry header indicators that must stay visible.
        && !message.pinned
        && !message.starred
        && message.via.is_none()
        // A message that is not end-to-end encrypted does not sit under an encrypted one's header.
        && before.seal.is_plain() == message.seal.is_plain()
        // Empty ids used to mean "Saved message" for every unauthenticated sealed row; treating
        // them as equal collapsed a whole back-and-forth under one header.
        && !before.sender.id.is_empty()
        && !message.sender.id.is_empty()
        // The same bot user posting as a different app is a different author.
        && before.sender.id == message.sender.id
        && before.sender.name == message.sender.name
        && (0..=GROUP_SECONDS).contains(&(message.sent - before.sent))
}

pub fn build<D: Eq>(messages: &[Rc<Message>], build: &Build, mut day: impl FnMut(i64) -> D) -> Vec<Item> {
    let mut items = Vec::with_capacity(messages.len() + 8);
    match &build.root {
        Some((root, replies)) => {
            items.push(Item::Root(root.clone()));
            items.push(Item::Replies(*replies));
        }
        None if build.older => items.push(Item::Older),
        None if build.start && !messages.is_empty() => items.push(Item::Start),
        // Nothing older is held here, which does not say the network has nothing either.
        None => {}
    }
    // Slack's reply page includes the parent. It is already the root row, so it is not a reply.
    let root_id = build.root.as_ref().map(|(root, _)| root.id.as_str());
    let is_reply = |message: &Message| root_id != Some(message.id.as_str());
    // The divider goes above the first message after the marker, and only if someone else
    // wrote something there. The marker may be the parent, which is not among the replies.
    let first_new = build
        .last_read
        .and_then(|read| messages.iter().position(|message| message.id == read))
        .and_then(|read| {
            let after = &messages[read + 1..];
            let first = after.iter().position(|message| is_reply(message))?;
            after[first..].iter().any(|message| !message.outgoing && is_reply(message)).then_some(read + 1 + first)
        });

    // Local calendar conversion calls the OS. Reuse each result for the following
    // row and its grouping decision. A root carries the day but never starts a group.
    let mut previous_day = build.root.as_ref().map(|(root, _)| day(root.sent));
    let mut previous = None;
    for (ix, message) in messages.iter().enumerate() {
        if !is_reply(message) {
            continue;
        }
        let before = previous.replace(message.as_ref());
        let new = first_new == Some(ix);
        let today = day(message.sent);
        let new_day = previous_day.as_ref() != Some(&today);
        previous_day = Some(today);
        if new_day {
            items.push(Item::Day(message.sent));
        }
        if new {
            items.push(Item::New);
        }
        if message.kind == MessageKind::System {
            items.push(Item::System(message.clone()));
            continue;
        }
        let head = new || new_day || before.is_none_or(|before| !continues(before, message));
        items.push(Item::Message { message: message.clone(), head });
    }
    items
}

/// The smallest replacement that turns `old` into `new`: the rows before and after it are the
/// same, so the list keeps their measured heights.
pub fn changed(old: &[Item], new: &[Item]) -> Option<(Range<usize>, usize)> {
    let front = old.iter().zip(new).take_while(|(a, b)| a == b).count();
    if front == old.len() && front == new.len() {
        return None;
    }
    let back = old[front..]
        .iter()
        .rev()
        .zip(new[front..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    Some((front..old.len() - back, new.len() - front - back))
}

/// Where the top of the viewport is after a change, so what the user was reading does not move:
/// the same row at the same offset, or the next row down that survived.
pub fn anchor(old: &[Item], new: &[Item], top: usize, offset: f32) -> Option<(usize, f32)> {
    old.get(top..)?.iter().enumerate().find_map(|(skipped, item)| {
        let ix = new.iter().position(|candidate| candidate.same_place(item))?;
        Some((ix, if skipped == 0 { offset } else { 0. }))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::ReplyTo;

    const DAY: i64 = 86_400;

    fn utc_day(at: i64) -> i64 {
        at.div_euclid(DAY)
    }

    fn said(id: &str, who: &str, at: i64) -> Rc<Message> {
        let mut message = Message::plain(id, who, "hello", at, who == "You");
        message.sender.id = who.to_lowercase();
        Rc::new(message)
    }

    fn with(message: Rc<Message>, change: impl FnOnce(&mut Message)) -> Rc<Message> {
        let mut message = (*message).clone();
        change(&mut message);
        Rc::new(message)
    }

    fn lay(messages: &[Rc<Message>], last_read: Option<&str>) -> Vec<Item> {
        build(messages, &Build { last_read, older: false, start: false, root: None }, utc_day)
    }

    /// One letter per row: `S`tart, `D`ay, `N`ew, `H`ead, `c`ontinuation, `s`ystem.
    fn shape(items: &[Item]) -> String {
        items
            .iter()
            .map(|item| match item {
                Item::Older => 'O',
                Item::Start => 'S',
                Item::Root(_) => 'R',
                Item::Replies(_) => '#',
                Item::Day(_) => 'D',
                Item::New => 'N',
                Item::Message { head: true, .. } => 'H',
                Item::Message { head: false, .. } => 'c',
                Item::System(_) => 's',
            })
            .collect()
    }

    #[test]
    fn an_introduction_leads_history_only_when_the_network_says_it_starts_there() {
        let messages = [said("1", "Ada", DAY)];
        assert_eq!(shape(&lay(&messages, None)), "DH");
        assert!(lay(&[], None).is_empty(), "an empty cache must not announce the start of history");
        let pages = Build { last_read: None, older: true, start: false, root: None };
        assert_eq!(shape(&build(&messages, &pages, utc_day)), "ODH");
        let whole = Build { last_read: None, older: false, start: true, root: None };
        assert_eq!(shape(&build(&messages, &whole, utc_day)), "SDH", "the network says it starts here");
        assert!(build(&[], &whole, utc_day).is_empty());
        assert_eq!(shape(&build(&[], &pages, utc_day)), "O", "keep the retry row on an empty first page");
    }

    #[test]
    fn a_full_window_converts_each_timestamp_once_including_at_local_midnight() {
        let count = super::super::pages::WINDOW;
        let first = DAY - 3_600 - count as i64 / 2;
        let messages: Vec<_> = (0..count).map(|i| said(&i.to_string(), "Mara", first + i as i64)).collect();
        let mut conversions = 0;
        let items = build(&messages, &Build { last_read: None, older: false, start: false, root: None }, |sent| {
            conversions += 1;
            utc_day(sent + 3_600)
        });
        assert_eq!(conversions, count);
        assert_eq!(items.iter().filter(|item| matches!(item, Item::Day(_))).count(), 2);
        assert!(matches!(items[count / 2 + 1], Item::Day(_)));
        assert!(matches!(items[count / 2 + 2], Item::Message { head: true, .. }));
    }

    #[test]
    fn the_unread_marker_skips_a_repeated_thread_parent_in_the_middle_of_a_page() {
        let root = said("r", "Mara", DAY);
        let replies = [said("1", "Dev", DAY + 1), root.clone(), said("2", "You", DAY + 2), said("3", "Dev", DAY + 3)];
        let config = Build { last_read: Some("1"), older: false, start: false, root: Some((root, 3)) };
        assert_eq!(shape(&build(&replies[..3], &config, utc_day)), "R#HH");
        assert_eq!(shape(&build(&replies, &config, utc_day)), "R#HNHH");
    }

    #[test]
    fn a_group_breaks_on_sender_time_day_reply_and_system_lines() {
        let t = 10 * DAY + 3_600;
        let messages = [
            said("1", "Mara", t),
            said("2", "Mara", t + 60),
            said("3", "Mara", t + 60 + GROUP_SECONDS),
            said("4", "Mara", t + 61 + 2 * GROUP_SECONDS),
            said("5", "Dev", t + 62 + 2 * GROUP_SECONDS),
            with(said("6", "Dev", t + 63 + 2 * GROUP_SECONDS), |m| {
                m.reply_to = Some(ReplyTo { deleted: false, person: None, id: "1".into(), sender: "Mara".into(), snippet: "hello".into(), thumb: None, story: false });
            }),
            with(said("7", "Dev", t + 64 + 2 * GROUP_SECONDS), |m| m.kind = MessageKind::System),
            said("8", "Dev", t + 65 + 2 * GROUP_SECONDS),
            said("9", "Dev", t + DAY),
            said("10", "Dev", t + DAY + 1),
        ];
        assert_eq!(shape(&lay(&messages, None)), "DHccHHHsHDHc");
    }

    #[test]
    fn the_same_bot_under_another_app_name_starts_a_group() {
        let t = 10 * DAY;
        let ci = with(said("1", "CI", t), |m| m.sender.id = "B1".into());
        let deploys = with(said("2", "Deploys", t + 1), |m| m.sender.id = "B1".into());
        assert_eq!(shape(&lay(&[ci, deploys], None)), "DHH");
    }

    #[test]
    fn empty_sender_ids_never_group_even_with_the_same_display_name() {
        let t = 10 * DAY;
        let first = with(said("1", "Saved message", t), |m| m.sender.id.clear());
        let second = with(said("2", "Saved message", t + 1), |m| m.sender.id.clear());
        assert_eq!(shape(&lay(&[first, second], None)), "DHH");
    }

    #[test]
    fn the_new_divider_sits_above_the_first_unread_and_below_a_day_divider() {
        let t = 10 * DAY;
        let messages = [
            said("1", "Mara", t),
            said("2", "Mara", t + 1),
            said("3", "Mara", t + 2),
            said("4", "Mara", t + DAY),
        ];
        assert_eq!(shape(&lay(&messages, Some("1"))), "DHNHcDH");
        assert_eq!(shape(&lay(&messages, Some("3"))), "DHccDNH");
        // Everything read, or only my own messages after the marker: no divider.
        assert_eq!(shape(&lay(&messages, Some("4"))), "DHccDH");
        let mine = [said("1", "Mara", t), said("2", "You", t + 1)];
        assert_eq!(shape(&lay(&mine, Some("1"))), "DHH");
        assert_eq!(shape(&lay(&messages, Some("gone"))), "DHccDH");
    }

    #[test]
    fn pinned_and_starred_messages_start_a_new_group_so_their_marks_stay_visible() {
        let t = 10 * DAY;
        let messages = [
            said("1", "Mara", t),
            with(said("2", "Mara", t + 10), |m| m.pinned = true),
            with(said("3", "Mara", t + 20), |m| m.starred = true),
            said("4", "Mara", t + 30),
        ];
        assert_eq!(shape(&lay(&messages, None)), "DHHHc");
    }

    #[test]
    fn a_marker_that_followed_the_newest_message_draws_no_divider_above_it() {
        let t = 10 * DAY;
        let read = [said("1", "Mara", t), said("2", "You", t + 400)];
        let arrived = [read[0].clone(), read[1].clone(), said("3", "Mara", t + 800)];
        // The marker frozen at the opening puts a line above a reply read as it came.
        assert_eq!(shape(&lay(&arrived, Some("2"))), "DHHNH");
        // Moved on to that reply, it draws none.
        assert_eq!(shape(&lay(&arrived, Some("3"))), "DHHH");
    }

    #[test]
    fn a_thread_starts_with_its_root_and_a_count() {
        let t = 10 * DAY;
        let root = said("r", "Mara", t);
        let replies = [said("1", "Dev", t + 5), said("2", "Dev", t + 6)];
        let items = build(&replies, &Build {
            last_read: None,
            older: false,
            start: false,
            root: Some((root, 2)),
        }, utc_day);
        assert_eq!(shape(&items), "R#Hc");
    }

    #[test]
    fn a_thread_does_not_repeat_its_root_among_the_replies() {
        let t = 10 * DAY;
        let root = said("r", "Mara", t);
        let replies = [root.clone(), said("1", "Dev", t + 5)];
        let items = build(&replies, &Build { last_read: None, older: false, start: false, root: Some((root.clone(), 0)) }, utc_day);
        assert_eq!(shape(&items), "R#H");

        // The parent is not a reply, so the first reply stays a head even from the same person,
        // and the ones after it still group.
        let grouped = [root.clone(), said("1", "Mara", t + 5), said("2", "Mara", t + 6)];
        let items = build(&grouped, &Build { last_read: None, older: false, start: false, root: Some((root.clone(), 2)) }, utc_day);
        assert_eq!(shape(&items), "R#Hc");

        // Read up through the parent: the new line stays above the replies.
        let items = build(&grouped, &Build { last_read: Some("r"), older: false, start: false, root: Some((root, 2)) }, utc_day);
        assert_eq!(shape(&items), "R#NHc");
    }

    #[test]
    fn only_the_rows_that_differ_are_replaced() {
        let t = 10 * DAY + 3_600;
        let messages: Vec<_> = (0..6).map(|i| said(&i.to_string(), "Mara", t + i)).collect();
        let old = lay(&messages, None);
        assert_eq!(changed(&old, &old), None);

        // A reaction on message 3: one row.
        let mut reacted = messages.clone();
        reacted[3] = with(reacted[3].clone(), |m| m.edited = true);
        assert_eq!(changed(&old, &lay(&reacted, None)), Some((4..5, 1)));

        // A new message at the end: nothing replaced, one row added.
        let mut longer = messages.clone();
        longer.push(said("6", "Mara", t + 6));
        assert_eq!(changed(&old, &lay(&longer, None)), Some((7..7, 1)));

        // Message 2 deleted: its row goes and nothing else is touched.
        let mut shorter = messages.clone();
        shorter.remove(2);
        assert_eq!(changed(&old, &lay(&shorter, None)), Some((3..4, 0)));

        // Older history arriving: the day line now belongs to the first of the page.
        let mut earlier: Vec<_> = (0..3).map(|i| said(&format!("e{i}"), "Dev", t - 100 + i)).collect();
        earlier.extend(messages.iter().cloned());
        let new = lay(&earlier, None);
        assert_eq!(shape(&new), "DHccHccccc");
        assert_eq!(changed(&old, &new), Some((0..1, 4)));
    }

    #[test]
    fn the_row_at_the_top_stays_at_the_top_when_rows_arrive_or_leave_above_it() {
        let t = 10 * DAY + 3_600;
        let messages: Vec<_> = (0..6).map(|i| said(&i.to_string(), "Mara", t + i)).collect();
        let old = lay(&messages, None);
        // Reading message 3 (row 4), 12 px into it.
        let mut earlier: Vec<_> = (0..40).map(|i| said(&format!("e{i}"), "Dev", t - 100 + i)).collect();
        earlier.extend(messages.iter().cloned());
        assert_eq!(anchor(&old, &lay(&earlier, None), 4, 12.), Some((44, 12.)));

        // The row being read is deleted: the next one takes its place at its top.
        let mut shorter = messages.clone();
        shorter.remove(3);
        assert_eq!(anchor(&old, &lay(&shorter, None), 4, 12.), Some((4, 0.)));

        // An edit above changes nothing about where the viewport is.
        let mut edited = messages.clone();
        edited[1] = with(edited[1].clone(), |m| m.text = "longer\nnow".into());
        assert_eq!(anchor(&old, &lay(&edited, None), 4, 12.), Some((4, 12.)));
    }
}
