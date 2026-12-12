//! `--shot` only: a made-up call for design review, so every face of the dock can be drawn with
//! no call, no mediad and no microphone. `TINYCLIENT_SHOT_CALL` names the state:
//! `ringing_out`, `incoming`, `connecting`, `joined`, `joined_speaking`, `joined_muted`,
//! `joined_deafened`, `joined_alone`, `joined_channel`, `reconnecting`, `ended`, `confirm`,
//! `incoming_strip`, `confirm_answer`, `join_call` (the header pill of a conversation whose
//! call is running), `devices_menu`, `people_menu`, and the failures `failed_noanswer`,
//! `failed_declined`, `failed_refused`, `failed_lost`, `failed_unreachable`, `failed_udp`,
//! `failed_mic`, `failed_nomic`, `failed_speaker`, `failed_engine`, `failed_dave`.
//! `moving` is the dock while a 1:1 call becomes a group call. `moved_notice` is the other
//! person's sentence. `add_call` opens the picker.
//!
//! On a Tiny server (`--mode tiny`), `tiny_` before a state puts the call in the room I sit in
//! on the demo's server instead: `tiny_joined`, `tiny_connecting`, `tiny_reconnecting`,
//! `tiny_joined_muted`, `tiny_muted_talking` (muted, and the meter hears speech),
//! `tiny_joined_speaking`, `tiny_poor` (a bad link), `tiny_failed_kicked`, `tiny_failed_lost`,
//! `tiny_failed_banned`, `tiny_ptt` (push to talk, key up) and `tiny_ptt_talking` (key held).
//!
//! A Tiny call is end-to-end encrypted, its group the room's seats. `tiny_e2ee_pending`,
//! `tiny_transport` and `tiny_check` (someone's verified key changed) show the indicator's other
//! faces; `tiny_security` opens the security panel from the channel's top bar,
//! `tiny_security_bar` from the column's compact bar. `tiny_poor`'s numbers carry audio trouble
//! too, for the health hints.
//!
//! `tiny_sharing` is a call where I share my screen and mediad has painted the first picture of
//! it for my own tile (a made-up one, the demo's schematic); `--tiny-stream` focuses my stream.
//!
//! `TINYCLIENT_SHOT_VIDEO=1` adds sample video metrics; `--tiny-menu stats-video` selects
//! the compact health card's Video tab. These are design previews, not measured call proof.

use super::phone::{Sheet, Shown};
use super::security::Place;
use super::{now, Confirm, Ended, Menu, Subject};
use crate::gui::state::Snapshot;
use protocol::{
    Call, CallFailure, CallSecurity, CallState, ConversationKind, Key, Network, Occupant, Occupants, Participant, SecureMember,
    SecurityMode, Trust,
};

fn asked() -> Option<String> {
    std::env::var("TINYCLIENT_SHOT_CALL").ok().filter(|name| !name.is_empty())
}

/// The state asked for, without the `tiny_` that says where.
fn named() -> Option<String> {
    asked().map(|name| name.strip_prefix("tiny_").map_or_else(|| name.clone(), str::to_owned))
}

/// The made-up call is in a Tiny room: the shell puts it in the one I sit in.
pub(super) fn tiny() -> bool {
    asked().is_some_and(|name| name.starts_with("tiny_"))
}

/// Push to talk is on, and whether its key is held: `ptt` and `ptt_talking`.
pub(super) fn ptt() -> Option<bool> {
    match named()?.as_str() {
        "ptt" => Some(false),
        "ptt_talking" => Some(true),
        _ => None,
    }
}

/// I am talking into a muted microphone.
pub(super) fn muted_talking() -> bool {
    named().is_some_and(|name| name == "muted_talking")
}

