//! The demo's Tiny server, "Night Shift": a small voice community with an icon, a welcome,
//! roles in colour, three categories of voice channels, and people seated in two calls with
//! every state a seat can be in (speaking, muted, deafened, server-muted, suppressed, holding
//! priority). We are Robin Vale, an admin: everything a moderator can do shows, and the owner
//! is above us, so what the hierarchy hides shows too.
//!
//! Server Settings has something on every page: roles with permissions, channel overrides,
//! open invites (the setup's owner invite among them), bans, and a few weeks of audit with the
//! setup's rows at the start.
//!
//! A real Tiny server is read over HTTP (`adapters::tiny`); there is none behind the demo, so
//! the server answers the Tiny requests for this account from here ([`answer`]). Each change
//! is applied to the page kept here and told to the shell as `Change::Tiny`, so the window can
//! be driven by hand.

use super::{Fallible, Seeder, Who};
use crate::hub::Hub;
use crate::store::{ConversationRow, PersonRow, SpaceRow};
use protocol::{
    AccountKey, Attachment, CallSupport, Change, ConversationKind, Encryption, Key, MediaKind, Network,
    Occupant, Occupants, Presence, Reaction, ReplyTo, Request, Response, Seal, TinyAccess, TinyAudit, TinyBan,
    TinyBot, TinyCapabilities, TinyCategory, TinyChannel, TinyChoice, TinyCode, TinyCommunity, TinyInvite, TinyMember,
    TinyMultiVideoCapabilities, TinyOption, TinyOverride, TinyPasskey, TinyPasskeys, TinyPasswordRules, TinyRole, TinyRoleEdit, TinyRoom,
    TinySeat, TinyServerInfo, TinySetup, TinySetupApplied, TINY_ALL, TINY_BAN_MEMBERS, TINY_CREATE_INVITES, TINY_DEAFEN_MEMBERS,
    TINY_DISCONNECT_MEMBERS, TINY_EVERYONE_DEFAULT, TINY_FEATURE_BLOCKS, TINY_FEATURE_CUSTOM_EMOJI,
    TINY_FEATURE_DIRECT_CALLS, TINY_FEATURE_E2EE_CALLS, TINY_FEATURE_E2EE_TEXT, TINY_FEATURE_FIRST_RUN_SETUP, TINY_FEATURE_GROUPS,
    TINY_FEATURE_GROUP_CALLS, TINY_FEATURE_LINK_PREVIEWS, TINY_FEATURE_MENTIONS, TINY_FEATURE_MESSAGE_SEARCH,
    TINY_FEATURE_MULTI_VIDEO, TINY_FEATURE_PINS, TINY_FEATURE_PRESENCE_STATUS, TINY_FEATURE_STICKERS,
    TINY_FEATURE_THREADS, TINY_KICK_MEMBERS, TINY_MOVE_MEMBERS, TINY_MUTE_MEMBERS, TINY_PRIORITY_SPEAKER,
    TINY_SPEAK, TINY_TIMEOUT_MEMBERS, TINY_VIEW_AUDIT_LOG, TINY_VOICE_ACTIVITY,
};
use std::sync::Mutex;

/// Our user id on the server, which is also the account's id.
pub const ME: &str = "tiny-robin";
const ORIGIN: &str = "https://nightshift.example";

/// `hours` from now, as the server writes a time: what runs out (an invite, a timeout, a ban)
/// has not, whenever the demo is seeded.
fn from_now(hours: i64) -> String {
    protocol::tiny_time(crate::hub::now() + hours * 3_600)
}

/// `minutes` ago, as the server writes a time. The demo's audit, joins and bans are placed
/// relative to now, so every day group (Today, Yesterday, This week, Earlier) has rows
/// whenever the demo is seeded.
fn minutes_ago(minutes: i64) -> String {
    protocol::tiny_time(crate::hub::now() - minutes * 60)
}

fn hours_ago(hours: i64) -> String {
    minutes_ago(hours * 60)
}

fn days_ago(days: i64) -> String {
    minutes_ago(days * 24 * 60)
}

/// Bots made in this process. The demo has no tinyserver behind it.
fn bots_store() -> std::sync::MutexGuard<'static, Vec<TinyBot>> {
    static BOTS: Mutex<Vec<TinyBot>> = Mutex::new(Vec::new());
    BOTS.lock().unwrap_or_else(|poison| poison.into_inner())
}

fn demo_bots() -> Vec<TinyBot> {
    bots_store().clone()
}

pub fn account() -> AccountKey {
    AccountKey {
        network: Network::Tiny,
        account: ME.to_owned(),
    }
}

/// What the Moderator role holds beyond what everyone does.
const MODERATION: u64 = TINY_KICK_MEMBERS
    | TINY_TIMEOUT_MEMBERS
    | TINY_MUTE_MEMBERS
    | TINY_DEAFEN_MEMBERS
    | TINY_MOVE_MEMBERS
    | TINY_DISCONNECT_MEMBERS
    | TINY_VIEW_AUDIT_LOG
    | TINY_CREATE_INVITES
    | TINY_PRIORITY_SPEAKER;

/// `member`, `moderator`, `admin` or `owner`, from what `/role` or `--seed-demo=role=` was given.
pub(crate) fn parse_role(word: &str) -> Option<&'static str> {
    match word.trim().to_ascii_lowercase().as_str() {
        "member" => Some("member"),
        "mod" | "moderator" => Some("moderator"),
        "admin" => Some("admin"),
        "owner" => Some("owner"),
        _ => None,
    }
}

/// What a demo role is on the server: the word the server keeps for it (`owner`, `admin` or
/// `member`: a moderator is a member holding the Moderator role), and what it may do.
fn demo_access(role: &str) -> (&'static str, TinyAccess) {
    let (word, roles, permissions, rank, owner): (&'static str, Vec<String>, u64, i32, bool) = match role {
        "member" => ("member", Vec::new(), TINY_EVERYONE_DEFAULT, 0, false),
        "moderator" => ("member", vec![MODERATOR.into()], TINY_EVERYONE_DEFAULT | MODERATION | TINY_BAN_MEMBERS, 2, false),
        "owner" => ("owner", Vec::new(), TINY_ALL, 4, true),
        _ => ("admin", vec![ADMIN.into()], TINY_ALL, 3, false),
    };
    (word, TinyAccess { owner, roles, permissions, rank })
}

/// What we may do in a channel as `role`: moderators and above pin, and delete what others said.
fn row_rights(role: &str) -> protocol::ConversationRights {
    let moderates = role != "member";
    protocol::ConversationRights { pin: moderates, delete_others: moderates, ..protocol::ConversationRights::default() }
}

/// Makes us `role` on the page: the server's word for it, our access, our own member row, and
/// what we may do in each channel.
fn grant(community: &mut TinyCommunity, role: &str) {
    let (word, access) = demo_access(role);
    community.role = word.to_owned();
    if let Some(me) = community.members.iter_mut().find(|member| member.user_id == ME) {
        me.role = word.to_owned();
        me.owner = access.owner;
        me.roles = access.roles.clone();
    }
    for channel in &mut community.channels {
        channel.my_permissions = Some(access.permissions);
    }
    community.access = Some(access);
}

/// `/role member|mod|admin|owner`: become that on the Tiny server, and tell the window. Answers
/// the role now held, or why the words were not understood.
pub(crate) fn set_demo_role(hub: &Hub, target: &str) -> Result<String, &'static str> {
    let role = parse_role(target).ok_or("Use /role member, mod, admin or owner.")?;
    let mut page = PAGE.lock().unwrap_or_else(|poison| poison.into_inner());
    let community = page.as_mut().ok_or("The Tiny server is not seeded.")?;
    grant(community, role);
    drop(page);
    hub.changed(Change::Tiny { account: account() });
    Ok(role.to_owned())
}

/// The page as the demo keeps it. Set by [`seed`], changed by [`answer`].
static PAGE: Mutex<Option<TinyCommunity>> = Mutex::new(None);

const OWNER: &str = "tiny-mara";
const DEV: &str = "tiny-dev";
const LEILA: &str = "tiny-leila";
const THEO: &str = "tiny-theo";
const SAM: &str = "tiny-sam";
const LENA: &str = "tiny-lena";
const KOFI: &str = "tiny-kofi";
const INES: &str = "tiny-ines";
const PRIYA: &str = "tiny-priya";
const PAVEL: &str = "tiny-pavel";

const ADMIN: &str = "role-admin";
const MODERATOR: &str = "role-moderator";
const RAID: &str = "role-raid";
const EVERYONE: &str = "role-everyone";

