//! What Catch up looks like: the strip, the pile, the open conversation and its messages, and
//! the three states without a pile (loading, trouble, finished).

use super::stack::Item;
use super::Act;
use crate::gui::app::prefs;
use crate::gui::chrome::{self, End};
use crate::gui::components::{banner_action, button, fade_in, glyph, icon_button, keycap, menu, menu_item, row_badge, scroll_frame, skeleton, spoken, tint_of, tip, toast, ButtonKind, Layer};
use crate::gui::conversation::rich::{self, Block, Inline};
use crate::gui::conversation::text::{Look, Rich, TextEvent};
use crate::gui::conversation::images::Picture;
use crate::gui::conversation::{links, media, tokens, RemindIn};
use crate::gui::layout::{drags_window, TOP_BAR};
use crate::gui::network_home::activity_line;
use crate::gui::sidebar::{chat, switcher};
use crate::gui::state::Shell;
use crate::gui::theme::{self, Type};
use crate::gui::time;
use crate::view::now;
use palette::IntoColor;
use gpui::{div, prelude::*, px, AnyElement, Context, Div, ElementId, MouseButton, SharedString, Stateful, Window};
use protocol::{Attachment, Conversation, ConversationKind, Key, Link, MediaFile, Message, MessageKind, Network};
use std::rc::Rc;
use std::time::Duration;

/// Lines stay readable in a wide window.
const READABLE: f32 = 720.;
/// The newest messages drawn of the open conversation.
const SHOWN: usize = 5;
const DRAFTS: usize = 5;
/// Between an avatar and the words beside it.
const GAP: f32 = 10.;
const CARD_PAD: f32 = 12.;
/// A picture is a thumbnail here: enough to know what it is.
const THUMB: f32 = 160.;

impl Shell {
    pub(in crate::gui) fn catch_up_button(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        icon_button("catch-up", "icons/list.svg", false)
            .aria_label("Catch up")
            .tooltip(tip("Catch up", Some("⌘J")))
            .on_click(cx.listener(|this, _, window, cx| this.open_catch_up(window, cx)))
    }

    /// The pane. `None` where nothing-open says something else (People, a phone).
    pub(in crate::gui) fn catch_up(&self, window: &mut Window, cx: &mut Context<Self>) -> Option<Div> {
        if !self.catch_up_place() {
            return None;
        }
        let state = &self.catch_up_state;
        state.drawn.set(true);
        if !state.on_show.replace(true) {
            let shell = cx.weak_entity();
            cx.defer(move |cx| drop(shell.update(cx, |this, cx| this.catch_up_came(cx))));
        }
        if state.refocus.replace(false) && self.sidebar_state.switcher.is_none() {
            let focus = self.focus.clone();
            window.defer(cx, move |window, cx| window.focus(&focus, cx));
        }
        state.emoji.borrow_mut().begin_frame();
        state.emoji_edge.set(media::square_size(18., window.scale_factor()));
        let waiting = state.stack.items().len();
        let body = if waiting > 0 {
            self.catch_up_pile(cx).into_any_element()
        } else if let Some(words) = state.failed.clone().filter(|_| !state.asking) {
            message("Can't load what's new", words)
                .child(div().pt(px(12.)).child(button("catch-up-again", ButtonKind::Secondary, "Try again").on_click(cx.listener(|this, _, _, cx| {
                    this.catch_up_state.asked = None;
                    this.catch_up_refresh(cx);
                    cx.notify();
                }))))
                .into_any_element()
        } else if !state.loaded {
            let slow = state.asked.is_some_and(|at| at.elapsed() >= Duration::from_millis(150));
            div().size_full().when(slow, |body| body.child(placeholder())).into_any_element()
        } else {
            self.catch_up_finished(cx).into_any_element()
        };
        let shell = cx.weak_entity();
        let sweep = move |_: gpui::Bounds<gpui::Pixels>, (), window: &mut Window, cx: &mut gpui::App| drop(shell.update(cx, |this, cx| this.catch_up_state.emoji.get_mut().sweep(window, cx)));
        Some(
            div()
                .relative()
                .size_full()
                .flex()
                .flex_col()
                .child(gpui::canvas(|_, _, _| (), sweep).absolute().size_0())
                .child(self.catch_up_strip(waiting, window, cx))
                .child(div().flex_1().min_h_0().child(body))
                .children(state.notice.clone().map(|(id, words, undo)| {
                    let undo = (undo && state.stack.can_undo()).then(|| {
                        banner_action("catch-up-undo", "Undo").child(keycap("Z")).on_click(cx.listener(|this, _, window, cx| {
                            window.focus(&this.focus, cx);
                            this.catch_up_undo(cx);
                        }))
                    });
                    div()
                        .absolute()
                        .right(px(16.))
                        .bottom(px(16.))
                        .child(fade_in(("catch-up-notice", id as usize), 160, toast(None, words).children(undo)))
                })),
        )
    }

