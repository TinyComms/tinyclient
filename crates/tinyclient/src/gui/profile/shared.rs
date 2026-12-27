//! Shared: Photos, Files, then Links, Pinned and the rest of one conversation. A list from the cache says so;
//! a count is drawn only when the network gave a total; "Search all" asks the network once,
//! on a click, never by itself.

use crate::gui::components::{glyph, Avatar};
use crate::gui::people::Hub;
use crate::gui::theme::{self, Type};
use gpui::{div, prelude::*, px, App, Div, Entity, Rgba};
use protocol::{Key, Message, Network, Request, Response, SharedItem, SharedKind};

/// Items read at once. The conversation has the rest.
const LIMIT: u32 = 60;
/// Between two photos, and their corners.
const GAP: f32 = 4.;
const TILE_RADIUS: f32 = 10.;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Kind(SharedKind),
    Pinned,
    Later,
}

/// What one tab holds, and how much of the whole that is.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Page {
    pub items: Vec<SharedItem>,
    pub pinned: Vec<Message>,
    pub more: bool,
    /// The network's own whole list (a search ran, or the network keeps one).
    pub complete: bool,
    pub total: Option<u32>,
    /// An answer came; until then nothing is claimed.
    pub read: bool,
}

/// The source line under the tabs, and what ends the list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Source {
    pub line: String,
    pub search: bool,
    /// Teams: the rest lives in the official app.
    pub open_in: bool,
}

fn none_words(network: Network, tab: Tab) -> &'static str {
    match tab {
        Tab::Kind(SharedKind::Media) => "No photos or videos in this chat",
        Tab::Kind(SharedKind::Files) => "No files in this chat",
        Tab::Kind(SharedKind::Links) => "No links in this chat",
        Tab::Kind(SharedKind::Music) => "No music in this chat",
        Tab::Kind(SharedKind::Voice) => "No voice messages in this chat",
        Tab::Kind(SharedKind::Gifs) => "No GIFs in this chat",
        Tab::Pinned if network == Network::Messages => "No starred messages in this chat",
        Tab::Pinned => "Nothing pinned in this chat",
        Tab::Later if network == Network::Slack => "No saved messages. What you save in Slack's own Later or To-dos is not listed here.",
        Tab::Later => "No saved messages",
    }
}

/// The honesty rule, decided from the answer alone.
pub fn source(network: Network, tab: Tab, page: &Page) -> Source {
    let count = if matches!(tab, Tab::Pinned | Tab::Later) { page.pinned.len() } else { page.items.len() } as u32;
    let net = network.label();
    // Pinned / Later is the network's own list, asked of it.
    if page.complete || matches!(tab, Tab::Pinned | Tab::Later) {
        let line = match (count, page.total.unwrap_or(count)) {
            (0, _) => none_words(network, tab).to_owned(),
            (_, total) => format!("All on {net} · {total}"),
        };
        return Source { line, search: false, open_in: false };
    }
    let line = match count {
        0 => "None in the messages loaded here".to_owned(),
        count => format!("From messages loaded here · {count}"),
    };
    // CONTRACT: Teams has no confirmed route to a chat's files, so its list is never searched.
    match network {
        Network::Teams => Source { line, search: false, open_in: true },
        // Signal keeps nothing on its servers; the local cache is all there is.
        Network::Signal => {
            let line = match (tab, count) {
                (Tab::Kind(SharedKind::Media | SharedKind::Files), 0) => {
                    "Photos and files from Signal are not shown yet".to_owned()
                }
                (_, 0) => "From messages on this computer".to_owned(),
                (_, count) => format!("From messages on this computer · {count}"),
            };
            Source { line, search: false, open_in: false }
        }
        // Tiny and Messages have no shared search. Slack has no links list, so that tab
        // must not offer a search that the network refuses and then wipes the cache.
        Network::Tiny | Network::Messages => Source { line, search: false, open_in: false },
        Network::Slack if matches!(tab, Tab::Kind(SharedKind::Links)) => Source { line, search: false, open_in: false },
        _ => Source { line, search: true, open_in: false },
    }
}