/// The connection's numbers for a made-up Tiny call: a good link, or with `tiny_poor` a bad
/// one over TCP.
pub(super) fn stats() -> Option<protocol::CallStats> {
    let name = asked().filter(|name| name.starts_with("tiny_"))?;
    let poor = name == "tiny_poor";
    Some(protocol::CallStats {
        video: std::env::var_os("TINYCLIENT_SHOT_VIDEO").map(|_| protocol::VideoStats {
            send_kbps: 440, receive_kbps: 2100, send_fps: 30, receive_fps: 60, rendered_fps: 58,
            receive_expected: true, watching_ms: 30_000, width: 1920, height: 1080, frame_age_ms: Some(16),
            ..Default::default()
        }),
        link_measured: true,
        rtt_ms: if poor { 184 } else { 38 },
        jitter_ms: if poor { 41 } else { 4 },
        loss_permille: if poor { 62 } else { 2 },
        send_kbps: 66,
        receive_kbps: 182,
        path: if poor { protocol::CallPath::Tcp } else { protocol::CallPath::Udp },
        codec: "opus".to_owned(),
        // Counted over the call: drawn as the first poll, so as the last second's.
        playout_underruns: if poor { 2 } else { 0 },
        concealed_frames: if poor { 4 } else { 0 },
        fec_recovered: if poor { 2 } else { 0 },
        ..protocol::CallStats::default()
    })
}

/// How the made-up Tiny call is protected: end to end, with everyone else in the room's call in
/// its group (`members` are their ids, from the room the shell puts the call in).
pub(super) fn security(members: &[String]) -> Option<CallSecurity> {
    if !tiny() {
        return None;
    }
    let name = named()?;
    let mode = match name.as_str() {
        "e2ee_pending" => SecurityMode::Pending,
        "transport" => SecurityMode::Transport,
        "blocked" => SecurityMode::Blocked,
        _ => SecurityMode::EndToEnd,
    };
    let end_to_end = mode == SecurityMode::EndToEnd;
    let digits = |seed: u64, count: usize| -> String {
        let mut x = seed;
        (0..count)
            .map(|_| {
                x = x.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
                char::from(b'0' + (x >> 59) as u8 % 10)
            })
            .collect()
    };
    let members = if end_to_end {
        members
            .iter()
            .enumerate()
            .map(|(ix, user_id)| SecureMember {
                user_id: user_id.clone(),
                key: format!("{:064x}", ix + 1),
                safety: digits(ix as u64 + 11, 45),
                trust: match (ix, name.as_str()) {
                    (0, "check") => Trust::Changed,
                    (0, _) => Trust::Verified,
                    _ => Trust::Unverified,
                },
            })
            .collect()
    } else {
        Vec::new()
    };
    Some(CallSecurity {
        mode,
        code: if end_to_end { digits(7, 30) } else { String::new() },
        epoch: if end_to_end { 4 } else { 0 },
        members,
        unsupported: Vec::new(),
        server_lacks: mode == SecurityMode::Transport,
        required: false,
        ..CallSecurity::default()
    })
}

/// Which indicator the security panel is open from, when a shot opens it.
pub(super) fn security_at() -> Option<Place> {
    match named()?.as_str() {
        "security" => Some(Place::TopBar),
        "security_bar" => Some(Place::TinyBar),
        _ => None,
    }
}

/// Whether a `--shot` fixture opens the main-pane call view directly (`view_*`).
pub(super) fn view_open() -> bool {
    named().is_some_and(|name| name.starts_with("view_"))
}

/// Optional focused tile for `--shot` fixtures (`view_room_share` focuses Mara's share).
pub(super) fn focus() -> Option<super::stage::Focus> {
    match named()?.as_str() {
        "view_room_share" => Some(super::stage::Focus::Stream("mara-okafor".to_owned())),
        _ => None,
    }
}

fn channel(name: &str) -> bool {
    matches!(
        name,
        "joined_channel"
            | "devices_menu"
            | "input_menu"
            | "output_menu"
            | "camera_menu"
            | "people_menu"
            | "confirm"
            | "incoming_strip"
            | "confirm_answer"
            | "view_room_share"
    )
}

fn person(name: &str, speaking: bool, muted: bool, deafened: bool) -> Participant {
    Participant { id: name.to_lowercase().replace(' ', "-"), name: name.to_owned(), speaking, muted, deafened, ..Participant::default() }
}

fn key(id: &str) -> Key {
    Key { network: Network::Discord, account: "shot".to_owned(), id: id.to_owned() }
}

