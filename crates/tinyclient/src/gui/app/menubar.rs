//! The menu bar (`polish/01-system.md` §6). Native menus; an item whose action nobody handles
//! where focus is shows disabled, never hidden. Names follow the open place ("Open in Slack"),
//! so the bar is set again when the open conversation or the rail's places change.
//!
// CONTRACT: these items have actions here but their handlers belong to other views, and stay
// disabled until those views register them with `.on_action`: Attach File (`AttachFile`,
// composer), Mute… (`Mute`, profile), Start Call
// (`StartCall`, call) and Open in <network> (`OpenInNetwork`, handoff). Items with nothing built
// behind them are left out rather than shown dead: Mark Server as Read,
// Copy Link, Release Notes and Report a Problem…. They come back with what they do, as Find
// (⌘F, ⇧⌘F) did. Check for Updates… is here; it becomes Restart to Update once a build is staged.

use super::super::settings;
use super::super::sidebar::Mode;
use super::super::state::Shell;
use super::super::*;
use gpui::{App, Menu, MenuItem, OsAction, SystemMenuType};
use protocol::Network;

/// The menus for a window with `places` on the rail and `open_network` open.
pub fn menus(places: &[(String, usize)], open_network: Option<Network>, update_item: &str) -> Vec<Menu> {
    let place = |name: String, index: usize| -> MenuItem {
        match index {
            0 => MenuItem::action(name, Place1),
            1 => MenuItem::action(name, Place2),
            2 => MenuItem::action(name, Place3),
            3 => MenuItem::action(name, Place4),
            4 => MenuItem::action(name, Place5),
            5 => MenuItem::action(name, Place6),
            6 => MenuItem::action(name, Place7),
            7 => MenuItem::action(name, Place8),
            _ => MenuItem::action(name, Place9),
        }
    };
    let open_in = match open_network {
        Some(Network::Telegram) => "Open chat in Telegram".to_owned(),
        Some(network) => format!("Open in {}", network.label()),
        None => "Open in App".to_owned(),
    };
    let mut view = vec![MenuItem::action("Inbox", Place1), MenuItem::action("People", Place2)];
    view.extend(places.iter().filter(|(_, ix)| (2..9).contains(ix)).map(|(name, ix)| place(name.clone(), *ix)));
    view.extend([
        MenuItem::separator(),
        MenuItem::action("Quick Switcher", Switcher),
        MenuItem::action("Catch up", CatchUp),
        MenuItem::action("Hide Sidebar", ToggleSidebar),
        MenuItem::action("Close Right Pane", CloseRight),
        MenuItem::separator(),
        MenuItem::action("Bigger Text", BiggerText),
        MenuItem::action("Smaller Text", SmallerText),
        MenuItem::action("Actual Size", ActualSize),
        MenuItem::separator(),
        MenuItem::action("Enter Full Screen", FullScreen),
    ]);
    let mut app = vec![
        MenuItem::action("About tinyclient", About),
        MenuItem::action(update_item, CheckForUpdates),
        MenuItem::separator(),
        MenuItem::action("Settings…", Settings),
    ];
    // Services, Hide and Zoom are macOS menu commands. GPUI panics at Hide Others on Windows.
    if cfg!(target_os = "macos") {
        app.extend([
            MenuItem::separator(),
            MenuItem::os_submenu("Services", SystemMenuType::Services),
            MenuItem::separator(),
            MenuItem::action("Hide tinyclient", Hide),
            MenuItem::action("Hide Others", HideOthers),
            MenuItem::action("Show All", ShowAll),
        ]);
    }
    app.extend([MenuItem::separator(), MenuItem::action("Quit tinyclient", Quit)]);
    let window = if cfg!(target_os = "macos") {
        vec![
            MenuItem::action("Minimize", Minimize),
            MenuItem::action("Zoom", Zoom),
            MenuItem::separator(),
            MenuItem::action("tinyclient", ShowWindow),
            MenuItem::action("Bring All to Front", ShowWindow),
        ]
    } else {
        vec![MenuItem::action("Minimize", Minimize), MenuItem::action("tinyclient", ShowWindow)]
    };
    vec![
        Menu::new("tinyclient").items(app),
        Menu::new("File").items([
            MenuItem::action("New Message", NewMessage),
            MenuItem::action("Add Account…", AddAccount),
            MenuItem::separator(),
            MenuItem::action("Attach File…", AttachFile),
            MenuItem::separator(),
            MenuItem::action("Close Window", CloseWindow),
        ]),
        Menu::new("Edit").items([
            MenuItem::os_action("Undo", input::Undo, OsAction::Undo),
            MenuItem::os_action("Redo", input::Redo, OsAction::Redo),
            MenuItem::separator(),
            MenuItem::os_action("Cut", input::Cut, OsAction::Cut),
            MenuItem::os_action("Copy", input::Copy, OsAction::Copy),
            MenuItem::os_action("Paste", input::Paste, OsAction::Paste),
            MenuItem::os_action("Select All", input::SelectAll, OsAction::SelectAll),
            MenuItem::separator(),
            MenuItem::Submenu(Menu::new("Find").items([
                MenuItem::action("Search in Conversation", SearchConversation),
                MenuItem::action("Search Everywhere", SearchEverywhere),
            ])),
            // macOS adds Emoji & Symbols, Dictation and AutoFill itself.
        ]),
        Menu::new("View").items(view),
        Menu::new("Conversation").items([
            MenuItem::action("Back", Back),
            MenuItem::action("Forward", Forward),
            MenuItem::action("Up a Level", UpLevel),
            MenuItem::separator(),
            MenuItem::action("Next", NextRow),
            MenuItem::action("Previous", PreviousRow),
            MenuItem::action("Next Unread", NextUnread),
            MenuItem::action("Previous Unread", PreviousUnread),
            MenuItem::separator(),
            MenuItem::action("Mark as Read", MarkRead),
            MenuItem::action("Mark Unread", MarkUnread),
            MenuItem::separator(),
            MenuItem::action("Show Details", ShowDetails),
            MenuItem::action("Star", Star),
            MenuItem::action("Mute…", Mute),
            MenuItem::separator(),
            MenuItem::action("Start Call", StartCall),
            MenuItem::action(open_in, OpenInNetwork),
        ]),
        Menu::new("Window").items(window),
        Menu::new("Help").items([
            MenuItem::action("Keyboard Shortcuts", KeyboardShortcuts),
            MenuItem::action("Copy Diagnostics", CopyDiagnostics),
            MenuItem::action("Logs", ShowLogs),
        ]),
    ]
}

