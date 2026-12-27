//! Catch up: the main pane while nothing is open in the Inbox (`docs/design/11-catch-up.md`).
//! One conversation is open in front of you, the rest are rows; answer it, put it away, and the
//! next one opens. `stack` decides what is listed and what comes next; this file asks chatd and
//! takes the keys; `draw` draws.

mod draw;
mod stack;

pub(super) use draw::shown_title;

use super::composer::Composer;
use super::conversation::images::{Images, Loaded};
use super::conversation::RemindIn;
use super::components::menu_step;
use super::sidebar::Mode;
use super::state::Shell;
use super::{theme, time};
use crate::client::ask;
use crate::view::now;
use gpui::{Context, Entity, Focusable, KeyDownEvent, ScrollHandle, SharedString, Window};
use protocol::{Conversation, Key, Notify, Page, Request, Response};
use stack::{unread_of, Heard, How, Item, Stack};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::time::{Duration, Instant};

/// Conversations asked for at once, the most chatd answers.
const LIMIT: u32 = 30;
/// AllUnreads asks Slack for history, so a whole answer is used this long. Rows that change in
/// between are read one by one from chatd's store.
const FRESH: Duration = Duration::from_secs(20);
/// More rows than this in one change is a resync, not news.
const BURST: usize = 8;
const MUTE: i64 = 8 * 3600;
/// A toast with an action stays this long (`design/01-system.md` §9).
const NOTICE: Duration = Duration::from_secs(8);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Act {
    Reply,
    Done,
    Later,
    Mute,
    Open,
}

#[derive(Default)]
pub(super) struct State {
    stack: Stack,
    /// Drawn since the last frame began, and whether the pane is up.
    drawn: Cell<bool>,
    on_show: Cell<bool>,
    /// It was asked for, so a window with room for one pane shows it in place of the list.
    called: bool,
    /// A whole answer has come. When the last one was asked for, and whether it is still out.
    loaded: bool,
    asked: Option<Instant>,
    asking: bool,
    /// Another is due once the last one is old enough.
    waiting: bool,
    /// chatd held back the rest: this many is the most it lists at once.
    more: bool,
    failed: Option<String>,
    reply: Option<(Key, Entity<Composer>)>,
    /// The notifications each muted conversation had, for Undo.
    levels: HashMap<Key, Notify>,
    /// The keys go back to the shell at the next frame: a composer's hook has no window.
    refocus: Cell<bool>,
    /// The lit row of the reminder menu, while it is up.
    later: Option<usize>,
    /// What was just done, by number, and whether its toast offers Undo.
    notice: Option<(u64, SharedString, bool)>,
    notices: u64,
    scroll: ScrollHandle,
    /// The custom emoji in the messages on show, decoded `emoji_edge` pixels across.
    emoji: RefCell<Images>,
    emoji_edge: Cell<u32>,
}

impl State {
    /// The pane is up again with these rows in the Inbox. They go in one at a time, so an empty
    /// pile is put in order first.
    fn came(&mut self, rows: &[Rc<Conversation>], now: i64) {
        if self.stack.items().is_empty() {
            self.stack.fill(rows.iter().map(|row| Item::of_row(row)).collect(), None, now);
        }
        for row in rows {
            self.stack.returned(row, now);
        }
    }

    /// The Inbox's rows changed before the first whole answer, which waits for Slack's history:
    /// they are the pile until it comes. An empty pile is put in order; after that nothing moves.
    fn rows_came(&mut self, rows: Vec<Item>, now: i64) {
        if self.on_show.get() && !self.loaded && !self.stack.touched() {
            let keep = self.stack.focused().map(|item| item.conversation.key.clone());
            self.stack.fill(rows, keep.as_ref(), now);
        }
    }
}

impl Shell {
    // Coming and going.

    /// Where Catch up belongs: the Inbox with nothing open, on a desktop.
    fn catch_up_place(&self) -> bool {
        self.open.is_none()
            && self.sidebar_state.mode == Mode::Inbox
            && self.call_state.view.is_none()
            && !super::phone::active()
            && self.snapshot.as_ref().is_some_and(|snapshot| !snapshot.signed_in().is_empty())
    }

    /// It has the one pane of a window too narrow for the list beside it.
    pub(super) fn catch_up_fills(&self) -> bool {
        self.catch_up_state.called && self.catch_up_place()
    }

