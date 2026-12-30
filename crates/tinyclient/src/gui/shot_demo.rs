//! `--shot … --demo`: a made-up chatd, so every screen can be drawn full of believable data
//! without starting chatd or reading anyone's real chats. Compiled with `gui-shot`, and with
//! `demo` for phone proof builds, where it is on from launch (see `on`).
//!
//! It answers at the one door every request goes through (`client::ask_within`), so the window
//! takes the same paths it takes with chatd: `Status`, the Inbox, the trees, pages of messages,
//! people, profiles. Nothing is stored and nothing is sent; a request that would change something
//! is answered `Ok` and forgotten.
//!
//! Everyone and everything here is invented. Portraits, icons and photographs come from the
//! chatd demo's own public-domain set (`crates/chatd/src/demo/photos`, credited there).
//!
//! `--demo-empty` is the same made-up chatd with nothing signed in: the first-run screen.
//! `--tiny-empty` leaves the Tiny server with me alone on it and nothing said.
//! `--composer media-chat` puts local media in Discord's #general. `picker-gifs` and
//! `picker-stickers` open its offline catalogs. Native demo builds use #trail-cams.

use super::time::until_midnight;
use crate::view::now;
use protocol::{
    AccountKey, AccountStatus, Attachment, Capabilities, CatalogItem, CatalogKind, Conversation, ConversationInfo, ConversationKind,
    Group, GroupKind, InboxCounts, InboxFilter, Key, Link, Media, MediaFile, MediaKind, MemberSection, Message,
    MessageHit, Network, NetworkStatus, Notify, Occupant, Occupants, Page, Person, Presence, Preview, Profile, Reaction,
    Relation, ReplyTo, Request, Response, Sender, Space, SpaceInfo, Span, Style, MentionKind,
};
use std::sync::OnceLock;

#[path = "shot_demo_live.rs"]
pub(crate) mod live;

/// `--demo` was passed, or this is a `demo` build on a phone (which has no flags): the made-up
/// chatd answers instead of the real one.
pub fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| on_phone() || std::env::args().any(|arg| arg == "--demo" || arg == "--demo-empty"))
}

/// A `demo` build on Android or iOS: on from launch.
fn on_phone() -> bool {
    cfg!(all(feature = "demo", any(target_os = "android", target_os = "ios")))
}

fn empty() -> bool {
    static EMPTY: OnceLock<bool> = OnceLock::new();
    *EMPTY.get_or_init(|| std::env::args().any(|arg| arg == "--demo-empty"))
}

fn tiny_empty() -> bool {
    static EMPTY: OnceLock<bool> = OnceLock::new();
    *EMPTY.get_or_init(|| std::env::args().any(|arg| arg == "--tiny-empty"))
}

fn media_scene() -> Option<&'static str> {
    static SCENE: OnceLock<Option<String>> = OnceLock::new();
    SCENE.get_or_init(|| {
        std::env::args().skip_while(|arg| arg != "--composer").nth(1)
            .filter(|scene| matches!(scene.as_str(), "media-chat" | "picker-gifs" | "picker-stickers"))
    }).as_deref()
}

fn media_enabled(network: Network) -> bool {
    network == Network::Discord && (on_phone() || media_scene().is_some())
}

/// Where the chatd demo keeps its pictures. Read from the source tree, as the demo itself does.
#[cfg(not(all(feature = "demo", any(target_os = "android", target_os = "ios"))))]
fn photo(name: &str) -> String {
    format!("{}/../chatd/src/demo/photos/{name}", env!("CARGO_MANIFEST_DIR"))
}