/// The keys of the menu bar's items. The rest are bound in `gui::bind_keys`.
pub fn bind_keys(cx: &mut App) {
    use gpui::KeyBinding;
    macro_rules! bind {
        ($id:literal, $action:expr) => {
            for chord in crate::gui::keymap::chords($id) {
                cx.bind_keys([KeyBinding::new(&chord, $action, None)]);
            }
        };
    }
    bind!("settings", Settings);
    bind!("new-message", NewMessage);
    bind!("attach", AttachFile);
    bind!("close-window", CloseWindow);
    bind!("search-here", SearchConversation);
    bind!("search-all", SearchEverywhere);
    bind!("bigger-text", BiggerText);
    bind!("smaller-text", SmallerText);
    bind!("actual-size", ActualSize);
    bind!("full-screen", FullScreen);
    bind!("mark-unread", MarkUnread);
    bind!("catch-up", CatchUp);
    bind!("details", ShowDetails);
    bind!("start-call", StartCall);
    bind!("open-in", OpenInNetwork);
    bind!("minimize", Minimize);
    bind!("shortcuts-page", KeyboardShortcuts);
    bind!("show-logs", ShowLogs);
    super::super::logs::bind_keys(cx);
    // Hiding is macOS's. Linux ignores it, and GPUI on Windows panics at Hide Others.
    if cfg!(target_os = "macos") {
        bind!("hide", Hide);
        bind!("hide-others", HideOthers);
    }
}

/// ⌘Q. chatd is stopped by `stop_chatd_on_quit`, as for every other way out.
pub fn quit(cx: &mut App) {
    tracing::warn!("tinyclient: quit asked");
    #[cfg(windows)]
    notifier::tray::remove();
    if let Some(guard) = protocol::log_policy::current() {
        guard.flush();
    }
    // The launcher entry goes to 0 first: a quit without it leaves the icon with a dead app's
    // number. The ask is sent before anything is torn down.
    #[cfg(target_os = "linux")]
    notifier::taskbar::badge(0);
    cx.quit();
}

/// Quitting stops an application-managed chatd too (`docs/product/09-settings.md` G2): ⌘Q, Dock ›
/// Quit, logging out or shutting down all end in the app's quit handlers. Asked off the main
/// thread and briefly, so a chatd that does not answer cannot hold the quit; GPUI waits 200 ms
/// for the handlers, and the request is written well before that.
pub fn stop_chatd_on_quit(cx: &mut App) {
    if cfg!(feature = "gui-shot") {
        return;
    }
    cx.on_app_quit(|cx| {
        crate::update::apply_on_quit();
        cx.background_executor().spawn(async {
            // An enabled user unit owns the daemon's lifetime, including restarts.
            if protocol::launch::systemd_chatd() {
                return;
            }
            let _ = crate::client::ask_within(&protocol::Request::Shutdown, Some(std::time::Duration::from_millis(150)));
        })
    })
    .detach();
}

