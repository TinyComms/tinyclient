//! The demo's Fluxer account: one server with a category and a voice channel, and a direct chat.

use super::{Fallible, Listed, Seeder, Who};
use crate::store::{ConversationRow, SpaceRow};
use protocol::{AccountKey, CallSupport, ConversationKind, Group, Key, Network, Occupant, Occupants, Presence, Relation};

const SERVER: &str = "7000000000000001";
const COMMONS: &str = "7000000000000010";
const GENERAL: &str = "7000000000000011";
const REPAIRS: &str = "7000000000000012";
const NEWS: &str = "7000000000000013";
const WORKBENCH: &str = "7000000000000014";
const DIRECT: &str = "7000000000000020";
pub const ME: &str = "fluxer-me";

/// An instance someone runs, not the public one: an account is an instance and a user on it.
pub fn account() -> AccountKey {
    AccountKey { network: Network::Fluxer, account: "chat.tidepool.example:7000000000000100".to_owned() }
}

const PEOPLE: &[Listed] = &[
    ("Mara Okafor", "mara", Presence::Online, "Soldering", Relation::Friend),
    ("Dev Patel", "dev", Presence::Idle, "", Relation::Friend),
    ("Noor Haddad", "noor", Presence::Offline, "", Relation::None),
];

fn channel(id: &str, kind: ConversationKind, title: &str, position: i32, topic: &str) -> ConversationRow {
    ConversationRow {
        space: Some(SERVER.to_owned()),
        group: Some(COMMONS.to_owned()),
        position,
        topic: topic.to_owned(),
        ..super::demo_row(id, kind, title)
    }
}

pub fn seed(s: &mut Seeder) -> Fallible<Who> {
    let account = account();
    s.capabilities.push((account.clone(), crate::adapters::fluxer::capability_ceiling()));
    s.store.set_account(&account, "Robin Vale", ME)?;
    let me = Who {
        id: ME.to_owned(),
        name: "Robin Vale".to_owned(),
        avatar: Some(s.avatar(&account, "fluxer-avatar-me", "Robin Vale")?),
        bot: false,
        me: true,
    };
    s.myself(&account, &me)?;
    let cast = s.people(&account, "fluxer-user-", PEOPLE)?;

    s.store.replace_spaces(&account, &[SpaceRow { id: SERVER.to_owned(), name: "Tidepool Makers".to_owned(), icon: None, position: 0 }])?;
    s.store.replace_tree(
        &Key::new(&account, SERVER),
        &[Group::new(COMMONS, "Commons", 0)],
        &[
            channel(NEWS, ConversationKind::Announcement, "announcements", 0, ""),
            channel(GENERAL, ConversationKind::Channel, "general", 1, "Whatever is on your bench"),
            channel(REPAIRS, ConversationKind::Channel, "repairs", 2, "Broken things and how they were fixed"),
            ConversationRow { call: CallSupport::Native, ..channel(WORKBENCH, ConversationKind::Voice, "Workbench", 3, "") },
        ],
    )?;

    let news = Key::new(&account, NEWS);
    let told = s.script(&news, &cast, &me, &[(0, 1_500, "The workshop is open late on Thursday.")])?;
    s.counts(&news, 0, 0, told.last().map(String::as_str))?;

    let general = Key::new(&account, GENERAL);
    let lines = s.script(&general, &cast, &me, &[
        (0, 95, "The new shelf is up. **Please** label your boxes."),
        (usize::MAX, 80, "Mine are done."),
        (1, 20, "Who left a kettle in the drill cabinet?"),
    ])?;
    s.counts(&general, 1, 0, Some(&lines[1]))?;

    let repairs = Key::new(&account, REPAIRS);
    let fixed = s.script(&repairs, &cast, &me, &[
        (2, 400, "The lamp works again. It was the switch."),
        (usize::MAX, 390, "Nice, that lamp is older than me."),
    ])?;
    s.counts(&repairs, 0, 0, fixed.last().map(String::as_str))?;

    let direct = s.conversation(&account, ConversationRow {
        peer: Some(cast[0].id.clone()),
        call: CallSupport::Native,
        ..super::demo_row(DIRECT, ConversationKind::Direct, cast[0].name.clone())
    })?;
    let said = s.script(&direct, &cast, &me, &[
        (usize::MAX, 60, "Can I borrow the heat gun this weekend?"),
        (0, 6, "Sure, it's on the top shelf."),
    ])?;
    s.counts(&direct, 1, 0, Some(&said[0]))?;

    let seated = Occupant {
        person: Key::new(&account, cast[1].id.clone()),
        name: cast[1].name.clone(),
        avatar: None,
        muted: true,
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
    s.occupants.push((Key::new(&account, WORKBENCH), Occupants { people: vec![seated], total: 1, ..Default::default() }));
    Ok(me)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn demo_has_a_fluxer_server_with_a_voice_channel_and_a_direct_chat() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = crate::store::Store::open(&dir.path().join("chat.sqlite")).unwrap();
        super::super::seed(&mut store, dir.path(), super::super::Mode::default()).unwrap();
        let account = account();

        let tree = store.tree(&Key::new(&account, SERVER), 0, 100).unwrap().unwrap();
        let row = |id: &str| tree.conversations.iter().find(|row| row.key.id == id).unwrap();
        assert_eq!(tree.groups.len(), 1);
        assert_eq!(row(NEWS).kind, ConversationKind::Announcement);
        assert_eq!(row(GENERAL).unread, 1);
        assert_eq!((row(WORKBENCH).kind, row(WORKBENCH).call), (ConversationKind::Voice, CallSupport::Native));

        let direct = store.conversation(&Key::new(&account, DIRECT)).unwrap().unwrap();
        assert_eq!((direct.kind, direct.unread, direct.space), (ConversationKind::Direct, 1, None));
    }
}