/// A count on a tab only when the network gave an exact total.
pub fn tab_count(page: &Page) -> Option<u32> {
    page.total
}

/// The tabs a network has. Pinned (or Starred on Messages) is hidden where the network does not serve it
/// (for Tiny, only shown when the server advertises the `pins` capability).
pub fn tabs(network: Network) -> Vec<Tab> {
    tabs_for(network, false)
}

pub fn tabs_for(network: Network, has_pins: bool) -> Vec<Tab> {
    let mut tabs = vec![Tab::Kind(SharedKind::Media), Tab::Kind(SharedKind::Files), Tab::Kind(SharedKind::Links)];
    if network == Network::Telegram {
        tabs.push(Tab::Kind(SharedKind::Music));
        tabs.push(Tab::Kind(SharedKind::Voice));
        tabs.push(Tab::Kind(SharedKind::Gifs));
    }
    if network != Network::Tiny || has_pins {
        tabs.push(Tab::Pinned);
    }
    if matches!(network, Network::Slack | Network::Teams) {
        tabs.push(Tab::Later);
    }
    tabs
}

/// The network keeps a whole, counted list of what was shared and gives it in one request,
/// so it is asked at once rather than the cache: Telegram (`messages.search` with its count).
pub fn whole_at_open(network: Network) -> bool {
    network == Network::Telegram
}

/// One conversation's Shared, held by the pane that draws it. Photos and Files are always read
/// and shown; the other lists are read when their row unfolds.
#[derive(Default)]
pub struct Shared {
    pub conversation: Option<Key>,
    /// The list unfolded: one of the rows under Files, or Photos or Files in full.
    pub open: Option<Tab>,
    held: Vec<(Tab, Held)>,
    /// Exact totals the network gave, by tab, for this conversation.
    pub totals: Vec<(Tab, u32)>,
    asked: u64,
}

/// One tab's list, and the request it answers.
#[derive(Default)]
struct Held {
    asked: u64,
    page: Page,
}

const PHOTOS: Tab = Tab::Kind(SharedKind::Media);
const FILES: Tab = Tab::Kind(SharedKind::Files);