/// On a phone the source tree is not there, so the pictures are compiled in and written once to
/// the app's support directory, where the window reads them like any downloaded file.
#[cfg(all(feature = "demo", any(target_os = "android", target_os = "ios")))]
fn photo(name: &str) -> String {
    macro_rules! photos {
        ($($file:literal),* $(,)?) => {
            &[$(($file, include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/../chatd/src/demo/photos/", $file)) as &[u8])),*]
        };
    }
    static PHOTOS: &[(&str, &[u8])] = photos!(
        "avatar-ana-ruiz.jpg", "avatar-dita-novak.jpg", "avatar-grandma-rosa.jpg", "avatar-halvard-eide.jpg",
        "avatar-ines-marchetti.jpg", "avatar-kofi-asante.jpg", "avatar-mara-okafor.jpg", "avatar-priya-raman.jpg",
        "avatar-robin-vale.jpg", "avatar-tomasz-brandt.jpg", "avatar-yusuf-demirci.jpg", "group-design-crit.webp",
        "avatar-leila-haddad.jpg", "avatar-jonas-feldt.jpg", "avatar-sofia-lindgren.jpg", "avatar-ben-okoro.jpg",
        "group-foray-carpool.webp", "icon-moss-lichen.webp", "icon-night-shift.webp", "logo-harbor-labs.png",
        "moss-frost.webp", "preview-creek.webp", "weir-dawn.webp", "weir-1.webp", "weir-2.webp", "fence-1.webp",
        "gif-horse.gif", "gif-jump.webp", "gif-greyhound.webp", "gif-lion.webp", "pigeons.webp",
        "emoji-tailwag.gif", "sticker-heartbeat.png", "camera2-clip.mp4", "video-thumb.webp",
    );
    let dir = protocol::support_dir().join("demo-photos");
    let path = dir.join(name);
    if !path.exists() {
        if let Some((_, bytes)) = PHOTOS.iter().find(|(file, _)| *file == name) {
            let _ = std::fs::create_dir_all(&dir);
            if let Err(err) = std::fs::write(&path, bytes) {
                log::warn!("tinyclient demo: could not write {}: {err}", path.display());
            }
        } else {
            log::warn!("tinyclient demo: no compiled-in picture {name}");
        }
    }
    path.to_string_lossy().into_owned()
}

fn picture(id: &str, kind: MediaKind, name: &str, width: u32, height: u32) -> MediaFile {
    MediaFile { width, height, bytes: 48_000, path: Some(photo(name)), ..MediaFile::new(id, kind) }
}

fn face(id: &str, name: &str) -> MediaFile {
    picture(&format!("avatar-{id}"), MediaKind::Avatar, name, 192, 192)
}

/// The viewer and inline video player use the file size to decide what can be previewed.
fn local_media(name: &str, kind: MediaKind, width: u32, height: u32) -> MediaFile {
    let path = photo(name);
    let bytes = std::fs::metadata(&path).map_or(0, |file| file.len());
    MediaFile { path: Some(path), width, height, bytes, ..MediaFile::new(format!("demo-{name}"), kind) }
}

/// Local motion studies from the demo's public-domain photo set. Discord categories lead
/// to a search, as do the text-only suggestions at the end of a results page.
fn media_catalog(kind: CatalogKind, query: &str) -> Vec<CatalogItem> {
    let files: &[(&str, &str, &str, u32, u32)] = match kind {
        CatalogKind::Gifs => &[
            ("Horse gallop", "Favorites", "gif-horse.gif", 210, 140),
            ("Heartbeat", "Favorites", "sticker-heartbeat.png", 200, 150),
            ("Horse", "Categories", "gif-jump.webp", 320, 120),
            ("Cat", "Categories", "emoji-tailwag.gif", 48, 48),
            ("Cat tail", "Trending", "emoji-tailwag.gif", 48, 48),
            ("Horse jump", "Trending", "gif-jump.webp", 320, 120),
            ("Greyhound", "Trending", "gif-greyhound.webp", 480, 146),
            ("Pigeons", "Trending", "pigeons.webp", 400, 147),
            ("Lion walk", "Trending", "gif-lion.webp", 320, 95),
        ],
        CatalogKind::Stickers => &[
            ("Heartbeat", "Favorites", "sticker-heartbeat.png", 200, 150),
            ("Tail wag", "Favorites", "emoji-tailwag.gif", 48, 48),
            ("Horse", "Animals in motion", "gif-horse.gif", 210, 140),
            ("Greyhound", "Animals in motion", "gif-greyhound.webp", 480, 146),
            ("Pigeons", "Animals in motion", "pigeons.webp", 400, 147),
            ("Lion", "Animals in motion", "gif-lion.webp", 320, 95),
            ("Jump", "Animals in motion", "gif-jump.webp", 320, 120),
        ],
        CatalogKind::Emoji => return Vec::new(),
    };
    let query = query.trim().to_lowercase();
    let mut items = Vec::new();
    for &(name, pack, file, width, height) in files {
        let category = pack == "Categories";
        if (category && !query.is_empty()) || !name.to_lowercase().contains(&query) {
            continue;
        }
        let media = local_media(file, if kind == CatalogKind::Gifs { MediaKind::Gif } else { MediaKind::Image }, width, height);
        items.push(CatalogItem {
            id: if category { format!("cat:{name}") } else { media.id.clone() },
            name: name.into(), file: Some(media), animated: true,
            pack: if query.is_empty() { pack.into() } else { String::new() },
            set: String::new(), locked: false,
        });
    }
    if kind == CatalogKind::Gifs && query == "horse" {
        items.push(CatalogItem {
            id: "cat:Horse jump".into(), name: "Horse jump".into(), pack: "Suggestions".into(),
            file: None, animated: false, set: String::new(), locked: false,
        });
    }
    items
}

// Time. Today's times are minutes ago, never before this morning; older ones are a time of day.

fn midnight() -> i64 {
    let at = now();
    at + until_midnight(at) as i64 - 86_400
}

/// `minutes` ago, kept inside today so a shot taken just after midnight still reads "today".
fn ago(minutes: i64) -> i64 {
    (now() - minutes * 60).max(midnight() + 60 + (1_000 - minutes.min(999)))
}

/// `days` back, at `hour:minute` local time.
fn on_day(days: i64, hour: i64, minute: i64) -> i64 {
    midnight() - days * 86_400 + hour * 3600 + minute * 60
}

// Accounts.

const ME: &str = "robin";
const ME_NAME: &str = "Robin Vale";

fn tiny() -> AccountKey {
    AccountKey { network: Network::Tiny, account: "premier.tiny.example".into() }
}

fn discord() -> AccountKey {
    AccountKey { network: Network::Discord, account: "d-robin".into() }
}

fn slack() -> AccountKey {
    AccountKey { network: Network::Slack, account: "T0HARBOR".into() }
}

fn telegram() -> AccountKey {
    AccountKey { network: Network::Telegram, account: "robin".into() }
}

fn account(key: AccountKey, name: &str, attention: u32, unread: bool, presence: Presence) -> AccountStatus {
    let translate = key.network == Network::Telegram;
    let media = media_enabled(key.network);
    let groups = if key.network == Network::Tiny { u32::MAX } else { 0 };
    let timed_mute = key.network == Network::Discord;
    AccountStatus {
        key,
        name: name.into(),
        link: Link::Connected,
        detail: String::new(),
        me: ME.into(),
        attention,
        unread,
        reconnecting: false,
        required: String::new(),
        ended_soon_after_sign_in: false,
        avatar: Some(face("robin-vale", "avatar-robin-vale.jpg")),
        presence,
        status: String::new(),
        status_emoji: String::new(),
        status_until: None,
        can: Capabilities {
            max_file_bytes: 25 * 1024 * 1024,
            max_files: 10,
            reply: true,
            edit: true,
            delete: true,
            threads: true,
            pins: true,
            forward: true,
            polls: Some(protocol::PollCapabilities::default()),
            reactions: true,
            gifs: media,
            stickers: media,
            translate,
            groups,
            timed_mute,
            ..Capabilities::default()
        },
        send_as: Vec::new(),
    }
}

// People.

struct Who {
    id: &'static str,
    name: &'static str,
    network: Network,
    presence: Presence,
    photo: Option<&'static str>,
    status: &'static str,
    title: &'static str,
}

const PEOPLE: &[Who] = &[
    Who { id: "yusuf", name: "Yusuf Demirci", network: Network::Discord, presence: Presence::Online, photo: Some("avatar-yusuf-demirci.jpg"), status: "Out with the trail cams", title: "" },
    Who { id: "ines", name: "Ines Marchetti", network: Network::Discord, presence: Presence::Online, photo: Some("avatar-ines-marchetti.jpg"), status: "", title: "" },
    Who { id: "tomasz", name: "Tomasz Brandt", network: Network::Discord, presence: Presence::Idle, photo: Some("avatar-tomasz-brandt.jpg"), status: "", title: "" },
    Who { id: "kofi", name: "Kofi Asante", network: Network::Discord, presence: Presence::Offline, photo: Some("avatar-kofi-asante.jpg"), status: "", title: "" },
    Who { id: "dita", name: "Dita Novak", network: Network::Discord, presence: Presence::Dnd, photo: Some("avatar-dita-novak.jpg"), status: "Keying lichens", title: "" },
    Who { id: "mara", name: "Mara Okafor", network: Network::Slack, presence: Presence::Online, photo: Some("avatar-mara-okafor.jpg"), status: "", title: "Staff Engineer, Platform" },
    Who { id: "priya", name: "Priya Raman", network: Network::Slack, presence: Presence::Idle, photo: Some("avatar-priya-raman.jpg"), status: "", title: "Product Designer" },
    Who { id: "imogen", name: "Imogen Castellanos-Whitfield", network: Network::Slack, presence: Presence::Offline, photo: None, status: "", title: "Head of Product" },
    Who { id: "theo", name: "Theo Marchetti", network: Network::Slack, presence: Presence::Online, photo: None, status: "", title: "Design Lead" },
    Who { id: "halvard", name: "Halvard Eide", network: Network::Tiny, presence: Presence::Online, photo: Some("avatar-halvard-eide.jpg"), status: "", title: "" },
    Who { id: "ana", name: "Ana Ruiz", network: Network::Tiny, presence: Presence::Dnd, photo: Some("avatar-ana-ruiz.jpg"), status: "Focus time", title: "" },
    Who { id: "rosa", name: "Grandma Rosa", network: Network::Tiny, presence: Presence::Offline, photo: Some("avatar-grandma-rosa.jpg"), status: "", title: "" },
    Who { id: "leila", name: "Leila Haddad", network: Network::Tiny, presence: Presence::Online, photo: Some("avatar-leila-haddad.jpg"), status: "", title: "" },
    Who { id: "sofia", name: "Sofia Lindgren", network: Network::Tiny, presence: Presence::Online, photo: Some("avatar-sofia-lindgren.jpg"), status: "", title: "" },
    Who { id: "jonas", name: "Jonas Feldt", network: Network::Tiny, presence: Presence::Offline, photo: Some("avatar-jonas-feldt.jpg"), status: "", title: "" },
    Who { id: "ben", name: "Ben Okoro", network: Network::Tiny, presence: Presence::Offline, photo: Some("avatar-ben-okoro.jpg"), status: "", title: "" },
    Who { id: "wren", name: "Wren Halloran", network: Network::Tiny, presence: Presence::Online, photo: None, status: "", title: "" },
    Who { id: "nadia", name: "Nadia Sokolova", network: Network::Telegram, presence: Presence::Offline, photo: None, status: "", title: "" },
];

fn account_of(network: Network) -> AccountKey {
    match network {
        Network::Discord => discord(),
        Network::Slack => slack(),
        _ => tiny(),
    }
}

fn who(id: &str) -> Option<&'static Who> {
    PEOPLE.iter().find(|who| who.id == id)
}

fn person_of(who: &Who) -> Person {
    let mut person = Person::new(Key::new(&account_of(who.network), who.id), who.name);
    person.handle = who.name.to_lowercase().replace(' ', ".");
    person.avatar = who.photo.map(|name| face(who.id, name));
    person.presence = who.presence;
    person.status = who.status.into();
    person.title = who.title.into();
    person.relation = if who.network == Network::Discord { Relation::Friend } else { Relation::Contact };
    person
}

fn me_on(account: &AccountKey) -> Person {
    let mut person = Person::new(Key::new(account, ME), ME_NAME);
    person.handle = "robin.vale".into();
    person.avatar = Some(face("robin-vale", "avatar-robin-vale.jpg"));
    person.presence = Presence::Online;
    person
}

fn sender(id: &str) -> Sender {
    if id == ME {
        return Sender { id: ME.into(), name: ME_NAME.into(), avatar: Some(face("robin-vale", "avatar-robin-vale.jpg")), bot: false, ..Sender::default() };
    }
    let who = who(id).expect("a person of the fixture");
    Sender { id: id.into(), name: who.name.into(), avatar: who.photo.map(|name| face(who.id, name)), bot: false, ..Sender::default() }
}

// Conversations.

struct Fixture {
    accounts: Vec<AccountStatus>,
    spaces: Vec<Space>,
    groups: Vec<(Key, Vec<Group>)>,
    /// Every row, the Inbox's and the trees' alike.
    rows: Vec<Conversation>,
    /// Which rows the Inbox lists.
    inbox: Vec<Key>,
    messages: Vec<(Key, Vec<Message>)>,
}

fn fixture() -> &'static Fixture {
    static FIXTURE: OnceLock<Fixture> = OnceLock::new();
    FIXTURE.get_or_init(build)
}

fn row(account: &AccountKey, id: &str, kind: ConversationKind, title: &str, updated: i64) -> Conversation {
    let mut row = Conversation::new(Key::new(account, id), kind, title);
    row.updated = updated;
    row
}

fn in_space(mut row: Conversation, space: &str, space_title: &str, group: &str, group_title: &str, position: i32) -> Conversation {
    row.space = Some(space.into());
    row.space_title = space_title.into();
    row.group = Some(group.into());
    row.group_title = group_title.into();
    row.position = position;
    row
}

fn direct(account: &AccountKey, id: &str, peer: &str, updated: i64) -> Conversation {
    let who = who(peer).expect("a person of the fixture");
    let mut row = row(account, id, ConversationKind::Direct, who.name, updated);
    row.peer = Some(peer.into());
    row.avatar = who.photo.map(|name| face(who.id, name));
    // Tiny and Discord calls are made here (the demo's own, `live`); a Slack huddle is Slack's.
    row.call = if matches!(account.network, Network::Tiny | Network::Discord) { protocol::CallSupport::Native } else { protocol::CallSupport::Handoff };
    row
}

/// Someone in a call, with their picture.
fn occupant(account: &AccountKey, id: &str) -> Occupant {
    let who = who(id).expect("a person of the fixture");
    Occupant {
        person: Key::new(account, id),
        name: who.name.into(),
        avatar: who.photo.map(|name| face(who.id, name)),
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
    }
}

fn said(row: &mut Conversation, from: &str, preview: &str) {
    row.preview = preview.into();
    if from == ME {
        row.preview_mine = true;
    } else if !row.kind.is_direct() || row.kind == ConversationKind::Group {
        row.preview_from = who(from).map_or(from, |who| who.name).into();
    }
}

fn message(id: &str, from: &str, text: &str, sent: i64) -> Message {
    let mut message = Message::plain(id, "", text, sent, from == ME);
    message.sender = sender(from);
    message
}

/// A styled run of `text`, found by its words.
fn span(text: &str, part: &str, style: Style) -> Span {
    let start = text.find(part).expect("the part is in the text");
    Span { start: start as u32, end: (start + part.len()) as u32, style }
}

fn reaction(emoji: &str, count: u32, mine: bool) -> Reaction {
    Reaction { emoji: emoji.into(), file: None, count, mine, who: Vec::new(), ..Reaction::default() }
}

/// The conversation worth opening: four people planning a Saturday, over yesterday and today,
/// with one of everything a message can be.
fn carpool(key: &Key) -> Vec<Message> {
    let y = |hour, minute| on_day(1, hour, minute);
    let mut all = vec![
        message("m01", "ines", "Okay, Saturday foray is ON 🍄 Forecast says dry until 2pm.", y(19, 2)),
        message("m02", "ines", "Meeting at the Weir car park, 7:30. Bring boots, it'll be soggy by the stream.", y(19, 3)),
        message("m03", "tomasz", "I'm in. Can take 3 in the van if someone sorts snacks", y(19, 11)),
        message("m04", "yusuf", "Snacks: on it. Anyone allergic to anything?", y(19, 14)),
        message("m05", ME, "No allergies here. I'll bring the field guide and the spare loupe.", y(19, 20)),
        message("m06", ME, "Also the good thermos ☕", y(19, 21)),
        message(
            "m07",
            "ines",
            "Quick reminder of the plan so nobody gets lost like last time: we park at the Weir, walk the creek path up to the old fence line, then split into two groups. Group one does the birch stand on the east slope, group two takes the mossy bank by the second footbridge. We regroup at the picnic table around eleven, compare finds, and anyone who wants the afternoon loop can head up to the ridge with me. Please, please don't eat anything you can't identify with 100% certainty.",
            y(19, 34),
        ),
        message("m08", "tomasz", "Route notes are here: https://trailnotes.example/weir-creek", y(19, 40)),
        message("m09", "yusuf", "Morning! Picked up the snacks 🥐", ago(185)),
        message("m10", "yusuf", "Sunrise at the weir on the way past. Looks promising", ago(184)),
        message("m11", "ines", "Gorgeous 😍", ago(170)),
        message("m12", "tomasz", "For the spreadsheet nerds, here's the ID checklist script I mentioned:", ago(160)),
        message("m13", "tomasz", "Rule one:\ndef safe_to_pick(find):\n    return find.spore_print and find.gills != \"white\"", ago(159)),
        message("m14", ME, "Ha, love it. Adding a rule: if in doubt, leave it out.", ago(140)),
        message("m15", "ines", "Can you bring the second loupe too? Mine cracked.", ago(90)),
        message("m16", ME, "Yep, both loupes packed 👍", ago(85)),
        message("m17", "yusuf", "Here's the checklist as a PDF for anyone printing", ago(70)),
        message("m18", "tomasz", "Van's got a slow puncture, sorting it tonight. Shouldn't affect Saturday.", ago(50)),
        message("m19", "tomasz", "Worst case we take two cars.", ago(49)),
        message("m20", "ines", "If we need a second car, @Robin can you drive?", ago(30)),
        message("m21", ME, "Sure, I can take 4.", ago(25)),
        message("m22", "yusuf", "Perfect. That settles it then", ago(12)),
        message("m23", "ines", "See everyone at 7:30 sharp :tailwag:", ago(6)),
        message("m24", "tomasz", "🙌", ago(5)),
        message("m25", "ines", "Oh and bring a basket, not a plastic bag!", ago(4)),
    ];
    let at = |all: &mut Vec<Message>, id: &str| all.iter().position(|m| m.id == id).expect("a fixture message");
    let i = at(&mut all, "m23");
    let words = all[i].text.clone();
    all[i].spans = vec![span(&words, ":tailwag:", Style::Emoji { file: picture("emoji-tailwag", MediaKind::Emoji, "emoji-tailwag.gif", 48, 48) })];
    let i = at(&mut all, "m04");
    all[i].reactions = vec![reaction("👍", 2, true)];
    let i = at(&mut all, "m06");
    all[i].reactions = vec![reaction("❤️", 3, false), reaction("☕", 1, false)];
    let i = at(&mut all, "m08");
    let url = "https://trailnotes.example/weir-creek";
    all[i].spans = vec![span(&all[i].text, url, Style::Link { url: url.into() })];
    all[i].previews = vec![Preview {
        url: url.into(),
        site: "Trail Notes".into(),
        title: "Weir Creek loop · 6.2 km".into(),
        description: "An easy loop along the creek, past two footbridges and the old fence line. Muddy after rain.".into(),
        image: Some(picture("preview-creek", MediaKind::Image, "preview-creek.webp", 640, 336)),
        duration: 0,
        opens_in_browser: false,
    }];
    let i = at(&mut all, "m10");
    all[i].attachments = vec![Attachment {
        mime: "image/webp".into(),
        ..Attachment::new("weir-dawn.webp", picture("weir-dawn", MediaKind::Image, "weir-dawn.webp", 640, 480))
    }];
    all[i].reactions = vec![reaction("😍", 2, false), reaction("🌅", 1, true)];
    let i = at(&mut all, "m13");
    let text = all[i].text.clone();
    let code = text.split_once('\n').map_or(text.as_str(), |(_, code)| code).to_owned();
    all[i].spans = vec![span(&text, &code, Style::CodeBlock { language: "python".into() })];
    let i = at(&mut all, "m14");
    all[i].edited = true;
    let i = at(&mut all, "m15");
    all[i].reply_to = Some(ReplyTo {
        id: "m05".into(),
        sender: ME_NAME.into(),
        snippet: "No allergies here. I'll bring the field guide and the spare loupe.".into(),
        person: Some(Key::new(&key.account(), ME)),
        deleted: false,
        thumb: None,
        story: false,
    });
    let i = at(&mut all, "m17");
    all[i].attachments = vec![Attachment {
        mime: "application/pdf".into(),
        ..Attachment::new(
            "Foray checklist.pdf",
            MediaFile { bytes: 241_664, ..MediaFile::new("foray-checklist", MediaKind::File) },
        )
    }];
    let i = at(&mut all, "m19");
    all[i].reactions = vec![
        Reaction { who: vec!["ines".into()], ..reaction("😬", 1, false) },
        Reaction { who: vec![ME.into(), "ines".into(), "tomasz".into()], ..reaction("🚗", 6, true) },
    ];
    let i = at(&mut all, "m20");
    let text = all[i].text.clone();
    all[i].spans = vec![span(&text, "@Robin", Style::Mention { kind: MentionKind::User, id: ME.into() })];
    all[i].mentions_me = true;
    all
}

/// What was shared in a conversation: its messages' own files, newest first, and for the carpool
/// a few from before the page.
fn shared(conversation: &Key, kind: protocol::SharedKind) -> Vec<protocol::SharedItem> {
    let item = |message: &str, sent: i64, sender: &str, attachment: Attachment| protocol::SharedItem {
        message_id: message.into(),
        sent,
        sender: sender.into(),
        attachment: Some(attachment),
        url: String::new(),
        title: String::new(),
    };
    let mut items: Vec<_> = messages_of(conversation)
        .iter()
        .rev()
        .flat_map(|m| m.attachments.iter().map(move |file| (m, file)))
        .filter(|(_, file)| match kind {
            protocol::SharedKind::Media => matches!(file.file.kind, MediaKind::Image | MediaKind::Video),
            protocol::SharedKind::Files => file.file.kind == MediaKind::File,
            _ => false,
        })
        .map(|(m, file)| item(&m.id, m.sent, &m.sender.name, file.clone()))
        .collect();
    if conversation.id == "g-carpool" && kind == protocol::SharedKind::Media {
        for (ix, name) in ["preview-creek.webp", "weir-2.webp", "moss-frost.webp", "fence-1.webp", "weir-1.webp"].into_iter().enumerate() {
            items.push(item("m00", on_day(3 + ix as i64, 9, 12), "Ines Marchetti", Attachment::new(name, picture(name, MediaKind::Image, name, 640, 480))));
        }
    }
    items
}

fn media_messages(end: i64) -> Vec<Message> {
    let mut creek = message("demo-creek", "ines", "The creek just after sunrise", end - 180);
    creek.attachments.push(Attachment {
        mime: "image/webp".into(),
        ..Attachment::new("weir-dawn.webp", local_media("weir-dawn.webp", MediaKind::Image, 640, 480))
    });
    let mut horse = message("demo-gallop", "dita", "Me trying to get there before the sun came up", end - 120);
    horse.attachments.push(Attachment {
        mime: "image/gif".into(),
        ..Attachment::new("horse-in-motion.gif", local_media("gif-horse.gif", MediaKind::Gif, 210, 140))
    });
    let mut clip = message("demo-clip", "yusuf", "Look at the light on the steps", end - 60);
    clip.attachments.push(Attachment {
        mime: "video/mp4".into(),
        duration: 5,
        thumb: Some(local_media("video-thumb.webp", MediaKind::Image, 640, 360)),
        ..Attachment::new("forest-steps.mp4", local_media("camera2-clip.mp4", MediaKind::Video, 640, 360))
    });
    vec![creek, horse, clip]
}

/// A short history ending on the row's own preview, for every other conversation.
fn history(row: &Conversation, lines: &[(&str, &str, i64)]) -> Vec<Message> {
    lines
        .iter()
        .enumerate()
        .map(|(ix, (from, text, minutes))| {
            let sent = if *minutes < 0 { row.updated + minutes * 60 } else { row.updated - minutes * 60 };
            message(&format!("{}-{ix}", row.key.id), from, text, sent.min(row.updated))
        })
        .collect()
}

fn build() -> Fixture {
    let (t, d, s) = (tiny(), discord(), slack());
    if empty() {
        return Fixture { accounts: Vec::new(), spaces: Vec::new(), groups: Vec::new(), rows: Vec::new(), inbox: Vec::new(), messages: Vec::new() };
    }
    let moss = "moss-lichen";
    let harbor = "harbor-labs";
    // Tiny uses the same space id for every account (chatd's tiny::messages::SPACE).
    // Match the directory lookup so channel unread counts and topics reach the demo.
    let premier = "server";

    let mut carpool_row = row(&d, "g-carpool", ConversationKind::Group, "Foray carpool 🍄", ago(4));
    carpool_row.avatar = Some(picture("group-carpool", MediaKind::Avatar, "group-foray-carpool.webp", 384, 384));
    carpool_row.unread = 4;
    carpool_row.last_read = Some("m21".into());
    carpool_row.call = protocol::CallSupport::Handoff;
    carpool_row.rights.add_members = true;
    said(&mut carpool_row, "ines", "Oh and bring a basket, not a plastic bag!");

    let mut yusuf = direct(&d, "dm-yusuf", "yusuf", ago(22));
    yusuf.unread = 2;
    said(&mut yusuf, "yusuf", "sending the trail cam clips now 📹");

    // A muted Telegram row: the bell-off beside its quiet count (`03` §4).
    let tg = telegram();
    let mut nadia = direct(&tg, "dm-nadia", "nadia", ago(35));
    nadia.muted = true;
    nadia.unread = 3;
    said(&mut nadia, "nadia", FERRY_ORIGINAL);

    let mut platform = in_space(row(&s, "c-platform", ConversationKind::Channel, "platform", ago(70)), harbor, "Harbor Labs", "eng", "Engineering", 0);
    platform.topic = "Infra, deploys and the on-call rota".into();
    platform.unread = 3;
    platform.mentions = 1;
    said(&mut platform, "mara", "@Robin the migration window moved to 9pm tonight");

    let mut priya = in_space(direct(&s, "dm-priya", "priya", ago(180)), harbor, "Harbor Labs", "directs", "Direct messages", 0);
    priya.seen = true;
    said(&mut priya, ME, "Sounds good, talk tomorrow!");

    let mut lobby = in_space(row(&t, "c-lobby", ConversationKind::Channel, "lobby", ago(300)), premier, "Premier", "rooms", "Rooms", 0);
    lobby.topic = "Say hi, plan game nights, share clips".into();
    lobby.unread = 5;
    lobby.call = protocol::CallSupport::Native;
    lobby.encryption = protocol::Encryption::Plain;
    said(&mut lobby, "halvard", "who's up for a call later?");

    let tiny_direct = |row: Conversation, position: i32| in_space(row, premier, "Premier", "directs", "Direct messages", position);
    let mut ana = tiny_direct(direct(&t, "dm-ana", "ana", ago(400)), 2);
    ana.unread = 1;
    // A Tiny server encrypts its direct messages end to end; its rooms stay readable by the server.
    ana.encryption = protocol::Encryption::EndToEnd;
    said(&mut ana, "ana", "Did the invite come through?");

    let mut lichen = in_space(row(&d, "th-lichen", ConversationKind::Thread, "Lichen ID help", on_day(1, 21, 15)), moss, "Moss & Lichen", "text", "Text channels", 2);
    lichen.parent = Some("c-general".into());
    lichen.root = Some("general-1".into());
    lichen.followed = true;
    lichen.unread = 2;
    lichen.mentions = 1;
    said(&mut lichen, "dita", "@Robin is this Cladonia or just very confused moss?");

    let mut cams = in_space(row(&d, "c-trailcams", ConversationKind::Channel, "trail-cams", on_day(1, 16, 48)), moss, "Moss & Lichen", "text", "Text channels", 3);
    cams.muted = true;
    cams.unread = 12;
    said(&mut cams, "kofi", "night shot of the marten again, third time this week");

    let mut imogen = in_space(direct(&s, "dm-imogen", "imogen", on_day(2, 15, 5)), harbor, "Harbor Labs", "directs", "Direct messages", 1);
    said(&mut imogen, "imogen", "Let me know when the deck is ready and I'll take a look before Thursday's review");

    let mut design = in_space(
        row(&s, "g-design", ConversationKind::Group, "Design crit — Q4 roadmap, onboarding flows and the offsite agenda", on_day(3, 11, 20)),
        harbor,
        "Harbor Labs",
        "directs",
        "Direct messages",
        2,
    );
    design.avatar = Some(picture("group-design", MediaKind::Avatar, "group-design-crit.webp", 192, 192));
    said(&mut design, "theo", "I moved the offsite agenda into the shared doc");

    let mut rosa = tiny_direct(direct(&t, "dm-rosa", "rosa", on_day(4, 18, 30)), 5);
    rosa.title = "Grandma Rosa 🌻".into();
    said(&mut rosa, "rosa", "Call me when you're back from the woods 💛");

    let mut kofi = direct(&d, "dm-kofi", "kofi", on_day(5, 9, 12));
    said(&mut kofi, ME, "Thanks for the loan of the tripod!");

    let mut theo = in_space(direct(&s, "dm-theo", "theo", on_day(6, 17, 45)), harbor, "Harbor Labs", "directs", "Direct messages", 3);
    said(&mut theo, "theo", "🎉🎉🎉");

    let mut showcase = in_space(row(&d, "c-showcase", ConversationKind::Channel, "showcase", on_day(6, 8, 3)), moss, "Moss & Lichen", "text", "Text channels", 1);
    for pinned in [&mut showcase, &mut yusuf, &mut priya, &mut ana] {
        pinned.starred = true;
    }
    said(&mut showcase, "ines", "Frost on the moss this morning");

    // Rows of the trees that the Inbox does not list.
    let mut general = in_space(row(&d, "c-general", ConversationKind::Channel, "general", on_day(1, 21, 10)), moss, "Moss & Lichen", "text", "Text channels", 0);
    said(&mut general, "dita", "Started a thread for the lichen question");
    if media_scene() == Some("media-chat") {
        said(&mut general, "yusuf", "Look at the light on the steps");
    }
    let announcements = in_space(row(&d, "c-announcements", ConversationKind::Announcement, "announcements", on_day(9, 10, 0)), moss, "Moss & Lichen", "info", "Information", 0);
    let mut campfire = in_space(row(&d, "v-campfire", ConversationKind::Voice, "Campfire", on_day(2, 20, 0)), moss, "Moss & Lichen", "voice", "Voice", 0);
    campfire.call = protocol::CallSupport::Native;
    campfire.occupants = Some(Occupants {
        people: ["yusuf", "ines"]
            .into_iter()
            .map(|id| Occupant { person: Key::new(&d, id), name: who(id).map_or(id, |w| w.name).into(), avatar: None, muted: id == "ines", deafened: false, server_muted: false, server_deafened: false, suppressed: false, streaming: false, camera: false, speaking: id == "yusuf", hand_raised: false, is_channel: false })
            .collect(),
        total: 2,
        ..Occupants::default()
    });
    let mut random = in_space(row(&s, "c-random", ConversationKind::Channel, "random", on_day(1, 12, 0)), harbor, "Harbor Labs", "eng", "Engineering", 1);
    said(&mut random, "theo", "who left the oat milk out");

    let channel = |id: &str, name: &str, at: i64, from: &str, words: &str, position: i32| {
        let mut row = in_space(row(&t, id, ConversationKind::Channel, name, at), premier, "Premier", "rooms", "Rooms", position);
        row.encryption = protocol::Encryption::Plain;
        said(&mut row, from, words);
        row
    };
    let music = channel("c-music", "music", ago(520), "leila", "Friday's playlist is up", 1);
    let mut clips = channel("c-clips", "clips", ago(95), "sofia", "That last round, from my side", 2);
    clips.unread = 2;
    let league = channel("c-league", "thursday-league", on_day(1, 19, 40), "halvard", "Same teams next week", 3);
    let mut news = channel("c-news", "server-news", on_day(2, 9, 0), "halvard", "Updated overnight, nothing to do", 4);
    news.muted = true;
    news.unread = 1;

    let mut crew = tiny_direct(row(&t, "g-crew", ConversationKind::Group, "Game night crew", ago(9)), 0);
    crew.unread = 3;
    crew.encryption = protocol::Encryption::EndToEnd;
    crew.call = protocol::CallSupport::Native;
    crew.occupants = Some(Occupants { people: ["leila", "sofia"].into_iter().map(|id| occupant(&t, id)).collect(), total: 2, ..Occupants::default() });
    said(&mut crew, "leila", "Dialling in now, bring snacks");
    let mut halvard = tiny_direct(direct(&t, "dm-halvard", "halvard", ago(48)), 1);
    halvard.encryption = protocol::Encryption::EndToEnd;
    halvard.seen = true;
    said(&mut halvard, ME, "I'll bring the second controller");
    // Sent before this device joined: chatd says so in words, never what it was.
    let mut sofia = tiny_direct(direct(&t, "dm-sofia", "sofia", on_day(1, 22, 5)), 3);
    sofia.encryption = protocol::Encryption::EndToEnd;
    said(&mut sofia, "sofia", "Encrypted message");
    let mut jonas = tiny_direct(direct(&t, "dm-jonas", "jonas", on_day(3, 13, 30)), 4);
    jonas.muted = true;
    jonas.unread = 6;
    said(&mut jonas, "jonas", "Found six more memes for you");

    let inbox_rows = vec![
        carpool_row, yusuf, nadia, platform, priya, lobby, ana, lichen, cams, imogen, design, rosa, kofi, theo, showcase,
    ];
    let inbox: Vec<Key> = inbox_rows.iter().map(|row| row.key.clone()).collect();
    let mut rows = inbox_rows;
    rows.extend([general, announcements, campfire, random]);
    rows.extend([music, clips, league, news, crew, halvard, sofia, jonas]);

    let mut messages = Vec::new();
    for row in &rows {
        let lines: Vec<(&str, &str, i64)> = match row.key.id.as_str() {
            "g-carpool" => {
                messages.push((row.key.clone(), carpool(&row.key)));
                continue;
            }
            "dm-yusuf" => vec![
                (ME, "Did the new trail cam batteries hold up?", 95),
                ("yusuf", "Like a charm. 4 nights and still at 60%", 60),
                ("yusuf", "Got the marten AND a fox on the same night", 59),
                (ME, "No way! Send them over", 40),
                ("yusuf", "sending the trail cam clips now 📹", 0),
            ],
            "c-platform" => vec![
                ("mara", "Heads up: Postgres 16 migration is scheduled for this week.", 240),
                ("theo", "Does that touch the design system preview env?", 200),
                ("mara", "Only for about ten minutes, I'll post in here before and after.", 190),
                ("mara", "@Robin the migration window moved to 9pm tonight", 0),
            ],
            "dm-priya" => vec![
                ("priya", "Have a sec to look at the onboarding flow tomorrow?", 30),
                (ME, "Yes! Morning works best for me", 20),
                ("priya", "10:30?", 10),
                (ME, "Sounds good, talk tomorrow!", 0),
            ],
            "c-lobby" => vec![
                ("ana", "Server's been rock solid since the update 👏", 220),
                ("halvard", "Uptime 41 days and counting", 200),
                ("ana", "We should do a game night", 120),
                ("halvard", "who's up for a call later?", 0),
            ],
            "dm-ana" => vec![
                ("ana", "(sent before this device joined)", 900),
                (ME, "Sent you an invite to the Premier server", 600),
                ("ana", "Did the invite come through?", 0),
            ],
            "c-music" => vec![("wren", "Anything slower this time?", 40), ("leila", "Friday's playlist is up", 0)],
            "c-clips" => vec![("halvard", "Who saved the final?", 30), ("sofia", "That last round, from my side", 0)],
            "c-league" => vec![("ben", "Good games all", 20), ("halvard", "Same teams next week", 0)],
            "c-news" => vec![("halvard", "Updated overnight, nothing to do", 0)],
            "g-crew" => vec![("halvard", "Lobby's open", 14), ("sofia", "Five minutes", 6), ("leila", "Dialling in now, bring snacks", 0)],
            "dm-halvard" => vec![("halvard", "Are we short a controller tonight?", 12), (ME, "I'll bring the second controller", 0)],
            "dm-sofia" => vec![("sofia", "Encrypted message", 0)],
            "dm-jonas" => vec![("jonas", "Found six more memes for you", 0)],
            "th-lichen" => vec![
                ("dita", "Found this on the fence posts by the second footbridge.", 30),
                ("kofi", "Ooh, those little cups are lovely", 20),
                ("dita", "@Robin is this Cladonia or just very confused moss?", 0),
            ],
            "dm-nadia" => vec![("nadia", FERRY_ORIGINAL, 0)],
            "c-trailcams" => vec![
                ("yusuf", "Cam 3 moved to the oak by the creek", 600),
                ("kofi", "night shot of the marten again, third time this week", 0),
            ],
            "dm-imogen" => vec![
                ("imogen", "Great work on the roadmap draft.", 60),
                ("imogen", "Let me know when the deck is ready and I'll take a look before Thursday's review", 0),
            ],
            "g-design" => vec![
                ("priya", "Pushed new onboarding frames to the file", 90),
                ("theo", "Looks great. Small note on the empty states", 80),
                ("theo", "I moved the offsite agenda into the shared doc", 0),
            ],
            "dm-rosa" => vec![(ME, "Off to the woods this weekend!", 120), ("rosa", "Call me when you're back from the woods 💛", 0)],
            "dm-kofi" => vec![("kofi", "Tripod's on your doorstep", 300), (ME, "Thanks for the loan of the tripod!", 0)],
            "dm-theo" => vec![(ME, "We shipped it!", 5), ("theo", "🎉🎉🎉", 0)],
            "c-showcase" => vec![("ines", "Frost on the moss this morning", 0)],
            "c-general" => vec![("dita", "Started a thread for the lichen question", 0)],
            "c-random" => vec![("theo", "who left the oat milk out", 0)],
            _ => Vec::new(),
        };
        let mut said = history(row, &lines);
        if row.key.id == "c-general" && media_scene() == Some("media-chat") {
            said = media_messages(row.updated);
        } else if row.key.id == "c-trailcams" && on_phone() {
            // Preserve the native demo's last message and unread preview.
            said.splice(1..1, media_messages(row.updated));
        }
        if row.encryption == protocol::Encryption::EndToEnd {
            // Opened on this device, but the first was sent before it joined: it says so, and never
            // what it was.
            for (ix, message) in said.iter_mut().enumerate() {
                message.seal = if ix == 0 { protocol::Seal::Undecryptable } else { protocol::Seal::Encrypted };
                if ix == 0 {
                    message.text = protocol::UNDECRYPTABLE.into();
                }
            }
        }
        if row.key.id == "dm-yusuf" {
            if let Some(last) = said.last_mut() {
                last.attachments = vec![Attachment::new("weir-dawn.webp", local_media("weir-dawn.webp", MediaKind::Image, 640, 480))];
            }
        }
        if row.key.id == "c-showcase" {
            if let Some(last) = said.last_mut() {
                last.attachments = vec![Attachment::new("moss-frost.webp", picture("moss-frost", MediaKind::Image, "moss-frost.webp", 640, 480))];
                last.reactions = vec![reaction("❄️", 4, false), reaction("💚", 2, true)];
            }
        }
        if row.key.id == "th-lichen" {
            if let Some(last) = said.last_mut() {
                let text = last.text.clone();
                last.spans = vec![span(&text, "@Robin", Style::Mention { kind: MentionKind::User, id: ME.into() })];
                last.mentions_me = true;
            }
        }
        if row.key.id == "c-platform" {
            if let Some(last) = said.last_mut() {
                let text = last.text.clone();
                last.spans = vec![span(&text, "@Robin", Style::Mention { kind: MentionKind::User, id: ME.into() })];
                last.mentions_me = true;
            }
            // The migration notice has a thread under it, as Slack keeps the talk about it.
            if let Some(first) = said.first_mut() {
                let thread = Key { id: "c-platform:th-pg".into(), ..row.key.clone() };
                let replies = vec![
                    ("theo", "Will the preview env come back on its own after?", 235),
                    ("mara", "Yes, the deploy job restarts it. I'll check it by hand too.", 230),
                    (ME, "I'll keep an eye on the error rate while it runs", 228),
                    ("mara", "Thanks! I'll post the before and after numbers here.", 225),
                ];
                let in_thread: Vec<Message> = replies
                    .iter()
                    .enumerate()
                    .map(|(ix, (from, text, minutes))| message(&format!("th-pg-{ix}"), from, text, row.updated - minutes * 60))
                    .collect();
                first.thread = Some(protocol::ThreadSummary {
                    id: thread.id.clone(),
                    replies: replies.len() as u32,
                    last: row.updated - 225 * 60,
                    participants: ["mara", ME, "theo"].into_iter().map(|id| Key { id: id.into(), ..row.key.clone() }).collect(),
                    unread: 0,
                });
                messages.push((thread, in_thread));
            }
        }
        messages.push((row.key.clone(), said));
    }

    let space = |account: &AccountKey, id: &str, name: &str, icon: Option<MediaFile>, position: i32, attention: u32| Space {
        key: Key::new(account, id),
        name: name.into(),
        icon,
        position,
        attention,
        unread: true,
        folder: None,
        muted: false,
        hide_muted: false,
        can_create_channels: false,
        can_create_invites: false,
        opt_in_channels: false,
        rights: protocol::SpaceRights::default(),
        can_manage_webhooks: false,
        can_manage_guild: false,
        can_manage_expressions: false,
    };
    let spaces = vec![
        space(&t, premier, "Premier", Some(picture("icon-premier", MediaKind::Icon, "icon-night-shift.webp", 192, 192)), 0, 0),
        space(&d, moss, "Moss & Lichen", Some(picture("icon-moss", MediaKind::Icon, "icon-moss-lichen.webp", 192, 192)), 0, 1),
        space(&s, harbor, "Harbor Labs", Some(picture("icon-harbor", MediaKind::Icon, "logo-harbor-labs.png", 192, 192)), 0, 1),
    ];
    let directs = |name: &str| Group { kind: GroupKind::Directs, ..Group::new("directs", name, 9) };
    let groups = vec![
        (Key::new(&t, premier), vec![Group::new("rooms", "Rooms", 0), directs("Direct messages")]),
        (Key::new(&d, moss), vec![Group::new("info", "Information", 0), Group::new("text", "Text channels", 1), Group::new("voice", "Voice", 2)]),
        (Key::new(&s, harbor), vec![Group::new("eng", "Engineering", 0), directs("Direct messages")]),
    ];
    let accounts = vec![
        // Discord first: an account that is a person names me on You and the tab bar.
        account(d.clone(), ME_NAME, 3, true, Presence::Online),
        account(s.clone(), "Harbor Labs", 1, true, Presence::Idle),
        account(t.clone(), "Premier", 1, true, Presence::Online),
        // Muted Telegram rows never raise the rail, so the account sits at 0.
        account(tg.clone(), "Telegram", 0, false, Presence::Online),
    ];
    Fixture { accounts, spaces, groups, rows, inbox, messages }
}

// Answers.

fn networks(fixture: &Fixture) -> Vec<NetworkStatus> {
    protocol::Network::ALL
        .into_iter()
        .map(|network| NetworkStatus {
            network,
            link: if fixture.accounts.iter().any(|a| a.key.network == network) { Link::Connected } else { Link::SignedOut },
        })
        .collect()
}

/// The key of the demo's conversation with this id, for the screenshot harness's steps.
#[allow(dead_code)] // Read by the gui-shot steps only.
pub(crate) fn key_of(id: &str) -> Option<Key> {
    fixture().rows.iter().find(|row| row.key.id == id).map(|row| row.key.clone())
}

fn find(key: &Key) -> Option<&'static Conversation> {
    fixture().rows.iter().find(|row| &row.key == key)
}

