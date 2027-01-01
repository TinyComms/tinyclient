//! The one picker: Emoji, GIFs and Stickers, each tab only where the account has it. The
//! composer opens it from its smile and GIF buttons; a reaction opens the Emoji tab alone. It is
//! built when it opens and dropped when it closes, with every picture it decoded.
//!
//! Nothing is asked before a tab opens: custom emoji, GIFs and stickers are each one `Catalog`
//! request when their tab is first shown, and a GIF search waits 300 ms and two letters, a new
//! one dropping the old. The grids are `uniform_list`s, so only the rows on screen are built and
//! only their pictures are decoded or fetched. Every cell is a still; the one GIF under the
//! pointer plays after it rests there, never under Reduce Motion, and only when its frames
//! decoded fit 8 MB.
//!
//! Keys: ↓ from the search goes into the grid; arrows move by cell (↑↓ to the nearest cell of
//! the next row, keeping the column); Page Up/Down and ⌘↑/⌘↓ go by section; Return chooses and
//! closes, ⇧Return chooses and keeps it open; F stars the chosen GIF or sticker (`kept`), or on
//! Discord writes the account's favourite list. A right-click there does the same.

pub mod emoji;
mod kept;
#[allow(dead_code)]
mod table;

// One decoder and one picture budget for the whole window, shared with the conversation.
pub(in crate::gui) use crate::gui::conversation::images;

use crate::frames;
use crate::gui::anim::{self, Play};
use crate::gui::components::{glyph, menu, menu_item, placed, segment, segmented, Layer, Place};
use crate::gui::input::{self, InputEvent, InputGrid, InputKey, TextInput};
use crate::gui::people::ask_later;
use crate::gui::phone::{self, tokens};
use crate::gui::theme::{self, Type};
use emoji::{Cell, Custom, Row, Sections, TONES};
use gpui::{
    canvas, div, list, prelude::*, px, uniform_list, AnyElement, App, Context, Entity, EventEmitter, FocusHandle, Focusable,
    ListAlignment, ListOffset, ListState, ObjectFit, ScrollStrategy, SharedString, Subscription, Task, UniformListScrollHandle, Window,
};
use kept::List as Kept;
use images::{Images, Loaded, Picture};
use protocol::{AccountKey, CatalogItem, CatalogKind, EmojiScope, ErrorCode, Key, MediaFile, Network, Pick, ReactionRules, Request, Response};
use std::collections::{HashMap, HashSet};

use std::time::Duration;

pub const WIDTH: f32 = 352.;
pub const HEIGHT: f32 = 400.;
pub const MIN_HEIGHT: f32 = 240.;
const TABS: f32 = 40.;
const SEARCH: f32 = 36.;
const STRIP: f32 = 32.;
const FOOTER: f32 = 36.;
const CELL: f32 = 36.;
const GLYPH: f32 = 22.;
const PAD: f32 = 10.;
const GIF_ROW: f32 = 96.;
const GIF_GAP: f32 = 4.;
const STICKER: f32 = 80.;
const STICKER_GAP: f32 = 3.;
/// A section label in the GIF and sticker grids.
const LABEL: f32 = 24.;
/// A GIF search waits for the keys to rest this long.
const QUIET: Duration = Duration::from_millis(220);

struct Grid {
    columns: usize,
    cell: f32,
    pad: f32,
}

impl Grid {
    fn new(width: f32, phone: bool) -> Self {
        let available = width - 2. * (PAD - 4.);
        let minimum = if phone { tokens::TOUCH } else { CELL };
        let columns = ((available / minimum).floor() as usize).max(1);
        let cell = (available / columns as f32).floor();
        let pad = ((width - columns as f32 * cell) / 2.).floor();
        Self { columns, cell, pad }
    }
}

fn sticker_columns(width: f32) -> usize {
    (((width - 2. * PAD + STICKER_GAP) / (STICKER + STICKER_GAP)).floor() as usize).max(1)
}

fn gif_query(text: &str) -> &str {
    if text.chars().nth(1).is_some() { text } else { "" }
}

fn band_height(desktop: f32) -> f32 {
    if phone::active() { tokens::TOUCH + desktop - STRIP } else { desktop }
}

/// One tab of the picker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Emoji,
    Gifs,
    Stickers,
}

impl Tab {
    pub fn label(self) -> &'static str {
        match self {
            Tab::Emoji => "Emoji",
            Tab::Gifs => "GIFs",
            Tab::Stickers => "Stickers",
        }
    }

    fn kind(self) -> CatalogKind {
        match self {
            Tab::Emoji => CatalogKind::Emoji,
            Tab::Gifs => CatalogKind::Gifs,
            Tab::Stickers => CatalogKind::Stickers,
        }
    }
}

pub enum PickerEvent {
    /// A Unicode emoji, or under reactions a custom one's `:name:`.
    Picked(String),
    /// A custom emoji, for the composer to put in the field as a token.
    Custom { name: String, id: String, animated: bool },
    /// A GIF or a sticker: sent at once.
    Send(Pick),
    /// One of the above chosen with Shift-Return: the picker stays open.
    Kept(Box<PickerEvent>),
    /// Open an external HTTPS link (e.g. Slack custom emoji management).
    OpenUrl(String),
    /// The custom emoji were refetched from the network: a list the host kept (`:` autocomplete)
    /// is stale, and the picker stays open.
    Refreshed,
    Closed,
}

impl EventEmitter<PickerEvent> for Picker {}

/// What the picker is opened for.
pub struct Setup {
    pub account: Option<AccountKey>,
    pub network: Option<Network>,
    /// The Space custom emoji are narrowed to, when the account may send only its own.
    pub space: Option<Key>,
    pub tabs: Vec<Tab>,
    pub open: Tab,
    /// Ask the account's custom emoji.
    pub custom: bool,
    /// Custom emoji already known with their files: a reaction's conversation has shown them.
    pub known: Vec<(String, MediaFile)>,
    pub reacting: bool,
    /// For a reaction: what the conversation takes, when chatd said. Only that is offered.
    pub rules: Option<ReactionRules>,
    /// Account supports saving and removing GIFs on the network (`Request::SaveGif`).
    pub save_gif: bool,
}

/// A GIF or sticker grid row: items by index, with their drawn widths.
#[derive(Debug, Clone, PartialEq)]
struct Line {
    label: Option<String>,
    items: Vec<(usize, f32)>,
}

struct Catalog {
    items: Vec<CatalogItem>,
    cursor: Option<String>,
    query: String,
    asking: bool,
    revision: u64,
    failed: Option<String>,
    task: Option<Task<()>>,
}

impl Catalog {
    fn new() -> Catalog {
        Catalog { items: Vec::new(), cursor: None, query: String::new(), asking: false, revision: 0, failed: None, task: None }
    }

    /// Stop offering old results to click or Return as soon as the search changes.
    fn change_query(&mut self, query: &str) -> bool {
        if self.query == query {
            return false;
        }
        self.task = None;
        self.revision += 1;
        self.query = query.to_owned();
        self.items.clear();
        self.cursor = None;
        self.failed = None;
        self.asking = true;
        true
    }

    fn begin(&mut self) -> u64 {
        self.revision += 1;
        self.asking = true;
        self.failed = None;
        self.revision
    }

    fn finish(&mut self, revision: u64) -> bool {
        if self.revision != revision {
            return false;
        }
        self.asking = false;
        true
    }

    fn next_page(&self) -> Option<String> {
        if self.asking || self.failed.is_some() { None } else { self.cursor.clone() }
    }
}

/// One page of the Emoji catalog into the customs shown: the first page replaces what was
/// there, later pages append past anything already shown. Catalogs page a few hundred at a
/// time and search reads everything loaded, so the remaining pages are asked for at once.
fn emoji_page(customs: &mut Vec<Custom>, page: Vec<Custom>, more: bool) {
    if !more {
        *customs = page;
        return;
    }
    for custom in page {
        if !customs.iter().any(|held| held.id == custom.id && held.name == custom.name) {
            customs.push(custom);
        }
    }
}

pub struct Picker {
    setup: Setup,
    tab: Tab,
    input: Entity<TextInput>,
    height: f32,
    /// [`WIDTH`] in a popover; a phone's sheet makes it the window's width.
    width: f32,
    customs: Vec<Custom>,
    recent: Vec<String>,
    rows: Vec<Row>,
    sections: Sections,
    section: Option<usize>,
    tone: usize,
    choosing_tone: bool,
    hovered: Option<Cell>,
    /// The keyboard's cell, by (row, column).
    selected: Option<(usize, usize)>,
    custom_asked: bool,
    /// A refresh (the footer's button) is paging the catalog in again.
    custom_refreshing: bool,
    gifs: Catalog,
    stickers: Catalog,
    lines: Vec<Line>,
    /// The sticker pack the strip picked.
    pack: Option<String>,
    hovered_item: Option<usize>,
    /// Starred GIFs and stickers, and the stickers sent last, by id, newest first.
    favorites: Vec<String>,
    recent_stickers: Vec<String>,
    /// The GIF and sticker grid: rows of one height under labels of another.
    items_list: ListState,
    images: Images,
    /// Files asked for once, so a still that has not landed is not asked again each frame.
    fetched: HashSet<String>,
    scroll: UniformListScrollHandle,
    /// A right-click on Discord: favourite or unfavourite this emoji or sticker.
    menu: Option<FavMenu>,
    _listening: Vec<Subscription>,
}

#[derive(Clone)]
struct FavMenu {
    at: gpui::Point<gpui::Pixels>,
    kind: CatalogKind,
    id: String,
    on: bool,
}