impl Shared {
    /// Lists this conversation, from the cache. The same one again keeps what is held.
    pub fn show<V: 'static>(&mut self, conversation: Option<Key>, entity: &Entity<V>, cx: &mut App, held: impl Fn(&mut V) -> &mut Shared + Copy + 'static) {
        if conversation == self.conversation {
            return;
        }
        self.conversation = conversation;
        self.open = None;
        self.held.clear();
        self.totals.clear();
        self.ask(PHOTOS, false, entity, cx, held);
        self.ask(FILES, false, entity, cx, held);
        // Where the network counts it all, every other list's count is asked with these.
        if let Some(conversation) = self.conversation.clone().filter(|key| whole_at_open(key.network)) {
            for kind in [SharedKind::Links, SharedKind::Music, SharedKind::Voice, SharedKind::Gifs] {
                self.count(conversation.clone(), kind, entity, cx, held);
            }
        }
    }

    /// One tab's exact total, from the network's own count; the list waits for its row.
    fn count<V: 'static>(&self, conversation: Key, kind: SharedKind, entity: &Entity<V>, cx: &mut App, held: impl Fn(&mut V) -> &mut Shared + 'static) {
        let weak = entity.downgrade();
        let request = Request::Shared { conversation: conversation.clone(), kind, before: None, limit: 1, search: true };
        crate::gui::people::ask_later(cx, request, move |answer, cx| {
            let Ok(Response::Shared { total: Some(total), .. }) = answer else {
                return;
            };
            let _ = weak.update(cx, |view, cx| {
                let shared = held(view);
                if shared.conversation.as_ref() == Some(&conversation) {
                    shared.told(Tab::Kind(kind), total);
                    cx.notify();
                }
            });
        });
    }

    fn told(&mut self, tab: Tab, total: u32) {
        self.totals.retain(|(known, _)| *known != tab);
        self.totals.push((tab, total));
    }

    /// What a tab holds, once asked for.
    fn page(&self, tab: Tab) -> Option<&Page> {
        self.held.iter().find(|(known, _)| *known == tab).map(|(_, held)| &held.page)
    }

    /// The exact count a tab carries, when the network gave one.
    pub fn total_of(&self, tab: Tab) -> Option<u32> {
        self.page(tab).and_then(tab_count).or_else(|| self.totals.iter().find(|(known, _)| *known == tab).map(|(_, total)| *total))
    }

    /// Unfolds a list, or folds the one that is open.
    pub fn pick<V: 'static>(&mut self, tab: Tab, entity: &Entity<V>, cx: &mut App, held: impl Fn(&mut V) -> &mut Shared + Copy + 'static) {
        self.open = (self.open != Some(tab)).then_some(tab);
        if self.open.is_some() && self.page(tab).is_none() {
            self.ask(tab, false, entity, cx, held);
        }
    }

    /// The user clicked "Search all": the network is asked for what is on show.
    pub fn search<V: 'static>(&mut self, entity: &Entity<V>, cx: &mut App, held: impl Fn(&mut V) -> &mut Shared + Copy + 'static) {
        let Some(network) = self.conversation.as_ref().map(|key| key.network) else {
            return;
        };
        for tab in self.partial(network) {
            self.ask(tab, true, entity, cx, held);
        }
    }

    /// The lists on show that the network can be asked for in full.
    fn partial(&self, network: Network) -> Vec<Tab> {
        let mut shown = vec![PHOTOS, FILES];
        shown.extend(self.open.filter(|tab| !matches!(*tab, PHOTOS | FILES)));
        shown.retain(|tab| self.page(*tab).is_some_and(|page| page.read && source(network, *tab, page).search));
        shown
    }

    /// `search`: the network is asked. A network that gives its whole list at open is asked then
    /// too, and the cache answers if it cannot.
    fn ask<V: 'static>(&mut self, tab: Tab, search: bool, entity: &Entity<V>, cx: &mut App, held: impl Fn(&mut V) -> &mut Shared + Copy + 'static) {
        let whole = !search && self.conversation.as_ref().is_some_and(|key| whole_at_open(key.network));
        self.send(tab, search || whole, whole, entity, cx, held);
    }

    /// `or_cache`: when the network cannot say, the cache is asked instead.
    fn send<V: 'static>(&mut self, tab: Tab, search: bool, or_cache: bool, entity: &Entity<V>, cx: &mut App, held: impl Fn(&mut V) -> &mut Shared + Copy + 'static) {
        let Some(conversation) = self.conversation.clone() else {
            return;
        };
        self.asked += 1;
        let asked = self.asked;
        match self.held.iter_mut().find(|(known, _)| *known == tab) {
            Some((_, held)) => held.asked = asked,
            None => self.held.push((tab, Held { asked, page: Page::default() })),
        }
        let weak = entity.downgrade();
        let request = match tab {
            Tab::Kind(kind) => Request::Shared { conversation, kind, before: None, limit: LIMIT, search },
            Tab::Pinned => Request::Pinned { conversation },
            Tab::Later => Request::StarredMessages {
                account: conversation.account(),
                conversation: None,
                limit: LIMIT,
            },
        };
        crate::gui::people::ask_later(cx, request, move |answer, cx| {
            let page = match answer {
                Ok(Response::Shared { items, more, complete, total, .. }) => {
                    Some(Page { items, pinned: Vec::new(), more, complete, total, read: true })
                }
                Ok(Response::Pinned { messages, .. }) => {
                    let total = Some(messages.len() as u32);
                    Some(Page { items: Vec::new(), pinned: messages, more: false, complete: true, total, read: true })
                }
                _ if or_cache => None,
                // A refused search leaves the cache's list in place.
                _ if search => return,
                // Nothing claimed: the honest empty line, from the cache.
                _ => Some(Page { read: true, ..Page::default() }),
            };
            let _ = weak.update(cx, |view, cx| {
                let entity = cx.entity();
                let shared = held(view);
                let Some((_, slot)) = shared.held.iter_mut().find(|(known, slot)| *known == tab && slot.asked == asked) else {
                    return;
                };
                match page {
                    Some(page) => {
                        let total = page.total;
                        slot.page = page;
                        if let Some(total) = total {
                            shared.told(tab, total);
                        }
                        cx.notify();
                    }
                    None => shared.send(tab, false, false, &entity, cx, held),
                }
            });
        });
    }
}