    /// Escape with nothing left to close gives a narrow window its list back.
    pub(super) fn catch_up_leave(&mut self, window: &Window, cx: &mut Context<Self>) -> bool {
        if !self.catch_up_fills() || self.sidebar_docked(window) {
            return false;
        }
        self.catch_up_state.called = false;
        cx.notify();
        true
    }

    /// Once a frame, before the panes are built: notices that the pane has gone.
    pub(super) fn catch_up_frame(&self, cx: &mut Context<Self>) {
        let state = &self.catch_up_state;
        let drawn = state.drawn.replace(false);
        if state.on_show.get() && !(drawn && self.catch_up_place()) {
            state.on_show.set(false);
            let shell = cx.weak_entity();
            cx.defer(move |cx| drop(shell.update(cx, |this, cx| this.catch_up_left(cx))));
        }
    }

    fn catch_up_left(&mut self, cx: &mut Context<Self>) {
        self.catch_up_state.later = None;
        self.catch_up_state.notice = None;
        // A conversation opened from here comes back here; another place does not.
        self.catch_up_state.called &= self.sidebar_state.mode == Mode::Inbox;
        self.catch_up_close_reply(cx);
    }

    /// The pane is up. The Inbox's rows are there at once and say what was read since; the whole
    /// answer follows when the last one is old.
    fn catch_up_came(&mut self, cx: &mut Context<Self>) {
        self.catch_up_state.came(self.sidebar_state.inbox.all(), now());
        // A filtered Inbox no longer lists the one that was opened and read.
        if let Some(key) = self.catch_up_state.stack.focused().map(|item| item.conversation.key.clone()) {
            let request = Request::Conversation { conversation: key };
            self.off_thread(cx, move || ask(&request), |this, answer, cx| {
                if let Ok(Response::Conversation { conversation }) = answer {
                    this.catch_up_state.stack.returned(&conversation, crate::view::now());
                    this.catch_up_read_focused(cx);
                    cx.notify();
                }
            });
        }
        self.catch_up_read_focused(cx);
        self.catch_up_refresh(cx);
        cx.notify();
    }

    /// The header button, the shortcut and the palette. Back returns to what was open.
    pub(super) fn open_catch_up(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.open.is_some() || self.call_state.view.is_some() {
            self.remember();
            self.clear_open(cx);
        }
        if self.sidebar_state.mode != Mode::Inbox {
            self.go(Mode::Inbox, cx);
        }
        self.layout_state.floating = false;
        self.catch_up_state.called = true;
        window.focus(&self.focus, cx);
        cx.notify();
    }

    // What waits.

    pub(super) fn catch_up_rows(&mut self) {
        let rows = self.sidebar_state.inbox.all().iter().map(|row| Item::of_row(row)).collect();
        self.catch_up_state.rows_came(rows, now());
    }