fn messages_of(key: &Key) -> &'static [Message] {
    fixture().messages.iter().find(|(k, _)| k == key).map_or(&[], |(_, m)| m.as_slice())
}

const FERRY_ORIGINAL: &str = "Cambió el horario del ferry. Ahora salimos a las 7:40.";
const FERRY_ENGLISH: &str = "The ferry schedule changed. We leave at 7:40 now.";

#[test]
fn demo_translates_the_ferry_message_without_replacing_it() {
    let conversation = key_of("dm-nadia").unwrap();
    let message = &messages_of(&conversation)[0];
    let response = answer(&Request::Translate {
        conversation: conversation.clone(),
        message_id: message.id.clone(),
        to: "en".into(),
    }).unwrap();
    let Response::Translated { translation, .. } = response else { panic!("expected a translation") };
    assert_eq!(translation.text, FERRY_ENGLISH);
    assert_eq!(translation.source_lang.as_deref(), Some("es"));
    assert_eq!(messages_of(&conversation)[0].text, FERRY_ORIGINAL);
}

fn conversations(rows: Vec<Conversation>, offset: u32, limit: u32) -> Response {
    let counts = counts_of(&rows);
    rows_page(rows, counts, offset, limit)
}

/// How many rows each Inbox filter holds: counted over the whole list, whatever filter is on,
/// as chatd counts them (`InboxCounts`). Counted over the filtered rows, Unread said 6 under
/// All and 2 under Mentions.
fn counts_of(rows: &[Conversation]) -> InboxCounts {
    InboxCounts {
        all: rows.len() as u32,
        unread: rows.iter().filter(|r| r.unread > 0 && !r.muted).count() as u32,
        mentions: rows.iter().filter(|r| r.mentions > 0).count() as u32,
        apps: 0,
        activity: rows.iter().filter(|r| !r.muted && (r.mentions > 0 || (r.followed && r.unread > 0))).count() as u32,
    }
}