/// What a link reads as with no title: its host and path.
pub fn link_words(url: &str) -> &str {
    url.trim_start_matches("https://").trim_start_matches("http://").trim_end_matches('/')
}

fn host(url: &str) -> &str {
    link_words(url).split('/').next().unwrap_or("")
}

/// `0:14`
fn duration(seconds: u32) -> String {
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

pub type Hook = Box<dyn Fn(&mut gpui::Window, &mut App)>;
pub type PickHook = Box<dyn Fn(Tab, &mut gpui::Window, &mut App)>;

/// Callbacks the drawing hands back to the pane.
pub struct Hooks {
    pub pick: PickHook,
    pub search: Hook,
    pub open_in: Option<Hook>,
}

/// Photos and files shown before "Show all".
const FIRST_PHOTOS: usize = 9;
const FIRST_FILES: usize = 4;

fn row_of(network: Network, tab: Tab) -> (&'static str, &'static str) {
    match tab {
        Tab::Kind(SharedKind::Media) => ("icons/image.svg", "Photos"),
        Tab::Kind(SharedKind::Files) => ("icons/file.svg", "Files"),
        Tab::Kind(SharedKind::Links) => ("icons/link.svg", "Links"),
        Tab::Kind(SharedKind::Music) => ("icons/headphones.svg", "Music"),
        Tab::Kind(SharedKind::Voice) => ("icons/mic.svg", "Voice messages"),
        Tab::Kind(SharedKind::Gifs) => ("icons/image.svg", "GIFs"),
        Tab::Pinned if network == Network::Messages => ("icons/bookmark.svg", "Starred"),
        Tab::Pinned => ("icons/pin.svg", "Pinned"),
        Tab::Later => ("icons/bookmark.svg", "Saved"),
    }
}

/// What is said under the lists when they may not be the whole of it, or are empty.
fn note(shared: &Shared, network: Network) -> Option<String> {
    let pages: Vec<(Tab, &Page)> = [PHOTOS, FILES].into_iter().filter_map(|tab| Some((tab, shared.page(tab)?))).collect();
    if pages.len() < 2 || pages.iter().any(|(_, page)| !page.read) {
        return None;
    }
    let empty = pages.iter().all(|(_, page)| page.items.is_empty());
    if pages.iter().all(|(_, page)| page.complete) {
        return empty.then(|| "No photos or files in this chat".to_owned());
    }
    let (tab, page) = *pages.iter().find(|(_, page)| !page.items.is_empty()).unwrap_or(&pages[0]);
    let told = source(network, tab, page);
    if told.open_in {
        return Some(format!("The rest is in {}.", network.label()));
    }
    // Each section's own length says the count; this says where it was read.
    Some(told.line.split(" · ").next().unwrap_or_default().to_owned())
}

/// Photos, Files, then a row for each other list. `width` is the content width, for the tiles;
/// `ink` is the colour of the person a name belongs to.
pub fn draw(shared: &Shared, network: Network, has_pins: bool, hub: &Hub, width: f32, ink: &dyn Fn(&str) -> Rgba, hooks: Hooks, cx: &mut App) -> Div {
    let Hooks { pick, search, open_in } = hooks;
    let pick = std::rc::Rc::new(pick);
    let mut body = div().px(px(theme::PANE_PAD)).flex().flex_col();
    for (tab, first) in [(PHOTOS, FIRST_PHOTOS), (FILES, FIRST_FILES)] {
        let Some(page) = shared.page(tab).filter(|page| !page.items.is_empty()) else {
            continue;
        };
        let whole = shared.open == Some(tab);
        let pick = pick.clone();
        let all = (page.items.len() > first).then(|| {
            div()
                .id(row_of(network, tab).1)
                .role(gpui::Role::Button)
                .type_small()
                .text_color(theme::text_faint())
                .cursor_pointer()
                .hover(|all| all.text_color(theme::text()))
                .child(if whole { "Show fewer" } else { "Show all" })
                .on_click(move |_, window, cx| pick(tab, window, cx))
        });
        body = body
            .child(super::draw::label(row_of(network, tab).1).flex().items_baseline().justify_between().children(all))
            .child(list(shared, tab, page, if whole { page.items.len() } else { first }, hub, width, ink, cx));
    }
    let mut rows = div().mt(px(12.)).flex().flex_col();
    for (ix, tab) in tabs_for(network, has_pins).into_iter().filter(|tab| !matches!(*tab, PHOTOS | FILES)).enumerate() {
        let (icon, words) = row_of(network, tab);
        let open = shared.open == Some(tab);
        let count = shared.total_of(tab);
        let pick = pick.clone();
        rows = rows.child(
            super::draw::foot_action(("shared-row", ix), icon, words)
                .child(div().flex_1())
                .children(count.map(|count| div().type_small().text_color(theme::text_faint()).child(super::facts::thousands(count))))
                .child(glyph(if open { "icons/chevron-down.svg" } else { "icons/chevron-right.svg" }, 14., theme::text_faint()))
                .on_click(move |_, window, cx| pick(tab, window, cx)),
        );
        if let Some(page) = shared.page(tab).filter(|page| open && page.read) {
            let told = source(network, tab, page);
            rows = rows.child(
                div()
                    .pb(px(8.))
                    .flex()
                    .flex_col()
                    .child(div().py(px(4.)).type_small().text_color(theme::text_faint()).child(told.line))
                    .child(list(shared, tab, page, page.items.len(), hub, width, ink, cx)),
            );
        }
    }
    if !shared.partial(network).is_empty() {
        rows = rows.child(
            super::draw::foot_action("shared-search", "icons/search.svg", format!("Search all on {}", network.label()))
                .on_click(move |_, window, cx| search(window, cx)),
        );
    } else if let Some(note) = note(shared, network) {
        rows = rows.child(div().pt(px(4.)).type_small().text_color(theme::text_faint()).child(note));
    }
    // Only where nothing else on the pane opens the network's app.
    if let (true, Some(open_in)) = (network == Network::Teams, open_in) {
        rows = rows.child(super::draw::open_in("shared-open", network).on_click(move |_, window, cx| open_in(window, cx)));
    }
    body.child(rows)
}

/// The first `count` of a list's items.
#[allow(clippy::too_many_arguments)]
fn list(shared: &Shared, tab: Tab, page: &Page, count: usize, hub: &Hub, width: f32, ink: &dyn Fn(&str) -> Rgba, cx: &mut App) -> Div {
    let Some(conversation) = &shared.conversation else {
        return div();
    };
    let account = conversation.account();
    let items = &page.items[..count.min(page.items.len())];
    match tab {
        Tab::Kind(SharedKind::Media | SharedKind::Gifs) => {
            // Three to a row, each a third of the row, whatever the pane's width; the height
            // follows the width the pane says it has.
            let tile = ((width - 2. * GAP) / 3.).floor().max(40.);
            let tiles: Vec<_> = items.iter().enumerate().filter_map(|(ix, item)| {
                let attachment = item.attachment.as_ref()?;
                let shown = attachment.thumb.as_ref().unwrap_or(&attachment.file);
                let picture = hub.file(&account, shown, cx);
                let on_disk = attachment.file.path.clone();
                Some(
                    div()
                        .id(("shared-tile", ix))
                        .relative()
                        .flex_1()
                        .min_w_0()
                        .h(px(tile))
                        .rounded(px(TILE_RADIUS))
                        .overflow_hidden()
                        .cursor_pointer()
                        .bg(theme::raised())
                        // At the tile's size, never the whole file: a GIF here is a few frames, not
                        // all of them at full size.
                        .children(picture.path.clone().map(|path| {
                            crate::gui::components::square(std::path::PathBuf::from(path), tile, TILE_RADIUS, crate::gui::anim::Play::Inline).size_full()
                        }))
                        .children((attachment.duration > 0).then(|| {
                            div()
                                .absolute()
                                .left(px(4.))
                                .bottom(px(4.))
                                .px(px(4.))
                                .rounded(px(3.))
                                .bg(theme::media_chip())
                                .type_micro()
                                .text_color(theme::on_media())
                                .child(duration(attachment.duration))
                        }))
                        // CONTRACT: the media viewer (design 03) has no entry point the pane can
                        // name, so a tile opens the file itself.
                        .on_click(move |_, _, cx| {
                            if let Some(path) = &on_disk {
                                cx.open_url(&format!("file://{path}"));
                            }
                        }),
                )
            }).collect();
            let mut grid = div().flex().flex_col().gap(px(GAP));
            let mut tiles = tiles.into_iter().peekable();
            while tiles.peek().is_some() {
                let row: Vec<_> = tiles.by_ref().take(3).map(IntoElement::into_any_element).collect();
                let short = 3 - row.len();
                grid = grid.child(div().flex().gap(px(GAP)).children(row).children((0..short).map(|_| div().flex_1())));
            }
            grid
        }
        Tab::Kind(SharedKind::Files | SharedKind::Music | SharedKind::Voice) => div().flex().flex_col().children(items.iter().enumerate().filter_map(|(ix, item)| {
            if let Some(attachment) = item.attachment.as_ref() {
                let on_disk = attachment.file.path.clone();
                let fallback_url = item.url.clone();
                let icon = match tab {
                    Tab::Kind(SharedKind::Files) => "icons/file.svg",
                    _ => row_of(conversation.network, tab).0,
                };
                Some(
                    two_line(("shared-file", ix), icon, attachment.name.clone(), Some((&item.sender, ink(&item.sender))), match attachment.file.bytes {
                        0 => String::new(),
                        bytes => crate::gui::conversation::media::size_label(bytes),
                    }, item.sent)
                        .on_click(move |_, _, cx| {
                            if let Some(path) = &on_disk {
                                cx.open_url(&format!("file://{path}"));
                            } else if fallback_url.starts_with("https://") || fallback_url.starts_with("http://") {
                                cx.open_url(&fallback_url);
                            }
                        }),
                )
            } else if item.url.starts_with("https://") || item.url.starts_with("http://") {
                let url = item.url.clone();
                let title = if item.title.is_empty() { link_words(&item.url).to_owned() } else { item.title.clone() };
                Some(
                    two_line(("shared-file-ext", ix), "icons/external-link.svg", title, Some((&item.sender, ink(&item.sender))), host(&item.url).to_owned(), item.sent)
                        .on_click(move |_, _, cx| cx.open_url(&url)),
                )
            } else {
                None
            }
        })),
        Tab::Kind(SharedKind::Links) => div().flex().flex_col().children(items.iter().enumerate().map(|(ix, item)| {
            let url = item.url.clone();
            let title = if item.title.is_empty() { link_words(&item.url).to_owned() } else { item.title.clone() };
            two_line(("shared-link", ix), "icons/link.svg", title, None, host(&item.url).to_owned(), item.sent)
                .on_click(move |_, _, cx| cx.open_url(&url))
        })),
        Tab::Pinned | Tab::Later => div().flex().flex_col().gap(px(8.)).children(page.pinned.iter().map(|message| {
            let author = message.sender.clone();
            div()
                .flex()
                .items_start()
                .gap(px(8.))
                .child(Avatar::named(&author.name, 20.).build())
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .child(div().type_small().font_weight(theme::SEMIBOLD).child(author.name))
                        .child(div().type_ui().line_clamp(2).child(message.text.clone()))
                        .children(message.pinned_by.as_ref().map(|who| {
                            let meta = match message.pinned_at {
                                Some(at) if at > 0 => format!("Pinned by {who} · {}", crate::gui::time::stamp(crate::view::now(), at)),
                                _ => format!("Pinned by {who}"),
                            };
                            div().type_micro().text_color(theme::text_faint()).child(meta)
                        })),
                )
        })),
    }
}