/// The main window, so ⌘W can tell it from the pop-outs, the logs and the settings.
static MAIN_WINDOW: std::sync::Mutex<Option<gpui::AnyWindowHandle>> = std::sync::Mutex::new(None);

pub fn set_main_window(handle: gpui::AnyWindowHandle) {
    if let Ok(mut main) = MAIN_WINDOW.lock() {
        *main = Some(handle);
    }
}

/// The window that has the keyboard. AppKit's main window can be another one, or none yet
/// right after a window closes.
fn front_window(cx: &mut App) -> Option<gpui::AnyWindowHandle> {
    let keyed = cx
        .windows()
        .into_iter()
        .find(|handle| handle.update(cx, |_, window, _| window.is_window_active()).unwrap_or(false));
    keyed.or_else(|| cx.active_window())
}

/// ⌘W. The window the action was sent to is held until the handler returns, so updating it
/// here fails and nothing closes: the close waits for the end of the dispatch.
fn close_front_window(cx: &mut App) {
    cx.defer(|cx| {
        if !close_secondary(cx) {
            close_window(cx);
        }
    });
}

/// Whether ⌘W is for the window in front alone: it is when that is not the main window and a main
/// window is known.
fn is_secondary<T: PartialEq>(main: Option<T>, front: T) -> bool {
    main.is_some_and(|main| main != front)
}

/// The lab's popout-close driver. ⌘W with a pop-out in front closes that window, and with the
/// main window in front, or none known, the app's own close rules decide.
pub(in crate::gui) fn prove_popout_close() -> Result<(), &'static str> {
    if !is_secondary(Some(1), 2) {
        return Err("⌘W with a pop-out in front would close the app, not the pop-out");
    }
    if is_secondary(Some(1), 1) || is_secondary(None, 2) {
        return Err("⌘W with the main window in front, or none known, would close a pop-out");
    }
    Ok(())
}

/// ⌘W with another window in front closes that window and nothing else. False when the main
/// window (or no window) is in front, and the app's own close rules apply.
fn close_secondary(cx: &mut App) -> bool {
    let Some(active) = front_window(cx) else {
        return false;
    };
    let main = MAIN_WINDOW.lock().ok().and_then(|main| *main);
    if !is_secondary(main.map(|main| main.window_id()), active.window_id()) {
        return false;
    }
    if !super::super::conversation::close_popout(active, cx)
        && !super::super::call::popout::close_popout(active, cx)
        && !super::super::call::share_hud::close_hud(active, cx)
        && !settings::close_window(active, cx)
    {
        let _ = active.update(cx, |_, window, _| window.remove_window());
    }
    true
}

/// Closing the main window quits on Linux and Windows, where application hiding is not
/// implemented — unless the tray holds it (G3, Windows only so far). On macOS, Keep receiving
/// hides the window and leaves chatd receiving; otherwise closing quits there too.
pub fn close_window(cx: &mut App) {
    if cfg!(target_os = "macos") && super::prefs::values().on(protocol::settings::KEEP_RUNNING) {
        tracing::warn!("tinyclient: close window hides (Keep receiving)");
        if let Some(guard) = protocol::log_policy::current() {
            guard.flush();
        }
        cx.hide();
    } else if holds_in_tray() {
        tracing::warn!("tinyclient: close window hides (tray)");
        if let Some(guard) = protocol::log_policy::current() {
            guard.flush();
        }
        close_into_tray();
    } else {
        tracing::warn!("tinyclient: close window quits");
        quit(cx);
    }
}

/// G3 keeps the window alive in the tray: the choice is on and the icon exists, so the click
/// on it is the way back in. Windows only so far; `notifier::tray` has no other backend yet.
#[cfg(windows)]
fn holds_in_tray() -> bool {
    super::prefs::choices().tray && notifier::tray::active()
}

#[cfg(not(windows))]
fn holds_in_tray() -> bool {
    false
}

#[cfg(windows)]
fn close_into_tray() {
    notifier::tray::close_into_tray()
}

#[cfg(not(windows))]
fn close_into_tray() {}

