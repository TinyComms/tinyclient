//! `--seed-demo=...,calls`: an in-process simulated call engine inside `chatd`, so every call
//! screen, dock, stage, video tile, screen share HUD, device menu, E2EE panel, health chart,
//! incoming ring, and pop-out can be exercised live by hand with zero network and no real voice
//! server.
//!
//! Only active when `Mode::calls` was requested via `--seed-demo=...,calls`; normal runs and
//! existing `--seed-demo` integration tests never enter this module.

use super::{photos, tiny};
use crate::hub::{now, Hub};
use protocol::{
    AudioDevice, Call, CallFailure, CallPath, CallPicture, CallSecurity, CallState, CallStats,
    CameraSource, Change, Content, ConversationKind, Direction, Key, MediaRequest, Network,
    Occupant, Participant, PictureKind, Request, Response, SecureMember, SecurityMode, Trust,
    VideoStats, VideoStream, WatchSource,
};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

static ENABLED: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Default)]
struct FrameSet {
    self_cam: Option<String>,
    self_share: Option<String>,
    remote_cams: Vec<String>,
    remote_shares: Vec<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HealthMode {
    Good,
    Poor,
}

struct SimState {
    frames: FrameSet,
    call: Option<Call>,
    ring: Option<Call>,
    /// Increments on each new call so background threads from older calls exit quietly.
    run: u64,
    /// Watched streams requested by the shell (`Watch` or `ShareWatch`).
    watched: Vec<WatchSource>,
    /// True while the device menu is open (`MediaRequest::Meter { on: true }`).
    metering: bool,
    /// Simulates speaking into a muted mic (for the muted-talking banner).
    muted_talking: bool,
    /// Health simulation mode (`Good` vs `Poor`).
    health: HealthMode,
    /// Monotonic frame generation counter so `feed.rs` picks up new frames.
    generation: u64,
    /// Tick counter for stats and speaker rotation.
    tick: u64,
    /// Selected device IDs so picks persist across calls.
    input_id: String,
    output_id: String,
    camera_id: String,
}

impl SimState {
    const fn new() -> Self {
        Self {
            frames: FrameSet {
                self_cam: None,
                self_share: None,
                remote_cams: Vec::new(),
                remote_shares: Vec::new(),
            },
            call: None,
            ring: None,
            run: 0,
            watched: Vec::new(),
            metering: false,
            muted_talking: false,
            health: HealthMode::Good,
            generation: 1,
            tick: 0,
            input_id: String::new(),
            output_id: String::new(),
            camera_id: String::new(),
        }
    }
}

static STATE: Mutex<SimState> = Mutex::new(SimState::new());

pub fn active() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

/// Prepares cached JPEG frames under `dir/demo-frames/` (since GPUI's `feed.rs` decodes JPEG)
/// and enables simulated calls for this process.
pub fn enable(dir: &Path) {
    let frames_dir = dir.join("demo-frames");
    let _ = std::fs::create_dir_all(&frames_dir);
    let make_jpg = |src_name: &str, dst_name: &str, max_w: u32, max_h: u32| -> Option<String> {
        let dst = frames_dir.join(dst_name);
        if dst.is_file() {
            return Some(dst.to_string_lossy().into_owned());
        }
        let src = photos::path(src_name)?;
        let img = image::open(&src).ok()?;
        let resized = img.resize_to_fill(max_w, max_h, image::imageops::FilterType::Triangle).to_rgb8();
        resized.save_with_format(&dst, image::ImageFormat::Jpeg).ok()?;
        Some(dst.to_string_lossy().into_owned())
    };
    let frames = FrameSet {
        self_cam: make_jpg("avatar-robin-vale.jpg", "self-cam.jpg", 640, 360),
        self_share: make_jpg("schematic.webp", "self-share.jpg", 1280, 720),
        remote_cams: [
            ("weir-dawn.webp", "cam-0.jpg"),
            ("preview-creek.webp", "cam-1.jpg"),
            ("moss-frost.webp", "cam-2.jpg"),
        ]
        .into_iter()
        .filter_map(|(s, d)| make_jpg(s, d, 960, 540))
        .collect(),
        remote_shares: [
            ("schematic.webp", "share-0.jpg"),
            ("camera-1.webp", "share-1.jpg"),
            ("camera-2.webp", "share-2.jpg"),
        ]
        .into_iter()
        .filter_map(|(s, d)| make_jpg(s, d, 1280, 720))
        .collect(),
    };
    let mut state = STATE.lock().unwrap_or_else(|p| p.into_inner());
    state.frames = frames;
    state.call = None;
    state.ring = None;
    state.watched.clear();
    state.metering = false;
    state.muted_talking = false;
    state.health = HealthMode::Good;
    state.input_id = "demo-mic-studio".to_owned();
    state.output_id = "demo-spk-monitors".to_owned();
    state.camera_id = "demo-cam-hd".to_owned();
    ENABLED.store(true, Ordering::Relaxed);
}

/// Snapshot of `(call, media_running, waiting_ring)` for `Response::Status` when active.
pub fn status() -> Option<(Option<Call>, bool, Option<Call>)> {
    if !active() {
        return None;
    }
    let state = STATE.lock().unwrap_or_else(|p| p.into_inner());
    let running = state.call.is_some();
    Some((state.call.clone(), running, state.ring.clone()))
}

fn demo_inputs() -> Vec<AudioDevice> {
    vec![
        AudioDevice {
            id: "demo-mic-studio".into(),
            name: "Studio Microphone (Demo)".into(),
            is_virtual: false,
            default: true,
            auto: true,
        },
        AudioDevice {
            id: "demo-mic-headset".into(),
            name: "Headset Microphone".into(),
            is_virtual: false,
            default: false,
            auto: false,
        },
        AudioDevice {
            id: "demo-mic-krisp".into(),
            name: "Krisp Virtual Mic".into(),
            is_virtual: true,
            default: false,
            auto: false,
        },
    ]
}

fn demo_outputs() -> Vec<AudioDevice> {
    vec![
        AudioDevice {
            id: "demo-spk-monitors".into(),
            name: "Studio Monitors (Demo)".into(),
            is_virtual: false,
            default: true,
            auto: true,
        },
        AudioDevice {
            id: "demo-spk-headphones".into(),
            name: "Open-Back Headphones".into(),
            is_virtual: false,
            default: false,
            auto: false,
        },
    ]
}

fn demo_cameras(frames: &FrameSet) -> Vec<CameraSource> {
    let thumb = frames.self_cam.clone().unwrap_or_default();
    vec![
        CameraSource {
            id: "demo-cam-hd".into(),
            name: "FaceTime HD Camera (Demo)".into(),
            thumbnail: thumb.clone(),
        },
        CameraSource {
            id: "demo-cam-desk".into(),
            name: "Desk USB Camera (Demo)".into(),
            thumbnail: thumb,
        },
    ]
}

fn device_name<'a>(devices: &'a [AudioDevice], id: &str) -> String {
    devices
        .iter()
        .find(|d| d.id == id)
        .or_else(|| devices.first())
        .map(|d| d.name.clone())
        .unwrap_or_default()
}