/// A thing that was shared: its icon, its name, who sent it in their own colour, and when.
fn two_line(id: impl Into<gpui::ElementId>, icon: &'static str, title: String, sender: Option<(&String, Rgba)>, said: String, sent: i64) -> gpui::Stateful<Div> {
    let sender = sender.filter(|(name, _)| !name.is_empty());
    let after = match (&sender, said.is_empty()) {
        (Some(_), false) => format!(", {said}"),
        _ => said,
    };
    let when = (sent > 0).then(|| crate::gui::time::stamp(crate::view::now(), sent));
    div()
        .id(id)
        .min_h(px(theme::ROW_TWO))
        .mx(px(-8.))
        .px(px(8.))
        .rounded(px(theme::R_CONTROL))
        .flex()
        .items_center()
        .gap(px(12.))
        .cursor_pointer()
        .hover(|row| row.bg(theme::hover()))
        .child(div().flex_none().child(glyph(icon, 20., theme::text_soft())))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .child(div().truncate().type_ui().child(title))
                .child(
                    div()
                        .flex()
                        .type_micro()
                        .text_color(theme::text_faint())
                        .children(sender.map(|(name, ink)| div().min_w_0().truncate().text_color(ink).child(name.clone())))
                        .child(div().flex_none().max_w_full().truncate().child(after)),
                ),
        )
        .children(when.map(|when| div().flex_none().type_micro().text_color(theme::text_faint()).child(when)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item() -> SharedItem {
        SharedItem { message_id: "m".into(), sent: 0, sender: "Ines".into(), attachment: None, url: "https://maps.example.org/ridge/".into(), title: String::new() }
    }

    #[test]
    fn a_list_from_the_cache_says_so_and_offers_the_search() {
        let media = Tab::Kind(SharedKind::Media);
        let empty = Page { read: true, ..Page::default() };
        assert_eq!(source(Network::Discord, media, &empty), Source { line: "None in the messages loaded here".into(), search: true, open_in: false });
        let cached = Page { items: vec![item(), item()], read: true, ..Page::default() };
        assert_eq!(source(Network::Discord, media, &cached).line, "From messages loaded here · 2");
        // No count on the tab: the cache counted nothing on the network.
        assert_eq!(tab_count(&cached), None);
        // Teams hands the rest off instead of searching.
        let teams = source(Network::Teams, media, &cached);
        assert!(!teams.search && teams.open_in);
    }

    #[test]
    fn a_complete_answer_counts_from_its_total_only() {
        let links = Tab::Kind(SharedKind::Links);
        let whole = Page { items: vec![item()], complete: true, total: Some(37), read: true, ..Page::default() };
        assert_eq!(source(Network::Telegram, links, &whole), Source { line: "All on Telegram · 37".into(), search: false, open_in: false });
        assert_eq!(tab_count(&whole), Some(37));
        let none = Page { complete: true, total: Some(0), read: true, ..Page::default() };
        assert_eq!(source(Network::Telegram, links, &none).line, "No links in this chat");
        assert_eq!(tabs(Network::Teams).len(), 5);
        assert!(tabs(Network::Teams).contains(&Tab::Pinned));
        assert_eq!(tabs(Network::Teams).last(), Some(&Tab::Later));
        assert_eq!(source(Network::Teams, Tab::Later, &none).line, "No saved messages");
        assert_eq!(tabs(Network::Messages).len(), 4);
        assert_eq!(tabs(Network::Messages).last(), Some(&Tab::Pinned));
        assert_eq!(source(Network::Messages, Tab::Pinned, &none).line, "No starred messages in this chat");
        assert_eq!(tabs(Network::Tiny).len(), 3);
        assert_eq!(tabs_for(Network::Tiny, true).last(), Some(&Tab::Pinned));
        assert!(tabs(Network::Slack).contains(&Tab::Pinned));
        assert_eq!(tabs(Network::Slack).last(), Some(&Tab::Later));
        let slack_links = Page { items: vec![item()], read: true, ..Page::default() };
        assert!(!source(Network::Slack, Tab::Kind(SharedKind::Links), &slack_links).search);
        assert!(source(Network::Slack, Tab::Kind(SharedKind::Files), &slack_links).search);
        assert!(!source(Network::Messages, Tab::Kind(SharedKind::Media), &slack_links).search);
    }

    #[test]
    fn signal_has_pinned_tab_and_no_shared_search() {
        assert_eq!(tabs(Network::Signal).len(), 4);
        assert_eq!(tabs(Network::Signal).last(), Some(&Tab::Pinned));
        let empty = Page { read: true, ..Page::default() };
        let cached = Page { items: vec![item(), item()], read: true, ..Page::default() };
        let media = source(Network::Signal, Tab::Kind(SharedKind::Media), &empty);
        assert!(!media.search && !media.open_in);
        assert_eq!(media.line, "Photos and files from Signal are not shown yet");
        let files = source(Network::Signal, Tab::Kind(SharedKind::Files), &empty);
        assert!(!files.search && !files.open_in);
        assert_eq!(files.line, "Photos and files from Signal are not shown yet");
        let links_empty = source(Network::Signal, Tab::Kind(SharedKind::Links), &empty);
        assert!(!links_empty.search && !links_empty.open_in);
        assert_eq!(links_empty.line, "From messages on this computer");
        let links_cached = source(Network::Signal, Tab::Kind(SharedKind::Links), &cached);
        assert!(!links_cached.search && !links_cached.open_in);
        assert_eq!(links_cached.line, "From messages on this computer · 2");
    }

    #[test]
    fn telegram_gives_its_whole_counted_list_at_open_and_every_tab_keeps_its_count() {
        assert!(whole_at_open(Network::Telegram) && !whole_at_open(Network::Discord) && !whole_at_open(Network::Teams));
        let mut shared = Shared::default();
        shared.told(Tab::Kind(SharedKind::Files), 3);
        shared.told(Tab::Kind(SharedKind::Files), 4);
        assert_eq!(shared.total_of(Tab::Kind(SharedKind::Files)), Some(4));
        assert_eq!(shared.total_of(Tab::Kind(SharedKind::Links)), None);
        shared.held.push((PHOTOS, Held { asked: 1, page: Page { complete: true, total: Some(9), read: true, ..Page::default() } }));
        assert_eq!(shared.total_of(PHOTOS), Some(9));
    }

    #[test]
    fn the_foot_says_what_the_lists_are_and_offers_the_search_once() {
        let cached = |items| Page { items, read: true, ..Page::default() };
        let whole = |items: Vec<SharedItem>| Page { complete: true, total: Some(items.len() as u32), items, read: true, ..Page::default() };
        let shared = |photos, files| Shared { held: vec![(PHOTOS, Held { asked: 1, page: photos }), (FILES, Held { asked: 2, page: files })], ..Shared::default() };
        assert_eq!(shared(cached(vec![item()]), cached(Vec::new())).partial(Network::Discord), vec![PHOTOS, FILES]);
        assert_eq!(shared(whole(vec![item()]), cached(Vec::new())).partial(Network::Discord), vec![FILES]);
        // Nothing to ask of Tiny: where the lists were read is said instead.
        let tiny = shared(cached(vec![item()]), cached(Vec::new()));
        assert!(tiny.partial(Network::Tiny).is_empty());
        assert_eq!(note(&tiny, Network::Tiny).as_deref(), Some("From messages loaded here"));
        assert_eq!(note(&shared(whole(Vec::new()), whole(Vec::new())), Network::Telegram).as_deref(), Some("No photos or files in this chat"));
        assert_eq!(note(&shared(whole(vec![item()]), whole(Vec::new())), Network::Telegram), None);
        // Until both answered nothing is claimed.
        assert_eq!(note(&shared(cached(vec![item()]), Page::default()), Network::Tiny), None);
    }

    #[test]
    fn links_and_lengths_read_as_a_person_says_them() {
        assert_eq!(link_words("https://example.org/wiki/Lepraria/"), "example.org/wiki/Lepraria");
        assert_eq!(host("https://maps.example.org/ridge"), "maps.example.org");
        assert_eq!(duration(74), "1:14");
    }
}