pub(super) fn call(snapshot: &Snapshot) -> Option<Call> {
    let name = named()?;
    if let Some(call) = video_fixture(&name) {
        return Some(call);
    }
    if name.starts_with("phone_") {
        return phone_shot().and_then(|shot| shot.call);
    }
    if matches!(name.as_str(), "ended" | "join_call") {
        return None;
    }
    let failed = |reason, detail: &str| CallState::Failed { reason, detail: detail.to_owned() };
    // The sentences are the ones chatd, the adapter and mediad send.
    let state = match name.as_str() {
        "ringing_out" => CallState::RingingOut,
        "incoming" => CallState::RingingIn { from: snapshot.open.as_ref().map_or_else(|| "Mara Okafor".to_owned(), |open| open.title.clone()) },
        "connecting" => CallState::Connecting,
        "reconnecting" | "view_reconnecting" | "moving" => CallState::Reconnecting,
        "view_failed" => failed(CallFailure::Lost, "The connection dropped and didn't come back. You've left the call."),
        "failed_noanswer" => failed(CallFailure::NoAnswer, "Nobody picked up."),
        "failed_declined" => failed(CallFailure::NoAnswer, "They declined the call."),
        "failed_refused" => failed(CallFailure::Refused, "Discord refused the voice connection. Try again, or take this call in Discord."),
        "failed_lost" => failed(CallFailure::Lost, "The connection to Discord dropped and didn't come back. You've left the call."),
        "failed_unreachable" => failed(
            CallFailure::Lost,
            "Couldn't reach Discord's voice server. Check your internet connection, then try again.",
        ),
        "failed_udp" => failed(
            CallFailure::Lost,
            "Discord's voice server answered, but call audio couldn't get through. A VPN or firewall may be blocking it.",
        ),
        "failed_mic" => failed(
            CallFailure::Audio,
            "Allow it in System Settings › Privacy & Security › Microphone, then call again.",
        ),
        "failed_nomic" => failed(CallFailure::Audio, "Plug in a microphone, or choose another in Microphone and speaker."),
        "failed_speaker" => failed(
            CallFailure::Audio,
            "The speaker didn't start. Reconnect it or choose another in Microphone and speaker, then try again.",
        ),
        "failed_engine" => failed(CallFailure::Engine, "The call engine stopped."),
        "failed_kicked" => failed(CallFailure::Refused, "You were removed from the call."),
        "failed_banned" => failed(CallFailure::Refused, "You were banned from this server."),
        "failed_dave" => failed(
            CallFailure::Encryption,
            "Discord raised its encryption requirement. Update tinyclient, or take this call in Discord.",
        ),
        _ => CallState::Joined,
    };
    // The open conversation's, so the header pill reads Leave or Cancel as it would.
    let conversation = snapshot.open.as_ref().map_or_else(|| key("shot"), |open| open.key.clone());
    let muted = matches!(name.as_str(), "joined_muted" | "muted_talking");
    let sharing = name == "sharing";
    let mut participants = if tiny() {
        // A Tiny stage draws the room's seats, not the call's roster.
        Vec::new()
    } else if channel(&name) {
        vec![
            person("Dev Patel", false, false, false),
            person("Iris Navarro", false, true, true),
            person("Mara Okafor", true, false, false),
            person("Tomas Lindqvist", false, true, false),
            person("Jun Aoki", false, false, false),
        ]
    } else if name == "joined_alone" {
        Vec::new()
    } else {
        // With a conversation open the call is with it, so its own picture and name are drawn.
        let peer = snapshot.open.as_ref().map_or("Mara Okafor", |open| open.title.as_str());
        vec![person(peer, name == "joined" || name == "view_direct_voice", muted, false)]
    };
    if name == "view_direct_video" {
        if let Some(peer) = participants.first_mut() {
            peer.camera = true;
        }
    }
    if name == "view_room_share" {
        if let Some(mara) = participants.iter_mut().find(|p| p.id == "mara-okafor") {
            mara.sharing = true;
        }
    }
    let joined = match name.as_str() {
        "ringing_out" => now() - 12,
        "reconnecting" => now() - 8,
        "failed_lost" | "failed_kicked" | "failed_banned" => now() - 900,
        "incoming" | "connecting" => 0,
        name if name.starts_with("failed") => 0,
        name if channel(name) => now() - 271,
        _ => now() - 724,
    };
    let menu = matches!(
        name.as_str(),
        "devices_menu"
            | "input_menu"
            | "output_menu"
            | "camera_menu"
            | "view_devices_menu"
            | "view_input_menu"
            | "view_output_menu"
    );
    let speaking = matches!(
        name.as_str(),
        "joined_speaking"
            | "devices_menu"
            | "input_menu"
            | "output_menu"
            | "camera_menu"
            | "view_devices_menu"
            | "view_input_menu"
            | "view_output_menu"
            | "people_menu"
            | "ptt_talking"
    );
    // The first is the system default and what the automatic choice uses; a "Krisp" one is virtual.
    let listed = |names: &[&str]| -> Vec<protocol::AudioDevice> {
        let device = |(ix, name): (usize, &&str)| protocol::AudioDevice {
            id: format!("shot-{name}"),
            name: (*name).to_owned(),
            is_virtual: name.starts_with("Krisp"),
            default: ix == 0,
            auto: ix == 0,
        };
        if menu { names.iter().enumerate().map(device).collect() } else { Vec::new() }
    };
    Some(Call {
        speaking,
        level: (menu || name == "muted_talking").then_some(62),
        output_level: menu.then_some(48),
        inputs: listed(&["MacBook Pro Microphone", "Studio headset", "Desk camera microphone", "Krisp Microphone (Krisp Audio)"]),
        outputs: listed(&["MacBook Pro Speakers", "Studio headset"]),
        cameras: if menu || name == "camera_preview" {
            vec![
                protocol::CameraSource { id: "cam-1".into(), name: "FaceTime HD Camera".into(), thumbnail: String::new() },
                protocol::CameraSource { id: "cam-2".into(), name: "Desk USB Camera".into(), thumbnail: String::new() },
            ]
        } else {
            Vec::new()
        },
        camera_id: "cam-1".to_owned(),
        input_id: "shot-MacBook Pro Microphone".to_owned(),
        output_id: "shot-MacBook Pro Speakers".to_owned(),
        device_notice: None,
        device_stuck: false,
        conversation,
        state,
        participants,
        muted: muted || name == "joined_deafened",
        deafened: name == "joined_deafened",
        server_muted: false,
        server_deafened: false,
        suppressed: false,
        joined,
        input: "MacBook Pro Microphone".to_owned(),
        output: "MacBook Pro Speakers".to_owned(),
        engine_linked: true,
        video: sharing.then(|| protocol::VideoStream { direction: protocol::Direction::Encode, content: protocol::Content::Share, source: String::new() }).into_iter().collect(),
        security: None,
        picture: None,
        pictures: Vec::new(),
        watch_refused: Vec::new(),
        self_view: None,
        share_view: sharing.then(screen_picture).flatten(),
        picture_source: None,
        video_allowed: true,
        ringing: Vec::new(),
        moved_from: matches!(name.as_str(), "moving" | "moved_notice").then(|| key("direct")),
        activity: None,
        stage_topic: String::new(),
        stage: false,
        request_to_speak: false,
        raised: Vec::new(),
        effect: None,
        move_notice: (name == "moved_notice").then(|| "Bea added Cy. The call moved to Campfire.".to_owned()),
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
    })
}

