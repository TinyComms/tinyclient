//! The demo's Mattermost server: teams, channels, chats, threads and emoji examples.

use super::{Fallible, Listed, Seeder, Who};
use crate::store::{ConversationRow, SpaceRow};
use protocol::{
    AccountKey, ConversationKind, Group, GroupKind, Key, Network, Presence, Reaction, Relation,
    ThreadSummary,
};

const SPACE: &str = "server";
const FIELD_TEAM: &str = "field-team";
const PRODUCT_TEAM: &str = "product-team";
const DIRECTS: &str = "directs";
const EMOJI: &str = "emoji-shortcodes";
const TOWN: &str = "town-square";
const FIELD_NOTES: &str = "field-notes";
const PRODUCT_UPDATES: &str = "product-updates";
const RELEASE_PLANNING: &str = "release-planning";
const GROUP_DM: &str = "group-mara-dev";
const ME: &str = "mattermost-me";

pub fn account() -> AccountKey {
    AccountKey {
        network: Network::Mattermost,
        account: "emoji-lab.example".to_owned(),
    }
}

const PEOPLE: &[Listed] = &[
    (
        "Mara Okafor",
        "mara",
        Presence::Online,
        "Testing picker names",
        Relation::Contact,
    ),
    ("Dev Patel", "dev", Presence::Online, "", Relation::Contact),
    (
        "Ari Chen",
        "ari",
        Presence::Idle,
        "On a field visit",
        Relation::Contact,
    ),
    (
        "Noor Haddad",
        "noor",
        Presence::Offline,
        "",
        Relation::Contact,
    ),
];

fn channel(
    id: &str,
    title: &str,
    team: &str,
    position: i32,
    private: bool,
    topic: &str,
) -> ConversationRow {
    ConversationRow {
        space: Some(SPACE.to_owned()),
        group: Some(team.to_owned()),
        position,
        private,
        topic: topic.to_owned(),
        ..super::demo_row(id, ConversationKind::Channel, title)
    }
}

fn reacted(emoji: &str, count: u32, mine: bool, who: &[&Who]) -> Reaction {
    Reaction {
        emoji: emoji.to_owned(),
        count,
        mine,
        who: who.iter().map(|person| person.id.clone()).collect(),
        ..Reaction::default()
    }
}

