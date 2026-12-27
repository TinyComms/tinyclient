//! The pile Catch up works through, as pure data: which conversations wait, in what order, which
//! one is focused, what has been put away and how to bring it back. No window and no requests,
//! so advance, undo, arrivals and order are tested here.

use protocol::{Conversation, ConversationKind, Key, Message, Special, UnreadGroup};
use std::collections::HashMap;
use std::rc::Rc;

/// One conversation that waits, with the unread messages known so far.
#[derive(Debug, Clone)]
pub struct Item {
    pub conversation: Conversation,
    pub messages: Vec<Rc<Message>>,
    pub total: u32,
    /// Its row knows of more than `messages` holds: they are read when it is focused.
    pub behind: bool,
}

impl Item {
    pub fn of_row(row: &Conversation) -> Item {
        Item { total: row.unread.max(row.mentions), conversation: row.clone(), messages: Vec::new(), behind: true }
    }

    pub fn of_group(group: UnreadGroup) -> Item {
        let UnreadGroup { conversation, messages, total_unread } = group;
        let total = total_unread.max(messages.len() as u32).max(conversation.unread);
        Item { conversation, behind: messages.is_empty(), messages: messages.into_iter().map(Rc::new).collect(), total }
    }

    /// Someone waits on me here: a mention, or a direct or group message from people.
    fn first(&self) -> bool {
        let c = &self.conversation;
        c.mentions > 0 || (c.kind.is_direct() && !c.bot)
    }
}

/// How a conversation left the pile, which says what Undo has to take back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum How {
    Read,
    Later,
    Muted,
}

/// One thing done, and the conversations it put away with the places they held.
#[derive(Debug, Clone)]
pub struct Step {
    pub how: How,
    pub taken: Vec<(usize, Item)>,
}

/// What a conversation was like when it was put away. An answer asked for before then still
/// lists it; only something newer, or its reminder coming due, brings it back.
#[derive(Debug, Clone, Copy)]
struct Held {
    updated: i64,
    unread: u32,
    until: Option<i64>,
}

/// What a changed row did to the pile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Heard {
    Nothing,
    Changed,
    /// The focused conversation has messages that are not held yet.
    Behind,
}

#[derive(Debug, Default)]
pub struct Stack {
    items: Vec<Item>,
    focus: usize,
    done: Vec<Step>,
    held: HashMap<Key, Held>,
}

/// Whether a row waits: unread and not muted. A thread counts when it is followed or names me,
/// which is when the Inbox lists it.
pub fn waits(row: &Conversation) -> bool {
    (row.unread > 0 || row.mentions > 0)
        && !row.muted
        && !row.hidden
        && !row.archived
        && row.special != Special::Request
        && (row.kind != ConversationKind::Thread || row.followed || row.mentions > 0)
}

/// Mentions and people first, then the rest, each newest first.
fn order(items: &mut [Item]) {
    items.sort_by(|a, b| b.first().cmp(&a.first()).then(b.conversation.updated.cmp(&a.conversation.updated)));
}

impl Stack {
    pub fn items(&self) -> &[Item] {
        &self.items
    }

    pub fn focus(&self) -> usize {
        self.focus
    }

    pub fn focused(&self) -> Option<&Item> {
        self.items.get(self.focus)
    }

    pub fn messages(&self) -> u32 {
        self.items.iter().map(|item| item.total).sum()
    }

    /// Someone has moved through it or put something away: its order stands.
    pub fn touched(&self) -> bool {
        self.focus > 0 || !self.done.is_empty()
    }

    pub fn can_undo(&self) -> bool {
        !self.done.is_empty()
    }

    /// A mute put it away and has not been taken back.
    pub fn is_muted(&self, key: &Key) -> bool {
        self.done.iter().any(|step| step.how == How::Muted && step.taken.iter().any(|(_, item)| item.conversation.key == *key))
    }

    fn at(&self, key: &Key) -> Option<usize> {
        self.items.iter().position(|item| &item.conversation.key == key)
    }

    fn put_away_already(&self, row: &Conversation, now: i64) -> bool {
        self.held.get(&row.key).is_some_and(|held| {
            row.updated <= held.updated && row.unread <= held.unread && held.until.is_none_or(|until| now < until)
        })
    }