/// `--shot` of adding people to a call, the move, or the notice on the other side.
pub(super) fn adds_people() -> bool {
    matches!(named().as_deref(), Some("add_call" | "moving" | "moved_notice"))
}

/// A made-up picture of my own screen, as mediad paints it for my tile: the demo's schematic
/// shrunk to the self-view size and written as a JPEG.
fn screen_picture() -> Option<protocol::CallPicture> {
    let shrunk = image::open(photo("schematic.webp")).ok()?.resize(640, 360, image::imageops::FilterType::Triangle).to_rgb8();
    let path = std::env::temp_dir().join("tinyclient-shot-screen.jpg");
    shrunk.save_with_format(&path, image::ImageFormat::Jpeg).ok()?;
    Some(protocol::CallPicture { path: path.display().to_string(), width: shrunk.width(), height: shrunk.height(), generation: 1, user_id: String::new(), kind: protocol::PictureKind::Share })
}

fn mara() -> Subject {
    Subject { title: "Mara Okafor".to_owned(), kind: ConversationKind::Direct, avatar: None, space: None, occupied: 0 }
}

/// Who the made-up call is with, or the voice channel of the channel shots. `None` with a
/// conversation open: the call is in it, and its row says who.
pub(super) fn subject(snapshot: &Snapshot) -> Option<Subject> {
    match named()?.as_str() {
        "view_tiny_direct" => return Some(direct("Halvard Eide")),
        "view_tiny_group" | "view_tiny_share" | "view_tiny_pin" => return Some(Subject {
            title: "Design review".to_owned(), kind: ConversationKind::Group, ..lounge()
        }),
        _ => {}
    }
    if tiny() {
        return None;
    }
    if let Some(shot) = phone_shot() {
        return Some(shot.subject);
    }
    if channel(&named()?) {
        let space = Some("tinyclient-dev".to_owned());
        return Some(Subject { title: "Lounge".to_owned(), kind: ConversationKind::Voice, avatar: None, space, occupied: 0 });
    }
    snapshot.open.is_none().then(mara)
}