    fn catch_up_refresh(&mut self, cx: &mut Context<Self>) {
        if self.catch_up_state.asking {
            return;
        }
        let left = self.catch_up_state.asked.and_then(|at| FRESH.checked_sub(at.elapsed())).filter(|left| !left.is_zero());
        if let Some(left) = left {
            if !std::mem::replace(&mut self.catch_up_state.waiting, true) {
                cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(left).await;
                    let _ = this.update(cx, |this, cx| {
                        this.catch_up_state.waiting = false;
                        if this.catch_up_state.on_show.get() {
                            this.catch_up_refresh(cx);
                        }
                    });
                })
                .detach();
            }
            return;
        }
        self.catch_up_state.asking = true;
        self.catch_up_state.asked = Some(Instant::now());
        let request = Request::AllUnreads { network: None, space: None, limit: LIMIT };
        self.off_thread(cx, move || ask(&request), |this, answer, cx| {
            let state = &mut this.catch_up_state;
            state.asking = false;
            match answer {
                Ok(Response::AllUnreads { groups }) => {
                    state.more = groups.len() >= LIMIT as usize;
                    let mut items: Vec<Item> = groups.into_iter().map(Item::of_group).collect();
                    // The Inbox also lists threads I follow, which AllUnreads leaves out.
                    for row in this.sidebar_state.inbox.all().iter().filter(|row| stack::waits(row)) {
                        if !items.iter().any(|item| item.conversation.key == row.key) {
                            items.push(Item::of_row(row));
                        }
                    }
                    state.loaded = true;
                    state.failed = None;
                    let keep = state.stack.focused().map(|item| item.conversation.key.clone());
                    state.stack.fill(items, keep.as_ref(), now());
                    this.catch_up_read_focused(cx);
                }
                Ok(Response::Error { detail, .. }) => state.failed = Some(detail),
                Ok(_) => state.failed = Some(crate::client::OTHER_ANSWER.to_owned()),
                Err(err) => state.failed = Some(crate::client::trouble_words("inbox", &err)),
            }
            cx.notify();
        });
        // Drawn again once the wait is long enough to be worth a skeleton.
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_millis(160)).await;
            let _ = this.update(cx, |_, cx| cx.notify());
        })
        .detach();
    }

    /// chatd says these rows changed. A few are read one by one; a burst is a whole new answer.
    pub(super) fn catch_up_changed(&mut self, rows: &[Key], cx: &mut Context<Self>) {
        if !self.catch_up_state.on_show.get() {
            return;
        }
        if rows.is_empty() || rows.len() > BURST {
            self.catch_up_refresh(cx);
            return;
        }
        for key in rows {
            let request = Request::Conversation { conversation: key.clone() };
            self.off_thread(cx, move || ask(&request), |this, answer, cx| {
                let Ok(Response::Conversation { conversation }) = answer else {
                    return;
                };
                if this.catch_up_state.stack.heard(&conversation, now()) != Heard::Nothing {
                    this.catch_up_read_focused(cx);
                    cx.notify();
                }
            });
        }
    }

    /// Reads the focused conversation's unread messages when its row knows of more than is held.
    fn catch_up_read_focused(&mut self, cx: &mut Context<Self>) {
        let Some(item) = self.catch_up_state.stack.focused().filter(|item| item.behind) else {
            return;
        };
        let (key, unread) = (item.conversation.key.clone(), item.total);
        let request = Request::Messages { conversation: key.clone(), page: Page::Newest, limit: unread.clamp(10, 50) };
        self.off_thread(cx, move || ask(&request), move |this, answer, cx| {
            if let Ok(Response::Messages { messages, last_read, .. }) = answer {
                this.catch_up_state.stack.read_in(&key, unread_of(messages, last_read.as_deref(), unread));
                cx.notify();
            }
        });
    }

    // What is done.

    fn catch_up_say(&mut self, words: impl Into<SharedString>, undo: bool, cx: &mut Context<Self>) {
        let state = &mut self.catch_up_state;
        state.notices += 1;
        let id = state.notices;
        state.notice = Some((id, words.into(), undo));
        cx.notify();
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(NOTICE).await;
            let _ = this.update(cx, |this, cx| {
                if this.catch_up_state.notice.as_ref().is_some_and(|(shown, ..)| *shown == id) {
                    this.catch_up_state.notice = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// The pile moved: the menu closes, the new focus is brought into view and read.
    fn catch_up_moved(&mut self, cx: &mut Context<Self>) {
        self.catch_up_state.later = None;
        self.catch_up_state.scroll.scroll_to_item(self.catch_up_state.stack.focus());
        // Nothing is left of what is known, and there may be more: ask for the rest now.
        let state = &mut self.catch_up_state;
        if (state.more || !state.loaded) && state.stack.items().is_empty() {
            (state.more, state.loaded, state.asked) = (false, false, None);
            self.catch_up_refresh(cx);
        }
        self.catch_up_read_focused(cx);
        cx.notify();
    }

    /// Sends one after another off the main thread, says the first refusal, and reads the Inbox.
    fn catch_up_ask(&mut self, requests: Vec<Request>, cx: &mut Context<Self>) {
        let work = move || {
            let mut trouble = None;
            for request in &requests {
                let words = match ask(request) {
                    Ok(Response::Error { detail, .. }) => Some(detail),
                    Err(err) => Some(crate::client::trouble_words("inbox", &err)),
                    Ok(_) => None,
                };
                trouble = trouble.or(words);
            }
            trouble
        };
        self.off_thread(cx, work, |this, trouble, cx| {
            if let Some(words) = trouble {
                this.toast(Some(("icons/circle-alert.svg", theme::danger())), words, cx);
            }
            let pages = this.sidebar_state.inbox.stale();
            this.load_inbox(pages, cx);
        });
    }

    fn catch_up_done(&mut self, cx: &mut Context<Self>) {
        let Some(item) = self.catch_up_state.stack.put_away(How::Read, None) else {
            return;
        };
        self.catch_up_ask(vec![read_request(&item)], cx);
        self.catch_up_say(format!("{} marked as read", item.conversation.title), true, cx);
        self.catch_up_moved(cx);
    }

    /// A reply went. Undo could not take it back, so the toast does not offer to.
    fn catch_up_answered(&mut self, key: &Key, cx: &mut Context<Self>) {
        let Some(item) = self.catch_up_state.stack.answered(key) else {
            return;
        };
        self.catch_up_ask(vec![read_request(&item)], cx);
        self.catch_up_say(format!("Sent to {}", item.conversation.title), false, cx);
        self.catch_up_moved(cx);
    }

    /// Mutes for a while. What it is set to now is read first: Undo puts that back, and a mute
    /// alone would leave nothing to say it was "Only @mentions".
    fn catch_up_mute(&mut self, c: Conversation, cx: &mut Context<Self>) {
        self.catch_up_state.stack.put_away(How::Muted, None);
        self.catch_up_state.levels.remove(&c.key);
        let request = Request::ConversationInfo { conversation: c.key.clone() };
        self.off_thread(cx, move || ask(&request), move |this, answer, cx| {
            // Undone before it was muted.
            if !this.catch_up_state.stack.is_muted(&c.key) {
                return;
            }
            let level = match answer {
                Ok(Response::ConversationInfo { info }) => info.notify,
                _ => Notify::All,
            };
            this.catch_up_state.levels.entry(c.key.clone()).or_insert(level);
            this.set_row_mute_until(c.key, true, Some(now() + MUTE), cx);
        });
        self.catch_up_say(format!("{} muted for 8 hours", c.title), true, cx);
        self.catch_up_moved(cx);
    }

    fn catch_up_all_done(&mut self, cx: &mut Context<Self>) {
        self.catch_up_close_reply(cx);
        let items = self.catch_up_state.stack.put_all_away();
        if items.is_empty() {
            return;
        }
        self.catch_up_ask(items.iter().map(read_request).collect(), cx);
        self.catch_up_say(format!("{} marked as read", draw::counted(items.len(), "conversation")), true, cx);
        self.catch_up_moved(cx);
    }

    fn catch_up_remind(&mut self, when: RemindIn, cx: &mut Context<Self>) {
        let Some(due) = when.at(now()) else {
            return;
        };
        let Some(message_id) = self.catch_up_state.stack.focused().and_then(|item| item.messages.last()).map(|message| message.id.clone()) else {
            return;
        };
        let Some(item) = self.catch_up_state.stack.put_away(How::Later, Some(due)) else {
            return;
        };
        self.catch_up_ask(vec![Request::Remind { conversation: item.conversation.key, message_id, remind_at: Some(due) }], cx);
        self.catch_up_say(format!("Reminder set for {}", time::tooltip(due)), true, cx);
        self.catch_up_moved(cx);
    }

    fn catch_up_can_remind(&self) -> bool {
        self.catch_up_state.stack.focused().is_some_and(|item| !item.messages.is_empty())
    }

    /// A custom emoji was decoded.
    fn catch_up_decoded(&mut self, loaded: Loaded, cx: &mut Context<Self>) {
        let images = self.catch_up_state.emoji.get_mut();
        if images.store(loaded) {
            cx.notify();
        }
        images.pump(cx, Self::catch_up_decoded);
    }

    fn catch_up_can_mute(&self, c: &Conversation) -> bool {
        self.snapshot.as_ref().and_then(|snapshot| snapshot.account(&c.key.account())).is_some_and(|account| account.can.timed_mute)
    }

    fn catch_up_undo(&mut self, cx: &mut Context<Self>) {
        self.catch_up_close_reply(cx);
        let Some(step) = self.catch_up_state.stack.undo() else {
            return;
        };
        self.catch_up_state.notice = None;
        let mut requests = Vec::new();
        for (_, item) in step.taken {
            let conversation = item.conversation.key;
            match step.how {
                // By where reading had got to, since only its newest messages are held here.
                How::Read => requests.push(Request::RestoreUnread {
                    conversation,
                    last_read: item.conversation.last_read.unwrap_or_default(),
                    unread: item.total,
                    mentions: item.conversation.mentions,
                }),
                How::Later => {
                    if let Some(message) = item.messages.last() {
                        requests.push(Request::Remind { conversation, message_id: message.id.clone(), remind_at: None });
                    }
                }
                // With no level yet the mute has not been asked for, and now will not be.
                How::Muted => {
                    if let Some(level) = self.catch_up_state.levels.remove(&conversation) {
                        self.set_row_notify(conversation, level, None, cx);
                    }
                }
            }
        }
        if !requests.is_empty() {
            self.catch_up_ask(requests, cx);
        }
        self.catch_up_moved(cx);
    }

    fn catch_up_act(&mut self, act: Act, window: &mut Window, cx: &mut Context<Self>) {
        let Some(c) = self.catch_up_state.stack.focused().map(|item| item.conversation.clone()) else {
            return;
        };
        if act != Act::Reply {
            window.focus(&self.focus, cx);
            self.catch_up_close_reply(cx);
        }
        match act {
            Act::Reply => self.catch_up_reply(&c, window, cx),
            Act::Done => self.catch_up_done(cx),
            // A reminder is on a message, so there is none to set before the messages are here.
            Act::Later if !self.catch_up_can_remind() => {}
            Act::Later => {
                self.catch_up_state.later = if self.catch_up_state.later.is_some() { None } else { Some(0) };
                cx.notify();
            }
            Act::Mute => {
                if self.catch_up_can_mute(&c) {
                    self.catch_up_mute(c, cx);
                }
            }
            Act::Open => {
                self.select(c.key, &c.title, cx);
                cx.notify();
            }
        }
    }

    // The reply.

    fn catch_up_reply(&mut self, c: &Conversation, window: &mut Window, cx: &mut Context<Self>) {
        if c.read_only {
            return;
        }
        self.catch_up_close_reply(cx);
        self.catch_up_state.later = None;
        let composer = self.window_composer(c, false, false, cx);
        // A locked one draws its reason in place of the field, and has nothing to focus.
        if composer.read(cx).can_type() {
            window.focus(&composer.focus_handle(cx), cx);
        }
        self.catch_up_state.reply = Some((c.key.clone(), composer));
        // The field is the last thing in the item: its end has to be on screen too.
        self.catch_up_state.scroll.scroll_to_item(self.catch_up_state.stack.focus());
        cx.notify();
    }

    /// Puts the reply field away. What was typed goes back to the conversation as its draft.
    fn catch_up_close_reply(&mut self, cx: &mut Context<Self>) -> bool {
        let Some((_, composer)) = self.catch_up_state.reply.take() else {
            return false;
        };
        self.release_window_composer(Some(composer), false, cx);
        self.catch_up_state.refocus.set(true);
        cx.notify();
        true
    }

    /// Escape in the reply field, whose own lists and menus are already closed; or with the
    /// shell focused, where it closes the reminder menu first.
    pub(super) fn catch_up_escaped(&mut self, cx: &mut Context<Self>) -> bool {
        if self.catch_up_state.later.take().is_some() {
            cx.notify();
            return true;
        }
        self.catch_up_close_reply(cx)
    }

    /// Escape with the shell focused, before the window's own layers.
    pub(super) fn catch_up_escape(&mut self, cx: &mut Context<Self>) -> bool {
        self.catch_up_has_keys() && self.catch_up_escaped(cx)
    }

    /// chatd took a message for `conversation`. From the reply field here, that answers it: the
    /// conversation is read and the next one opens. The composer is still in its own update.
    pub(super) fn catch_up_sent(&mut self, conversation: &Key, cx: &mut Context<Self>) {
        if self.catch_up_state.reply.as_ref().is_none_or(|(key, _)| key != conversation) {
            return;
        }
        let (shell, key) = (cx.weak_entity(), conversation.clone());
        cx.defer(move |cx| {
            let _ = shell.update(cx, |this, cx| {
                if this.catch_up_state.reply.as_ref().is_some_and(|(open, _)| *open == key) {
                    this.catch_up_close_reply(cx);
                }
                this.catch_up_answered(&key, cx);
            });
        });
    }

    // Keys.

    /// The pane is up and nothing lies over it.
    fn catch_up_has_keys(&self) -> bool {
        self.catch_up_state.on_show.get()
            && self.catch_up_place()
            && self.sidebar_state.switcher.is_none()
            && self.layout_state.menu.is_none()
    }

    /// The bare letters, and the reminder menu's digits. Never while a field has the focus.
    pub(super) fn catch_up_typed(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if event.keystroke.modifiers.modified() || !self.catch_up_has_keys() || !self.in_lists(window) {
            return;
        }
        let key = event.keystroke.key.as_str();
        let choice = key.parse::<usize>().ok().and_then(|n| RemindIn::CHOICES.get(n.wrapping_sub(1)));
        match (key, choice) {
            (_, Some(when)) if self.catch_up_state.later.is_some() => self.catch_up_remind(*when, cx),
            ("j", _) => self.catch_up_step(true, cx),
            ("k", _) => self.catch_up_step(false, cx),
            // Holding a key moves; it never puts away a second conversation.
            _ if event.is_held => return,
            ("e", _) => self.catch_up_act(Act::Done, window, cx),
            ("r", _) => self.catch_up_act(Act::Reply, window, cx),
            ("h", _) => self.catch_up_act(Act::Later, window, cx),
            ("m", _) => self.catch_up_act(Act::Mute, window, cx),
            ("z", _) => self.catch_up_undo(cx),
            _ => return,
        }
        cx.stop_propagation();
    }

    fn catch_up_step(&mut self, down: bool, cx: &mut Context<Self>) {
        if let Some(lit) = self.catch_up_state.later {
            self.catch_up_state.later = Some(menu_step(RemindIn::CHOICES.len(), lit, down));
            cx.notify();
            return;
        }
        self.catch_up_close_reply(cx);
        self.catch_up_state.stack.step(down);
        self.catch_up_moved(cx);
    }

    /// Up, Down and Return with the shell focused. The sidebar keeps them while its list has the
    /// focus, and when nothing waits here.
    pub(super) fn catch_up_key(&mut self, key: &str, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if !self.catch_up_has_keys() || !self.focus.is_focused(window) || self.catch_up_state.stack.focused().is_none() {
            return false;
        }
        match (key, self.catch_up_state.later) {
            ("enter", Some(lit)) => self.catch_up_remind(RemindIn::CHOICES[lit], cx),
            ("enter", None) => self.catch_up_act(Act::Open, window, cx),
            _ => self.catch_up_step(key == "down", cx),
        }
        true
    }

    /// Puts the pane in a state for `--shot`: `N` conversations down, then `reply` or `later`.
    #[cfg(feature = "gui-shot")]
    pub(super) fn catch_up_shot(&mut self, state: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.catch_up_state.called = true;
        for word in state.split(',') {
            match word {
                "reply" => self.catch_up_act(Act::Reply, window, cx),
                "later" => self.catch_up_act(Act::Later, window, cx),
                "done" => self.catch_up_act(Act::Done, window, cx),
                "all" => self.catch_up_all_done(cx),
                "last" => {
                    while self.catch_up_state.stack.items().len() > 1 {
                        self.catch_up_act(Act::Done, window, cx);
                    }
                }
                "quiet" => self.catch_up_state.notice = None,
                "loading" => {
                    self.catch_up_state.stack = Stack::default();
                    self.catch_up_state.loaded = false;
                    self.catch_up_state.asked = Instant::now().checked_sub(Duration::from_secs(1));
                }
                down => (0..down.parse::<usize>().unwrap_or(0)).for_each(|_| self.catch_up_step(true, cx)),
            }
        }
    }
}

fn read_request(item: &Item) -> Request {
    Request::MarkRead { conversation: item.conversation.key.clone(), message_id: String::new() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::{ConversationKind, Network};

    #[test]
    fn rows_that_come_before_the_first_answer_do_not_take_the_focus() {
        let row = |id: &str, kind, updated| {
            let mut row = Conversation::new(Key { network: Network::Discord, account: "1".into(), id: id.into() }, kind, id);
            (row.updated, row.unread) = (updated, 1);
            Rc::new(row)
        };
        let listed = |state: &State| state.stack.items().iter().map(|item| item.conversation.key.id.clone()).collect::<Vec<_>>();
        let (busy, friend) = (row("busy", ConversationKind::Channel, 50), row("friend", ConversationKind::Direct, 20));
        let mut state = State::default();
        state.on_show.set(true);
        state.came(&[busy.clone(), friend], 100);
        assert_eq!(listed(&state), ["friend", "busy"], "people come first, whatever the Inbox's order");
        // The first one is being answered when a newer message comes, and it is read elsewhere.
        state.rows_came(vec![Item::of_row(&row("new", ConversationKind::Direct, 90)), Item::of_row(&busy)], 100);
        assert_eq!((listed(&state), state.stack.focus()), (vec!["friend".into(), "busy".into(), "new".into()], 0));
    }
}