fn rows_page(rows: Vec<Conversation>, counts: InboxCounts, offset: u32, limit: u32) -> Response {
    let total = rows.len() as u32;
    let page = rows.into_iter().skip(offset as usize).take(limit.max(1) as usize).collect();
    Response::Conversations { conversations: page, total, counts }
}

fn inbox(network: Option<Network>, filter: InboxFilter) -> Vec<Conversation> {
    let fixture = fixture();
    let mut rows: Vec<Conversation> = fixture
        .inbox
        .iter()
        .filter_map(find)
        .filter(|row| network.is_none_or(|n| row.key.network == n))
        .filter(|row| match filter {
            InboxFilter::All => true,
            InboxFilter::Unread => (row.unread > 0 && !row.muted) || row.mentions > 0,
            InboxFilter::Mentions => row.mentions > 0,
            InboxFilter::Activity => !row.muted && (row.mentions > 0 || (row.followed && row.unread > 0)),
            InboxFilter::Directs => row.kind.is_direct(),
        })
        .cloned()
        .collect();
    rows.sort_by(|a, b| b.starred.cmp(&a.starred).then(b.updated.cmp(&a.updated)));
    rows
}

/// What Catch up asks for: every waiting conversation with its newest unread messages.
fn all_unreads() -> Response {
    let groups = inbox(None, InboxFilter::Unread)
        .into_iter()
        .filter(|row| !row.muted)
        .map(|row| {
            let theirs: Vec<Message> = messages_of(&row.key).iter().filter(|message| !message.outgoing).cloned().collect();
            let messages = theirs[theirs.len().saturating_sub(row.unread as usize)..].to_vec();
            protocol::UnreadGroup { total_unread: row.unread, conversation: row, messages }
        })
        .collect();
    Response::AllUnreads { groups }
}