    fn catch_up_strip(&self, waiting: usize, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let end_pad = chrome::end_pad(End::Conversation, 12.);
        let messages = counted(self.catch_up_state.stack.messages() as usize, "message");
        // chatd lists so many at once; the rest come when these are done.
        let more = if self.catch_up_state.more { ", more to come" } else { "" };
        let facts = (waiting > 0).then(|| format!("{}, {messages}{more}", counted(waiting, "conversation")));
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
            .child(div().flex_none().type_title().text_color(theme::text()).child("Catch up"))
            .child(div().flex_1().min_w_0().truncate().type_small().text_color(theme::text_faint()).children(facts))
            .when(waiting > 0, |strip| {
                strip.child(
                    button("catch-up-all", ButtonKind::Ghost, "Mark all read")
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(|this, _, window, cx| {
                            window.focus(&this.focus, cx);
                            this.catch_up_all_done(cx);
                        })),
                )
            })
            .when(end_pad > 12., |strip| strip.child(div().flex_none().w(px(1.)).h(px(16.)).bg(theme::hairline())))
    }

    /// The pile: who is out of reach in a line, then the rows, the focused one open in place.
    fn catch_up_pile(&self, cx: &mut Context<Self>) -> Div {
        let state = &self.catch_up_state;
        let mut rows = div()
            .id("catch-up-rows")
            .size_full()
            .overflow_y_scroll()
            .track_scroll(&state.scroll)
            // The frame's own gutter is the rest of it, so the column is centred in the pane.
            .pl(px(theme::PANE_PAD))
            .pr(px(theme::PANE_PAD - crate::gui::components::scroll::gutter()))
            .pt(px(12.))
            .pb(px(theme::PANE_PAD))
            .flex()
            .flex_col()
            .items_center();
        for (ix, item) in state.stack.items().iter().enumerate() {
            let row = if ix == state.stack.focus() { self.catch_up_card(item, cx).into_any_element() } else { self.catch_up_row(ix, item, cx).into_any_element() };
            rows = rows.child(div().flex_none().w_full().max_w(px(READABLE)).child(row));
        }
        div()
            .size_full()
            .flex()
            .flex_col()
            .children(self.catch_up_offline().map(|words| {
                let line = spoken(gpui::Role::Status, words.clone()).w_full().max_w(px(READABLE)).px(px(CARD_PAD)).type_small().text_color(theme::text_soft()).child(words);
                div().flex_none().w_full().px(px(theme::PANE_PAD)).pt(px(12.)).flex().justify_center().child(line)
            }))
            .child(div().flex_1().min_h_0().child(scroll_frame("catch-up-scroll", state.scroll.clone(), rows).keyboard(false)))
    }

    /// The accounts that cannot say what is new, in one line.
    fn catch_up_offline(&self) -> Option<String> {
        let accounts = &self.snapshot.as_ref()?.accounts;
        let names: Vec<&str> = accounts
            .iter()
            .filter(|account| matches!(account.link, Link::Offline | Link::Expired))
            .map(|account| if account.name.is_empty() { account.key.network.label() } else { account.name.as_str() })
            .collect();
        offline_words(&names)
    }

    /// The first line of a row and of the open one: who, on which network, where, and when.
    fn catch_up_head(&self, c: &Conversation, surface: gpui::Rgba, place: Option<String>, second: Div, cx: &mut Context<Self>) -> Div {
        let badge = row_badge(c);
        div()
            .flex()
            .items_center()
            .gap(px(GAP))
            .child(self.conversation_avatar(c, theme::row_avatar(), surface, cx))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .child(div().min_w_0().truncate().type_ui().font_weight(theme::SEMIBOLD).text_color(theme::text()).child(shown_title(c)))
                            .children(self.marks_shown().then(|| chat::mark(c.key.network, 14., theme::text_faint())))
                            .child(div().flex_1().min_w_0().truncate().type_small().text_color(theme::text_faint()).children(place)),
                    )
                    .child(second.type_small()),
            )
            .child(
                div()
                    .flex_none()
                    .flex()
                    .flex_col()
                    .items_end()
                    .gap(px(2.))
                    .child(div().type_micro().text_color(theme::text_faint()).child(chat::row_time(now(), c.updated)))
                    .child(div().h(px(18.)).flex().items_center().children(badge)),
            )
    }

    fn catch_up_row(&self, ix: usize, item: &Item, cx: &mut Context<Self>) -> Stateful<Div> {
        let c = &item.conversation;
        let key = c.key.clone();
        let place = (!c.space_title.is_empty()).then(|| c.space_title.clone());
        div()
            .id(("catch-up-row", ix))
            .role(gpui::Role::Button)
            .aria_label(format!("{}, {}", c.title, counted(item.total as usize, "message")))
            .h(px(theme::row_height(theme::ROW_TWO)))
            .px(px(CARD_PAD))
            .rounded(px(theme::R_CONTROL))
            .flex()
            .flex_col()
            .justify_center()
            .cursor_pointer()
            .hover(|style| style.bg(theme::hover()))
            .active(|style| style.bg(theme::pressed()))
            .on_click(cx.listener(move |this, _, window, cx| {
                window.focus(&this.focus, cx);
                this.catch_up_close_reply(cx);
                this.catch_up_state.stack.focus_on(&key);
                this.catch_up_moved(cx);
            }))
            .child(self.catch_up_head(c, theme::canvas(), place, self.catch_up_line(c, theme::text_soft()), cx))
    }

    /// The one line under a conversation here and on the homes, as the Inbox writes it.
    pub(in crate::gui) fn catch_up_line(&self, c: &Conversation, color: gpui::Rgba) -> Div {
        if self.age_gated(c) || !prefs::choices().previews {
            return div().min_w_0().truncate().text_color(color).child(self.catch_up_preview(c));
        }
        self.said_line(div().min_w_0().overflow_hidden().flex().items_center().gap(px(4.)), c, color)
    }

    /// The same as plain words.
    pub(in crate::gui) fn catch_up_preview(&self, c: &Conversation) -> String {
        if self.age_gated(c) {
            return chat::AGE_GATE_LINE.to_owned();
        }
        if !prefs::choices().previews {
            return switcher::context(c);
        }
        activity_line(c)
    }

    /// The focused conversation, on the pane's one raised card. The reply field, a card of its
    /// own, goes under it and not inside.
    fn catch_up_card(&self, item: &Item, cx: &mut Context<Self>) -> Div {
        let c = &item.conversation;
        let indent = theme::row_avatar() + GAP;
        let reply = self.catch_up_state.reply.as_ref().filter(|(key, _)| *key == c.key).map(|(_, composer)| composer.clone());
        let shown = item.messages.len().min(SHOWN);
        let earlier = (item.total as usize).saturating_sub(shown);
        let said = div().pl(px(indent)).pt(px(8.)).flex().flex_col();
        let line = |words: String| div().type_body().text_color(theme::text_soft()).child(words);
        let said = if self.age_gated(c) {
            said.child(line(chat::AGE_GATE_LINE.to_owned()))
        } else if !prefs::choices().previews {
            said.child(line("Message previews are off. Open it to read.".to_owned()))
        } else if item.messages.is_empty() {
            // Its messages are on their way: the row's own line stands in for them.
            said.child(line(self.catch_up_preview(c)))
        } else {
            said.when(earlier > 0, |said| {
                said.child(
                    div()
                        .id("catch-up-earlier")
                        .role(gpui::Role::Button)
                        .cursor_pointer()
                        .pb(px(4.))
                        .type_small()
                        .text_color(theme::text_soft())
                        .hover(|style| style.text_color(theme::text()))
                        .on_click(cx.listener(|this, _, window, cx| this.catch_up_act(Act::Open, window, cx)))
                        .child(format!("Show {earlier} earlier")),
                )
            })
            .children(self.catch_up_messages(c, &item.messages[item.messages.len() - shown..], cx))
        };
        let card = div()
            .my(px(4.))
            .p(px(CARD_PAD))
            .rounded(px(theme::R_CARD))
            .bg(theme::raised())
            .child(self.catch_up_head(c, theme::raised(), None, div().min_w_0().truncate().text_color(theme::text_faint()).child(switcher::context(c)), cx))
            .child(said)
            .when(reply.is_none(), |card| card.child(self.catch_up_actions(c, cx).pl(px(indent - 8.)).pt(px(8.))));
        let Some(composer) = reply else {
            return card;
        };
        // The dock's own margins are for a pane's edge; here the card above is the edge. The strip
        // that says why there is no field has none above it.
        let above = if composer.read(cx).can_type() { -12. } else { 4. };
        div().child(card).child(div().mx(px(-20.)).mt(px(above)).child(composer))
    }

    /// The messages as the conversation draws them: a name when the sender changes, then words.
    fn catch_up_messages(&self, c: &Conversation, messages: &[Rc<Message>], cx: &mut Context<Self>) -> Vec<AnyElement> {
        let mut before: Option<&Message> = None;
        let mut drawn = Vec::with_capacity(messages.len());
        for message in messages {
            let message: &Message = message;
            let follows = before.is_some_and(|before| before.sender.id == message.sender.id && message.sent - before.sent < 420);
            // In a direct message the card's own header says who.
            let named = (c.kind != ConversationKind::Direct && !follows && message.kind == MessageKind::Normal).then(|| {
                let role = message.sender.role_color.map(theme::role_color);
                let ink = if message.outgoing { theme::text() } else { role.unwrap_or_else(|| theme::person_ink(tint_of(&message.sender.name))) };
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(div().min_w_0().truncate().type_ui().font_weight(theme::SEMIBOLD).text_color(ink).child(message.sender.name.clone()))
                    .child(div().flex_none().type_micro().text_color(theme::text_faint()).child(time::clock(message.sent)))
            });
            drawn.push(
                div()
                    .when(before.is_some(), |row| row.pt(px(if follows { 4. } else { 8. })))
                    .flex()
                    .flex_col()
                    .children(named)
                    .children(self.catch_up_words(c, message, cx))
                    .children(message.attachments.iter().enumerate().map(|(ix, file)| self.catch_up_file(c, message, ix, file, cx)))
                    .into_any_element(),
            );
            before = Some(message);
        }
        drawn
    }

    fn catch_up_words(&self, c: &Conversation, message: &Message, cx: &mut Context<Self>) -> Vec<AnyElement> {
        if message.seal == protocol::Seal::Undecryptable {
            let line = div().flex().items_center().gap(px(6.)).type_body().italic().text_color(theme::text_faint());
            return vec![line.child(glyph("icons/lock.svg", 12., theme::text_faint())).child(protocol::UNDECRYPTABLE).into_any_element()];
        }
        if message.kind != MessageKind::Normal {
            return vec![div().type_small().text_color(theme::text_faint()).child(message.text.clone()).into_any_element()];
        }
        if message.text.trim().is_empty() {
            // A card, a poll or a sticker alone: the row's line names it.
            let said = message.attachments.is_empty().then(|| self.catch_up_preview(c));
            return said.map(|words| div().type_body().text_color(theme::text_soft()).child(words).into_any_element()).into_iter().collect();
        }
        let mut spans = message.spans.clone();
        for span in &mut spans {
            if let protocol::Style::Emoji { file } = &mut span.style {
                // Its name stands in until the file is here, as in the conversation.
                file.path = self.media_path(&c.key, Some(file)).map(|path| path.to_string_lossy().into_owned());
                if prefs::choices().images && self.media_missing(&c.key, file) {
                    let wanted = (c.key.clone(), file.id.clone());
                    let shell = cx.weak_entity();
                    cx.defer(move |cx| drop(shell.update(cx, |this, cx| this.want_media(vec![wanted], cx))));
                }
            }
        }
        let text = |block: usize, inline: &Inline, color: gpui::Rgba, cx: &mut Context<Self>| self.catch_up_rich(c, message, block, inline, color, cx);
        rich::blocks(&message.text, &spans)
            .iter()
            .enumerate()
            .map(|(ix, block)| {
                // Flex columns, as `Rich` reads its own layout.
                let column = || div().max_w(px(tokens::MEASURE)).min_w_0().flex().flex_col().type_body();
                match block {
                    Block::Text(inline) => column().child(text(ix, inline, theme::text(), cx)),
                    Block::Heading { text: inline, .. } => column().font_weight(theme::SEMIBOLD).child(text(ix, inline, theme::text(), cx)),
                    Block::Small(inline) => column().type_small().child(text(ix, inline, theme::text_faint(), cx)),
                    Block::Quote(inline) => div()
                        .mt(px(3.))
                        .flex()
                        .child(div().w(px(3.)).flex_none().rounded(px(2.)).bg(tokens::border_strong()))
                        .child(column().pl(px(12.)).child(text(ix, inline, theme::text_soft(), cx))),
                    Block::Item { ordered, depth, number, text: inline } => div()
                        .pl(px(22. * f32::from(*depth)))
                        .flex()
                        .type_body()
                        .child(div().w(px(22.)).flex_none().text_color(theme::text_faint()).child(if *ordered { format!("{number}.") } else { "•".to_owned() }))
                        .child(column().flex_1().child(text(ix, inline, theme::text(), cx))),
                    Block::Code { text, .. } => {
                        // Enough of it to know what it is; the conversation has the rest.
                        let first: Vec<&str> = text.lines().take(6).collect();
                        div().mt(px(4.)).max_w(px(tokens::MEASURE)).overflow_hidden().p(px(8.)).rounded(px(theme::R_CONTROL)).bg(tokens::code_inline()).font_family(tokens::MONO).type_small().text_color(theme::text()).child(first.join("\n"))
                    }
                }
                .into_any_element()
            })
            .collect()
    }

    /// One block of text. A link that needs no question opens; anything else a message can do
    /// (ask about a link, open a spoiler, show a person) is the open conversation's to do.
    fn catch_up_rich(&self, c: &Conversation, message: &Message, block: usize, inline: &Inline, color: gpui::Rgba, cx: &mut Context<Self>) -> Rich {
        let hot: Vec<Option<String>> = inline.runs.iter().map(|run| run.link.clone()).collect();
        let this = cx.weak_entity();
        let (images, edge) = (&self.catch_up_state.emoji, self.catch_up_state.emoji_edge.get());
        let mut emoji = |file: &MediaFile| match images.borrow_mut().get(file.path.as_deref()?, edge, None, cx, Self::catch_up_decoded) {
            Picture::Ready(image) => Some(image),
            _ => None,
        };
        let look = Look {
            color: color.into_color(),
            hovered: None,
            revealed: &|_| false,
            emoji: &mut emoji,
            selection: None,
            dragging: false,
            history: false,
        };
        let id = ElementId::Name(SharedString::from(format!("catch-up-{}-{block}", message.id)));
        Rich::new(id, inline, look, move |event, window, cx| {
            let TextEvent::Click(run, _) = event else {
                return;
            };
            if let Some(url) = hot.get(run).and_then(Option::as_deref) {
                let known = protocol::link::Destination::parse(url)
                    .is_some_and(|to| links::opens_at_once(&to, prefs::choices().confirm_links, prefs::trusted_links().contains(&to.domain)));
                if known {
                    links::open_external_link(url, cx);
                    return;
                }
            }
            let _ = this.update(cx, |this, cx| this.catch_up_act(Act::Open, window, cx));
        })
    }

    /// A still as a small thumbnail once it is on disk; anything else, and anything covered, by
    /// name. A press opens the conversation, where it can be seen or played.
    fn catch_up_file(&self, c: &Conversation, message: &Message, ix: usize, file: &Attachment, cx: &mut Context<Self>) -> Stateful<Div> {
        let covered = file.spoiler || file.view_once || message.seal == protocol::Seal::Undecryptable;
        let still = media::poster(file).filter(|_| !covered && (media::shape(file).is_visual() || file.sticker));
        let path = still.and_then(|still| self.media_path(&c.key, Some(still)));
        if let Some(still) = still.filter(|still| path.is_none() && prefs::choices().images && self.media_missing(&c.key, still)) {
            let wanted = (c.key.clone(), still.id.clone());
            let shell = cx.weak_entity();
            cx.defer(move |cx| drop(shell.update(cx, |this, cx| this.want_media(vec![wanted], cx))));
        }
        let holder = div()
            .id(ElementId::Name(SharedString::from(format!("catch-up-file-{}-{ix}", message.id))))
            .mt(px(6.))
            .flex_none()
            .cursor_pointer()
            .on_click(cx.listener(|this, _, window, cx| this.catch_up_act(Act::Open, window, cx)));
        let name = if file.alt.is_empty() { media::type_label(file) } else { file.alt.clone() };
        if let (Some(still), true) = (still, path.is_some() || prefs::choices().images) {
            // Its place is kept while it loads, so nothing under it moves.
            let natural = if file.file.width > 0 { (file.file.width, file.file.height) } else { (still.width, still.height) };
            let (width, height) = thumb_size(natural);
            return holder
                .role(gpui::Role::Image)
                .aria_label(name)
                .w(px(width))
                .h(px(height))
                .rounded(px(theme::R_CONTROL))
                .overflow_hidden()
                .bg(theme::hover())
                .children(path.map(|path| gpui::img(path).size_full().rounded(px(theme::R_CONTROL)).object_fit(gpui::ObjectFit::Cover)));
        }
        let words = if covered { "Hidden until you open it".to_owned() } else if file.name.is_empty() { name } else { file.name.clone() };
        holder
            .flex()
            .items_center()
            .gap(px(6.))
            .type_ui()
            .text_color(theme::text_soft())
            .hover(|style| style.text_color(theme::text()))
            .child(glyph("icons/paperclip.svg", 14., theme::text_faint()))
            .child(div().min_w_0().truncate().child(words))
    }

    fn catch_up_actions(&self, c: &Conversation, cx: &mut Context<Self>) -> Div {
        let action = |id: &'static str, label: &'static str, key: &'static str, act: Act, cx: &mut Context<Self>| {
            button(id, ButtonKind::Ghost, label)
                .px(px(8.))
                .child(keycap(key))
                .on_click(cx.listener(move |this, _, window, cx| this.catch_up_act(act, window, cx)))
        };
        let lit = self.catch_up_state.later;
        let can_remind = self.catch_up_can_remind();
        let later = div()
            .relative()
            .child(
                action("catch-up-later", "Later", "H", Act::Later, cx)
                    .when(lit.is_some(), |button| button.bg(theme::selected()))
                    // Its messages are on their way, and a reminder needs one to be on.
                    .when(!can_remind, |button| button.aria_disabled(true).opacity(0.4)),
            )
            .children(lit.map(|lit| self.catch_up_later_menu(lit, cx)));
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(4.))
            .when(!c.read_only, |row| row.child(action("catch-up-reply", "Reply", "R", Act::Reply, cx)))
            .child(action("catch-up-done", "Done", "E", Act::Done, cx))
            .child(later)
            .when(self.catch_up_can_mute(c), |row| {
                row.child(action("catch-up-mute", "Mute", "M", Act::Mute, cx).tooltip(tip("Mute for 8 hours", None)))
            })
            .child(action("catch-up-open", "Open", "↩", Act::Open, cx))
    }

    fn catch_up_later_menu(&self, lit: usize, cx: &mut Context<Self>) -> AnyElement {
        let mut choices = menu().w(px(220.)).on_mouse_down_out(cx.listener(|this, _, _, cx| {
            this.catch_up_state.later = None;
            cx.notify();
        }));
        for (ix, when) in RemindIn::CHOICES.into_iter().enumerate() {
            choices = choices.child(
                menu_item(("catch-up-when", ix), None, when.label(), Some(["1", "2", "3", "4"][ix]))
                    .when(ix == lit, |row| row.bg(theme::selected()))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        window.focus(&this.focus, cx);
                        this.catch_up_remind(when, cx);
                    })),
            );
        }
        let placed = gpui::anchored().snap_to_window_with_margin(px(8.)).child(div().pt(px(4.)).child(fade_in("catch-up-later-menu", 120, choices)));
        div().absolute().top_full().left_0().child(gpui::deferred(placed).priority(Layer::Menu as usize)).into_any_element()
    }

    /// Nothing waits. The drafts I left are the one thing still unfinished.
    fn catch_up_finished(&self, cx: &mut Context<Self>) -> Div {
        let line = self.catch_up_offline().unwrap_or_else(|| "Nothing new is waiting for you.".to_owned());
        let drafts: Vec<(Key, String, String)> = self
            .sidebar_state
            .inbox
            .all()
            .iter()
            .filter(|row| !self.draft_of(row).trim().is_empty())
            .take(DRAFTS)
            .map(|row| (row.key.clone(), row.title.clone(), chat::one_line(self.draft_of(row)).into_owned()))
            .collect();
        let rows = drafts.into_iter().enumerate().map(|(ix, (key, title, words))| {
            let named = title.clone();
            div()
                .id(("catch-up-draft", ix))
                .role(gpui::Role::Button)
                .tab_index(0)
                .focus_visible(|style| style.shadow(theme::focus_ring_inset()))
                .h(px(theme::row_height(theme::ROW_ONE)))
                .px(px(8.))
                .rounded(px(theme::R_CONTROL))
                .flex()
                .items_center()
                .cursor_pointer()
                .hover(|style| style.bg(theme::hover()))
                .type_ui()
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.select(key.clone(), &named, cx);
                    cx.notify();
                }))
                .child(div().flex_none().max_w(px(220.)).truncate().text_color(theme::text()).child(format!("Draft to {title}:")))
                .child(div().flex_1().min_w_0().pl(px(4.)).truncate().text_color(theme::text_soft()).child(words))
        });
        message("You're caught up", line).child(div().pt(px(16.)).w_full().max_w(px(420.)).flex().flex_col().children(rows))
    }
}