impl Picker {
    /// The reaction picker: Emoji only, with the conversation's own custom emoji, and with
    /// rules only what they allow, the account's custom emoji among it where they may be used.
    pub fn new(
        known: Vec<(String, MediaFile)>,
        rules: Option<ReactionRules>,
        account: Option<AccountKey>,
        space: Option<Key>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Picker {
        let setup = Setup {
            network: account.as_ref().map(|account| account.network),
            account,
            space: None,
            tabs: vec![Tab::Emoji],
            open: Tab::Emoji,
            custom: false,
            known,
            reacting: true,
            rules: None,
            save_gif: false,
        };
        let mut picker = Picker::open(setup, window, cx);
        picker.set_rules(rules, space, cx);
        picker
    }

    /// What the conversation takes arrived, or changed. `space` is where its custom emoji are
    /// from, for a scope of one Space.
    pub fn set_rules(&mut self, rules: Option<ReactionRules>, space: Option<Key>, cx: &mut Context<Self>) {
        let Some(rules) = rules else {
            return;
        };
        // Emoji seen on messages may be another Space's; with a narrower scope than everything
        // the account's own catalog says which may be used.
        if rules.custom != EmojiScope::All {
            self.customs.retain(|custom| !custom.id.is_empty());
        }
        if !emoji::tones_allowed(&rules) {
            self.tone = 0;
            self.choosing_tone = false;
        }
        self.setup.custom = rules.custom != EmojiScope::None && self.setup.account.is_some();
        self.setup.space = if rules.custom == EmojiScope::Space { space } else { None };
        self.setup.rules = Some(rules);
        if self.setup.custom && !self.custom_asked {
            self.custom_asked = true;
            self.ask(Tab::Emoji, String::new(), None, false, cx);
        }
        self.requery(cx);
    }

    fn tones(&self) -> bool {
        self.setup.rules.as_ref().is_none_or(emoji::tones_allowed)
    }

    pub fn open(setup: Setup, window: &mut Window, cx: &mut Context<Self>) -> Picker {
        let input = cx.new(|cx| TextInput::new("", cx));
        let changed = cx.subscribe(&input, |this: &mut Picker, _, event: &InputEvent, cx| match event {
            InputEvent::Changed => {
                this.section = None;
                this.requery(cx);
                if this.tab == Tab::Emoji {
                    this.scroll.scroll_to_item(0, ScrollStrategy::Top);
                } else if !this.lines.is_empty() {
                    this.items_list.scroll_to(ListOffset { item_ix: 0, offset_in_item: px(0.) });
                }
            }
            InputEvent::Submit => this.choose(false, cx),
        });
        let keys = cx.subscribe(&input, |this: &mut Picker, _, key: &InputKey, cx| match key {
            InputKey::Escape => cx.emit(PickerEvent::Closed),
            InputKey::Down => this.step(1, cx),
            InputKey::Up => this.step(-1, cx),
        });
        let grid = cx.subscribe(&input, |this: &mut Picker, _, key: &InputGrid, cx| match key {
            InputGrid::Left => this.across(-1, cx),
            InputGrid::Right => this.across(1, cx),
            InputGrid::SectionUp => this.section_step(false, cx),
            InputGrid::SectionDown => this.section_step(true, cx),
            InputGrid::Keep => this.choose(true, cx),
        });
        input.update(cx, |input, _| input.set_grid(true));
        // What it decoded goes with it.
        let released = cx.on_release_in(window, |this: &mut Picker, window, cx| {
            this.images.clear(window, cx);
        });
        // A phone's keyboard would come up over the picker's sheet: there the search takes the keys
        // when it is tapped, and the sheet stands on the keyboard.
        if crate::gui::phone::active() {
            window.blur(cx);
        } else {
            window.focus(&input.focus_handle(cx), cx);
        }
        let customs = setup
            .known
            .iter()
            .map(|(name, file)| Custom { name: name.clone(), id: String::new(), file: Some(file.clone()), pack: "This conversation".into(), animated: false })
            .collect();
        let tab = if setup.tabs.contains(&setup.open) { setup.open } else { Tab::Emoji };
        let (favorites, recent_stickers) = match &setup.account {
            Some(account) => (kept::list(account, Kept::Favorites), kept::list(account, Kept::RecentStickers)),
            None => (Vec::new(), Vec::new()),
        };
        let mut picker = Picker {
            setup,
            tab,
            input,
            height: HEIGHT,
            width: WIDTH,
            customs,
            recent: emoji::recent(),
            rows: Vec::new(),
            sections: Vec::new(),
            section: None,
            tone: emoji::tone(),
            choosing_tone: false,
            hovered: None,
            selected: None,
            custom_asked: false,
            custom_refreshing: false,
            gifs: Catalog::new(),
            stickers: Catalog::new(),
            lines: Vec::new(),
            pack: None,
            hovered_item: None,
            favorites,
            recent_stickers,
            items_list: ListState::new(0, ListAlignment::Top, px(GIF_ROW)),
            // Many cells show at once: each moving one holds little.
            images: Images::with_limits(frames::SMALL),
            fetched: HashSet::new(),
            scroll: UniformListScrollHandle::new(),
            menu: None,
            _listening: vec![changed, keys, grid, released],
        };
        picker.switch(tab, cx);
        picker
    }

    /// `--composer picker-search` and `picker-tone`: a query typed, or the swatches open.
    #[cfg(feature = "gui-shot")]
    pub fn stage(&mut self, search: bool, tone: bool, cx: &mut Context<Self>) {
        if search {
            self.input.update(cx, |input, cx| input.insert("heart", cx));
        }
        self.choosing_tone = tone;
        cx.notify();
    }

    pub fn tab(&self) -> Tab {
        self.tab
    }

    /// The height the window leaves it, from its placement.
    pub fn set_height(&mut self, height: f32, cx: &mut Context<Self>) {
        let height = height.clamp(MIN_HEIGHT.min(HEIGHT), HEIGHT);
        if (self.height - height).abs() > 0.5 {
            self.height = height;
            cx.notify();
        }
    }

    /// A narrow popover or phone sheet must fit the width its host actually gave it.
    pub fn set_width(&mut self, width: f32, cx: &mut Context<Self>) {
        let width = width.max(200.);
        if (self.width - width).abs() > 0.5 {
            self.width = width;
            self.requery(cx);
            cx.notify();
        }
    }

    fn grid(&self) -> Grid {
        Grid::new(self.grid_width(), phone::active())
    }

    fn grid_width(&self) -> f32 {
        self.width - crate::gui::components::scroll::gutter()
    }

    /// Shows another tab; its catalog is asked the first time it opens.
    pub fn switch(&mut self, tab: Tab, cx: &mut Context<Self>) {
        if !self.setup.tabs.contains(&tab) {
            return;
        }
        self.tab = tab;
        self.menu = None;
        self.pack = None;
        self.section = None;
        self.choosing_tone = false;
        self.select(None, cx);
        self.hovered = None;
        self.hovered_item = None;
        self.lines.clear();
        self.items_list.reset(0);
        let placeholder = match (tab, self.setup.network) {
            (Tab::Emoji, _) => "Search emoji".to_owned(),
            (Tab::Gifs, Some(network)) => format!("Search GIFs on {}", network.label()),
            (Tab::Gifs, None) => "Search GIFs".to_owned(),
            (Tab::Stickers, _) => "Search stickers".to_owned(),
        };
        self.input.update(cx, |input, cx| {
            input.set_placeholder(placeholder);
            input.set_text("", cx);
        });
        match tab {
            Tab::Emoji if self.setup.custom && !self.custom_asked => {
                self.custom_asked = true;
                self.ask(Tab::Emoji, String::new(), None, false, cx);
            }
            Tab::Gifs if self.gifs.query.is_empty() && self.gifs.items.is_empty() && !self.gifs.asking => self.ask(Tab::Gifs, String::new(), None, false, cx),
            Tab::Stickers if self.stickers.items.is_empty() && !self.stickers.asking => self.ask(Tab::Stickers, String::new(), None, false, cx),
            _ => {}
        }
        self.requery(cx);
        self.scroll.scroll_to_item(0, ScrollStrategy::Top);
    }

    fn cycle(&mut self, cx: &mut Context<Self>) {
        let at = self.setup.tabs.iter().position(|tab| *tab == self.tab).unwrap_or(0);
        let next = self.setup.tabs[(at + 1) % self.setup.tabs.len()];
        self.switch(next, cx);
        cx.notify();
    }

    fn query(&self, cx: &App) -> String {
        self.input.read(cx).text().trim().to_owned()
    }

    /// Rebuilds the grid for what is typed. GIFs are asked of the network once the keys rest.
    fn requery(&mut self, cx: &mut Context<Self>) {
        let query = self.query(cx);
        self.select(None, cx);
        self.hovered_item = None;
        match self.tab {
            Tab::Emoji => {
                let columns = self.grid().columns;
                (self.rows, self.sections) = match (&self.setup.rules, query.is_empty()) {
                    (None, true) => emoji::browse(columns, &self.recent, &self.customs),
                    (None, false) => (emoji::search_rows(columns, &query, &self.recent, &self.customs), Vec::new()),
                    (Some(rules), true) => emoji::browse_for(columns, rules, &self.recent, &self.customs, self.tone),
                    (Some(rules), false) => (emoji::search_for(columns, rules, &query, &self.recent, &self.customs, self.tone), Vec::new()),
                };
            }
            Tab::Gifs => {
                let wanted = gif_query(&query);
                if self.gifs.change_query(wanted) {
                    if wanted.is_empty() {
                        self.ask(Tab::Gifs, String::new(), None, false, cx);
                    } else {
                        let wanted = wanted.to_owned();
                        let revision = self.gifs.revision;
                        self.gifs.task = Some(cx.spawn(async move |this, cx| {
                            cx.background_executor().timer(QUIET).await;
                            let _ = this.update(cx, |this, cx| {
                                if this.gifs.revision == revision {
                                    this.ask(Tab::Gifs, wanted, None, false, cx);
                                }
                            });
                        }));
                    }
                }
                let sectioned = wanted.is_empty() || self.gifs.items.iter().any(|item| !item.pack.is_empty());
                self.set_lines(gif_lines(&self.gifs.items, self.grid_width() - 2. * PAD, sectioned, &self.favorites));
            }
            Tab::Stickers => {
                let lines = sticker_lines(sticker_columns(self.grid_width()), &self.stickers.items, &query, self.pack.as_deref(), &self.favorites, &self.recent_stickers);
                self.set_lines(lines);
            }
        }
        cx.notify();
    }

    /// The grid's rows: a page added keeps the scroll, a new answer starts at the top.
    fn set_lines(&mut self, lines: Vec<Line>) {
        if lines == self.lines {
            return;
        }
        let same = self.lines.iter().zip(&lines).take_while(|(was, now)| was == now).count();
        let old = self.lines.len();
        self.lines = lines;
        match same {
            0 => self.items_list.reset(self.lines.len()),
            same => self.items_list.splice(same..old, self.lines.len() - same),
        }
    }

/// Refresh only asks the adapter to refetch on the first page; later pages paginate that snapshot.
fn catalog_request_refresh(refresh: bool, cursor: Option<&str>) -> bool {
    refresh && cursor.is_none()
}

/// One `Catalog` request. A GIF answer for a query no longer typed is dropped. `refresh`
    /// asks the network again on the first page (`cursor.is_none()`); later pages paginate the
    /// refreshed snapshot without re-invalidating the adapter's source cache.
    fn ask(&mut self, tab: Tab, query: String, cursor: Option<String>, refresh: bool, cx: &mut Context<Self>) {
        let Some(account) = self.setup.account.clone() else {
            return;
        };
        let space = if tab == Tab::Emoji { self.setup.space.clone() } else { None };
        let request = Request::Catalog {
            account,
            kind: tab.kind(),
            space,
            query: query.clone(),
            cursor: cursor.clone(),
            refresh: Self::catalog_request_refresh(refresh, cursor.as_deref()),
        };
        let revision = if tab == Tab::Emoji { 0 } else { self.catalog(tab).begin() };
        let this = cx.weak_entity();
        ask_later(cx, request, move |answer, cx| {
            let _ = this.update(cx, |this, cx| this.answered(tab, revision, cursor.is_some(), refresh, answer, cx));
        });
    }

    fn catalog(&mut self, tab: Tab) -> &mut Catalog {
        match tab {
            Tab::Stickers => &mut self.stickers,
            _ => &mut self.gifs,
        }
    }

    fn answered(&mut self, tab: Tab, revision: u64, more: bool, refresh: bool, answer: std::io::Result<Response>, cx: &mut Context<Self>) {
        if tab == Tab::Emoji {
            if let Ok(Response::Catalog { items, cursor }) = answer {
                let page = items.into_iter().map(|item| {
                    // A Unicode favourite has no file. Wrapping it as `:glyph:` would draw a blank tile.
                    let glyph = item.file.is_none() && !item.name.starts_with(':') && !item.id.starts_with("emoji:");
                    Custom {
                        name: if glyph || item.name.starts_with(':') { item.name } else { format!(":{}:", item.name) },
                        id: if glyph { String::new() } else { item.id },
                        file: item.file,
                        pack: item.pack,
                        animated: item.animated,
                    }
                });
                emoji_page(&mut self.customs, page.collect(), more);
                // The virtual list requests just the pictures it needs as rows become visible.
                if self.tab == Tab::Emoji {
                    self.requery(cx);
                }
                if let Some(cursor) = cursor {
                    self.ask(Tab::Emoji, String::new(), Some(cursor), refresh, cx);
                } else if refresh {
                    // The refetch landed whole: lists a host kept from the old catalog are stale.
                    self.custom_refreshing = false;
                    cx.emit(PickerEvent::Refreshed);
                }
            } else if refresh {
                self.custom_refreshing = false;
            }
            return;
        }
        let discord_stickers = tab == Tab::Stickers && self.setup.network == Some(Network::Discord);
        let discord_gifs = tab == Tab::Gifs && self.setup.network == Some(Network::Discord);
        let account = self.setup.account.clone();
        let catalog = self.catalog(tab);
        if !catalog.finish(revision) {
            return;
        }
        let mut account_favorites = None;
        match answer {
            Ok(Response::Catalog { items, cursor }) => {
                if !more {
                    catalog.items.clear();
                }
                catalog.items.extend(items);
                catalog.cursor = cursor;
                catalog.failed = None;
                if discord_stickers {
                    account_favorites = Some(
                        catalog.items.iter().filter(|item| item.pack == "Favorites").map(|item| item.id.clone()).collect(),
                    );
                }
                if discord_gifs {
                    let on_account: Vec<String> = catalog.items.iter().filter(|item| item.pack == "Favorites").map(|item| item.id.clone()).collect();
                    account_favorites = Some(on_account);
                }
            }
            Ok(Response::Error { code: ErrorCode::Offline, .. }) => catalog.failed = Some("offline".into()),
            Ok(Response::Error { detail, .. }) => catalog.failed = Some(detail),
            Ok(_) => catalog.failed = Some(String::new()),
            Err(_) => catalog.failed = Some("tinyclient's background process is not answering.".into()),
        }
        if let Some(favorites) = account_favorites {
            if discord_gifs {
                // Sticker ids stay. Page addresses move to the account once, then leave this list.
                let already = favorites;
                self.favorites.retain(|id| !(id.starts_with("http://") || id.starts_with("https://")));
                if let Some(account) = account {
                    for id in kept::take_gif_stars(&account) {
                        if !already.iter().any(|held| held == &id) {
                            self.favourite(CatalogKind::Gifs, &id, true, cx);
                        }
                    }
                }
            } else {
                self.favorites = favorites;
            }
        }
        if self.tab == tab {
            self.requery(cx);
        }
    }

    /// A file the picker asked for landed.
    pub fn media_landed(&mut self, file: &MediaFile, cx: &mut Context<Self>) {
        if file.path.is_some() {
            // A later query may list the same id without its local path.
            self.fetched.remove(&file.id);
        }
        let mut hit = false;
        let mut set = |held: &mut Option<MediaFile>| {
            if let Some(held) = held.as_mut().filter(|held| held.id == file.id) {
                held.path = file.path.clone();
                hit = true;
            }
        };
        for item in self.gifs.items.iter_mut().chain(self.stickers.items.iter_mut()) {
            set(&mut item.file);
        }
        for custom in &mut self.customs {
            set(&mut custom.file);
        }
        if hit {
            cx.notify();
        }
    }

    fn fetch(&mut self, ids: Vec<String>, edge: u32, cx: &mut Context<Self>) {
        let Some(account) = self.setup.account.clone() else {
            return;
        };
        let ids: Vec<String> = ids.into_iter().filter(|id| self.fetched.insert(id.clone())).collect();
        if ids.is_empty() {
            return;
        }
        let request = Request::Fetch { account, ids, size: Some(edge), retry: false, span: None };
        let this = cx.weak_entity();
        ask_later(cx, request, move |answer, cx| {
            if let Ok(Response::Media { files }) = answer {
                let _ = this.update(cx, |this, cx| {
                    for file in files.iter().filter(|file| file.path.is_some()) {
                        this.media_landed(file, cx);
                    }
                });
            }
        });
    }

    fn decoded(&mut self, loaded: Loaded, cx: &mut Context<Self>) {
        if self.images.store(loaded) {
            cx.notify();
        }
        self.images.pump(cx, Self::decoded);
    }

    // Choosing.

    /// Sends what a choice made; Shift-Return keeps the picker open, except for a reaction.
    fn chosen(&mut self, event: PickerEvent, keep: bool, cx: &mut Context<Self>) {
        match keep && !self.setup.reacting {
            true => cx.emit(PickerEvent::Kept(Box::new(event))),
            false => cx.emit(event),
        }
    }

    fn emit_cell(&mut self, cell: &Cell, keep: bool, cx: &mut Context<Self>) {
        let text = emoji::text_of(cell, self.tone, &self.customs);
        if text.is_empty() {
            return;
        }
        let custom = match cell {
            Cell::Custom(ix) => self.customs.get(*ix as usize).cloned(),
            _ => None,
        };
        if !self.setup.reacting {
            emoji::used(&text);
        }
        let event = match custom {
            Some(custom) if !self.setup.reacting && !custom.id.is_empty() => PickerEvent::Custom { name: custom.name, id: custom.id, animated: custom.animated },
            // One from the catalog is not on the message yet: its id says which it is.
            Some(custom) if self.setup.reacting => PickerEvent::Picked(emoji::reaction_text(&custom)),
            _ => PickerEvent::Picked(text),
        };
        self.chosen(event, keep, cx);
    }

    fn emit_item(&mut self, ix: usize, keep: bool, cx: &mut Context<Self>) {
        let (tab, items) = match self.tab {
            Tab::Gifs => (Tab::Gifs, &self.gifs.items),
            Tab::Stickers => (Tab::Stickers, &self.stickers.items),
            Tab::Emoji => return,
        };
        let Some(item) = items.get(ix) else {
            return;
        };
        if item.locked {
            return;
        }
        let id = item.id.clone();
        if tab == Tab::Gifs {
            if let Some(term) = id.strip_prefix("cat:") {
                let term = term.to_owned();
                self.input.update(cx, |input, cx| input.set_text(&term, cx));
                self.requery(cx);
                return;
            }
        }
        if let (Tab::Stickers, Some(account)) = (tab, &self.setup.account) {
            kept::sent_sticker(account, &id);
            self.recent_stickers = kept::list(account, Kept::RecentStickers);
        }
        self.chosen(PickerEvent::Send(Pick { kind: tab.kind(), id }), keep, cx);
    }

    /// Return: the keyboard's cell, else the first. Shift-Return keeps the picker open.
    fn choose(&mut self, keep: bool, cx: &mut Context<Self>) {
        if self.tab == Tab::Gifs && self.selected.is_none() && self.query(cx).chars().count() == 1 {
            // The browse page is still showing, not a result for the text being entered.
            return;
        }
        let (row, column) = self.selected.unwrap_or((0, 0));
        match self.tab {
            Tab::Emoji => {
                let cell = self.rows.iter().skip(row).find_map(|found| match found {
                    Row::Cells(cells) => cells.get(column).or(cells.first()).cloned(),
                    Row::Label(_) => None,
                });
                if let Some(cell) = cell {
                    self.emit_cell(&cell, keep, cx);
                }
            }
            Tab::Gifs | Tab::Stickers => {
                if let Some(ix) = self.item_at(row, column) {
                    self.emit_item(ix, keep, cx);
                }
            }
        }
    }

    /// The GIF or sticker at a place in the grid, or the first of the rows after it.
    fn item_at(&self, row: usize, column: usize) -> Option<usize> {
        self.lines.iter().skip(row).find_map(|line| line.items.get(column).or(line.items.first()).map(|(ix, _)| *ix))
    }

    /// The keyboard's cell, and whether the field gives the sideways arrows to the grid.
    fn select(&mut self, selected: Option<(usize, usize)>, cx: &mut Context<Self>) {
        self.selected = selected;
        self.input.update(cx, |input, _| input.set_in_grid(selected.is_some()));
        if let Some((row, _)) = selected {
            match self.tab {
                Tab::Emoji => self.scroll.scroll_to_item(row, ScrollStrategy::Nearest),
                _ => self.items_list.scroll_to_reveal_item(row),
            }
        }
        self.hovered = None;
        cx.notify();
    }

    /// The rows that hold cells, by index.
    fn grid_rows(&self) -> Vec<usize> {
        match self.tab {
            Tab::Emoji => self.rows.iter().enumerate().filter(|(_, row)| matches!(row, Row::Cells(_))).map(|(ix, _)| ix).collect(),
            _ => self.lines.iter().enumerate().filter(|(_, line)| !line.items.is_empty()).map(|(ix, _)| ix).collect(),
        }
    }

    /// Each cell's width in a row, and the gap between them.
    fn widths(&self, row: usize) -> (Vec<f32>, f32) {
        match self.tab {
            Tab::Emoji => match self.rows.get(row) {
                Some(Row::Cells(cells)) => (vec![self.grid().cell; cells.len()], 0.),
                _ => (Vec::new(), 0.),
            },
            tab => {
                let widths = self.lines.get(row).map(|line| line.items.iter().map(|(_, width)| *width).collect()).unwrap_or_default();
                (widths, if tab == Tab::Gifs { GIF_GAP } else { STICKER_GAP })
            }
        }
    }

    /// Down from the search field moves into the grid, a row at a time, to the cell nearest the
    /// one left; Up off the first row returns to the field.
    fn step(&mut self, by: i32, cx: &mut Context<Self>) {
        let rows = self.grid_rows();
        let at = self.selected.and_then(|(row, _)| rows.iter().position(|ix| *ix == row));
        let next = match (at, by > 0) {
            (None, true) => rows.first().copied(),
            (None, false) => None,
            (Some(at), true) => rows.get(at + 1).or(rows.get(at)).copied(),
            (Some(0), false) => None,
            (Some(at), false) => rows.get(at - 1).copied(),
        };
        let column = match (self.selected, next) {
            (Some((row, column)), Some(to)) => {
                let ((from, gap), (to, _)) = (self.widths(row), self.widths(to));
                nearest(&from, column, &to, gap)
            }
            _ => 0,
        };
        self.select(next.map(|row| (row, column)), cx);
    }

    /// Left and Right: the cell beside, on to the next row's first or the last row's last.
    fn across(&mut self, by: i32, cx: &mut Context<Self>) {
        let Some((row, column)) = self.selected else {
            return;
        };
        let rows = self.grid_rows();
        let counts: Vec<usize> = rows.iter().map(|row| self.widths(*row).0.len()).collect();
        if let Some(next) = across(&rows, &counts, (row, column), by > 0) {
            self.select(Some(next), cx);
        }
    }

    /// Where each section's label row is.
    fn section_starts(&self) -> Vec<usize> {
        match self.tab {
            Tab::Emoji => self.sections.iter().map(|(_, row)| *row).collect(),
            _ => self.lines.iter().enumerate().filter(|(_, line)| line.label.is_some()).map(|(ix, _)| ix).collect(),
        }
    }

    /// Page Up/Down, ⌘↑/⌘↓: the first cell of the previous or next section.
    fn section_step(&mut self, down: bool, cx: &mut Context<Self>) {
        let (starts, rows) = (self.section_starts(), self.grid_rows());
        let Some((target, first)) = section_target(&starts, &rows, self.selected.map(|(row, _)| row), down) else {
            return;
        };
        self.select(Some((first, 0)), cx);
        // The label comes into view with its first row.
        match self.tab {
            Tab::Emoji => {
                self.scroll.scroll_to_item(target, ScrollStrategy::Top);
                self.section = self.sections.iter().position(|(_, row)| *row == target);
            }
            _ => self.items_list.scroll_to(ListOffset { item_ix: target, offset_in_item: px(0.) }),
        }
        cx.notify();
    }

    /// F, or the star on a cell: a GIF or sticker into Favorites or out of it. The keyboard's
    /// cell follows it to where it now sits. Discord writes the account's sticker list.
    fn star(&mut self, ix: usize, cx: &mut Context<Self>) {
        if self.setup.network == Some(Network::Discord) && self.tab == Tab::Stickers {
            let Some(id) = self.stickers.items.get(ix).map(|item| item.id.clone()) else {
                return;
            };
            let on = !self.favorites.contains(&id);
            self.favourite(CatalogKind::Stickers, &id, on, cx);
            return;
        }
        if self.setup.network == Some(Network::Discord) && self.tab == Tab::Gifs {
            let Some(item) = self.gifs.items.get(ix) else {
                return;
            };
            if item.id.starts_with("cat:") {
                return;
            }
            let on = item.pack != "Favorites";
            let id = item.id.clone();
            self.favourite(CatalogKind::Gifs, &id, on, cx);
            return;
        }
        let Some(account) = self.setup.account.clone() else {
            return;
        };
        if self.tab == Tab::Gifs && self.setup.save_gif {
            let Some(item) = self.gifs.items.get(ix).cloned() else {
                return;
            };
            let unsave = item.pack == "Saved";
            let id = item.id.clone();
            if unsave {
                self.gifs.items.retain(|one| one.id != id);
            }
            let request = Request::SaveGif { account, id, unsave };
            let this = cx.weak_entity();
            ask_later(cx, request, move |answer, cx| {
                if matches!(answer, Ok(Response::Ok)) {
                    let _ = this.update(cx, |this, cx| {
                        this.ask(Tab::Gifs, this.gifs.query.clone(), None, false, cx);
                    });
                }
            });
            self.requery(cx);
            return;
        }
        let items = if self.tab == Tab::Gifs { &self.gifs.items } else { &self.stickers.items };
        let Some(id) = items.get(ix).map(|item| item.id.clone()) else {
            return;
        };
        // Telegram's own favourites, as well as the local star. `unfave` is what the star shows now.
        if self.tab == Tab::Stickers && self.setup.network == Some(Network::Telegram) {
            let unfave = self.favorites.contains(&id);
            let request = Request::FaveSticker { account: account.clone(), id: id.clone(), unfave };
            ask_later(cx, request, |_, _| {});
        }
        kept::star(&account, &id);
        self.favorites = kept::list(&account, Kept::Favorites);
        let had = self.selected.is_some();
        self.requery(cx);
        if had {
            let found = self.lines.iter().enumerate().find_map(|(row, line)| line.items.iter().position(|(at, _)| *at == ix).map(|column| (row, column)));
            self.select(found, cx);
        }
    }

    /// The install key of the first sticker under this section label, when that pack is not installed.
    fn section_set(&self, ix: usize) -> Option<String> {
        if self.tab != Tab::Stickers {
            return None;
        }
        for line in self.lines.iter().skip(ix + 1) {
            if line.label.is_some() {
                break;
            }
            for (at, _) in &line.items {
                if let Some(item) = self.stickers.items.get(*at) {
                    if !item.locked && !item.set.is_empty() {
                        return Some(item.set.clone());
                    }
                }
            }
        }
        None
    }

    /// Adds the pack named by `set` and opens the Stickers tab again so the new page shows.
    fn add_pack(&mut self, set: String, cx: &mut Context<Self>) {
        let Some(account) = self.setup.account.clone() else {
            return;
        };
        // A locked pack has an empty set, and Add is not drawn for it. Refuse here too.
        if set.is_empty() || !self.stickers.items.iter().any(|item| !item.locked && item.set == set) {
            return;
        }
        let request = Request::StickerSet { account, set, install: Some(true), order: Vec::new() };
        let this = cx.weak_entity();
        ask_later(cx, request, move |answer, cx| {
            if matches!(answer, Ok(Response::Ok)) {
                let _ = this.update(cx, |this, cx| {
                    this.ask(Tab::Stickers, String::new(), None, false, cx);
                });
            }
        });
    }

    fn star_selected(&mut self, cx: &mut Context<Self>) {
        if self.tab == Tab::Emoji {
            if self.setup.network == Some(Network::Discord) {
                if let Some(cell) = self.selected_cell() {
                    if let Some((id, on)) = self.fav_target(&cell) {
                        self.favourite(CatalogKind::Emoji, &id, !on, cx);
                    }
                }
            }
            return;
        }
        if let Some(ix) = self.selected.and_then(|(row, column)| self.lines.get(row)?.items.get(column).map(|(ix, _)| *ix)) {
            self.star(ix, cx);
        }
    }

    /// Discord's account favourite: emoji, stickers, and GIFs.
    fn favourite(&mut self, kind: CatalogKind, id: &str, on: bool, cx: &mut Context<Self>) {
        let Some(account) = self.setup.account.clone() else {
            return;
        };
        let id = id.to_owned();
        let request = Request::Favourite { account, kind, id, on };
        let refresh = match kind {
            CatalogKind::Emoji => Tab::Emoji,
            CatalogKind::Stickers => Tab::Stickers,
            CatalogKind::Gifs => Tab::Gifs,
        };
        let this = cx.weak_entity();
        ask_later(cx, request, move |answer, cx| {
            if matches!(answer, Ok(Response::Ok)) {
                let _ = this.update(cx, |this, cx| match refresh {
                    Tab::Emoji => {
                        this.custom_asked = true;
                        this.ask(Tab::Emoji, String::new(), None, false, cx);
                    }
                    Tab::Stickers => this.ask(Tab::Stickers, String::new(), None, false, cx),
                    Tab::Gifs => this.ask(Tab::Gifs, this.gifs.query.clone(), None, false, cx),
                });
            }
        });
    }

    fn fav_target(&self, cell: &Cell) -> Option<(String, bool)> {
        match cell {
            Cell::Custom(ix) => {
                let custom = self.customs.get(*ix as usize)?;
                let id = if custom.id.is_empty() { custom.name.clone() } else { custom.id.clone() };
                if id.is_empty() {
                    return None;
                }
                let on = custom.pack == "Favorites" || self.emoji_favoured(&id, &custom.name);
                Some((id, on))
            }
            Cell::Glyph(glyph) => Some((glyph.clone(), self.emoji_favoured(glyph, glyph))),
            Cell::Unicode(_) => {
                let glyph = emoji::text_of(cell, self.tone, &self.customs);
                if glyph.is_empty() {
                    None
                } else {
                    Some((glyph.clone(), self.emoji_favoured(&glyph, &glyph)))
                }
            }
        }
    }

    fn emoji_favoured(&self, id: &str, name: &str) -> bool {
        self.customs.iter().any(|custom| {
            custom.pack == "Favorites"
                && (custom.id == id || custom.name == name || custom.name == id || (!id.is_empty() && custom.id == id))
        })
    }

    fn open_emoji_menu(&mut self, cell: &Cell, at: gpui::Point<gpui::Pixels>, cx: &mut Context<Self>) {
        if self.setup.network != Some(Network::Discord) {
            return;
        }
        let Some((id, on)) = self.fav_target(cell) else {
            return;
        };
        cx.stop_propagation();
        self.menu = Some(FavMenu { at, kind: CatalogKind::Emoji, id, on });
        cx.notify();
    }

    fn jump(&mut self, section: usize, cx: &mut Context<Self>) {
        if let Some((_, row)) = self.sections.get(section) {
            self.scroll.scroll_to_item(*row, ScrollStrategy::Top);
            self.section = Some(section);
            cx.notify();
        }
    }

    // A GIF plays as the autoplay setting says (`anim`); the hovered cell shows its star.

    fn hover_item(&mut self, ix: usize, on: bool, cx: &mut Context<Self>) {
        if on {
            self.hovered_item = Some(ix);
            cx.notify();
        } else if self.hovered_item == Some(ix) {
            self.hovered_item = None;
            cx.notify();
        }
    }

    // Drawing.

    fn tabs_band(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.setup.tabs.len() < 2 {
            return None;
        }
        let mut control = segmented().w_full().when(phone::active(), |tabs| tabs.h(px(tokens::TOUCH + 4.)));
        for (ix, tab) in self.setup.tabs.iter().enumerate() {
            let tab = *tab;
            control = control.child(
                segment(("picker-tab", ix), tab.label(), tab == self.tab)
                    .flex_1()
                    .min_w_0()
                    .px(px(2.))
                    .role(gpui::Role::Button)
                    .aria_label(tab.label())
                    .aria_selected(tab == self.tab)
                    .when(phone::active(), |button| button.h(px(tokens::TOUCH)))
                    .when(self.width < 240., |button| button.type_small())
                    .justify_center()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.switch(tab, cx);
                        cx.notify();
                    })),
            );
        }
        Some(div().flex_none().h(px(band_height(TABS))).px(px(PAD)).pt(px(4.)).child(control).into_any_element())
    }

    fn search_band(&self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let focused = self.input.focus_handle(cx).is_focused(window);
        let field = crate::gui::components::field_on(focused, theme::overlay())
            .w_full()
            .when(phone::active(), |field| field.h(px(tokens::TOUCH)))
            .child(glyph("icons/search.svg", 14., theme::text_faint()))
            .child(div().flex_1().min_w_0().child(self.input.clone()))
            .when(!self.input.read(cx).text().is_empty(), |field| {
                field.pr(px(2.)).child(
                    div().id("picker-clear-search").role(gpui::Role::Button).aria_label("Clear search")
                        .size(px(if phone::active() { tokens::TOUCH } else { 24. }))
                        .rounded(px(theme::R_CONTROL)).flex_none().flex().items_center().justify_center().cursor_pointer()
                        .hover(|style| style.bg(theme::hover()))
                        .child(glyph("icons/x.svg", 14., theme::text_soft()))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.input.update(cx, |input, cx| input.clear(cx));
                            window.focus(&this.input.focus_handle(cx), cx);
                        })),
                )
            });
        div().flex_none().h(px(band_height(SEARCH))).px(px(PAD)).pb(px(4.)).flex().items_end().child(field).into_any_element()
    }

    fn strip_band(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let button = |id: (&'static str, usize), selected: bool| {
            div()
                .id(id)
                .flex_none()
                .size(px(if phone::active() { tokens::TOUCH } else { 28. }))
                .role(gpui::Role::Button)
                .aria_selected(selected)
                .rounded(px(theme::R_CONTROL))
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .when(selected, |button| button.bg(theme::selected()))
                .hover(|style| style.bg(theme::hover()))
        };
        // A phone's sheet spreads the sections across the grid's width.
        let wide = self.width > WIDTH + 0.5;
        let strip = div()
            .id("picker-strip")
            .flex_none()
            .h(px(band_height(STRIP)))
            .px(px(PAD))
            .flex()
            .items_center()
            .gap(px(2.))
            .when(wide, |strip| strip.justify_between())
            .overflow_x_scroll();
        match self.tab {
            Tab::Emoji if self.query(cx).is_empty() => {
                let mut strip = strip;
                for (ix, (label, _)) in self.sections.iter().enumerate() {
                    // CONTRACT: the design's line glyphs for the groups (leaf, coffee, …) are not
                    // among slice A's assets; each group shows its first emoji, dimmed until chosen.
                    let mark = match label.as_str() {
                        "Frequently used" => glyph("icons/clock.svg", 16., theme::text_soft()).into_any_element(),
                        _ => {
                            let group = table::GROUPS.iter().position(|group| group == label);
                            let glyph = match group {
                                Some(group) => [ "😀", "🐻", "🍔", "🚗", "⚽", "💡", "❤️", "🏁"][group.min(7)],
                                None => "⭐",
                            };
                            let lit = self.section == Some(ix);
                            div().text_size(px(15.)).line_height(px(18.)).opacity(if lit { 1. } else { 0.55 }).child(glyph).into_any_element()
                        }
                    };
                    strip = strip.child(
                        button(("picker-section", ix), self.section == Some(ix))
                            .aria_label(label.clone())
                            .tooltip(crate::gui::components::tip(label.clone(), None))
                            .on_click(cx.listener(move |this, _, _, cx| this.jump(ix, cx)))
                            .child(mark),
                    );
                }
                Some(strip.into_any_element())
            }
            Tab::Stickers if !self.stickers.items.is_empty() => {
                // A pack shows its first sticker; until that lands, the sticker's emoji.
                let mut packs: Vec<(String, Option<String>, String)> = Vec::new();
                let mut want = Vec::new();
                let mut seen = HashSet::new();
                for item in &self.stickers.items {
                    if seen.insert(item.pack.as_str()) {
                        let path = item.file.as_ref().and_then(|file| file.path.clone());
                        if let (None, Some(file)) = (&path, &item.file) {
                            want.push(file.id.clone());
                        }
                        packs.push((item.pack.clone(), path, item.name.clone()));
                    }
                }
                self.fetch(want, (STICKER * 2.) as u32, cx);
                let mut strip = strip.child(
                    button(("picker-pack", 0), self.pack.is_none())
                        .aria_label("All stickers")
                        .tooltip(crate::gui::components::tip("All stickers", None))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.pack = None;
                            this.requery(cx);
                        }))
                        .child(glyph("icons/clock.svg", 16., theme::text_soft())),
                );
                for (ix, (name, path, sticker)) in packs.into_iter().enumerate() {
                    let picture = match path {
                        Some(path) => self.thumb(&path, 20., Some(&sticker), cx),
                        None => standin(&sticker, 20.),
                    };
                    let shown = self.pack.as_deref() == Some(name.as_str());
                    strip = strip.child(
                        button(("picker-pack", ix + 1), shown)
                            .aria_label(name.clone())
                            .tooltip(crate::gui::components::tip(name.clone(), None))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.pack = Some(name.clone());
                                this.requery(cx);
                            }))
                            .child(picture),
                    );
                }
                Some(strip.into_any_element())
            }
            _ => None,
        }
    }

    fn thumb(&mut self, path: &str, size: f32, glyph: Option<&str>, cx: &mut Context<Self>) -> AnyElement {
        let edge = (size * 2.).ceil() as u32;
        match self.images.get(path, edge, None, cx, Self::decoded) {
            Picture::Ready(image) => div().size(px(size)).child(anim::picture(image, ObjectFit::Contain, 4., Play::Inline)).into_any_element(),
            _ => standin(glyph.unwrap_or(""), size),
        }
    }

    fn footer_band(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let footer = div()
            .flex_none()
            .h(px(band_height(FOOTER)))
            .px(px(PAD))
            .border_t_1()
            .border_color(theme::hairline())
            .flex()
            .items_center()
            .gap(px(8.))
            .type_small()
            .text_color(theme::text_soft());
        if self.tab != Tab::Emoji && self.catalog(self.tab).failed.is_some() {
            let words = if self.lines.is_empty() { "Try loading again" } else { "Couldn't load more" };
            let retry = div().id("picker-retry").role(gpui::Role::Button).aria_label("Retry loading")
                .flex_none().h(px(if phone::active() { tokens::TOUCH } else { 28. })).px(px(8.))
                .flex().items_center().gap(px(4.)).rounded(px(theme::R_CONTROL))
                .cursor_pointer().text_color(theme::accent_text()).hover(|style| style.bg(theme::hover()))
                .child(glyph("icons/refresh-cw.svg", 13., theme::accent_text())).child("Retry")
                .on_click(cx.listener(|this, _, _, cx| {
                    let tab = this.tab;
                    let catalog = this.catalog(tab);
                    let (query, cursor) = (catalog.query.clone(), catalog.cursor.clone());
                    this.ask(tab, query, cursor, false, cx);
                    cx.notify();
                }));
            return footer.child(div().flex_1().min_w_0().truncate().child(words)).child(retry).into_any_element();
        }
        match self.tab {
            Tab::Emoji => {
                if self.choosing_tone {
                    let mut swatches = footer.gap(px(2.)).justify_between()
                        .when(self.width >= if phone::active() { 370. } else { 260. }, |row| {
                            row.child(div().flex_1().text_color(theme::text_soft()).child("Skin tone"))
                        });
                    for tone in 0..TONES.len() {
                        let hand = emoji::toned(&table::EMOJI[emoji::find("✋").unwrap_or(0)], tone);
                        swatches = swatches.child(
                            div()
                                .id(("tone", tone))
                                .role(gpui::Role::Button)
                                .aria_label(format!("Skin tone {} of {}", tone + 1, TONES.len()))
                                .size(px(if phone::active() { tokens::TOUCH } else { 24. }))
                                .rounded(px(theme::R_CONTROL))
                                .flex()
                                .items_center()
                                .justify_center()
                                .cursor_pointer()
                                .when(tone == self.tone, |swatch| swatch.bg(theme::selected()))
                                .hover(|style| style.bg(theme::hover()))
                                .text_size(px(16.))
                                .child(hand)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.tone = tone;
                                    this.choosing_tone = false;
                                    emoji::set_tone(tone);
                                    cx.notify();
                                })),
                        );
                    }
                    return swatches.into_any_element();
                }
                let shown = self.hovered.clone().or_else(|| self.selected_cell());
                let preview = shown.map(|cell| {
                    let text = emoji::text_of(&cell, self.tone, &self.customs);
                    let name = emoji::name_of(&cell, &self.customs);
                    let pack = match &cell {
                        Cell::Custom(ix) => self.customs.get(*ix as usize).map(|custom| custom.pack.clone()).unwrap_or_default(),
                        _ => String::new(),
                    };
                    let big = match &cell {
                        Cell::Custom(ix) => {
                            let path = self.customs.get(*ix as usize).and_then(|custom| custom.file.as_ref()?.path.clone());
                            match path.map(|path| self.images.get(&path, 48, None, cx, Self::decoded)) {
                                Some(Picture::Ready(image)) => div().size(px(GLYPH)).child(anim::picture(image, ObjectFit::Contain, 0., Play::Inline)).into_any_element(),
                                _ => standin("", GLYPH),
                            }
                        }
                        _ => div().text_size(px(GLYPH)).line_height(px(26.)).child(text).into_any_element(),
                    };
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .child(big)
                        .child(div().min_w_0().truncate().type_ui().text_color(theme::text()).child(name))
                        .when(!pack.is_empty() && self.width >= 320., |line| {
                            line.child(div().max_w(px(self.width * 0.28)).truncate().text_color(theme::text_soft()).child(pack))
                        })
                });
                let hand = emoji::toned(&table::EMOJI[emoji::find("✋").unwrap_or(0)], self.tone);
                let tone = div()
                    .id("tone-open")
                    .role(gpui::Role::Button)
                    .aria_label("Skin tone")
                    .flex_none()
                    .size(px(if phone::active() { tokens::TOUCH } else { 28. }))
                    .rounded(px(theme::R_CONTROL))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .hover(|style| style.bg(theme::hover()))
                    .text_size(px(18.))
                    .child(hand)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.choosing_tone = true;
                        cx.notify();
                    }));
                // A list of its own: say so where nothing is hovered.
                let only = self.setup.rules.as_ref().is_some_and(|rules| rules.set == protocol::ReactionSet::Only);
                let idle = || match only {
                    true => div().flex_1().min_w_0().truncate().text_color(theme::text_faint()).child("Only the reactions allowed here"),
                    false => div().flex_1(),
                };
                let tones = self.tones();
                // A workspace's emoji added elsewhere while this client was away land on the next
                // daily fetch; the button asks again now (and tells the composer its list is stale).
                let refresh_customs = self.setup.custom.then(|| {
                    let refreshing = self.custom_refreshing;
                    div()
                        .id("picker-refresh-emoji")
                        .role(gpui::Role::Button)
                        .aria_label("Refresh custom emoji")
                        .flex_none()
                        .h(px(24.))
                        .px(px(8.))
                        .rounded(px(theme::R_CONTROL))
                        .flex()
                        .items_center()
                        .gap(px(4.))
                        .cursor_pointer()
                        .type_small()
                        .text_color(theme::text_soft())
                        .hover(|style| style.bg(theme::hover()).text_color(theme::text()))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if !this.custom_refreshing {
                                this.custom_refreshing = true;
                                this.ask(Tab::Emoji, String::new(), None, true, cx);
                                cx.notify();
                            }
                        }))
                        .child(glyph("icons/refresh-cw.svg", 12., theme::text_soft()))
                        .child(if refreshing { "Refreshing…" } else { "Refresh" })
                });
                let add_emoji = (self.setup.network == Some(Network::Slack))
                    .then(|| self.setup.account.as_ref().map(|a| a.account.clone()))
                    .flatten()
                    .map(|team| {
                        let url = crate::gui::people::slack_workspace_url("", &team, "customize/emoji");
                        div()
                            .id("picker-add-emoji")
                            .flex_none()
                            .h(px(24.))
                            .px(px(8.))
                            .rounded(px(theme::R_CONTROL))
                            .flex()
                            .items_center()
                            .gap(px(4.))
                            .cursor_pointer()
                            .type_small()
                            .text_color(theme::text_soft())
                            .hover(|style| style.bg(theme::hover()).text_color(theme::text()))
                            .on_click(cx.listener(move |_, _, _, cx| {
                                cx.emit(PickerEvent::OpenUrl(url.clone()));
                            }))
                            .child(glyph("icons/plus.svg", 12., theme::text_soft()))
                            .child("Add emoji")
                    });
                footer
                    .child(preview.unwrap_or_else(idle))
                    .children(refresh_customs)
                    .children(add_emoji)
                    .when(tones, |footer| footer.child(tone))
                    .into_any_element()
            }
            Tab::Gifs => {
                let network = self.setup.network.map_or("the network", |network| network.label());
                let words = match self.gifs.asking {
                    true if !self.gifs.query.is_empty() => format!("Searching {network} for “{}”…", self.gifs.query),
                    _ if self.query(cx).chars().count() == 1 => "Type at least two characters to search".to_owned(),
                    _ if self.setup.network == Some(Network::Telegram) => "Searches go to @gif".to_owned(),
                    _ => match gif_provider(&self.gifs.items, self.setup.network) {
                        Some(provider) => format!("Searches go to {network} · via {provider}"),
                        None => format!("Searches go to {network}"),
                    },
                };
                footer.child(div().truncate().child(words)).into_any_element()
            }
            Tab::Stickers => {
                let item = self.hovered_item.or_else(|| self.selected.and_then(|(row, col)| self.item_at(row, col)))
                    .and_then(|ix| self.stickers.items.get(ix));
                let words = item.map(|item| format!("{} {}", item.name, item.pack))
                    .or_else(|| self.pack.clone()).unwrap_or_else(|| "All stickers".to_owned());
                footer.child(div().truncate().child(words)).into_any_element()
            }
        }
    }

    fn selected_cell(&self) -> Option<Cell> {
        let (row, column) = self.selected?;
        match self.rows.get(row)? {
            Row::Cells(cells) => cells.get(column).or(cells.first()).cloned(),
            Row::Label(_) => None,
        }
    }

    fn empty(&self, height: f32, cx: &App) -> Option<AnyElement> {
        let network = self.setup.network.map_or("the network", |network| network.label());
        let query = self.query(cx);
        let (icon, title, line) = match self.tab {
            Tab::Emoji if self.rows.is_empty() => ("icons/search.svg", format!("No emoji match “{query}”"), String::new()),
            Tab::Emoji => return None,
            tab => {
                let catalog = if tab == Tab::Gifs { &self.gifs } else { &self.stickers };
                if !self.lines.is_empty() {
                    return None;
                }
                match (&catalog.failed, catalog.asking) {
                    (Some(why), _) if why == "offline" => (
                        "icons/wifi-off.svg",
                        format!("{} need a connection", tab.label()),
                        if tab == Tab::Gifs { format!("Favorites come back with {network}.") } else { String::new() },
                    ),
                    (Some(why), _) => ("icons/circle-alert.svg", format!("Couldn't load {}", tab.label()), why.clone()),
                    (None, true) => ("icons/search.svg", format!("Loading {}…", tab.label()), String::new()),
                    (None, false) if query.is_empty() => ("icons/image.svg", format!("No {} yet", tab.label()), String::new()),
                    (None, false) => ("icons/search.svg", format!("No {} for “{query}”", tab.label()), String::new()),
                }
            }
        };
        Some(
            div()
                .h(px(height))
                .px(px(24.))
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(4.))
                .when(height >= 76., |empty| empty.child(glyph(icon, 20., theme::text_faint())))
                .child(div().max_w_full().truncate().type_ui().font_weight(theme::SEMIBOLD).text_color(theme::text()).child(title))
                .when(!line.is_empty() && height >= 90., |empty| empty.child(div().max_w_full().truncate().type_small().text_color(theme::text_soft()).child(line)))
                .into_any_element(),
        )
    }

    fn emoji_rows(&mut self, range: std::ops::Range<usize>, window: &mut Window, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let edge = (24. * window.scale_factor()).ceil() as u32;
        let grid = self.grid();
        let mut want = Vec::new();
        let mut out = Vec::with_capacity(range.len());
        for ix in range {
            let element = match self.rows.get(ix).cloned() {
                Some(Row::Label(words)) => div()
                    .h(px(grid.cell))
                    .px(px(4.))
                    .pb(px(4.))
                    .flex()
                    .items_end()
                    .type_micro()
                    .text_color(theme::text_soft())
                    .child(words)
                    .into_any_element(),
                Some(Row::Cells(cells)) => {
                    let mut line = div().h(px(grid.cell)).flex();
                    for (column, cell) in cells.into_iter().enumerate() {
                        let selected = self.selected == Some((ix, column));
                        let shown = match &cell {
                            Cell::Custom(at) => {
                                let custom = self.customs.get(*at as usize);
                                let path = custom.and_then(|custom| custom.file.as_ref()).and_then(|file| file.path.clone());
                                // A neutral tile until the picture lands; never a cut-off name.
                                match (path, custom) {
                                    (Some(path), _) => match self.images.get(&path, edge, None, cx, Self::decoded) {
                                        Picture::Ready(image) => div().size(px(24.)).child(anim::picture(image, ObjectFit::Contain, 0., Play::Inline)).into_any_element(),
                                        _ => standin("", 24.),
                                    },
                                    (None, Some(custom)) => {
                                        if let Some(file) = &custom.file {
                                            want.push(file.id.clone());
                                        }
                                        standin("", 24.)
                                    }
                                    _ => standin("", 24.),
                                }
                            }
                            _ => div()
                                .text_size(px(GLYPH))
                                .line_height(px(28.))
                                .child(SharedString::from(emoji::text_of(&cell, self.tone, &self.customs)))
                                .into_any_element(),
                        };
                        let picked = cell.clone();
                        let hovered = cell.clone();
                        let menu_cell = cell.clone();
                        line = line.child(
                            div()
                                .id(("cell", ix * grid.columns + column))
                                .role(gpui::Role::Button)
                                .aria_label(emoji::name_of(&cell, &self.customs))
                                .aria_selected(selected)
                                .size(px(grid.cell))
                                .flex_none()
                                .rounded(px(theme::R_CONTROL))
                                .flex()
                                .items_center()
                                .justify_center()
                                .cursor_pointer()
                                .when(selected, |cell| cell.bg(theme::selected()))
                                .hover(|style| style.bg(theme::selected()))
                                .on_hover(cx.listener(move |this, on: &bool, _, cx| {
                                    if *on {
                                        this.hovered = Some(hovered.clone());
                                        cx.notify();
                                    }
                                }))
                                .on_mouse_down(
                                    gpui::MouseButton::Right,
                                    cx.listener(move |this, event: &gpui::MouseDownEvent, _, cx| {
                                        this.open_emoji_menu(&menu_cell, event.position, cx);
                                    }),
                                )
                                .on_click(cx.listener(move |this, _, _, cx| this.emit_cell(&picked, false, cx)))
                                .child(shown),
                        );
                    }
                    line.into_any_element()
                }
                None => div().h(px(grid.cell)).into_any_element(),
            };
            out.push(element);
        }
        self.fetch(want, edge, cx);
        out
    }

    /// One row of the GIF or sticker grid: a section label, or its cells.
    fn item_row(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let gifs = self.tab == Tab::Gifs;
        let scale = window.scale_factor();
        let height = if gifs { GIF_ROW } else { STICKER };
        // The last row is drawn: the next page, if there is one.
        if ix + 1 >= self.lines.len() {
            let tab = self.tab;
            let catalog = self.catalog(tab);
            if let Some(cursor) = catalog.next_page() {
                let query = catalog.query.clone();
                self.ask(tab, query, Some(cursor), false, cx);
            }
        }
        let Some(line) = self.lines.get(ix).cloned() else {
            return div().h(px(height)).into_any_element();
        };
        if let Some(label) = line.label {
            let set = self.section_set(ix);
            return div()
                .h(px(LABEL))
                .px(px(4.))
                .pb(px(4.))
                .flex()
                .items_end()
                .gap(px(8.))
                .type_micro()
                .text_color(theme::text_soft())
                .child(div().flex_1().min_w_0().truncate().child(label))
                .when_some(set, |row, set| {
                    row.child(
                        div()
                            .id(("add-pack", ix))
                            .flex_none()
                            .cursor_pointer()
                            .text_color(theme::accent_text())
                            .child("Add")
                            .on_click(cx.listener(move |this, _, _, cx| this.add_pack(set.clone(), cx))),
                    )
                })
                .into_any_element();
        }
        let mut want = Vec::new();
        let gap = if gifs { GIF_GAP } else { STICKER_GAP };
        let mut row = div().h(px(height + gap)).pb(px(gap)).flex().gap(px(gap));
        if !gifs {
            let used = sticker_columns(self.grid_width()) as f32 * (STICKER + STICKER_GAP) - STICKER_GAP;
            row = row.pl(px(((self.grid_width() - 2. * PAD - used) / 2.).floor().max(0.)));
        }
        for (column, (at, width)) in line.items.iter().copied().enumerate() {
            let items = if gifs { &self.gifs.items } else { &self.stickers.items };
            let Some(item) = items.get(at).cloned() else {
                continue;
            };
            let (w, h) = if gifs { (width, GIF_ROW) } else { (STICKER, STICKER) };
            let selected = self.selected == Some((ix, column));
            let hovered = self.hovered_item == Some(at);
            let starred = if gifs && self.setup.network == Some(Network::Discord) {
                item.pack == "Favorites"
            } else {
                self.favorites.contains(&item.id)
            };
            let path = item.file.as_ref().and_then(|file| file.path.clone());
            let category = if gifs { item.id.strip_prefix("cat:") } else { None };
            let tile = || div().size_full().rounded(px(theme::R_CONTROL)).bg(theme::raised());
            let fallback = || {
                tile().flex().flex_col().items_center().justify_center().gap(px(4.)).px(px(6.))
                    .when(category.is_none(), |tile| {
                        tile.child(glyph("icons/image.svg", 18., theme::text_faint()))
                            .child(div().max_w_full().truncate().type_small().text_color(theme::text_soft()).child(item.name.clone()))
                    }).into_any_element()
            };
            let picture = match (&path, &item.file) {
                (Some(path), _) => {
                    let edge = (w.max(h) * scale).ceil() as u32;
                    // Cover: the row's box keeps its height; the little a justified row
                    // stretches it by is cropped.
                    let crop = gifs.then_some(h / w);
                    match self.images.get(path, edge, crop, cx, Self::decoded) {
                        Picture::Ready(image) => div()
                            .w(px(if gifs { w } else { STICKER - 8. }))
                            .h(px(if gifs { h } else { STICKER - 8. }))
                            .child(anim::picture(image, if gifs { ObjectFit::Fill } else { ObjectFit::Contain }, theme::R_CONTROL, Play::Inline))
                            .into_any_element(),
                        Picture::Loading => tile().into_any_element(),
                        Picture::Failed => fallback(),
                    }
                }
                (None, Some(file)) => {
                    want.push(file.id.clone());
                    tile().into_any_element()
                }
                (None, None) => fallback(),
            };
            // Discord suggestions can be text only. Categories with cover art need the
            // search term too, so they never look like GIFs that will send immediately.
            let fav_id = item.id.clone();
            let saved_on_net = gifs && self.setup.save_gif && item.pack == "Saved";
            let star_tip = if saved_on_net {
                "Remove GIF"
            } else if gifs && self.setup.save_gif {
                "Save GIF"
            } else if starred {
                "Remove from Favorites  F"
            } else {
                "Add to Favorites  F"
            };
            let star_lit = saved_on_net || starred;
            let star = (category.is_none() && (hovered || selected)).then(|| {
                div()
                    .id(("star", at))
                    .role(gpui::Role::Button)
                    .aria_label(star_tip.trim_end_matches("  F"))
                    .absolute()
                    .top(px(4.))
                    .right(px(4.))
                    .size(px(24.))
                    .rounded(px(theme::R_CONTROL))
                    .bg(theme::media_chip())
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .tooltip(crate::gui::components::tip(star_tip, None))
                    .child(glyph("icons/star.svg", 14., if star_lit { theme::media_star() } else { theme::on_media() }))
                    // The star is not the cell: a click here never sends.
                    .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.star(at, cx);
                    }))
            });
            row = row.child(
                div()
                    .id(("item", at))
                    .role(gpui::Role::Button)
                    .aria_label(match category {
                        Some(term) => format!("Search GIFs for {term}"),
                        None if !item.name.is_empty() => item.name.clone(),
                        None if gifs => "GIF".to_owned(),
                        None => "Sticker".to_owned(),
                    })
                    .aria_disabled(item.locked)
                    .aria_selected(selected)
                    .relative()
                    .w(px(w))
                    .h(px(h))
                    .flex_none()
                    .rounded(px(theme::R_CONTROL))
                    .overflow_hidden()
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .when(item.locked, |cell| cell.opacity(0.45))
                    .when(!gifs, |cell| cell.hover(|style| style.bg(theme::selected())))
                    .on_hover(cx.listener(move |this, on: &bool, _, cx| this.hover_item(at, *on, cx)))
                    .on_mouse_down(
                        gpui::MouseButton::Right,
                        cx.listener(move |this, event: &gpui::MouseDownEvent, _, cx| {
                            let discord = this.setup.network == Some(Network::Discord);
                            let stickers = this.tab == Tab::Stickers;
                            let gif = this.tab == Tab::Gifs && !fav_id.starts_with("cat:");
                            if !discord || (!stickers && !gif) {
                                return;
                            }
                            cx.stop_propagation();
                            let on = if gif {
                                this.gifs.items.iter().any(|item| item.id == fav_id && item.pack == "Favorites")
                            } else {
                                this.favorites.contains(&fav_id)
                            };
                            let kind = if stickers { CatalogKind::Stickers } else { CatalogKind::Gifs };
                            this.menu = Some(FavMenu { at: event.position, kind, id: fav_id.clone(), on });
                            cx.notify();
                        }),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| this.emit_item(at, false, cx)))
                    .child(picture)
                    .when_some(category, |cell, term| {
                        cell.child(
                            div().absolute().inset_0().p(px(6.)).flex().items_center().justify_center().child(
                                div().max_w_full().px(px(7.)).py(px(4.)).rounded(px(theme::R_CONTROL))
                                    .flex().items_center().gap(px(4.)).bg(theme::media_chip()).text_color(theme::on_media())
                                    .type_small().font_weight(theme::SEMIBOLD)
                                    .child(glyph("icons/search.svg", 12., theme::on_media()))
                                    .child(div().min_w_0().truncate().child(term.to_owned())),
                            ),
                        )
                    })
                    .when(selected || hovered, |cell| {
                        cell.child(
                            div()
                                .absolute()
                                .inset_0()
                                .rounded(px(theme::R_CONTROL))
                                .border_2()
                                .border_color(if selected { theme::focus() } else { theme::border_strong() }),
                        )
                    })
                    .children(star),
            );
        }
        let edge = ((if gifs { GIF_ROW * 2. } else { STICKER }) * scale).ceil() as u32;
        self.fetch(want, edge, cx);
        row.into_any_element()
    }
}