fn member(
    user_id: &str,
    name: &str,
    email: &str,
    joined: &str,
    roles: &[&str],
    owner: bool,
    last_seen: Option<&str>,
) -> TinyMember {
    let role = if owner {
        "owner"
    } else if roles.contains(&ADMIN) {
        "admin"
    } else {
        "member"
    };
    TinyMember {
        user_id: user_id.to_owned(),
        email: email.to_owned(),
        display_name: name.to_owned(),
        role: role.to_owned(),
        created_at: joined.to_owned(),
        owner,
        roles: roles.iter().map(|role| (*role).to_owned()).collect(),
        last_seen_at: last_seen.map(str::to_owned),
        timeout_until: None,
        joined_via: Some("invite".to_owned()),
        avatar: None,
        avatar_path: String::new(),
    }
}

fn room(
    id: &str,
    name: &str,
    category: &str,
    position: i32,
    topic: &str,
    limit: u32,
    bitrate: u32,
    ptt: bool,
) -> TinyRoom {
    TinyRoom {
        category_id: Some(category.to_owned()),
        position,
        topic: topic.to_owned(),
        user_limit: limit,
        bitrate_kbps: bitrate,
        ptt_only: ptt,
        ..TinyRoom::new(id, name)
    }
}

fn seat(user_id: &str) -> TinySeat {
    TinySeat {
        user_id: user_id.to_owned(),
        ..TinySeat::default()
    }
}

fn role(
    id: &str,
    name: &str,
    color: Option<&str>,
    position: i32,
    permissions: u64,
    hoist: bool,
    count: u32,
) -> TinyRole {
    TinyRole {
        id: id.to_owned(),
        name: name.to_owned(),
        color: color.map(str::to_owned),
        position,
        permissions,
        hoist,
        mentionable: false,
        default: id == EVERYONE,
        member_count: count,
    }
}

fn detailed(row: TinyAudit, detail: &str) -> TinyAudit {
    TinyAudit {
        detail: detail.to_owned(),
        ..row
    }
}

/// The server's own row: no actor.
fn by_setup(id: i64, action: &str, at: &str) -> TinyAudit {
    TinyAudit {
        actor_id: None,
        actor_name: String::new(),
        ..audit(id, "", "", action, None, at, "")
    }
}

fn audit(
    id: i64,
    actor: &str,
    actor_name: &str,
    action: &str,
    subject: Option<(&str, &str)>,
    at: &str,
    reason: &str,
) -> TinyAudit {
    TinyAudit {
        id,
        actor_id: Some(actor.to_owned()),
        action: action.to_owned(),
        subject: String::new(),
        detail: String::new(),
        created_at: at.to_owned(),
        actor_name: actor_name.to_owned(),
        subject_user_id: subject.map(|(id, _)| id.to_owned()),
        subject_name: subject.map(|(_, name)| name.to_owned()).unwrap_or_default(),
        reason: reason.to_owned(),
    }
}

