//! Calls in the shell (`docs/design/07-calls.md`): the header pill that starts, leaves or hands
//! off a call, and the dock at the bottom of the sidebar that is every state of one. The dock is
//! in `dock`, its device menu in `devices`, who is in the call in `people`.
//!
//! Nothing here talks to chatd on the main thread, and nothing is drawn as "in a call" before
//! chatd says `Joined`.

mod devices;
pub(super) mod dock;
pub(in crate::gui) mod health;
mod people;
mod permission;
pub(crate) mod phone;
pub(in crate::gui) mod popout;
pub(in crate::gui) mod security;
pub(in crate::gui) mod share_hud;
#[cfg(feature = "gui-shot")]
mod shot;
pub(in crate::gui) mod discord_ux;
pub(in crate::gui) mod stage;
pub(super) mod telegram;
pub(in crate::gui) mod view;

// The platform's side of a phone call: the mobile layer routes these (`phone::hooks`).
#[allow(unused_imports)]
pub(crate) use phone::hooks::{
    note_permission, open_system_settings, route_audio, route_flip, route_system_settings, Permission, Route,
};

#[allow(unused_imports)]
pub(super) use people::occupants;
pub(super) use people::ringed;

use super::components::{glyph, menu_item, menu_label, menu_separator, network_icon, slider, tip};
use super::state::{Shell, Snapshot};
use super::theme::{self, Type};
use crate::client::ask;
use gpui::{
    canvas, div, prelude::*, px, Action, AnyElement, App, Bounds, ClickEvent, Context, Div, Entity,
    FontWeight, Global, KeyBinding, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent,
    Pixels, Rgba, SharedString, Stateful, Svg, Task, WeakEntity, Window,
};
use protocol::settings::MUTED_TALK;
use protocol::{
    AccountKey, Call, CallFailure, CallState, CallSupport, Change, Content, ConversationKind,
    Direction, Key, MediaFile, Network, Occupants, PictureKind, Request, Response,
};
use std::cell::{OnceCell, RefCell};
use std::collections::HashMap;
use std::mem::{discriminant, Discriminant};
use std::rc::Rc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

gpui::actions!(call, [ToggleMute, ToggleDeafen, Leave, Accept, Decline, Jump, TogglePopout]);

/// The call shortcuts of 07 §2. None of them is taken by `02-layout-navigation.md`, the text
/// input or the window. They are bound the first time a call view is drawn (`ensure_keys`), so
/// nothing outside this file has to call this.
pub(super) fn bind_keys(cx: &mut App) {
    macro_rules! bind {
        ($id:literal, $action:expr) => {
            for chord in super::keymap::chords($id) {
                cx.bind_keys([KeyBinding::new(&chord, $action, None)]);
            }
        };
    }
    bind!("mute", ToggleMute);
    bind!("deafen", ToggleDeafen);
    bind!("leave-call", Leave);
    bind!("accept", Accept);
    bind!("decline", Decline);
    bind!("go-to-call", Jump);
    bind!("popout-call", TogglePopout);
}

/// Set once the shortcuts are bound and their handlers registered.
struct Bound;

impl Global for Bound {}

fn on<A: Action>(cx: &mut App, shell: &WeakEntity<Shell>, act: fn(&mut Shell, &mut Context<Shell>)) {
    let shell = shell.clone();
    cx.on_action(move |_: &A, cx| {
        let _ = shell.update(cx, act);
    });
}

/// Binds the shortcuts and points them at this shell. Does it once.
fn ensure_keys(cx: &mut Context<Shell>) {
    if cx.has_global::<Bound>() {
        return;
    }
    cx.set_global(Bound);
    bind_keys(cx);
    let shell = cx.weak_entity();
    on::<ToggleMute>(cx, &shell, Shell::call_mute);
    on::<ToggleDeafen>(cx, &shell, Shell::call_deafen);
    on::<Leave>(cx, &shell, Shell::call_leave);
    on::<Accept>(cx, &shell, Shell::call_accept);
    on::<Decline>(cx, &shell, Shell::call_decline);
    on::<Jump>(cx, &shell, Shell::call_jump);
    on::<TogglePopout>(cx, &shell, Shell::call_toggle_popout);
}

fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

/// The popover open above the dock or call stage bar.
#[derive(Clone, PartialEq, Eq, Debug)]
pub(super) enum Menu {
    /// Compact call options hub (device summaries, 1:1 volume, test, settings).
    Devices,
    /// Focused microphone / input device picker with live input meter.
    Input { from_hub: bool },
    /// Focused speaker / output device picker with live output meter and Test speakers.
    Output { from_hub: bool },
    /// Focused camera picker (hot-swap while camera is on, or entered from `Devices`).
    Camera { from_hub: bool },
    /// Camera picker and live preview before turning the camera on.
    CameraPreview,
    People,
    /// Add friends to a Discord 1:1 or group DM call.
    AddPeople,
    /// How the call is protected (`security`).
    Security,
    /// Per-person volume and local mute for someone in any call.
    Person { account: AccountKey, user_id: String, name: String },
    /// Telegram group video chat actions (invite, links, rename, join-muted, switch identity).
    TelegramCall,
    /// Discord soundboard for the joined voice channel.
    Soundboard,
}

impl Menu {
    /// Menus that display live audio levels (or the mobile Devices sheet) and request `Meter`.
    pub(super) fn metered(&self) -> bool {
        matches!(self, Menu::Devices | Menu::Input { .. } | Menu::Output { .. } | Menu::CameraPreview)
    }

    /// True when `self` and `other` represent the same popover kind regardless of `from_hub`.
    pub(super) fn same_kind(&self, other: &Self) -> bool {
        match (self, other) {
            (Menu::Input { .. }, Menu::Input { .. })
            | (Menu::Output { .. }, Menu::Output { .. })
            | (Menu::Camera { .. }, Menu::Camera { .. }) => true,
            _ => self == other,
        }
    }
}

/// The lab's `call-device-ux` proof: verifies focused device picker routing, active device
/// summaries (including disconnected warnings), metering coverage, and non-duplicated dock modes.
pub(in crate::gui) fn prove_call_device_ux() -> Result<(), &'static str> {
    use protocol::settings::DeviceChoice;
    use protocol::{AudioDevice, CameraSource};

    // 1. Sidebar dock collapses to CompactStage while the main-pane stage bar is visible, avoiding
    //    duplicate mute/deafen/share/camera/options buttons, and restores Full when browsing chat.
    if dock::dock_mode(false, false, true) != dock::DockMode::CompactStage {
        return Err("call dock did not collapse while the call stage bar is visible");
    }
    if dock::dock_mode(false, false, false) != dock::DockMode::Full {
        return Err("call dock did not show full controls while browsing away from the call stage");
    }
    if dock::dock_mode(true, true, true) != dock::DockMode::CompactTiny {
        return Err("Tiny room dock did not stay compact above the Tiny user panel");
    }
    if dock::dock_mode(true, false, false) != dock::DockMode::Full {
        return Err("Tiny room dock did not restore full controls when Tiny user panel is hidden");
    }

    // 2. Stuck device notices open the focused Microphone or Speaker picker directly instead of
    //    dumping all devices into one giant menu.
    if devices::stuck_device_menu("Microphone (HyperX SoloCast 2) isn't connected.") != (Menu::Input { from_hub: false }) {
        return Err("microphone notice did not route to focused Input picker");
    }
    if devices::stuck_device_menu("Speaker (Headset Earphone) is silent.") != (Menu::Output { from_hub: false }) {
        return Err("speaker notice did not route to focused Output picker");
    }
    if !(Menu::Input { from_hub: false }).metered() || !(Menu::Output { from_hub: true }).metered() {
        return Err("focused Input/Output pickers did not enable audio metering");
    }
    if !(Menu::Input { from_hub: false }).same_kind(&Menu::Input { from_hub: true }) {
        return Err("same_kind did not match Input menu across hub/direct entry");
    }

    // 3. Compact Call Options hub resolves active device summaries and flags disconnected devices.
    let listed = vec![
        AudioDevice { id: "lyra".into(), name: "Microphone (Lyra-CAM-Audio_36HW)".into(), auto: true, default: true, is_virtual: false },
    ];
    let missing = DeviceChoice::device("Microphone (HyperX SoloCast 2)", "hyperx");
    let (summary, warn) = devices::active_device_summary(&missing, &listed, "lyra");
    if !warn || !summary.contains("not connected") {
        return Err("disconnected chosen device was not flagged in compact hub summary");
    }
    let cams = vec![CameraSource { id: "cam-1".into(), name: "Lyra-CAM_36HW".into(), thumbnail: String::new() }];
    let (cam_summary, cam_warn) = devices::active_camera_summary(&DeviceChoice::Auto, &cams, "cam-1");
    if cam_warn || cam_summary != "Lyra-CAM_36HW" {
        return Err("active camera summary did not resolve the default camera");
    }
    Ok(())
}

/// The lab's `stream-popouts` proof: each person's screen and camera is a separate pop-out
/// target, popped streams keep their decoder subscriptions, only a watched share auto-pops out,
/// and each kind remembers its own frame size and place.
pub(in crate::gui) fn prove_stream_popouts() -> Result<(), &'static str> {
    use protocol::{
        Content, Direction, Participant, PictureKind, VideoStream, WatchSize, WatchSource,
    };

    // 1. Targets tell two people apart, and a person's share apart from their camera, remote
    //    from local. Share sorts before camera; local targets sort after remote ones.
    let ada_share = popout::PopoutTarget::remote("ada", PictureKind::Share);
    let ada_camera = popout::PopoutTarget::remote("ada", PictureKind::Camera);
    let bea_share = popout::PopoutTarget::remote("bea", PictureKind::Share);
    let my_share = popout::PopoutTarget::local(PictureKind::Share);
    let my_camera = popout::PopoutTarget::local(PictureKind::Camera);
    if ada_share == ada_camera
        || ada_share == bea_share
        || my_share == my_camera
        || my_share == ada_share
    {
        return Err("pop-out targets did not separate user, kind and local streams");
    }
    let mut targets = vec![my_camera.clone(), bea_share.clone(), ada_camera.clone(), my_share.clone(), ada_share.clone()];
    targets.sort();
    if targets != vec![ada_share.clone(), ada_camera.clone(), bea_share.clone(), my_share.clone(), my_camera.clone()] {
        return Err("pop-out targets did not sort share before camera and locals last");
    }

    // 2. Only a watched share auto-pops out on blur; a camera never does.
    let mut call = bare_call(
        Key { network: Network::Tiny, account: "me".into(), id: "lounge".into() },
        CallState::Joined,
        false,
        false,
    );
    call.participants = vec![
        Participant { id: "ada".into(), name: "Ada".into(), sharing: true, camera: true, ..Default::default() },
        Participant { id: "bea".into(), name: "Bea".into(), camera: true, ..Default::default() },
    ];
    if popout::auto_popout_target(Some(&call), None, None).is_some() {
        return Err("a Tiny call with no watched share auto-popped out");
    }
    call.video.push(VideoStream { direction: Direction::Decode, content: Content::Share, source: "ada".into() });
    if popout::auto_popout_target(Some(&call), Some("ada"), Some("bea")) != Some(ada_share.clone()) {
        return Err("a watched Tiny share did not auto-pop out");
    }
    if popout::auto_popout_target(Some(&call), Some("bea"), None).is_some() {
        return Err("a non-sharing participant auto-popped out");
    }
    call.deafened = true;
    if popout::auto_popout_target(Some(&call), Some("ada"), None).is_some() {
        return Err("a deafened Tiny call auto-popped out");
    }
    call.deafened = false;
    call.conversation.network = Network::Discord;
    call.video.clear();
    call.pictures = vec![protocol::CallPicture {
        path: "/tmp/ada.jpg".into(),
        width: 1280,
        height: 720,
        generation: 1,
        user_id: "ada".into(),
        kind: PictureKind::Camera,
    }];
    if popout::auto_popout_target(Some(&call), None, Some("ada")).is_some() {
        return Err("a camera-only Discord call auto-popped out");
    }
    call.pictures[0].kind = PictureKind::Share;
    if popout::auto_popout_target(Some(&call), None, Some("ada")) != Some(ada_share.clone()) {
        return Err("a Discord share did not auto-pop out");
    }

    // 3. Popped streams keep their subscriptions ahead of ordinary layout tiles, and stay
    //    subscribed even when the user stopped explicitly watching the share.
    call.conversation.network = Network::Tiny;
    let popped = vec![
        popout::PopoutTarget::remote("bea", PictureKind::Camera),
        ada_share.clone(),
        my_share.clone(),
        popout::PopoutTarget::remote("nobody", PictureKind::Share),
    ];
    let tiny = desired_watch_sources(&call, None, None, &popped, 4);
    let want_large = |source: &WatchSource, id: &str, kind: PictureKind| {
        source.user_id == id && source.kind == kind && source.size == WatchSize::Large
    };
    if tiny.first().is_none_or(|s| !want_large(s, "ada", PictureKind::Share)) {
        return Err("a popped Tiny share did not hold the first watch slot");
    }
    if !tiny.iter().any(|s| s.user_id == "bea" && s.kind == PictureKind::Camera && s.size == WatchSize::Small) {
        return Err("a popped Tiny camera lost its subscription");
    }
    if tiny.iter().any(|s| s.user_id == "nobody") {
        return Err("a popped Tiny stream subscribed to an inactive target");
    }
    call.participants[0].camera = false;
    let no_camera = desired_watch_sources(&call, None, None, &[ada_share.clone()], 4);
    if no_camera.iter().any(|s| s.user_id == "ada" && s.kind == PictureKind::Camera) {
        return Err("a popped Tiny share watched a camera that is off");
    }
    call.participants[0].camera = true;

    call.conversation.network = Network::Discord;
    call.participants = vec![
        Participant { id: "ada".into(), name: "Ada".into(), sharing: true, camera: true, ..Default::default() },
        Participant { id: "bea".into(), name: "Bea".into(), sharing: true, camera: true, ..Default::default() },
    ];
    let popped_discord = vec![
        popout::PopoutTarget::remote("ada", PictureKind::Share),
        popout::PopoutTarget::remote("bea", PictureKind::Camera),
    ];
    let discord = desired_discord_watch_sources(&call, None, &[], &popped_discord, 4);
    if discord.first().is_none_or(|s| !want_large(s, "ada", PictureKind::Share)) {
        return Err("a popped Discord share did not take the Large slot");
    }
    if !discord.iter().any(|s| s.user_id == "bea" && s.kind == PictureKind::Camera) {
        return Err("a popped Discord camera lost its subscription");
    }
    if discord.iter().any(|s| s.user_id == "bea" && s.kind == PictureKind::Share) {
        return Err("a popped Discord camera kept an unwatched share alive");
    }

    // 4. Each kind remembers its own pop-out frame; a legacy frame seeds both kinds without
    //    overriding a newer per-kind value.
    let mut prefs = super::app::prefs::Prefs::default();
    prefs.call_popout_share_frame = Some((1400., 760., 480., 270.));
    prefs.call_popout_camera_frame = Some((900., 600., 368., 207.));
    let parsed = super::app::prefs::parse(&super::app::prefs::write(&prefs));
    if parsed.call_popout_share_frame != prefs.call_popout_share_frame
        || parsed.call_popout_camera_frame != prefs.call_popout_camera_frame
    {
        return Err("per-kind pop-out frames did not survive a prefs round-trip");
    }
    let legacy = super::app::prefs::parse("call_popout_frame\t1400\t760\t368\t207\n");
    if legacy.call_popout_share_frame != Some((1400., 760., 368., 207.))
        || legacy.call_popout_camera_frame != Some((1400., 760., 368., 207.))
    {
        return Err("a legacy pop-out frame did not seed both stream kinds");
    }
    let mixed = super::app::prefs::parse(
        "call_popout_frame\t1400\t760\t368\t207\ncall_popout_share_frame\t100\t120\t480\t270\n",
    );
    if mixed.call_popout_share_frame != Some((100., 120., 480., 270.))
        || mixed.call_popout_camera_frame != Some((1400., 760., 368., 207.))
    {
        return Err("a legacy pop-out frame overrode a newer per-kind frame");
    }
    let written = super::app::prefs::write(&mixed);
    if written.contains("\ncall_popout_frame\t") {
        return Err("prefs still wrote the legacy single pop-out frame");
    }
    Ok(())
}

/// What a counter in the dock is counting.
#[derive(Clone, PartialEq, Eq)]
enum Counting {
    Ring,
    Connect,
    Joined,
    /// Counts up: how long the call has been reconnecting.
    Recover,
}

/// The one number in the dock that moves: how long the call has rung, run or been reconnecting.
/// It is its own entity so a tick is this text's and nobody else's, and it holds the one timer.
/// The timer stops by itself a second after the text was last drawn.
#[derive(Default)]
pub(super) struct Counter {
    what: Option<(Counting, Key)>,
    /// Unix seconds the count starts from.
    base: i64,
    /// Drawn since the last tick.
    seen: bool,
    tick: Option<Task<()>>,
}

impl Counter {
    /// Says what to count. A ring, a join and a reconnect count from `since`, when the shell
    /// first saw that state, so every counter of one call says the same.
    fn follow(&mut self, what: Option<(Counting, Key)>, joined: i64, since: i64, cx: &mut Context<Self>) {
        if self.what != what {
            let from_join = matches!(what, Some((Counting::Joined, _))) && joined > 0;
            // The fabricated calls of `--shot` also give a ring a start, to draw `0:12`.
            let from_join = from_join || (cfg!(feature = "gui-shot") && joined > 0);
            self.base = if from_join { joined } else { since };
            self.what = what;
            cx.notify();
        }
        if self.what.is_none() {
            self.tick = None;
        } else if self.tick.is_none() {
            self.seen = true;
            self.tick = Some(cx.spawn(async move |this, cx| loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                let shown = this.update(cx, |this, cx| {
                    let shown = std::mem::take(&mut this.seen) && this.what.is_some();
                    if shown {
                        cx.notify();
                    }
                    shown
                });
                if !matches!(shown, Ok(true)) {
                    let _ = this.update(cx, |this, _| drop(this.tick.take()));
                    break;
                }
            }));
        }
    }
}

impl Render for Counter {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        self.seen = true;
        let seconds = (now() - self.base).max(0);
        let clock = |seconds: i64| match seconds / 3600 {
            0 => format!("{}:{:02}", seconds / 60, seconds % 60),
            hours => format!("{hours}:{:02}:{:02}", seconds / 60 % 60, seconds % 60),
        };
        div().flex_none().child(clock(seconds))
    }
}

/// How long "Call ended" and "Now using ..." stay.
const BRIEFLY: Duration = Duration::from_secs(4);
/// A room change this soon after a join was asked for here is that join, not a move.
const MOVE_ASKED: Duration = Duration::from_secs(10);
/// How often the meter is asked for again while muted, should something have turned it off.
const METER_AGAIN: Duration = Duration::from_secs(2);
/// The call went from one room of a Tiny server, or one Discord voice channel, to another of the same account.
fn moved(from: &Key, to: &Key) -> bool {
    from != to && from.network == to.network && from.account == to.account && matches!(from.network, Network::Tiny | Network::Discord)
}

/// Turns the call's microphone meter on or off. Nothing is shown if it is refused.
fn meter(on: bool, cx: &mut Context<Shell>) {
    cx.background_executor()
        .spawn(async move {
            let _ = ask(&Request::Media(protocol::MediaRequest::Meter { on }));
        })
        .detach();
}

/// A call that was up, as it was when last heard of: what "Call ended" is written from.
struct Was {
    conversation: Key,
    subject: Subject,
    joined: i64,
    /// The microphone it was using.
    input: String,
    /// Someone else was in it at some point, so being alone now means they left.
    peer: Option<String>,
}

/// The other side ended the call. Shown for a few seconds, or until dismissed.
pub(super) struct Ended {
    pub conversation: Key,
    pub subject: Subject,
    /// How long the call ran, in seconds.
    pub seconds: i64,
}

/// Issue chips offered for ratings below five stars (Telegram call rating, #447).
pub(super) const CALL_RATING_REASONS: &[&str] = &[
    "Echo",
    "Noise",
    "Interruptions",
    "Distorted speech",
    "Silence",
    "Dropped",
];

/// How long an untouched post-call rating card stays in the dock before going away on its own.
const RATING_IDLE: Duration = Duration::from_secs(45);

/// Post-call rating card shown in the dock when Telegram asks (`need_rating`) or when the user
/// clicks Rate on a finished call's row. Never blocks starting the next call.
pub(super) struct CallRatingCard {
    pub prompt: protocol::CallRatingPrompt,
    pub title: String,
    pub user_initiative: bool,
    pub stars: u8,
    pub reasons: Vec<&'static str>,
    pub comment_input: Entity<super::input::TextInput>,
    pub sending: bool,
    pub error: Option<String>,
}

/// A call to start once the user agrees to leave the one that is up.
#[derive(Clone)]
pub(super) struct Confirm {
    pub conversation: Key,
    pub title: String,
    /// The call to start is a ring to answer, not one to place.
    pub answer: bool,
}

/// What the call views keep between frames, beyond the call itself (`Snapshot::call`).
#[derive(Default)]
pub struct State {
    /// Per-source frames for multi-stream video receive, keyed by `(user_id, kind)`.
    pub(in crate::gui) feeds: HashMap<(String, protocol::PictureKind), super::tiny::feed::Feed<std::sync::Arc<gpui::RenderImage>>>,
    /// The frames of my own camera, for my tile.
    pub(in crate::gui) self_feed: super::tiny::feed::Feed<std::sync::Arc<gpui::RenderImage>>,
    /// The frames of my own share, for my stream's tile and the stage.
    pub(in crate::gui) screen_feed: super::tiny::feed::Feed<std::sync::Arc<gpui::RenderImage>>,
    /// Made the first time the dock is drawn.
    counter: OnceCell<Entity<Counter>>,
    /// The same count, for a Tiny channel's stage: a second text, ticking on its own.
    stage_counter: OnceCell<Entity<Counter>>,
    /// The same count again, for the phone's call screen and its call bar (one shows at a time).
    phone_counter: OnceCell<Entity<Counter>>,
    /// What the phone's call screen keeps: minimised or not, its page and sheets, the camera tile.
    pub(in crate::gui) phone: phone::State,
    /// Sounds listed for the open soundboard, and which conversation they were listed for.
    pub(in crate::gui) sounds: Vec<protocol::SoundboardSound>,
    sound_for: Option<Key>,
    sound_loading: bool,
    /// The soundboard's search field, made the first time the grid is drawn.
    sound_query: OnceCell<Entity<super::input::TextInput>>,
    /// Talking while muted: what the meter heard, and the redraw that takes the pill away.
    muted_talk: health::MutedTalk,
    muted_talk_task: Option<Task<()>>,
    /// The meter was turned on here to hear talking while muted (not by the device menu), and
    /// when it was last asked for.
    metering: Option<Instant>,
    /// When a call or join was last asked for here.
    asked: Option<Instant>,
    /// The call whose joining was chimed: a move or a reconnect does not chime it again.
    cued: Option<Key>,
    menu: Option<Menu>,
    /// Which security indicator opened `Menu::Security`: the panel opens beside it.
    security_at: security::Place,
    /// Captured window bounds for placing call popovers through `components::place::placed`.
    pub(super) dock_bounds: Rc<std::cell::Cell<Option<Bounds<Pixels>>>>,
    pub(super) bar_bounds: Rc<std::cell::Cell<Option<Bounds<Pixels>>>>,
    pub(super) security_bounds: [Rc<std::cell::Cell<Option<Bounds<Pixels>>>>; 3],
    /// Whether the security panel's "More about this call" disclosure is open.
    security_more: bool,
    /// When a click outside closed the menu, so the same click on its button does not reopen it.
    menu_closed: Option<Instant>,
    /// What mediad last said is not as chosen (`Call::device_notice`), so a new one is shown.
    device_notice: Option<String>,
    /// The move sentence already toasted (`Call::move_notice`).
    move_said: Option<String>,
    /// The group this window already opened because the call moved there.
    followed: Option<Key>,
    /// Whether I was muted when I deafened, to go back to on undeafen.
    mute_before_deafen: Option<bool>,
    /// What chatd or the adapter said about the last thing asked of the call.
    error: Option<String>,
    /// The call and state `error` is about; it goes when either changes.
    last: Option<(Key, Discriminant<CallState>)>,
    /// Unix seconds `last` began: where a ring, a connect or a reconnect counts from.
    since: i64,
    was: Option<Was>,
    /// Leaving was asked for here, so the call going away is not the other side ending it.
    leaving: bool,
    ended: Option<Ended>,
    /// Post-call rating prompt (`Change::CallRating`) or user-initiated row rating.
    pub(super) rating: Option<CallRatingCard>,
    /// Auto-dismisses an untouched `rating` card after [`RATING_IDLE`].
    rating_timer: Option<Task<()>>,
    /// Active Telegram group video chat modal dialog (join-as, start confirm, end choice, etc.).
    pub(super) telegram_modal: Option<telegram::TelegramModal>,
    confirm: Option<Confirm>,
    /// A call that could not be asked for at all: the microphone is not allowed. Drawn as any
    /// failed call is, and gone when dismissed or when the next call starts.
    local: Option<Call>,
    /// The call just asked for (a join, an answer) while chatd has not yet said anything about
    /// it: drawn as Connecting at once, and gone when chatd's own word arrives or the ask is
    /// answered. Never acted on: mute, stats and the like speak only to chatd's call.
    pub(in crate::gui) connecting: Option<Call>,
    /// "Now using ...", after the system moved the call to another device; or why a device in
    /// use is not the one chosen, or is not working (`Call::device_notice`).
    notice: Option<String>,
    /// Clears `ended` or `notice` when its few seconds are up.
    brief: Option<Task<()>>,
    /// Per-person volume and local mute, keyed by `(AccountKey, user_id)` so it works in any call
    /// regardless of which server page is open.
    pub(in crate::gui) gains: HashMap<(AccountKey, String), (u16, bool)>,
    /// Per-slider track bounds keyed by `(AccountKey, user_id)`, and whose volume is being dragged.
    pub(in crate::gui) sliders: Rc<RefCell<HashMap<(AccountKey, String), Bounds<Pixels>>>>,
    pub(in crate::gui) sliding: Option<(AccountKey, String)>,
    /// Whether the Discord focused-stream volume popover is expanded.
    pub(in crate::gui) stream_volume_open: bool,
    /// A screen subscription survives switching between the grid and a pinned face. Clearing
    /// it stops only that screen, even if the presenter also has a live camera.
    pub(in crate::gui) tiny_watched_share: Option<String>,
    /// Magnification is local to the focused presentation, never the outgoing screen.
    zoom_share: bool,
    /// The Discord participant whose camera we last asked mediad to paint (`MediaRequest::Speaker`),
    /// and when we switched to them (for 800 ms speaker debounce).
    pub(in crate::gui) discord_speaker: Option<(String, Instant)>,
    /// When the user asked to watch a specific stream, so the tile can escalate past "Connecting…"
    /// at 3 s and 10 s without waiting for a frame to arrive.
    pub(in crate::gui) watch_asked: Option<(String, Instant)>,
    watch_timer: Option<Task<()>>,
    /// The call whose full call view has the main pane (`gui/call/view.rs`).
    pub(in crate::gui) view: Option<Key>,
    /// The call whose stage the user closed. It stays closed until a new call starts or they
    /// choose Show call, and goes when the call ends or moves to another conversation.
    pub(super) stage_dismissed_for: Option<Key>,
    /// Explicit grid choice for this call. A new share must not steal the stage.
    pub(in crate::gui) grid_choice_for: Option<Key>,
    /// The person drawn large, or the stream filling the stage, pinned by a click on its tile.
    pub(in crate::gui) focus: Option<stage::Focus>,
    /// Where the people go while a stream fills the stage.
    pub(in crate::gui) strip: stage::Strip,
    /// The focused stream has the whole window. True when the window was made full screen for
    /// it, and so goes back when it ends.
    pub(in crate::gui) full: Option<bool>,
    /// True once the user has turned their camera on at least once in this session.
    pub(in crate::gui) camera_used: bool,
    /// The active remote sharer we last saw in this call, so dismissing the notice strip holds
    /// until they stop sharing and someone starts again.
    pub(super) sharer: Option<String>,
    /// The sharer currently offered on the dock's notice strip (cleared on Watch, dismiss, stop,
    /// or call end).
    pub(super) share_prompt: Option<String>,
    /// Last multi-stream watch list the server accepted for this call.
    pub(in crate::gui) watched: Vec<protocol::WatchSource>,
    /// Discord Go Live sharer user IDs the user explicitly toggled Watch on (multi-stream).
    pub(in crate::gui) discord_watched_shares: Vec<String>,
    /// The list in flight. It is not applied until chatd says ok.
    watch_pending: Option<Vec<protocol::WatchSource>>,
    /// Bumped when the call changes, so a late answer cannot apply.
    watch_epoch: u64,
    /// Distinguishes the initial automatic SFU slot from an acknowledged empty subscription.
    watch_sent: bool,
    /// A refused list, and when the next picture frame may ask for it again. A click clears it.
    watch_again: Option<(Vec<protocol::WatchSource>, Instant)>,
    pub(super) telegram_noise_suppression: Option<bool>,
    /// Always-on-top pop-out windows, one per stream (`#267`). While a target is present, only
    /// that exact stream's place in the main window shows a placeholder.
    pub(in crate::gui) popouts: HashMap<popout::PopoutTarget, gpui::WindowHandle<popout::CallPopout>>,
    /// Remembered `(x, y, width, height)` per stream kind, persisted in `shell.prefs`.
    pub(in crate::gui) popout_frames: HashMap<PictureKind, (f32, f32, f32, f32)>,
    /// Remembered height (in screen points) for the resizable in-chat call video pane.
    pub(in crate::gui) picture_height: Option<f32>,
    /// Whether the in-chat call video pane is collapsed to its compact bar.
    pub(in crate::gui) picture_collapsed: bool,
    /// When both a peer video and a local self-view are active, swaps which one fills the main
    /// in-chat / dock video box and which sits in the PiP corner.
    pub(in crate::gui) picture_swap: bool,
    /// Last painted bounds of the in-chat call video box, used for vertical drag-resizing.
    pub(in crate::gui) picture_bounds: Rc<std::cell::Cell<Option<Bounds<Pixels>>>>,
    /// Always-on-top floating HUD overlay showing who is watching our active screen share.
    pub(in crate::gui) share_hud: Option<gpui::WindowHandle<share_hud::ShareHud>>,
    /// Remembered `(x, y)` position for the floating screen-share HUD during this session.
    pub(in crate::gui) share_hud_pos: Option<(f32, f32)>,
    /// User closed the share HUD for the current share session; resets when sharing stops.
    pub(in crate::gui) share_hud_dismissed: bool,
    /// Previous viewers snapshot while sharing, for detecting join/leave flash banners.
    share_hud_viewers: Vec<protocol::Participant>,
    /// Transient "Alex is watching" / "Maya stopped watching" banner shown on the share HUD.
    share_hud_activity: Option<share_hud::ViewerActivity>,
    /// Clears `share_hud_activity` and refreshes the HUD when its display window expires.
    share_hud_flash_timer: Option<Task<()>>,
}