/// A neutral tile for a picture that has not landed: a sticker's emoji when it has one, never
/// a cut-off name.
fn standin(glyph: &str, size: f32) -> AnyElement {
    let tile = div().flex_none().size(px(size)).overflow_hidden().rounded(px(4.)).bg(theme::raised()).flex().items_center().justify_center();
    let glyph = match glyph.chars().next() {
        Some(first) if first.is_alphanumeric() => &glyph[..first.len_utf8()],
        _ => glyph,
    };
    match glyph.is_empty() {
        true => tile.into_any_element(),
        false => tile.bg(gpui::transparent_black()).text_size(px(size * 0.8)).line_height(px(size)).child(glyph.to_owned()).into_any_element(),
    }
}

/// Who the GIF search goes through, named in the footer: from the results' own addresses, and
/// on Discord (Klipy) or Slack (GIPHY) when they do not say.
fn gif_provider(items: &[CatalogItem], network: Option<Network>) -> Option<&'static str> {
    let named = items.iter().find_map(|item| {
        let host = item.id.split("://").nth(1)?.split('/').next()?.to_ascii_lowercase();
        match () {
            _ if host == "klipy.com" || host.ends_with(".klipy.com") => Some("Klipy"),
            _ if host == "tenor.com" || host.ends_with(".tenor.com") => Some("Tenor"),
            _ if host == "giphy.com" || host.ends_with(".giphy.com") => Some("GIPHY"),
            _ => None,
        }
    });
    named.or(match network {
        Some(Network::Discord) => Some("Klipy"),
        Some(Network::Slack) => Some("GIPHY"),
        _ => None,
    })
}