    /// A whole answer. What is held keeps its place and takes the fresher words; what is gone
    /// leaves, except the one `keep` names; what is new goes in at the end. An empty pile is
    /// ordered.
    pub fn fill(&mut self, fresh: Vec<Item>, keep: Option<&Key>, now: i64) {
        let mut fresh: Vec<Item> =
            fresh.into_iter().filter(|item| waits(&item.conversation) && !self.put_away_already(&item.conversation, now)).collect();
        let mut kept = Vec::with_capacity(fresh.len());
        let focused = self.focused().map(|item| item.conversation.key.clone());
        let mut focus = 0;
        for item in self.items.drain(..) {
            if focused.as_ref() == Some(&item.conversation.key) {
                focus = kept.len();
            }
            match fresh.iter().position(|new| new.conversation.key == item.conversation.key) {
                Some(at) => {
                    let new = fresh.remove(at);
                    // A row alone says less than the messages already in hand.
                    kept.push(if new.messages.is_empty() && !item.messages.is_empty() {
                        let behind = item.behind || new.conversation.updated > item.conversation.updated;
                        Item { conversation: new.conversation, total: new.total, behind, messages: item.messages }
                    } else {
                        new
                    });
                }
                None if keep == Some(&item.conversation.key) => kept.push(item),
                None => {}
            }
        }
        order(&mut fresh);
        kept.append(&mut fresh);
        self.items = kept;
        self.focus = focus.min(self.items.len().saturating_sub(1));
    }

    /// One row changed. The focused conversation stays even when it was read elsewhere: nothing
    /// that arrives moves it.
    pub fn heard(&mut self, row: &Conversation, now: i64) -> Heard {
        if !waits(row) {
            // chatd agrees it is read: the next message is news again.
            if row.unread == 0 && row.mentions == 0 && self.held.get(&row.key).is_some_and(|held| held.until.is_none()) {
                self.held.remove(&row.key);
            }
            return match self.at(&row.key) {
                Some(at) if at != self.focus => {
                    self.items.remove(at);
                    if at < self.focus {
                        self.focus -= 1;
                    }
                    Heard::Changed
                }
                _ => Heard::Nothing,
            };
        }
        if self.put_away_already(row, now) {
            return Heard::Nothing;
        }
        let Some(at) = self.at(&row.key) else {
            self.held.remove(&row.key);
            self.items.push(Item::of_row(row));
            return if self.items.len() == 1 { Heard::Behind } else { Heard::Changed };
        };
        let item = &mut self.items[at];
        let more = row.updated > item.conversation.updated || row.unread > item.conversation.unread;
        item.conversation = row.clone();
        item.total = row.unread.max(row.mentions);
        item.behind |= more;
        if item.behind && at == self.focus { Heard::Behind } else { Heard::Changed }
    }

    /// A row as it is when the pane comes back. Nobody is reading the pile yet, so the
    /// conversation that was opened from it leaves too once it is read.
    pub fn returned(&mut self, row: &Conversation, now: i64) {
        if !waits(row) && self.focused().is_some_and(|item| item.conversation.key == row.key) {
            self.items.remove(self.focus);
            self.focus = self.focus.min(self.items.len().saturating_sub(1));
        }
        self.heard(row, now);
    }

    /// The unread messages of one conversation, read for it alone.
    pub fn read_in(&mut self, key: &Key, messages: Vec<Message>) {
        if let Some(at) = self.at(key) {
            let item = &mut self.items[at];
            item.total = item.total.max(messages.len() as u32);
            item.messages = messages.into_iter().map(Rc::new).collect();
            item.behind = false;
        }
    }

    pub fn focus_on(&mut self, key: &Key) {
        if let Some(at) = self.at(key) {
            self.focus = at;
        }
    }

    pub fn step(&mut self, down: bool) {
        self.focus = if down { (self.focus + 1).min(self.items.len().saturating_sub(1)) } else { self.focus.saturating_sub(1) };
    }

    /// The focused conversation leaves; the one after it takes the focus, or the one before when
    /// it was the last. `until` is when a reminder brings it back.
    pub fn put_away(&mut self, how: How, until: Option<i64>) -> Option<Item> {
        if self.focus >= self.items.len() {
            return None;
        }
        let at = self.focus;
        let item = self.items.remove(at);
        self.focus = at.min(self.items.len().saturating_sub(1));
        self.hold(&item, until);
        self.done.push(Step { how, taken: vec![(at, item.clone())] });
        Some(item)
    }

    /// A reply went to this one, wherever the focus is by now. It leaves as read and is not a
    /// step: Undo could not take the message back.
    pub fn answered(&mut self, key: &Key) -> Option<Item> {
        let at = self.at(key)?;
        let item = self.items.remove(at);
        if at < self.focus {
            self.focus -= 1;
        }
        self.focus = self.focus.min(self.items.len().saturating_sub(1));
        self.hold(&item, None);
        Some(item)
    }

    /// Everything leaves at once, as read.
    pub fn put_all_away(&mut self) -> Vec<Item> {
        let items = std::mem::take(&mut self.items);
        self.focus = 0;
        for item in &items {
            self.hold(item, None);
        }
        if !items.is_empty() {
            self.done.push(Step { how: How::Read, taken: items.iter().cloned().enumerate().collect() });
        }
        items
    }