/// A plain state in the middle of the pane: a title, one line, and what the caller adds.
fn message(title: &'static str, line: String) -> Div {
    div()
        .size_full()
        .pb(px(TOP_BAR))
        .px(px(theme::PANE_PAD))
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .child(spoken(gpui::Role::Heading, title).type_title().text_color(theme::text()).child(title))
        .child(div().pt(px(4.)).type_ui().text_center().text_color(theme::text_soft()).child(line))
}

pub(in crate::gui) fn shown_title(c: &Conversation) -> String {
    match c.kind {
        ConversationKind::Channel | ConversationKind::Announcement | ConversationKind::Voice | ConversationKind::Forum
            if !matches!(c.key.network, Network::Telegram | Network::Teams) =>
        {
            format!("#{}", c.title.trim_start_matches('#'))
        }
        _ => c.title.clone(),
    }
}

pub(super) fn counted(count: usize, noun: &str) -> String {
    format!("{count} {noun}{}", if count == 1 { "" } else { "s" })
}

fn offline_words(names: &[&str]) -> Option<String> {
    let (last, rest) = names.split_last()?;
    let (who, verb) = if rest.is_empty() { ((*last).to_owned(), "is") } else { (format!("{} and {last}", rest.join(", ")), "are") };
    Some(format!("{who} {verb} offline, so anything new there isn't listed."))
}