/// The cell of a row nearest, across, to the one left in the row before: ↑ and ↓ keep the
/// column, and in justified GIF rows land under the same place.
fn nearest(from: &[f32], column: usize, to: &[f32], gap: f32) -> usize {
    if to.is_empty() {
        return 0;
    }
    let left = |widths: &[f32], at: usize| widths[..at].iter().sum::<f32>() + gap * at as f32;
    let column = column.min(from.len().saturating_sub(1));
    let centre = match from.get(column) {
        Some(width) => left(from, column) + width / 2.,
        None => 0.,
    };
    let distance = |at: usize| (left(to, at) + to[at] / 2. - centre).abs();
    (0..to.len()).min_by(|a, b| distance(*a).total_cmp(&distance(*b))).unwrap_or(0)
}

/// Left and Right from `(row, column)`: the cell beside, else the next row's first or the last
/// row's last. `rows` are the rows with cells and `counts` their lengths.
fn across(rows: &[usize], counts: &[usize], (row, column): (usize, usize), right: bool) -> Option<(usize, usize)> {
    let at = rows.iter().position(|ix| *ix == row)?;
    let count = counts[at];
    match right {
        true if column + 1 < count => Some((row, column + 1)),
        true => rows.get(at + 1).map(|row| (*row, 0)),
        false if column > 0 => Some((row, column.min(count) - 1)),
        false => at.checked_sub(1).map(|at| (rows[at], counts[at].saturating_sub(1))),
    }
}