/// Snapshot of the active call and its already-decoded frames for [`popout::CallPopout`].
pub(super) struct PopoutSnapshot {
    pub title: String,
    pub muted: bool,
    pub camera_on: bool,
    pub share_on: bool,
    pub can_pictures: bool,
    pub main_frame: Option<std::sync::Arc<gpui::RenderImage>>,
    pub speaker_name: String,
    pub speaker_speaking: bool,
    pub speaker_avatar: Option<std::path::PathBuf>,
    pub live_badge: bool,
}

const DISCORD_SPEAKER_DEBOUNCE: Duration = Duration::from_millis(800);
/// How long a refused watch list waits before the next picture frame may ask again.
const WATCH_AGAIN: Duration = Duration::from_secs(2);

/// Default, minimum, and collapsed heights (in screen points) for the resizable in-chat call video
/// pane shown when "Show chat" is active during a call with live video.
pub(in crate::gui) const CALL_PICTURE_DEFAULT: f32 = 320.;
pub(in crate::gui) const CALL_PICTURE_MIN: f32 = 160.;
const CALL_PICTURE_COLLAPSED: f32 = 40.;
const DOCK_PICTURE_MIN: f32 = 140.;
const DOCK_PICTURE_MAX: f32 = 210.;

/// Clamps the in-chat call video pane height so chat messages and composer always remain usable.
pub(in crate::gui) fn clamp_call_picture_height(height: f32, viewport_h: f32) -> f32 {
    let max_h = if viewport_h > 0. {
        (viewport_h * 0.72).floor().max(CALL_PICTURE_MIN)
    } else {
        720.
    };
    height.clamp(CALL_PICTURE_MIN, max_h)
}

/// Computes the ideal height for the compact sidebar dock video preview from the sidebar width
/// and the live frame's aspect ratio (defaulting to 16:9), so a camera or screen share fills the
/// card cleanly without awkward letterboxing or vertical clipping.
pub(in crate::gui) fn dock_picture_height(sidebar_width: f32, frame_size: Option<(u32, u32)>) -> f32 {
    let box_w = (sidebar_width - 16.).max(160.);
    let ratio = frame_size
        .filter(|&(w, h)| w > 0 && h > 0)
        .map(|(w, h)| (w as f32 / h as f32).clamp(4. / 3., 21. / 9.))
        .unwrap_or(16. / 9.);
    (box_w / ratio).round().clamp(DOCK_PICTURE_MIN, DOCK_PICTURE_MAX)
}

/// Paints a decoded video frame fitted inside its parent's exact bounds.
///
/// `gpui::img` attaches the frame's intrinsic `aspect_ratio` to its Taffy leaf style, which causes
/// Taffy's `compute_leaf_layout` to expand the element's height to `width / aspect_ratio` whenever
/// the container is wider than the frame — pushing the bottom of the picture past `overflow_hidden`.
/// Painting via `canvas` keeps the element sized strictly to its container and applies `ObjectFit`
/// accurately with zero clipping.
pub(super) fn video_frame(
    frame: std::sync::Arc<gpui::RenderImage>,
    fit: gpui::ObjectFit,
) -> AnyElement {
    paint_video(frame, fit, false)
}

/// Pan the overflowing axis from edge to edge as the pointer crosses the viewport.
/// A letterboxed axis that still fits after magnification stays centered.
fn zoom_origin(room: f32, drawn: f32, pointer: f32) -> f32 {
    let free = room - drawn;
    if free >= 0. || room <= 0. {
        free / 2.
    } else {
        free * (pointer / room).clamp(0., 1.)
    }
}

fn paint_video(frame: std::sync::Arc<gpui::RenderImage>, fit: gpui::ObjectFit, zoom: bool) -> AnyElement {
    canvas(
        |_, _, _| (),
        move |bounds, (), window, _| {
            if frame.frame_count() == 0
                || bounds.size.width <= px(0.)
                || bounds.size.height <= px(0.)
            {
                return;
            }
            let mut fitted = fit.get_bounds(bounds, frame.size(0));
            if zoom {
                let at = window.mouse_position();
                let anchor = if bounds.contains(&at) { at } else { bounds.center() };
                let axis = |start: gpui::Pixels, room: gpui::Pixels, drawn: gpui::Pixels, pointer: gpui::Pixels| {
                    start + px(zoom_origin(room.into(), drawn.into(), (pointer - start).into()))
                };
                fitted.size.width = fitted.size.width * 2.;
                fitted.size.height = fitted.size.height * 2.;
                fitted.origin.x = axis(bounds.origin.x, bounds.size.width, fitted.size.width, anchor.x);
                fitted.origin.y = axis(bounds.origin.y, bounds.size.height, fitted.size.height, anchor.y);
            }
            let _ = window.paint_image(
                bounds,
                fitted,
                gpui::Corners::all(px(0.)),
                0.,
                frame.clone(),
                0,
                false,
            );
        },
    )
    .size_full()
    .into_any_element()
}

fn picture_icon_btn(
    id: &'static str,
    icon: &'static str,
    fill: Rgba,
    color: Rgba,
    label: impl Into<SharedString>,
    shortcut: Option<&'static str>,
) -> Stateful<Div> {
    let label = label.into();
    div()
        .id(id)
        .role(gpui::Role::Button)
        .aria_label(label.clone())
        .size(px(26.))
        .rounded(px(6.))
        .bg(fill)
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .hover(|s| s.opacity(0.86))
        .tooltip(tip(label, shortcut))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .child(glyph(icon, 13., color))
}

fn picture_circle_btn(
    id: &'static str,
    icon: &'static str,
    fill: Rgba,
    color: Rgba,
    label: impl Into<SharedString>,
) -> Stateful<Div> {
    let label = label.into();
    div()
        .id(id)
        .role(gpui::Role::Button)
        .aria_label(label.clone())
        .size(px(28.))
        .rounded_full()
        .bg(fill)
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .hover(|s| s.opacity(0.86))
        .tooltip(tip(label, None))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .child(glyph(icon, 13., color))
}

/// Pure camera-speaker selection for Discord calls (where the shell names whose camera to paint).
/// Returns `Some(Some(id))` to switch camera speaker, `Some(None)` to clear, or `None` for no change.
fn discord_speaker_step(
    call: &Call,
    focused: Option<&str>,
    current: Option<(&str, Instant)>,
    now: Instant,
) -> Option<Option<String>> {
    if call.state != CallState::Joined || call.conversation.network != Network::Discord {
        return None;
    }
    let cur_id = current.map(|(id, _)| id);
    let cur_still_camera = cur_id.is_some_and(|id| call.participants.iter().any(|p| p.id == id && p.camera));
    let target = if let Some(foc) = focused.filter(|id| call.participants.iter().any(|p| p.id == *id && p.camera)) {
        Some(foc)
    } else if let Some(speaker) = call.participants.iter().find(|p| p.camera && p.speaking) {
        if cur_id == Some(speaker.id.as_str()) {
            return None;
        }
        if cur_still_camera && current.is_some_and(|(_, at)| now.saturating_duration_since(at) < DISCORD_SPEAKER_DEBOUNCE) {
            return None;
        }
        Some(speaker.id.as_str())
    } else if cur_still_camera {
        return None;
    } else {
        call.participants.iter().find(|p| p.camera).map(|p| p.id.as_str())
    };
    match target {
        Some(id) if cur_id == Some(id) => None,
        Some(id) => Some(Some(id.to_owned())),
        None if cur_id.is_some() => Some(None),
        None => None,
    }
}

/// Tiny allows one screen per call. Offer the active screen instead of opening a picker
/// which would fail with share_taken after the user had already chosen a window.
fn tiny_presenter(call: &Call) -> Option<&protocol::Participant> {
    if call.conversation.network != Network::Tiny || stage::sending(call, protocol::Content::Share) {
        return None;
    }
    call.participants.iter().find(|p| !p.ringing && p.sharing)
}

/// A camera from the same presenter is never evidence that their screen has arrived.
fn has_picture(call: &Call, user_id: &str, kind: protocol::PictureKind) -> bool {
    call.pictures.iter().chain(&call.picture).any(|picture| {
        !picture.path.is_empty() && picture.user_id == user_id && picture.kind == kind
    })
}

pub(in crate::gui) fn watching(call: &Call, user_id: &str) -> bool {
    call.video.iter().any(|stream| {
        stream.direction == protocol::Direction::Decode
            && stream.content == protocol::Content::Share
            && stream.source == user_id
    }) || has_picture(call, user_id, protocol::PictureKind::Share)
}

/// The first slot has the largest picture. Fill the remaining slots in a stable order so
/// moving between grid, presentation and pinned camera doesn't churn unrelated decoders.
fn desired_watch_sources(
    call: &Call,
    focus: Option<&stage::Focus>,
    watched_share: Option<&str>,
    popped: &[popout::PopoutTarget],
    budget_small: usize,
) -> Vec<protocol::WatchSource> {
    use protocol::{PictureKind, WatchSize, WatchSource};
    if call.state != CallState::Joined || call.deafened || call.conversation.network != Network::Tiny {
        return Vec::new();
    }
    let live = call.participants.iter().filter(|p| !p.ringing);
    let popped_live: Vec<(&protocol::Participant, PictureKind)> = popped
        .iter()
        .filter(|target| !target.mine && target.kind == PictureKind::Share)
        .chain(popped.iter().filter(|target| !target.mine && target.kind == PictureKind::Camera))
        .filter_map(|target| {
            let person = live.clone().find(|p| p.id == target.user_id)?;
            let active = match target.kind {
                PictureKind::Share => person.sharing,
                PictureKind::Camera => person.camera,
            };
            active.then_some((person, target.kind))
        })
        .collect();
    let popped_share = popped_live
        .iter()
        .find(|(_, kind)| *kind == PictureKind::Share)
        .map(|(person, _)| person.id.clone());
    let screen = live.clone().find(|p| {
        p.sharing
            && (Some(p.id.as_str()) == watched_share
                || popped_share.as_deref() == Some(p.id.as_str()))
    });
    let cameras = live.filter(|p| p.camera);
    let pin = match focus {
        Some(stage::Focus::Person(id)) => cameras.clone().find(|p| p.id == *id),
        _ => None,
    };
    let mut sources = Vec::new();
    let mut push = |p: &protocol::Participant, kind| {
        if sources.iter().any(|s: &WatchSource| s.user_id == p.id && s.kind == kind) {
            return;
        }
        if sources.len() <= budget_small {
            let size = if sources.is_empty() { WatchSize::Large } else { WatchSize::Small };
            sources.push(WatchSource { user_id: p.id.clone(), kind, size });
        }
    };
    // A popped-out window must keep receiving its stream, ahead of layout-only tiles.
    for (person, kind) in &popped_live {
        push(person, *kind);
    }
    if let Some(person) = pin {
        push(person, PictureKind::Camera);
    }
    if let Some(presenter) = screen {
        push(presenter, PictureKind::Share);
        // Keep the presenter in view even if they joined after the decoder budget was full.
        if presenter.camera {
            push(presenter, PictureKind::Camera);
        }
    }
    for person in cameras {
        if pin.is_none_or(|p| p.id != person.id) && screen.is_none_or(|p| p.id != person.id) {
            push(person, PictureKind::Camera);
        }
    }
    sources
}

/// Chat, the dock and the floating player follow the same track as the stage. The legacy
/// primary picture can still point at the previous slot while the new keyframe is in flight.
fn tiny_primary<'a>(
    call: &'a Call,
    focus: Option<&stage::Focus>,
    watched: Option<&str>,
) -> Option<(&'a str, bool)> {
    let live = call.participants.iter().filter(|p| !p.ringing);
    if let Some(stage::Focus::Person(id)) = focus {
        if let Some(pin) = live.clone().find(|p| p.camera && p.id == *id) {
            return Some((&pin.id, false));
        }
    }
    if let Some(presenter) = live.clone().find(|p| p.sharing && Some(p.id.as_str()) == watched) {
        return Some((&presenter.id, true));
    }
    let mut cameras = live.clone().filter(|p| p.camera);
    cameras.clone().find(|p| has_picture(call, &p.id, protocol::PictureKind::Camera))
        .or_else(|| cameras.next())
        .map(|p| (p.id.as_str(), false))
        .or_else(|| live.into_iter().find(|p| p.sharing).map(|p| (p.id.as_str(), true)))
}

/// Derives the desired multi-stream watch list for a joined Discord call: every explicitly
/// watched Go Live share plus every active remote camera (focused tile `Large` -> op 15 quality
/// 100; remaining visible tiles `Small` -> op 15 quality 50, up to `budget_small`).
fn desired_discord_watch_sources(
    call: &Call,
    focus: Option<&stage::Focus>,
    watched_shares: &[String],
    popped: &[popout::PopoutTarget],
    budget_small: usize,
) -> Vec<protocol::WatchSource> {
    use protocol::{PictureKind, WatchSize, WatchSource};
    if call.state != CallState::Joined || call.deafened || call.conversation.network != Network::Discord {
        return Vec::new();
    }
    let mut out: Vec<WatchSource> = Vec::new();
    let mut large_taken = false;
    let mut small = 0usize;
    let push = |out: &mut Vec<WatchSource>, large_taken: &mut bool, small: &mut usize, user_id: &str, kind: PictureKind, prefer_large: bool| {
        if out.iter().any(|s| s.user_id == user_id && s.kind == kind) {
            return;
        }
        let size = if !*large_taken && prefer_large {
            *large_taken = true;
            WatchSize::Large
        } else {
            if *small >= budget_small {
                return;
            }
            *small += 1;
            WatchSize::Small
        };
        out.push(WatchSource { user_id: user_id.to_owned(), kind, size });
    };
    let is_watched_share = |uid: &str| {
        watched_shares.iter().any(|id| id == uid)
            && call.participants.iter().any(|p| !p.ringing && p.id == uid && p.sharing)
    };

    // 0. Popped-out streams stay subscribed and get the Large slot first.
    for target in popped
        .iter()
        .filter(|target| !target.mine && target.kind == PictureKind::Share)
        .chain(popped.iter().filter(|target| !target.mine && target.kind == PictureKind::Camera))
    {
        let active = call.participants.iter().any(|p| {
            !p.ringing
                && p.id == target.user_id
                && match target.kind {
                    PictureKind::Share => p.sharing,
                    PictureKind::Camera => p.camera,
                }
        });
        if active {
            push(&mut out, &mut large_taken, &mut small, &target.user_id, target.kind, true);
        }
    }

    // 1. Focused tile claims the Large slot.
    match focus {
        Some(stage::Focus::Stream(uid)) => {
            if is_watched_share(uid) {
                push(&mut out, &mut large_taken, &mut small, uid, PictureKind::Share, true);
            } else if call.participants.iter().any(|p| !p.ringing && p.id == *uid && p.camera) {
                push(&mut out, &mut large_taken, &mut small, uid, PictureKind::Camera, true);
            }
        }
        Some(stage::Focus::Person(uid)) => {
            if call.participants.iter().any(|p| !p.ringing && p.id == *uid && p.camera) {
                push(&mut out, &mut large_taken, &mut small, uid, PictureKind::Camera, true);
            }
        }
        None => {}
    }

    // 2. Every explicitly watched Go Live share (independent toggles: multiple streams stay open).
    for uid in watched_shares {
        if !is_watched_share(uid) {
            continue;
        }
        push(&mut out, &mut large_taken, &mut small, uid, PictureKind::Share, true);
    }

    // 3. Every active remote camera stays visible alongside watched shares.
    let lone_camera = out.is_empty() && call.participants.iter().filter(|q| !q.ringing && q.camera).count() == 1;
    for p in call.participants.iter().filter(|p| !p.ringing && p.camera) {
        let prefer_large = lone_camera && out.is_empty();
        push(&mut out, &mut large_taken, &mut small, &p.id, PictureKind::Camera, prefer_large);
    }

    out
}

/// Diffs remote screen sharing in a joined call.
/// Returns `Some(user_id)` once when a remote participant starts sharing (or another sharer
/// replaces the previous one). Dismissing the notice clears `prompt` while `prev_sharer` holds
/// until nobody is sharing.
fn share_notice_step(
    call: &Call,
    prev_sharer: &mut Option<String>,
    prompt: &mut Option<String>,
) -> Option<String> {
    if call.state != CallState::Joined {
        *prev_sharer = None;
        *prompt = None;
        return None;
    }
    let current = call
        .participants
        .iter()
        .find(|p| !p.ringing && p.sharing)
        .map(|p| p.id.clone());
    match current {
        None => {
            *prev_sharer = None;
            *prompt = None;
            None
        }
        Some(id) => {
            if prev_sharer.as_deref() == Some(id.as_str()) {
                None
            } else {
                *prev_sharer = Some(id.clone());
                *prompt = Some(id.clone());
                Some(id)
            }
        }
    }
}

/// Whether a newly started screen share should open automatically on the stage:
/// the setting is on, the user is already looking at the call, and nothing is focused yet.
fn should_auto_watch_share(auto_watch_pref: bool, looking_at_call: bool, already_focused: bool) -> bool {
    auto_watch_pref && looking_at_call && !already_focused
}

/// Someone's volume and mute among what chatd keeps, else 100 % and heard.
pub(in crate::gui) fn kept_gain(kept: &[(String, u16, bool)], user_id: &str) -> (u16, bool) {
    kept.iter().find(|(id, _, _)| id == user_id).map_or((100, false), |(_, percent, muted)| (*percent, *muted))
}

impl State {
    pub(in crate::gui) fn gain(&self, account: &AccountKey, user_id: &str) -> (u16, bool) {
        if let Some(set) = self.gains.get(&(account.clone(), user_id.to_owned())) {
            return *set;
        }
        kept_gain(&crate::gui::app::prefs::values().gains(account), user_id)
    }
}

/// What a call is of: the conversation's name, kind and picture.
#[derive(Clone)]
pub(super) struct Subject {
    pub title: String,
    pub kind: ConversationKind,
    pub avatar: Option<MediaFile>,
    /// The Space it is in, by name.
    pub space: Option<String>,
    /// How many people are in the call already, when the row says so. 0 when it does not.
    pub occupied: u32,
}

impl Subject {
    fn of(shell: &Shell, snapshot: &Snapshot, call: &Call) -> Subject {
        #[cfg(feature = "gui-shot")]
        if let Some(subject) = shot::subject(snapshot) {
            return subject;
        }
        let key = &call.conversation;
        let open = snapshot.open.as_ref().filter(|open| &open.key == key).cloned();
        if let Some(row) = open.or_else(|| shell.sidebar_state.find(&shell.trees, key)) {
            // A channel's line names its server; anything else, its network.
            let space = row.space.as_ref().and_then(|id| {
                let found = shell.spaces.iter().find(|space| {
                    &space.key.id == id && space.key.account == key.account && space.key.network == key.network
                });
                found.map(|space| space.name.clone())
            });
            let occupied = row.occupants.as_ref().map(|inside| inside.total).unwrap_or(0);
            return Subject { title: row.title, kind: row.kind, avatar: row.avatar, space, occupied };
        }
        // A Tiny room is no conversation: its name is on the server's page.
        if key.network == Network::Tiny {
            if let Some((room, server)) = shell.tiny_room(key) {
                return Subject { title: room, kind: ConversationKind::Voice, avatar: None, space: Some(server), occupied: 0 };
            }
        }
        // Not on the first page of the Inbox and not open: say who, from the call itself.
        let title = match (&call.state, call.participants.first()) {
            (CallState::RingingIn { from }, _) => from.clone(),
            (_, Some(first)) => first.name.clone(),
            (_, None) => "Call".to_owned(),
        };
        let kind = match call.participants.len() {
            0 | 1 => ConversationKind::Direct,
            _ => ConversationKind::Group,
        };
        Subject { title, kind, avatar: None, space: None, occupied: 0 }
    }
}

/// The call the views draw: chatd's, or under `--shot` the one `TINYCLIENT_SHOT_CALL` names.
/// A call as this window makes it up before chatd has one: nobody else in it, nothing open.
fn bare_call(conversation: Key, state: CallState, muted: bool, deafened: bool) -> Call {
    Call {
        conversation,
        state,
        participants: Vec::new(),
        muted,
        deafened,
        server_muted: false,
        server_deafened: false,
        suppressed: false,
        joined: 0,
        input: String::new(),
        output: String::new(),
        engine_linked: true,
        video: Vec::new(),
        speaking: false,
        level: None,
        output_level: None,
        input_id: String::new(),
        output_id: String::new(),
        device_notice: None,
        device_stuck: false,
        inputs: Vec::new(),
        outputs: Vec::new(),
        cameras: Vec::new(),
        camera_id: String::new(),
        security: None,
        picture: None,
        pictures: Vec::new(),
        watch_refused: Vec::new(),
        self_view: None,
        share_view: None,
        picture_source: None,
        video_allowed: true,
        ringing: Vec::new(),
        moved_from: None,
        move_notice: None,
        activity: None,
        stage_topic: String::new(),
        stage: false,
        request_to_speak: false,
        raised: Vec::new(),
        effect: None,
        incoming_video: false,
        title: String::new(),
        viewers: Vec::new(),
        stream_paused: false,
        stream_security: None,
        hand_raised: false,
        reaction: None,
        invite_link: None,
        join_muted: false,
        can_change_join_muted: false,
        participants_count: 0,
        joined_as: None,
        record_start_date: None,
        record_video_active: false,
        can_start_video: true,
        unmuted_video_count: 0,
        unmuted_video_limit: 0,
        rtmp_stream: false,
        rtmp_state: None,
        rtmp_quality: None,
        rtmp_qualities: Vec::new(),
    }
}

/// Whether the join drawn as Connecting can be dropped now that its ask was answered: the ask
/// failed, or chatd already reports a live call. Otherwise chatd's word has not reached this
/// window yet (or is still a failure left from the call before), and the drawing stays a
/// moment so the dock does not blink out.
fn connecting_settled(worked: bool, chatd: Option<&Call>) -> bool {
    !worked || chatd.is_some_and(|call| !matches!(call.state, CallState::Failed { .. }))
}

/// The grace for the join in `kept` is up: drops the Connecting drawing if it is still that
/// join's, and leaves a later join's alone. True when something was dropped.
fn expire_connecting(connecting: &mut Option<Call>, kept: Option<&Key>) -> bool {
    match (connecting.as_ref(), kept) {
        (Some(call), Some(kept)) if call.conversation == *kept => connecting.take().is_some(),
        _ => false,
    }
}

/// What the dock draws: chatd's call, else what only this window knows. A join asked for just
/// now is drawn over a failure still on show from the call before it, but never over a call
/// that is live.
fn drawn(chatd: Option<Call>, local: Option<&Call>, connecting: Option<&Call>) -> Option<Call> {
    let failed = |call: &Call| matches!(call.state, CallState::Failed { .. });
    match (chatd, connecting) {
        (Some(call), Some(asked)) if failed(&call) => Some(asked.clone()),
        (Some(call), _) => Some(call),
        (None, _) => local.cloned().or_else(|| connecting.cloned()),
    }
}

fn shown(snapshot: &Snapshot) -> Option<Call> {
    #[cfg(feature = "gui-shot")]
    if let Some(call) = shot::call(snapshot) {
        return Some(call);
    }
    snapshot.call.clone().or_else(|| {
        // A ring that waited beside a call is all that is left once that call ends.
        snapshot
            .ring
            .clone()
            .filter(|ring| matches!(ring.state, CallState::RingingIn { .. }))
    })
}

/// The incoming call an answer/decline shortcut acts on, and whether leaving a call needs confirmation.
fn incoming_action(snapshot: &Snapshot) -> Option<(&Call, bool)> {
    if let Some(ring) = snapshot.ring.as_ref().filter(|ring| matches!(ring.state, CallState::RingingIn { .. })) {
        return Some((ring, snapshot.call.is_some()));
    }
    snapshot.call.as_ref().filter(|call| matches!(call.state, CallState::RingingIn { .. }))
        .map(|call| (call, false))
}

/// The names of who is in a conversation's call, for a tooltip: "Iris, Jun and 1 more".
fn named(occupants: &Occupants) -> String {
    named_in(occupants, "call")
}

/// The same, of what they are in: a call, or a Slack huddle.
pub(in crate::gui) fn named_in(occupants: &Occupants, what: &str) -> String {
    let first = |name: &str| name.split_whitespace().next().unwrap_or(name).to_owned();
    let names: Vec<String> = occupants.people.iter().take(2).map(|who| first(&who.name)).collect();
    let more = (occupants.total as usize).saturating_sub(names.len());
    match (names.as_slice(), more) {
        ([], _) => format!("{} people are in this {what}", occupants.total),
        ([one], 0) => format!("{one} is in this {what}"),
        ([one, two], 0) => format!("{one} and {two} are in this {what}"),
        (names, more) => format!("{} and {more} more are in this {what}", names.join(", ")),
    }
}

/// What joins a Slack huddle by, in the header and in the bar under it.
pub(in crate::gui) const JOIN_HUDDLE: &str = "Join in Slack";

/// A Slack conversation whose huddle is running: the header offers joining it in Slack, as a
/// native row's offers joining the call here. No other row handed off does, and a Slack row
/// with no huddle keeps its quiet pill.
pub(in crate::gui) fn running_huddle(open: &protocol::Conversation) -> Option<&Occupants> {
    (open.key.network == Network::Slack && open.call == CallSupport::Handoff)
        .then_some(open.occupants.as_ref())
        .flatten()
        .filter(|inside| inside.total > 0)
}

/// That pill's words: "Join in Slack · 2".
fn join_huddle(total: u32) -> String {
    format!("{JOIN_HUDDLE} · {total}")
}

/// Starts the `chatd` beside this binary when the window runs from `tinyclient.app` and no chatd
/// answers. Everything in the bundle is in `Contents/MacOS`, so "beside" is where it is.
///
/// A chatd started by the app is the app's own to macOS: the microphone prompt for a call,
/// which mediad causes two processes down, is then asked in tinyclient's name. Run from a
/// terminal or `target/`, nothing is started: chatd there is whoever started it by hand.
// This is start-up work, done from the first draw of a call view because that is the first of
// this module's code to run. It belongs in the shell's start; move it there when that is cut.
fn ensure_daemon() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let Ok(here) = std::env::current_exe() else {
            return;
        };
        let bundled = here.parent().is_some_and(|dir| dir.ends_with("Contents/MacOS"));
        let chatd = here.with_file_name(format!("chatd{}", std::env::consts::EXE_SUFFIX));
        if !bundled || !chatd.exists() {
            return;
        }
        std::thread::spawn(move || {
            let down = matches!(&ask(&Request::Ping), Err(err)
                if matches!(err.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused));
            if !down {
                return;
            }
            let log = protocol::support_dir().join("chatd.log");
            let _ = std::fs::create_dir_all(protocol::support_dir());
            let out = std::fs::OpenOptions::new().create(true).append(true).open(log);
            let mut command = std::process::Command::new(chatd);
            protocol::launch::no_console(&mut command).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null());
            if let Ok(out) = out {
                command.stderr(out);
            }
            if let Err(err) = command.spawn() {
                tracing::warn!("tinyclient: could not start chatd: {err}");
            }
        });
    });
}

/// Joined, or was: the only states drawn as "in a call".
fn in_call(call: &Call) -> bool {
    matches!(call.state, CallState::Joined | CallState::Reconnecting)
}

/// The connection is up but the call's keys are not: nothing anyone says is sent or heard yet,
/// so it is not drawn as "connected". Alone in the call there is nobody to wait on.
pub(super) fn securing(call: &Call) -> bool {
    call.state == CallState::Joined
        && !call.participants.is_empty()
        && call.security.as_ref().is_some_and(|security| security.mode == protocol::SecurityMode::Pending)
}