/// A picture's place: no more than [`THUMB`] high and one and a half of it wide, never enlarged.
fn thumb_size((width, height): (u32, u32)) -> (f32, f32) {
    if width == 0 || height == 0 {
        return (THUMB, THUMB);
    }
    let (width, height) = (width as f32, height as f32);
    let scale = (THUMB * 1.5 / width).min(THUMB / height).min(1.);
    ((width * scale).max(32.), (height * scale).max(32.))
}

/// The pile's geometry with nothing in it yet: the open card, then rows.
fn placeholder() -> Div {
    let head = |name: f32, line: f32| {
        div()
            .h(px(theme::row_avatar()))
            .flex()
            .items_center()
            .gap(px(GAP))
            .child(div().size(px(theme::row_avatar())).rounded_full().bg(theme::hover()))
            .child(div().flex().flex_col().gap(px(8.)).child(skeleton(name, 10.)).child(skeleton(line, 8.)))
    };
    let words = div().pl(px(theme::row_avatar() + GAP)).pt(px(16.)).pb(px(theme::CONTROL + 8.)).flex().flex_col().gap(px(12.));
    let rows = [(120., 260.), (90., 200.), (140., 300.), (100., 180.), (130., 240.)];
    let column = div()
        .w_full()
        .max_w(px(READABLE))
        .flex()
        .flex_col()
        .child(div().my(px(4.)).p(px(CARD_PAD)).rounded(px(theme::R_CARD)).bg(theme::raised()).child(head(120., 90.)).child(words.child(skeleton(340., 10.)).child(skeleton(220., 10.))))
        .children(rows.map(|(name, line)| div().h(px(theme::row_height(theme::ROW_TWO))).px(px(CARD_PAD)).flex().items_center().child(head(name, line))));
    div().w_full().px(px(theme::PANE_PAD)).pt(px(12.)).flex().justify_center().child(column)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_words_count_and_name() {
        assert_eq!(counted(1, "message"), "1 message");
        assert_eq!(counted(14, "message"), "14 messages");
        assert_eq!(offline_words(&[]), None);
        assert_eq!(offline_words(&["Harbor Labs"]).unwrap(), "Harbor Labs is offline, so anything new there isn't listed.");
        assert_eq!(offline_words(&["A", "B", "C"]).unwrap(), "A, B and C are offline, so anything new there isn't listed.");
    }

    #[test]
    fn a_thumbnail_keeps_its_shape_and_never_grows() {
        let close = |(w, h): (f32, f32), (x, y): (f32, f32)| (w - x).abs() < 0.01 && (h - y).abs() < 0.01;
        assert!(close(thumb_size((640, 480)), (213.33, 160.)));
        assert!(close(thumb_size((1600, 400)), (240., 60.)));
        assert_eq!(thumb_size((100, 80)), (100., 80.));
        assert_eq!(thumb_size((0, 0)), (THUMB, THUMB));
    }
}