/// Page Up/Down from the row `current` (none: the search field): the section to show, as its
/// label's row, and the first row of cells in it. Up goes to this section's start, then the one
/// before; Down to the next, or the last row when there is none.
fn section_target(starts: &[usize], rows: &[usize], current: Option<usize>, down: bool) -> Option<(usize, usize)> {
    let target = match (down, current) {
        (true, None) => starts.first().or(rows.first()).copied(),
        (true, Some(row)) => starts.iter().find(|start| **start > row).or(rows.last()).copied(),
        (false, None) => None,
        (false, Some(row)) => {
            let this = starts.iter().rev().find(|start| **start <= row).copied();
            let first_row = this.and_then(|this| rows.iter().find(|ix| **ix >= this)).copied();
            match (this, first_row) {
                // Already on this section's first row: the one before.
                (Some(this), Some(first)) if first == row => starts.iter().rev().find(|start| **start < this).copied().or(Some(this)),
                (Some(this), _) => Some(this),
                (None, _) => rows.first().copied(),
            }
        }
    }?;
    let first = rows.iter().find(|row| **row >= target).copied()?;
    Some((target, first))
}


/// GIFs in justified rows of one height: each keeps its shape, and a full row is stretched
/// to the width, its stills cropped by the little it takes. With no query they sit under their
/// sections: the starred first as "Favorites", then each as the network labels it ("Saved",
/// "Trending"), in the order the network gave them.
fn gif_lines(items: &[CatalogItem], width: f32, sectioned: bool, favorites: &[String]) -> Vec<Line> {
    if !sectioned {
        return justified(items, &(0..items.len()).collect::<Vec<_>>(), width);
    }
    let mut groups: Vec<(&str, Vec<usize>)> = Vec::new();
    if items.iter().any(|item| favorites.contains(&item.id)) {
        groups.push(("Favorites", Vec::new()));
    }
    for (ix, item) in items.iter().enumerate() {
        let label = if favorites.contains(&item.id) { "Favorites" } else { item.pack.as_str() };
        match groups.iter_mut().find(|(held, _)| *held == label) {
            Some((_, members)) => members.push(ix),
            None => groups.push((label, vec![ix])),
        }
    }
    let mut lines = Vec::new();
    for (label, members) in groups {
        if !label.is_empty() {
            lines.push(Line { label: Some(label.to_owned()), items: Vec::new() });
        }
        lines.extend(justified(items, &members, width));
    }
    lines
}