/// A glyph in a control. GPUI does not hand a parent's text color down to an SVG, so the color
/// is the glyph's own, and `hover` names the control (its group) and the color it takes there.
fn icon(name: &'static str, size: f32, color: Rgba, hover: Option<(&'static str, Rgba)>) -> Svg {
    let icon = glyph(name, size, color);
    match hover {
        Some((group, color)) => icon.group_hover(group, move |style| style.text_color(color)),
        None => icon,
    }
}

pub(in crate::gui) fn handoff_label(network: Network) -> String {
    match network {
        Network::Slack => "Open huddle in Slack".to_owned(),
        Network::Telegram => "Open chat in Telegram".to_owned(),
        Network::Messages => "Call in phone app".to_owned(),
        other => format!("Open in {}", other.label()),
    }
}

/// The header's glyph for a hand-off: a huddle's headphones, else the sign that it opens
/// somewhere else.
fn handoff_glyph(network: Network) -> &'static str {
    match network {
        Network::Slack => "icons/headphones.svg",
        _ => "icons/external-link.svg",
    }
}

/// Confirmation toast shown after handing a call off to the network's own app.
fn handoff_toast(network: Network) -> String {
    match network {
        Network::Messages => "Opened in phone app".to_owned(),
        other => format!("Opened in {}", other.label()),
    }
}

fn handoff_tooltip(network: Network) -> String {
    match network {
        Network::Slack => "Open huddle in Slack".to_owned(),
        Network::Telegram => "Opens this chat in the Telegram app to start a call there. tinyclient doesn't carry Telegram calls.".to_owned(),
        Network::Messages => "Opens a phone link in your system's phone app. tinyclient doesn't carry phone calls.".to_owned(),
        other => format!("{0} calls open in the {0} app. tinyclient doesn't carry them.", other.label()),
    }
}

/// Only something with a scheme, never an option.
fn checked_link(url: &str) -> Result<(), String> {
    if url.starts_with('-') || !url.contains(':') {
        return Err(format!("Not a link: {url}"));
    }
    Ok(())
}

/// Hands a link to the system. Only something with a scheme, never an option. Not used on
/// phones (`links_through_gpui`): there the caller opens it on the UI thread with `cx.open_url`.
pub(in crate::gui) fn open(url: &str) -> Result<(), String> {
    checked_link(url)?;
    system_open(url)
}

#[cfg(not(windows))]
fn system_open(url: &str) -> Result<(), String> {
    match std::process::Command::new(if cfg!(target_os = "macos") { "open" } else { "xdg-open" }).arg(url).status() {
        Ok(status) if status.success() => Ok(()),
        Ok(_) => Err(crate::host::nothing_opens(url)),
        Err(_) => Err(crate::host::COULD_NOT_OPEN.to_owned()),
    }
}

/// A file on disk, opened by the system's app for it. The shell takes the path as one string,
/// so nothing in a file's name is read as a command.
#[cfg(windows)]
pub(in crate::gui) fn open_path(path: &std::path::Path) -> Result<(), String> {
    system_open(&path.to_string_lossy())
}

/// ShellExecuteW, not `cmd /C start`: cmd splits a link at its `&`
/// (`msteams:/l/channel/…?groupId=…&tenantId=…`) and runs the rest as a command.
#[cfg(windows)]
fn system_open(url: &str) -> Result<(), String> {
    use windows_sys::Win32::UI::Shell::{ShellExecuteW, SE_ERR_ASSOCINCOMPLETE, SE_ERR_FNF, SE_ERR_NOASSOC, SE_ERR_PNF};
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    let wide = |text: &str| text.encode_utf16().chain([0]).collect::<Vec<u16>>();
    let (verb, file) = (wide("open"), wide(url));
    // SAFETY: both strings are NUL-terminated and outlive the call; the rest may be null.
    let code = unsafe { ShellExecuteW(std::ptr::null_mut(), verb.as_ptr(), file.as_ptr(), std::ptr::null(), std::ptr::null(), SW_SHOWNORMAL) } as isize;
    // Above 32 a handler took it. These say no handler is registered, or its program is gone.
    let unregistered = [SE_ERR_FNF, SE_ERR_PNF, SE_ERR_ASSOCINCOMPLETE, SE_ERR_NOASSOC];
    match code {
        33.. => Ok(()),
        code if unregistered.iter().any(|&known| known as isize == code) => Err(crate::host::nothing_opens(url)),
        _ => Err(crate::host::COULD_NOT_OPEN.to_owned()),
    }
}

/// The dock, in the shape of the sidebar's slot (`layout::Slots::call_dock`).
pub(super) fn dock(shell: &Shell, window: &mut Window, cx: &mut Context<Shell>) -> Option<AnyElement> {
    // A phone draws every state of a call full-screen, or as the bar over every screen
    // (`phone`), never as a card at the end of the list.
    if super::phone::active() {
        return None;
    }
    let snapshot = shell.snapshot.as_ref()?;
    shell.call_dock(snapshot, window, cx).map(IntoElement::into_any_element)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CallGoTarget {
    TinyRoom(protocol::AccountKey, String),
    Conversation,
}

fn call_go_target(key: &Key, is_tiny_room: bool) -> CallGoTarget {
    if key.network == Network::Tiny && is_tiny_room {
        CallGoTarget::TinyRoom(key.account(), key.id.clone())
    } else {
        CallGoTarget::Conversation
    }
}

/// Opening `opening` keeps the call stage when it was already up on that live call and the
/// user has not dismissed it. A different conversation drops the stage.
pub(super) fn stage_follows(view_open: bool, dismissed: Option<&Key>, active: Option<&Key>, opening: &Key) -> bool {
    view_open && dismissed != Some(opening) && active == Some(opening)
}

/// A dismiss sticks only while that same call is still up. A new conversation, or no call, clears it.
pub(super) fn stage_dismiss_holds(dismissed: Option<&Key>, active: Option<&Key>) -> bool {
    matches!((dismissed, active), (Some(dismissed), Some(active)) if dismissed == active)
}

/// Direct and group calls take the main-pane stage. A Tiny voice room is the server's own page.
pub(super) fn opens_call_stage(is_tiny_room: bool) -> bool {
    !is_tiny_room
}

fn call_has_video(call: &Call) -> bool {
    call.self_view.is_some()
        || call.share_view.is_some()
        || call.participants.iter().any(|person| person.camera || person.sharing)
        || call.video.iter().any(|stream| {
            matches!(stream.content, protocol::Content::Camera | protocol::Content::Share)
        })
}

/// Keyboard action on a participant row in the call card's participant list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RowKeyAction {
    Profile,
    Menu,
}

fn call_row_key_action(key: &str, shift: bool, other_mod: bool) -> Option<RowKeyAction> {
    if !shift && !other_mod && key == "enter" {
        Some(RowKeyAction::Profile)
    } else if (!other_mod && key == "contextmenu") || (shift && !other_mod && key == "f10") {
        Some(RowKeyAction::Menu)
    } else {
        None
    }
}

/// Number of joined people in a call (me plus every participant who is not still ringing).
pub(super) fn call_people_count(call: &Call) -> usize {
    let loaded = call.participants.iter().filter(|p| !p.ringing).count() + 1;
    loaded.max(call.participants_count as usize)
}

/// The call's popover menu for a participant: volume slider, local mute, Message, Profile, and
/// room moderation when the user has permission on a Tiny server.
impl Shell {
    /// The speaker chosen (V2), in the call's menu or in Settings, which a voice message plays
    /// through too. `None` is the automatic choice.
    pub(super) fn chosen_output(&self) -> Option<String> {
        super::app::prefs::values().device(protocol::settings::OUTPUT)
    }

    /// Offered every change chatd reports, after `Shell` has applied its own part.
    pub(super) fn call_changed(&mut self, change: &Change, cx: &mut Context<Self>) {
        ensure_keys(cx);
        if let Change::CallRating { prompt } = change {
            // Never interrupt an active call with a rating card.
            if self.snapshot.as_ref().and_then(|s| s.call.as_ref()).is_none() {
                self.call_open_rating(prompt.clone(), false, cx);
            }
            return;
        }
        let Change::Call { call, .. } = change else {
            return;
        };
        if !stage_dismiss_holds(self.call_state.stage_dismissed_for.as_ref(), call.as_ref().map(|call| &call.conversation)) {
            self.call_state.stage_dismissed_for = None;
        }
        if self.call_state.grid_choice_for.as_ref() != call.as_ref().map(|call| &call.conversation) {
            self.call_state.grid_choice_for = None;
        }
        let previous_conversation = self.call_state.last.as_ref().map(|(k, _)| k.clone());
        let last = call.as_ref().map(|call| (call.conversation.clone(), discriminant(&call.state)));
        if self.call_state.last.as_ref().map(|(k, _)| k) != last.as_ref().map(|(k, _)| k) {
            self.reset_share_picker(cx);
            self.call_state.zoom_share = false;
            self.call_state.focus = None;
            self.call_state.sharer = None;
            self.call_state.share_prompt = None;
            self.call_state.tiny_watched_share = None;
            self.call_state.watch_asked = None;
            self.call_state.watch_timer = None;
        }
        if self.call_state.last != last {
            self.call_state.phone.state_changed(call.as_ref(), self.call_state.last.as_ref().map(|(key, _)| key));
            self.call_state.last = last;
            self.call_state.since = now();
            self.call_state.error = None;
            self.call_reset_watch();
        }
        match call {
            None => {
                self.call_state.picture_collapsed = false;
                self.call_state.picture_swap = false;
                self.call_close_all_popouts(cx);
                self.call_close_share_hud(cx);
                self.call_state.share_hud_dismissed = false;
                self.call_state.share_hud_viewers.clear();
                self.call_state.share_hud_activity = None;
                self.call_state.share_hud_flash_timer = None;
                self.call_menu_set(None, cx);
                let state = &mut self.call_state;
                state.device_notice = None;
                state.move_said = None;
                state.followed = None;
                state.mute_before_deafen = None;
                state.confirm = None;
                state.notice = None;
                state.muted_talk = health::MutedTalk::default();
                state.muted_talk_task = None;
                state.metering = None;
                state.telegram_noise_suppression = None;
                state.cued = None;
                state.discord_speaker = None;
                state.grid_choice_for = None;
                state.stream_volume_open = false;
                state.sliders.borrow_mut().clear();
                state.watch_asked = None;
                state.watch_timer = None;
                state.view = None;
                state.focus = None;
                state.full = None;
                state.sharer = None;
                state.share_prompt = None;
                state.watched.clear();
                state.watch_pending = None;
                state.watch_again = None;
                state.watch_sent = false;
                state.watch_epoch = state.watch_epoch.wrapping_add(1);
                // A call that was up and went without our asking: the other side ended it.
                let was = state.was.take();
                if let Some(was) = was.filter(|_| !std::mem::take(&mut state.leaving)) {
                    let seconds = (now() - was.joined).max(0);
                    state.ended = Some(Ended { conversation: was.conversation, subject: was.subject, seconds });
                    self.call_briefly(cx);
                }
                self.call_state.leaving = false;
            }
            Some(call) => {
                self.call_note_group_move(call, cx);
                // A call of chatd's own replaces anything said here about one that never began.
                self.call_state.local = None;
                if self.call_state.connecting.as_ref().is_some_and(|asked| asked.conversation == call.conversation && !matches!(call.state, CallState::Failed { .. })) {
                    self.call_state.connecting = None;
                }
                self.call_state.ended = None;
                self.call_state.rating = None;
                self.call_state.rating_timer = None;
                let menus = matches!(call.state, CallState::RingingOut | CallState::Connecting | CallState::Joined);
                if !menus {
                    self.call_menu_set(None, cx);
                }
                self.call_device_notice(call, cx);
                // Answered with video on a phone: the camera goes on once the call is up.
                if call.state == CallState::Joined && std::mem::take(&mut self.call_state.phone.video_on_join) {
                    self.call_ask(Request::Media(protocol::MediaRequest::Camera { on: true }), cx);
                }
                if !call.deafened {
                    self.call_state.mute_before_deafen = None;
                }
                self.call_watch_muted_talk(call, cx);
                self.call_cue_join(call, cx);
                self.call_share_notice(call, cx);
                if previous_conversation.as_ref() != Some(&call.conversation) {
                    self.call_close_all_popouts(cx);
                } else {
                    self.call_reconcile_popouts(Some(call), cx);
                }
                self.call_sync_watch(call, cx);
                self.call_discord_speaker(call, cx);
                self.call_refresh_popout(cx);
                self.call_sync_share_hud(call, cx);
                if let Some((asked_id, _)) = &self.call_state.watch_asked {
                    if has_picture(call, asked_id, protocol::PictureKind::Share) {
                        self.call_state.watch_asked = None;
                        self.call_state.watch_timer = None;
                    }
                }
                if !in_call(call) {
                    // Ringing, connecting or failed: not a call that can end.
                    self.call_state.was = None;
                    return;
                }
                let subject = self.snapshot.as_ref().map(|snapshot| Subject::of(self, snapshot, call));
                let Some(subject) = subject else {
                    return;
                };
                self.call_note_moved(call, &subject, cx);
                let before = self.call_state.was.take().filter(|was| was.conversation == call.conversation);
                // The system moved us to another microphone (the headset was unplugged): said
                // for a few seconds, unless it is the device picked here a moment ago.
                let moved = before.as_ref().is_some_and(|was| {
                    !was.input.is_empty() && was.input != call.input && !call.input.is_empty()
                });
                let picked = super::app::prefs::values().device_choice(protocol::settings::INPUT).name() == Some(call.input.as_str());
                if moved && !picked && call.device_notice.is_none() {
                    self.call_state.notice = Some(format!("Now using {}", call.input));
                    self.call_briefly(cx);
                }
                let peer = call.participants.first().map(|who| who.name.clone());
                self.call_state.was = Some(Was {
                    conversation: call.conversation.clone(),
                    subject,
                    joined: call.joined,
                    input: call.input.clone(),
                    peer: peer.or(before.and_then(|was| was.peer)),
                });
            }
        }
    }

    /// A device in use that is not the one chosen, or one that is not working, is said under
    /// the call's title: for a few seconds when something stands in for the chosen device (the
    /// device menu keeps saying it), and until it is fixed when a device stays silent, with the
    /// device menu opened so another can be picked at once.
    fn call_device_notice(&mut self, call: &Call, cx: &mut Context<Self>) {
        if self.call_state.device_notice == call.device_notice {
            return;
        }
        self.call_state.device_notice = call.device_notice.clone();
        match &call.device_notice {
            Some(words) if call.device_stuck => {
                self.call_state.notice = Some(words.clone());
                self.call_state.brief = None;
                if in_call(call) {
                    self.call_menu_set(Some(devices::stuck_device_menu(words)), cx);
                }
                cx.notify();
            }
            Some(words) => {
                self.call_state.notice = Some(words.clone());
                self.call_briefly(cx);
            }
            None => {
                self.call_state.notice = None;
                cx.notify();
            }
        }
    }