fn digits(seed: u64, count: usize) -> String {
    let mut x = seed;
    (0..count)
        .map(|_| {
            x = x
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            char::from(b'0' + (x >> 59) as u8 % 10)
        })
        .collect()
}

fn build_security(members: &[Participant], mode: SecurityMode, changed_first: bool) -> CallSecurity {
    let e2ee = mode == SecurityMode::EndToEnd;
    let secure_members = if e2ee {
        members
            .iter()
            .enumerate()
            .map(|(ix, p)| SecureMember {
                user_id: p.id.clone(),
                key: format!("{:064x}", ix + 1),
                safety: digits(ix as u64 + 17, 45),
                trust: match (ix, changed_first) {
                    (0, true) => Trust::Changed,
                    (0, false) => Trust::Verified,
                    _ => Trust::Unverified,
                },
            })
            .collect()
    } else {
        Vec::new()
    };
    CallSecurity {
        mode,
        code: if e2ee { digits(42, 30) } else { String::new() },
        epoch: if e2ee { 4 } else { 0 },
        members: secure_members,
        unsupported: Vec::new(),
        server_lacks: mode == SecurityMode::Transport,
        required: false,
        ..CallSecurity::default()
    }
}

fn bare_call(state: &SimState, conversation: Key, call_state: CallState, participants: Vec<Participant>) -> Call {
    let inputs = demo_inputs();
    let outputs = demo_outputs();
    let cameras = demo_cameras(&state.frames);
    let input_id = if state.input_id.is_empty() {
        "demo-mic-studio".to_owned()
    } else {
        state.input_id.clone()
    };
    let output_id = if state.output_id.is_empty() {
        "demo-spk-monitors".to_owned()
    } else {
        state.output_id.clone()
    };
    let camera_id = if state.camera_id.is_empty() {
        "demo-cam-hd".to_owned()
    } else {
        state.camera_id.clone()
    };
    let security = (conversation.network == Network::Tiny).then(|| {
        build_security(&participants, SecurityMode::EndToEnd, false)
    });
    Call {
        conversation,
        state: call_state,
        participants,
        muted: false,
        deafened: false,
        server_muted: false,
        server_deafened: false,
        suppressed: false,
        joined: 0,
        input: device_name(&inputs, &input_id),
        output: device_name(&outputs, &output_id),
        input_id,
        output_id,
        device_notice: None,
        device_stuck: false,
        engine_linked: true,
        video: Vec::new(),
        speaking: false,
        level: None,
        output_level: None,
        inputs,
        outputs,
        cameras,
        camera_id,
        security,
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

fn emit(hub: &Hub, call: Option<Call>, ring: Option<Call>) {
    hub.changed(Change::Call { call, ring });
    hub.changed(Change::Status);
}

fn set_encode_stream(call: &mut Call, content: Content, on: bool) {
    call.video
        .retain(|s| !(s.direction == Direction::Encode && s.content == content));
    if on {
        call.video.push(VideoStream {
            direction: Direction::Encode,
            content,
            source: String::new(),
        });
    }
}

fn has_encode(call: &Call, content: Content) -> bool {
    call.video
        .iter()
        .any(|s| s.direction == Direction::Encode && s.content == content)
}

/// Refreshes `call.pictures` and `call.picture` from `state.watched` (or auto-watched streams).
fn refresh_pictures(state: &mut SimState) {
    let Some(call) = state.call.as_mut() else {
        return;
    };
    if call.state != CallState::Joined {
        call.picture = None;
        call.pictures.clear();
        call.picture_source = None;
        return;
    }
    let mut sources: Vec<WatchSource> = state.watched.clone();
    // If nothing explicitly watched yet, automatically populate frames for any participant with
    // camera or sharing on so video tiles render right away without needing an extra click.
    if sources.is_empty() {
        for p in &call.participants {
            if p.sharing {
                sources.push(WatchSource {
                    user_id: p.id.clone(),
                    kind: PictureKind::Share,
                    size: Default::default(),
                });
            }
            if p.camera {
                sources.push(WatchSource {
                    user_id: p.id.clone(),
                    kind: PictureKind::Camera,
                    size: Default::default(),
                });
            }
        }
    }
    let mut pics = Vec::new();
    for (ix, src) in sources.iter().enumerate() {
        let pool = match src.kind {
            PictureKind::Share => &state.frames.remote_shares,
            PictureKind::Camera => &state.frames.remote_cams,
        };
        let Some(path) = pool.get(((state.tick as usize) + ix) % pool.len().max(1)) else {
            continue;
        };
        state.generation += 1;
        let (width, height) = match src.kind {
            PictureKind::Share => (1280, 720),
            PictureKind::Camera => (960, 540),
        };
        pics.push(CallPicture {
            path: path.clone(),
            width,
            height,
            generation: state.generation,
            user_id: src.user_id.clone(),
            kind: src.kind,
        });
    }
    // Keep decode VideoStreams aligned with watched pictures.
    call.video.retain(|s| s.direction == Direction::Encode);
    for pic in &pics {
        call.video.push(VideoStream {
            direction: Direction::Decode,
            content: match pic.kind {
                PictureKind::Share => Content::Share,
                PictureKind::Camera => Content::Camera,
            },
            source: pic.user_id.clone(),
        });
    }
    call.picture = pics.first().cloned();
    call.picture_source = pics.first().map(|p| (p.user_id.clone(), p.kind));
    call.pictures = pics;
}

/// Synchronizes our own seat into either Tiny room seats or Discord voice channel occupants.
fn sync_presence_into_channel(hub: &Hub, call: &Call, joining: bool) {
    if call.conversation.network == Network::Tiny {
        let is_room = tiny::room_seats(&call.conversation.id).is_some();
        if is_room {
            if joining {
                tiny::place_me_in_room(
                    hub,
                    Some(&call.conversation.id),
                    call.muted,
                    call.deafened,
                    has_encode(call, Content::Camera),
                    has_encode(call, Content::Share),
                );
            } else {
                tiny::place_me_in_room(hub, None, false, false, false, false);
            }
        }
        return;
    }
    if call.conversation.network == Network::Discord {
        if let Some(mut occupants) = hub.occupants(&call.conversation) {
            let me_key = Key::new(&call.conversation.account(), super::discord::ME);
            let before = occupants.people.len() as u32;
            occupants.people.retain(|o| o.person != me_key);
            let removed = before.saturating_sub(occupants.people.len() as u32);
            occupants.total = occupants.total.saturating_sub(removed);
            if joining {
                occupants.people.push(Occupant {
                    person: me_key,
                    name: "Robin Vale".into(),
                    avatar: None,
                    muted: call.muted,
                    deafened: call.deafened,
                    server_muted: false,
                    server_deafened: false,
                    suppressed: false,
                    streaming: has_encode(call, Content::Share),
                    camera: has_encode(call, Content::Camera),
                    speaking: call.speaking,
                    hand_raised: call.hand_raised,
                    is_channel: false,
                });
                occupants.total += 1;
            }
            hub.set_occupants(call.conversation.clone(), occupants);
        }
    }
}

fn start_clock(hub: Arc<Hub>, run: u64, rings: bool, start_video: bool) {
    let _ = std::thread::Builder::new()
        .name("demo-sim-call".into())
        .spawn(move || {
            let wait = if rings {
                Duration::from_millis(1_400)
            } else {
                Duration::from_millis(320)
            };
            std::thread::sleep(wait);
            {
                let mut state = STATE.lock().unwrap_or_else(|p| p.into_inner());
                if state.run != run {
                    return;
                }
                let Some(call) = state.call.as_mut() else {
                    return;
                };
                if matches!(call.state, CallState::Connecting | CallState::RingingOut) {
                    call.state = CallState::Joined;
                    call.joined = now();
                    if start_video {
                        if let Some(first) = call.participants.first_mut() {
                            first.camera = true;
                        }
                    }
                }
                refresh_pictures(&mut state);
                let (c, r) = (state.call.clone(), state.ring.clone());
                drop(state);
                if let Some(ref call) = c {
                    sync_presence_into_channel(&hub, call, true);
                }
                emit(&hub, c, r);
            }
            loop {
                std::thread::sleep(Duration::from_millis(1_500));
                let mut state = STATE.lock().unwrap_or_else(|p| p.into_inner());
                if state.run != run {
                    return;
                }
                if state.call.is_none() {
                    return;
                }
                state.tick += 1;
                let tick = state.tick;
                let metering = state.metering;
                let muted_talking = state.muted_talking;
                let mut tiny_speaking_sync: Option<(String, Option<String>)> = None;
                {
                    let Some(call) = state.call.as_mut() else {
                        return;
                    };
                    if call.state == CallState::Joined {
                        let count = call.participants.len();
                        let mut active_speaker: Option<String> = None;
                        if count > 0 {
                            let idx = (tick as usize) % (count + 1);
                            for (ix, p) in call.participants.iter_mut().enumerate() {
                                p.speaking = ix == idx && !p.muted && !p.server_muted && !p.suppressed;
                                if p.speaking {
                                    active_speaker = Some(p.id.clone());
                                }
                            }
                        }
                        if call.conversation.network == Network::Tiny
                            && tiny::room_seats(&call.conversation.id).is_some()
                        {
                            tiny_speaking_sync = Some((call.conversation.id.clone(), active_speaker));
                        }
                        if metering || muted_talking {
                            let wave = ((tick * 37) % 55) as u8 + 25;
                            call.level = Some(if call.muted && !muted_talking { 0 } else { wave });
                            call.output_level = Some(if call.deafened { 0 } else { ((tick * 29) % 48) as u8 + 18 });
                        } else {
                            call.level = None;
                            call.output_level = None;
                        }
                    }
                }
                refresh_pictures(&mut state);
                let (c, r) = (state.call.clone(), state.ring.clone());
                drop(state);
                if let Some((room_id, speaker)) = tiny_speaking_sync {
                    tiny::update_room_seats(&hub, &room_id, |seats| {
                        for s in seats.iter_mut() {
                            if s.user_id != tiny::ME {
                                s.speaking = speaker.as_deref() == Some(s.user_id.as_str());
                            }
                        }
                    });
                }
                emit(&hub, c, r);
            }
        });
}

fn participants_for(hub: &Hub, conversation: &Key) -> (Vec<Participant>, bool) {
    // 1. Tiny server voice room: read seats from demo::tiny.
    if conversation.network == Network::Tiny {
        if let Some((_, seats, _)) = tiny::room_seats(&conversation.id) {
            let people = seats
                .into_iter()
                .filter(|s| s.user_id != tiny::ME)
                .map(|s| Participant {
                    id: s.user_id.clone(),
                    name: tiny::member_name(&s.user_id),
                    muted: s.muted,
                    deafened: s.deafened,
                    server_muted: s.server_muted,
                    server_deafened: s.server_deafened,
                    suppressed: s.suppressed,
                    speaking: s.speaking,
                    camera: s.camera,
                    sharing: s.sharing,
                    ..Participant::default()
                })
                .collect();
            return (people, false);
        }
    }
    // 2. Voice channel or live group with occupants in hub.
    if let Some(occupants) = hub.occupants(conversation) {
        if !occupants.people.is_empty() {
            let me_id = if conversation.network == Network::Tiny {
                tiny::ME
            } else {
                super::discord::ME
            };
            let people = occupants
                .people
                .into_iter()
                .filter(|o| o.person.id != me_id)
                .map(|o| Participant {
                    id: o.person.id,
                    name: o.name,
                    muted: o.muted,
                    deafened: o.deafened,
                    server_muted: o.server_muted,
                    server_deafened: o.server_deafened,
                    suppressed: o.suppressed,
                    speaking: o.speaking,
                    camera: o.camera,
                    sharing: o.streaming,
                    ..Participant::default()
                })
                .collect();
            return (people, false);
        }
    }
    // 3. Stored direct or group conversation.
    if let Ok(Some(row)) = hub.store().conversation(conversation) {
        if row.kind == ConversationKind::Voice {
            return (Vec::new(), false);
        }
        if let Some(peer) = row.peer {
            return (
                vec![Participant {
                    id: peer,
                    name: row.title,
                    ..Participant::default()
                }],
                true,
            );
        }
        // Group DM without live occupants: add two believable peers.
        return (
            vec![
                Participant {
                    id: "peer-1".into(),
                    name: "Ines Marchetti".into(),
                    ..Participant::default()
                },
                Participant {
                    id: "peer-2".into(),
                    name: "Tomasz Brandt".into(),
                    muted: true,
                    ..Participant::default()
                },
            ],
            true,
        );
    }
    (Vec::new(), false)
}

fn start_call(hub: &Arc<Hub>, conversation: Key, with_video: bool) {
    let previous = {
        let state = STATE.lock().unwrap_or_else(|p| p.into_inner());
        state.call.clone()
    };
    if let Some(prev) = previous {
        sync_presence_into_channel(hub, &prev, false);
    }

    let (participants, rings) = participants_for(hub, &conversation);
    let initial_state = if rings {
        CallState::RingingOut
    } else {
        CallState::Connecting
    };
    let run;
    let (call_snap, ring_snap);
    {
        let mut state = STATE.lock().unwrap_or_else(|p| p.into_inner());
        state.run += 1;
        run = state.run;
        state.watched.clear();
        state.health = HealthMode::Good;
        state.muted_talking = false;
        let mut call = bare_call(&state, conversation, initial_state, participants);
        if with_video {
            set_encode_stream(&mut call, Content::Camera, true);
            if let Some(path) = state.frames.self_cam.clone() {
                state.generation += 1;
                call.self_view = Some(CallPicture {
                    path,
                    width: 640,
                    height: 360,
                    generation: state.generation,
                    user_id: String::new(),
                    kind: PictureKind::Camera,
                });
            }
        }
        state.call = Some(call);
        call_snap = state.call.clone();
        ring_snap = state.ring.clone();
    }
    if let Some(ref call) = call_snap {
        sync_presence_into_channel(hub, call, true);
    }
    emit(hub, call_snap, ring_snap);
    start_clock(Arc::clone(hub), run, rings, with_video);
}

fn end_call(hub: &Hub) {
    let (prev, call_snap, ring_snap) = {
        let mut state = STATE.lock().unwrap_or_else(|p| p.into_inner());
        state.run += 1;
        state.watched.clear();
        state.muted_talking = false;
        let prev = state.call.take();
        // If there was a waiting ring, leave it alone or clear? Matches real server: only ends active call.
        (prev, state.call.clone(), state.ring.clone())
    };
    if let Some(prev) = prev {
        sync_presence_into_channel(hub, &prev, false);
    }
    emit(hub, call_snap, ring_snap);
}

fn current_stats(state: &SimState) -> CallStats {
    let poor = state.health == HealthMode::Poor;
    let jitter_wobble = (state.tick % 5) as u32;
    let has_video = state.call.as_ref().is_some_and(|c| {
        c.picture.is_some()
            || !c.pictures.is_empty()
            || c.self_view.is_some()
            || c.share_view.is_some()
    });
    CallStats {
        link_measured: true,
        rtt_ms: if poor { 178 + jitter_wobble * 6 } else { 32 + jitter_wobble * 2 },
        jitter_ms: if poor { 38 + jitter_wobble * 2 } else { 3 + (jitter_wobble % 3) },
        loss_permille: if poor { 58 } else { 1 },
        send_kbps: 64 + jitter_wobble,
        receive_kbps: 168 + jitter_wobble * 4,
        path: if poor { CallPath::Tcp } else { CallPath::Udp },
        codec: "opus".to_owned(),
        playout_underruns: if poor { (state.tick as u32) * 2 } else { 0 },
        concealed_frames: if poor { (state.tick as u32) * 4 } else { 0 },
        fec_recovered: if poor { (state.tick as u32) * 2 } else { 0 },
        video: has_video.then(|| VideoStats {
            send_kbps: if poor { 280 } else { 920 },
            receive_kbps: if poor { 620 } else { 2_150 + jitter_wobble * 30 },
            send_fps: if poor { 15 } else { 30 },
            receive_fps: if poor { 24 } else { 60 },
            rendered_fps: if poor { 22 } else { 58 },
            receive_expected: true,
            watching_ms: state.tick.saturating_mul(1_500).min(u32::MAX as u64) as u32,
            width: 1280,
            height: 720,
            frame_age_ms: Some(if poor { 140 } else { 16 }),
            ..VideoStats::default()
        }),
        ..CallStats::default()
    }
}

/// Triggers an incoming call ring (or a waiting incoming ring if a call is already active),
/// for the `/ring` demo slash command.
pub fn trigger_incoming(hub: &Hub, conversation: Key, from: &str) {
    let (call_snap, ring_snap) = {
        let mut state = STATE.lock().unwrap_or_else(|p| p.into_inner());
        let incoming = bare_call(
            &state,
            conversation,
            CallState::RingingIn {
                from: from.to_owned(),
            },
            vec![Participant {
                id: "caller".into(),
                name: from.to_owned(),
                ..Participant::default()
            }],
        );
        if state.call.is_some() {
            state.ring = Some(incoming);
        } else {
            state.call = Some(incoming);
        }
        (state.call.clone(), state.ring.clone())
    };
    emit(hub, call_snap, ring_snap);
}

/// Switches the active simulated call into a named UI edge-case state, for `/call-state <state>`.
pub fn set_debug_state(hub: &Hub, kind: &str) -> Result<String, String> {
    let (call_snap, ring_snap, note) = {
        let mut state = STATE.lock().unwrap_or_else(|p| p.into_inner());
        let SimState { call, ring, health, muted_talking, .. } = &mut *state;
        let Some(call) = call.as_mut() else {
            return Err("No active call. Join a voice room or start a call first.".to_owned());
        };
        let note = match kind.trim().to_ascii_lowercase().as_str() {
            "good" | "normal" => {
                *health = HealthMode::Good;
                *muted_talking = false;
                call.state = CallState::Joined;
                if call.conversation.network == Network::Tiny {
                    call.security = Some(build_security(&call.participants, SecurityMode::EndToEnd, false));
                }
                "Call set to healthy / normal state."
            }
            "poor" | "bad" => {
                *health = HealthMode::Poor;
                call.state = CallState::Joined;
                "Call set to poor network quality (high RTT, packet loss, TCP fallback)."
            }
            "reconnecting" | "reconnect" => {
                call.state = CallState::Reconnecting;
                "Call set to Reconnecting state."
            }
            "e2ee-changed" | "changed" => {
                call.security = Some(build_security(&call.participants, SecurityMode::EndToEnd, true));
                "Call E2EE set to safety number changed warning."
            }
            "e2ee-pending" | "pending" => {
                call.security = Some(build_security(&call.participants, SecurityMode::Pending, false));
                "Call E2EE set to Pending state."
            }
            "e2ee-transport" | "transport" => {
                call.security = Some(build_security(&call.participants, SecurityMode::Transport, false));
                "Call E2EE set to Transport-only state."
            }
            "muted-talking" | "muted" => {
                call.muted = true;
                call.speaking = false;
                call.level = Some(64);
                *muted_talking = true;
                "Muted microphone with live speech level (triggers muted-talking notice)."
            }
            "failed" | "lost" => {
                call.state = CallState::Failed {
                    reason: CallFailure::Lost,
                    detail: "The connection dropped and didn't come back. You've left the call.".to_owned(),
                };
                "Call set to Failed (connection lost) state."
            }
            other => {
                return Err(format!(
                    "Unknown state `{other}`. Try: good, poor, reconnecting, e2ee-changed, e2ee-pending, e2ee-transport, muted-talking, failed."
                ));
            }
        };
        (Some(call.clone()), ring.clone(), note.to_owned())
    };
    emit(hub, call_snap, ring_snap);
    Ok(note)
}

/// Intercepts call and media requests when `--seed-demo=...,calls` is active.
/// Returns `None` for non-call requests (or when simulated calls are disabled).
pub fn answer(
    hub: &Arc<Hub>,
    request: &Request,
    status_fn: impl FnOnce() -> Response,
) -> Option<Response> {
    if !active() {
        return None;
    }
    match request {
        Request::TinyCallJoin { account, room_id } if *account == tiny::account() => {
            start_call(hub, Key::new(account, room_id), false);
            Some(Response::Ok)
        }
        Request::TinyCallLeave { account } if *account == tiny::account() => {
            end_call(hub);
            Some(Response::Ok)
        }
        Request::TinyCallQuality { account, .. } if *account == tiny::account() => Some(Response::Ok),
        Request::CallStart { conversation } => {
            if let Ok(Some(row)) = hub.store().conversation(conversation) {
                if row.call == protocol::CallSupport::Handoff {
                    return None;
                }
            }
            start_call(hub, conversation.clone(), false);
            Some(status_fn())
        }
        Request::CallStartVideo { conversation } => {
            start_call(hub, conversation.clone(), true);
            Some(status_fn())
        }
        Request::CallAccept => {
            let accepted = {
                let mut state = STATE.lock().unwrap_or_else(|p| p.into_inner());
                let target = if let Some(waiting) = state.ring.take() {
                    Some(waiting)
                } else if state
                    .call
                    .as_ref()
                    .is_some_and(|c| matches!(c.state, CallState::RingingIn { .. }))
                {
                    state.call.take()
                } else {
                    None
                };
                if let Some(mut call) = target {
                    state.run += 1;
                    let run = state.run;
                    call.state = CallState::Joined;
                    call.joined = now();
                    state.call = Some(call);
                    refresh_pictures(&mut state);
                    Some((run, state.call.clone(), state.ring.clone()))
                } else {
                    None
                }
            };
            if let Some((run, call_snap, ring_snap)) = accepted {
                if let Some(ref c) = call_snap {
                    sync_presence_into_channel(hub, c, true);
                }
                emit(hub, call_snap, ring_snap);
                start_clock(Arc::clone(hub), run, false, false);
            }
            Some(status_fn())
        }
        Request::CallDecline => {
            let declined_waiting = {
                let mut state = STATE.lock().unwrap_or_else(|p| p.into_inner());
                if state.ring.take().is_some() {
                    Some((state.call.clone(), None))
                } else {
                    None
                }
            };
            if let Some((call_snap, ring_snap)) = declined_waiting {
                emit(hub, call_snap, ring_snap);
            } else {
                end_call(hub);
            }
            Some(status_fn())
        }
        Request::CallEnd => {
            end_call(hub);
            Some(status_fn())
        }
        Request::CallSet { muted, deafened } => {
            let (call_snap, ring_snap) = {
                let mut state = STATE.lock().unwrap_or_else(|p| p.into_inner());
                if let Some(call) = state.call.as_mut() {
                    call.deafened = *deafened;
                    call.muted = *muted || *deafened;
                    if call.muted {
                        call.speaking = false;
                    } else {
                        state.muted_talking = false;
                    }
                }
                (state.call.clone(), state.ring.clone())
            };
            if let Some(ref c) = call_snap {
                sync_presence_into_channel(hub, c, true);
            }
            emit(hub, call_snap, ring_snap);
            Some(status_fn())
        }
        Request::CallTalk { held, .. } => {
            let (call_snap, ring_snap) = {
                let mut state = STATE.lock().unwrap_or_else(|p| p.into_inner());
                if let Some(call) = state.call.as_mut() {
                    call.speaking = *held && !call.muted && !call.deafened;
                }
                (state.call.clone(), state.ring.clone())
            };
            if let Some(ref c) = call_snap {
                sync_presence_into_channel(hub, c, true);
            }
            emit(hub, call_snap, ring_snap);
            Some(Response::Ok)
        }
        Request::CallRaiseHand { raised } => {
            let (call_snap, ring_snap) = {
                let mut state = STATE.lock().unwrap_or_else(|p| p.into_inner());
                if let Some(call) = state.call.as_mut() {
                    call.hand_raised = *raised;
                }
                (state.call.clone(), state.ring.clone())
            };
            emit(hub, call_snap, ring_snap);
            Some(Response::Ok)
        }
        Request::CallReact { emoji } => {
            let (call_snap, ring_snap) = {
                let mut state = STATE.lock().unwrap_or_else(|p| p.into_inner());
                if let Some(call) = state.call.as_mut() {
                    call.reaction = Some(emoji.clone());
                }
                (state.call.clone(), state.ring.clone())
            };
            emit(hub, call_snap, ring_snap);
            Some(Response::Ok)
        }
        Request::CallCarryOnUnencrypted => {
            let (call_snap, ring_snap) = {
                let mut state = STATE.lock().unwrap_or_else(|p| p.into_inner());
                if let Some(call) = state.call.as_mut() {
                    call.security = Some(build_security(&call.participants, SecurityMode::Transport, false));
                }
                (state.call.clone(), state.ring.clone())
            };
            emit(hub, call_snap, ring_snap);
            Some(Response::Ok)
        }
        Request::CallStats => {
            let state = STATE.lock().unwrap_or_else(|p| p.into_inner());
            Some(Response::CallStats {
                stats: current_stats(&state),
            })
        }
        Request::CallWarm | Request::CallGain { .. } => Some(Response::Ok),
        Request::Media(media_req) => {
            let (call_snap, ring_snap, sync) = {
                let mut state = STATE.lock().unwrap_or_else(|p| p.into_inner());
                let mut sync = false;
                match media_req {
                    MediaRequest::Audio { muted, deafened } => {
                        if let Some(call) = state.call.as_mut() {
                            call.deafened = *deafened;
                            call.muted = *muted || *deafened;
                            if call.muted {
                                call.speaking = false;
                            } else {
                                state.muted_talking = false;
                            }
                            sync = true;
                        }
                    }
                    MediaRequest::Camera { on } => {
                        let path = state.frames.self_cam.clone();
                        state.generation += 1;
                        let gen = state.generation;
                        if let Some(call) = state.call.as_mut() {
                            set_encode_stream(call, Content::Camera, *on);
                            call.self_view = if *on {
                                path.map(|p| CallPicture {
                                    path: p,
                                    width: 640,
                                    height: 360,
                                    generation: gen,
                                    user_id: String::new(),
                                    kind: PictureKind::Camera,
                                })
                            } else {
                                None
                            };
                            sync = true;
                        }
                    }
                    MediaRequest::CameraPreview { on } => {
                        let path = state.frames.self_cam.clone();
                        state.generation += 1;
                        let gen = state.generation;
                        if let Some(call) = state.call.as_mut() {
                            if *on {
                                call.self_view = path.map(|p| CallPicture {
                                    path: p,
                                    width: 640,
                                    height: 360,
                                    generation: gen,
                                    user_id: String::new(),
                                    kind: PictureKind::Camera,
                                });
                            } else if !has_encode(call, Content::Camera) {
                                call.self_view = None;
                            }
                        }
                    }
                    MediaRequest::ShareSend { on, .. } => {
                        let path = state.frames.self_share.clone();
                        state.generation += 1;
                        let gen = state.generation;
                        if let Some(call) = state.call.as_mut() {
                            set_encode_stream(call, Content::Share, *on);
                            call.share_view = if *on {
                                path.map(|p| CallPicture {
                                    path: p,
                                    width: 1280,
                                    height: 720,
                                    generation: gen,
                                    user_id: String::new(),
                                    kind: PictureKind::Share,
                                })
                            } else {
                                None
                            };
                            sync = true;
                        }
                    }
                    MediaRequest::Watch { sources } => {
                        state.watched = sources.clone();
                        refresh_pictures(&mut state);
                    }
                    MediaRequest::ShareWatch { source } => {
                        state.watched = match source {
                            Some(uid) => vec![WatchSource {
                                user_id: uid.clone(),
                                kind: PictureKind::Share,
                                size: Default::default(),
                            }],
                            None => Vec::new(),
                        };
                        refresh_pictures(&mut state);
                    }
                    MediaRequest::Meter { on } => {
                        state.metering = *on;
                        let keep_level = state.muted_talking;
                        if let Some(call) = state.call.as_mut() {
                            if *on {
                                call.level = Some(if call.muted { 0 } else { 42 });
                                call.output_level = Some(if call.deafened { 0 } else { 36 });
                            } else if !keep_level {
                                call.level = None;
                                call.output_level = None;
                            }
                        }
                    }
                    MediaRequest::Devices { input, output, camera } => {
                        if let Some(id) = input {
                            state.input_id = id.clone();
                        }
                        if let Some(id) = output {
                            state.output_id = id.clone();
                        }
                        if let Some(id) = camera {
                            state.camera_id = id.clone();
                        }
                        let inputs = demo_inputs();
                        let outputs = demo_outputs();
                        let in_id = state.input_id.clone();
                        let out_id = state.output_id.clone();
                        let cam_id = state.camera_id.clone();
                        if let Some(call) = state.call.as_mut() {
                            call.input_id = in_id.clone();
                            call.output_id = out_id.clone();
                            call.camera_id = cam_id;
                            call.input = device_name(&inputs, &in_id);
                            call.output = device_name(&outputs, &out_id);
                        }
                    }
                    MediaRequest::Talk { held, .. } => {
                        if let Some(call) = state.call.as_mut() {
                            call.speaking = *held && !call.muted && !call.deafened;
                            sync = true;
                        }
                    }
                    MediaRequest::TinyTransport => {
                        if let Some(call) = state.call.as_mut() {
                            call.security = Some(build_security(
                                &call.participants,
                                SecurityMode::Transport,
                                false,
                            ));
                        }
                    }
                    _ => {}
                }
                (state.call.clone(), state.ring.clone(), sync)
            };
            if sync {
                if let Some(ref c) = call_snap {
                    sync_presence_into_channel(hub, c, true);
                }
            }
            emit(hub, call_snap, ring_snap);
            Some(status_fn())
        }
        _ => None,
    }
}