fn justified(items: &[CatalogItem], members: &[usize], width: f32) -> Vec<Line> {
    let aspect = |item: &CatalogItem| {
        item.file.as_ref().filter(|file| file.width > 0 && file.height > 0).map_or(1.4, |file| file.width as f32 / file.height as f32).clamp(0.5, 3.)
    };
    let mut lines = Vec::new();
    let mut line: Vec<(usize, f32)> = Vec::new();
    let mut used = 0.;
    for &ix in members {
        let w = aspect(&items[ix]) * GIF_ROW;
        let gaps = GIF_GAP * line.len() as f32;
        if !line.is_empty() && used + gaps + w > width {
            lines.push(justify(std::mem::take(&mut line), used, width, true));
            used = 0.;
        }
        line.push((ix, w));
        used += w;
    }
    if !line.is_empty() {
        lines.push(justify(line, used, width, false));
    }
    lines
}

fn justify(line: Vec<(usize, f32)>, used: f32, width: f32, full: bool) -> Line {
    let room = width - GIF_GAP * (line.len() as f32 - 1.);
    let scale = if full || used > room { room / used } else { 1. };
    Line { label: None, items: line.into_iter().map(|(ix, w)| (ix, (w * scale).floor())).collect() }
}

/// Stickers grouped into rows that fit. With nothing typed and no pack chosen, "Recent" (the last sent)
/// and "Favorites" first; then each pack under its name, a pack chosen in the strip alone, and a
/// search matching name or emoji.
fn sticker_lines(columns: usize, items: &[CatalogItem], query: &str, pack: Option<&str>, favorites: &[String], recent: &[String]) -> Vec<Line> {
    let query = query.to_lowercase();
    let mut lines = Vec::new();
    let section = |lines: &mut Vec<Line>, label: String, shown: &[usize]| {
        if shown.is_empty() {
            return;
        }
        lines.push(Line { label: Some(label), items: Vec::new() });
        for chunk in shown.chunks(columns) {
            lines.push(Line { label: None, items: chunk.iter().map(|ix| (*ix, STICKER)).collect() });
        }
    };
    if query.is_empty() && pack.is_none() {
        let by_id = |id: &String| items.iter().position(|item| item.id == *id);
        let recent: Vec<usize> = recent.iter().filter_map(by_id).take(kept::RECENT_SHOWN).collect();
        section(&mut lines, "Recent".to_owned(), &recent);
        let starred: Vec<usize> = favorites.iter().filter_map(by_id).collect();
        section(&mut lines, "Favorites".to_owned(), &starred);
    }
    // Some networks return hundreds of packs. Index them once in provider order.
    let mut positions = HashMap::new();
    let mut packs: Vec<(&str, bool, Vec<usize>)> = Vec::new();
    for (ix, item) in items.iter().enumerate() {
        let name = item.pack.as_str();
        if pack.is_some_and(|selected| selected != name) {
            continue;
        }
        let position = *positions.entry(name).or_insert_with(|| {
            packs.push((name, query.is_empty() || name.to_lowercase().contains(&query), Vec::new()));
            packs.len() - 1
        });
        let (_, matched, shown) = &mut packs[position];
        if *matched || item.name.to_lowercase().contains(&query) {
            shown.push(ix);
        }
    }
    for (name, _, shown) in packs {
        // Discord already drew these ids in the leading Favorites section.
        let covered = query.is_empty()
            && pack.is_none()
            && name == "Favorites"
            && shown.iter().all(|ix| favorites.contains(&items[*ix].id));
        if covered {
            continue;
        }
        let label = format!("{} · {}", if name.is_empty() { "Stickers" } else { name }, shown.len());
        section(&mut lines, label, &shown);
    }
    lines
}