fn page(key: &Key, page: &Page, limit: u32) -> Response {
    let all = messages_of(key);
    let limit = limit.max(1) as usize;
    let (from, to) = match page {
        Page::Newest => (all.len().saturating_sub(limit), all.len()),
        Page::Before { id } => {
            let end = all.iter().position(|m| &m.id == id).unwrap_or(0);
            (end.saturating_sub(limit), end)
        }
        Page::After { id } => {
            let start = all.iter().position(|m| &m.id == id).map_or(all.len(), |at| at + 1);
            (start, (start + limit).min(all.len()))
        }
        Page::Around { id } => {
            let at = all.iter().position(|m| &m.id == id).unwrap_or(0);
            let start = at.saturating_sub(limit / 2);
            (start, (start + limit).min(all.len()))
        }
    };
    let messages = all[from..to].to_vec();
    #[cfg(feature = "gui-shot")]
    let messages = {
        let mut messages = messages;
        if let (Ok(reason), Some(last)) = (std::env::var("TINYCLIENT_SHOT_SEND_ERROR"), messages.last_mut()) {
            last.sender = sender(ME);
            last.outgoing = true;
            last.state = protocol::SendState::Failed { reason };
            last.text = "A message that could not be sent.".into();
        }
        messages
    };
    Response::Messages {
        conversation: key.clone(),
        messages,
        last_read: find(key).and_then(|row| row.last_read.clone()).or_else(|| all.last().map(|m| m.id.clone())),
        older: from > 0,
        newer: to < all.len(),
        start: from == 0,
    }
}

fn members(key: &Key) -> Vec<Person> {
    let mut ids: Vec<&str> = Vec::new();
    for message in messages_of(key) {
        if message.sender.id != ME && !ids.contains(&message.sender.id.as_str()) {
            ids.push(&message.sender.id);
        }
    }
    if ids.is_empty() || !find(key).is_some_and(|row| row.kind.is_direct()) {
        let more: Vec<&str> = PEOPLE.iter().filter(|w| w.network == key.network && !ids.contains(&w.id)).map(|w| w.id).collect();
        ids.extend(more);
    }
    let mut people: Vec<Person> = ids.into_iter().filter_map(who).map(person_of).collect();
    people.insert(0, me_on(&key.account()));
    people
}

fn profile(person: &Key) -> Response {
    let base = if person.id == ME { me_on(&person.account()) } else { who(&person.id).map(person_of).unwrap_or_else(|| Person::new(person.clone(), "Someone")) };
    let mut profile = Profile::of(base);
    match person.id.as_str() {
        "yusuf" => {
            profile.bio = "Trail cams, foxes and far too many batteries. Weekend forager.".into();
            profile.pronouns = "he/him".into();
            profile.mutual_spaces = vec!["Moss & Lichen".into(), "Night Shift".into()];
            profile.mutual_friends = 6;
            profile.accent = Some(0x2f6f4f);
            profile.time_zone = "Europe/Istanbul".into();
            profile.utc_offset = Some(3 * 3600);
            profile.since = Some(on_day(1_200, 12, 0));
        }
        "priya" | "mara" | "imogen" | "theo" => {
            profile.title = who(&person.id).map_or("", |w| w.title).into();
            profile.department = "Product & Engineering".into();
            profile.time_zone = "Europe/London".into();
            profile.utc_offset = Some(0);
        }
        _ => {
            profile.bio = "Out in the woods most weekends.".into();
            profile.mutual_spaces = vec!["Moss & Lichen".into()];
        }
    }
    Response::Profile { profile: Box::new(profile) }
}

fn hits(query: &str, only: Option<&Key>) -> Vec<MessageHit> {
    let needle = query.to_lowercase();
    let fixture = fixture();
    let mut out: Vec<MessageHit> = fixture
        .messages
        .iter()
        .filter(|(key, _)| only.is_none_or(|only| only == key))
        .flat_map(|(key, all)| {
            let row = find(key);
            all.iter().filter(|m| !needle.is_empty() && m.text.to_lowercase().contains(&needle)).map(move |m| MessageHit {
                conversation: key.clone(),
                message_id: m.id.clone(),
                sent: m.sent,
                sender: m.sender.name.clone(),
                snippet: m.text.replace('\n', " "),
                title: row.map(|r| r.title.clone()).unwrap_or_default(),
                space_title: row.map(|r| r.space_title.clone()).unwrap_or_default(),
                outgoing: m.outgoing,
                age_restricted: row.is_some_and(|r| r.age_restricted),
            })
        })
        .collect();
    out.sort_by(|a, b| b.sent.cmp(&a.sent));
    out
}

