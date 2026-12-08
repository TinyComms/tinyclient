//! The demo's Mattermost server, with a channel for checking emoji names and rendering.

use super::{Fallible, Listed, Seeder, Who};
use crate::store::{ConversationRow, SpaceRow};
use protocol::{AccountKey, ConversationKind, Group, Key, Network, Presence, Relation};

const SPACE: &str = "server";
const TEAM: &str = "emoji-lab";
const CHANNEL: &str = "emoji-shortcodes";
const ME: &str = "mattermost-me";

pub fn account() -> AccountKey {
    AccountKey { network: Network::Mattermost, account: "emoji-lab.example".to_owned() }
}

const PEOPLE: &[Listed] = &[
    ("Mara Okafor", "mara", Presence::Online, "Testing picker names", Relation::Contact),
    ("Dev Patel", "dev", Presence::Online, "", Relation::Contact),
];

pub fn seed(s: &mut Seeder) -> Fallible<Who> {
    let account = account();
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

    s.store.replace_spaces(&account, &[SpaceRow { id: SPACE.to_owned(), name: "Mattermost Emoji Lab".to_owned(), icon: None, position: 0 }])?;
    let group = Group::new(TEAM, "Emoji tests", 0);
    let channels = [ConversationRow {
        space: Some(SPACE.to_owned()),
        group: Some(TEAM.to_owned()),
        position: 0,
        topic: "Sample messages for comparing Mattermost emoji names and picker glyphs".to_owned(),
        ..super::demo_row(CHANNEL, ConversationKind::Channel, "Emoji shortcodes")
    }];
    s.store.replace_tree(&Key::new(&account, SPACE), &[group], &channels)?;

    let channel = Key::new(&account, CHANNEL);
    let lines = [
        (0, 8, "Mattermost's canonical name for 🌬️ is :wind_blowing_face:."),
        (1, 6, "Picker checks: 😌 :relaxed: · 🙁 :frowning_face: · 😮‍💨 :face_exhaling: · 😵‍💫 :face_with_spiral_eyes: · 🫠 :melting_face:."),
        (usize::MAX, 2, "Compare each glyph in the emoji picker, then try it in a reply."),
    ];
    s.script(&channel, &cast, &me, &lines)?;
    s.counts(&channel, 0, 0, None)?;
    Ok(me)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn demo_has_a_mattermost_channel_with_shortcode_examples() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = crate::store::Store::open(&dir.path().join("chat.sqlite")).unwrap();
        super::super::seed(&mut store, dir.path(), super::super::Mode::default()).unwrap();
        let account = account();
        let channel = Key::new(&account, CHANNEL);
        let page = store.messages(&channel, &protocol::Page::Newest, 10, crate::hub::now()).unwrap().unwrap();
        let text: Vec<_> = page.messages.iter().map(|message| message.text.as_str()).collect();
        assert!(text.iter().any(|line| line.contains(":wind_blowing_face:")));
        assert!(text.iter().any(|line| line.contains(":relaxed:") && line.contains(":frowning_face:")));
        assert!(text.iter().any(|line| line.contains(":face_exhaling:")));
        assert!(text.iter().any(|line| line.contains(":face_with_spiral_eyes:")));
    }
}