    fn hold(&mut self, item: &Item, until: Option<i64>) {
        let c = &item.conversation;
        self.held.insert(c.key.clone(), Held { updated: c.updated, unread: c.unread, until });
    }

    /// Takes the last step back: its conversations return to their places and the first of them
    /// has the focus. The caller takes back what it did on the network.
    pub fn undo(&mut self) -> Option<Step> {
        let step = self.done.pop()?;
        for (at, item) in &step.taken {
            self.held.remove(&item.conversation.key);
            // A new message may have brought it back by itself.
            if let Some(there) = self.at(&item.conversation.key) {
                self.items.remove(there);
            }
            self.items.insert((*at).min(self.items.len()), item.clone());
        }
        if let Some((_, item)) = step.taken.first() {
            let key = item.conversation.key.clone();
            self.focus_on(&key);
        }
        Some(step)
    }
}

/// The unread ones of a conversation's newest `messages`, oldest first: those after `last_read`,
/// or the newest `unread` from others when that message is not among them.
pub fn unread_of(messages: Vec<Message>, last_read: Option<&str>, unread: u32) -> Vec<Message> {
    let from = match last_read.and_then(|id| messages.iter().position(|message| message.id == id)) {
        Some(at) => at + 1,
        None => {
            let mut left = unread.max(1);
            let mut from = messages.len();
            for (at, message) in messages.iter().enumerate().rev() {
                if left == 0 {
                    break;
                }
                if !message.outgoing {
                    from = at;
                    left -= 1;
                }
            }
            from
        }
    };
    messages.into_iter().skip(from).filter(|message| !message.outgoing && !message.deleted).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::Network;

    fn row(id: &str, kind: ConversationKind, updated: i64) -> Conversation {
        let mut row = Conversation::new(Key { network: Network::Discord, account: "1".into(), id: id.into() }, kind, id);
        row.updated = updated;
        row.unread = 1;
        row
    }

    fn filled(rows: &[Conversation]) -> Stack {
        let mut stack = Stack::default();
        stack.fill(rows.iter().map(Item::of_row).collect(), None, 100);
        stack
    }

    fn ids(stack: &Stack) -> Vec<&str> {
        stack.items().iter().map(|item| item.conversation.key.id.as_str()).collect()
    }

    fn focused(stack: &Stack) -> &str {
        stack.focused().map_or("", |item| item.conversation.key.id.as_str())
    }

    fn three() -> Vec<Conversation> {
        vec![row("a", ConversationKind::Direct, 30), row("b", ConversationKind::Direct, 20), row("c", ConversationKind::Direct, 10)]
    }

    #[test]
    fn mentions_and_people_come_first_then_the_rest_by_time_and_muted_never() {
        let mut named = row("named", ConversationKind::Channel, 5);
        named.mentions = 1;
        let mut muted = row("muted", ConversationKind::Direct, 99);
        muted.muted = true;
        let stack = filled(&[
            row("busy", ConversationKind::Channel, 50),
            row("friend", ConversationKind::Direct, 10),
            row("group", ConversationKind::Group, 40),
            row("quiet", ConversationKind::Channel, 45),
            named,
            muted,
        ]);
        assert_eq!(ids(&stack), ["group", "friend", "named", "busy", "quiet"]);
        assert_eq!(focused(&stack), "group");
    }

    #[test]
    fn done_moves_on_and_undo_brings_it_back_where_it_was() {
        let mut stack = filled(&three());
        stack.step(true);
        assert_eq!(stack.put_away(How::Read, None).unwrap().conversation.key.id, "b");
        assert_eq!((ids(&stack), focused(&stack)), (vec!["a", "c"], "c"));
        // The last one leaves the focus on the one before it.
        stack.put_away(How::Read, None);
        assert_eq!((ids(&stack), focused(&stack)), (vec!["a"], "a"));
        assert_eq!(stack.undo().unwrap().how, How::Read);
        assert_eq!((ids(&stack), focused(&stack)), (vec!["a", "c"], "c"));
        stack.undo();
        assert_eq!((ids(&stack), focused(&stack)), (vec!["a", "b", "c"], "b"));
        assert!(stack.undo().is_none());
    }

    #[test]
    fn all_at_once_comes_back_in_one_undo() {
        let mut stack = filled(&three());
        stack.step(true);
        assert_eq!(stack.put_all_away().len(), 3);
        assert!(stack.focused().is_none() && stack.put_away(How::Read, None).is_none());
        stack.undo();
        assert_eq!((ids(&stack), focused(&stack)), (vec!["a", "b", "c"], "a"));
    }

    #[test]
    fn a_reply_puts_away_the_one_it_answered_and_is_no_step_to_undo() {
        let mut stack = filled(&three());
        stack.put_away(How::Read, None);
        stack.step(true);
        assert_eq!((ids(&stack), focused(&stack)), (vec!["b", "c"], "c"));
        // The reply to b is taken after the focus has gone on to c.
        let b = stack.items()[0].conversation.key.clone();
        assert_eq!(stack.answered(&b).unwrap().conversation.key, b);
        assert_eq!((ids(&stack), focused(&stack)), (vec!["c"], "c"));
        assert_eq!(stack.heard(&row("b", ConversationKind::Direct, 20), 100), Heard::Nothing, "a late row does not bring it back");
        // Undo takes back the Done before it, not the reply.
        assert_eq!(stack.undo().unwrap().taken[0].1.conversation.key.id, "a");
        assert_eq!(ids(&stack), ["a", "c"]);
        assert!(stack.undo().is_none() && stack.answered(&b).is_none());
    }

    #[test]
    fn what_arrives_goes_in_below_and_never_moves_the_focus() {
        let mut stack = filled(&three());
        stack.step(true);
        // A mention would sort first, but it waits its turn at the end.
        let mut new = row("new", ConversationKind::Channel, 90);
        new.mentions = 1;
        assert_eq!(stack.heard(&new, 100), Heard::Changed);
        assert_eq!((ids(&stack), focused(&stack)), (vec!["a", "b", "c", "new"], "b"));
        // More from someone already listed changes their row in place.
        let mut again = row("a", ConversationKind::Direct, 95);
        again.unread = 4;
        assert_eq!(stack.heard(&again, 100), Heard::Changed);
        assert_eq!((ids(&stack)[0], stack.items()[0].total, focused(&stack)), ("a", 4, "b"));
        // Read elsewhere: another row leaves, the focused one stays put.
        for id in ["a", "b"] {
            let mut read = row(id, ConversationKind::Direct, 95);
            read.unread = 0;
            stack.heard(&read, 100);
        }
        assert_eq!((ids(&stack), focused(&stack)), (vec!["b", "c", "new"], "b"));
        // Back from having opened it: read, it leaves, and the next one has its place.
        let mut opened = row("b", ConversationKind::Direct, 95);
        opened.unread = 0;
        let mut back = filled(&three());
        back.step(true);
        back.returned(&opened, 100);
        assert_eq!((ids(&back), focused(&back)), (vec!["a", "c"], "c"));
        // The focused one asks for the messages it does not hold.
        assert_eq!(stack.heard(&row("b", ConversationKind::Direct, 97), 100), Heard::Behind);
    }

    #[test]
    fn a_late_answer_does_not_bring_back_what_was_done_and_a_new_message_does() {
        let mut stack = filled(&three());
        stack.put_away(How::Read, None);
        // Asked before the read reached chatd.
        stack.fill(three().iter().map(Item::of_row).collect(), None, 100);
        assert_eq!(ids(&stack), ["b", "c"]);
        assert_eq!(stack.heard(&row("a", ConversationKind::Direct, 30), 100), Heard::Nothing);
        assert_eq!(stack.heard(&row("a", ConversationKind::Direct, 31), 100), Heard::Changed);
        assert_eq!(ids(&stack), ["b", "c", "a"]);
    }

    #[test]
    fn later_stays_away_until_its_reminder_is_due() {
        let mut stack = filled(&three());
        stack.put_away(How::Later, Some(500));
        assert_eq!(stack.heard(&row("a", ConversationKind::Direct, 30), 499), Heard::Nothing);
        assert_eq!(stack.heard(&row("a", ConversationKind::Direct, 30), 500), Heard::Changed);
    }

    #[test]
    fn a_row_keeps_the_messages_already_read_and_the_unread_ones_are_found_without_a_marker() {
        let said = |id: &str, mine: bool| Message::plain(id, "Jo", "said", 1, mine);
        let ids = |messages: Vec<Message>| messages.into_iter().map(|m| m.id).collect::<Vec<_>>();
        let page = || vec![said("1", false), said("2", true), said("3", false), said("4", false)];
        assert_eq!(ids(unread_of(page(), Some("1"), 2)), ["3", "4"]);
        assert_eq!(ids(unread_of(page(), Some("long ago"), 2)), ["3", "4"]);
        assert_eq!(ids(unread_of(page(), None, 1)), ["4"]);
        assert_eq!(ids(unread_of(page(), None, 9)), ["1", "3", "4"]);

        let mut stack = filled(&three());
        let key = stack.items()[0].conversation.key.clone();
        stack.read_in(&key, vec![said("4", false)]);
        assert!(!stack.items()[0].behind);
        stack.fill(three().iter().map(Item::of_row).collect(), None, 100);
        assert_eq!(stack.items()[0].messages.len(), 1);
        assert!(!stack.items()[0].behind);
    }
}