/// Whoever was left alone in `joined_alone`.
pub(super) fn left() -> Option<String> {
    (named()? == "joined_alone").then(|| "Mara Okafor".to_owned())
}

pub(super) fn menu() -> Option<Menu> {
    match named()?.as_str() {
        "devices_menu" | "view_devices_menu" => Some(Menu::Devices),
        "input_menu" | "view_input_menu" => Some(Menu::Input { from_hub: false }),
        "output_menu" | "view_output_menu" => Some(Menu::Output { from_hub: false }),
        "camera_menu" => Some(Menu::Camera { from_hub: false }),
        "camera_preview" => Some(Menu::CameraPreview),
        "people_menu" => Some(Menu::People),
        "security" | "security_bar" => Some(Menu::Security),
        _ => None,
    }
}

/// The other side hung up after twelve minutes and four seconds.
pub(super) fn ended() -> Option<Ended> {
    matches!(named()?.as_str(), "ended" | "phone_ended").then(|| Ended { conversation: key("shot"), subject: mara(), seconds: 724 })
}

/// The question the card asks before leaving Lounge.
pub(super) fn confirm() -> Option<Confirm> {
    match named()?.as_str() {
        "confirm" => Some(Confirm { conversation: key("mara"), title: "Mara Okafor".to_owned(), answer: false }),
        "confirm_answer" => Some(Confirm { conversation: key("crew"), title: "Iris Navarro".to_owned(), answer: true }),
        _ => None,
    }
}

/// A ring that arrives during the call: the conversation it is in, and who is calling.
pub(super) fn strip() -> Option<(Confirm, String)> {
    let ring = Confirm { conversation: key("crew"), title: "Weekend crew".to_owned(), answer: true };
    (named()? == "incoming_strip").then(|| (ring, "Iris Navarro".to_owned()))
}