/// The page, its icon on disk, and us.
pub fn seed(s: &mut Seeder) -> Fallible<Who> {
    let account = account();
    let demo_role = s.mode.role.unwrap_or("admin");
    s.store.set_account(&account, "Night Shift", ME)?;
    let look = s.look(super::png::Art::Badge);
    let icon = s.photo(
        &account,
        "tiny-night-shift-icon",
        MediaKind::Avatar,
        "icon-night-shift.webp",
        look,
        128,
        128,
    )?;
    let icon_path = crate::blobs::path_of(&s.media, &account, &icon.id)
        .to_string_lossy()
        .into_owned();
    let me_avatar = s.avatar(&account, "tiny-avatar-robin", "Robin Vale").ok();
    let me = Who {
        id: ME.to_owned(),
        name: "Robin Vale".to_owned(),
        avatar: me_avatar,
        bot: false,
        me: true,
    };
    s.myself(&account, &me)?;

    let mut members = vec![
        member(
            OWNER,
            "Mara Okafor",
            "mara@nightshift.example",
            &days_ago(200),
            &[],
            true,
            None,
        ),
        member(
            ME,
            "Robin Vale",
            "robin@nightshift.example",
            &days_ago(200),
            &[ADMIN],
            false,
            None,
        ),
        member(
            DEV,
            "Dev Patel",
            "dev@nightshift.example",
            &days_ago(199),
            &[MODERATOR, RAID],
            false,
            None,
        ),
        member(
            LEILA,
            "Leila Haddad",
            "leila@nightshift.example",
            &days_ago(150),
            &[MODERATOR],
            false,
            None,
        ),
        member(
            THEO,
            "Theo Marchetti",
            "theo@nightshift.example",
            &days_ago(100),
            &[RAID],
            false,
            None,
        ),
        member(
            SAM,
            "Sam Achterberg",
            "sam@nightshift.example",
            &days_ago(80),
            &[RAID],
            false,
            None,
        ),
        member(
            LENA,
            "Lena Brandt",
            "lena@nightshift.example",
            &hours_ago(26),
            &[],
            false,
            None,
        ),
        TinyMember {
            joined_via: Some("groups".to_owned()),
            ..member(
                KOFI,
                "Kofi Asante",
                "kofi@nightshift.example",
                &hours_ago(3),
                &[],
                false,
                None,
            )
        },
        member(
            INES,
            "Ines Marchetti",
            "ines@nightshift.example",
            &days_ago(20),
            &[RAID],
            false,
            Some("2026-10-27T23:52:00Z"),
        ),
        TinyMember {
            joined_via: Some("groups".to_owned()),
            ..member(
                PRIYA,
                "Priya Raman",
                "priya@nightshift.example",
                &days_ago(4),
                &[],
                false,
                Some("2026-10-21T19:15:00Z"),
            )
        },
        TinyMember {
            timeout_until: Some(from_now(6 * 24)),
            ..member(
                PAVEL,
                "Pavel Orlov",
                "pavel@nightshift.example",
                &days_ago(40),
                &[],
                false,
                Some("2026-10-28T08:03:00Z"),
            )
        },
    ];
    // Give every member their portrait from demo/photos and record them in the store so
    // channels, DMs, mentions, and voice tiles show real faces and presences.
    let mut person_rows = Vec::new();
    let mut cast: Vec<Who> = Vec::new();
    let online_ids = [OWNER, ME, DEV, LEILA, THEO, SAM, LENA, KOFI];
    for m in &mut members {
        let av_id = format!("tiny-av-{}", m.user_id);
        let file = s.avatar(&account, &av_id, &m.display_name).ok();
        if let Some(ref f) = file {
            m.avatar = Some(f.id.clone());
            m.avatar_path = crate::blobs::path_of(&s.media, &account, &f.id)
                .to_string_lossy()
                .into_owned();
        }
        let handle = m.display_name.to_lowercase().replace(' ', ".");
        person_rows.push(PersonRow {
            id: m.user_id.clone(),
            name: m.display_name.clone(),
            handle,
            avatar: file.as_ref().map(|f| f.id.clone()),
            bot: false,
            status: String::new(),
            link: String::new(),
        });
        let presence = if online_ids.contains(&m.user_id.as_str()) {
            Presence::Online
        } else {
            Presence::Offline
        };
        s.presence.push((Key::new(&account, m.user_id.clone()), presence, String::new()));
        cast.push(Who {
            id: m.user_id.clone(),
            name: m.display_name.clone(),
            avatar: file,
            bot: false,
            me: m.user_id == ME,
        });
    }
    s.store.upsert_people(&account, &person_rows)?;

    let moderation = MODERATION;
    let roles = vec![
        role(ADMIN, "Admin", Some("#E5484D"), 3, TINY_ALL, true, 1),
        role(
            MODERATOR,
            "Moderator",
            Some("#3FBF7A"),
            2,
            TINY_EVERYONE_DEFAULT | moderation | TINY_BAN_MEMBERS,
            true,
            2,
        ),
        role(
            RAID,
            "Raid crew",
            Some("#A97CF8"),
            1,
            TINY_EVERYONE_DEFAULT | TINY_PRIORITY_SPEAKER,
            false,
            4,
        ),
        role(
            EVERYONE,
            "@everyone",
            None,
            0,
            TINY_EVERYONE_DEFAULT,
            false,
            11,
        ),
    ];
    let categories = vec![
        TinyCategory {
            id: "cat-hangout".into(),
            name: "Hangout".into(),
            position: 0,
        },
        TinyCategory {
            id: "cat-games".into(),
            name: "Games".into(),
            position: 1,
        },
        TinyCategory {
            id: "cat-away".into(),
            name: "Away".into(),
            position: 2,
        },
    ];
    let mut lounge = room(
        "room-lounge",
        "Lounge",
        "cat-hangout",
        0,
        "Come say hi. Music on Fridays.",
        12,
        64,
        false,
    );
    lounge.participants = vec![
        TinySeat {
            speaking: true,
            camera: true,
            ..seat(OWNER)
        },
        TinySeat {
            muted: true,
            ..seat(THEO)
        },
        TinySeat {
            muted: true,
            deafened: true,
            ..seat(LENA)
        },
    ];
    if !s.mode.calls {
        lounge.participants.insert(1, seat(ME));
    }
    let mut music = room(
        "room-music",
        "Music room",
        "cat-hangout",
        1,
        "High bitrate for listening together.",
        0,
        128,
        false,
    );
    music.participants = vec![seat(LEILA)];
    let mut raid = room(
        "room-raid",
        "Raid night",
        "cat-games",
        0,
        "Tuesday raid. Push to talk, please.",
        8,
        96,
        true,
    );
    raid.participants = vec![
        TinySeat {
            speaking: true,
            priority: true,
            sharing: true,
            ..seat(DEV)
        },
        TinySeat {
            server_muted: true,
            ..seat(SAM)
        },
        TinySeat {
            suppressed: true,
            ..seat(KOFI)
        },
    ];
    raid.overrides = vec![
        TinyOverride {
            role_id: EVERYONE.into(),
            allow: 0,
            deny: TINY_VOICE_ACTIVITY,
        },
        TinyOverride {
            role_id: RAID.into(),
            allow: TINY_PRIORITY_SPEAKER,
            deny: 0,
        },
    ];
    music.overrides = vec![
        TinyOverride {
            role_id: EVERYONE.into(),
            allow: 0,
            deny: TINY_SPEAK,
        },
        TinyOverride {
            role_id: MODERATOR.into(),
            allow: TINY_SPEAK,
            deny: 0,
        },
    ];
    let mut squad = room("room-squad", "Squad 2", "cat-games", 1, "", 4, 64, false);
    // Everyone at once, so neighbours' speaking rings are side by side.
    squad.participants = [INES, PRIYA].map(|who| TinySeat { speaking: true, ..seat(who) }).into();
    let mut afk = room(
        "room-afk",
        "AFK",
        "cat-away",
        0,
        "Quiet. People who stepped away land here.",
        0,
        32,
        false,
    );
    afk.overrides = vec![TinyOverride {
        role_id: EVERYONE.into(),
        allow: 0,
        deny: TINY_SPEAK,
    }];

    let community = TinyCommunity {
        role: "admin".to_owned(),
        members,
        invites: vec![
            TinyInvite {
                id: "inv-1".into(),
                role: "member".into(),
                created_by: ME.into(),
                created_by_name: "Robin Vale".into(),
                expires_at: from_now(5 * 24),
                label: "For Kofi's brother".into(),
                max_uses: Some(1),
                ..TinyInvite::default()
            },
            TinyInvite {
                id: "inv-2".into(),
                role: "member".into(),
                created_by: OWNER.into(),
                created_by_name: "Mara Okafor".into(),
                expires_at: from_now(32 * 24),
                label: "Raid recruits".into(),
                max_uses: Some(10),
                uses: 3,
                role_ids: vec![RAID.into()],
                ..TinyInvite::default()
            },
            TinyInvite {
                id: "inv-3".into(),
                role: "member".into(),
                created_by: LEILA.into(),
                created_by_name: "Leila Haddad".into(),
                expires_at: from_now(11),
                label: "Friday music night".into(),
                max_uses: Some(25),
                uses: 7,
                accepted_at: Some("2026-10-27T20:41:00Z".into()),
                ..TinyInvite::default()
            },
            TinyInvite {
                id: "inv-setup".into(),
                role: "owner".into(),
                expires_at: from_now(11 * 24),
                label: "Owner".into(),
                max_uses: Some(1),
                ..TinyInvite::default()
            },
        ],
        audit: audit_rows(),
        origin: ORIGIN.to_owned(),
        rooms: vec![lounge, music, raid, squad, afk],
        channels: vec![
            TinyChannel {
                id: "chan-general".into(),
                name: "general".into(),
                topic: "Everything Night Shift.".into(),
                category_id: Some("cat-hangout".into()),
                position: 0,
                e2ee: false,
                overrides: Vec::new(),
                my_permissions: Some(TINY_ALL),
            },
            TinyChannel {
                id: "chan-music".into(),
                name: "playlists".into(),
                topic: "Drop tracks for Friday music night.".into(),
                category_id: Some("cat-hangout".into()),
                position: 1,
                e2ee: false,
                overrides: Vec::new(),
                my_permissions: Some(TINY_ALL),
            },
            TinyChannel {
                id: "chan-raid".into(),
                name: "raid-plans".into(),
                topic: "Tuesday strat notes.".into(),
                category_id: Some("cat-games".into()),
                position: 0,
                e2ee: true,
                overrides: vec![
                    TinyOverride { role_id: EVERYONE.into(), allow: 0, deny: protocol::TINY_VIEW_CHANNEL },
                    TinyOverride { role_id: RAID.into(), allow: protocol::TINY_VIEW_CHANNEL, deny: 0 },
                ],
                my_permissions: Some(TINY_ALL),
            },
        ],
        online: vec![OWNER, ME, DEV, LEILA, THEO, SAM, LENA, KOFI].into_iter().map(str::to_owned).collect(),
        media: "up".to_owned(),
        capabilities: TinyCapabilities {
            version: "0.4.0".to_owned(),
            features: [
                "server", "roles", "categories", "channel_layout", "bans", "timeouts",
                "invite_options", "audit_query", "voice_moderation", "upload_limits",
                TINY_FEATURE_MULTI_VIDEO, TINY_FEATURE_E2EE_CALLS, TINY_FEATURE_DIRECT_CALLS,
                TINY_FEATURE_GROUPS, TINY_FEATURE_GROUP_CALLS, TINY_FEATURE_E2EE_TEXT,
                TINY_FEATURE_PINS, TINY_FEATURE_MESSAGE_SEARCH, TINY_FEATURE_BLOCKS,
                TINY_FEATURE_MENTIONS, TINY_FEATURE_CUSTOM_EMOJI, TINY_FEATURE_STICKERS,
                TINY_FEATURE_LINK_PREVIEWS, TINY_FEATURE_THREADS, TINY_FEATURE_PRESENCE_STATUS,
                TINY_FEATURE_FIRST_RUN_SETUP,
            ]
            .into_iter()
            .map(str::to_owned)
            .collect(),
            multi_video: Some(TinyMultiVideoCapabilities { max_slots: 6 }),
        },
        access: Some(TinyAccess { owner: false, roles: vec![ADMIN.into()], permissions: TINY_ALL, rank: 3 }),
        me: ME.to_owned(),
        server: Some(TinyServerInfo {
            name: "Night Shift".to_owned(),
            description: "A late-night voice hangout for a few friends who game, make music and stay up too late.".to_owned(),
            welcome: "Welcome in. Grab a seat in the Lounge, say hi, and use push to talk in Raid night. Be kind; the mods are friendly.".to_owned(),
            icon: Some("d3m0".to_owned()),
            default_room_id: Some("room-lounge".to_owned()),
            afk_room_id: Some("room-afk".to_owned()),
            afk_timeout_secs: 900,
            image_max_bytes: protocol::TINY_IMAGE_MAX_DEFAULT,
            file_max_bytes: protocol::TINY_FILE_MAX_DEFAULT,
            allow_archives: false,
            created_at: "2025-11-02T18:00:00Z".to_owned(),
            provider_profile: "full".to_owned(),
            activity_visibility: "everyone".to_owned(),
            sign_in_methods: "passkey_or_password".to_owned(),
            setup_completed_at: "2025-11-02T18:05:00Z".to_owned(),
            device_handoff: None,
            password_rules: Some(TinyPasswordRules { min_length: 12, mixed_case: false, number: false, symbol: false }),
            icon_path,
        }),
        roles,
        categories,
        bans: vec![
            TinyBan {
                user_id: "tiny-gone".into(),
                display_name: "Rook".into(),
                email: "rook@elsewhere.example".into(),
                reason: "Harassment in voice".into(),
                banned_by: Some(OWNER.into()),
                banned_by_name: "Mara Okafor".into(),
                created_at: days_ago(24),
                expires_at: None,
            },
            TinyBan {
                user_id: "tiny-spam".into(),
                display_name: "freecoins_4u".into(),
                email: "promo@spam.example".into(),
                reason: "Posted the same link in every channel".into(),
                banned_by: Some(DEV.into()),
                banned_by_name: "Dev Patel".into(),
                created_at: days_ago(10),
                expires_at: None,
            },
            TinyBan {
                user_id: "tiny-hot".into(),
                display_name: "Jonas Weber".into(),
                email: "jonas@elsewhere.example".into(),
                reason: "Cooling off after the raid argument".into(),
                banned_by: Some(ME.into()),
                banned_by_name: "Robin Vale".into(),
                created_at: hours_ago(30),
                expires_at: Some(from_now(3 * 24)),
            },
        ],
        provider: "passkey or password".to_owned(),
        new_devices: Vec::new(),
        unavailable: Vec::new(),
    };
    let mut community = community;
    if let Some(role) = s.mode.role {
        grant(&mut community, role);
    }
    *PAGE.lock().unwrap() = Some(community);

    // Seed the Tiny server's space, text channels, direct messages, and group chat in the store
    // so clicking any channel or DM in Night Shift opens a real conversation you can message & call.
    s.store.replace_spaces(
        &account,
        &[SpaceRow {
            id: "server".to_owned(),
            name: "Night Shift".to_owned(),
            icon: Some(icon.id.clone()),
            position: 0,
        }],
    )?;
    let who_of = |id: &str| -> &Who {
        cast.iter().find(|w| w.id == id).unwrap_or(&me)
    };
    let avatar_id = |id: &str| -> Option<String> {
        who_of(id).avatar.as_ref().map(|f| f.id.clone())
    };
    let friday_cover = s.cover(&account, "grp-friday", "group-design-crit.webp")?;
    let space = Key::new(&account, "server");
    let rows = vec![
        ConversationRow {
            position: 0,
            topic: "Everything Night Shift.".to_owned(),
            listed: true,
            rights: row_rights(demo_role),
            moderate: row_rights(demo_role).delete_others,
            can_pin: row_rights(demo_role).pin,
            ..ConversationRow::new("chan-general", ConversationKind::Channel, "general")
        },
        ConversationRow {
            position: 1,
            topic: "Drop tracks for Friday music night.".to_owned(),
            rights: row_rights(demo_role),
            moderate: row_rights(demo_role).delete_others,
            can_pin: row_rights(demo_role).pin,
            ..ConversationRow::new("chan-music", ConversationKind::Channel, "playlists")
        },
        ConversationRow {
            position: 2,
            topic: "Tuesday strat notes.".to_owned(),
            private: true,
            encryption: Encryption::EndToEnd,
            rights: row_rights(demo_role),
            moderate: row_rights(demo_role).delete_others,
            can_pin: row_rights(demo_role).pin,
            ..ConversationRow::new("chan-raid", ConversationKind::Channel, "raid-plans")
        },
        ConversationRow {
            position: 10,
            avatar: avatar_id(OWNER),
            peer: Some(OWNER.to_owned()),
            call: CallSupport::Native,
            call_video: true,
            listed: true,
            encryption: Encryption::EndToEnd,
            ..ConversationRow::new("dm-mara", ConversationKind::Direct, "Mara Okafor")
        },
        ConversationRow {
            position: 11,
            avatar: avatar_id(DEV),
            peer: Some(DEV.to_owned()),
            call: CallSupport::Native,
            call_video: true,
            listed: true,
            encryption: Encryption::EndToEnd,
            ..ConversationRow::new("dm-dev", ConversationKind::Direct, "Dev Patel")
        },
        ConversationRow {
            position: 12,
            avatar: avatar_id(LEILA),
            peer: Some(LEILA.to_owned()),
            call: CallSupport::Native,
            call_video: true,
            listed: true,
            ..ConversationRow::new("dm-leila", ConversationKind::Direct, "Leila Haddad")
        },
        ConversationRow {
            position: 13,
            avatar: friday_cover,
            call: CallSupport::Native,
            call_video: true,
            listed: true,
            ..ConversationRow::new("grp-friday", ConversationKind::Group, "Friday music crew")
        },
    ];
    s.store.replace_tree(&space, &[], &rows)?;

    // #general
    let general = Key::new(&account, "chan-general");
    let g0 = s.say(&general, who_of(OWNER), 240, "Server's been rock solid since the update. Latency in Lounge stayed under 35ms all night.")?;
    let mut g1 = s.message(&account, who_of(DEV), 220, "Uptime 41 days and counting! Caught sunrise from the balcony while testing the new build:");
    let dawn_look = s.look(super::png::Art::Scene);
    let dawn = s.photo(&account, "tiny-weir-dawn", MediaKind::Image, "weir-dawn.webp", dawn_look, 640, 480)?;
    g1.attachments.push(Attachment {
        mime: "image/webp".to_owned(),
        ..Attachment::new("weir-dawn.webp", dawn)
    });
    g1.reactions = vec![
        Reaction { emoji: "🔥".into(), file: None, count: 3, mine: true, who: vec![ME.into(), OWNER.into(), LEILA.into()], ..Reaction::default() },
        Reaction { emoji: "👏".into(), file: None, count: 2, mine: false, who: vec![THEO.into(), SAM.into()], ..Reaction::default() },
    ];
    s.post(&general, &g1)?;
    let mut g2 = s.message(&account, &me, 180, "Looks awesome. I'll hop into Lounge after I grab coffee.");
    g2.reply_to = Some(ReplyTo {
        id: g0,
        sender: "Mara Okafor".into(),
        snippet: "Server's been rock solid since the update. Latency in Lounge stayed under 35ms all night.".into(),
        person: Some(Key::new(&account, OWNER)),
        deleted: false,
        thumb: None,
        story: false,
    });
    s.post(&general, &g2)?;
    let g3 = s.say(&general, who_of(LEILA), 35, "Music night starts at 9pm tonight — drop tracks in #playlists!")?;
    let _g4 = s.say(&general, who_of(OWNER), 8, "@Robin Vale hop into Lounge whenever you're free, my camera's on if you want to check the stage layout.")?;
    s.counts(&general, 2, 1, Some(&g3))?;

    // #playlists
    let music_ch = Key::new(&account, "chan-music");
    let mut m0 = s.message(&account, who_of(LEILA), 320, "Starting tonight's queue with some ambient synth + lo-fi beats.");
    m0.reactions = vec![Reaction { emoji: "🎧".into(), file: None, count: 4, mine: true, who: vec![ME.into(), OWNER.into(), DEV.into(), KOFI.into()], ..Reaction::default() }];
    s.post(&music_ch, &m0)?;
    s.say(&music_ch, who_of(THEO), 290, "Added three tracks to the shared queue. 128 kbps in Music room sounds crisp.")?;
    s.say(&music_ch, &me, 260, "Queue is stacked tonight.")?;

    // #raid-plans (E2EE)
    let raid_ch = Key::new(&account, "chan-raid");
    for (uid, mins, text) in [
        (DEV, 180, "Tuesday raid starts at 20:00 sharp. Push-to-talk is enforced in Raid night."),
        (SAM, 140, "I'll stream the map callouts from the second monitor."),
        (OWNER, 95, "Remember this channel is end-to-end encrypted — new devices need verification to read history."),
    ] {
        let mut msg = s.message(&account, who_of(uid), mins, text);
        msg.seal = Seal::Encrypted;
        s.post(&raid_ch, &msg)?;
    }

    // DMs on Night Shift
    let dm_mara = Key::new(&account, "dm-mara");
    let mut dm0 = s.message(&account, who_of(OWNER), 600, protocol::UNDECRYPTABLE);
    dm0.seal = Seal::Undecryptable;
    s.post(&dm_mara, &dm0)?;
    let mut dm1 = s.message(&account, &me, 120, "Did the new server permissions roll out cleanly?");
    dm1.seal = Seal::Encrypted;
    s.post(&dm_mara, &dm1)?;
    let mut dm2 = s.message(&account, who_of(OWNER), 14, "Yep! Want to test a quick video call in here or jump into Lounge?");
    dm2.seal = Seal::Encrypted;
    s.post(&dm_mara, &dm2)?;
    s.counts(&dm_mara, 1, 0, Some(&dm1.id))?;

    let dm_dev = Key::new(&account, "dm-dev");
    for (uid, mins, text) in [
        (DEV, 410, "I'm sharing my screen in Raid night if you want to test watching a stream."),
        (ME, 405, "Nice, I'll jump in and check the video tile + pop-out."),
    ] {
        let mut msg = s.message(&account, who_of(uid), mins, text);
        msg.seal = Seal::Encrypted;
        s.post(&dm_dev, &msg)?;
    }

    let dm_leila = Key::new(&account, "dm-leila");
    s.say(&dm_leila, who_of(LEILA), 210, "Can you bump the bitrate on Music room to 128 kbps?")?;
    s.say(&dm_leila, &me, 205, "Done! Already bumped in Server Settings.")?;

    // Group DM with an active call so the live Join pill renders in Night Shift
    let grp_friday = Key::new(&account, "grp-friday");
    s.say(&grp_friday, who_of(OWNER), 90, "Sound check for Friday music night!")?;
    s.say(&grp_friday, who_of(LEILA), 55, "Hopped into the group call, join whenever you're ready.")?;
    s.occupants.push((
        grp_friday,
        Occupants {
            people: vec![
                Occupant {
                    person: Key::new(&account, OWNER),
                    name: "Mara Okafor".into(),
                    avatar: who_of(OWNER).avatar.clone(),
                    muted: false,
                    deafened: false,
                    server_muted: false,
                    server_deafened: false,
                    suppressed: false,
                    streaming: false,
                    camera: true,
                    speaking: true,
                    hand_raised: false,
                    is_channel: false,
                },
                Occupant {
                    person: Key::new(&account, LEILA),
                    name: "Leila Haddad".into(),
                    avatar: who_of(LEILA).avatar.clone(),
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
                },
            ],
            total: 2,
            ..Occupants::default()
        },
    ));

    Ok(me)
}