pub fn seed(s: &mut Seeder) -> Fallible<Who> {
    let account = account();
    s.capabilities.push((account.clone(), crate::adapters::mattermost::capability_ceiling()));
    s.store.set_account(&account, "Mattermost Emoji Lab", ME)?;
    let me = Who {
        id: ME.to_owned(),
        name: "Robin Vale".to_owned(),
        avatar: Some(s.avatar(&account, "mattermost-avatar-me", "Robin Vale")?),
        bot: false,
        me: true,
    };
    s.myself(&account, &me)?;
    let cast = s.people(&account, "mm-user-", PEOPLE)?;

    s.store.replace_spaces(
        &account,
        &[SpaceRow {
            id: SPACE.to_owned(),
            name: "Mattermost Emoji Lab".to_owned(),
            icon: None,
            position: 0,
        }],
    )?;
    let groups = [
        Group::new(FIELD_TEAM, "Field Team", 0),
        Group::new(PRODUCT_TEAM, "Product Team", 1),
        Group {
            kind: GroupKind::Directs,
            ..Group::new(DIRECTS, "Direct messages", 2)
        },
    ];
    let channels = [
        channel(
            EMOJI,
            "Emoji shortcodes",
            FIELD_TEAM,
            0,
            false,
            "Compare Mattermost shortcode names with the picker and message renderer",
        ),
        channel(
            TOWN,
            "Town Square",
            FIELD_TEAM,
            1,
            false,
            "Team discussion, with a threaded planning post",
        ),
        channel(
            FIELD_NOTES,
            "Field notes",
            FIELD_TEAM,
            2,
            false,
            "Observations from this week's visits",
        ),
        channel(
            PRODUCT_UPDATES,
            "Product updates",
            PRODUCT_TEAM,
            3,
            false,
            "Announcements and release notes",
        ),
        channel(
            RELEASE_PLANNING,
            "Release planning",
            PRODUCT_TEAM,
            4,
            true,
            "Private coordination for the next release",
        ),
        ConversationRow {
            space: Some(SPACE.to_owned()),
            group: Some(DIRECTS.to_owned()),
            position: 5,
            peer: Some(cast[0].id.clone()),
            ..super::demo_row(
                cast[0].id.clone(),
                ConversationKind::Direct,
                cast[0].name.clone(),
            )
        },
        ConversationRow {
            space: Some(SPACE.to_owned()),
            group: Some(DIRECTS.to_owned()),
            position: 6,
            peer: Some(cast[1].id.clone()),
            ..super::demo_row(
                cast[1].id.clone(),
                ConversationKind::Direct,
                cast[1].name.clone(),
            )
        },
        ConversationRow {
            space: Some(SPACE.to_owned()),
            group: Some(DIRECTS.to_owned()),
            position: 7,
            ..super::demo_row(GROUP_DM, ConversationKind::Group, "Mara, Dev and Robin")
        },
    ];
    s.store
        .replace_tree(&Key::new(&account, SPACE), &groups, &channels)?;

    let emoji = Key::new(&account, EMOJI);
    let examples = s.script(&emoji, &cast, &me, &[
        (0, 8, "Mattermost's canonical name for 🌬️ is :wind_blowing_face:."),
        (1, 6, "Picker checks: 😌 :relaxed: · 🙁 :frowning_face: · 😮‍💨 :face_exhaling: · 😵‍💫 :face_with_spiral_eyes: · 🫠 :melting_face:."),
        (usize::MAX, 4, "Try the picker aliases here, then compare them in a reply."),
    ])?;
    let mut reaction_check = s.message(
        &account,
        &cast[0],
        3,
        "The relaxed and frowning aliases look right now.",
    );
    reaction_check.reactions = vec![
        reacted("😌", 2, true, &[&me, &cast[1]]),
        reacted("🙁", 1, false, &[&cast[2]]),
    ];
    s.post(&emoji, &reaction_check)?;
    s.counts(&emoji, 0, 0, examples.last().map(String::as_str))?;

    let town = Key::new(&account, TOWN);
    let mut root = s.message(
        &account,
        &cast[0],
        180,
        "Planning the next field visit — add your route notes in this thread.",
    );
    let thread = s.conversation(
        &account,
        ConversationRow {
            space: Some(SPACE.to_owned()),
            group: Some(FIELD_TEAM.to_owned()),
            parent: Some(town.id.clone()),
            root: Some(root.id.clone()),
            ..super::demo_row(
                "town-square-visit-thread",
                ConversationKind::Thread,
                "Next field visit",
            )
        },
    )?;
    s.script(
        &thread,
        &cast,
        &me,
        &[
            (
                1,
                165,
                "I'll take the north loop and bring the spare recorder.",
            ),
            (2, 155, "South trail is dry; I can meet you at the gate."),
            (usize::MAX, 145, "Great. I'll post the map after lunch."),
        ],
    )?;
    s.counts(&thread, 1, 0, None)?;
    root.thread = Some(ThreadSummary {
        id: thread.id.clone(),
        replies: 3,
        last: s.now - 145 * 60,
        participants: vec![
            Key::new(&account, cast[2].id.clone()),
            Key::new(&account, cast[1].id.clone()),
        ],
        unread: 1,
    });
    root.reactions = vec![
        reacted("👍", 2, true, &[&me, &cast[1]]),
        reacted("🗺️", 1, false, &[&cast[2]]),
    ];
    s.post(&town, &root)?;
    let town_lines = s.script(
        &town,
        &cast,
        &me,
        &[
            (3, 70, "The south gate is open again after the repairs."),
            (1, 25, "Thanks, that saves us the long detour."),
            (0, 8, "Route notes are in the thread above."),
        ],
    )?;
    s.counts(&town, 2, 0, Some(&town_lines[0]))?;

    let field_notes = Key::new(&account, FIELD_NOTES);
    let field_lines = s.script(
        &field_notes,
        &cast,
        &me,
        &[
            (
                2,
                600,
                "Found fresh tracks beside the creek. Photos are in the shared folder.",
            ),
            (3, 540, "I'll add the location to the survey map."),
        ],
    )?;
    s.counts(&field_notes, 0, 0, field_lines.last().map(String::as_str))?;

    let updates = Key::new(&account, PRODUCT_UPDATES);
    let update_lines = s.script(
        &updates,
        &cast,
        &me,
        &[
            (1, 720, "The new search filters are ready for review."),
            (
                usize::MAX,
                700,
                "I'll check the keyboard flow this afternoon.",
            ),
            (0, 690, "Thanks! I added the release notes to the doc."),
        ],
    )?;
    let mut announcement = s.message(
        &account,
        &cast[1],
        680,
        "Release candidate is ready for staging.",
    );
    announcement.reactions = vec![reacted("🎉", 3, true, &[&me, &cast[0], &cast[2]])];
    s.post(&updates, &announcement)?;
    s.counts(&updates, 0, 0, update_lines.last().map(String::as_str))?;

    let private = Key::new(&account, RELEASE_PLANNING);
    s.script(
        &private,
        &cast,
        &me,
        &[
            (
                0,
                90,
                "@Robin Vale can you review the rollback checklist before we announce the release?",
            ),
            (
                1,
                45,
                "I added the database step and a link to the runbook.",
            ),
        ],
    )?;
    s.counts(&private, 1, 1, None)?;

    let mara = Key::new(&account, cast[0].id.clone());
    let mara_lines = s.script(
        &mara,
        &cast,
        &me,
        &[
            (0, 320, "Do you still have the spare field recorder?"),
            (usize::MAX, 310, "Yes, I can bring it tomorrow."),
            (0, 12, "Perfect. I'll meet you by the north gate."),
        ],
    )?;
    s.counts(&mara, 2, 0, Some(&mara_lines[0]))?;

    let dev = Key::new(&account, cast[1].id.clone());
    let dev_lines = s.script(
        &dev,
        &cast,
        &me,
        &[
            (1, 400, "The picker search now finds face_exhaling too."),
            (
                usize::MAX,
                395,
                "Nice, I checked the aliases in the demo channel.",
            ),
        ],
    )?;
    s.counts(&dev, 0, 0, dev_lines.last().map(String::as_str))?;

    let group_dm = Key::new(&account, GROUP_DM);
    let group_lines = s.script(
        &group_dm,
        &cast,
        &me,
        &[
            (0, 210, "What time should we meet for the release review?"),
            (1, 200, "2:30 works for me."),
            (usize::MAX, 190, "Works here too. I'll bring the checklist."),
            (0, 10, "Great, see you both then."),
        ],
    )?;
    s.counts(&group_dm, 1, 0, Some(&group_lines[2]))?;

    Ok(me)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seeded() -> (tempfile::TempDir, crate::store::Store) {
        let dir = tempfile::tempdir().unwrap();
        let mut store = crate::store::Store::open(&dir.path().join("chat.sqlite")).unwrap();
        super::super::seed(&mut store, dir.path(), super::super::Mode::default()).unwrap();
        (dir, store)
    }

    #[test]
    fn demo_has_mattermost_shortcode_and_reaction_examples() {
        let (_dir, mut store) = seeded();
        let account = account();
        let channel = Key::new(&account, EMOJI);
        let page = store
            .messages(&channel, &protocol::Page::Newest, 10, crate::hub::now())
            .unwrap()
            .unwrap();
        let text: Vec<_> = page
            .messages
            .iter()
            .map(|message| message.text.as_str())
            .collect();
        assert!(text.iter().any(|line| line.contains(":wind_blowing_face:")));
        assert!(text
            .iter()
            .any(|line| line.contains(":relaxed:") && line.contains(":frowning_face:")));
        assert!(text.iter().any(|line| line.contains(":face_exhaling:")));
        assert!(text
            .iter()
            .any(|line| line.contains(":face_with_spiral_eyes:")));
        assert!(page.messages.iter().any(|message| message
            .reactions
            .iter()
            .any(|reaction| reaction.emoji == "😌")));
        assert!(page.messages.iter().any(|message| message
            .reactions
            .iter()
            .any(|reaction| reaction.emoji == "🙁")));
    }

    #[test]
    fn demo_covers_mattermost_channels_chats_unread_and_threads() {
        let (_dir, mut store) = seeded();
        let account = account();
        let tree = store
            .tree(&Key::new(&account, SPACE), 0, 100)
            .unwrap()
            .unwrap();
        let row = |id: &str| {
            tree.conversations
                .iter()
                .find(|row| row.key.id == id)
                .unwrap()
        };
        assert!(!row(EMOJI).private);
        assert!(!row(TOWN).private);
        assert!(row(RELEASE_PLANNING).private);
        assert_eq!(row(TOWN).unread, 2);
        assert_eq!(row("town-square-visit-thread").unread, 1);
        assert_eq!(row(FIELD_NOTES).unread, 0);
        assert_eq!(row(cast_id(0)).kind, ConversationKind::Direct);
        assert_eq!(row(GROUP_DM).kind, ConversationKind::Group);

        let town = Key::new(&account, TOWN);
        let page = store
            .messages(&town, &protocol::Page::Newest, 10, crate::hub::now())
            .unwrap()
            .unwrap();
        let root = page
            .messages
            .iter()
            .find(|message| message.thread.is_some())
            .unwrap();
        let thread = Key::new(&account, root.thread.as_ref().unwrap().id.clone());
        let replies = store
            .messages(&thread, &protocol::Page::Newest, 10, crate::hub::now())
            .unwrap()
            .unwrap();
        assert_eq!(replies.messages.len(), 3);
        assert_eq!(
            root.reactions
                .iter()
                .map(|reaction| reaction.emoji.as_str())
                .collect::<Vec<_>>(),
            ["👍", "🗺️"]
        );
    }

    fn cast_id(at: usize) -> &'static str {
        // These ids are stable because the seeded cast is fixed above.
        ["mm-user-001", "mm-user-002"][at]
    }
}