    /// Lets "Call ended" or "Now using ..." stand for a few seconds, then takes it away.
    fn call_briefly(&mut self, cx: &mut Context<Self>) {
        self.call_state.brief = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(BRIEFLY).await;
            let _ = this.update(cx, |this, cx| {
                this.call_state.ended = None;
                this.call_state.notice = None;
                cx.notify();
            });
        }));
        cx.notify();
    }

    /// Opens the post-call rating card in the dock (either from `Change::CallRating` or from a
    /// finished call row's Rate button). Untouched prompts auto-dismiss after [`RATING_IDLE`].
    pub(in crate::gui) fn call_open_rating(
        &mut self,
        prompt: protocol::CallRatingPrompt,
        user_initiative: bool,
        cx: &mut Context<Self>,
    ) {
        let title = self
            .snapshot
            .as_ref()
            .and_then(|s| s.open.as_ref())
            .filter(|open| open.key == prompt.conversation)
            .cloned()
            .or_else(|| self.sidebar_state.find(&self.trees, &prompt.conversation))
            .map(|c| c.title)
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| "Call".to_owned());
        let comment_input = cx.new(|cx| super::input::TextInput::new("Optional comment…", cx));
        self.call_state.ended = None;
        self.call_state.rating = Some(CallRatingCard {
            prompt,
            title,
            user_initiative,
            stars: 0,
            reasons: Vec::new(),
            comment_input,
            sending: false,
            error: None,
        });
        self.call_state.rating_timer = if user_initiative {
            None
        } else {
            Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(RATING_IDLE).await;
                let _ = this.update(cx, |this, cx| {
                    if this.call_state.rating.as_ref().is_some_and(|r| r.stars == 0 && !r.sending) {
                        this.call_state.rating = None;
                        this.call_state.rating_timer = None;
                        cx.notify();
                    }
                });
            }))
        };
        cx.notify();
    }

    pub(super) fn call_rating_star(&mut self, stars: u8, cx: &mut Context<Self>) {
        if let Some(rating) = self.call_state.rating.as_mut() {
            rating.stars = stars.clamp(1, 5);
            if rating.stars == 5 {
                rating.reasons.clear();
            }
            rating.error = None;
            // Once the person interacts with the card, stop the auto-dismiss timer.
            self.call_state.rating_timer = None;
            cx.notify();
        }
    }

    pub(super) fn call_rating_toggle_reason(&mut self, reason: &'static str, cx: &mut Context<Self>) {
        if let Some(rating) = self.call_state.rating.as_mut() {
            if let Some(pos) = rating.reasons.iter().position(|r| *r == reason) {
                rating.reasons.remove(pos);
            } else {
                rating.reasons.push(reason);
            }
            rating.error = None;
            self.call_state.rating_timer = None;
            cx.notify();
        }
    }

    pub(super) fn call_rating_skip(&mut self, cx: &mut Context<Self>) {
        self.call_state.rating = None;
        self.call_state.rating_timer = None;
        cx.notify();
    }

    pub(super) fn call_rating_send(&mut self, cx: &mut Context<Self>) {
        let Some(rating) = self.call_state.rating.as_mut() else {
            return;
        };
        if rating.stars == 0 || rating.sending {
            return;
        }
        rating.sending = true;
        rating.error = None;
        let comment = rating.comment_input.read(cx).text().to_owned();
        let request = Request::CallRate {
            account: rating.prompt.conversation.account(),
            call_id: rating.prompt.call_id.clone(),
            rating: rating.stars,
            reasons: rating.reasons.iter().map(|r| (*r).to_owned()).collect(),
            comment,
            user_initiative: rating.user_initiative,
        };
        self.call_state.rating_timer = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let answer = cx.background_executor().spawn(async move { ask(&request) }).await;
            let _ = this.update(cx, |this, cx| match answer {
                Ok(Response::Ok) => {
                    this.call_state.rating = None;
                    cx.notify();
                }
                Ok(Response::Error { detail, .. }) => {
                    if let Some(rating) = this.call_state.rating.as_mut() {
                        rating.sending = false;
                        rating.error = Some(detail);
                    }
                    cx.notify();
                }
                Ok(_) | Err(_) => {
                    if let Some(rating) = this.call_state.rating.as_mut() {
                        rating.sending = false;
                        rating.error = Some("Couldn't send the rating.".to_owned());
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// A Tiny server moved the call to another room, or Discord moved it to another voice
    /// channel, without my asking: said where to, as a toast that is seen whatever is on
    /// screen, and for a few seconds in the dock.
    fn call_note_moved(&mut self, call: &Call, subject: &Subject, cx: &mut Context<Self>) {
        if call.moved_from.is_some() || call.move_notice.is_some() {
            return;
        }
        let Some(was) = self.call_state.was.as_ref() else {
            return;
        };
        let asked = self.call_state.asked.is_some_and(|at| at.elapsed() < MOVE_ASKED);
        if !moved(&was.conversation, &call.conversation) || asked {
            return;
        }
        let words = format!("Moved to {} by a moderator", subject.title);
        self.call_state.notice = Some(words.clone());
        self.call_briefly(cx);
        self.toast(Some(("icons/arrow-right-left.svg", theme::text_soft())), words, cx);
    }

    /// A 1:1 that grew into a group call: say who was added, and open the group once when the
    /// conversation on screen is the one the call left.
    fn call_note_group_move(&mut self, call: &Call, cx: &mut Context<Self>) {
        if self.call_state.move_said.as_deref() != call.move_notice.as_deref() {
            self.call_state.move_said = call.move_notice.clone();
            if let Some(words) = call.move_notice.clone() {
                self.call_state.notice = Some(words.clone());
                self.call_briefly(cx);
                self.toast(Some(("icons/arrow-right-left.svg", theme::text_soft())), words, cx);
            }
        }
        let Some(from) = call.moved_from.clone() else {
            return;
        };
        let open = self.snapshot.as_ref().and_then(|snapshot| snapshot.open.as_ref()).map(|open| open.key.clone());
        if open.as_ref() != Some(&from) || self.call_state.followed.as_ref() == Some(&call.conversation) {
            return;
        }
        self.call_state.followed = Some(call.conversation.clone());
        let title = self.sidebar_state.find(&self.trees, &call.conversation).map(|row| row.title).unwrap_or_else(|| "Call".to_owned());
        self.open_now(call.conversation.clone(), &title, cx);
    }

    /// Talking while muted (07 §2a): while I am muted in a call, the meter stays on so the
    /// microphone's level can be heard, and "You're muted" shows when it hears a sentence. The
    /// device menu turns the meter off when it closes, so it is asked for again here.
    fn call_watch_muted_talk(&mut self, call: &Call, cx: &mut Context<Self>) {
        let now = Instant::now();
        let values = super::app::prefs::values();
        let watching = call.state == CallState::Joined && call.muted && !call.deafened && values.on(MUTED_TALK);
        let menu = self.call_state.menu.as_ref().is_some_and(Menu::metered);
        if watching && !menu && call.level.is_none() {
            if self.call_state.metering.is_none_or(|at| now.duration_since(at) > METER_AGAIN) {
                self.call_state.metering = Some(now);
                meter(true, cx);
            }
        } else if !watching && !menu && self.call_state.metering.take().is_some() {
            meter(false, cx);
        }
        if self.call_state.muted_talk.feed(watching, call.level, values.tuning().gate, now) {
            // Gone by itself once nothing more is heard.
            self.call_state.muted_talk_task = Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(health::MUTED_TALK_HOLD + Duration::from_millis(50)).await;
                let _ = this.update(cx, |_, cx| cx.notify());
            }));
        }
    }

    /// The join cue (S7), when I am first in a call: the same chime others hear when I arrive.
    /// mediad plays it only if Settings › Voice allows join sounds. A move plays its own.
    fn call_cue_join(&mut self, call: &Call, cx: &mut Context<Self>) {
        // A failed call is over: Rejoin is a new arrival, and chimes.
        if matches!(call.state, CallState::Failed { .. }) {
            self.call_state.cued = None;
        }
        if call.state != CallState::Joined || cfg!(feature = "gui-shot") {
            return;
        }
        if self.call_state.cued.replace(call.conversation.clone()).is_none() {
            cx.background_executor()
                .spawn(async move {
                    let _ = ask(&Request::Media(protocol::MediaRequest::Cue { cue: protocol::Cue::Joined }));
                })
                .detach();
        }
    }

    /// "You're muted": I seem to be talking into a muted microphone.
    pub(in crate::gui) fn call_muted_talking(&self, call: &Call) -> bool {
        #[cfg(feature = "gui-shot")]
        if shot::muted_talking() {
            return true;
        }
        call.muted && !call.deafened && self.call_state.muted_talk.showing(Instant::now())
    }

    /// The time on a Tiny stage's banner: how long it has been connecting or reconnecting.
    /// Ticks on its own, apart from the dock's.
    pub(in crate::gui) fn call_stage_clock(&self, call: &Call, cx: &mut Context<Self>) -> Option<AnyElement> {
        self.call_clock(&self.call_state.stage_counter, call, cx)
    }

    /// The dock's ticking text.
    fn call_dock_clock(&self, call: &Call, cx: &mut Context<Self>) -> Option<AnyElement> {
        self.call_clock(&self.call_state.counter, call, cx)
    }

    /// A ticking text for `call`'s state, in the counter `cell` holds.
    fn call_clock(&self, cell: &OnceCell<Entity<Counter>>, call: &Call, cx: &mut Context<Self>) -> Option<AnyElement> {
        let counting = match call.state {
            CallState::RingingOut => Counting::Ring,
            CallState::Connecting => Counting::Connect,
            CallState::Joined => Counting::Joined,
            CallState::Reconnecting => Counting::Recover,
            _ => return None,
        };
        let counter = cell.get_or_init(|| cx.new(|_| Counter::default())).clone();
        let what = Some((counting, call.conversation.clone()));
        let joined = call.joined;
        let since = match self.call_state.since {
            0 => now(),
            since => since,
        };
        counter.update(cx, |counter, cx| counter.follow(what, joined, since, cx));
        Some(counter.into_any_element())
    }

    /// A failed call in words, as the dock says it: its title, the line under it, and whether
    /// it can be joined again with one click.
    pub(in crate::gui) fn call_failure(&self, call: &Call) -> Option<(String, String, bool)> {
        let CallState::Failed { reason, detail } = &call.state else {
            return None;
        };
        let subject = Subject::of(self, self.snapshot.as_ref()?, call);
        let failure = dock::failure(call, &subject, *reason, detail);
        let again = failure.acts.iter().any(|act| matches!(act, dock::Act::Again(_)));
        Some((failure.title, failure.line, again))
    }

    /// Goes where the call is: for a Tiny room the server's page on it, else its conversation
    /// with the main-pane call view open over it.
    pub(in crate::gui) fn call_go(&mut self, key: Key, title: &str, cx: &mut Context<Self>) {
        let is_room = key.network == Network::Tiny && self.tiny_room(&key).is_some();
        match call_go_target(&key, is_room) {
            CallGoTarget::TinyRoom(account, room_id) => {
                self.remember();
                self.go(super::sidebar::Mode::Network(Network::Tiny), cx);
                self.prefer_tiny(account, cx);
                self.tiny_pick_channel(Some(room_id), cx);
            }
            CallGoTarget::Conversation => {
                self.select(key.clone(), title, cx);
                self.call_open_view(key, cx);
            }
        }
    }

    /// One person's volume and mute for me on a given account.
    pub(in crate::gui) fn call_gain(&self, account: &AccountKey, user_id: &str) -> (u16, bool) {
        self.call_state.gain(account, user_id)
    }

    /// Sets one person's volume and local mute on `account`. With `send`, chatd persists it and
    /// applies it to the active call (`CallGain`).
    pub(in crate::gui) fn call_set_gain(
        &mut self,
        account: AccountKey,
        user_id: &str,
        percent: u16,
        muted: bool,
        send: bool,
        cx: &mut Context<Self>,
    ) {
        let percent = percent.min(protocol::GAIN_MAX);
        self.call_state.gains.insert((account.clone(), user_id.to_owned()), (percent, muted));
        if send {
            let request = Request::CallGain { account, user_id: user_id.to_owned(), percent, muted };
            self.off_thread(cx, move || ask(&request), |this, answer, cx| {
                if let Ok(Response::Error { detail, .. }) = answer {
                    this.toast(Some(("icons/circle-alert.svg", theme::danger())), detail, cx);
                }
            });
        }
        cx.notify();
    }

    pub(in crate::gui) fn call_slide(&mut self, x: f32, cx: &mut Context<Self>) {
        let Some((account, user_id)) = self.call_state.sliding.clone() else {
            return;
        };
        let Some(bounds) = self.call_state.sliders.borrow().get(&(account.clone(), user_id.clone())).copied() else {
            return;
        };
        let at = super::components::slider_value(x, f32::from(bounds.origin.x), f32::from(bounds.size.width));
        let mut percent = (at * f32::from(protocol::GAIN_MAX)).round() as u16;
        if percent.abs_diff(100) <= 4 {
            percent = 100;
        }
        let muted = self.call_gain(&account, &user_id).1;
        self.call_set_gain(account, &user_id, percent, muted, false, cx);
    }

    pub(in crate::gui) fn call_slide_end(&mut self, cx: &mut Context<Self>) {
        if let Some((account, user_id)) = self.call_state.sliding.take() {
            let (percent, muted) = self.call_gain(&account, &user_id);
            self.call_set_gain(account, &user_id, percent, muted, true, cx);
        }
    }

    pub(in crate::gui) fn call_track(&mut self, event: &MouseMoveEvent, cx: &mut Context<Self>) {
        if self.call_state.sliding.is_none() {
            return;
        }
        if event.pressed_button == Some(MouseButton::Left) {
            self.call_slide(f32::from(event.position.x), cx);
        } else {
            self.call_slide_end(cx);
        }
    }

    /// Reusable per-person volume slider and "Mute for me" toggle, shared by the call-owned person
    /// popover, the device menu (for 1:1 calls), and the Tiny server person menu.
    pub(in crate::gui) fn call_volume_controls(&self, account: AccountKey, user_id: &str, cx: &mut Context<Self>) -> Div {
        self.call_gain_controls(account, user_id, ("Mute for me", "Unmute for me"), cx)
    }

    fn call_stream_volume(&self, call: &Call, user_id: &str, cx: &mut Context<Self>) -> Option<gpui::Stateful<Div>> {
        if call.conversation.network != Network::Discord || !call.video.iter().any(|stream| {
            stream.direction == protocol::Direction::Decode
                && stream.content == protocol::Content::Share
                && stream.source == user_id
        }) {
            return None;
        }
        let account = call.conversation.account();
        let gain_key = protocol::discord_stream_gain_key(user_id);
        let (percent, muted) = self.call_gain(&account, &gain_key);
        let expanded = self.call_state.stream_volume_open;
        let icon = if muted || percent == 0 { "icons/volume-x.svg" } else { "icons/volume-2.svg" };
        let summary = if muted { "Muted".to_owned() } else { format!("{percent}%") };
        let toggle = div()
            .id("call-stream-volume-toggle")
            .h(px(28.))
            .px(px(8.))
            .rounded(px(8.))
            .flex()
            .items_center()
            .gap(px(6.))
            .cursor_pointer()
            .hover(|style| style.bg(theme::hover()))
            .tooltip(tip(if expanded { "Hide stream volume" } else { "Stream volume" }, None))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(|this, _, _, cx| {
                cx.stop_propagation();
                this.call_state.stream_volume_open = !this.call_state.stream_volume_open;
                cx.notify();
            }))
            .child(glyph(icon, 14., if muted { theme::warning() } else { theme::text_soft() }))
            .child(div().type_micro().font_weight(FontWeight::MEDIUM).text_color(theme::text()).child(summary))
            .child(glyph(if expanded { "icons/chevron-up.svg" } else { "icons/chevron-down.svg" }, 12., theme::text_faint()));
        Some(
            div()
                .id("call-stream-volume")
                .flex()
                .flex_col()
                .rounded(px(8.))
                .bg(theme::overlay())
                .border_1()
                .border_color(theme::overlay_edge())
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(|_, _, cx| cx.stop_propagation())
                .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _, cx| this.call_track(event, cx)))
                .on_mouse_up(MouseButton::Left, cx.listener(|this, _, _, cx| this.call_slide_end(cx)))
                .child(toggle)
                .when(expanded, |card| {
                    card.child(self.call_gain_controls(
                        account,
                        &gain_key,
                        ("Mute stream", "Unmute stream"),
                        cx,
                    ))
                }),
        )
    }

    fn call_gain_controls(&self, account: AccountKey, user_id: &str, labels: (&'static str, &'static str), cx: &mut Context<Self>) -> Div {
        const SLIDER: f32 = 132.;
        let (percent, muted) = self.call_gain(&account, user_id);
        let slide_account = account.clone();
        let slide_id = user_id.to_owned();
        let bounds = self.call_state.sliders.clone();
        let bounds_key = (account.clone(), user_id.to_owned());
        let track = div()
            .id(SharedString::from(format!("call-volume-{user_id}")))
            .relative()
            .cursor_pointer()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    this.call_state.sliding = Some((slide_account.clone(), slide_id.clone()));
                    this.call_slide(f32::from(event.position.x), cx);
                }),
            )
            .child(slider(f32::from(percent) / f32::from(protocol::GAIN_MAX), SLIDER, Some(0.5)))
            .child(
                canvas(
                    move |at, _, _| {
                        bounds.borrow_mut().insert(bounds_key.clone(), at);
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .top_0()
                .left_0()
                .size_full(),
            );
        let mute_account = account;
        let mute_id = user_id.to_owned();
        let mute_icon = if muted { "icons/volume-2.svg" } else { "icons/volume-x.svg" };
        let mute_label = if muted { labels.1 } else { labels.0 };
        div()
            .flex()
            .flex_col()
            .child(
                div()
                    .h(px(32.))
                    .px(px(8.))
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(glyph(if muted || percent == 0 { "icons/volume-x.svg" } else { "icons/volume-2.svg" }, 16., theme::text_soft()))
                    .child(track)
                    .child(div().flex_1().flex().justify_end().type_small().text_color(theme::text_soft()).child(format!("{percent} %"))),
            )
            .child(
                menu_item(SharedString::from(format!("call-mute-local-{user_id}")), Some(mute_icon), mute_label, None).on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    let (percent, muted) = this.call_gain(&mute_account, &mute_id);
                    this.call_set_gain(mute_account.clone(), &mute_id, percent, !muted, true, cx);
                })),
            )
    }

    pub(super) fn call_person_menu(&self, account: AccountKey, user_id: &str, name: &str, cx: &mut Context<Self>) -> Div {
        let person_key = Key::new(&account, user_id);
        let msg_person = protocol::Person::new(person_key.clone(), name.to_owned());
        let profile_key = person_key.clone();
        let participant_now = self
            .call_now()
            .filter(|call| call.conversation.account() == account)
            .and_then(|call| call.participants.iter().find(|p| p.id == user_id).cloned());
        let is_channel = participant_now.as_ref().is_some_and(|p| p.is_channel);
        let mut items = div()
            .flex()
            .flex_col()
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _, cx| this.call_track(event, cx)))
            .on_mouse_up(MouseButton::Left, cx.listener(|this, _, _, cx| this.call_slide_end(cx)))
            .child(menu_label(name.to_owned()))
            .child(menu_separator().mx(px(8.)))
            .child(self.call_volume_controls(account.clone(), user_id, cx));
        if !is_channel {
            items = items
                .child(menu_separator().mx(px(8.)))
                .child(
                    menu_item(
                        SharedString::from(format!("call-person-message-{user_id}")),
                        Some("icons/message-square.svg"),
                        "Message",
                        None,
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.call_menu_close(cx);
                        this.open_person(&msg_person, cx);
                    })),
                )
                .child(
                    menu_item(
                        SharedString::from(format!("call-person-profile-{user_id}")),
                        Some("icons/user.svg"),
                        "Profile",
                        None,
                    )
                    .on_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
                        cx.stop_propagation();
                        this.call_menu_close(cx);
                        this.open_profile(profile_key.clone(), event.position(), cx);
                    })),
                );
        }
        if account.network == Network::Telegram {
            if let (Some(call), Some(participant)) = (
                self.call_now().filter(|call| call.conversation.account() == account),
                participant_now.as_ref(),
            ) {
                let manage = self.telegram_can_manage_call(&call.conversation);
                if manage {
                    let conv = call.conversation.clone();
                    let pid = user_id.to_owned();
                    let pname = name.to_owned();
                    items = items.child(menu_separator().mx(px(8.))).child(menu_label("Moderation (for everyone)"));
                    if participant.suppressed {
                        items = items.child(
                            menu_item(
                                SharedString::from(format!("tg-call-allow-{user_id}")),
                                Some("icons/mic.svg"),
                                "Allow to speak",
                                None,
                            )
                            .on_click(cx.listener({
                                let conv = conv.clone();
                                let pid = pid.clone();
                                move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.telegram_moderate_mute(conv.clone(), pid.clone(), false, cx);
                                }
                            })),
                        );
                    } else {
                        items = items.child(
                            menu_item(
                                SharedString::from(format!("tg-call-mute-{user_id}")),
                                Some("icons/mic-off.svg"),
                                "Mute for everyone",
                                None,
                            )
                            .on_click(cx.listener({
                                let conv = conv.clone();
                                let pid = pid.clone();
                                move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.telegram_moderate_mute(conv.clone(), pid.clone(), true, cx);
                                }
                            })),
                        );
                    }
                    items = items.child(
                        super::components::menu_item_danger(
                            SharedString::from(format!("tg-call-remove-{user_id}")),
                            Some("icons/ban.svg"),
                            "Remove from group…",
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.telegram_confirm_remove(conv.clone(), pid.clone(), pname.clone(), cx);
                        })),
                    );
                }
            }
        }
        if account.network == Network::Discord {
            if let Some(call) = self.call_now().filter(|call| call.conversation.account() == account) {
                if let (Some(row), Some(participant)) = (self.discord_voice_row(&call.conversation), call.participants.iter().find(|p| p.id == user_id)) {
                    items = items.children(self.discord_voice_actions(&row, &person_key, participant.server_muted, participant.server_deafened, cx));
                }
            }
        }
        if account.network == Network::Tiny {
            if let Some(page) = self.tiny_page_facts().filter(|page| page.account == &account) {
                let facts = super::tiny::model::person_menu(page.community, user_id);
                if facts.server_mute.is_some() || facts.server_deafen.is_some() || facts.disconnect {
                    items = items.child(menu_separator().mx(px(8.))).child(menu_label("Moderation"));
                    if let Some(on) = facts.server_mute {
                        let id = user_id.to_owned();
                        let words = super::tiny::model::server_mute_words(on);
                        items = items.child(
                            menu_item(
                                SharedString::from(format!("call-person-server-mute-{user_id}")),
                                Some(words.icon),
                                words.label,
                                None,
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.call_menu_close(cx);
                                this.tiny_moderate(id.clone(), Some(!on), None, cx);
                            })),
                        );
                    }
                    if let Some(on) = facts.server_deafen {
                        let id = user_id.to_owned();
                        let words = super::tiny::model::server_deafen_words(on);
                        items = items.child(
                            menu_item(
                                SharedString::from(format!("call-person-server-deafen-{user_id}")),
                                Some(words.icon),
                                words.label,
                                None,
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.call_menu_close(cx);
                                this.tiny_moderate(id.clone(), None, Some(!on), cx);
                            })),
                        );
                    }
                    if facts.disconnect {
                        let id = user_id.to_owned();
                        items = items.child(
                            menu_item(
                                SharedString::from(format!("call-person-disconnect-{user_id}")),
                                Some("icons/phone-off.svg"),
                                "Disconnect from call",
                                None,
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.call_menu_close(cx);
                                this.tiny_disconnect(id.clone(), cx);
                            })),
                        );
                    }
                }
            }
        }
        items
    }

    /// Picture path for a call participant: their avatar reference when present (queued once
    /// through the people hub's media path), falling back to what the people hub already knows
    /// about that id (for partial voice states on large servers).
    pub(super) fn call_participant_picture(
        &self,
        account: &protocol::AccountKey,
        who: &protocol::Participant,
        cx: &mut Context<Self>,
    ) -> Option<std::path::PathBuf> {
        if let Some(file) = who.avatar.as_ref() {
            if let Some(path) = self.people_state.hub().file(account, file, cx).path {
                return Some(std::path::PathBuf::from(path));
            }
        }
        let key = Key::new(account, &who.id);
        self.person_picture(&key, cx)
    }

    /// The active speaker's picture: a Tiny member's file when the call is on a Tiny server,
    /// otherwise that person's avatar, then the conversation's.
    fn call_speaker_avatar(
        &self,
        call: &Call,
        speaker: Option<&protocol::Participant>,
        contact: Option<&MediaFile>,
    ) -> Option<std::path::PathBuf> {
        let account = call.conversation.account();
        if call.conversation.network == Network::Tiny {
            if let Some(who) = speaker {
                if let Some(path) = self.tiny_member_picture(&account, &who.id) {
                    return Some(path);
                }
            }
        }
        if let Some(who) = speaker {
            if let Some(file) = who.avatar.as_ref() {
                let key = Key::new(&account, &who.id);
                if let Some(path) = self.media_path(&key, Some(file)) {
                    return Some(path);
                }
            }
        }
        self.media_path(&call.conversation, contact)
    }

    pub(super) fn call_people_list(&self, call: &Call, subject: &Subject, cx: &mut Context<Self>) -> Div {
        let account = call.conversation.account();
        let people = telegram::sort_call_participants(&call.participants, call.conversation.network == Network::Telegram);
        let seated: Vec<&str> = people.iter().map(|who| who.id.as_str()).collect();
        let joined_count = call_people_count(call);
        let noun = if joined_count == 1 { "person" } else { "people" };
        let own = super::components::Avatar::named("You", 22.).build();
        let heard = call.speaking && !call.muted && !call.deafened;
        let mut rows = Vec::with_capacity(people.len() + 1);
        rows.push(
            div()
                .w_full()
                .h(px(32.))
                .flex_none()
                .pl(px(12.))
                .pr(px(10.))
                .flex()
                .items_center()
                .gap(px(10.))
                .text_size(px(13.))
                .text_color(if heard { theme::text() } else { theme::text_soft() })
                .child(ringed(own, 22., heard))
                .child(div().flex_1().min_w_0().truncate().child("You"))
                .into_any_element(),
        );
        for who in people {
            let key = Key { network: call.conversation.network, account: call.conversation.account.clone(), id: who.id.clone() };
            let face = self.call_participant_picture(&account, who, cx);
            let avatar = super::components::Avatar::new(&key, &who.name, 22.).image_at(face).build();
            if who.ringing {
                let stop_id = who.id.clone();
                rows.push(
                    div()
                        .id(SharedString::from(format!("call-ringing-row-{}", who.id)))
                        .w_full()
                        .h(px(32.))
                        .flex_none()
                        .pl(px(12.))
                        .pr(px(10.))
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .text_size(px(13.))
                        .text_color(theme::text_faint())
                        .child(ringed(avatar, 22., false))
                        .child(div().flex_1().min_w_0().truncate().child(who.name.clone()))
                        .child(div().flex_none().type_micro().text_color(theme::text_faint()).child("Ringing…"))
                        .child(
                            div()
                                .id(SharedString::from(format!("call-stop-ring-{}", who.id)))
                                .flex_none()
                                .px(px(6.))
                                .h(px(20.))
                                .rounded(px(6.))
                                .bg(theme::hover())
                                .hover(|s| s.bg(theme::danger_soft()).text_color(theme::danger()))
                                .flex()
                                .items_center()
                                .cursor_pointer()
                                .type_micro()
                                .text_color(theme::text_soft())
                                .tooltip(tip("Stop ringing", None))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.call_ask(
                                        Request::CallStopRinging { people: Some(vec![stop_id.clone()]) },
                                        cx,
                                    );
                                }))
                                .child("Stop"),
                        )
                        .into_any_element(),
                );
                continue;
            }
            let (percent, muted) = self.call_gain(&account, &who.id);
            let gain_tag = if muted {
                Some("Muted for you".to_owned())
            } else if percent != 100 {
                Some(format!("{percent} %"))
            } else {
                None
            };
            let menu_account = account.clone();
            let menu_id = who.id.clone();
            let menu_name = who.name.clone();
            let open_menu = move |this: &mut Shell, cx: &mut Context<Shell>| {
                cx.stop_propagation();
                this.call_menu_set(Some(Menu::Person { account: menu_account.clone(), user_id: menu_id.clone(), name: menu_name.clone() }), cx);
            };
            let open_menu_more = open_menu.clone();
            let open_menu_key = open_menu.clone();
            let profile_key = key.clone();
            let key_enter = key.clone();
            let row_group: SharedString = format!("call-person-row-{}", who.id).into();
            let watch_btn = who.sharing.then(|| {
                let watch_id = who.id.clone();
                let watch_call = call.clone();
                let watch_title = subject.title.clone();
                div()
                    .id(SharedString::from(format!("call-person-watch-{}", who.id)))
                    .flex_none()
                    .size(px(22.))
                    .rounded(px(5.))
                    .bg(theme::accent_soft())
                    .hover(|s| s.bg(theme::accent_wash()))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .tooltip(tip(format!("Watch {}'s screen", who.name), None))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.call_menu_close(cx);
                        this.call_watch_stream(&watch_call, watch_id.clone(), &watch_title, cx);
                    }))
                    .child(glyph("icons/monitor-up.svg", 13., theme::accent()))
            });
            let camera_glyph = who.camera.then(|| {
                div()
                    .id(SharedString::from(format!("call-person-camera-{}", who.id)))
                    .flex_none()
                    .flex()
                    .items_center()
                    .tooltip(tip("Camera on", None))
                    .child(glyph("icons/video.svg", 13., theme::text_soft()))
            });
            let more_btn = div()
                .id(SharedString::from(format!("call-person-more-{}", who.id)))
                .flex_none()
                .size(px(22.))
                .rounded(px(5.))
                .flex()
                .items_center()
                .justify_center()
                .opacity(0.)
                .group_hover(row_group.clone(), |s| s.opacity(1.))
                .hover(|s| s.bg(theme::selected()))
                .cursor_pointer()
                .tooltip(tip("Volume and more", None))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |this, _, _, cx| open_menu_more(this, cx)))
                .child(glyph("icons/ellipsis.svg", 13., theme::text_soft()));
            let is_channel = who.is_channel;
            let row_tip = if !who.about.is_empty() {
                who.about.clone()
            } else if is_channel {
                "Channel".to_owned()
            } else {
                "Open profile".to_owned()
            };
            let hand_badge = who.hand_raised.then(|| {
                div()
                    .id(SharedString::from(format!("call-person-hand-{}", who.id)))
                    .flex_none()
                    .flex()
                    .items_center()
                    .tooltip(tip("Hand raised", None))
                    .child(glyph("icons/hand.svg", 13., theme::accent()))
            });
            let channel_tag = is_channel.then(|| {
                div()
                    .flex_none()
                    .px(px(5.))
                    .h(px(16.))
                    .rounded(px(4.))
                    .bg(theme::quiet_fill())
                    .flex()
                    .items_center()
                    .type_micro()
                    .text_color(theme::text_faint())
                    .child("Channel")
            });
            let name_col = if who.about.is_empty() {
                div().flex_1().min_w_0().truncate().child(who.name.clone())
            } else {
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(div().truncate().child(who.name.clone()))
                    .child(
                        div()
                            .truncate()
                            .type_micro()
                            .text_color(theme::text_faint())
                            .child(who.about.clone()),
                    )
            };
            rows.push(
                div()
                    .id(row_group.clone())
                    .group(row_group)
                    .w_full()
                    .min_h(px(32.))
                    .py(px(3.))
                    .flex_none()
                    .pl(px(12.))
                    .pr(px(8.))
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .cursor_pointer()
                    .tab_index(0)
                    .focus_visible(|style| style.shadow(theme::focus_ring_inset()))
                    .hover(|s| s.bg(theme::hover()))
                    .text_size(px(13.))
                    .text_color(if who.speaking { theme::text() } else { theme::text_soft() })
                    .tooltip(tip(row_tip, None))
                    .on_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
                        cx.stop_propagation();
                        this.call_menu_close(cx);
                        if !is_channel {
                            this.open_profile(profile_key.clone(), event.position(), cx);
                        }
                    }))
                    .on_mouse_down(MouseButton::Right, cx.listener(move |this, _, _, cx| open_menu(this, cx)))
                    .on_key_down(cx.listener(move |this, event: &KeyDownEvent, _, cx| {
                        let mods = event.keystroke.modifiers;
                        let other = mods.control || mods.alt || mods.platform || mods.function;
                        match call_row_key_action(event.keystroke.key.as_str(), mods.shift, other) {
                            Some(RowKeyAction::Profile) if !is_channel => {
                                cx.stop_propagation();
                                this.call_menu_close(cx);
                                this.show_info(key_enter.clone(), cx);
                            }
                            Some(RowKeyAction::Profile) => {}
                            Some(RowKeyAction::Menu) => open_menu_key(this, cx),
                            None => {}
                        }
                    }))
                    .child(ringed(avatar, 22., who.speaking))
                    .child(name_col)
                    .children(channel_tag)
                    .children(gain_tag.map(|tag| div().flex_none().type_micro().text_color(if muted { theme::warning() } else { theme::text_faint() }).child(tag)))
                    .children(hand_badge)
                    .children(watch_btn)
                    .children(camera_glyph)
                    .when(who.server_muted, |r| r.child(glyph("icons/mic-off.svg", 13., theme::danger())))
                    .when(!who.server_muted && who.suppressed, |r| r.child(glyph("icons/mic-off.svg", 13., theme::warning())))
                    .when(!who.server_muted && !who.suppressed && who.muted && !who.deafened && !who.server_deafened, |r| {
                        r.child(glyph("icons/mic-off.svg", 13., theme::text_faint()))
                    })
                    .when(who.server_deafened, |r| r.child(glyph("icons/headphone-off.svg", 13., theme::danger())))
                    .when(!who.server_deafened && who.deafened, |r| r.child(glyph("icons/headphone-off.svg", 13., theme::text_faint())))
                    .child(more_btn)
                    .into_any_element(),
            );
        }
        for ring in &call.ringing {
            if seated.iter().any(|id| *id == ring.id) {
                continue;
            }
            let ringing = ring.state == "ringing";
            let person = ring.id.clone();
            let label = match ring.state.as_str() {
                "declined" => "Declined",
                "missed" => "Missed",
                "busy" => "Busy",
                "unreachable" => "Can't reach them",
                _ => "Ringing…",
            };
            let action = if ringing { "Stop" } else { "Ring again" };
            rows.push(
                div()
                    .id(SharedString::from(format!("call-ring-row-{}", ring.id)))
                    .w_full()
                    .h(px(32.))
                    .flex_none()
                    .pl(px(12.))
                    .pr(px(10.))
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .text_size(px(13.))
                    .text_color(theme::text_faint())
                    .child(div().flex_1().min_w_0().truncate().child(ring.name.clone()))
                    .child(div().flex_none().type_micro().text_color(theme::text_faint()).child(label))
                    .child(
                        div()
                            .id(SharedString::from(format!("call-ring-act-{}", ring.id)))
                            .flex_none()
                            .px(px(6.))
                            .h(px(20.))
                            .rounded(px(6.))
                            .bg(theme::hover())
                            .hover(|s| s.bg(theme::danger_soft()).text_color(theme::danger()))
                            .flex()
                            .items_center()
                            .cursor_pointer()
                            .type_micro()
                            .text_color(theme::text_soft())
                            .tooltip(tip(action, None))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                let request = if ringing {
                                    Request::CallStopRinging { people: Some(vec![person.clone()]) }
                                } else {
                                    Request::CallRing { people: Some(vec![person.clone()]) }
                                };
                                this.call_ask(request, cx);
                            }))
                            .child(action),
                    )
                    .into_any_element(),
            );
        }
        let can_ring_group = subject.kind == ConversationKind::Group
            && (call.conversation.network == Network::Discord
                || (call.conversation.network == Network::Tiny
                    && matches!(call.state, CallState::Joined | CallState::Connecting | CallState::Reconnecting)));
        let picker = self.call_add_picker(call, subject.kind);
        let can_add_people = picker
            || (call.conversation.network == Network::Discord
                && subject.kind.is_direct()
                && (call.participants.len() + 1) < 10);
        div()
            .flex()
            .flex_col()
            .child(
                div()
                    .h(px(26.))
                    .flex_none()
                    .px(px(12.))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(4.))
                    .text_size(px(11.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme::text_faint())
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .child(format!("{} · {joined_count} {noun}", subject.title)),
                    )
                    .when(can_ring_group || can_add_people, |header| {
                        header.child(
                            div()
                                .flex_none()
                                .flex()
                                .items_center()
                                .gap(px(4.))
                                .when(can_add_people, |actions| {
                                    actions.child(
                                        div()
                                            .id("call-add-people-open")
                                            .px(px(6.))
                                            .h(px(20.))
                                            .rounded(px(6.))
                                            .bg(theme::hover())
                                            .hover(|s| s.bg(theme::selected()).text_color(theme::text()))
                                            .flex()
                                            .items_center()
                                            .cursor_pointer()
                                            .type_micro()
                                            .text_color(theme::text_soft())
                                            .tooltip(tip("Add friends to call", None))
                                            .on_click(cx.listener({
                                                let picker = picker;
                                                move |this, _, window, cx| {
                                                    cx.stop_propagation();
                                                    if picker {
                                                        this.open_call_people(window, cx);
                                                    } else {
                                                        this.call_menu_set(Some(Menu::AddPeople), cx);
                                                    }
                                                }
                                            }))
                                            .child("Add people"),
                                    )
                                })
                                .when(can_ring_group, |actions| {
                                    actions.child(
                                        div()
                                            .id("call-ring-group")
                                            .px(px(6.))
                                            .h(px(20.))
                                            .rounded(px(6.))
                                            .bg(theme::hover())
                                            .hover(|s| s.bg(theme::selected()).text_color(theme::text()))
                                            .flex()
                                            .items_center()
                                            .cursor_pointer()
                                            .type_micro()
                                            .text_color(theme::text_soft())
                                            .tooltip(tip("Ring everyone in the group", None))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                cx.stop_propagation();
                                                this.call_ask(Request::CallRing { people: None }, cx);
                                            }))
                                            .child("Ring"),
                                    )
                                }),
                        )
                    }),
            )
            .child(
                div()
                    .id("call-people-rows")
                    .max_h(px(320.))
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .children(rows),
            )
    }

    /// Ask mediad to watch `user_id`'s stream and schedule 3 s / 10 s redraws so the tile never
    /// stays on "Connecting…" silently. Tiny and Discord both subscribe through multi-stream
    /// `MediaRequest::Watch`.
    pub(in crate::gui) fn call_watch(&mut self, user_id: String, cx: &mut Context<Self>) {
        self.call_state.share_prompt = None;
        self.call_state.watch_asked = Some((user_id.clone(), Instant::now()));
        self.call_state.watch_timer = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_secs(3)).await;
            let _ = this.update(cx, |_, cx| cx.notify());
            cx.background_executor().timer(Duration::from_secs(7)).await;
            let _ = this.update(cx, |_, cx| cx.notify());
        }));
        if let Some(call) = self.call_now() {
            if call.conversation.network == Network::Tiny {
                self.call_state.tiny_watched_share = Some(user_id);
                return;
            }
            if call.conversation.network == Network::Discord {
                if call.participants.iter().any(|p| p.id == user_id && p.sharing)
                    && !self.call_state.discord_watched_shares.contains(&user_id)
                {
                    self.call_state.discord_watched_shares.push(user_id);
                }
                self.call_sync_watch_now(cx);
                return;
            }
        }
        self.call_ask(Request::Media(protocol::MediaRequest::ShareWatch { source: Some(user_id) }), cx);
    }

    /// One-click watch from a picture box or a phone tile. Tiny and Discord subscribe via `Watch`.
    pub(in crate::gui) fn call_watch_user(&mut self, user_id: String, cx: &mut Context<Self>) {
        if let Some(call) = self.call_now().filter(|c| matches!(c.conversation.network, Network::Tiny | Network::Discord)) {
            if call.conversation.network == Network::Tiny && !call.participants.iter().any(|p| p.id == user_id && p.sharing) {
                self.call_state.focus = Some(stage::Focus::Person(user_id));
            } else {
                self.call_state.focus = Some(stage::Focus::Stream(user_id.clone()));
                self.call_watch(user_id, cx);
            }
            self.call_sync_watch_now(cx);
            cx.notify();
            return;
        }
        self.call_ask(Request::Media(protocol::MediaRequest::ShareWatch { source: Some(user_id) }), cx);
    }

    /// A layout change leaves subscriptions intact, including the live screen thumbnail.
    pub(in crate::gui) fn call_show_grid(&mut self, cx: &mut Context<Self>) {
        self.call_state.zoom_share = false;
        self.call_state.grid_choice_for = self.call_now().map(|call| call.conversation.clone());
        self.call_state.focus = None;
        self.call_sync_watch_now(cx);
        cx.notify();
    }

    /// Stop the picture-box or phone watch. Keep an independent camera pin in place.
    pub(in crate::gui) fn call_stop_watch_user(&mut self, cx: &mut Context<Self>) {
        if self.call_now().is_some_and(|call| call.conversation.network == Network::Tiny) {
            if matches!(self.call_state.focus, Some(stage::Focus::Stream(_))) {
                self.call_state.focus = None;
            }
            self.call_unwatch(cx);
            self.call_sync_watch_now(cx);
            cx.notify();
            return;
        }
        if self.call_now().is_some_and(|call| call.conversation.network == Network::Discord) {
            if let Some(stage::Focus::Stream(uid)) = self.call_state.focus.take() {
                self.call_state.discord_watched_shares.retain(|id| id != &uid);
            } else {
                self.call_state.discord_watched_shares.clear();
            }
            self.call_unwatch(cx);
            self.call_sync_watch_now(cx);
            return;
        }
        self.call_ask(Request::Media(protocol::MediaRequest::ShareWatch { source: None }), cx);
    }

    /// Watch `user_id`'s screen, focus their stream on the stage, dismiss any share notice, and
    /// open the call view or room stage.
    pub(in crate::gui) fn call_watch_stream(
        &mut self,
        call: &Call,
        user_id: String,
        title: &str,
        cx: &mut Context<Self>,
    ) {
        self.call_state.share_prompt = None;
        self.call_state.focus = Some(stage::Focus::Stream(user_id.clone()));
        if call.conversation.network == Network::Tiny || !watching(call, &user_id) {
            self.call_watch(user_id, cx);
        }
        self.call_go(call.conversation.clone(), title, cx);
        self.call_sync_watch_now(cx);
    }

    /// Dismiss the dock's screen-share notice strip until the sharer stops and someone shares again.
    pub(super) fn call_dismiss_share_prompt(&mut self, cx: &mut Context<Self>) {
        self.call_state.share_prompt = None;
        cx.notify();
    }

    /// True when the user is currently looking at `call`'s main-pane call view or Tiny room stage.
    fn call_looking_at(&self, call: &Call) -> bool {
        if self.call_state.view.as_ref() == Some(&call.conversation) {
            return true;
        }
        call.conversation.network == Network::Tiny
            && self.tiny_open()
            && self.tiny_account() == Some(&call.conversation.account())
            && self.tiny_state.channel.as_deref() == Some(call.conversation.id.as_str())
    }

    /// Notices when a remote participant starts sharing their screen: plays a soft cue, offers
    /// Watch on the dock card, and optionally auto-watches when the user is already looking at the
    /// call.
    fn call_share_notice(&mut self, call: &Call, cx: &mut Context<Self>) {
        let tiny = call.conversation.network == Network::Tiny;
        if tiny && call.state == CallState::Reconnecting {
            // A transient disconnect is not a new share. Keep both Watch and Stop choices.
            return;
        }
        let started = share_notice_step(call, &mut self.call_state.sharer, &mut self.call_state.share_prompt);
        if tiny && call.state == CallState::Joined {
            let state = &mut self.call_state;
            if state.tiny_watched_share.as_ref().is_some_and(|id| {
                !call.participants.iter().any(|p| !p.ringing && p.sharing && p.id == *id)
            }) {
                state.zoom_share = false;
                state.tiny_watched_share = None;
                state.watch_asked = None;
                state.watch_timer = None;
            }
            match state.focus.clone() {
                Some(stage::Focus::Stream(id)) if state.tiny_watched_share.as_ref() != Some(&id)
                    && !stage::sending(call, protocol::Content::Share) => state.focus = None,
                Some(stage::Focus::Person(id)) if !call.participants.iter().any(|p| p.id == id) => {
                    // The local tile is not among the remote participants.
                    if let Some(snapshot) = self.snapshot.as_ref() {
                        if self.call_me(snapshot, call).0 != id && id != "me" {
                            self.call_state.focus = None;
                        }
                    }
                }
                _ => {}
            }
        }
        // Legacy servers can offer an automatic screen while only cameras are requested.
        // On Tiny, only call_watch should dismiss the notice on behalf of the viewer.
        if !tiny && self.call_state.share_prompt.as_deref().is_some_and(|id| watching(call, id)) {
            self.call_state.share_prompt = None;
        }
        let Some(id) = started else {
            return;
        };
        let auto_watch = super::app::prefs::values().on(protocol::settings::AUTO_WATCH_SHARE);
        let visible = if tiny && super::phone::active() {
            !self.call_state.phone.minimised && !self.call_state.phone.chat
        } else {
            self.call_looking_at(call)
        };
        let preserve_layout = self.call_state.focus.is_some()
            || self.call_state.grid_choice_for.as_ref() == Some(&call.conversation);
        if tiny && auto_watch && visible && self.call_state.tiny_watched_share.is_none() {
            // Pin and Grid control presentation, independent of watching the thumbnail.
            self.call_watch(id.clone(), cx);
            if !preserve_layout {
                self.call_state.focus = Some(stage::Focus::Stream(id));
            }
        } else if !tiny && should_auto_watch_share(auto_watch, visible, preserve_layout) {
            self.call_state.share_prompt = None;
            self.call_state.focus = Some(stage::Focus::Stream(id.clone()));
            if !watching(call, &id) {
                self.call_watch(id, cx);
            }
        }
    }

    /// Reset the decoder and ask for a fresh keyframe for `user_id`.
    pub(in crate::gui) fn call_retry_watch(&mut self, user_id: String, cx: &mut Context<Self>) {
        if self.call_now().is_some_and(|call| matches!(call.conversation.network, Network::Tiny | Network::Discord)) {
            // Preserve an in-flight watch. Its reply re-evaluates the latest selection,
            // so retry cannot race a Stop or a switch to a different publisher.
            self.call_state.watched.clear();
            self.call_state.watch_again = None;
            self.call_state.focus = Some(stage::Focus::Stream(user_id.clone()));
            self.call_watch(user_id, cx);
            self.call_sync_watch_now(cx);
            return;
        }
        self.call_ask(Request::Media(protocol::MediaRequest::ShareWatch { source: None }), cx);
        self.call_watch(user_id, cx);
    }

    /// Stop watching the current stream and clear any pending connecting timer.
    pub(in crate::gui) fn call_unwatch(&mut self, cx: &mut Context<Self>) {
        self.call_state.zoom_share = false;
        self.call_state.watch_asked = None;
        self.call_state.watch_timer = None;
        self.call_close_share_popouts(None, cx);
        if let Some(call) = self.call_now() {
            if call.conversation.network == Network::Tiny {
                self.call_state.tiny_watched_share = None;
                self.call_state.share_prompt = None;
                return;
            }
            if call.conversation.network == Network::Discord {
                self.call_state.discord_watched_shares.clear();
                self.call_sync_watch_now(cx);
                return;
            }
        }
        self.call_ask(Request::Media(protocol::MediaRequest::ShareWatch { source: None }), cx);
    }

    /// For a joined Discord call, tell mediad whose camera to paint (`MediaRequest::Speaker`),
    /// debouncing active-speaker switches by 800 ms.
    fn call_discord_speaker(&mut self, call: &Call, cx: &mut Context<Self>) {
        let now = Instant::now();
        let current = self.call_state.discord_speaker.as_ref().map(|(id, at)| (id.as_str(), *at));
        if let Some(next) = discord_speaker_step(call, None, current, now) {
            self.call_state.discord_speaker = next.clone().map(|id| (id, now));
            self.call_ask(Request::Media(protocol::MediaRequest::Speaker { source: next }), cx);
        }
    }

    /// Drops the watch bookkeeping so the next sync subscribes again. A late answer sees the
    /// new epoch and does not apply.
    fn call_reset_watch(&mut self) {
        let state = &mut self.call_state;
        state.watched.clear();
        state.discord_watched_shares.clear();
        state.watch_pending = None;
        state.watch_again = None;
        state.watch_sent = false;
        state.watch_epoch = state.watch_epoch.wrapping_add(1);
    }

    /// Synchronizes multi-stream `MediaRequest::Watch` when the joined Tiny or Discord call's
    /// visible cameras, watched Go Live streams, or focused tile change. The list counts only
    /// after chatd says ok. A refusal is shown and asked again, but not on every picture frame.
    pub(in crate::gui) fn call_sync_watch(&mut self, call: &Call, cx: &mut Context<Self>) {
        if call.state != CallState::Joined || !matches!(call.conversation.network, Network::Tiny | Network::Discord) {
            return;
        }
        let budget_small = if super::phone::active() { 2 } else { 4 };
        let popped = self.call_popped_targets();
        let next = if call.conversation.network == Network::Discord {
            self.call_state
                .discord_watched_shares
                .retain(|uid| call.participants.iter().any(|p| !p.ringing && p.id == *uid && p.sharing));
            desired_discord_watch_sources(
                call,
                self.call_state.focus.as_ref(),
                &self.call_state.discord_watched_shares,
                &popped,
                budget_small,
            )
        } else {
            desired_watch_sources(
                call,
                self.call_state.focus.as_ref(),
                self.call_state.tiny_watched_share.as_deref(),
                &popped,
                budget_small,
            )
        };
        // Serialize changes. In particular, A -> B -> A while B is in flight must restore A
        // after B is acknowledged. An initially empty list turns off the SFU's automatic slot.
        if self.call_state.watch_pending.is_some()
            || (self.call_state.watched == next && (self.call_state.watch_sent || call.conversation.network == Network::Discord))
        {
            return;
        }
        if self.call_state.watch_again.as_ref().is_some_and(|(sources, until)| sources == &next && Instant::now() < *until) {
            return;
        }
        self.call_state.watch_epoch = self.call_state.watch_epoch.wrapping_add(1);
        let epoch = self.call_state.watch_epoch;
        self.call_state.watch_pending = Some(next.clone());
        let request = Request::Media(protocol::MediaRequest::Watch { sources: next.clone() });
        cx.spawn(async move |this, cx| {
            let answer = cx.background_executor().spawn(async move { ask(&request) }).await;
            let _ = this.update(cx, |this, cx| {
                if this.call_state.watch_epoch != epoch {
                    return;
                }
                this.call_state.watch_pending = None;
                let detail = match &answer {
                    Ok(Response::Error { detail, .. }) => Some(detail.clone()),
                    Err(err) => Some(crate::client::trouble_words("call", err)),
                    Ok(_) => None,
                };
                if let Some(detail) = detail {
                    this.call_state.watch_again = Some((next, Instant::now() + WATCH_AGAIN));
                    this.call_state.error = Some(detail.clone());
                    this.refused = Some(detail);
                } else {
                    this.call_state.watched = next;
                    this.call_state.watch_sent = true;
                    this.call_state.watch_again = None;
                    this.call_state.error = None;
                }
                if let Some(call) = this.call_now().cloned() {
                    this.call_sync_watch(&call, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Re-evaluates multi-stream watch subscriptions for the currently active call (e.g. after focus changes).
    /// A click or a focus change retries a refused list immediately.
    pub(in crate::gui) fn call_sync_watch_now(&mut self, cx: &mut Context<Self>) {
        self.call_state.watch_again = None;
        if let Some(call) = self.snapshot.as_ref().and_then(|s| s.call.clone()) {
            self.call_sync_watch(&call, cx);
        }
    }

    /// The received video frame on screen, when it belongs to `(user_id, kind)`.
    pub(in crate::gui) fn call_frame(
        &self,
        call: Option<&Call>,
        user_id: &str,
        kind: protocol::PictureKind,
    ) -> Option<std::sync::Arc<gpui::RenderImage>> {
        let call = call?;
        if call.conversation.network == Network::Tiny && kind == protocol::PictureKind::Share
            && self.call_state.tiny_watched_share.as_deref() != Some(user_id)
            && !self.call_popout_target_open(&popout::PopoutTarget::remote(user_id, kind))
        {
            return None;
        }
        if !has_picture(call, user_id, kind) {
            return None;
        }
        self.call_state.feeds.get(&(user_id.to_owned(), kind))?.shown().cloned()
    }

    /// My own camera, or with `share` my own screen, as it is sent, while it is on.
    pub(in crate::gui) fn call_self_frame(
        &self,
        call: Option<&Call>,
        share: bool,
    ) -> Option<std::sync::Arc<gpui::RenderImage>> {
        let (picture, feed) = if share {
            (call?.share_view.as_ref(), &self.call_state.screen_feed)
        } else {
            (call?.self_view.as_ref(), &self.call_state.self_feed)
        };
        picture.filter(|picture| !picture.path.is_empty())?;
        feed.shown().cloned()
    }

    /// Video picture area shown above the messages when the open conversation is a non-room call
    /// carrying a peer picture or local self-view.
    pub(in crate::gui) fn call_conversation_picture(
        &self,
        snapshot: &Snapshot,
        open: &protocol::Conversation,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        let call = self.call_shown(snapshot).filter(|call| {
            call.state == CallState::Joined
                && call.conversation == open.key
                && self.tiny_room(&call.conversation).is_none()
        })?;
        let viewport_h = f32::from(window.viewport_size().height);
        self.call_picture_box(&call, false, viewport_h, cx)
    }

    /// Compact picture tile shown above the dock card when a non-room call has live video while
    /// another conversation is open.
    pub(super) fn call_dock_picture(
        &self,
        snapshot: &Snapshot,
        call: &Call,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        if call.state != CallState::Joined || self.tiny_room(&call.conversation).is_some()
            || self.call_view_active(snapshot)
        {
            return None;
        }
        if snapshot.open.as_ref().is_some_and(|open| open.key == call.conversation) {
            return None;
        }
        self.call_picture_box(call, true, 0., cx)
    }

    /// The "Playing in a separate window" card for one exact popped-out stream.
    fn call_picture_placeholder(
        &self,
        target: popout::PopoutTarget,
        compact: bool,
        fill: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        #[cfg(feature = "gui-shot")]
        {
            static SEEN: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> = std::sync::OnceLock::new();
            let key = format!("{}:{:?}", target.user_id, target.kind);
            let seen = SEEN.get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()));
            if seen.lock().unwrap_or_else(|err| err.into_inner()).insert(key.clone()) {
                tracing::warn!("shot: picture placeholder for {key}");
            }
        }
        let card = div()
            .when(fill, |card| card.size_full())
            .when(!fill, |card| card.w_full().h(px(if compact { 64. } else { 84. })))
            .flex_none()
            .rounded(px(if compact { theme::R_CARD } else { 10. }))
            .bg(theme::raised())
            .border_1()
            .border_color(theme::hairline())
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(6.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .type_small()
                    .text_color(theme::text_soft())
                    .child(glyph("icons/picture-in-picture-2.svg", 14., theme::accent()))
                    .child("Playing in a separate window"),
            )
            .child(
                div()
                    .id(if compact { "call-picture-bring-back-compact" } else { "call-picture-bring-back" })
                    .h(px(26.))
                    .px(px(10.))
                    .rounded(px(6.))
                    .bg(theme::selected())
                    .text_color(theme::text())
                    .flex()
                    .items_center()
                    .cursor_pointer()
                    .hover(|s| s.bg(theme::pressed()))
                    .type_micro()
                    .font_weight(theme::SEMIBOLD)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.call_close_popout(&target, cx);
                        this.call_sync_watch_now(cx);
                    }))
                    .child("Bring back"),
            );
        card
    }

    fn call_picture_box(&self, call: &Call, compact: bool, viewport_h: f32, cx: &mut Context<Self>) -> Option<Div> {
        let peer_picture = call.picture.as_ref().filter(|p| !p.path.is_empty());
        let peer_sender = call.participants.iter().find(|p| p.sharing || p.camera);
        let primary = if call.conversation.network == Network::Tiny {
            tiny_primary(call, self.call_state.focus.as_ref(), self.call_state.tiny_watched_share.as_deref())
        } else {
            peer_picture.map(|p| (p.user_id.as_str(), p.kind == protocol::PictureKind::Share))
                .or_else(|| peer_sender.map(|p| (p.id.as_str(), p.sharing)))
        };
        let peer_id = primary.map(|(id, _)| id);
        let peer_name = peer_id
            .and_then(|id| call.participants.iter().find(|p| p.id == id))
            .map(|p| p.name.clone())
            .unwrap_or_else(|| "Peer".to_owned());
        let peer_is_share = primary.is_some_and(|(_, share)| share);
        let subscribed = peer_is_share && peer_id.is_some_and(|id| {
            if call.conversation.network == Network::Tiny {
                self.call_state.tiny_watched_share.as_deref() == Some(id)
            } else {
                watching(call, id)
            }
        });
        let peer_kind = if peer_is_share { protocol::PictureKind::Share } else { protocol::PictureKind::Camera };
        let peer_frame = peer_id.and_then(|id| self.call_frame(Some(call), id, peer_kind));
        let my_share = self.call_self_frame(Some(call), true);
        let my_camera = self.call_self_frame(Some(call), false);
        let self_frame = my_share.clone().or_else(|| my_camera.clone());
        let self_is_share = my_share.is_some();

        let has_peer = primary.is_some();
        if !has_peer && self_frame.is_none() {
            return None;
        }

        // Determine main view and optional PiP view (swappable when two video streams exist).
        #[derive(Clone, Copy)]
        enum Slot {
            Peer,
            SelfShare,
            SelfCamera,
        }
        let (main_slot, pip_slot) = if has_peer {
            let local_slot = if my_share.is_some() {
                Some(Slot::SelfShare)
            } else if my_camera.is_some() {
                Some(Slot::SelfCamera)
            } else {
                None
            };
            if self.call_state.picture_swap && peer_frame.is_some() && local_slot.is_some() {
                (local_slot.unwrap(), Some(Slot::Peer))
            } else {
                (Slot::Peer, local_slot)
            }
        } else if my_share.is_some() && my_camera.is_some() {
            if self.call_state.picture_swap {
                (Slot::SelfCamera, Some(Slot::SelfShare))
            } else {
                (Slot::SelfShare, Some(Slot::SelfCamera))
            }
        } else if self_is_share {
            (Slot::SelfShare, None)
        } else {
            (Slot::SelfCamera, None)
        };

        let slot_frame = |slot: Slot| match slot {
            Slot::Peer => peer_frame.clone(),
            Slot::SelfShare => my_share.clone(),
            Slot::SelfCamera => my_camera.clone(),
        };
        let slot_target = |slot: Slot| -> Option<popout::PopoutTarget> {
            match slot {
                Slot::Peer => peer_id.map(|id| popout::PopoutTarget::remote(id, peer_kind)),
                Slot::SelfShare => Some(popout::PopoutTarget::local(PictureKind::Share)),
                Slot::SelfCamera => Some(popout::PopoutTarget::local(PictureKind::Camera)),
            }
        };
        let main_frame = slot_frame(main_slot);
        let pip_frame = pip_slot.and_then(slot_frame);
        let main_target = slot_target(main_slot);
        let pip_target = pip_slot.and_then(slot_target);
        let main_popped = main_target.as_ref().is_some_and(|target| self.call_popout_target_open(target));
        let pip_popped = pip_target.as_ref().is_some_and(|target| self.call_popout_target_open(target));
        let main_is_peer = matches!(main_slot, Slot::Peer);
        let main_is_share = match main_slot {
            Slot::Peer => peer_is_share,
            Slot::SelfShare => true,
            Slot::SelfCamera => false,
        };
        let caption = match main_slot {
            Slot::Peer => format!("{peer_name}'s {}", if peer_is_share { "screen" } else { "camera" }),
            Slot::SelfShare => "Your screen".to_owned(),
            Slot::SelfCamera => "Your camera".to_owned(),
        };
        let show_live_badge = main_is_share;

        let camera_on = call.self_view.is_some()
            || call
                .video
                .iter()
                .any(|v| v.direction == protocol::Direction::Encode && v.content == protocol::Content::Camera);
        let share_on = call.share_view.is_some()
            || call
                .video
                .iter()
                .any(|v| v.direction == protocol::Direction::Encode && v.content == protocol::Content::Share);
        let can_pictures = call.state == CallState::Joined && protocol::call_pictures(call.conversation.network);
        let muted = call.muted || call.deafened;
        let deafened = call.deafened;
        let main_popout_open = main_popped;

        let badge = show_live_badge.then(|| {
            div()
                .flex_none()
                .px(px(6.))
                .py(px(1.))
                .rounded(px(4.))
                .bg(theme::danger())
                .text_color(theme::on_accent())
                .text_size(px(10.))
                .font_weight(FontWeight::BOLD)
                .child("Live")
        });

        let call_key = call.conversation.clone();
        let is_watching_peer = main_is_peer && subscribed;

        // Collapsed compact bar for the in-chat video pane.
        if !compact && self.call_state.picture_collapsed {
            if main_popped {
                if let Some(target) = main_target.clone() {
                    return Some(
                        div()
                            .w_full()
                            .flex_none()
                            .px(px(16.))
                            .pt(px(10.))
                            .pb(px(4.))
                            .child(self.call_picture_placeholder(target, compact, false, cx)),
                    );
                }
            }
            let call_key_open = call_key.clone();
            let call_cam = call.clone();
            let stop_share_collapsed = matches!(main_slot, Slot::SelfShare);
            let bar = div()
                .id("call-picture-collapsed-bar")
                .w_full()
                .h(px(CALL_PICTURE_COLLAPSED))
                .px(px(10.))
                .rounded(px(10.))
                .bg(theme::raised())
                .border_1()
                .border_color(theme::hairline())
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .cursor_pointer()
                .hover(|s| s.border_color(theme::border()))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.call_state.picture_collapsed = false;
                    cx.notify();
                }))
                .child(
                    div()
                        .min_w_0()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .child(glyph(
                            if main_is_share { "icons/monitor-up.svg" } else { "icons/video.svg" },
                            14.,
                            theme::positive(),
                        ))
                        .children(badge)
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .type_small()
                                .font_weight(theme::MEDIUM)
                                .text_color(theme::text())
                                .child(caption),
                        ),
                )
                .child(
                    div()
                        .flex_none()
                        .flex()
                        .items_center()
                        .gap(px(4.))
                        .child(picture_icon_btn(
                            "call-picture-collapsed-mute",
                            if muted { "icons/mic-off.svg" } else { "icons/mic.svg" },
                            if muted { theme::danger_soft() } else { theme::selected() },
                            if muted { theme::danger() } else { theme::text() },
                            if muted { "Unmute" } else { "Mute" },
                            None,
                        ).on_click(cx.listener(|this, _, _, cx| {
                            cx.stop_propagation();
                            this.call_mute(cx);
                        })))
                        .children(can_pictures.then(|| {
                            picture_icon_btn(
                                "call-picture-collapsed-camera",
                                if camera_on { "icons/video.svg" } else { "icons/video-off.svg" },
                                if camera_on { theme::accent_soft() } else { theme::selected() },
                                if camera_on { theme::accent() } else { theme::text() },
                                if camera_on { "Turn camera off" } else { "Turn camera on" },
                                None,
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.call_camera_clicked(&call_cam, camera_on, cx);
                            }))
                        }))
                        .children(can_pictures.then(|| {
                            picture_icon_btn(
                                "call-picture-collapsed-share",
                                if share_on { "icons/monitor-off.svg" } else { "icons/monitor-up.svg" },
                                if share_on { theme::accent_soft() } else { theme::selected() },
                                if share_on { theme::accent() } else { theme::text() },
                                if share_on { "Stop sharing" } else { "Share screen" },
                                None,
                            )
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                if share_on {
                                    this.tiny_stop_share(cx);
                                } else {
                                    this.tiny_share(window, cx);
                                }
                            }))
                        }))
                        .child({
                            let collapsed_target = main_target.clone();
                            picture_icon_btn(
                                "call-picture-collapsed-popout",
                                "icons/picture-in-picture-2.svg",
                                if main_popout_open { theme::accent_soft() } else { theme::selected() },
                                if main_popout_open { theme::accent() } else { theme::text() },
                                if main_popout_open { "Bring back from pop-out" } else { "Pop out video" },
                                Some("⇧⌘O"),
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                if let Some(target) = collapsed_target.clone() {
                                    this.call_toggle_popout_for(target, cx);
                                } else {
                                    this.call_toggle_popout(cx);
                                }
                            }))
                        })
                        .child(
                            picture_icon_btn(
                                "call-picture-collapsed-full",
                                "icons/maximize.svg",
                                theme::selected(),
                                theme::text(),
                                "Full call view",
                                None,
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.call_state.stage_dismissed_for = None;
                                this.call_open_view(call_key_open.clone(), cx);
                            })),
                        )
                        .child(
                            picture_icon_btn(
                                "call-picture-collapsed-expand",
                                "icons/chevron-down.svg",
                                theme::selected(),
                                theme::text(),
                                "Expand video",
                                None,
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                this.call_state.picture_collapsed = false;
                                cx.notify();
                            })),
                        )
                        .child(
                            picture_icon_btn(
                                "call-picture-collapsed-close",
                                "icons/x.svg",
                                theme::selected(),
                                theme::text(),
                                if is_watching_peer {
                                    "Stop watching"
                                } else if stop_share_collapsed {
                                    "Stop sharing"
                                } else {
                                    "Turn camera off"
                                },
                                None,
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                if is_watching_peer {
                                    this.call_stop_watch_user(cx);
                                } else if stop_share_collapsed {
                                    this.tiny_stop_share(cx);
                                } else {
                                    this.call_ask(Request::Media(protocol::MediaRequest::Camera { on: false }), cx);
                                }
                            })),
                        ),
                );
            return Some(div().w_full().flex_none().px(px(16.)).pt(px(8.)).pb(px(4.)).child(bar));
        }

        let main_frame_dims = main_frame.as_ref().and_then(|frame| {
            (frame.frame_count() > 0).then(|| {
                let sz = frame.size(0);
                (u32::from(sz.width), u32::from(sz.height))
            })
        });
        let height = if compact {
            dock_picture_height(self.sidebar_state.width.get(), main_frame_dims)
        } else {
            let desired = self.call_state.picture_height.unwrap_or(CALL_PICTURE_DEFAULT);
            clamp_call_picture_height(desired, viewport_h)
        };

        let volume = (!compact)
            .then_some(peer_id)
            .flatten()
            .filter(|_| main_is_peer && peer_is_share)
            .and_then(|id| self.call_stream_volume(call, id, cx))
            .map(|controls| controls.absolute().bottom(px(10.)).left(px(10.)));

        let main_body = if main_popped {
            match main_target.clone() {
                Some(target) => self.call_picture_placeholder(target, compact, true, cx).into_any_element(),
                None => div().size_full().into_any_element(),
            }
        } else if let Some(frame) = main_frame {
            video_frame(frame, gpui::ObjectFit::Contain)
        } else {
            let id = peer_id.unwrap_or_default().to_owned();
            let is_watching = subscribed;
            let label = if is_watching {
                "Connecting…"
            } else if peer_is_share {
                "Watch stream"
            } else {
                "Watch camera"
            };
            div()
                .size_full()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(8.))
                .child(div().type_small().text_color(theme::on_media_soft()).child(format!(
                    "{peer_name} is {}",
                    if peer_is_share { "sharing their screen" } else { "on camera" }
                )))
                .child(
                    div()
                        .id("call-picture-watch")
                        .h(px(28.))
                        .px(px(12.))
                        .rounded_full()
                        .bg(if is_watching { theme::overlay() } else { theme::accent() })
                        .text_color(if is_watching { theme::text_soft() } else { theme::on_accent() })
                        .flex()
                        .items_center()
                        .cursor_pointer()
                        .type_micro()
                        .font_weight(theme::SEMIBOLD)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.call_watch_user(id.clone(), cx);
                        }))
                        .child(label),
                )
                .into_any_element()
        };

        let action_btn = if is_watching_peer {
            Some(
                div()
                    .id(if compact { "call-picture-stop-watch-compact" } else { "call-picture-stop-watch" })
                    .h(px(26.))
                    .px(px(8.))
                    .rounded(px(6.))
                    .bg(theme::overlay())
                    .text_color(theme::text())
                    .flex()
                    .items_center()
                    .cursor_pointer()
                    .hover(|s| s.bg(theme::pressed()))
                    .type_micro()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        this.call_stop_watch_user(cx);
                    }))
                    .child("Stop watching"),
            )
        } else if !main_is_peer && compact {
            let stop_share = matches!(main_slot, Slot::SelfShare);
            Some(
                div()
                    .id("call-picture-stop-self")
                    .h(px(26.))
                    .px(px(8.))
                    .rounded(px(6.))
                    .bg(theme::danger())
                    .text_color(theme::on_accent())
                    .flex()
                    .items_center()
                    .cursor_pointer()
                    .hover(|s| s.opacity(0.9))
                    .type_micro()
                    .font_weight(theme::SEMIBOLD)
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        if stop_share {
                            this.tiny_stop_share(cx);
                        } else {
                            this.call_ask(Request::Media(protocol::MediaRequest::Camera { on: false }), cx);
                        }
                    }))
                    .child("Stop"),
            )
        } else {
            None
        };

        let swap_btn = (!compact && pip_frame.is_some()).then(|| {
            picture_icon_btn(
                "call-picture-swap",
                "icons/arrow-right-left.svg",
                theme::overlay(),
                theme::text(),
                "Swap main video and preview",
                None,
            )
            .on_click(cx.listener(|this, _, _, cx| {
                cx.stop_propagation();
                this.call_state.picture_swap = !this.call_state.picture_swap;
                cx.notify();
            }))
        });

        let pip = pip_frame.map(|frame| {
            let (pip_w, pip_h, bottom_inset, right_inset, radius) = if compact {
                (76., 44., 6., 6., 6.)
            } else {
                let w = (height * 0.44).clamp(112., 168.).round();
                let h = (w * 9. / 16.).round();
                (w, h, 10., 10., 8.)
            };
            let base = div()
                .id(if compact { "call-picture-pip-compact" } else { "call-picture-pip" })
                .absolute()
                .bottom(px(bottom_inset))
                .right(px(right_inset))
                .w(px(pip_w))
                .h(px(pip_h))
                .rounded(px(radius))
                .overflow_hidden()
                .border_1()
                .border_color(theme::border())
                .bg(theme::media_stage())
                .shadow(theme::shadow_popover())
                .cursor_pointer()
                .hover(|s| s.border_color(theme::accent()))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());
            if pip_popped {
                let pip_target = pip_target.clone();
                base.bg(theme::raised())
                    .tooltip(tip("Playing in a separate window · Bring back", None))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        if let Some(target) = pip_target.clone() {
                            this.call_close_popout(&target, cx);
                            this.call_sync_watch_now(cx);
                        }
                    }))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(glyph("icons/picture-in-picture-2.svg", 16., theme::accent()))
            } else {
                base.tooltip(tip("Click to swap view", None))
                    .on_click(cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        this.call_state.picture_swap = !this.call_state.picture_swap;
                        cx.notify();
                    }))
                    .child(video_frame(frame, gpui::ObjectFit::Contain))
            }
        });

        let call_key_full = call_key.clone();
        let full_btn = (!compact).then(|| {
            picture_icon_btn(
                "call-picture-full",
                "icons/maximize.svg",
                theme::overlay(),
                theme::text(),
                "Full call view",
                None,
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                this.call_state.stage_dismissed_for = None;
                this.call_open_view(call_key_full.clone(), cx);
            }))
        });
        let collapse_btn = (!compact).then(|| {
            picture_icon_btn(
                "call-picture-collapse",
                "icons/chevron-up.svg",
                theme::overlay(),
                theme::text(),
                "Collapse video",
                None,
            )
            .on_click(cx.listener(|this, _, _, cx| {
                cx.stop_propagation();
                this.call_state.picture_collapsed = true;
                cx.notify();
            }))
        });

        let stop_self_share = matches!(main_slot, Slot::SelfShare);
        let close_btn = picture_icon_btn(
            if compact { "call-picture-close-compact" } else { "call-picture-close" },
            "icons/x.svg",
            theme::overlay(),
            theme::text(),
            if is_watching_peer {
                "Stop watching"
            } else if !compact {
                "Hide mini player"
            } else if stop_self_share {
                "Stop sharing"
            } else {
                "Turn camera off"
            },
            None,
        )
        .on_click(cx.listener(move |this, _, _, cx| {
            cx.stop_propagation();
            if is_watching_peer {
                this.call_stop_watch_user(cx);
            } else if !compact {
                this.call_state.picture_collapsed = true;
                cx.notify();
            } else if stop_self_share {
                this.tiny_stop_share(cx);
            } else {
                this.call_ask(Request::Media(protocol::MediaRequest::Camera { on: false }), cx);
            }
        }));

        let floating_controls = (!compact).then(|| {
            let call_cam = call.clone();
            let call_cam_right = call.clone();
            let camera_limit = call.video_limit_reason(camera_on);
            let camera_enabled = camera_limit.is_none();
            let camera_tip: SharedString = match &camera_limit {
                Some(reason) => reason.clone().into(),
                None if camera_on => "Turn camera off · Right-click to switch".into(),
                None => "Turn camera on · Right-click to pick".into(),
            };
            div()
                .absolute()
                .bottom(px(10.))
                .left_0()
                .right_0()
                .flex()
                .justify_center()
                .child(
                    div()
                        .px(px(6.))
                        .py(px(4.))
                        .rounded_full()
                        .bg(theme::overlay())
                        .border_1()
                        .border_color(theme::hairline())
                        .flex()
                        .items_center()
                        .gap(px(4.))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .child(
                            picture_circle_btn(
                                "call-picture-mute",
                                if muted { "icons/mic-off.svg" } else { "icons/mic.svg" },
                                if muted { theme::danger_soft() } else { theme::raised() },
                                if muted { theme::danger() } else { theme::text() },
                                if muted { "Unmute" } else { "Mute" },
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                this.call_mute(cx);
                            })),
                        )
                        .child(
                            picture_circle_btn(
                                "call-picture-deafen",
                                if deafened { "icons/headphone-off.svg" } else { "icons/headphones.svg" },
                                if deafened { theme::danger_soft() } else { theme::raised() },
                                if deafened { theme::danger() } else { theme::text() },
                                if deafened { "Undeafen" } else { "Deafen" },
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                this.call_deafen(cx);
                            })),
                        )
                        .children(can_pictures.then(|| {
                            picture_circle_btn(
                                "call-picture-camera",
                                if camera_on { "icons/video.svg" } else { "icons/video-off.svg" },
                                if camera_on { theme::accent_soft() } else { theme::raised() },
                                if camera_on { theme::accent() } else { theme::text() },
                                camera_tip,
                            )
                            .when(camera_enabled, |btn| {
                                btn.on_mouse_down(
                                    MouseButton::Right,
                                    cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.call_camera_picker_toggle(&call_cam_right, camera_on, cx);
                                    }),
                                )
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.call_camera_clicked(&call_cam, camera_on, cx);
                                }))
                            })
                        }))
                        .children(can_pictures.then(|| {
                            picture_circle_btn(
                                "call-picture-share",
                                if share_on { "icons/monitor-off.svg" } else { "icons/monitor-up.svg" },
                                if share_on { theme::accent_soft() } else { theme::raised() },
                                if share_on { theme::accent() } else { theme::text() },
                                if share_on { "Stop sharing" } else { "Share screen" },
                            )
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                if share_on {
                                    this.tiny_stop_share(cx);
                                } else {
                                    this.tiny_share(window, cx);
                                }
                            }))
                        }))
                        .child(
                            picture_circle_btn(
                                "call-picture-leave",
                                "icons/phone-off.svg",
                                theme::danger(),
                                theme::on_accent(),
                                "Leave call",
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                this.call_leave(cx);
                            })),
                        ),
                )
        });

        let picture_bounds = self.call_state.picture_bounds.clone();
        let call_key_dbl = call_key;
        let box_div = div()
            .id(if compact { "call-dock-picture" } else { "call-conversation-picture" })
            .relative()
            .w_full()
            .h(px(height))
            .flex_none()
            .rounded(px(if compact { theme::R_CARD } else { 10. }))
            .bg(theme::media_stage())
            .border_1()
            .border_color(theme::hairline())
            .overflow_hidden()
            .when(compact, |el| {
                el.cursor_pointer()
                    .hover(|s| s.border_color(theme::border()))
                    .tooltip(tip("Return to call", Some("⌘⇧J")))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.call_jump(cx);
                    }))
            })
            .when(!compact, |el| {
                el.on_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
                    if event.click_count() == 2 {
                        this.call_state.stage_dismissed_for = None;
                        this.call_open_view(call_key_dbl.clone(), cx);
                    }
                }))
                .child(
                    canvas(move |bounds, _, _| picture_bounds.set(Some(bounds)), |_, _, _, _| {})
                        .absolute()
                        .top_0()
                        .left_0()
                        .size_full(),
                )
            })
            .child(main_body)
            .children(volume)
            .child(
                div()
                    .absolute()
                    .top(px(8.))
                    .left(px(8.))
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(
                        div()
                            .max_w(px(if compact { 168. } else { 320. }))
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .px(px(8.))
                            .py(px(3.))
                            .rounded(px(6.))
                            .bg(theme::overlay())
                            .children(badge)
                            .child(div().min_w_0().truncate().type_micro().text_color(theme::text()).child(caption)),
                    )
                    .children(swap_btn),
            )
            .child(
                div()
                    .absolute()
                    .top(px(8.))
                    .right(px(8.))
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .children(full_btn)
                    .child({
                        let box_target = main_target.clone();
                        picture_icon_btn(
                            if compact { "call-picture-popout-compact" } else { "call-picture-popout" },
                            "icons/picture-in-picture-2.svg",
                            if main_popout_open { theme::accent_soft() } else { theme::overlay() },
                            if main_popout_open { theme::accent() } else { theme::text() },
                            if main_popout_open { "Bring back from pop-out" } else { "Pop out video" },
                            Some("⇧⌘O"),
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            if let Some(target) = box_target.clone() {
                                this.call_toggle_popout_for(target, cx);
                            } else {
                                this.call_toggle_popout(cx);
                            }
                        }))
                    })
                    .children(collapse_btn)
                    .children(action_btn)
                    .child(close_btn),
            )
            .children(floating_controls)
            .children(pip);

        if compact {
            Some(div().w_full().pb(px(6.)).child(box_div))
        } else {
            let dragging = self.layout_state.resizing == Some(super::layout::Edge::CallPicture);
            let resize_bar = div()
                .id("call-picture-resize")
                .w_full()
                .h(px(12.))
                .flex()
                .items_center()
                .justify_center()
                .cursor_row_resize()
                .tooltip(tip("Drag to resize · Double-click to reset", None))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        this.dismiss_transient_overlays(cx);
                        this.layout_state.resizing = Some(super::layout::Edge::CallPicture);
                        cx.stop_propagation();
                    }),
                )
                .on_click(cx.listener(|this, event: &ClickEvent, _, cx| {
                    if event.click_count() == 2 {
                        this.call_state.picture_height = Some(CALL_PICTURE_DEFAULT);
                        this.save_prefs(cx);
                        cx.notify();
                    }
                }))
                .child(
                    div()
                        .w(px(40.))
                        .h(px(3.))
                        .rounded_full()
                        .bg(if dragging { theme::accent() } else { theme::border() }),
                );
            Some(
                div()
                    .w_full()
                    .flex_none()
                    .px(px(16.))
                    .pt(px(10.))
                    .child(box_div)
                    .child(resize_bar),
            )
        }
    }

    /// True while any of the call's streams is playing in a pop-out window (`#267`).
    pub(in crate::gui) fn call_popout_open(&self) -> bool {
        !self.call_state.popouts.is_empty()
    }

    pub(in crate::gui) fn call_popout_target_open(&self, target: &popout::PopoutTarget) -> bool {
        self.call_state.popouts.contains_key(target)
    }

    pub(in crate::gui) fn call_popped_targets(&self) -> Vec<popout::PopoutTarget> {
        let mut targets: Vec<popout::PopoutTarget> = self.call_state.popouts.keys().cloned().collect();
        targets.sort();
        targets
    }

    /// Whether `target` is still an active stream in `call` (the exact stream exists to draw).
    pub(in crate::gui) fn call_target_live(&self, call: &Call, target: &popout::PopoutTarget) -> bool {
        if target.mine {
            match target.kind {
                PictureKind::Share => call.share_view.is_some() || stage::sending(call, Content::Share),
                PictureKind::Camera => call.self_view.is_some() || stage::sending(call, Content::Camera),
            }
        } else {
            let flagged = call.participants.iter().any(|p| {
                !p.ringing
                    && p.id == target.user_id
                    && match target.kind {
                        PictureKind::Share => p.sharing,
                        PictureKind::Camera => p.camera,
                    }
            });
            // Off Tiny a picture can come from someone whose flags say nothing of it: a Telegram
            // live stream is the chat's own, and a Signal voice call can turn to video.
            flagged || (call.conversation.network != Network::Tiny && has_picture(call, &target.user_id, target.kind))
        }
    }

    fn call_target_for_focus(&self, snapshot: &Snapshot, call: &Call) -> Option<popout::PopoutTarget> {
        let (me_id, _) = self.call_me(snapshot, call);
        match self.call_state.focus.as_ref()? {
            stage::Focus::Stream(id) => {
                if *id == me_id || id == "me" {
                    Some(popout::PopoutTarget::local(PictureKind::Share))
                } else {
                    Some(popout::PopoutTarget::remote(id.clone(), PictureKind::Share))
                }
            }
            stage::Focus::Person(id) => {
                if *id == me_id || id == "me" {
                    Some(popout::PopoutTarget::local(PictureKind::Camera))
                } else {
                    Some(popout::PopoutTarget::remote(id.clone(), PictureKind::Camera))
                }
            }
        }
    }

    fn call_local_target(&self, call: &Call) -> Option<popout::PopoutTarget> {
        let share = popout::PopoutTarget::local(PictureKind::Share);
        if self.call_target_live(call, &share) {
            return Some(share);
        }
        let camera = popout::PopoutTarget::local(PictureKind::Camera);
        self.call_target_live(call, &camera).then_some(camera)
    }

    /// The stream the generic Pop out button / shortcut acts on: focused if live, else the
    /// primary remote stream, else my own live camera or screen.
    pub(in crate::gui) fn call_primary_target(&self) -> Option<popout::PopoutTarget> {
        let snapshot = self.snapshot.as_ref()?;
        let call = self.call_shown(snapshot).filter(|c| in_call(c))?;
        if let Some(target) = self.call_target_for_focus(snapshot, &call) {
            if self.call_target_live(&call, &target) {
                return Some(target);
            }
        }
        if call.conversation.network == Network::Tiny {
            if let Some((id, share)) = tiny_primary(
                &call,
                self.call_state.focus.as_ref(),
                self.call_state.tiny_watched_share.as_deref(),
            ) {
                let kind = if share { PictureKind::Share } else { PictureKind::Camera };
                let target = popout::PopoutTarget::remote(id, kind);
                if self.call_target_live(&call, &target) {
                    return Some(target);
                }
            }
            return self.call_local_target(&call);
        }
        if let Some(picture) = call.picture.as_ref().filter(|p| !p.path.is_empty()) {
            return Some(popout::PopoutTarget::remote(picture.user_id.clone(), picture.kind));
        }
        if let Some(picture) = call.pictures.iter().find(|p| !p.path.is_empty()) {
            return Some(popout::PopoutTarget::remote(picture.user_id.clone(), picture.kind));
        }
        if let Some(stream) = call.video.iter().find(|v| v.direction == Direction::Decode) {
            let kind = if stream.content == Content::Share { PictureKind::Share } else { PictureKind::Camera };
            return Some(popout::PopoutTarget::remote(stream.source.clone(), kind));
        }
        if let Some(person) = call.participants.iter().find(|p| !p.ringing && (p.sharing || p.camera)) {
            let kind = if person.sharing { PictureKind::Share } else { PictureKind::Camera };
            return Some(popout::PopoutTarget::remote(person.id.clone(), kind));
        }
        self.call_local_target(&call)
    }

    /// Opens one exact stream in its own pop-out window. A remote share is watched first so it
    /// keeps decoding while its pop-out is open.
    pub(in crate::gui) fn call_open_popout(
        &mut self,
        target: popout::PopoutTarget,
        cx: &mut Context<Self>,
    ) {
        if crate::gui::phone::active() || self.call_state.popouts.contains_key(&target) {
            return;
        }
        let Some(snapshot) = self.snapshot.as_ref() else {
            return;
        };
        let Some(call) = self.call_shown(snapshot).filter(|c| in_call(c)) else {
            return;
        };
        if !self.call_target_live(&call, &target) {
            return;
        }
        let saved = self.call_state.popout_frames.get(&target.kind).copied();
        let others: Vec<_> = self.call_state.popouts.values().copied().collect();
        let shell = cx.weak_entity();
        let open_target = target;
        cx.defer(move |cx| {
            let taken: Vec<(f32, f32)> = others
                .iter()
                .filter_map(|other| other.update(cx, |_, window, _| window.bounds().origin).ok())
                .map(|at| (f32::from(at.x), f32::from(at.y)))
                .collect();
            if let Some(handle) = popout::open(shell.clone(), open_target.clone(), saved, &taken, cx) {
                let still = shell
                    .update(cx, |this, cx| {
                        let Some(call) = this
                            .snapshot
                            .as_ref()
                            .and_then(|s| this.call_shown(s))
                            .filter(|c| in_call(c))
                        else {
                            cx.notify();
                            return false;
                        };
                        if !this.call_target_live(&call, &open_target) {
                            cx.notify();
                            return false;
                        }
                        // Subscribe only once the window exists, so a failed open leaves no state behind.
                        if !open_target.mine && open_target.kind == PictureKind::Share {
                            match call.conversation.network {
                                Network::Tiny => {
                                    if this.call_state.tiny_watched_share.as_deref()
                                        != Some(open_target.user_id.as_str())
                                    {
                                        this.call_watch(open_target.user_id.clone(), cx);
                                    }
                                }
                                Network::Discord => {
                                    if !this.call_state.discord_watched_shares.contains(&open_target.user_id) {
                                        this.call_state
                                            .discord_watched_shares
                                            .push(open_target.user_id.clone());
                                    }
                                }
                                _ => {}
                            }
                        }
                        this.call_state.popouts.insert(open_target.clone(), handle);
                        this.call_sync_watch_now(cx);
                        cx.notify();
                        true
                    })
                    .unwrap_or(false);
                if !still {
                    let _ = handle.update(cx, |_, window, _| window.remove_window());
                }
            }
        });
    }

    pub(in crate::gui) fn call_close_popout(
        &mut self,
        target: &popout::PopoutTarget,
        cx: &mut Context<Self>,
    ) {
        let Some(handle) = self.call_state.popouts.remove(target) else {
            return;
        };
        cx.notify();
        cx.defer(move |cx| {
            let _ = handle.update(cx, |_, window, _| window.remove_window());
        });
    }

    /// Closes remote screen-share pop-outs; `only_user` limits it to one presenter's share.
    pub(in crate::gui) fn call_close_share_popouts(
        &mut self,
        only_user: Option<&str>,
        cx: &mut Context<Self>,
    ) {
        let targets: Vec<popout::PopoutTarget> = self
            .call_state
            .popouts
            .keys()
            .filter(|target| !target.mine && target.kind == PictureKind::Share)
            .filter(|target| only_user.is_none_or(|id| target.user_id == id))
            .cloned()
            .collect();
        let mut closed = false;
        for target in targets {
            if self.call_state.popouts.contains_key(&target) {
                self.call_close_popout(&target, cx);
                closed = true;
            }
        }
        if closed {
            self.call_sync_watch_now(cx);
        }
    }

    pub(in crate::gui) fn call_close_all_popouts(&mut self, cx: &mut Context<Self>) {
        let handles: Vec<_> = self.call_state.popouts.drain().map(|(_, handle)| handle).collect();
        if handles.is_empty() {
            return;
        }
        cx.notify();
        cx.defer(move |cx| {
            for handle in handles {
                let _ = handle.update(cx, |_, window, _| window.remove_window());
            }
        });
    }

    /// Closes pop-outs whose exact stream ended, or every pop-out when the call did.
    pub(in crate::gui) fn call_reconcile_popouts(&mut self, call: Option<&Call>, cx: &mut Context<Self>) {
        let invalid: Vec<popout::PopoutTarget> = self
            .call_state
            .popouts
            .keys()
            .filter(|target| match call {
                Some(call) if in_call(call) => !self.call_target_live(call, target),
                _ => true,
            })
            .cloned()
            .collect();
        for target in invalid {
            self.call_close_popout(&target, cx);
        }
    }

    pub(in crate::gui) fn call_toggle_popout_for(
        &mut self,
        target: popout::PopoutTarget,
        cx: &mut Context<Self>,
    ) {
        if self.call_state.popouts.contains_key(&target) {
            self.call_close_popout(&target, cx);
            self.call_sync_watch_now(cx);
        } else {
            self.call_open_popout(target, cx);
        }
    }

    pub(in crate::gui) fn call_toggle_popout(&mut self, cx: &mut Context<Self>) {
        let Some(target) = self.call_primary_target() else {
            return;
        };
        self.call_toggle_popout_for(target, cx);
    }

    pub(in crate::gui) fn call_refresh_popout(&self, cx: &mut Context<Self>) {
        let handles: Vec<_> = self.call_state.popouts.values().copied().collect();
        if handles.is_empty() {
            return;
        }
        cx.defer(move |cx| {
            for handle in handles {
                let _ = handle.update(cx, |_, _, cx| cx.notify());
            }
        });
    }

    /// Optional setting (V26): automatically pop out a watched remote screen share when the main
    /// window loses focus.
    pub(in crate::gui) fn call_auto_popout_on_blur(&mut self, main_active: bool, cx: &mut Context<Self>) {
        // A pop-out of mine taking the focus is no reason for a second one.
        if crate::gui::phone::active() || main_active || self.call_popout_open() || !super::app::prefs::choices().auto_popout_call {
            return;
        }
        let Some(snapshot) = self.snapshot.as_ref() else {
            return;
        };
        let Some(call) = self.call_shown(snapshot) else {
            return;
        };
        let focus = match &self.call_state.focus {
            Some(stage::Focus::Stream(id)) | Some(stage::Focus::Person(id)) => Some(id.as_str()),
            None => None,
        };
        let Some(target) = popout::auto_popout_target(
            Some(&call),
            self.call_state.tiny_watched_share.as_deref(),
            focus,
        ) else {
            return;
        };
        self.call_open_popout(target, cx);
    }

    /// Reads the current call and one exact stream's already-decoded frame for `CallPopout`.
    pub(super) fn call_popout_snapshot(&self, target: &popout::PopoutTarget) -> Option<PopoutSnapshot> {
        let snapshot = self.snapshot.as_ref()?;
        let call = self.call_shown(snapshot).filter(|c| in_call(c))?;
        if !self.call_target_live(&call, target) {
            return None;
        }
        let subject = Subject::of(self, snapshot, &call);
        let (main_frame, live_badge, title, speaker, speaker_name, speaker_speaking) = if target.mine {
            let frame = self.call_self_frame(Some(&call), target.kind == PictureKind::Share);
            let (me_id, me_name) = self.call_me(snapshot, &call);
            let _ = me_id;
            let (label, live) = match target.kind {
                PictureKind::Share => ("Your screen".to_owned(), true),
                PictureKind::Camera => ("Your camera".to_owned(), false),
            };
            (frame, live, label, None, me_name, call.speaking)
        } else {
            let speaker = call.participants.iter().find(|p| p.id == target.user_id);
            let name = speaker
                .map(|p| p.name.clone())
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| subject.title.clone());
            let is_share = target.kind == PictureKind::Share;
            let label = format!("{name}'s {}", if is_share { "screen" } else { "camera" });
            let frame = self.call_frame(Some(&call), &target.user_id, target.kind);
            let speaking = speaker.is_some_and(|p| p.speaking);
            (frame, is_share, label, speaker, name, speaking)
        };
        let speaker_avatar = self.call_speaker_avatar(&call, speaker, subject.avatar.as_ref());
        let camera_on = call.self_view.is_some()
            || call.video.iter().any(|v| v.direction == Direction::Encode && v.content == Content::Camera);
        let share_on = call.share_view.is_some()
            || call.video.iter().any(|v| v.direction == Direction::Encode && v.content == Content::Share);
        let can_pictures = call.state == CallState::Joined && protocol::call_pictures(call.conversation.network);

        Some(PopoutSnapshot {
            title,
            muted: call.muted || call.deafened,
            camera_on,
            share_on,
            can_pictures,
            main_frame,
            speaker_name,
            speaker_speaking,
            speaker_avatar,
            live_badge,
        })
    }

    /// Synchronizes the floating screen-share viewer HUD with the active call: opens it
    /// automatically when sharing begins, highlights viewer join/leave changes, and closes it
    /// when sharing stops.
    fn call_sync_share_hud(&mut self, call: &Call, cx: &mut Context<Self>) {
        if crate::gui::phone::active() || cfg!(feature = "gui-shot") {
            return;
        }
        let sharing = super::streamer::sharing(Some(call));
        if !sharing {
            self.call_close_share_hud(cx);
            self.call_state.share_hud_dismissed = false;
            self.call_state.share_hud_viewers.clear();
            self.call_state.share_hud_activity = None;
            self.call_state.share_hud_flash_timer = None;
            return;
        }
        if call.viewers != self.call_state.share_hud_viewers {
            if let Some((text, joined)) =
                share_hud::viewer_activity_diff(&self.call_state.share_hud_viewers, &call.viewers)
            {
                let hold = Duration::from_secs(if joined { 5 } else { 4 });
                self.call_state.share_hud_activity = Some(share_hud::ViewerActivity {
                    text,
                    joined,
                    until: Instant::now() + hold,
                });
                self.call_state.share_hud_flash_timer = Some(cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(hold + Duration::from_millis(50)).await;
                    let _ = this.update(cx, |this, cx| {
                        if this
                            .call_state
                            .share_hud_activity
                            .as_ref()
                            .is_some_and(|a| Instant::now() >= a.until)
                        {
                            this.call_state.share_hud_activity = None;
                            this.call_refresh_share_hud(cx);
                        }
                    });
                }));
            }
            self.call_state.share_hud_viewers = call.viewers.clone();
        }
        if self.call_state.share_hud.is_none() && !self.call_state.share_hud_dismissed {
            self.call_open_share_hud(cx);
        } else {
            self.call_refresh_share_hud(cx);
        }
    }

    pub(in crate::gui) fn call_open_share_hud(&mut self, cx: &mut Context<Self>) {
        if crate::gui::phone::active() || self.call_state.share_hud.is_some() {
            return;
        }
        let call = self.snapshot.as_ref().and_then(|s| self.call_shown(s));
        if !super::streamer::sharing(call.as_ref()) {
            return;
        }
        self.call_state.share_hud_dismissed = false;
        let shell = cx.weak_entity();
        let saved = self.call_state.share_hud_pos;
        cx.defer(move |cx| {
            if let Some(handle) = share_hud::open(shell.clone(), saved, cx) {
                let _ = shell.update(cx, |this, cx| {
                    this.call_state.share_hud = Some(handle);
                    cx.notify();
                });
            }
        });
    }

    pub(in crate::gui) fn call_close_share_hud(&mut self, cx: &mut Context<Self>) {
        let Some(handle) = self.call_state.share_hud.take() else {
            return;
        };
        cx.notify();
        cx.defer(move |cx| {
            let _ = handle.update(cx, |_, window, _| window.remove_window());
        });
    }

    pub(in crate::gui) fn call_toggle_share_hud(&mut self, cx: &mut Context<Self>) {
        if self.call_state.share_hud.is_some() {
            self.call_state.share_hud_dismissed = true;
            self.call_close_share_hud(cx);
        } else {
            self.call_open_share_hud(cx);
        }
    }

    pub(in crate::gui) fn call_refresh_share_hud(&self, cx: &mut Context<Self>) {
        let Some(handle) = self.call_state.share_hud else {
            return;
        };
        cx.defer(move |cx| {
            let _ = handle.update(cx, |_, _, cx| cx.notify());
        });
    }

    /// Reads the current screen-share state and viewer list for [`share_hud::ShareHud`].
    pub(super) fn call_share_hud_snapshot(&self) -> Option<share_hud::ShareHudSnapshot> {
        let snapshot = self.snapshot.as_ref()?;
        let call = self.call_shown(snapshot).filter(|c| super::streamer::sharing(Some(c)))?;
        let source_name = self
            .tiny_state
            .shared
            .as_ref()
            .map(|s| s.name.clone())
            .unwrap_or_else(|| "Sharing".to_owned());
        let viewers = call
            .viewers
            .iter()
            .map(|v| {
                let avatar = self.call_speaker_avatar(&call, Some(v), None);
                share_hud::HudViewer {
                    id: v.id.clone(),
                    name: v.name.clone(),
                    avatar,
                }
            })
            .collect();
        Some(share_hud::ShareHudSnapshot {
            source_name,
            muted: call.muted || call.deafened,
            viewers,
            activity: self.call_state.share_hud_activity.clone(),
        })
    }

    /// A join was asked for here: a new room that follows is not a moderator's move.
    pub(in crate::gui) fn call_asked(&mut self) {
        self.call_state.asked = Some(Instant::now());
    }

    /// Friend picker popover for adding friends to a Discord 1:1 or group DM call.
    /// Filtered to `Relation::Friend` on the call's account, excluding people already in the call,
    /// and respecting Discord's 10-person group DM ceiling.
    pub(super) fn call_add_people_menu(&self, call: &Call, cx: &mut Context<Self>) -> Div {
        const LIMIT: usize = 10;
        let account = call.conversation.account();
        let me = self
            .snapshot
            .as_ref()
            .and_then(|snap| snap.accounts.iter().find(|a| a.key == account))
            .map(|a| a.me.clone())
            .unwrap_or_default();
        let in_call_ids: std::collections::HashSet<&str> = call.participants.iter().map(|p| p.id.as_str()).collect();
        let seats_left = LIMIT.saturating_sub(call.participants.len() + 1);
        let candidates: Vec<protocol::Person> = self
            .people_state
            .hub()
            .friends(&account)
            .into_iter()
            .filter(|p| p.key.id != me && !in_call_ids.contains(p.key.id.as_str()))
            .collect();
        let rows: Vec<AnyElement> = if seats_left == 0 {
            vec![div()
                .px(px(12.))
                .py(px(8.))
                .type_small()
                .text_color(theme::text_faint())
                .child("This group call is full (10 people).")
                .into_any_element()]
        } else if candidates.is_empty() {
            vec![div()
                .px(px(12.))
                .py(px(8.))
                .type_small()
                .text_color(theme::text_faint())
                .child("No other friends available to add.")
                .into_any_element()]
        } else {
            candidates
                .into_iter()
                .map(|friend| {
                    let person_id = friend.key.id.clone();
                    let face = self.person_picture(&friend.key, cx);
                    let avatar = super::components::Avatar::new(&friend.key, &friend.name, 22.).image_at(face).build();
                    div()
                        .id(SharedString::from(format!("call-add-friend-{person_id}")))
                        .w_full()
                        .h(px(32.))
                        .flex_none()
                        .px(px(10.))
                        .rounded(px(6.))
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .cursor_pointer()
                        .hover(|s| s.bg(theme::hover()))
                        .text_size(px(13.))
                        .text_color(theme::text())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.call_menu_close(cx);
                            this.call_ask(Request::CallAddPeople { people: vec![person_id.clone()] }, cx);
                        }))
                        .child(avatar)
                        .child(div().flex_1().min_w_0().truncate().child(friend.name))
                        .into_any_element()
                })
                .collect()
        };
        div()
            .flex()
            .flex_col()
            .child(
                div()
                    .h(px(26.))
                    .flex_none()
                    .px(px(10.))
                    .flex()
                    .items_center()
                    .justify_between()
                    .text_size(px(11.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme::text_faint())
                    .child("Add friends to call")
                    .child(format!("{seats_left} left")),
            )
            .child(
                div()
                    .id("call-add-people-rows")
                    .max_h(px(260.))
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .children(rows),
            )
    }

    /// The name of whoever was in this call with me and is not any more.
    pub(super) fn call_left_alone(&self, call: &Call) -> Option<String> {
        if call.state != CallState::Joined || call.participants.iter().any(|p| !p.ringing) {
            return None;
        }
        #[cfg(feature = "gui-shot")]
        if let Some(left) = shot::left() {
            return Some(left);
        }
        let was = self.call_state.was.as_ref().filter(|was| was.conversation == call.conversation)?;
        was.peer.clone()
    }

    /// What the last request about the call was refused with, for the channel stage.
    pub(in crate::gui) fn call_refused(&self) -> Option<&str> {
        self.call_state.error.as_deref()
    }

    /// One request about the call, asked off the main thread. chatd answers the outcome as a
    /// `Change::Call`; only a refusal is kept, to be shown in the dock and by the composer.
    pub(in crate::gui) fn call_ask(&mut self, request: Request, cx: &mut Context<Self>) {
        self.call_state.error = None;
        cx.spawn(async move |this, cx| {
            let answer = cx.background_executor().spawn(async move { ask(&request) }).await;
            let refused = match answer {
                Ok(Response::Error { detail, .. }) => Some(detail),
                Ok(_) => None,
                Err(err) => Some(crate::client::trouble_words("call", &err)),
            };
            let _ = this.update(cx, |this, cx| {
                if refused.is_some() {
                    this.call_state.error = refused.clone();
                    this.refused = refused;
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Tiny group calls, and the call shots, add people through the picker. No count limits it.
    fn call_add_picker(&self, call: &Call, kind: ConversationKind) -> bool {
        #[cfg(feature = "gui-shot")]
        if shot::adds_people() {
            return true;
        }
        call.conversation.network == Network::Tiny
            && matches!(kind, ConversationKind::Direct | ConversationKind::Group)
            && matches!(call.state, CallState::Joined | CallState::Reconnecting)
            && self
                .snapshot
                .as_ref()
                .and_then(|snapshot| snapshot.account(&call.conversation.account()))
                .is_some_and(|status| status.can.group_calls)
    }

    fn call_now(&self) -> Option<&Call> {
        self.snapshot.as_ref()?.call.as_ref()
    }

    /// The call the dock draws: chatd's, else the one that could not even be asked for.
    pub(super) fn call_shown(&self, snapshot: &Snapshot) -> Option<Call> {
        #[cfg(feature = "gui-shot")]
        if shot::tiny() {
            // A made-up Tiny call is in the room I sit in on the server on show.
            let mut call = shot::call(snapshot)?;
            call.conversation = self.tiny_shot_room()?;
            // Everyone else in the room's call is in its encrypted group, named as chatd names
            // a Tiny call's roster.
            let others = self.tiny_shot_others(&call.conversation.id);
            call.security = shot::security(&others.iter().map(|(id, _)| id.clone()).collect::<Vec<_>>());
            if call.participants.is_empty() {
                call.participants = others.into_iter().map(|(id, name)| protocol::Participant { id, name, ..Default::default() }).collect();
            }
            return Some(call);
        }
        drawn(shown(snapshot), self.call_state.local.as_ref(), self.call_state.connecting.as_ref())
    }

    /// Draws a call just asked for as Connecting before chatd has said a word about it.
    pub(in crate::gui) fn call_connecting_now(&mut self, conversation: Key, (muted, deafened): (bool, bool), cx: &mut Context<Self>) {
        self.call_state.connecting = Some(bare_call(conversation, CallState::Connecting, muted, deafened));
        cx.notify();
    }

    /// The ask for that call was answered: chatd's state is the truth now. An ask that worked
    /// keeps the drawing a moment longer when chatd's call has not reached this window yet, so
    /// the dock does not blink out between the two; one that failed drops it at once.
    pub(in crate::gui) fn call_connecting_over(&mut self, worked: bool, cx: &mut Context<Self>) {
        if connecting_settled(worked, self.call_now()) {
            self.call_state.connecting = None;
            cx.notify();
            return;
        }
        // Only the join this timer was armed for is let go of: a later one has its own.
        let kept = self.call_state.connecting.as_ref().map(|call| call.conversation.clone());
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_secs(2)).await;
            let _ = this.update(cx, |this, cx| {
                if expire_connecting(&mut this.call_state.connecting, kept.as_ref()) {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn call_set(&mut self, muted: bool, deafened: bool, cx: &mut Context<Self>) {
        self.call_ask(Request::CallSet { muted, deafened }, cx);
    }

    /// ⌘⇧M. Unmuting while deafened also undeafens: I cannot talk to people I cannot hear.
    pub(super) fn call_mute(&mut self, cx: &mut Context<Self>) {
        let Some(call) = self.call_now() else {
            return;
        };
        if !matches!(call.state, CallState::RingingOut | CallState::Connecting | CallState::Joined) {
            return;
        }
        if call.server_muted || call.suppressed {
            return;
        }
        let (muted, deafened) = (call.muted, call.deafened);
        if deafened {
            self.call_state.mute_before_deafen = None;
            self.call_set(false, false, cx);
        } else {
            self.call_set(!muted, false, cx);
        }
    }

    /// ⌘⇧D. Deafening mutes too; undeafening puts the mute back as it was.
    pub(super) fn call_deafen(&mut self, cx: &mut Context<Self>) {
        let Some(call) = self.call_now() else {
            return;
        };
        if call.state != CallState::Joined || call.server_deafened {
            return;
        }
        let (muted, deafened) = (call.muted, call.deafened);
        if deafened {
            let before = self.call_state.mute_before_deafen.take().unwrap_or(muted);
            self.call_set(before, false, cx);
        } else {
            self.call_state.mute_before_deafen = Some(muted);
            self.call_set(true, true, cx);
        }
    }

    /// ⌘⇧H: leave, cancel, or dismiss a failure. A ring coming in is declined, not left.
    pub(super) fn call_leave(&mut self, cx: &mut Context<Self>) {
        // What only this window shows goes without asking anyone.
        let state = &mut self.call_state;
        let asked = state.connecting.take();
        if state.local.take().is_some() | state.ended.take().is_some() | state.confirm.take().is_some() | asked.is_some() {
            cx.notify();
        }
        // A join that chatd has not yet shown is still on its way: cancelling it is the same ask
        // as the Cancel button beside it.
        if asked.is_some_and(|call| call.conversation.network == Network::Tiny) {
            self.tiny_leave(cx);
        }
        match self.call_now().map(|call| &call.state) {
            None | Some(CallState::RingingIn { .. }) => {}
            Some(_) => {
                self.call_state.leaving = true;
                self.call_ask(Request::CallEnd, cx);
            }
        }
    }

    /// ⌘⇧A.
    pub(super) fn call_accept(&mut self, cx: &mut Context<Self>) {
        let Some((ring, confirm)) = self.snapshot.as_ref().and_then(incoming_action) else { return };
        let conversation = ring.conversation.clone();
        if confirm {
            let CallState::RingingIn { from } = &ring.state else { return };
            self.call_state.confirm = Some(Confirm { conversation, title: from.clone(), answer: true });
            cx.notify();
        } else {
            self.call_begin(vec![Request::CallAccept], conversation, cx);
        }
    }

    /// Decline the incoming call, including one waiting beside an active call.
    pub(super) fn call_decline(&mut self, cx: &mut Context<Self>) {
        if self.snapshot.as_ref().and_then(incoming_action).is_some() {
            self.call_ask(Request::CallDecline, cx);
        }
    }

    /// Toggles the reminder subscription on a scheduled Telegram video chat (`#465`).
    pub(in crate::gui) fn group_call_subscribe(&mut self, conversation: Key, subscribed: bool, cx: &mut Context<Self>) {
        self.call_ask(Request::GroupCallSubscribe { conversation, subscribed }, cx);
    }

    /// Starts a scheduled Telegram video chat now (or starts a fresh one) (`#465`).
    pub(in crate::gui) fn group_call_start(&mut self, conversation: Key, cx: &mut Context<Self>) {
        self.call_ask(Request::GroupCallStart { conversation }, cx);
    }

    /// Schedules a Telegram group/channel video chat (`#465`).
    pub(in crate::gui) fn group_call_schedule(
        &mut self,
        conversation: Key,
        schedule_date: i64,
        title: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.call_ask(Request::GroupCallSchedule { conversation, schedule_date, title }, cx);
    }

    /// ⌘⇧J: opens the conversation the call is in.
    pub(super) fn call_jump(&mut self, cx: &mut Context<Self>) {
        let Some(snapshot) = &self.snapshot else {
            return;
        };
        let Some(call) = self.call_shown(snapshot) else {
            return;
        };
        let title = Subject::of(self, snapshot, &call).title;
        self.call_go(call.conversation, &title, cx);
    }

    /// Rings or joins. A failed call in the dock is replaced by the new one. A call that is up
    /// somewhere else is not left without a word: the dock asks first.
    pub(in crate::gui) fn call_start(&mut self, conversation: Key, cx: &mut Context<Self>) {
        if let Some(call) = self.call_now() {
            if call.conversation == conversation && !matches!(call.state, CallState::Failed { .. })
            {
                self.call_show_stage(&conversation, cx);
                return;
            }
        }
        let busy = self.call_now().filter(|call| {
            call.conversation != conversation && !matches!(call.state, CallState::Failed { .. } | CallState::RingingIn { .. })
        });
        if busy.is_some() {
            let known = self.snapshot.as_ref().and_then(|snapshot| snapshot.open.as_ref()).filter(|open| open.key == conversation);
            let row = known.cloned().or_else(|| self.sidebar_state.find(&self.trees, &conversation));
            let title = row.map_or_else(|| "this call".to_owned(), |row| row.title);
            self.call_state.confirm = Some(Confirm { conversation, title, answer: false });
            self.call_menu_set(None, cx);
            cx.notify();
            return;
        }
        if conversation.network == Network::Telegram && self.telegram_is_group_or_channel(&conversation) {
            self.telegram_join_group_call(conversation, None, false, cx);
            return;
        }
        self.call_begin(vec![Request::CallStart { conversation: conversation.clone() }], conversation, cx);
    }

    /// Places an outgoing 1:1 video call (`video: true` on `phone.requestCall`).
    #[allow(dead_code)]
    pub(in crate::gui) fn call_start_video(&mut self, conversation: Key, cx: &mut Context<Self>) {
        self.call_begin(vec![Request::CallStartVideo { conversation: conversation.clone() }], conversation, cx);
    }

    /// "Leave & call": leaves the call that is up, then starts the one that was asked for.
    pub(super) fn call_confirmed(&mut self, cx: &mut Context<Self>) {
        let Some(confirm) = self.call_state.confirm.take() else {
            return;
        };
        self.call_state.leaving = true;
        let next = if confirm.answer {
            Request::CallAccept
        } else {
            Request::CallStart { conversation: confirm.conversation.clone() }
        };
        self.call_begin(vec![Request::CallEnd, next], confirm.conversation, cx);
    }

    pub(super) fn call_stay(&mut self, cx: &mut Context<Self>) {
        self.call_state.confirm = None;
        cx.notify();
    }

    /// Makes sure the microphone may be used, then asks chatd for `requests` in order. All of
    /// it off the main thread: the system's prompt can stay up as long as the user likes.
    fn call_begin(&mut self, requests: Vec<Request>, conversation: Key, cx: &mut Context<Self>) {
        self.call_asked();
        self.call_show_stage(&conversation, cx);
        // Answering a ring starts mediad, which takes a moment: say so now, not when it is up.
        if requests.iter().any(|request| matches!(request, Request::CallAccept)) {
            self.call_state.connecting = Some(bare_call(conversation.clone(), CallState::Connecting, false, false));
        }
        let state = &mut self.call_state;
        (state.error, state.local, state.ended, state.rating, state.rating_timer) = (None, None, None, None, None);
        // A call asked for here opens full-screen on a phone.
        state.phone.minimised = false;
        // The phone's platform says when the microphone is refused (`phone::hooks`).
        let phone_denied = phone::hooks::denied(Permission::Microphone);
        cx.notify();
        cx.spawn(async move |this, cx| {
            let work = async move {
                // A picture of the dock never asks anyone for the microphone.
                let allowed = cfg!(feature = "gui-shot") || (!phone_denied && permission::ensure() != permission::Microphone::Denied);
                if !allowed {
                    return Err(None);
                }
                for request in &requests {
                    match ask(request) {
                        Ok(Response::Error { detail, .. }) => return Err(Some(detail)),
                        Ok(_) => {}
                        Err(err) => return Err(Some(crate::client::trouble_words("call", &err))),
                    }
                }
                Ok(())
            };
            let outcome = cx.background_executor().spawn(work).await;
            let _ = this.update(cx, |this, cx| {
                this.call_connecting_over(matches!(outcome, Ok(())), cx);
                match outcome {
                    Ok(()) => {}
                    Err(Some(refused)) => {
                        this.call_state.error = Some(refused.clone());
                        this.refused = Some(refused);
                    }
                    // Denied: no call was asked for. The dock says so, as it says any failure.
                    Err(None) => {
                        let reason = CallFailure::Audio;
                        let state = CallState::Failed { reason, detail: permission::DENIED.to_owned() };
                        this.call_state.local = Some(bare_call(conversation, state, false, false));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Asks where the official app takes this conversation's call and opens it there. mediad is
    /// never started for this. What the adapter refuses is shown, not swallowed.
    pub(super) fn call_handoff(&mut self, conversation: Key, cx: &mut Context<Self>) {
        let network = conversation.network;
        self.call_state.error = None;
        cx.spawn(async move |this, cx| {
            // Ok(Some(url)): a phone opens it below, on the UI thread, through GPUI.
            let work = async move {
                match ask(&Request::Handoff { conversation }) {
                    Ok(Response::Link { url }) if super::links_through_gpui() => checked_link(&url).map(|()| Some(url)),
                    Ok(Response::Link { url }) => open(&url).map(|()| None),
                    Ok(Response::Error { detail, .. }) => Err(detail),
                    Ok(_) => Err(crate::client::OTHER_ANSWER.to_owned()),
                    Err(err) => Err(crate::client::trouble_words("call", &err)),
                }
            };
            let outcome = cx.background_executor().spawn(work).await;
            let _ = this.update(cx, |this, cx| {
                match outcome {
                    Ok(Some(url)) => {
                        cx.open_url(&url);
                        this.toast(Some(("icons/external-link.svg", theme::text_soft())), handoff_toast(network), cx);
                    }
                    Ok(None) => {
                        this.toast(Some(("icons/external-link.svg", theme::text_soft())), handoff_toast(network), cx);
                    }
                    Err(refused) => {
                        this.call_state.error = Some(refused.clone());
                        this.refused = Some(refused);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Lists the soundboard for this Discord channel once. A later open of the same channel
    /// keeps the list it already has.
    pub(in crate::gui) fn call_load_sounds(&mut self, conversation: Key, cx: &mut Context<Self>) {
        if self.call_state.sound_for.as_ref() == Some(&conversation) {
            return;
        }
        self.call_state.sound_for = Some(conversation.clone());
        self.call_state.sound_loading = true;
        cx.spawn(async move |this, cx| {
            let answer = cx.background_executor().spawn(async move { ask(&Request::Soundboard { conversation }) }).await;
            let _ = this.update(cx, |this, cx| {
                this.call_state.sound_loading = false;
                match answer {
                    Ok(Response::Soundboard { sounds }) => this.call_state.sounds = sounds,
                    Ok(Response::Error { detail, .. }) => {
                        this.call_state.error = Some(detail.clone());
                        this.refused = Some(detail);
                    }
                    Err(err) => {
                        let detail = crate::client::trouble_words("call", &err);
                        this.call_state.error = Some(detail.clone());
                        this.refused = Some(detail);
                    }
                    Ok(_) => {}
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Opens or closes the soundboard popover and loads its sounds the first time.
    pub(super) fn call_soundboard_toggle(&mut self, conversation: Key, cx: &mut Context<Self>) {
        if self.call_menu() == Some(Menu::Soundboard) {
            self.call_menu_set(None, cx);
            return;
        }
        self.call_menu_set(Some(Menu::Soundboard), cx);
        self.call_load_sounds(conversation, cx);
    }

    /// Stars or unstars a soundboard sound. The list is the same one Settings stores.
    pub(in crate::gui) fn call_soundboard_favorite(&mut self, id: &str, cx: &mut Context<Self>) {
        use protocol::settings::{GLOBAL, SOUNDBOARD_FAVORITES};
        let stored = crate::gui::app::prefs::values().stored(GLOBAL, SOUNDBOARD_FAVORITES).unwrap_or("").to_owned();
        let next = discord_ux::toggle_favorite(&stored, id);
        let value = (!next.is_empty()).then_some(next);
        let mut values = crate::gui::app::prefs::values();
        values.set(GLOBAL, SOUNDBOARD_FAVORITES, value.clone());
        crate::gui::app::prefs::set_values(values);
        self.call_ask(Request::Set { scope: GLOBAL.to_owned(), key: SOUNDBOARD_FAVORITES.to_owned(), value }, cx);
    }

    /// Closes the call stage and remembers which call, so Show chat stays in the conversation
    /// until a new call starts or the user chooses Show call.
    pub(in crate::gui) fn call_dismiss_view(&mut self, cx: &mut Context<Self>) {
        let active = self.snapshot.as_ref().and_then(|snapshot| {
            self.call_shown(snapshot)
                .filter(|call| !matches!(call.state, CallState::Failed { .. }))
                .map(|call| call.conversation)
        });
        if let Some(key) = active {
            self.call_state.stage_dismissed_for = Some(key);
        }
        self.call_state.view = None;
        if !self.call_now().is_some_and(|c| c.conversation.network == Network::Tiny) {
            self.call_state.focus = None;
        }
        cx.notify();
    }

    /// Opens the main-pane stage for a direct or group call. A Tiny voice room stays on its page.
    fn call_show_stage(&mut self, conversation: &Key, cx: &mut Context<Self>) {
        self.call_state.stage_dismissed_for = None;
        if opens_call_stage(self.tiny_room(conversation).is_some()) {
            self.call_open_view(conversation.clone(), cx);
        }
    }

    /// Header pill back to the stage of the open conversation's live call, once that stage is closed.
    pub(in crate::gui) fn call_return_stage_pill(&self, snapshot: &Snapshot, cx: &mut Context<Self>) -> Option<AnyElement> {
        let call = self.call_shown(snapshot).filter(|call| !matches!(call.state, CallState::Failed { .. }))?;
        if snapshot.open.as_ref().map(|open| &open.key) != Some(&call.conversation) {
            return None;
        }
        if self.call_state.view.as_ref() == Some(&call.conversation) {
            return None;
        }
        let icon_name = if call_has_video(&call) { "icons/video.svg" } else { "icons/phone.svg" };
        let key = call.conversation.clone();
        let clock = self.call_stage_clock(&call, cx);
        let show_count = clock.is_none();
        let count = call_people_count(&call);
        Some(
            div()
                .id("call-return-stage")
                .flex_none()
                .h(px(28.))
                .px(px(10.))
                .rounded(px(14.))
                .bg(theme::positive())
                .text_color(theme::on_accent())
                .hover(|style| style.opacity(0.88))
                .flex()
                .items_center()
                .gap(px(6.))
                .text_size(px(12.))
                .font_weight(FontWeight::MEDIUM)
                .cursor_pointer()
                .tooltip(tip("Show call", None))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.call_state.stage_dismissed_for = None;
                    this.call_open_view(key.clone(), cx);
                }))
                .child(glyph(icon_name, 13., theme::on_accent()))
                .child("Show call")
                .children(clock)
                .when(show_count, |pill| pill.child(count.to_string()))
                .into_any_element(),
        )
    }

    /// A small header pill while a call is live elsewhere, taking you back to it in one click.
    pub(super) fn call_live_hint(&self, snapshot: &Snapshot, cx: &mut Context<Self>) -> Option<Stateful<Div>> {
        self.call_live_hint_sized(snapshot, false, cx)
    }

    /// Header live-call hint with a compact `28×28` icon-only mode for narrow conversation headers.
    #[allow(dead_code)]
    pub(super) fn call_live_hint_sized(&self, snapshot: &Snapshot, compact: bool, cx: &mut Context<Self>) -> Option<Stateful<Div>> {
        if super::phone::active() {
            return None;
        }
        let open = snapshot.open.as_ref()?;
        let call = self.call_shown(snapshot).filter(|call| in_call(call) && call.conversation != open.key)?;
        let subject = Subject::of(self, snapshot, &call);
        let label = format!("In call · {}", subject.title);
        Some(
            div()
                .id("call-live-hint")
                .flex_none()
                .h(px(28.))
                .when(compact, |el| el.w(px(28.)).justify_center())
                .when(!compact, |el| el.px(px(10.)).gap(px(6.)))
                .rounded(px(theme::R_CONTROL))
                .bg(theme::positive_soft())
                .text_color(theme::positive())
                .hover(|style| style.bg(theme::hover()))
                .flex()
                .items_center()
                .type_small()
                .font_weight(FontWeight::MEDIUM)
                .cursor_pointer()
                .tooltip(tip(format!("{label} — open call"), Some("⌘⇧J")))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(|this, _, _, cx| this.call_jump(cx)))
                .child(glyph("icons/phone.svg", 13., theme::positive()))
                .when(!compact, |el| el.child(div().max_w(px(140.)).truncate().child(label))),
        )
    }

    /// The header pill, by what the open conversation can do (07 §1). Its look is the capability:
    /// a filled pill calls from here, an outlined one with the network's icon opens the official
    /// app, and a conversation that can do neither has none.
    pub(super) fn call_pill(&self, snapshot: &Snapshot, compact: bool, cx: &mut Context<Self>) -> Option<Stateful<Div>> {
        ensure_keys(cx);
        ensure_daemon();
        let open = snapshot.open.as_ref()?;
        let key = open.key.clone();
        let mine = self.call_shown(snapshot).filter(|call| {
            call.conversation == key && !matches!(call.state, CallState::Failed { .. })
        });
        // On a phone the strip's actions are glyphs in 44 pt targets, Members and Details beside
        // it: the call is one more of them, its glyph alone, tinted by what it does.
        let phone = super::phone::active();
        let pill = if phone {
            div()
                .id("call")
                .group("call-pill")
                .flex_none()
                .size(px(44.))
                .rounded(px(theme::R_CONTROL))
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .active(|style| style.bg(theme::pressed()))
        } else if compact {
            div()
                .id("call")
                .group("call-pill")
                .flex_none()
                .size(px(theme::CONTROL))
                .rounded(px(theme::R_CONTROL))
                .border_1()
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
        } else {
            div()
                .id("call")
                .group("call-pill")
                .flex_none()
                .h(px(theme::CONTROL))
                .px(px(12.))
                .rounded(px(theme::R_CONTROL))
                .border_1()
                .flex()
                .items_center()
                .gap(px(7.))
                .text_size(px(12.5))
                .font_weight(FontWeight::MEDIUM)
                .cursor_pointer()
        }
        // Keep the press from also dragging the window.
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());
        let words = |words: SharedString| (!phone && !compact).then_some(words);
        let glyph = |size: f32| if phone { 16. } else { size };

        // On a phone my own call is a screen of its own: the strip's glyph goes back to it.
        if let Some(call) = mine.as_ref().filter(|_| phone) {
            let live = in_call(call);
            let color = if live { theme::positive() } else { theme::text_soft() };
            return Some(
                pill.border_color(gpui::transparent_black())
                    .tooltip(tip("Back to the call", Some("⌘⇧J")))
                    .on_click(cx.listener(|this, _, _, cx| this.call_phone_restore(cx)))
                    .child(icon(if live { "icons/audio-lines.svg" } else { "icons/phone.svg" }, 18., color, None)),
            );
        }
        if let Some(call) = mine {
            let incoming = matches!(call.state, CallState::RingingIn { .. });
            let word = match call.state {
                CallState::RingingIn { .. } => "Decline",
                CallState::RingingOut | CallState::Connecting => "Cancel",
                _ => "Leave",
            };
            let hint = if incoming { ("Decline the call", "⌘⇧R") } else { ("Leave the call", "⌘⇧H") };
            return Some(
                pill.when(!phone, |pill| pill.bg(theme::danger_soft()))
                    .border_color(gpui::transparent_black())
                    .text_color(theme::danger())
                    .hover(|style| style.bg(theme::danger_fill()).text_color(theme::on_accent()))
                    .tooltip(tip(hint.0, Some(hint.1)))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if incoming {
                            this.call_decline(cx);
                        } else {
                            this.telegram_leave_or_end(cx);
                        }
                    }))
                    .child(icon("icons/phone-off.svg", glyph(14.), theme::danger(), Some(("call-pill", theme::on_accent()))))
                    .children(words(word.into())),
            );
        }
        let network = key.network;
        match open.call {
            CallSupport::None => {
                if network == Network::Telegram
                    && matches!(open.kind, ConversationKind::Group | ConversationKind::Channel)
                    && open.rights.manage_call
                    && open.occupants.as_ref().is_none_or(|o| !o.active())
                {
                    let label = if open.kind == ConversationKind::Channel { "Live stream" } else { "Video chat" };
                    return Some(
                        pill.when(!phone, |pill| pill.bg(theme::raised()))
                            .border_color(theme::hairline())
                            .text_color(theme::text())
                            .hover(|style| style.bg(theme::selected()))
                            .tooltip(tip(format!("Start a {label} in {}", open.title), None))
                            .on_click(cx.listener(move |this, _, _, cx| this.telegram_open_start_confirm(key.clone(), cx)))
                            .child(icon("icons/phone.svg", glyph(14.), if phone { theme::text_soft() } else { theme::text() }, None))
                            .children(words(label.into())),
                    );
                }
                None
            }
            CallSupport::Native => {
                let voice = open.kind == ConversationKind::Voice;
                // A direct or group conversation whose call is already running: joining it
                // rings nobody. The adapter lists who is in it as the row's occupants.
                let running = open.occupants.as_ref().filter(|there| !voice && (there.total > 0 || there.live));
                #[cfg(feature = "gui-shot")]
                let shot = shot::running();
                #[cfg(feature = "gui-shot")]
                let running = shot.as_ref().or(running);
                if let Some(there) = running {
                    return Some(
                        pill.when(!phone, |pill| pill.bg(theme::accent_soft()))
                            .border_color(gpui::transparent_black())
                            .text_color(theme::accent())
                            .hover(|style| style.bg(theme::accent_wash()))
                            .tooltip(tip(named(there), None))
                            .on_click(cx.listener(move |this, _, _, cx| this.call_start(key.clone(), cx)))
                            .child(icon("icons/phone.svg", glyph(14.), theme::accent(), None))
                            .children(words(format!("Join call · {}", there.total).into())),
                    );
                }
                let (mark, word, hint) = if voice {
                    (
                        "icons/volume-2.svg",
                        "Join voice",
                        format!("Join {}. People there will see you arrive.", open.title),
                    )
                } else {
                    ("icons/phone.svg", "Call", format!("Call {} on {}", open.title, network.label()))
                };
                Some(
                    pill.when(!phone, |pill| pill.bg(theme::raised()))
                        .border_color(theme::hairline())
                        .text_color(theme::text())
                        .hover(|style| style.bg(theme::selected()))
                        .tooltip(tip(hint, None))
                        .on_click(cx.listener(move |this, _, _, cx| this.call_start(key.clone(), cx)))
                        .child(icon(mark, glyph(14.), if phone { theme::text_soft() } else { theme::text() }, None))
                        .children(words(word.into())),
                )
            }
            // Never says "Call": it is a different object, and it starts nothing here. A quiet
            // icon among the strip's others, since it sends the user away.
            CallSupport::Handoff => {
                // A Slack huddle that is running is joined in Slack, and the pill says so with
                // who is in it, the way a native row's running call says "Join call". Until
                // huddles are carried here (#575), pressing it hands the huddle to Slack.
                if let Some(there) = running_huddle(open) {
                    let hint = named_in(there, "huddle");
                    return Some(
                        pill.when(!phone, |pill| pill.bg(theme::accent_soft()))
                            .border_color(gpui::transparent_black())
                            .text_color(theme::accent())
                            .hover(|style| style.bg(theme::accent_wash()))
                            .tooltip(tip(hint, None))
                            .on_click(cx.listener(move |this, _, _, cx| this.call_handoff(key.clone(), cx)))
                            .child(icon("icons/headphones.svg", glyph(14.), theme::accent(), None))
                            .children(words(join_huddle(there.total).into())),
                    );
                }
                let button = if phone {
                    pill.child(icon(handoff_glyph(network), 16., theme::text_soft(), None))
                } else {
                    super::components::icon_button("call", handoff_glyph(network), false)
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                };
                Some(
                    button
                        .aria_label(handoff_label(network))
                        .tooltip(tip(handoff_tooltip(network), None))
                        .on_click(cx.listener(move |this, _, _, cx| this.call_handoff(key.clone(), cx))),
                )
            }
            CallSupport::Restricted => Some(
                pill.border_color(theme::border())
                    .text_color(theme::text_faint())
                    .opacity(0.5)
                    .cursor_default()
                    .tooltip(tip(format!("{} restricts calls", open.title), None))
                    .child(icon("icons/phone-off.svg", glyph(14.), theme::text_faint(), None))
                    .children(words("Call".into())),
            ),
        }
    }
}

/// Push to talk on, and its key held or not, for a made-up call under `--shot`.
#[cfg(feature = "gui-shot")]
pub(in crate::gui) fn shot_ptt() -> Option<bool> {
    shot::ptt()
}

/// The connection's numbers of a made-up Tiny call, under `--shot`.
#[cfg(feature = "gui-shot")]
pub(in crate::gui) fn shot_stats() -> Option<protocol::CallStats> {
    shot::stats()
}

// A ring's system notification, with Accept and Decline, is chatd's (`chatd/src/notify.rs`):
// it is posted with the window closed too, and withdrawn when the ring stops.

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::Occupant;

    #[test]
    fn incoming_telegram_call_labels_distinguish_video_and_handoff() {
        let tg_key = Key::new(&protocol::AccountKey { network: Network::Telegram, account: "7001".into() }, "u7002");
        let mut call = bare_call(tg_key, CallState::RingingIn { from: "Odalys".into() }, false, false);
        assert_eq!(dock::incoming_subtitle(&call, ConversationKind::Direct, "Odalys", 0), "Incoming call");
        assert_eq!(dock::incoming_accept_label(&call, CallSupport::Native), "Accept");
        assert_eq!(dock::incoming_accept_label(&call, CallSupport::Handoff), "Answer in Telegram");
        call.incoming_video = true;
        assert_eq!(dock::incoming_subtitle(&call, ConversationKind::Direct, "Odalys", 0), "Incoming video call");
    }

    fn key(id: &str) -> Key {
        Key { network: Network::Tiny, account: "me".into(), id: id.into() }
    }

    #[test]
    fn a_join_just_asked_for_is_drawn_connecting_until_chatd_has_a_call() {
        let asked = bare_call(key("lounge"), CallState::Connecting, false, false);
        let joined = bare_call(key("lounge"), CallState::Joined, false, false);
        let old_failure = bare_call(key("den"), CallState::Failed { reason: CallFailure::Lost, detail: String::new() }, false, false);
        assert_eq!(drawn(None, None, Some(&asked)).unwrap().state, CallState::Connecting);
        assert_eq!(drawn(Some(old_failure), None, Some(&asked)).unwrap().conversation, key("lounge"), "a failure on show gives way to the join just asked for");
        assert_eq!(drawn(Some(joined.clone()), None, Some(&asked)).unwrap().state, CallState::Joined, "a live call is never drawn over");
        assert!(drawn(None, None, None).is_none());
    }

    #[test]
    fn a_slack_hand_off_shows_headphones_and_the_toast_names_the_app() {
        assert_eq!(handoff_glyph(Network::Slack), "icons/headphones.svg");
        assert_eq!(handoff_glyph(Network::Discord), "icons/external-link.svg");
        assert_eq!(handoff_toast(Network::Slack), "Opened in Slack");
        assert_eq!(handoff_toast(Network::Teams), "Opened in Teams");
    }

    /// Who is in a huddle, by name.
    fn seated(names: &[&str]) -> Occupants {
        Occupants {
            people: names
                .iter()
                .map(|name| Occupant {
                    person: key(name),
                    name: (*name).to_owned(),
                    avatar: None,
                    muted: false,
                    deafened: false,
                    server_muted: false,
                    server_deafened: false,
                    suppressed: false,
                    streaming: false,
                    camera: false,
                    speaking: false,
                    hand_raised: false,
                    is_channel: false,
                })
                .collect(),
            total: names.len() as u32,
            ..Default::default()
        }
    }

    #[test]
    fn a_slack_row_with_a_live_huddle_offers_joining_it_in_slack_and_nothing_else_changes() {
        let mut row = protocol::Conversation::new(
            Key { network: Network::Slack, account: "acme".into(), id: "C0GEN".into() },
            ConversationKind::Channel,
            "#general",
        );
        row.call = CallSupport::Handoff;
        // No huddle running: the quiet pill, as before.
        assert!(running_huddle(&row).is_none());
        row.occupants = Some(seated(&["Ana", "Ben Ito"]));
        let there = running_huddle(&row).expect("a live huddle");
        assert_eq!(
            (join_huddle(there.total), named_in(there, "huddle"), named(there)),
            ("Join in Slack · 2".to_owned(), "Ana and Ben are in this huddle".to_owned(), "Ana and Ben are in this call".to_owned())
        );
        // One person reads as one.
        assert_eq!(join_huddle(seated(&["Ana"]).total), "Join in Slack · 1");
        // Another network's hand-off row says what it did.
        row.key.network = Network::Teams;
        assert!(running_huddle(&row).is_none());
        // A Slack row whose call is carried here keeps its own "Join call".
        row.key.network = Network::Slack;
        row.call = CallSupport::Native;
        assert!(running_huddle(&row).is_none());
        // A huddle nobody is in is no huddle.
        row.call = CallSupport::Handoff;
        row.occupants = Some(Occupants::default());
        assert!(running_huddle(&row).is_none());
        // With no occupants at all, neither.
        row.occupants = None;
        assert!(running_huddle(&row).is_none());
    }

    #[test]
    fn a_joined_call_without_keys_is_securing_not_connected() {
        let pending = protocol::CallSecurity { mode: protocol::SecurityMode::Pending, ..Default::default() };
        let someone = protocol::Participant { id: "bea".into(), ..Default::default() };
        let mut call = bare_call(key("lounge"), CallState::Joined, false, false);
        call.security = Some(pending.clone());
        assert!(!securing(&call), "alone, there is nobody to wait on");
        call.participants = vec![someone];
        assert!(securing(&call));
        call.security = Some(protocol::CallSecurity { mode: protocol::SecurityMode::EndToEnd, ..pending });
        assert!(!securing(&call), "once the keys are there it is connected");
        call.security = None;
        assert!(!securing(&call), "a call with no encryption to set up is never securing");
    }

    #[test]
    fn connecting_is_kept_for_a_grace_until_chatd_reports_a_live_call() {
        let connecting = bare_call(key("lounge"), CallState::Connecting, false, false);
        let failed = bare_call(key("den"), CallState::Failed { reason: CallFailure::Lost, detail: String::new() }, false, false);
        assert!(!connecting_settled(true, None), "asked ok, chatd silent: keep it and arm the clear");
        assert!(!connecting_settled(true, Some(&failed)), "a failure left from the call before is not chatd's word on this one");
        assert!(connecting_settled(true, Some(&connecting)), "chatd has the call: its state is drawn");
        assert!(connecting_settled(false, None), "the ask failed: drop it at once");
        assert!(connecting_settled(false, Some(&connecting)));
    }

    #[test]
    fn a_grace_that_runs_out_drops_only_the_join_it_was_armed_for() {
        let (a, b) = (key("lounge"), key("den"));
        let mut connecting = Some(bare_call(a.clone(), CallState::Connecting, false, false));
        // A's grace runs out while A is still what is drawn: dropped.
        assert!(expire_connecting(&mut connecting, Some(&a)));
        assert!(connecting.is_none());
        // B was joined within A's grace: A's expiry leaves B's drawing alone.
        let mut connecting = Some(bare_call(b.clone(), CallState::Connecting, false, false));
        assert!(!expire_connecting(&mut connecting, Some(&a)));
        assert!(connecting.is_some());
        // And B's own expiry drops it; nothing armed, nothing dropped.
        assert!(expire_connecting(&mut connecting, Some(&b)));
        let mut connecting = Some(bare_call(b, CallState::Connecting, false, false));
        assert!(!expire_connecting(&mut connecting, None));
    }

    #[test]
    fn a_call_that_could_not_be_asked_for_wins_over_connecting() {
        let denied = bare_call(key("lounge"), CallState::Failed { reason: CallFailure::Audio, detail: "no".into() }, false, false);
        let asked = bare_call(key("lounge"), CallState::Connecting, false, false);
        assert!(matches!(drawn(None, Some(&denied), Some(&asked)).unwrap().state, CallState::Failed { .. }));
    }

    fn there(names: &[&str], total: u32) -> Occupants {
        let person = |name: &&str| Occupant {
            person: Key { network: Network::Discord, account: "1".into(), id: name.to_lowercase() },
            name: (*name).to_owned(),
            avatar: None,
            muted: false,
            deafened: false,
            server_muted: false,
            server_deafened: false,
            suppressed: false,
            streaming: false,
            camera: false,
            speaking: false,
            hand_raised: false,
            is_channel: false,
        };
        Occupants { people: names.iter().map(person).collect(), total, ..Occupants::default() }
    }

    #[test]
    fn waiting_call_shortcuts_target_the_ring_and_confirm_switching_calls() {
        let call = |id: &str, state| {
            let mut call: Call = serde_json::from_value(serde_json::json!({
                "conversation": Key { network: Network::Tiny, account: "server".into(), id: id.into() },
                "state": "joined", "participants": [], "muted": false, "deafened": false,
                "joined": 1, "engine_linked": true, "video": []
            })).unwrap();
            call.state = state;
            call
        };
        let incoming = || call("peer", CallState::RingingIn { from: "Bea".into() });
        let target = |snapshot: &Snapshot| incoming_action(snapshot).map(|(ring, confirm)| (ring.conversation.id.clone(), confirm));
        let mut snapshot = Snapshot::waiting();
        snapshot.call = Some(call("room", CallState::Joined));
        assert_eq!(target(&snapshot), None);
        snapshot.ring = Some(incoming());
        assert_eq!(target(&snapshot), Some(("peer".to_owned(), true)), "waiting ring needs the same leave confirmation as its button");
        snapshot.call = None;
        assert_eq!(target(&snapshot), Some(("peer".to_owned(), false)), "no active call needs no leave confirmation");
        snapshot.ring = None;
        snapshot.call = Some(incoming());
        assert_eq!(target(&snapshot), Some(("peer".to_owned(), false)));
        snapshot.call = Some(call("peer", CallState::RingingOut));
        assert_eq!(target(&snapshot), None);
    }

    #[test]
    fn a_dismissed_stage_stays_down_until_the_call_changes() {
        let lounge = key("lounge");
        let den = key("den");
        assert!(stage_follows(true, None, Some(&lounge), &lounge), "an open stage follows its own conversation");
        assert!(!stage_follows(true, Some(&lounge), Some(&lounge), &lounge), "Show chat keeps the stage closed");
        assert!(!stage_follows(false, None, Some(&lounge), &lounge), "a closed stage is not invented by opening the chat");
        assert!(!stage_follows(true, None, Some(&lounge), &den), "another conversation drops the stage");
        assert!(stage_follows(true, Some(&den), Some(&lounge), &lounge), "a dismiss for a different call does not hide this one");
        assert!(stage_dismiss_holds(Some(&lounge), Some(&lounge)));
        assert!(!stage_dismiss_holds(Some(&lounge), Some(&den)), "a moved call forgets the dismiss");
        assert!(!stage_dismiss_holds(Some(&lounge), None), "a call that ended forgets the dismiss");
        assert!(opens_call_stage(false), "a direct or group call opens the stage");
        assert!(!opens_call_stage(true), "a Tiny voice room stays on the server page");
    }

    #[test]
    fn only_a_room_change_on_one_tiny_server_is_a_move() {
        let room = |network, account: &str, id: &str| Key { network, account: account.into(), id: id.into() };
        assert!(moved(&room(Network::Tiny, "a", "lounge"), &room(Network::Tiny, "a", "raid")));
        assert!(!moved(&room(Network::Tiny, "a", "lounge"), &room(Network::Tiny, "a", "lounge")));
        assert!(!moved(&room(Network::Tiny, "a", "lounge"), &room(Network::Tiny, "b", "raid")), "another server");
        assert!(moved(&room(Network::Discord, "a", "1"), &room(Network::Discord, "a", "2")), "a Discord voice channel change");
        assert!(!moved(&room(Network::Discord, "a", "1"), &room(Network::Discord, "b", "2")), "another Discord account");
    }

    #[test]
    fn the_join_pill_says_who_is_in_the_call() {
        assert_eq!(named(&there(&["Iris Navarro"], 1)), "Iris is in this call");
        assert_eq!(named(&there(&["Iris Navarro", "Jun Aoki"], 2)), "Iris and Jun are in this call");
        assert_eq!(named(&there(&["Iris Navarro", "Jun Aoki", "Dev Patel"], 3)), "Iris, Jun and 1 more are in this call");
        assert_eq!(named(&there(&[], 4)), "4 people are in this call");
    }

    #[test]
    fn handoff_labels_and_tooltips_say_what_each_network_opens() {
        assert_eq!(handoff_label(Network::Telegram), "Open chat in Telegram");
        assert_eq!(handoff_label(Network::Slack), "Open huddle in Slack");
        assert_eq!(handoff_label(Network::Teams), "Open in Teams");
        assert_eq!(
            handoff_tooltip(Network::Telegram),
            "Opens this chat in the Telegram app to start a call there. tinyclient doesn't carry Telegram calls."
        );
        assert_eq!(handoff_tooltip(Network::Slack), "Open huddle in Slack");
        assert_eq!(
            handoff_tooltip(Network::Teams),
            "Teams calls open in the Teams app. tinyclient doesn't carry them."
        );
    }

    #[test]
    fn call_go_target_opens_only_known_tiny_rooms_on_server_page() {
        let tiny_room = Key { network: Network::Tiny, account: "srv".into(), id: "room-1".into() };
        let tiny_direct = Key { network: Network::Tiny, account: "srv".into(), id: "dm-unlisted".into() };
        let discord_dm = Key { network: Network::Discord, account: "acc".into(), id: "dm-1".into() };
        assert_eq!(
            call_go_target(&tiny_room, true),
            CallGoTarget::TinyRoom(tiny_room.account(), "room-1".into())
        );
        assert_eq!(call_go_target(&tiny_direct, false), CallGoTarget::Conversation);
        assert_eq!(call_go_target(&discord_dm, false), CallGoTarget::Conversation);
    }

    #[test]
    fn gain_cache_is_keyed_by_call_account_not_shown_server() {
        let mut state = State::default();
        let tiny_a = AccountKey { network: Network::Tiny, account: "srv-a".into() };
        let tiny_b = AccountKey { network: Network::Tiny, account: "srv-b".into() };
        let discord = AccountKey { network: Network::Discord, account: "acc-1".into() };
        state.gains.insert((tiny_a.clone(), "u1".into()), (140, false));
        state.gains.insert((tiny_b.clone(), "u1".into()), (60, true));
        state.gains.insert((discord.clone(), "u1".into()), (180, false));
        assert_eq!(state.gain(&tiny_a, "u1"), (140, false));
        assert_eq!(state.gain(&tiny_b, "u1"), (60, true));
        assert_eq!(state.gain(&discord, "u1"), (180, false));
        assert_eq!(state.gain(&tiny_a, "other"), (100, false));
    }

    #[test]
    fn stop_watching_keeps_the_presenters_camera_in_direct_and_group_calls() {
        use protocol::{Participant, PictureKind, WatchSize};
        let mut call = bare_call(key("dm"), CallState::Joined, false, false);
        call.participants.push(Participant {
            id: "ada".into(), camera: true, sharing: true, ..Default::default()
        });
        for _ in 0..2 {
            let grid = desired_watch_sources(&call, None, Some("ada"), &[], 4);
            assert_eq!(tiny_primary(&call, None, Some("ada")), Some(("ada", true)));
            assert_eq!(tiny_primary(&call, Some(&stage::Focus::Person("ada".into())), Some("ada")), Some(("ada", false)));
            assert_eq!(tiny_primary(&call, None, None), Some(("ada", false)));
            assert_eq!(grid[0].kind, PictureKind::Share);
            assert_eq!(grid[1].kind, PictureKind::Camera);
            assert_eq!(grid[1].user_id, "ada");
            let stopped = desired_watch_sources(&call, None, None, &[], 4);
            assert_eq!(stopped[0].size, WatchSize::Large);
            assert!(stopped.iter().all(|s| s.kind == PictureKind::Camera));
            call.participants.push(Participant { id: "bea".into(), camera: true, ..Default::default() });
        }
        call.participants[0].sharing = false;
        assert!(desired_watch_sources(&call, None, Some("ada"), &[], 4).iter().all(|s| s.kind == PictureKind::Camera));
        assert!(tiny_presenter(&call).is_none());
        call.participants[0].sharing = true;
        assert_eq!(tiny_presenter(&call).unwrap().id, "ada");
        call.participants[0].ringing = true;
        assert!(tiny_presenter(&call).is_none());
    }

    #[test]
    fn pin_keeps_the_screen_and_presenter_within_the_phone_budget() {
        use protocol::{Participant, PictureKind, WatchSize};
        let mut call = bare_call(key("group"), CallState::Joined, false, false);
        call.participants = ["ada", "bea", "cam", "dan", "eva"].map(|id| Participant {
            id: id.into(), camera: true, sharing: id == "eva", ..Default::default()
        }).into();
        let pin = stage::Focus::Person("dan".into());
        let sources = desired_watch_sources(&call, Some(&pin), Some("eva"), &[], 2);
        assert_eq!(sources.len(), 3);
        assert_eq!((&*sources[0].user_id, sources[0].kind, sources[0].size), ("dan", PictureKind::Camera, WatchSize::Large));
        assert_eq!((&*sources[1].user_id, sources[1].kind), ("eva", PictureKind::Share));
        assert_eq!((&*sources[2].user_id, sources[2].kind), ("eva", PictureKind::Camera));
        call.participants[4].ringing = true;
        assert!(desired_watch_sources(&call, Some(&pin), Some("eva"), &[], 2).iter().all(|s| s.user_id != "eva"));
    }

    #[test]
    fn discord_speaker_picks_focused_then_debounced_speaker_then_first_camera_and_clears() {
        let mut call: Call = serde_json::from_value(serde_json::json!({
            "conversation": { "network": "discord", "account": "acc", "id": "vc-1" },
            "state": "joined",
            "participants": [
                { "id": "u1", "name": "Ada", "camera": true, "speaking": false },
                { "id": "u2", "name": "Bea", "camera": true, "speaking": true }
            ],
            "muted": false, "deafened": false, "joined": 1, "engine_linked": true, "video": []
        })).unwrap();
        let t0 = Instant::now();
        // Focused person with camera wins immediately.
        assert_eq!(discord_speaker_step(&call, Some("u1"), None, t0), Some(Some("u1".into())));
        // Otherwise speaking person with camera wins.
        assert_eq!(discord_speaker_step(&call, None, None, t0), Some(Some("u2".into())));
        // Switching speakers within 800 ms is debounced while current still has camera.
        call.participants[0].speaking = true;
        call.participants[1].speaking = false;
        assert_eq!(discord_speaker_step(&call, None, Some(("u2", t0)), t0 + Duration::from_millis(300)), None);
        // After 800 ms, switches to new speaker.
        assert_eq!(discord_speaker_step(&call, None, Some(("u2", t0)), t0 + Duration::from_millis(900)), Some(Some("u1".into())));
        // When nobody has camera on, clears speaker to None.
        call.participants[0].camera = false;
        call.participants[1].camera = false;
        assert_eq!(discord_speaker_step(&call, None, Some(("u1", t0)), t0 + Duration::from_secs(2)), Some(None));
    }

    #[test]
    fn call_people_count_includes_me_and_excludes_ringing() {
        let mut call = bare_call(key("lounge"), CallState::Joined, false, false);
        assert_eq!(call_people_count(&call), 1);
        call.participants = vec![
            protocol::Participant { id: "u1".into(), name: "Ada".into(), ringing: false, ..Default::default() },
            protocol::Participant { id: "u2".into(), name: "Bea".into(), ringing: true, ..Default::default() },
            protocol::Participant { id: "u3".into(), name: "Cam".into(), ringing: false, ..Default::default() },
        ];
        assert_eq!(call_people_count(&call), 3);
        call.participants_count = 42;
        assert_eq!(call_people_count(&call), 42);
    }

    #[test]
    fn participant_row_keyboard_shortcuts_map_enter_and_context_menu() {
        assert_eq!(call_row_key_action("enter", false, false), Some(RowKeyAction::Profile));
        assert_eq!(call_row_key_action("enter", true, false), None);
        assert_eq!(call_row_key_action("contextmenu", false, false), Some(RowKeyAction::Menu));
        assert_eq!(call_row_key_action("f10", true, false), Some(RowKeyAction::Menu));
        assert_eq!(call_row_key_action("f10", false, false), None);
        assert_eq!(call_row_key_action("f10", true, true), None);
        assert_eq!(call_row_key_action("space", false, false), None);
    }

    #[test]
    fn share_notice_prompts_once_respects_dismiss_and_resets_when_sharing_stops() {
        let mut call = bare_call(key("lounge"), CallState::Joined, false, false);
        call.participants = vec![
            protocol::Participant { id: "u1".into(), name: "Ada".into(), sharing: false, ..Default::default() },
            protocol::Participant { id: "u2".into(), name: "Bea".into(), sharing: false, ..Default::default() },
        ];
        let (mut prev, mut prompt) = (None, None);
        assert_eq!(share_notice_step(&call, &mut prev, &mut prompt), None);
        assert_eq!(prompt, None);

        // Ada starts sharing -> prompts once.
        call.participants[0].sharing = true;
        assert_eq!(share_notice_step(&call, &mut prev, &mut prompt), Some("u1".into()));
        assert_eq!(prompt.as_deref(), Some("u1"));

        // Repeated Call snapshots while Ada keeps sharing do not re-trigger.
        assert_eq!(share_notice_step(&call, &mut prev, &mut prompt), None);
        assert_eq!(prompt.as_deref(), Some("u1"));

        // Dismissing clears the prompt, and prev holds so it does not immediately reappear.
        prompt = None;
        assert_eq!(share_notice_step(&call, &mut prev, &mut prompt), None);
        assert_eq!(prompt, None);

        // Ada stops sharing -> clears prev so the next share starts fresh.
        call.participants[0].sharing = false;
        assert_eq!(share_notice_step(&call, &mut prev, &mut prompt), None);
        assert_eq!(prev, None);

        // Bea starts sharing -> prompts again.
        call.participants[1].sharing = true;
        assert_eq!(share_notice_step(&call, &mut prev, &mut prompt), Some("u2".into()));
        assert_eq!(prompt.as_deref(), Some("u2"));

        // Leaving / reconnecting clears both.
        call.state = CallState::Reconnecting;
        assert_eq!(share_notice_step(&call, &mut prev, &mut prompt), None);
        assert_eq!((prev, prompt), (None, None));
    }

    #[test]
    fn auto_watch_share_requires_pref_active_view_and_no_existing_focus() {
        assert!(should_auto_watch_share(true, true, false));
        assert!(!should_auto_watch_share(false, true, false));
        assert!(!should_auto_watch_share(true, false, false));
        assert!(!should_auto_watch_share(true, true, true));
    }

    #[test]
    fn magnifying_a_screen_reaches_both_edges_and_centers_letterboxing() {
        assert_eq!(zoom_origin(800., 1600., -2.), 0.);
        assert_eq!(zoom_origin(800., 1600., 400.), -400.);
        assert_eq!(zoom_origin(800., 1600., 803.), -800.);
        assert_eq!(zoom_origin(800., 600., 780.), 100.);
    }

    #[test]
    fn camera_frames_are_not_evidence_of_watching_a_screen() {
        let mut call = bare_call(key("dm"), CallState::Joined, false, false);
        call.pictures.push(protocol::CallPicture {
            user_id: "ada".into(),
            kind: protocol::PictureKind::Camera,
            path: "camera.jpg".into(),
            width: 640,
            height: 360,
            generation: 1,
        });
        assert!(!watching(&call, "ada"));
        call.picture = call.pictures.pop();
        assert!(!watching(&call, "ada"));
        call.picture.as_mut().unwrap().kind = protocol::PictureKind::Share;
        assert!(watching(&call, "ada"));
    }

    #[test]
    fn desired_watch_sources_prioritizes_focused_share_and_fills_small_camera_tiles() {
        let mut call = bare_call(key("lounge"), CallState::Joined, false, false);
        call.participants = vec![
            protocol::Participant { id: "ada".into(), name: "Ada".into(), sharing: true, camera: true, ..Default::default() },
            protocol::Participant { id: "bea".into(), name: "Bea".into(), camera: true, ..Default::default() },
            protocol::Participant { id: "cy".into(), name: "Cy".into(), camera: true, ..Default::default() },
            protocol::Participant { id: "dev".into(), name: "Dev".into(), camera: true, ..Default::default() },
            protocol::Participant { id: "eli".into(), name: "Eli".into(), camera: true, ..Default::default() },
        ];
        // Focused on Ada's share -> Large share + 4 small cameras (Ada's camera + Bea, Cy, Dev).
        let sources = desired_watch_sources(&call, Some(&stage::Focus::Stream("ada".into())), Some("ada"), &[], 4);
        assert_eq!(sources.len(), 5);
        assert_eq!(sources[0], protocol::WatchSource { user_id: "ada".into(), kind: protocol::PictureKind::Share, size: protocol::WatchSize::Large });
        assert_eq!(sources[1], protocol::WatchSource { user_id: "ada".into(), kind: protocol::PictureKind::Camera, size: protocol::WatchSize::Small });
        assert_eq!(sources[4].user_id, "dev");
        // Phone budget: 2 small cameras beside focused share.
        let phone = desired_watch_sources(&call, Some(&stage::Focus::Stream("ada".into())), Some("ada"), &[], 2);
        assert_eq!(phone.len(), 3);
        // Deafened -> nothing watched.
        call.deafened = true;
        assert!(desired_watch_sources(&call, Some(&stage::Focus::Stream("ada".into())), Some("ada"), &[], 4).is_empty());
    }

    #[test]
    fn popped_out_streams_keep_their_subscription_ahead_of_layout_tiles() {
        use protocol::WatchSize;
        let mut call = bare_call(key("lounge"), CallState::Joined, false, false);
        call.participants = vec![
            protocol::Participant { id: "ada".into(), name: "Ada".into(), sharing: true, camera: true, ..Default::default() },
            protocol::Participant { id: "bea".into(), name: "Bea".into(), camera: true, ..Default::default() },
            protocol::Participant { id: "cy".into(), name: "Cy".into(), camera: true, ..Default::default() },
        ];
        let popped = vec![
            popout::PopoutTarget::remote("bea", PictureKind::Camera),
            popout::PopoutTarget::remote("ada", PictureKind::Share),
            popout::PopoutTarget::local(PictureKind::Share),
            popout::PopoutTarget::remote("nobody", PictureKind::Share),
        ];
        let sources = desired_watch_sources(&call, None, None, &popped, 4);
        assert_eq!(sources.len(), 4);
        assert_eq!((&*sources[0].user_id, sources[0].kind, sources[0].size), ("ada", PictureKind::Share, WatchSize::Large));
        assert_eq!((&*sources[1].user_id, sources[1].kind), ("bea", PictureKind::Camera));
        assert_eq!((&*sources[2].user_id, sources[2].kind), ("ada", PictureKind::Camera));
        assert_eq!((&*sources[3].user_id, sources[3].kind), ("cy", PictureKind::Camera));
        assert!(sources.iter().all(|s| s.user_id != "nobody"));
    }

    #[test]
    fn discord_popped_share_stays_subscribed_even_after_unwatch_and_popped_share_leads() {
        use protocol::WatchSize;
        let discord_key = Key { network: Network::Discord, account: "1".into(), id: "900".into() };
        let mut call = bare_call(discord_key, CallState::Joined, false, false);
        call.participants = vec![
            protocol::Participant { id: "ada".into(), name: "Ada".into(), sharing: true, camera: true, ..Default::default() },
            protocol::Participant { id: "bea".into(), name: "Bea".into(), sharing: true, camera: true, ..Default::default() },
        ];
        let popped = vec![
            popout::PopoutTarget::remote("ada", PictureKind::Share),
            popout::PopoutTarget::remote("bea", PictureKind::Camera),
        ];
        let sources = desired_discord_watch_sources(&call, None, &[], &popped, 4);
        assert_eq!((&*sources[0].user_id, sources[0].kind, sources[0].size), ("ada", PictureKind::Share, WatchSize::Large));
        assert_eq!((&*sources[1].user_id, sources[1].kind), ("bea", PictureKind::Camera));
        assert!(sources.iter().any(|s| s.user_id == "ada" && s.kind == PictureKind::Share));
        assert!(!sources.iter().any(|s| s.user_id == "bea" && s.kind == PictureKind::Share));
    }

    #[test]
    fn discord_watch_sources_tracks_multiple_go_live_streams_and_all_cameras_independently() {
        let discord_key = Key { network: Network::Discord, account: "1".into(), id: "900".into() };
        let mut call = bare_call(discord_key, CallState::Joined, false, false);
        call.participants = vec![
            protocol::Participant { id: "ada".into(), name: "Ada".into(), sharing: true, camera: true, ..Default::default() },
            protocol::Participant { id: "bea".into(), name: "Bea".into(), sharing: true, camera: false, ..Default::default() },
            protocol::Participant { id: "cy".into(), name: "Cy".into(), sharing: false, camera: true, ..Default::default() },
        ];
        // Watching both Ada's and Bea's Go Live shares, with Ada focused: Ada Share=Large,
        // Bea Share=Small, plus both active cameras (Ada, Cy) at Small!
        let watched = vec!["ada".to_owned(), "bea".to_owned()];
        let sources = desired_discord_watch_sources(&call, Some(&stage::Focus::Stream("ada".into())), &watched, &[], 4);
        assert_eq!(
            sources,
            vec![
                protocol::WatchSource { user_id: "ada".into(), kind: protocol::PictureKind::Share, size: protocol::WatchSize::Large },
                protocol::WatchSource { user_id: "bea".into(), kind: protocol::PictureKind::Share, size: protocol::WatchSize::Small },
                protocol::WatchSource { user_id: "ada".into(), kind: protocol::PictureKind::Camera, size: protocol::WatchSize::Small },
                protocol::WatchSource { user_id: "cy".into(), kind: protocol::PictureKind::Camera, size: protocol::WatchSize::Small },
            ]
        );
        // Unwatching Ada's share keeps Bea's share and all cameras active.
        let after = desired_discord_watch_sources(&call, None, &["bea".to_owned()], &[], 4);
        assert!(after.iter().any(|s| s.user_id == "bea" && s.kind == protocol::PictureKind::Share && s.size == protocol::WatchSize::Large));
        assert!(after.iter().any(|s| s.user_id == "ada" && s.kind == protocol::PictureKind::Camera));
        assert!(after.iter().any(|s| s.user_id == "cy" && s.kind == protocol::PictureKind::Camera));
        assert!(!after.iter().any(|s| s.user_id == "ada" && s.kind == protocol::PictureKind::Share));
    }

    #[test]
    fn dock_picture_height_matches_aspect_ratio_and_clamps_cleanly() {
        // Default 316 pt sidebar (300 pt inner width): 16:9 frame fills edge-to-edge (~169 pt).
        assert_eq!(dock_picture_height(316., Some((1280, 720))), 169.);
        assert_eq!(dock_picture_height(316., None), 169.);
        // 4:3 webcam caps cleanly at DOCK_PICTURE_MAX (210 pt).
        assert_eq!(dock_picture_height(316., Some((640, 480))), DOCK_PICTURE_MAX);
        // Narrow sidebar floors cleanly at DOCK_PICTURE_MIN (140 pt).
        assert_eq!(dock_picture_height(260., Some((1280, 720))), DOCK_PICTURE_MIN);
        // Wide sidebar caps cleanly at DOCK_PICTURE_MAX (210 pt).
        assert_eq!(dock_picture_height(420., Some((1280, 720))), DOCK_PICTURE_MAX);
    }

    #[test]
    fn call_picture_height_clamps_between_min_and_viewport_ceiling() {
        assert_eq!(clamp_call_picture_height(80., 900.), CALL_PICTURE_MIN);
        assert_eq!(clamp_call_picture_height(360., 900.), 360.);
        assert_eq!(clamp_call_picture_height(900., 900.), 648.);
        assert_eq!(clamp_call_picture_height(400., 200.), CALL_PICTURE_MIN);
    }
}