impl Focusable for Picker {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.input.focus_handle(cx)
    }
}

impl Render for Picker {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.images.begin_frame();
        let this = cx.entity();
        let fav_menu = self.menu.clone().map(|open| {
            let label = if open.on { "Unfavourite" } else { "Favourite" };
            let kind = open.kind;
            let id = open.id.clone();
            let turn_on = !open.on;
            placed(
                "picker-fav-menu",
                Place::Pointer(open.at),
                Layer::Menu,
                window,
                menu().child(
                    menu_item("picker-fav", Some("icons/star.svg"), label, None)
                        .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.menu = None;
                            this.favourite(kind, &id, turn_on, cx);
                        })),
                ),
            )
        });
        let tabs = self.tabs_band(cx);
        let strip = self.strip_band(cx);
        let bands = tabs.as_ref().map_or(6., |_| band_height(TABS)) + band_height(SEARCH)
            + strip.as_ref().map_or(0., |_| band_height(STRIP)) + band_height(FOOTER);
        let grid_height = (self.height - bands - 2.).max(CELL);
        let grid = match self.empty(grid_height, cx) {
            Some(empty) => empty,
            None => match self.tab {
                Tab::Emoji => div().h(px(grid_height)).w_full().child(crate::gui::components::scroll_frame("picker-emoji-scroll-frame", self.scroll.clone(), uniform_list("picker-emoji", self.rows.len(), cx.processor(Self::emoji_rows))
                    .track_scroll(&self.scroll)
                    .size_full()
                    .px(px(self.grid().pad))).keyboard(false)).into_any_element(),
                // The list lays its rows edge to edge: the padding is its holder's.
                _ => div()
                    .h(px(grid_height))
                    .w_full()
                    .px(px(PAD))
                    .child(crate::gui::components::scroll_frame("picker-items-scroll-frame", self.items_list.clone(), list(self.items_list.clone(), cx.processor(Self::item_row)).size_full()).keyboard(false))
                    .into_any_element(),
            },
        };
        div()
            .w(px(self.width))
            .h(px(self.height))
            .flex()
            .flex_col()
            .on_action(cx.listener(|this, _: &input::Tab, _, cx| this.cycle(cx)))
            .on_action(cx.listener(|this, _: &input::Star, _, cx| this.star_selected(cx)))
            .on_mouse_down(gpui::MouseButton::Left, cx.listener(|this, _, _, cx| {
                if this.menu.take().is_some() {
                    cx.notify();
                }
            }))
            // F stars only while a cell is chosen; otherwise it is typed. Discord emoji uses it too.
            .when(
                self.selected.is_some()
                    && self.setup.account.is_some()
                    && (self.tab != Tab::Emoji || self.setup.network == Some(Network::Discord)),
                |picker| picker.key_context("PickerGrid"),
            )
            .children(tabs)
            .when(self.setup.tabs.len() < 2, |picker| picker.pt(px(6.)))
            .child(self.search_band(window, cx))
            .children(strip)
            .child(grid)
            .child(self.footer_band(cx))
            .children(fav_menu)
            // After the cells are laid out: frames of cells scrolled away go.
            .child(canvas(|_, _, _| (), move |_, (), window, cx| this.update(cx, |this, cx| this.images.sweep(window, cx))).absolute().size_0())
    }
}

/// A phone's bottom sheet: the scope sheet's surface (raised, 12 pt top corners, the border
/// along its top edge, the modal shadow) with a grabber, and the home indicator's room under
/// whatever the caller puts in it. Full width, at the window's bottom.
pub(in crate::gui) fn sheet_panel() -> gpui::Div {
    use crate::gui::phone::tokens;
    div()
        .w_full()
        .bg(theme::raised())
        .shadow(theme::shadow_modal())
        .rounded_t(px(theme::R_MODAL))
        .border_t_1()
        .border_color(theme::border())
        .pt(px(8.))
        .pb(px(8. + tokens::bottom_padding(tokens::safe_bottom(), tokens::keyboard())))
        .flex()
        .flex_col()
        .occlude()
        // A press on the sheet is not a press on the scrim behind it.
        .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .child(div().flex_none().h(px(12.)).flex().justify_center().child(div().w(px(36.)).h(px(4.)).rounded_full().bg(theme::border_strong())))
}

/// What a sheet stands on: the window, dimmed, its content at the bottom, over the keyboard while
/// it is up. The caller closes the sheet on a press of the returned scrim.
pub(in crate::gui) fn sheet_scrim(window: &Window) -> gpui::Stateful<gpui::Div> {
    let size = window.viewport_size();
    div()
        .id("sheet-scrim")
        .w(size.width)
        .h(size.height)
        .pb(px(crate::gui::phone::tokens::keyboard()))
        .bg(theme::scrim())
        .occlude()
        .flex()
        .flex_col()
        .justify_end()
}

/// The tallest a [`sheet_panel`] may be: under the status bar, over the keyboard.
pub(in crate::gui) fn sheet_room(window: &Window) -> f32 {
    use crate::gui::phone::tokens;
    f32::from(window.viewport_size().height) - tokens::safe_top() - 24. - tokens::keyboard()
}