/// The Tiny server "Premier", as its owner sees it: nine people, channels and voice rooms in two
/// categories, one open invite. With `--tiny-empty`, its owner alone.
fn premier() -> protocol::TinyCommunity {
    let member = |user_id: &str, name: &str, email: &str, role: &str, days: i64| protocol::TinyMember {
        user_id: user_id.into(),
        email: email.into(),
        display_name: name.into(),
        role: role.into(),
        created_at: stamp(on_day(days, 12, 0)),
        roles: match user_id {
            "halvard" => vec!["role-captain".into()],
            "ana" | "leila" | "sofia" => vec!["role-regular".into()],
            _ => Vec::new(),
        },
        // The timeout in the audit log still runs.
        timeout_until: (user_id == "jonas").then(|| stamp(now() + 45 * 60)),
        avatar_path: if user_id == ME { photo("avatar-robin-vale.jpg") } else { who(user_id).and_then(|who| who.photo).map(photo).unwrap_or_default() },
        ..Default::default()
    };
    let text = |id: &str, name: &str, category: &str, position: i32| protocol::TinyChannel { category_id: Some(category.into()), position, ..protocol::TinyChannel::new(id, name) };
    let voice = |id: &str, name: &str, category: &str, position: i32| protocol::TinyRoom { category_id: Some(category.into()), position, ..protocol::TinyRoom::new(id, name) };
    let seat = |user_id: &str| protocol::TinySeat { user_id: user_id.into(), ..Default::default() };
    let category = |id: &str, name: &str, position: i32| protocol::TinyCategory { id: id.into(), name: name.into(), position };
    let mut community = protocol::TinyCommunity {
        role: "owner".into(),
        members: vec![
            member(ME, ME_NAME, "robin@example.com", "owner", 120),
            member("halvard", "Halvard Eide", "halvard@example.com", "admin", 90),
            member("ana", "Ana Ruiz", "", "member", 12),
            member("rosa", "Grandma Rosa", "", "member", 80),
            member("leila", "Leila Haddad", "", "member", 75),
            member("sofia", "Sofia Lindgren", "", "member", 60),
            member("jonas", "Jonas Feldt", "", "member", 41),
            member("ben", "Ben Okoro", "", "member", 33),
            member("wren", "Wren Halloran", "", "member", 5),
        ],
        invites: vec![protocol::TinyInvite {
            id: "inv-1".into(),
            role: "member".into(),
            created_by: ME.into(),
            expires_at: stamp(now() + 5 * 86_400),
            accepted_at: None,
            accepted_by: None,
            ..Default::default()
        }],
        // Sign-in chatter above a timeout: the home keeps the passkeys under Admin.
        audit: {
            let row = |id: i64, actor: Option<(&str, &str)>, action: &str, subject: (&str, &str), minutes: i64| protocol::TinyAudit {
                id,
                actor_id: actor.map(|(id, _)| id.into()),
                actor_name: actor.map(|(_, name)| name.into()).unwrap_or_default(),
                action: action.into(),
                subject_user_id: Some(subject.0.into()),
                subject_name: subject.1.into(),
                created_at: stamp(now() - minutes * 60),
                ..Default::default()
            };
            let (halvard, ana, jonas) = (("halvard", "Halvard Eide"), ("ana", "Ana Ruiz"), ("jonas", "Jonas Feldt"));
            vec![
                row(6, Some(halvard), "passkey.add", halvard, 20),
                row(5, Some(halvard), "passkey.add", halvard, 21),
                row(4, Some(ana), "passkey.claim", ana, 45),
                row(3, None, "passkey.claim_link", ana, 50),
                protocol::TinyAudit { detail: r#"{"added":["role-regular"],"removed":["role-rookie"]}"#.into(), ..row(11, Some(halvard), "member.roles", ana, 55) },
                protocol::TinyAudit {
                    reason: "Shouting over the music".into(),
                    detail: format!(r#"{{"until":"{}"}}"#, stamp(now() + 45 * 60)),
                    ..row(2, Some((ME, ME_NAME)), "member.timeout", jonas, 90)
                },
                protocol::TinyAudit { detail: r#"{"id":"c-news","role_id":"role-regular","allow":2,"deny":0}"#.into(), ..row(10, Some(halvard), "channel.override", halvard, 130) },
                protocol::TinyAudit { detail: r#"{"id":"c-news","name":"server-news"}"#.into(), ..row(9, Some(halvard), "channel.create", halvard, 135) },
                protocol::TinyAudit { detail: r#"{"room_id":"r-games","to_room_id":"r-focus"}"#.into(), ..row(8, Some(("leila", "Leila Haddad")), "call.move", ("wren", "Wren Halloran"), 170) },
            ]
        },
        origin: "https://premier.example".into(),
        rooms: vec![
            // A made-up call in a room (`TINYCLIENT_SHOT_CALL=tiny_…`) has me sitting in it.
            protocol::TinyRoom {
                participants: std::env::var("TINYCLIENT_SHOT_CALL").is_ok_and(|call| call.starts_with("tiny_")).then(|| seat(ME)).into_iter().collect(),
                ..voice("r-lounge", "lounge", "cat-hangout", 0)
            },
            protocol::TinyRoom {
                participants: vec![protocol::TinySeat { speaking: true, ..seat("halvard") }, protocol::TinySeat { muted: true, ..seat("leila") }],
                ..voice("r-games", "game night", "cat-hangout", 1)
            },
            protocol::TinyRoom { participants: vec![seat("wren")], user_limit: 4, ..voice("r-focus", "quiet corner", "cat-league", 0) },
        ],
        // The inbox's "#lobby" row is this text channel.
        channels: vec![
            protocol::TinyChannel { topic: "Say hi, plan game nights, share clips".into(), ..text("c-lobby", "lobby", "cat-hangout", 0) },
            text("c-music", "music", "cat-hangout", 1),
            text("c-clips", "clips", "cat-hangout", 2),
            text("c-league", "thursday-league", "cat-league", 0),
            text("c-news", "server-news", "cat-league", 1),
        ],
        online: [ME, "halvard", "ana", "leila", "sofia", "wren"].map(String::from).to_vec(),
        media: "up".into(),
        // It speaks end-to-end encrypted text, so Encryption is one of its settings' pages.
        capabilities: protocol::TinyCapabilities { version: String::new(), features: [protocol::TINY_FEATURE_E2EE_TEXT, protocol::TINY_FEATURE_DIRECT_CALLS, protocol::TINY_FEATURE_GROUPS, protocol::TINY_FEATURE_CATEGORIES].map(String::from).to_vec(), multi_video: None },
        access: None,
        me: ME.into(),
        server: Some(protocol::TinyServerInfo {
            sign_in_methods: "passkey_or_password".into(),
            name: "Premier".into(),
            description: "Friends from the Thursday league. Games most nights, music on Fridays.".into(),
            welcome: "Say hi in the lobby and pick up a role. Voice is open all evening.".into(),
            ..Default::default()
        }),
        roles: [("role-captain", "Captain", "#f0a25a", 3), ("role-regular", "Regular", "#6fc6a8", 2), ("role-rookie", "Rookie", "#a9b4f5", 1)]
            .map(|(id, name, color, position)| protocol::TinyRole { id: id.into(), name: name.into(), color: Some(color.into()), position, hoist: true, ..Default::default() })
            .to_vec(),
        categories: vec![category("cat-hangout", "Hangout", 0), category("cat-league", "Thursday league", 1)],
        bans: Vec::new(),
        provider: String::new(),
        new_devices: Vec::new(),
        unavailable: Vec::new(),
    };
    if tiny_empty() {
        community.members.truncate(1);
        community.online.truncate(1);
        community.audit.clear();
        community.channels.clear();
        community.rooms.clear();
        community.categories.clear();
    }
    community
}

/// My passkeys on Premier: one synced and used this morning, one flagged and never used, with
/// seven recovery codes left, and a password beside them.
fn my_passkeys() -> protocol::TinyPasskeys {
    let passkey = |id: &str, label: &str, made: i64, used: Option<i64>, synced: bool, flagged: bool| protocol::TinyPasskey {
        id: id.into(),
        label: label.into(),
        created_at: stamp(on_day(made, 10, 0)),
        last_used_at: used.map(stamp),
        synced,
        flagged,
    };
    protocol::TinyPasskeys {
        passkeys: vec![passkey("pk-laptop", "1Password", 120, Some(now() - 3 * 3_600), true, false), passkey("pk-key", "YubiKey 5C", 30, None, false, true)],
        recovery_codes_left: 7,
        username: Some("robin".into()),
    }
}

/// Unix seconds as the server writes them: RFC 3339, UTC.
fn stamp(unix: i64) -> String {
    let days = unix.div_euclid(86_400);
    let seconds = unix.rem_euclid(86_400);
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z", seconds / 3600, seconds % 3600 / 60, seconds % 60)
}

/// What the made-up chatd says to one request.
/// A call in the demo: no network and no other person, only my own camera. A phone sends its
/// camera through the real path (the platform's camera, mediad's encoders, the platform's
/// decoder) and back as the other side's picture (`route_loopback`), which proves a phone's
/// whole picture path without a second device. Without a platform it is a call with nobody in it.
static DEMO_CALL: std::sync::Mutex<Option<protocol::Call>> = std::sync::Mutex::new(None);
/// The demo call just ended: the next `Wait` says so.
static DEMO_CALL_ENDED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The loopback a phone registers: turn my camera on or off; the picture that came back.
static LOOPBACK: OnceLock<(fn(bool), fn() -> Option<protocol::CallPicture>)> = OnceLock::new();
/// The phone's call itself: the microphone asked for and the audio session held while it lasts.
static LOOPBACK_CALL: OnceLock<fn(bool)> = OnceLock::new();

/// The mobile layer: plugs its camera loopback and its call's audio into the demo's call.
#[allow(dead_code)] // Registered by the Android layer's demo build.
pub fn route_loopback(camera: fn(bool), picture: fn() -> Option<protocol::CallPicture>, call: fn(bool)) {
    let _ = LOOPBACK.set((camera, picture));
    let _ = LOOPBACK_CALL.set(call);
}

/// The id the loopback's picture comes back under.
pub const LOOPBACK_ID: &str = "loopback";

fn demo_call(conversation: &protocol::Key) -> protocol::Call {
    protocol::Call {
        conversation: conversation.clone(),
        state: protocol::CallState::Joined,
        participants: vec![protocol::Participant { id: LOOPBACK_ID.into(), name: "Camera loopback".into(), ..Default::default() }],
        muted: false,
        deafened: false,
        server_muted: false,
        server_deafened: false,
        suppressed: false,
        joined: now(),
        input: String::new(),
        output: String::new(),
        input_id: String::new(),
        output_id: String::new(),
        device_notice: None,
        device_stuck: false,
        engine_linked: true,
        video: Vec::new(),
        speaking: false,
        level: None,
        output_level: None,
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
        viewers: Vec::new(),
        stream_paused: false,
        stream_security: None,
        hand_raised: false,
        reaction: None,
        invite_link: None,
        title: String::new(),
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

/// The demo call as Status shows it now, with the loopback's newest picture.
fn demo_call_now() -> Option<protocol::Call> {
    let mut held = DEMO_CALL.lock().unwrap_or_else(|p| p.into_inner());
    let call = held.as_mut()?;
    let camera = call.video.iter().any(|stream| stream.content == protocol::Content::Camera);
    call.picture = if camera { LOOPBACK.get().and_then(|(_, picture)| picture()) } else { None };
    if let Some(peer) = call.participants.first_mut() {
        peer.camera = call.picture.is_some();
    }
    Some(call.clone())
}

/// The demo call's own requests; `None` for the rest.
fn demo_call_answer(request: &Request) -> Option<Response> {
    // A desktop's `--demo` and the screenshot harness keep the demo as it was: no calls.
    if !on_phone() {
        return None;
    }
    let mut held = DEMO_CALL.lock().unwrap_or_else(|p| p.into_inner());
    match request {
        Request::CallStart { conversation } => {
            *held = Some(demo_call(conversation));
            if let Some(call) = LOOPBACK_CALL.get() {
                call(true);
            }
            Some(Response::Ok)
        }
        Request::CallEnd => {
            DEMO_CALL_ENDED.store(true, std::sync::atomic::Ordering::Relaxed);
            if let Some(call) = LOOPBACK_CALL.get() {
                call(false);
            }
            if held.take().is_some_and(|call| call.video.iter().any(|s| s.content == protocol::Content::Camera)) {
                if let Some((camera, _)) = LOOPBACK.get() {
                    camera(false);
                }
            }
            Some(Response::Ok)
        }
        Request::Media(protocol::MediaRequest::Camera { on }) => {
            let call = held.as_mut()?;
            call.video.retain(|stream| stream.content != protocol::Content::Camera);
            if *on {
                call.video.push(protocol::VideoStream { direction: protocol::Direction::Encode, content: protocol::Content::Camera, source: String::new() });
            }
            if let Some((camera, _)) = LOOPBACK.get() {
                camera(*on);
            }
            Some(Response::Ok)
        }
        Request::Media(_) if held.is_some() => Some(Response::Ok),
        _ => None,
    }
}

pub fn answer(request: &Request) -> std::io::Result<Response> {
    if let Some(answer) = demo_call_answer(request) {
        return Ok(answer);
    }
    let fixture = fixture();
    let answer = match request {
        Request::Ping => Response::Pong,
        Request::Status => Response::Status {
            networks: networks(fixture),
            accounts: fixture.accounts.clone(),
            media: Media::Stopped,
            // The loopback call (a real camera through the phone's codec) when one runs, else the
            // simulated one.
            call: demo_call_now().or_else(live::current),
            ring: None,
            seq: live::seq(),
            keychain: protocol::Keychain::default(),
            started: 1,
            // No session: a shot starts nothing that would share it.
            session: String::new(),
            notice: String::new(),
        },
        // Nothing ever changes: the wait runs out and is asked again, as a quiet chatd's does.
        // The loopback call changes by itself (its picture, its clock): say so a few times a second
        // while it runs. Otherwise only the simulated call (live) changes anything.
        Request::Wait { since } => {
            if DEMO_CALL.lock().unwrap_or_else(|p| p.into_inner()).is_some() || DEMO_CALL_ENDED.swap(false, std::sync::atomic::Ordering::Relaxed) {
                std::thread::sleep(std::time::Duration::from_millis(250));
                return Ok(Response::Changes { seq: since + 1, reset: false, changes: vec![protocol::Change::Status] });
            }
            return live::wait(*since);
        }
        Request::Inbox { network, filter, offset, limit } => rows_page(inbox(*network, *filter), counts_of(&inbox(*network, InboxFilter::All)), *offset, *limit),
        Request::Spaces { network } => Response::Spaces {
            spaces: fixture.spaces.iter().filter(|s| network.is_none_or(|n| s.key.network == n)).cloned().collect(),
        },
        Request::Tree { space, offset, limit, .. } => {
            let groups = fixture.groups.iter().find(|(k, _)| k == space).map(|(_, g)| g.clone()).unwrap_or_default();
            let mut rows: Vec<Conversation> = fixture
                .rows
                .iter()
                .filter(|row| row.key.account() == space.account() && row.space.as_deref() == Some(space.id.as_str()))
                .filter(|_| !(tiny_empty() && space.network == Network::Tiny))
                .cloned()
                .collect();
            rows.sort_by_key(|row| {
                let group = groups.iter().position(|g| Some(&g.id) == row.group.as_ref()).unwrap_or(99);
                (group, row.position)
            });
            let groups = groups
                .into_iter()
                .map(|g| Group { count: rows.iter().filter(|r| r.group.as_ref() == Some(&g.id)).count() as u32, ..g })
                .collect();
            let total = rows.len() as u32;
            Response::Tree {
                space: space.clone(),
                groups,
                conversations: rows.into_iter().skip(*offset as usize).take(*limit as usize).collect(),
                total,
            }
        }
        Request::Conversation { conversation } => match find(conversation) {
            Some(row) => Response::Conversation { conversation: row.clone() },
            None => Response::Error { code: protocol::ErrorCode::NotFound, detail: "Not in the demo.".into() },
        },
        Request::Find { network, query, limit } => {
            let needle = query.to_lowercase();
            let rows = fixture
                .rows
                .iter()
                .filter(|row| network.is_none_or(|n| row.key.network == n) && row.title.to_lowercase().contains(&needle))
                .cloned()
                .collect();
            conversations(rows, 0, *limit)
        }
        Request::Home { network, offset, limit, .. } => {
            let rows = inbox(Some(*network), InboxFilter::All).into_iter().filter(|row| row.space.is_none()).collect();
            conversations(rows, *offset, *limit)
        }
        Request::Threads { space, offset, limit } => {
            let rows = fixture.rows.iter().filter(|r| r.kind == ConversationKind::Thread && r.space.as_deref() == Some(space.id.as_str())).cloned().collect();
            conversations(rows, *offset, *limit)
        }
        Request::Topics { .. } | Request::InVoice { .. } => conversations(Vec::new(), 0, 1),
        Request::ForumInfo { forum } => Response::ForumInfo {
            info: protocol::ForumInfo {
                forum: forum.clone(),
                guidelines: String::new(),
                tags: Vec::new(),
                require_tag: false,
                media: false,
                default_slowmode: 0,
            },
        },
        Request::ForumPost { .. } => Response::Error {
            code: protocol::ErrorCode::Unsupported,
            detail: "Creating forum posts is not supported in demo mode.".into(),
        },
        Request::Folders { .. } => Response::Folders { folders: Vec::new() },
        Request::SearchMessages { conversation, query, limit, .. } => {
            Response::MessageHits { hits: hits(query, conversation.as_ref()).into_iter().take(*limit as usize).collect(), cursor: None, not_searched: Vec::new(), total: None }
        }
        Request::SearchNetwork { conversation, query, .. } => Response::MessageHits { hits: hits(query, conversation.as_ref()), cursor: None, not_searched: Vec::new(), total: None },
        Request::SearchCalendar { .. } => Response::SearchCalendar { days: Vec::new() },
        Request::Messages { conversation, page: at, limit } => page(conversation, at, *limit),
        Request::AllUnreads { .. } => all_unreads(),
        Request::Pinned { conversation } => Response::Pinned {
            conversation: conversation.clone(),
            messages: messages_of(conversation).iter().filter(|m| m.id == "m07").cloned().collect(),
        },
        Request::Shared { conversation, kind, .. } => {
            let items = shared(conversation, *kind);
            Response::Shared { conversation: conversation.clone(), more: false, complete: true, total: Some(items.len() as u32), items }
        }
        Request::Reactions { conversation } => Response::Reactions {
            conversation: conversation.clone(),
            rules: serde_json::from_value(serde_json::json!({})).expect("the default rules"),
        },
        Request::SendRules { conversation } => Response::SendRules {
            conversation: conversation.clone(),
            rules: protocol::SendRules::default(),
        },
        Request::ModerateMember { .. }
        | Request::SetAdmin { .. }
        | Request::TransferOwnership { .. }
        | Request::UpdateChatSettings { .. }
        | Request::SetDefaultSendAs { .. } => Response::Ok,
        Request::AdminLog { conversation, .. } => Response::AdminLog {
            conversation: conversation.clone(),
            entries: Vec::new(),
        },
        Request::SendAsOptions { conversation } => Response::SendAsOptions {
            conversation: conversation.clone(),
            peers: Vec::new(),
            default: None,
        },
        Request::Catalog { account, kind, query, .. } if media_enabled(account.network) => {
            Response::Catalog { items: media_catalog(*kind, query), cursor: None }
        }
        Request::Catalog { .. } => Response::Catalog { items: Vec::new(), cursor: None },
        Request::SaveGif { .. } | Request::StickerSet { .. } | Request::FaveSticker { .. } => Response::Ok,
        Request::Transcribe { .. } => Response::Transcription { transcription: protocol::Transcription::default() },
        Request::RateTranscript { .. } => Response::Ok,
        Request::Translate { conversation, message_id, to } => {
            let target_lang = protocol::normalize_language_tag(to);
            let original = messages_of(conversation)
                .iter()
                .find(|m| m.id == *message_id)
                .map(|m| m.text.as_str())
                .unwrap_or("");
            Response::Translated {
                conversation: conversation.clone(),
                message_id: message_id.clone(),
                translation: protocol::Translation {
                    text: if original == FERRY_ORIGINAL && target_lang == "en" {
                        FERRY_ENGLISH.to_owned()
                    } else {
                        format!("[{target_lang}] {original}")
                    },
                    source_lang: (original == FERRY_ORIGINAL).then(|| "es".to_owned()),
                    target_lang,
                },
            }
        }
        Request::Watch(watching) => {
            let people = watching
                .people
                .iter()
                .filter_map(|key| if key.id == ME { Some(me_on(&key.account())) } else { who(&key.id).map(person_of) })
                .collect();
            Response::Watching { people, typists: Vec::new() }
        }
        Request::People { network, query, offset, limit, .. } => {
            let needle = query.as_deref().unwrap_or("").to_lowercase();
            let people: Vec<Person> = PEOPLE
                .iter()
                .filter(|w| network.is_none_or(|n| w.network == n) && w.name.to_lowercase().contains(&needle))
                .map(person_of)
                .collect();
            let total = people.len() as u32;
            Response::People { people: people.into_iter().skip(*offset as usize).take(*limit as usize).collect(), total, settled: Vec::new() }
        }
        Request::Around { network } => {
            let mine = |w: &&Who| network.is_none_or(|n| w.network == n);
            Response::Around {
                requests: 0,
                in_call: Vec::new(),
                online: PEOPLE.iter().filter(mine).filter(|w| w.presence.is_around()).map(person_of).collect(),
                recent: PEOPLE.iter().filter(mine).filter(|w| !w.presence.is_around()).map(person_of).collect(),
            }
        }
        Request::Members { conversation, offset, .. } => {
            let people = members(conversation);
            let online = people.iter().filter(|p| p.presence.is_around()).count() as u32;
            Response::Members {
                pending: false,
                conversation: conversation.clone(),
                sections: vec![
                    MemberSection { name: "Online".into(), count: online },
                    MemberSection { name: "Offline".into(), count: people.len() as u32 - online },
                ],
                offset: *offset,
                members: {
                    let mut sorted = people;
                    sorted.sort_by_key(|p| !p.presence.is_around());
                    sorted
                },
            }
        }
        Request::Profile { person, .. } => profile(person),
        Request::ConversationInfo { conversation } => match find(conversation) {
            Some(row) => Response::ConversationInfo {
                info: Box::new(ConversationInfo {
                    conversation: row.clone(),
                    description: row.topic.clone(),
                    members: Some(members(conversation).len() as u32),
                    online: Some(members(conversation).iter().filter(|p| p.presence.is_around()).count() as u32),
                    created: Some(on_day(400, 10, 0)),
                    creator: "Ines Marchetti".into(),
                    notify: if row.muted { Notify::Nothing } else { Notify::All },
                    pinned: Some(1),
                    external: String::new(),
                    link: String::new(),
                    disappearing: row.disappearing,
                    bookmarks: Vec::new(),
                    pending_requests: 0,
                    tabs: Vec::new(),
                    meeting: None,
                }),
            },
            None => Response::Error { code: protocol::ErrorCode::NotFound, detail: "Not in the demo.".into() },
        },
        Request::SpaceInfo { space } => match fixture.spaces.iter().find(|s| &s.key == space) {
            Some(found) => Response::SpaceInfo {
                info: Box::new(SpaceInfo {
                    space: found.clone(),
                    description: "A friendly corner for foragers, lichen nerds and trail-cam watchers.".into(),
                    members: Some(1_284),
                    online: Some(212),
                    nickname: String::new(),
                    roles: vec!["Member".into()],
                    notify: Notify::Mentions,
                    tags: Vec::new(),
                    banner: None,
                    boost_level: 0,
                    boosts: 0,
                    mark: None,
                    system_channel_id: None,
                    afk_channel_id: None,
                    afk_timeout: 0,
                    default_notify: None,
                    vanity_url: None,
                    invites_disabled: false,
                    can_change_nickname: found.key.network == Network::Discord,
                    suppress_everyone: false,
                    suppress_roles: false,
                    highlights: true,
                    events: true,
                    mobile_push: true,
                    channel_overrides: Vec::new(),
                    privacy: Some(protocol::SpacePrivacy::default()),
                    link: String::new(),
                    domain: String::new(),
                    url: String::new(),
                }),
            },
            None => Response::Error { code: protocol::ErrorCode::NotFound, detail: "Not in the demo.".into() },
        },
        Request::SetSpaceOptions { .. } => Response::Ok,
        Request::GetNetworkPrivacy { .. } => Response::NetworkPrivacy { privacy: protocol::NetworkPrivacy::default() },
        Request::SetNetworkPrivacy { privacy, .. } => Response::NetworkPrivacy { privacy: privacy.clone() },
        Request::SetSpacePrivacy { .. } => Response::Ok,
        Request::Fetch { .. } | Request::FetchPreview { .. } => Response::Media { files: Vec::new() },
        // The screenshot fixture has no chatd playback service. Its local
        // muted preview works, but accepting Start would leave the viewer
        // waiting for a Playback event that can never arrive.
        Request::Play(protocol::PlayRequest::Start { file, .. }) if file == "demo-camera2-clip.mp4" => Response::Error {
            code: protocol::ErrorCode::Unsupported,
            detail: "This offline demo supports a muted preview in the chat.".into(),
        },
        Request::Settings => Response::Settings { values: Vec::new() },
        Request::GetDefaultDisappearing { .. } => Response::DefaultDisappearing { seconds: 0 },
        Request::SuggestedFolders { .. } => Response::SuggestedFolders { folders: Vec::new() },
        Request::TopicIcons { .. } | Request::MessageEffects { .. } => Response::Catalog { items: Vec::new(), cursor: None },
        Request::Storage => Response::Storage { messages: 48_213, files: 734_003_200, chats: Vec::new() },
        Request::Prunable { .. } => Response::Prunable { messages: 0, bytes: 0 },
        Request::SignIn { .. } => Response::Error { code: protocol::ErrorCode::SignIn, detail: "The sign-in window was closed.".into() },
        // A conversation begun here is only as long-lived as its page: no list holds it.
        Request::StartDirect { person } | Request::StartDirectCall { person } => match who(&person.id) {
            Some(who) => Response::Conversation { conversation: direct(&person.account(), &format!("dm-new-{}", who.id), who.id, now()) },
            None => Response::Ok,
        },
        Request::StartGroup { account, people, .. } => {
            let names: Vec<&str> = people.iter().filter_map(|key| who(&key.id)).map(|who| who.name.split(' ').next().unwrap_or(who.name)).collect();
            Response::Conversation { conversation: row(account, "g-new", ConversationKind::Group, &names.join(", "), now()) }
        }
        Request::TinyCommunity { cached: true, .. } => Response::Error { code: protocol::ErrorCode::NotFound, detail: String::new() },
        Request::TinyCommunity { .. } => Response::TinyCommunity { community: premier() },
        Request::TinyPasskeysRead { .. } => Response::TinyPasskeys { passkeys: my_passkeys() },
        Request::TinyE2ee { ask: protocol::E2eeAsk::Status, .. } => Response::TinyE2ee { status: e2ee_status() },
        Request::TinyE2ee { ask: protocol::E2eeAsk::Link, .. } => Response::TinyE2eeLink { link: e2ee_link() },
        Request::TinyE2ee { ask: protocol::E2eeAsk::Person { user_id }, .. } => match e2ee_status().people.into_iter().find(|person| person.user_id == *user_id) {
            Some(person) => Response::TinyE2eePerson { person },
            None => Response::Error { code: protocol::ErrorCode::NotFound, detail: "Nobody by that id.".into() },
        },
        // A call moves by itself (`live`): ringing, connected, people talking in turn.
        Request::CallStart { .. }
        | Request::CallEnd
        | Request::CallDecline
        | Request::CallAccept
        | Request::CallSet { .. }
        | Request::CallTalk { .. }
        | Request::Media(_) => return Ok(live::answer(request).unwrap_or(Response::Ok)),
        Request::SignInBegin { .. } | Request::Handoff { .. } => Response::Error { code: protocol::ErrorCode::Unsupported, detail: "Not in the demo.".into() },
        // Everything that would change something: taken, and forgotten.
        _ => Response::Ok,
    };
    Ok(answer)
}

/// Encryption on Premier, as this device sees it: set up, a second device of mine, and the two
/// people met in encrypted conversations, one verified and one whose number changed.
fn e2ee_status() -> protocol::E2eeStatus {
    // Explicitly fabricated layout fixtures. This path exists only in the screenshot build;
    // regular demo/mobile builds and the real request transport never read it.
    #[cfg(feature = "gui-shot")]
    if let Some(status) = std::env::var_os("TINYCLIENT_SHOT_E2EE_STATUS")
        .and_then(|path| std::fs::read(path).ok())
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
    {
        return status;
    }
    default_e2ee_status()
}

fn e2ee_link() -> Option<protocol::E2eeLink> {
    #[cfg(feature = "gui-shot")]
    if let Some(link) = std::env::var_os("TINYCLIENT_SHOT_E2EE_LINK")
        .and_then(|path| std::fs::read(path).ok())
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
    {
        return link;
    }
    None
}

fn default_e2ee_status() -> protocol::E2eeStatus {
    use protocol::{DeviceState, E2eeDevice, E2eePerson, E2eeStatus, Trust};
    let digits = |seed: u32| -> String { (0..60u32).map(|n| char::from(b'0' + ((n * 7 + seed * 3 + n / 5) % 10) as u8)).collect() };
    let device = |id: &str, label: &str, fingerprint: &str, this: bool| E2eeDevice {
        device_id: id.into(),
        label: label.into(),
        created_at: "2026-10-02T09:14:00Z".into(),
        fingerprint: fingerprint.into(),
        this,
        untrusted: false,
    };
    E2eeStatus {
        mode: "optional".into(),
        device: DeviceState::Ready,
        device_id: "dev-phone".into(),
        fingerprint: "3f9a 41c2 07be d815".into(),
        devices: vec![device("dev-phone", "Robin's phone", "3f9a 41c2 07be d815", true), device("dev-laptop", "Work laptop", "a17e 9c04 52fd 3b60", false)],
        people: vec![
            E2eePerson {
                user_id: "ana".into(),
                name: "Ana Ruiz".into(),
                safety: digits(1),
                devices: vec![device("dev-ana", "", "c4d2 8e11 f093 6a7b", false)],
                trust: Trust::Verified,
                identity_changed: false,
            },
            E2eePerson {
                user_id: "halvard".into(),
                name: "Halvard Eide".into(),
                safety: digits(4),
                devices: vec![device("dev-halvard", "", "7b30 e5a9 1d6c 0f42", false)],
                trust: Trust::Changed,
                identity_changed: false,
            },
        ],
        recovery_set: true,
        backup: false,
        linking: true,
        ..E2eeStatus::default()
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use protocol::Badge;

    #[test]
    fn discord_media_scene_uses_local_photo_gif_and_video_with_a_poster() {
        let messages = media_messages(1_800_000_000);
        let media: Vec<_> = messages.iter().flat_map(|m| m.attachments.iter()).collect();
        assert_eq!(media.iter().map(|a| a.file.kind).collect::<Vec<_>>(), [MediaKind::Image, MediaKind::Gif, MediaKind::Video]);
        assert_eq!(media[1].mime, "image/gif");
        assert_eq!(media[2].duration, 5);
        assert_eq!(media[2].mime, "video/mp4");
        let poster = media[2].thumb.as_ref().expect("video poster");
        assert_eq!((poster.width, poster.height), (640, 360));
        for file in media.iter().map(|a| &a.file).chain([poster]) {
            let path = file.path.as_deref().expect("offline file");
            assert_eq!(std::fs::metadata(path).unwrap().len(), file.bytes);
            assert!((1..=10 * 1024 * 1024).contains(&file.bytes));
        }
    }

    #[test]
    fn offline_gif_categories_search_real_clips_and_offer_text_suggestions() {
        let browse = media_catalog(CatalogKind::Gifs, "");
        assert!(browse.iter().any(|item| item.pack == "Favorites" && item.animated));
        let term = browse.iter().find_map(|item| item.id.strip_prefix("cat:")).expect("a search category");
        let search = media_catalog(CatalogKind::Gifs, &term.to_uppercase());
        assert!(search.iter().filter(|item| item.file.is_some()).count() >= 2);
        assert!(search.iter().any(|item| item.file.is_none() && item.id.starts_with("cat:")));
        assert!(media_catalog(CatalogKind::Gifs, "no-such-animal").is_empty());
        for item in browse.iter().chain(media_catalog(CatalogKind::Stickers, "").iter()) {
            assert!(item.file.as_ref().and_then(|f| f.path.as_deref()).is_some_and(|path| std::path::Path::new(path).is_file()));
        }
    }

    #[test]
    fn the_tiny_server_is_lived_in_and_every_person_in_it_exists() {
        let community = premier();
        assert!(community.members.len() >= 8);
        for id in community.online.iter().chain(community.rooms.iter().flat_map(|room| room.participants.iter().map(|seat| &seat.user_id))) {
            assert!(community.member(id).is_some(), "{id} is online or seated but not a member");
        }
        let fixture = build();
        let directs: Vec<_> = fixture.rows.iter().filter(|row| row.key.network == Network::Tiny && row.kind.is_direct()).collect();
        assert!(directs.len() >= 5 && directs.iter().all(|row| row.space.as_deref() == Some("server")), "a DM outside the space is in no list of the server");
        for channel in &community.channels {
            assert!(fixture.rows.iter().any(|row| row.key.id == channel.id), "#{} has no row", channel.name);
        }
    }

    #[test]
    fn the_demo_has_its_shape() {
        let fixture = build();
        assert_eq!(fixture.accounts.len(), 4);
        assert_eq!(fixture.inbox.len(), 15);
        let mentions = fixture.rows.iter().filter(|r| r.mentions > 0).count();
        assert_eq!(mentions, 2);
        assert_eq!(fixture.rows.iter().filter(|r| fixture.inbox.contains(&r.key) && r.muted).count(), 2);
        // The seeded muted Telegram row: the bell-off beside its quiet count (`03` §4).
        let nadia = fixture.rows.iter().find(|r| r.key.id == "dm-nadia").unwrap();
        assert!(nadia.muted && nadia.unread == 3 && nadia.key.network == Network::Telegram);
        assert_eq!(crate::gui::components::mute_mark(nadia), Some("icons/bell-off.svg"));
        assert_eq!(crate::gui::components::badge_look(nadia), crate::gui::components::BadgeLook::Quiet(3));
        let carpool = fixture.messages.iter().find(|(k, _)| k.id == "g-carpool").unwrap();
        assert!(carpool.1.len() >= 25);
        assert!(fixture.rows.iter().any(|r| r.badge() == Badge::Dot));
    }
}