/// The open conversation's call is running and I am not in it.
pub(super) fn running() -> Option<Occupants> {
    let there = |name: &str| Occupant {
        person: key(&name.to_lowercase()),
        name: name.to_owned(),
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
    (named()? == "join_call").then(|| Occupants { people: vec![there("Iris Navarro"), there("Jun Aoki")], total: 3, ..Occupants::default() })
}

// The phone's call screen (`phone`): `phone_` before a state names one of its faces. Faces and
// "camera" pictures are the chatd demo's portraits; a screen share is its schematic.
//
// `phone_voice` (1:1, voice), `phone_video` (1:1, both cameras), `phone_group` (four, two
// cameras), `phone_crowd` (seven, voice), `phone_share` (a screen share), `phone_incoming`,
// `phone_incoming_video`, `phone_outgoing`, `phone_connecting`, `phone_reconnecting`,
// `phone_pill` (minimised over the screen behind), `phone_people`, `phone_devices`,
// `phone_more`, `phone_security`, `phone_security_blocked`, `phone_denied` (the microphone refused),
// `phone_camera_denied`, `phone_failed`, `phone_ended`.

/// One face of the phone's call screen: the call, who or where it is, and what is open.
pub(super) struct PhoneShot {
    pub call: Option<Call>,
    pub subject: Subject,
    pub view: Shown,
}

fn photo(name: &str) -> std::path::PathBuf {
    std::path::PathBuf::from(format!("{}/../chatd/src/demo/photos/{name}", env!("CARGO_MANIFEST_DIR")))
}

fn phone_named() -> Option<String> {
    named().filter(|name| name.starts_with("phone_"))
}

fn seat(id: &str, name: &str) -> Participant {
    Participant { id: id.to_owned(), name: name.to_owned(), ..Participant::default() }
}

fn bare(conversation: Key, state: CallState, participants: Vec<Participant>, joined: i64) -> Call {
    Call {
        conversation,
        state,
        participants,
        muted: false,
        deafened: false,
        server_muted: false,
        server_deafened: false,
        suppressed: false,
        joined,
        input: "iPhone Microphone".to_owned(),
        output: "iPhone Speaker".to_owned(),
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
        activity: None,
        stage_topic: String::new(),
        stage: false,
        request_to_speak: false,
        raised: Vec::new(),
        effect: None,
        move_notice: None,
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

fn camera_on(call: &mut Call) {
    call.video.push(protocol::VideoStream { direction: protocol::Direction::Encode, content: protocol::Content::Camera, source: String::new() });
}

fn sealed(call: &mut Call) {
    let members: Vec<String> = call.participants.iter().map(|who| who.id.clone()).collect();
    call.security = Some(CallSecurity {
        mode: SecurityMode::EndToEnd,
        code: "382910475563019284716650938271".to_owned(),
        epoch: 4,
        members: members
            .iter()
            .enumerate()
            .map(|(ix, id)| SecureMember {
                user_id: id.clone(),
                key: format!("{:064x}", ix + 1),
                safety: "123456789013579246801122334455667788990012121".to_owned(),
                trust: if ix == 0 { Trust::Verified } else { Trust::Unverified },
            })
            .collect(),
        unsupported: Vec::new(),
        server_lacks: false,
        required: false,
        ..CallSecurity::default()
    });
}

fn tiny_key(id: &str) -> Key {
    Key { network: Network::Tiny, account: "shot".to_owned(), id: id.to_owned() }
}

fn lounge() -> Subject {
    Subject { title: "Lounge".to_owned(), kind: ConversationKind::Voice, avatar: None, space: Some("Premier".to_owned()), occupied: 0 }
}

fn direct(title: &str) -> Subject {
    Subject { title: title.to_owned(), kind: ConversationKind::Direct, avatar: None, space: None, occupied: 0 }
}

/// The four in Lounge: two cameras on, one of them speaking, one person muted.
fn group(joined: i64) -> Call {
    let halvard = Participant { camera: true, ..seat("halvard-eide", "Halvard Eide") };
    let ines = Participant { camera: true, speaking: true, ..seat("ines-marchetti", "Ines Marchetti") };
    let dev = Participant { muted: true, ..seat("dev-patel", "Dev Patel") };
    let mut call = bare(tiny_key("lounge"), CallState::Joined, vec![halvard, ines, dev], joined);
    sealed(&mut call);
    call
}

/// Desktop design-review fixtures use the same keyed image feeds as an actual call.
/// `view_tiny_direct` and `view_tiny_share` include the presenter's face alongside the screen.
/// `view_tiny_pin` pins that face. `view_tiny_group` is the gallery without a screen.
fn video_fixture(name: &str) -> Option<Call> {
    if !matches!(name, "view_tiny_direct" | "view_tiny_group" | "view_tiny_share" | "view_tiny_pin") {
        return None;
    }
    let mut call = group(now() - 724);
    if name == "view_tiny_direct" {
        call.participants.truncate(1);
    }
    for p in call.participants.iter().filter(|p| p.camera) {
        call.pictures.push(protocol::CallPicture {
            user_id: p.id.clone(), kind: protocol::PictureKind::Camera,
            path: photo(&format!("avatar-{}.jpg", p.id)).display().to_string(),
            width: 360, height: 360, generation: 1,
        });
    }
    if name != "view_tiny_group" {
        static SCREEN: std::sync::OnceLock<Option<protocol::CallPicture>> = std::sync::OnceLock::new();
        let presenter = &mut call.participants[0];
        presenter.sharing = true;
        if let Some(mut picture) = SCREEN.get_or_init(screen_picture).clone() {
            picture.user_id = presenter.id.clone();
            call.pictures.push(picture);
        }
    }
    Some(call)
}

impl crate::gui::state::Shell {
    pub(in crate::gui) fn prepare_video_shot(&mut self, cx: &mut gpui::Context<Self>) {
        let Some(name) = named() else { return };
        let Some(call) = video_fixture(&name).or_else(|| phone_shot()?.call) else { return };
        if let Some(presenter) = call.participants.iter().find(|p| p.sharing) {
            self.call_state.tiny_watched_share = Some(presenter.id.clone());
            self.call_state.focus = Some(if name == "view_tiny_pin" {
                super::stage::Focus::Person(presenter.id.clone())
            } else {
                super::stage::Focus::Stream(presenter.id.clone())
            });
        }
        self.feed_follow(Some(&call), cx);
        cx.notify();
    }
}

/// Lounge with Farah sharing her screen.
fn sharing(joined: i64) -> Call {
    let farah = Participant { sharing: true, speaking: true, ..seat("farah-siddiqui", "Farah Siddiqui") };
    let halvard = Participant { camera: true, ..seat("halvard-eide", "Halvard Eide") };
    let ines = seat("ines-marchetti", "Ines Marchetti");
    let dev = Participant { muted: true, deafened: true, ..seat("dev-patel", "Dev Patel") };
    let mut call = bare(tiny_key("lounge"), CallState::Joined, vec![farah, halvard, ines, dev], joined);
    sealed(&mut call);
    call
}

pub(super) fn phone_shot() -> Option<PhoneShot> {
    let name = phone_named()?;
    let up = now() - 724;
    let mara_key = || key("mara");
    let mara_seat = || seat("mara-okafor", "Mara Okafor");
    let screen = Shown::Screen;
    let shot = |call: Call, subject: Subject, view: Shown| Some(PhoneShot { call: Some(call), subject, view });
    match name.as_str() {
        "phone_voice" | "phone_devices" => {
            let mara = Participant { speaking: true, ..mara_seat() };
            let mut call = bare(mara_key(), CallState::Joined, vec![mara], up);
            let view = if name == "phone_devices" {
                call.level = Some(62);
                let device = |id: &str, name: &str, auto: bool| protocol::AudioDevice { id: id.into(), name: name.into(), default: auto, auto, is_virtual: false };
                call.inputs = vec![device("phone", "iPhone Microphone", true), device("airpods", "AirPods Pro", false)];
                call.input_id = "phone".into();
                Shown::Sheet(Sheet::Devices)
            } else {
                screen
            };
            shot(call, direct("Mara Okafor"), view)
        }
        "phone_video" => {
            let ana = Participant { camera: true, speaking: true, ..seat("ana-ruiz", "Ana Ruiz") };
            let mut call = bare(tiny_key("dm-ana"), CallState::Joined, vec![ana], now() - 318);
            camera_on(&mut call);
            sealed(&mut call);
            shot(call, direct("Ana Ruiz"), screen)
        }
        // The server turned the call's encryption off: blocked until the person leaves or carries on.
        "phone_security_blocked" => {
            let mut call = group(now() - 271);
            if let Some(security) = call.security.as_mut() {
                security.mode = SecurityMode::Blocked;
            }
            shot(call, lounge(), Shown::Sheet(Sheet::Security))
        }
        "phone_group" | "phone_pill" | "phone_more" | "phone_security" | "phone_camera_denied" => {
            let view = match name.as_str() {
                "phone_pill" => Shown::Bar,
                "phone_more" => Shown::Sheet(Sheet::More),
                "phone_security" => Shown::Sheet(Sheet::Security),
                "phone_camera_denied" => Shown::Sheet(Sheet::Camera),
                _ => screen,
            };
            shot(group(now() - 271), lounge(), view)
        }
        "phone_crowd" => {
            let people = [
                ("yusuf-demirci", "Yusuf Demirci", true, false, false),
                ("ines-marchetti", "Ines Marchetti", false, false, false),
                ("tomasz-brandt", "Tomasz Brandt", false, true, false),
                ("kofi-asante", "Kofi Asante", false, true, true),
                ("dita-novak", "Dita Novak", false, false, false),
                ("priya-raman", "Priya Raman", false, true, false),
            ];
            let seats = people
                .iter()
                .map(|(id, name, speaking, muted, deafened)| Participant { speaking: *speaking, muted: *muted, deafened: *deafened, ..seat(id, name) })
                .collect();
            let call = bare(key("campfire"), CallState::Joined, seats, now() - 1_953);
            let subject = Subject { title: "Campfire".to_owned(), kind: ConversationKind::Voice, avatar: None, space: Some("Moss & Lichen".to_owned()), occupied: 0 };
            shot(call, subject, screen)
        }
        "phone_share" | "phone_people" => {
            let view = if name == "phone_people" { Shown::People } else { screen };
            let mut call = sharing(now() - 1_204);
            static SCREEN: std::sync::OnceLock<Option<protocol::CallPicture>> = std::sync::OnceLock::new();
            if let Some(mut picture) = SCREEN.get_or_init(screen_picture).clone() {
                picture.user_id = call.participants[0].id.clone();
                call.pictures.push(picture);
            }
            if name == "phone_people" {
                camera_on(&mut call);
            }
            shot(call, lounge(), view)
        }
        "phone_incoming" => shot(bare(mara_key(), CallState::RingingIn { from: "Mara Okafor".to_owned() }, vec![mara_seat()], 0), direct("Mara Okafor"), screen),
        "phone_incoming_video" => {
            let state = CallState::RingingIn { from: "Ana Ruiz".to_owned() };
            shot(bare(tiny_key("dm-ana"), state, vec![seat("ana-ruiz", "Ana Ruiz")], 0), direct("Ana Ruiz"), screen)
        }
        "phone_outgoing" => shot(bare(mara_key(), CallState::RingingOut, vec![mara_seat()], now() - 12), direct("Mara Okafor"), screen),
        "phone_connecting" => shot(bare(tiny_key("lounge"), CallState::Connecting, Vec::new(), 0), lounge(), screen),
        "phone_reconnecting" => shot(bare(mara_key(), CallState::Reconnecting, vec![mara_seat()], now() - 8), direct("Mara Okafor"), screen),
        "phone_denied" => {
            let state = CallState::Failed { reason: CallFailure::Audio, detail: "Allow the microphone in the system settings, then call again.".to_owned() };
            shot(bare(mara_key(), state, Vec::new(), 0), direct("Mara Okafor"), screen)
        }
        "phone_failed" => {
            let state = CallState::Failed { reason: CallFailure::NoAnswer, detail: "Nobody picked up.".to_owned() };
            shot(bare(mara_key(), state, Vec::new(), 0), direct("Mara Okafor"), screen)
        }
        "phone_ended" => Some(PhoneShot { call: None, subject: mara(), view: screen }),
        _ => None,
    }
}

/// How the phone's call screen shows under `--shot`.
pub(super) fn phone_view() -> Option<Shown> {
    phone_shot().map(|shot| shot.view)
}

/// The demo's portrait of `id`.
pub(super) fn phone_face(id: &str) -> Option<std::path::PathBuf> {
    phone_named()?;
    let path = photo(&format!("avatar-{id}.jpg"));
    path.exists().then_some(path)
}

/// Me, in the phone's call shots.
pub(super) fn phone_me() -> Option<(String, Option<std::path::PathBuf>)> {
    phone_named()?;
    Some(("Robin Vale".to_owned(), Some(photo("avatar-robin-vale.jpg"))))
}

/// The picture of `id`'s camera (or of mine, `""`), or of their screen: whoever has it on in
/// the shot's call shows a picture.
pub(super) fn phone_frame(id: &str, share: bool) -> Option<std::path::PathBuf> {
    let call = phone_shot()?.call?;
    if id.is_empty() {
        let mine = call.video.iter().any(|stream| stream.direction == protocol::Direction::Encode && stream.content == protocol::Content::Camera);
        return (mine && !share).then(|| photo("avatar-robin-vale.jpg"));
    }
    let who = call.participants.iter().find(|who| who.id == id)?;
    if share {
        who.sharing.then(|| photo("schematic.webp"))
    } else {
        who.camera.then(|| photo(&format!("avatar-{id}.jpg")))
    }
}

/// The microphone (or, with `camera`, the camera) is refused in the shot.
pub(super) fn phone_denied(camera: bool) -> bool {
    match phone_named().as_deref() {
        Some("phone_camera_denied") => camera,
        Some("phone_denied") => !camera,
        _ => false,
    }
}