/// The picker's height in its sheet: 60% of the window, less when the keyboard leaves less.
pub(in crate::gui) fn sheet_height(window: &Window) -> f32 {
    use crate::gui::phone::tokens;
    let chrome = 29. + tokens::bottom_padding(tokens::safe_bottom(), tokens::keyboard());
    (f32::from(window.viewport_size().height) * 0.6).min(HEIGHT).min(sheet_room(window) - chrome)
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::MediaKind;

    fn gif(id: &str, w: u32, h: u32) -> CatalogItem {
        let file = MediaFile { width: w, height: h, ..MediaFile::new(id, MediaKind::Gif) };
        CatalogItem { id: id.into(), name: id.into(), file: Some(file), pack: String::new(), animated: true, set: String::new(), locked: false }
    }

    #[test]
    fn picker_grids_fit_narrow_popovers_and_phone_sheets() {
        for width in [200., 248., 296., 320., 352., 390., 430., 720.] {
            for phone in [false, true] {
                let grid = Grid::new(width, phone);
                assert!(grid.columns >= 4);
                assert!(grid.columns as f32 * grid.cell + 2. * grid.pad <= width);
                assert!(grid.cell >= if phone { 44. } else { 36. });
            }
            let columns = sticker_columns(width);
            let row = columns as f32 * STICKER + (columns - 1) as f32 * STICKER_GAP;
            assert!(row + 2. * PAD <= width);
        }
        assert_eq!(Grid::new(WIDTH, false).columns, 9);
        assert_eq!(sticker_columns(WIDTH), 4);
        assert_eq!(sticker_columns(320.), 3);
    }

    #[test]
    fn typing_over_a_gif_search_hides_old_results_and_rejects_late_answers() {
        let mut catalog = Catalog::new();
        let first = catalog.begin();
        catalog.items.push(gif("old", 20, 20));
        catalog.cursor = Some("next".into());
        assert!(catalog.change_query("cat"));
        assert!(catalog.items.is_empty() && catalog.cursor.is_none());
        let search = catalog.begin();
        assert!(catalog.change_query(""));
        let home = catalog.begin();
        assert!(!catalog.finish(first));
        assert!(!catalog.finish(search));
        assert!(catalog.asking);
        assert!(catalog.finish(home));
        assert!(!catalog.asking);
    }

    #[test]
    fn failed_catalog_queries_wait_for_retry_without_losing_a_good_page() {
        let mut catalog = Catalog::new();
        assert!(catalog.change_query("rain"));
        let request = catalog.begin();
        assert!(catalog.finish(request));
        catalog.items.push(gif("rain", 10, 10));
        catalog.cursor = Some("2".into());
        catalog.failed = Some("offline".into());
        assert!(!catalog.change_query("rain"));
        assert!(catalog.next_page().is_none());
        catalog.begin();
        assert!(catalog.failed.is_none());
        assert_eq!(catalog.items.len(), 1);
    }

    #[test]
    fn emoji_pages_append_past_duplicates_and_the_first_page_replaces() {
        let custom = |name: &str| Custom { name: name.into(), id: name.into(), file: None, pack: String::new(), animated: false };
        let mut customs = vec![custom(":a:")];
        emoji_page(&mut customs, vec![custom(":a:"), custom(":b:")], true);
        assert_eq!(customs.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), [":a:", ":b:"]);
        emoji_page(&mut customs, vec![custom(":c:")], true);
        assert_eq!(customs.len(), 3);
        emoji_page(&mut customs, vec![custom(":only:")], false);
        assert_eq!((customs.len(), customs[0].name.as_str()), (1, ":only:"));
    }

    #[test]
    fn catalog_refresh_only_invalidates_the_first_page() {
        assert!(Picker::catalog_request_refresh(true, None));
        assert!(!Picker::catalog_request_refresh(true, Some("200")));
        assert!(!Picker::catalog_request_refresh(false, None));
        assert!(!Picker::catalog_request_refresh(false, Some("200")));
    }

    #[test]
    fn gifs_fill_rows_of_one_height_keeping_their_shape() {
        let items = [gif("a", 200, 100), gif("b", 100, 100), gif("c", 300, 100), gif("d", 100, 200)];
        let lines = gif_lines(&items, 332., false, &[]);
        assert!(lines.len() >= 2);
        for line in &lines[..lines.len() - 1] {
            let used: f32 = line.items.iter().map(|(_, w)| w).sum::<f32>() + GIF_GAP * (line.items.len() as f32 - 1.);
            assert!((used - 332.).abs() <= line.items.len() as f32, "a full row fills the width: {used}");
        }
        let all: Vec<usize> = lines.iter().flat_map(|line| line.items.iter().map(|(ix, _)| *ix)).collect();
        assert_eq!(all, [0, 1, 2, 3], "every GIF once, in order");
        // The last row keeps its natural widths rather than stretching.
        let last = lines.last().unwrap();
        assert!(last.items.iter().all(|(_, w)| *w <= 3. * GIF_ROW));
        assert!(gif_lines(&[], 332., true, &[]).is_empty());
    }

    #[test]
    fn gif_sections_follow_the_packs_the_network_sent() {
        let item = |id: &str, pack: &str| CatalogItem { id: id.into(), name: id.into(), file: None, pack: pack.into(), animated: false, set: String::new(), locked: false };
        let home = vec![
            item("https://tenor.com/view/fav", "Favorites"),
            item("cat:happy", "Categories"),
            item("https://tenor.com/view/trend", "Trending"),
        ];
        let lines = gif_lines(&home, 400., true, &[]);
        let labels: Vec<&str> = lines.iter().filter_map(|line| line.label.as_deref()).collect();
        assert_eq!(labels, ["Favorites", "Categories", "Trending"]);
        let search = vec![item("https://tenor.com/view/wave-0", ""), item("cat:otter", "Suggestions")];
        let lines = gif_lines(&search, 400., true, &[]);
        assert!(lines[0].label.is_none(), "search hits stay unlabeled");
        assert_eq!(lines.iter().filter_map(|line| line.label.as_deref()).collect::<Vec<_>>(), ["Suggestions"]);
    }

    #[test]
    fn with_no_query_gifs_sit_under_favorites_then_the_network_s_own_sections() {
        let mut items = vec![gif("a", 200, 100), gif("b", 100, 100), gif("c", 300, 100), gif("d", 100, 200)];
        items[0].pack = "Trending".into();
        items[1].pack = "Trending".into();
        items[2].pack = "Saved".into();
        items[3].pack = "Trending".into();
        let lines = gif_lines(&items, 332., true, &["c".to_owned(), "d".to_owned()]);
        let labels: Vec<&str> = lines.iter().filter_map(|line| line.label.as_deref()).collect();
        assert_eq!(labels, ["Favorites", "Trending"], "starred first; a section emptied by stars is gone");
        let favorites: Vec<usize> = lines[1..].iter().take_while(|line| line.label.is_none()).flat_map(|line| line.items.iter().map(|(ix, _)| *ix)).collect();
        assert_eq!(favorites, [2, 3]);
        // A search is one flat grid.
        assert!(gif_lines(&items, 332., false, &["c".to_owned()]).iter().all(|line| line.label.is_none()));
        assert_eq!(gif_provider(&[CatalogItem { id: "https://media.giphy.com/x".into(), ..gif("x", 1, 1) }], Some(Network::Discord)), Some("GIPHY"));
        assert_eq!(gif_provider(&[CatalogItem { id: "https://klipy.com/gifs/x".into(), ..gif("x", 1, 1) }], Some(Network::Discord)), Some("Klipy"));
        assert_eq!(gif_provider(&items, Some(Network::Discord)), Some("Klipy"));
        assert_eq!(gif_provider(&[CatalogItem { id: "https://tenor.com/view/x".into(), ..gif("x", 1, 1) }], Some(Network::Slack)), Some("Tenor"));
        assert_eq!(gif_provider(&items, Some(Network::Slack)), Some("GIPHY"));
        assert_eq!(gif_provider(&items, Some(Network::Telegram)), None);
    }

    #[test]
    fn up_and_down_keep_the_column_and_land_under_the_same_place_in_justified_rows() {
        // Emoji: nine to a row, and a shorter last row.
        let full = [CELL; 9];
        assert_eq!(nearest(&full, 6, &full, 0.), 6);
        assert_eq!(nearest(&full, 6, &[CELL; 3], 0.), 2, "a shorter row: its last cell");
        // GIFs: a wide cell over two narrow ones lands on the one under its middle.
        assert_eq!(nearest(&[200., 128.], 0, &[96., 96., 132.], 4.), 1);
        assert_eq!(nearest(&[200., 128.], 1, &[96., 96., 132.], 4.), 2);
        assert_eq!(nearest(&[96.], 0, &[], 4.), 0);
    }

    #[test]
    fn left_and_right_move_along_the_row_and_on_to_the_next() {
        // Rows 1 and 2 hold cells (0 is a label), 9 and 4 of them.
        let (rows, counts) = ([1, 2], [9, 4]);
        assert_eq!(across(&rows, &counts, (1, 3), true), Some((1, 4)));
        assert_eq!(across(&rows, &counts, (1, 3), false), Some((1, 2)));
        assert_eq!(across(&rows, &counts, (1, 8), true), Some((2, 0)));
        assert_eq!(across(&rows, &counts, (2, 0), false), Some((1, 8)));
        assert_eq!(across(&rows, &counts, (2, 3), true), None, "the last cell stays");
        assert_eq!(across(&rows, &counts, (1, 0), false), None);
    }

    #[test]
    fn page_keys_and_command_arrows_go_by_section() {
        // Labels at 0, 3 and 6; cells in every other row.
        let (starts, rows) = ([0, 3, 6], [1, 2, 4, 5, 7]);
        assert_eq!(section_target(&starts, &rows, None, true), Some((0, 1)), "from the search: the first section");
        assert_eq!(section_target(&starts, &rows, Some(1), true), Some((3, 4)));
        assert_eq!(section_target(&starts, &rows, Some(5), true), Some((6, 7)));
        assert_eq!(section_target(&starts, &rows, Some(7), true), Some((7, 7)), "past the last: its last row");
        assert_eq!(section_target(&starts, &rows, Some(5), false), Some((3, 4)), "inside a section: its start");
        assert_eq!(section_target(&starts, &rows, Some(4), false), Some((0, 1)), "at a start: the one before");
        assert_eq!(section_target(&starts, &rows, None, false), None);
        assert_eq!(section_target(&[], &rows, Some(4), true), Some((7, 7)), "no sections: the end");
    }

    #[test]
    fn stickers_sit_four_to_a_row_under_their_pack_and_filter_by_name() {
        let sticker = |id: &str, name: &str, pack: &str| CatalogItem { id: id.into(), name: name.into(), file: None, pack: pack.into(), animated: false, set: String::new(), locked: false };
        let items: Vec<CatalogItem> = (0..6).map(|n| sticker(&n.to_string(), if n == 2 { "😮" } else { "👋" }, "Forest Friends")).chain([sticker("x", "🦊", "Foxes")]).collect();
        let lines = sticker_lines(4, &items, "", None, &[], &[]);
        assert_eq!(lines[0].label.as_deref(), Some("Forest Friends · 6"));
        assert_eq!(lines[1].items.len(), 4);
        assert_eq!(lines[2].items.len(), 2);
        assert_eq!(lines[3].label.as_deref(), Some("Foxes · 1"));
        let only = sticker_lines(4, &items, "", Some("Foxes"), &[], &[]);
        assert_eq!(only.len(), 2);
        let found = sticker_lines(4, &items, "😮", None, &[], &[]);
        assert_eq!(found[1].items, [(2, STICKER)]);
        // Recent and Favorites lead with nothing typed, and only then.
        let lines = sticker_lines(4, &items, "", None, &["x".to_owned()], &["2".to_owned(), "gone".to_owned()]);
        assert_eq!(lines[0].label.as_deref(), Some("Recent"));
        assert_eq!(lines[1].items, [(2, STICKER)]);
        assert_eq!(lines[2].label.as_deref(), Some("Favorites"));
        assert_eq!(lines[3].items, [(6, STICKER)]);
        assert_eq!(lines[4].label.as_deref(), Some("Forest Friends · 6"));
        assert!(sticker_lines(4, &items, "", Some("Foxes"), &["x".to_owned()], &["2".to_owned()])[0].label.as_deref() == Some("Foxes · 1"));
    }

    #[test]
    fn a_favorites_pack_is_not_listed_twice_when_its_ids_already_lead() {
        let sticker = |id: &str, name: &str, pack: &str| CatalogItem { id: id.into(), name: name.into(), file: None, pack: pack.into(), animated: false, set: String::new(), locked: false };
        let items = vec![sticker("a", "wave", "Favorites"), sticker("b", "dance", "Frequently used"), sticker("c", "hi", "Forest Friends")];
        let lines = sticker_lines(4, &items, "", None, &["a".into()], &[]);
        let labels: Vec<&str> = lines.iter().filter_map(|line| line.label.as_deref()).collect();
        assert_eq!(labels.iter().filter(|label| label.starts_with("Favorites")).count(), 1);
        assert!(labels.iter().any(|label| label.starts_with("Frequently used")));
        assert!(labels.iter().any(|label| label.starts_with("Forest Friends")));
        // A pack named Favorites whose ids are not the account list still shows.
        let other = sticker_lines(4, &items, "", None, &[], &[]);
        assert!(other.iter().any(|line| line.label.as_deref() == Some("Favorites · 1")));
    }
}