/// The audit as the demo's server kept it, newest first: the setup's three rows (the owner
/// invite was printed three times), then weeks of a server being run.
fn audit_rows() -> Vec<TinyAudit> {
    vec![
        // Sign-in chatter, newest: the Home keeps it under Admin and folds the repeat.
        audit(34, LEILA, "Leila Haddad", "passkey.add", Some((LEILA, "Leila Haddad")), &minutes_ago(20), ""),
        audit(33, LEILA, "Leila Haddad", "passkey.add", Some((LEILA, "Leila Haddad")), &minutes_ago(21), ""),
        audit(32, DEV, "Dev Patel", "passkey.claim", Some((DEV, "Dev Patel")), &minutes_ago(45), ""),
        detailed(
            TinyAudit { subject_user_id: Some(DEV.into()), subject_name: "Dev Patel".into(), ..by_setup(31, "passkey.claim_link", &minutes_ago(50)) },
            r#"{"days":7}"#,
        ),
        audit(
            30,
            ME,
            "Robin Vale",
            "member.timeout",
            Some((PAVEL, "Pavel Orlov")),
            &hours_ago(2),
            "Spamming the raid channel",
        ),
        audit(
            29,
            DEV,
            "Dev Patel",
            "call.server_mute",
            Some((SAM, "Sam Achterberg")),
            &hours_ago(5),
            "Open mic",
        ),
        detailed(
            audit(
                28,
                DEV,
                "Dev Patel",
                "call.move",
                Some((THEO, "Theo Marchetti")),
                &minutes_ago(5 * 60 + 20),
                "",
            ),
            r#"{"room_id":"room-lounge","to_room_id":"room-raid"}"#,
        ),
        detailed(
            audit(
                27,
                LEILA,
                "Leila Haddad",
                "invite.create",
                None,
                &hours_ago(26),
                "",
            ),
            r#"{"label":"Friday music night"}"#,
        ),
        audit(
            26,
            ME,
            "Robin Vale",
            "member.ban",
            Some(("tiny-hot", "Jonas Weber")),
            &hours_ago(30),
            "Cooling off after the raid argument",
        ),
        detailed(
            audit(
                25,
                OWNER,
                "Mara Okafor",
                "room.override",
                None,
                &days_ago(3),
                "",
            ),
            r#"{"id":"room-music","role_id":"role-raid","allow":8,"deny":0}"#,
        ),
        detailed(
            audit(
                24,
                OWNER,
                "Mara Okafor",
                "room.update",
                None,
                &minutes_ago(3 * 1440 + 2),
                "",
            ),
            r#"{"id":"room-music","name":"Music room","changes":{"user_limit":8}}"#,
        ),
        detailed(audit(
            23,
            OWNER,
            "Mara Okafor",
            "member.roles",
            Some((LEILA, "Leila Haddad")),
            &days_ago(5),
            "",
        ), r#"{"added":["role-raid"],"removed":[]}"#),
        audit(
            22,
            OWNER,
            "Mara Okafor",
            "server.update",
            None,
            &days_ago(6),
            "",
        ),
        audit(
            21,
            OWNER,
            "Mara Okafor",
            "server.icon",
            None,
            &minutes_ago(6 * 1440 + 2),
            "",
        ),
        audit(
            20,
            DEV,
            "Dev Patel",
            "member.ban",
            Some(("tiny-spam", "freecoins_4u")),
            &days_ago(10),
            "Posted the same link in every channel",
        ),
        audit(
            19,
            OWNER,
            "Mara Okafor",
            "member.ban",
            Some(("tiny-gone", "Rook")),
            &days_ago(24),
            "Harassment in voice",
        ),
        audit(
            18,
            PAVEL,
            "Pavel Orlov",
            "invite.accept",
            Some((PAVEL, "Pavel Orlov")),
            &days_ago(40),
            "",
        ),
        audit(
            17,
            OWNER,
            "Mara Okafor",
            "layout.update",
            None,
            &days_ago(55),
            "",
        ),
        detailed(
            audit(
                16,
                OWNER,
                "Mara Okafor",
                "category.create",
                None,
                &minutes_ago(55 * 1440 + 2),
                "",
            ),
            r#"{"name":"Away"}"#,
        ),
        detailed(
            audit(
                15,
                OWNER,
                "Mara Okafor",
                "role.update",
                None,
                &days_ago(70),
                "",
            ),
            r#"{"name":"Moderator"}"#,
        ),
        detailed(audit(
            14,
            OWNER,
            "Mara Okafor",
            "member.roles",
            Some((DEV, "Dev Patel")),
            &days_ago(90),
            "",
        ), r#"{"added":["role-moderator"],"removed":[]}"#),
        audit(
            13,
            OWNER,
            "Mara Okafor",
            "role.order",
            None,
            &days_ago(100),
            "",
        ),
        detailed(
            audit(
                12,
                OWNER,
                "Mara Okafor",
                "role.create",
                None,
                &minutes_ago(100 * 1440 + 2),
                "",
            ),
            r#"{"name":"Raid crew"}"#,
        ),
        detailed(
            audit(
                11,
                OWNER,
                "Mara Okafor",
                "role.create",
                None,
                &minutes_ago(100 * 1440 + 4),
                "",
            ),
            r#"{"name":"Moderator"}"#,
        ),
        detailed(
            audit(
                10,
                OWNER,
                "Mara Okafor",
                "room.create",
                None,
                &days_ago(150),
                "",
            ),
            r#"{"name":"Raid night"}"#,
        ),
        detailed(
            audit(
                9,
                OWNER,
                "Mara Okafor",
                "room.create",
                None,
                &days_ago(200),
                "",
            ),
            r#"{"name":"Music room"}"#,
        ),
        detailed(
            audit(
                8,
                OWNER,
                "Mara Okafor",
                "room.create",
                None,
                &minutes_ago(200 * 1440 + 9),
                "",
            ),
            r#"{"name":"Lounge"}"#,
        ),
        audit(
            7,
            OWNER,
            "Mara Okafor",
            "member.roles",
            Some((ME, "Robin Vale")),
            &minutes_ago(200 * 1440 + 15),
            "",
        ),
        audit(
            6,
            ME,
            "Robin Vale",
            "invite.accept",
            Some((ME, "Robin Vale")),
            &minutes_ago(200 * 1440 + 20),
            "",
        ),
        detailed(
            audit(
                5,
                OWNER,
                "Mara Okafor",
                "invite.create",
                None,
                &minutes_ago(200 * 1440 + 30),
                "",
            ),
            r#"{"label":"Robin"}"#,
        ),
        audit(
            4,
            OWNER,
            "Mara Okafor",
            "invite.accept",
            Some((OWNER, "Mara Okafor")),
            &minutes_ago(200 * 1440 + 40),
            "",
        ),
        by_setup(3, "bootstrap", &minutes_ago(200 * 1440 + 42)),
        by_setup(2, "bootstrap", &minutes_ago(200 * 1440 + 45)),
        by_setup(1, "bootstrap", &minutes_ago(200 * 1440 + 50)),
    ]
}

/// One page of the audit as the server reads it: newest first, after `before`, by `actor`, of
/// actions starting with `action`, at most `limit`.
fn audit_page(rows: &[TinyAudit], filter: &protocol::TinyAuditFilter) -> Vec<TinyAudit> {
    let limit = match filter.limit {
        0 => 50,
        n => n.min(200),
    } as usize;
    rows.iter()
        .filter(|row| filter.before.is_none_or(|before| row.id < before))
        .filter(|row| filter.actor.is_none() || row.actor_id == filter.actor)
        .filter(|row| row.action.starts_with(&filter.action))
        .take(limit)
        .cloned()
        .collect()
}

fn apply_role(role: &mut TinyRole, edit: &TinyRoleEdit) {
    if let Some(name) = &edit.name {
        role.name = name.clone();
    }
    if let Some(color) = &edit.color {
        role.color = Some(color.clone()).filter(|color| !color.is_empty());
    }
    if let Some(bits) = edit.permissions {
        role.permissions = bits;
    }
    if let Some(hoist) = edit.hoist {
        role.hoist = hoist;
    }
}

/// What the demo says to a Tiny request for its own account. `None` for anything else, which
/// goes on to the real server's code.
pub fn answer(hub: &Hub, request: &Request) -> Option<Response> {
    let mut page = PAGE.lock().unwrap();
    let community = page.as_mut()?;
    let account = account();
    let ours = |key: &AccountKey| *key == account;
    let changed = |_: &mut TinyCommunity| {
        hub.changed(Change::Tiny {
            account: account.clone(),
        });
        Some(Response::Ok)
    };
    match request {
        Request::TinyCommunity { account, cached: false } if ours(account) => Some(Response::TinyCommunity {
            community: community.clone(),
        }),
        Request::TinyInvite { account, role } if ours(account) => Some(code(role)),
        Request::TinyInviteWith { account, .. } if ours(account) => Some(code("member")),
        Request::TinyCallJoin { account, room_id } if ours(account) => {
            for room in &mut community.rooms {
                room.participants.retain(|seat| seat.user_id != ME);
            }
            if let Some(room) = community.rooms.iter_mut().find(|room| room.id == *room_id) {
                room.participants.push(seat(ME));
            }
            changed(community)
        }
        Request::TinyCallLeave { account } if ours(account) => {
            for room in &mut community.rooms {
                room.participants.retain(|seat| seat.user_id != ME);
            }
            changed(community)
        }
        Request::TinyCallKick {
            account, user_id, ..
        } if ours(account) => {
            for room in &mut community.rooms {
                room.participants.retain(|seat| seat.user_id != *user_id);
            }
            changed(community)
        }
        Request::TinyCallModerate {
            account,
            room_id,
            user_id,
            server_muted,
            server_deafened,
        } if ours(account) => {
            let seat = community
                .rooms
                .iter_mut()
                .filter(|room| room.id == *room_id)
                .flat_map(|room| room.participants.iter_mut())
                .find(|seat| seat.user_id == *user_id);
            if let Some(seat) = seat {
                seat.server_muted = server_muted.unwrap_or(seat.server_muted);
                seat.server_deafened = server_deafened.unwrap_or(seat.server_deafened);
            }
            changed(community)
        }
        Request::TinyCallMove {
            account,
            user_id,
            room_id,
        } if ours(account) => {
            let mut moved = None;
            for room in &mut community.rooms {
                if let Some(at) = room
                    .participants
                    .iter()
                    .position(|seat| seat.user_id == *user_id)
                {
                    moved = Some(room.participants.remove(at));
                }
            }
            if let (Some(seat), Some(room)) = (
                moved,
                community.rooms.iter_mut().find(|room| room.id == *room_id),
            ) {
                room.participants.push(seat);
            }
            changed(community)
        }
        Request::TinyServerUpdate { account, edit } if ours(account) => {
            if let Some(server) = community.server.as_mut() {
                if let Some(name) = &edit.name {
                    server.name = name.clone();
                }
                if let Some(description) = &edit.description {
                    server.description = description.clone();
                }
                if let Some(welcome) = &edit.welcome {
                    server.welcome = welcome.clone();
                }
                if let Some(room) = &edit.default_room_id {
                    server.default_room_id = Some(room.clone()).filter(|room| !room.is_empty());
                }
                if let Some(room) = &edit.afk_room_id {
                    server.afk_room_id = Some(room.clone()).filter(|room| !room.is_empty());
                }
                if let Some(secs) = edit.afk_timeout_secs {
                    server.afk_timeout_secs = secs;
                }
                if let Some(bytes) = edit.image_max_bytes {
                    server.image_max_bytes = bytes;
                }
                if let Some(bytes) = edit.file_max_bytes {
                    server.file_max_bytes = bytes;
                }
                if let Some(allow) = edit.allow_archives {
                    server.allow_archives = allow;
                }
            }
            changed(community)
        }
        Request::TinyMemberRoles {
            account,
            user_id,
            role_ids,
        } if ours(account) => {
            if let Some(member) = community
                .members
                .iter_mut()
                .find(|member| member.user_id == *user_id)
            {
                member.roles = role_ids.clone();
            }
            changed(community)
        }
        Request::TinyTimeout {
            account,
            user_id,
            until,
            ..
        } if ours(account) => {
            if let Some(member) = community
                .members
                .iter_mut()
                .find(|member| member.user_id == *user_id)
            {
                member.timeout_until = until.clone();
            }
            changed(community)
        }
        Request::TinyKick {
            account, user_id, ..
        }
        | Request::TinyBan {
            account, user_id, ..
        }
        | Request::TinyRemove { account, user_id }
            if ours(account) =>
        {
            community
                .members
                .retain(|member| member.user_id != *user_id);
            for room in &mut community.rooms {
                room.participants.retain(|seat| seat.user_id != *user_id);
            }
            changed(community)
        }
        Request::TinyLayout { account, groups } if ours(account) => {
            for group in groups {
                if !group.items.is_empty() {
                    for (position, item) in group.items.iter().enumerate() {
                        match item.kind {
                            protocol::TinyLayoutItemKind::Channel => {
                                if let Some(ch) = community.channels.iter_mut().find(|ch| ch.id == item.id) {
                                    ch.category_id = group.category_id.clone();
                                    ch.position = position as i32;
                                }
                            }
                            protocol::TinyLayoutItemKind::Room => {
                                if let Some(room) = community.rooms.iter_mut().find(|room| room.id == item.id) {
                                    room.category_id = group.category_id.clone();
                                    room.position = position as i32;
                                }
                            }
                        }
                    }
                } else {
                    for (position, room_id) in group.room_ids.iter().enumerate() {
                        if let Some(room) = community.rooms.iter_mut().find(|room| room.id == *room_id)
                        {
                            room.category_id = group.category_id.clone();
                            room.position = position as i32;
                        }
                    }
                }
            }
            for (position, group) in groups
                .iter()
                .filter_map(|group| group.category_id.as_ref())
                .enumerate()
            {
                if let Some(category) = community
                    .categories
                    .iter_mut()
                    .find(|category| category.id == *group)
                {
                    category.position = position as i32;
                }
            }
            changed(community)
        }
        Request::TinyCategoryCreate { account, name } if ours(account) => {
            let id = format!("cat-{}", community.categories.len() + 1);
            let position = community.categories.len() as i32;
            community.categories.push(TinyCategory {
                id,
                name: name.clone(),
                position,
            });
            changed(community)
        }
        Request::TinyRoomCreate { account, name } if ours(account) => {
            let id = format!("room-{}", community.rooms.len() + 1);
            community.rooms.push(TinyRoom::new(&id, name));
            changed(community)
        }
        Request::TinyRoomCreateWith { account, room } if ours(account) => {
            let id = format!("room-{}", community.rooms.len() + 1);
            community.rooms.push(TinyRoom {
                category_id: room.category_id.clone(),
                ..TinyRoom::new(&id, room.name.as_deref().unwrap_or("New channel"))
            });
            changed(community)
        }
        Request::TinyChannelCreate { account, channel } if ours(account) => {
            let id = format!("chan-{}", community.channels.len() + 1);
            let name = channel.name.as_deref().unwrap_or("new-channel").to_owned();
            let target_cat = channel.category_id.as_deref().filter(|c| !c.is_empty()).map(str::to_owned);
            let position = channel.position.unwrap_or_else(|| {
                community
                    .channels
                    .iter()
                    .filter(|ch| ch.category_id == target_cat)
                    .map(|ch| ch.position)
                    .max()
                    .map(|m| m + 1)
                    .unwrap_or(0)
            });
            community.channels.push(TinyChannel {
                id: id.clone(),
                name: name.clone(),
                topic: channel.topic.clone().unwrap_or_default(),
                category_id: target_cat,
                position,
                e2ee: channel.e2ee.unwrap_or(false),
                overrides: Vec::new(),
                my_permissions: Some(TINY_ALL),
            });
            let _ = changed(community);
            Some(Response::TinyChannelCreated { id, name })
        }
        Request::TinyChannelUpdate { account, channel_id, channel: edit } if ours(account) => {
            if let Some(ch) = community.channels.iter_mut().find(|ch| ch.id == *channel_id) {
                if let Some(name) = &edit.name {
                    ch.name = name.clone();
                }
                if let Some(topic) = &edit.topic {
                    ch.topic = topic.clone();
                }
                if let Some(category_id) = &edit.category_id {
                    ch.category_id = (!category_id.is_empty()).then(|| category_id.clone());
                }
                if let Some(position) = edit.position {
                    ch.position = position;
                }
            }
            changed(community)
        }
        Request::TinyChannelDelete { account, channel_id } if ours(account) => {
            community.channels.retain(|ch| ch.id != *channel_id);
            changed(community)
        }
        Request::TinyChannelOverrideSet { account, channel_id, role_id, allow, deny } if ours(account) => {
            if let Some(ch) = community.channels.iter_mut().find(|ch| ch.id == *channel_id) {
                ch.overrides.retain(|over| over.role_id != *role_id);
                ch.overrides.push(TinyOverride { role_id: role_id.clone(), allow: *allow, deny: *deny });
            }
            changed(community)
        }
        Request::TinyChannelOverrideClear { account, channel_id, role_id } if ours(account) => {
            if let Some(ch) = community.channels.iter_mut().find(|ch| ch.id == *channel_id) {
                ch.overrides.retain(|over| over.role_id != *role_id);
            }
            changed(community)
        }
        Request::TinyRoomDelete { account, room_id } if ours(account) => {
            community.rooms.retain(|room| room.id != *room_id);
            changed(community)
        }
        Request::TinyRoomRename {
            account,
            room_id,
            name,
        } if ours(account) => {
            if let Some(room) = community.rooms.iter_mut().find(|room| room.id == *room_id) {
                room.name = name.clone();
            }
            changed(community)
        }
        Request::TinyRoomUpdate {
            account,
            room_id,
            room: edit,
        } if ours(account) => {
            if let Some(room) = community.rooms.iter_mut().find(|room| room.id == *room_id) {
                if let Some(name) = &edit.name {
                    room.name = name.clone();
                }
                if let Some(topic) = &edit.topic {
                    room.topic = topic.clone();
                }
                if let Some(limit) = edit.user_limit {
                    room.user_limit = limit;
                }
                if let Some(kbps) = edit.bitrate_kbps {
                    room.bitrate_kbps = kbps;
                }
                if let Some(ptt) = edit.ptt_only {
                    room.ptt_only = ptt;
                }
                if let Some(video) = edit.video_enabled {
                    room.video_enabled = video;
                }
                if let Some(e2ee) = edit.e2ee_required {
                    room.e2ee_required = e2ee;
                }
            }
            changed(community)
        }
        Request::TinyOverrideSet {
            account,
            room_id,
            role_id,
            allow,
            deny,
        } if ours(account) => {
            if let Some(room) = community.rooms.iter_mut().find(|room| room.id == *room_id) {
                room.overrides.retain(|over| over.role_id != *role_id);
                room.overrides.push(TinyOverride {
                    role_id: role_id.clone(),
                    allow: *allow,
                    deny: *deny,
                });
            }
            changed(community)
        }
        Request::TinyOverrideClear {
            account,
            room_id,
            role_id,
        } if ours(account) => {
            if let Some(room) = community.rooms.iter_mut().find(|room| room.id == *room_id) {
                room.overrides.retain(|over| over.role_id != *role_id);
            }
            changed(community)
        }
        Request::TinyCategoryRename {
            account,
            category_id,
            name,
        } if ours(account) => {
            if let Some(category) = community
                .categories
                .iter_mut()
                .find(|category| category.id == *category_id)
            {
                category.name = name.clone();
            }
            changed(community)
        }
        Request::TinyCategoryDelete {
            account,
            category_id,
        } if ours(account) => {
            community
                .categories
                .retain(|category| category.id != *category_id);
            for room in &mut community.rooms {
                if room.category_id.as_deref() == Some(category_id.as_str()) {
                    room.category_id = None;
                }
            }
            changed(community)
        }
        Request::TinyRoleCreate { account, role } if ours(account) => {
            let id = format!("role-{}", community.roles.len() + 1);
            // Just below our own rank, as the server places it.
            let rank = community.access.as_ref().map_or(1, |access| access.rank);
            for other in &mut community.roles {
                if !other.default && other.position >= rank {
                    other.position += 1;
                }
            }
            let mut made = TinyRole {
                id,
                position: rank,
                ..TinyRole::default()
            };
            apply_role(&mut made, role);
            community.roles.push(made);
            if let Some(access) = community.access.as_mut() {
                access.rank += 1;
            }
            changed(community)
        }
        Request::TinyRoleUpdate {
            account,
            role_id,
            role,
        } if ours(account) => {
            if let Some(known) = community
                .roles
                .iter_mut()
                .find(|known| known.id == *role_id)
            {
                apply_role(known, role);
            }
            changed(community)
        }
        Request::TinyRoleDelete { account, role_id } if ours(account) => {
            community
                .roles
                .retain(|role| role.id != *role_id || role.default);
            for member in &mut community.members {
                member.roles.retain(|id| id != role_id);
            }
            changed(community)
        }
        Request::TinyRoleOrder { account, role_ids } if ours(account) => {
            let top = role_ids.len() as i32;
            for (ix, id) in role_ids.iter().enumerate() {
                if let Some(role) = community.roles.iter_mut().find(|role| role.id == *id) {
                    role.position = top - ix as i32;
                }
            }
            changed(community)
        }
        Request::TinyMemberOwner {
            account,
            user_id,
            owner,
        } if ours(account) => {
            if let Some(member) = community
                .members
                .iter_mut()
                .find(|member| member.user_id == *user_id)
            {
                member.owner = *owner;
            }
            if user_id == ME {
                if let Some(access) = community.access.as_mut() {
                    access.owner = *owner;
                }
            }
            changed(community)
        }
        Request::TinyUnban { account, user_id } if ours(account) => {
            community.bans.retain(|ban| ban.user_id != *user_id);
            changed(community)
        }
        Request::TinyRevoke { account, invite_id } if ours(account) => {
            community.invites.retain(|invite| invite.id != *invite_id);
            changed(community)
        }
        // Anything else asked of the demo server is taken and changes nothing.
        Request::TinyRole { account, .. }
        | Request::TinyRename { account, .. }
        | Request::TinyServerIcon { account, .. }
        | Request::TinyAvatar { account, .. }
            if ours(account) =>
        {
            Some(Response::Ok)
        }
        Request::TinyAudit { account, filter } if ours(account) => Some(Response::TinyAudit {
            audit: audit_page(&community.audit, filter),
        }),
        Request::TinyBots { account } if ours(account) => Some(Response::TinyBots { bots: demo_bots() }),
        Request::TinyBotCreate { account, name, scopes } if ours(account) => {
            let mut bots = bots_store();
            let bot = TinyBot {
                id: format!("bot-{}", bots.len() + 1),
                name: name.clone(),
                scopes: scopes.clone(),
                permissions: 0,
                created_at: from_now(0),
            };
            bots.push(bot.clone());
            Some(Response::TinyBotCreated { bot, token: "shown-once-token".to_owned() })
        }
        Request::TinyBotRevoke { account, bot_id } if ours(account) => {
            bots_store().retain(|bot| bot.id != *bot_id);
            Some(Response::Ok)
        }
        // `--seed-demo=role=owner`: Server Settings › Privacy, where only the password rules change.
        Request::TinySetupRead { account } if ours(account) => Some(Response::TinySetup { setup: demo_setup(community) }),
        Request::TinySetupApply { account, apply } if ours(account) => {
            let server = community.server.get_or_insert_default();
            server.password_rules = apply.password_rules.or(server.password_rules);
            let applied = TinySetupApplied { settings: server.clone(), ..TinySetupApplied::default() };
            changed(community);
            Some(Response::TinySetupApplied { applied })
        }
        Request::TinyPasskeysRead { account } if ours(account) => Some(Response::TinyPasskeys {
            passkeys: TinyPasskeys {
                passkeys: vec![
                    TinyPasskey {
                        id: "pk-laptop".into(),
                        label: "1Password".into(),
                        created_at: "2026-06-15T10:00:00Z".into(),
                        last_used_at: Some(from_now(-3)),
                        synced: true,
                        flagged: false,
                    },
                    TinyPasskey {
                        id: "pk-key".into(),
                        label: "YubiKey 5C".into(),
                        created_at: "2026-09-01T14:20:00Z".into(),
                        last_used_at: None,
                        synced: false,
                        flagged: true,
                    },
                ],
                recovery_codes_left: 7,
                username: Some("nightowl".to_owned()),
            },
        }),
        Request::TinyE2ee { account, ask } if ours(account) => match ask {
            protocol::E2eeAsk::Status => Some(Response::TinyE2ee { status: demo_e2ee_status() }),
            protocol::E2eeAsk::Link => Some(Response::TinyE2eeLink { link: None }),
            protocol::E2eeAsk::Person { user_id } => {
                match demo_e2ee_status().people.into_iter().find(|p| p.user_id == *user_id) {
                    Some(person) => Some(Response::TinyE2eePerson { person }),
                    None => Some(Response::Error {
                        code: protocol::ErrorCode::NotFound,
                        detail: "Nobody by that id.".into(),
                    }),
                }
            }
            _ => Some(Response::Ok),
        },
        _ => None,
    }
}

/// The setup outline as a server with built-in sign-in sends it to its owner, cut to the choice of
/// sign-in method.
fn demo_setup(community: &TinyCommunity) -> TinySetup {
    let server = community.server.clone().unwrap_or_default();
    let option = |id: &str, title: &str, effect: &str| TinyOption { id: id.into(), title: title.into(), effect: effect.into(), needs: Vec::new() };
    TinySetup {
        completed_at: server.setup_completed_at.clone(),
        current: server.posture(),
        choices: vec![TinyChoice {
            id: "sign_in_methods".into(),
            title: "How members sign in".into(),
            question: "Which sign-in methods should the server accept?".into(),
            relevant: true,
            options: vec![
                option("passkey", "Passkeys only", "Members sign in with a passkey and nothing else."),
                option("passkey_or_password", "Passkeys, or username and password", "Each member picks a passkey or a username and password when they join, and may have both."),
                option("password", "Username and password only", "Members sign in with a username and password, and passkeys stop working."),
            ],
        }],
        password_rules: server.password_rules,
        ..TinySetup::default()
    }
}

fn demo_e2ee_status() -> protocol::E2eeStatus {
    use protocol::{DeviceState, E2eeDevice, E2eePerson, E2eeStatus, Trust};
    let digits = |seed: u32| -> String {
        (0..60u32)
            .map(|n| char::from(b'0' + ((n * 7 + seed * 3 + n / 5) % 10) as u8))
            .collect()
    };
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
        device_id: "dev-desktop".into(),
        fingerprint: "3f9a 41c2 07be d815".into(),
        devices: vec![
            device("dev-desktop", "Robin's desktop", "3f9a 41c2 07be d815", true),
            device("dev-phone", "Robin's phone", "a17e 9c04 52fd 3b60", false),
        ],
        people: vec![
            E2eePerson {
                user_id: OWNER.into(),
                name: "Mara Okafor".into(),
                safety: digits(1),
                devices: vec![device("dev-mara", "Mara's laptop", "c4d2 8e11 f093 6a7b", false)],
                trust: Trust::Verified,
                identity_changed: false,
            },
            E2eePerson {
                user_id: DEV.into(),
                name: "Dev Patel".into(),
                safety: digits(4),
                devices: vec![device("dev-dev", "Dev's desktop", "7b30 e5a9 1d6c 0f42", false)],
                trust: Trust::Changed,
                identity_changed: true,
            },
        ],
        recovery_set: true,
        backup: true,
        linking: true,
        ..E2eeStatus::default()
    }
}

/// Look up a member's display name on the demo Tiny server.
pub(crate) fn member_name(user_id: &str) -> String {
    let page = PAGE.lock().unwrap_or_else(|p| p.into_inner());
    page.as_ref()
        .and_then(|c| c.members.iter().find(|m| m.user_id == user_id))
        .map(|m| m.display_name.clone())
        .unwrap_or_else(|| user_id.to_owned())
}

/// Snapshot the seats of a demo Tiny room (and whether the room exists).
pub(crate) fn room_seats(room_id: &str) -> Option<(String, Vec<TinySeat>, bool)> {
    let page = PAGE.lock().unwrap_or_else(|p| p.into_inner());
    let community = page.as_ref()?;
    let room = community.rooms.iter().find(|r| r.id == room_id)?;
    Some((room.name.clone(), room.participants.clone(), room.ptt_only))
}

/// Mutate a demo Tiny room's seats and announce `Change::Tiny`.
pub(crate) fn update_room_seats(hub: &Hub, room_id: &str, apply: impl FnOnce(&mut Vec<TinySeat>)) {
    let mut page = PAGE.lock().unwrap_or_else(|p| p.into_inner());
    let Some(community) = page.as_mut() else {
        return;
    };
    if let Some(room) = community.rooms.iter_mut().find(|r| r.id == room_id) {
        apply(&mut room.participants);
    }
    drop(page);
    hub.changed(Change::Tiny { account: account() });
}

/// Ensure `ME` sits only in `room_id` (or in no room when `room_id` is `None`), announcing `Change::Tiny`.
pub(crate) fn place_me_in_room(hub: &Hub, room_id: Option<&str>, muted: bool, deafened: bool, camera: bool, sharing: bool) {
    let mut page = PAGE.lock().unwrap_or_else(|p| p.into_inner());
    let Some(community) = page.as_mut() else {
        return;
    };
    for room in &mut community.rooms {
        room.participants.retain(|s| s.user_id != ME);
    }
    if let Some(target) = room_id {
        if let Some(room) = community.rooms.iter_mut().find(|r| r.id == target) {
            room.participants.push(TinySeat {
                muted,
                deafened,
                camera,
                sharing,
                ..seat(ME)
            });
        }
    }
    drop(page);
    hub.changed(Change::Tiny { account: account() });
}

fn code(role: &str) -> Response {
    Response::TinyCode {
        code: TinyCode {
            id: "inv-demo".to_owned(),
            token: "Nf3kQ8xLw2pZ7rT1".to_owned(),
            role: role.to_owned(),
            expires_at: from_now(7 * 24),
            origin: ORIGIN.to_owned(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_audit_pages_as_the_server_does() {
        let rows = audit_rows();
        let filter = |before, actor: Option<&str>, action: &str, limit| protocol::TinyAuditFilter {
            limit,
            before,
            actor: actor.map(str::to_owned),
            action: action.to_owned(),
        };
        let first = audit_page(&rows, &filter(None, None, "", 10));
        assert_eq!(first.len(), 10);
        let next = audit_page(&rows, &filter(first.last().map(|row| row.id), None, "", 10));
        assert!(next.iter().all(|row| row.id < first[9].id));
        assert!(audit_page(&rows, &filter(None, Some(DEV), "", 50))
            .iter()
            .all(|row| row.actor_id.as_deref() == Some(DEV)));
        assert!(audit_page(&rows, &filter(None, None, "role.", 50))
            .iter()
            .all(|row| row.action.starts_with("role.")));
    }

    /// The audit, joins and bans are placed from now, so each day group has rows whenever the
    /// demo is seeded; the ids still run 34 down to 1 as the server's paging needs.
    #[test]
    fn the_audit_spans_every_day_group_and_keeps_its_ids_descending() {
        let rows = audit_rows();
        assert_eq!(rows.iter().map(|row| row.id).collect::<Vec<_>>(), (1..=34).rev().collect::<Vec<_>>());
        let age_days = |row: &TinyAudit| {
            let at = protocol::tiny_unix(&row.created_at).expect("a server time");
            (crate::hub::now() - at) / 86_400
        };
        let ages: Vec<i64> = rows.iter().map(age_days).collect();
        assert!(ages.windows(2).all(|pair| pair[0] <= pair[1]), "older as the id falls: {ages:?}");
        assert!(ages.iter().any(|days| *days == 0), "today");
        assert!(ages.iter().any(|days| *days == 1), "yesterday");
        assert!(ages.iter().any(|days| (2..=6).contains(days)), "this week");
        assert!(ages.iter().any(|days| *days >= 7), "earlier");
    }

    #[test]
    fn a_role_is_understood_by_its_short_or_long_name() {
        assert_eq!(parse_role("mod"), Some("moderator"));
        assert_eq!(parse_role(" Moderator "), Some("moderator"));
        assert_eq!(parse_role("ADMIN"), Some("admin"));
        assert_eq!(parse_role("member"), Some("member"));
        assert_eq!(parse_role("owner"), Some("owner"));
        assert_eq!(parse_role("wizard"), None);
    }

    #[test]
    fn each_role_holds_what_it_should() {
        let (word, owner) = demo_access("owner");
        assert_eq!((word, owner.owner, owner.permissions), ("owner", true, TINY_ALL));
        let (word, admin) = demo_access("admin");
        assert_eq!((word, admin.owner, admin.roles), ("admin", false, vec![ADMIN.to_owned()]));
        let (word, moderator) = demo_access("moderator");
        assert_eq!(word, "member");
        assert_eq!(moderator.roles, vec![MODERATOR.to_owned()]);
        assert!(moderator.permissions & TINY_KICK_MEMBERS != 0 && moderator.permissions & TINY_ALL != TINY_ALL);
        let (_, member) = demo_access("member");
        assert_eq!(member.permissions & TINY_KICK_MEMBERS, 0);
        assert!(owner.rank > admin.rank && admin.rank > moderator.rank && moderator.rank > member.rank);
        assert!(row_rights("admin").pin && row_rights("moderator").delete_others);
        assert!(!row_rights("member").pin && !row_rights("member").delete_others);
    }

    #[test]
    fn an_unknown_role_is_refused_and_nothing_is_announced() {
        let hub = Hub::new(crate::store::Store::open(std::path::Path::new(":memory:")).unwrap());
        assert_eq!(set_demo_role(&hub, "wizard"), Err("Use /role member, mod, admin or owner."));
    }
}