/// The app-wide handlers: they act on the app, not on what has focus.
pub fn app_actions(cx: &mut App) {
    stop_chatd_on_quit(cx);
    cx.on_action(|_: &Quit, cx| quit(cx));
    cx.on_action(|_: &Hide, cx| cx.hide());
    cx.on_action(|_: &HideOthers, cx| cx.hide_other_apps());
    cx.on_action(|_: &ShowAll, cx| cx.unhide_other_apps());
    cx.on_action(|_: &CloseWindow, cx| close_front_window(cx));
    cx.on_action(|_: &ShowWindow, cx| crate::gui::attention::come_forward(cx));
    // No window opens over the lock, whichever window (or none) had the keys.
    let unlocked = || !crate::gui::lock::held();
    cx.on_action(move |_: &Settings, cx| if unlocked() { settings::open(settings::Section::last(), cx) });
    cx.on_action(move |_: &About, cx| if unlocked() { settings::open(settings::Section::About, cx) });
    cx.on_action(|_: &CheckForUpdates, cx| {
        if matches!(crate::update::shown(), crate::update::Shown::Ready { .. }) {
            crate::update::reopen_after_quit();
            cx.quit();
            return;
        }
        let automatic = super::prefs::choices().updates;
        cx.spawn(async move |cx| {
            cx.background_executor()
                .spawn(async move { crate::update::pursue(crate::update::Policy::Now { automatic }) })
                .await;
            let _ = cx.update(|cx| settings::note_changed(cx));
        })
        .detach();
    });
    cx.on_action(move |_: &KeyboardShortcuts, cx| if unlocked() { settings::open(settings::Section::Shortcuts, cx) });
    cx.on_action(move |_: &ShowLogs, cx| if unlocked() { super::super::logs::open(cx) });
}

impl Shell {
    /// Sets the menu bar again when what its names depend on changed. A compare when nothing did.
    pub(in crate::gui) fn refresh_menus(&self, cx: &mut gpui::Context<Self>) {
        let places: Vec<(String, usize)> = self
            .places()
            .into_iter()
            .enumerate()
            .map(|(ix, mode)| {
                let name = match &mode {
                    Mode::Inbox => "Inbox".to_owned(),
                    Mode::People => "People".to_owned(),
                    Mode::Network(network) => network.label().to_owned(),
                    Mode::Space(key) => self.spaces.iter().find(|s| &s.key == key).map_or_else(|| key.id.clone(), |s| s.name.clone()),
                };
                (name, ix)
            })
            .collect();
        let open = self.open.as_ref().map(|key| key.network);
        let signature = format!("{places:?}{open:?}{}", crate::update::menu_label());
        if *self.menus_set.borrow() == signature {
            return;
        }
        self.menus_set.replace(signature);
        cx.set_menus(menus(&places, open, crate::update::menu_label()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cmd_w_closes_a_pop_out_and_leaves_the_main_window_to_the_app() {
        assert!(is_secondary(Some(1), 2), "a pop-out in front is closed alone");
        assert!(!is_secondary(Some(1), 1), "the main window follows the app's close rules");
        assert!(!is_secondary(None, 2), "with no main window known, nothing is closed alone");
        assert_eq!(prove_popout_close(), Ok(()));
    }

    #[test]
    fn the_bar_has_every_menu_and_names_the_open_network() {
        let places = vec![("Inbox".to_owned(), 0), ("People".to_owned(), 1), ("Discord".to_owned(), 2), ("Moss & Lichen".to_owned(), 3)];
        let bar = menus(&places, Some(Network::Slack), "Check for Updates…");
        let names: Vec<&str> = bar.iter().map(|menu| menu.name.as_ref()).collect();
        assert_eq!(names, ["tinyclient", "File", "Edit", "View", "Conversation", "Window", "Help"]);
        let items = |menu: &Menu| -> Vec<String> {
            fn walk(item: &MenuItem, names: &mut Vec<String>) {
                match item {
                    MenuItem::Action { name, .. } => names.push(name.to_string()),
                    MenuItem::Submenu(menu) => menu.items.iter().for_each(|item| walk(item, names)),
                    _ => {}
                }
            }
            let mut names = Vec::new();
            menu.items.iter().for_each(|item| walk(item, &mut names));
            names
        };
        assert!(items(&bar[4]).contains(&"Open in Slack".to_owned()));
        // The rail's places after Inbox and People, in its order; no second Inbox.
        assert_eq!(items(&bar[3])[..4], ["Inbox", "People", "Discord", "Moss & Lichen"]);
        assert!(items(&bar[1]).contains(&"Close Window".to_owned()));
        // Find's two searches work: their pane and keys are built.
        assert!(items(&bar[2]).contains(&"Search in Conversation".to_owned()));
        assert!(items(&bar[2]).contains(&"Search Everywhere".to_owned()));
        // Nothing is offered that does nothing.
        let all: Vec<String> = bar.iter().flat_map(items).collect();
        for dead in ["Release Notes", "Report a Problem…", "Mark as Unread", "Copy Link"] {
            assert!(!all.contains(&dead.to_owned()), "{dead} is offered");
        }
        assert!(all.contains(&"Check for Updates…".to_owned()));
        assert!(all.contains(&"Settings…".to_owned()) && all.contains(&"About tinyclient".to_owned()));
        let tg_bar = menus(&places, Some(Network::Telegram), "Check for Updates…");
        assert!(items(&tg_bar[4]).contains(&"Open chat in Telegram".to_owned()));
    }
}
