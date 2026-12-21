use super::*;
use notifier::Fake;
use protocol::settings::{account_scope, conversation_scope};

const NOW: i64 = 1_800_000_000;

#[test]
fn a_new_preview_stops_the_previous_one_and_none_stops_without_starting_audio() {
    use protocol::media_host::{spawn_with, Exit};
    static ACTIVE: Mutex<Option<Arc<Exit>>> = Mutex::new(None);
    let start = || {
        let spawned = spawn_with(|launch| {
            *ACTIVE.lock().unwrap() = Some(launch.exit);
            Ok(())
        }, &Command::new("mediad")).unwrap();
        Some(spawned.child)
    };
    let mut preview = None;
    replace_preview(&mut preview, "pebble", start);
    let first = ACTIVE.lock().unwrap().take().unwrap();
    replace_preview(&mut preview, "tap", start);
    let second = ACTIVE.lock().unwrap().take().unwrap();
    assert!(first.killed());
    assert!(!second.killed());
    replace_preview(&mut preview, "none", || panic!("silence must not open the speaker"));
    assert!(second.killed());
    assert!(preview.is_none());
}

fn key(network: Network, id: &str) -> Key {
    Key { network, account: "A1".into(), id: id.into() }
}

fn row(network: Network, id: &str, kind: ConversationKind, title: &str) -> Conversation {
    serde_json::from_value(serde_json::json!({
        "key": key(network, id),
        "kind": kind,
        "title": title,
        "space_title": if kind.is_direct() { "" } else { "Northwind" },
    }))
    .expect("a conversation")
}

fn dm() -> Conversation {
    row(Network::Slack, "D1", ConversationKind::Direct, "Ines Varga")
}

fn channel() -> Conversation {
    row(Network::Slack, "C1", ConversationKind::Channel, "platform")
}

fn message(from: &str, text: &str) -> Message {
    serde_json::from_value(serde_json::json!({ "id": format!("m-{text}"), "sender": { "id": "u1", "name": from }, "sent": NOW, "text": text }))
        .expect("a message")
}

fn mention(from: &str, text: &str) -> Message {
    Message { mentions_me: true, ..message(from, text) }
}

fn moment() -> Moment {
    Moment { now: NOW, minute: 12 * 60, ..Moment::default() }
}

/// `Notes` on a fake that asks no lock file: a test's result must not depend on whether a
/// person's installed tinyclient is locked while the tests run.
fn unlocked(fake: &Fake) -> Notes {
    Notes::asking(Box::new(fake.clone()), || false)
}

fn set(values: &mut Values, scope: &str, key: &str, value: &str) {
    assert!(settings::valid(scope, key, value), "{scope} {key} {value}");
    values.set(scope, key, Some(value.to_owned()));
}

fn posts(values: &Values, conversation: &Conversation, message: &Message, moment: &Moment) -> bool {
    decide(values, conversation, message, moment).is_some()
}

fn sound(values: &Values, conversation: &Conversation, message: &Message, moment: &Moment) -> Option<String> {
    decide(values, conversation, message, moment).and_then(|verdict| verdict.sound)
}

#[test]
fn by_default_direct_messages_and_mentions_notify_with_pebble_and_channel_chatter_does_not() {
    let values = Values::default();
    let now = moment();
    assert_eq!(sound(&values, &dm(), &message("Ines", "hi"), &now).as_deref(), Some("pebble"));
    assert!(!posts(&values, &channel(), &message("Tom", "lunch?"), &now));
    assert!(posts(&values, &channel(), &mention("Tom", "@me look"), &now));
    let group = row(Network::Slack, "G1", ConversationKind::Group, "Lisbon trip");
    assert!(posts(&values, &group, &message("Odile", "tickets"), &now));

    // Age-restricted channels never show message text in notification previews (#351).
    let nsfw = Conversation { age_restricted: true, ..channel() };
    let mut full = Values::default();
    set(&mut full, settings::GLOBAL, settings::PREVIEW, "full");
    let verdict = decide(&full, &nsfw, &mention("Tom", "@me secret"), &now).expect("still notifies");
    assert_eq!(verdict.preview, Preview::Sender);
    let mut none = Values::default();
    set(&mut none, settings::GLOBAL, settings::PREVIEW, "nothing");
    let verdict_none = decide(&none, &nsfw, &mention("Tom", "@me secret"), &now).expect("still notifies");
    assert_eq!(verdict_none.preview, Preview::Nothing);
}

#[test]
fn never_my_own_messages_history_at_connect_or_the_conversation_being_read() {
    let values = Values::default();
    let mine = Message { outgoing: true, ..message("Me", "sent from my phone") };
    assert!(!posts(&values, &dm(), &mine, &moment()));
    let old = Message { sent: NOW - STALE - 1, ..message("Ines", "from yesterday") };
    assert!(!posts(&values, &dm(), &old, &moment()));
    let deleted = Message { deleted: true, ..message("Ines", "oops") };
    assert!(!posts(&values, &dm(), &deleted, &moment()));
    // Open and focused: being read. Open but in the background: it notifies.
    let mut reading = moment();
    reading.watching = Watching { conversation: Some(dm().key), focused: true, ..Watching::default() };
    assert!(!posts(&values, &dm(), &message("Ines", "hi"), &reading));
    reading.watching.focused = false;
    assert!(posts(&values, &dm(), &message("Ines", "hi"), &reading));
}

#[test]
fn focus_on_another_conversation_gives_a_banner_without_a_sound() {
    let values = Values::default();
    let mut elsewhere = moment();
    elsewhere.watching = Watching { conversation: Some(channel().key), focused: true, ..Watching::default() };
    let verdict = decide(&values, &dm(), &message("Ines", "hi"), &elsewhere).expect("a banner");
    assert_eq!(verdict.sound, None);
}

#[test]
fn muted_hidden_requests_and_the_master_switch_never_notify() {
    let mut values = Values::default();
    let now = moment();
    let muted = Conversation { muted: true, ..dm() };
    assert!(!posts(&values, &muted, &mention("Ines", "hi"), &now));
    let hidden = Conversation { hidden: true, ..dm() };
    assert!(!posts(&values, &hidden, &message("Ines", "hi"), &now));
    let request = Conversation { special: Special::Request, ..dm() };
    assert!(!posts(&values, &request, &message("Stranger", "hi"), &now));
    set(&mut values, GLOBAL, settings::NOTIFY, "off");
    assert!(!posts(&values, &dm(), &mention("Ines", "hi"), &now));
}

#[test]
fn bots_and_the_archive_notify_only_for_mentions() {
    let values = Values::default();
    let now = moment();
    let bot = Conversation { bot: true, ..dm() };
    assert!(!posts(&values, &bot, &message("Deploy bot", "build green"), &now));
    assert!(posts(&values, &bot, &mention("Deploy bot", "@me approve"), &now));
    let archived = Conversation { archived: true, ..dm() };
    assert!(!posts(&values, &archived, &message("Ines", "hi"), &now));
}

#[test]
fn the_networks_own_login_code_chat_notifies_like_a_direct_message() {
    let values = Values::default();
    let now = moment();
    // Telegram's 777000: neither bot nor muted nor a request, so its code reaches the user.
    let service = Conversation { special: Special::Service, ..dm() };
    assert!(posts(&values, &service, &message("Telegram", "Login code: 24680. Do not give this code to anyone."), &now));
}

#[test]
fn all_messages_is_global_then_per_account_then_per_conversation() {
    let mut values = Values::default();
    let now = moment();
    let chatter = message("Tom", "lunch?");
    set(&mut values, GLOBAL, settings::NOTIFY_ABOUT, "all");
    assert!(posts(&values, &channel(), &chatter, &now));
    // The account says mentions only: its channels go quiet, its DMs still notify.
    let account = account_scope(&channel().key.account());
    set(&mut values, &account, settings::NOTIFY_ABOUT, "mentions");
    assert!(!posts(&values, &channel(), &chatter, &now) && posts(&values, &dm(), &message("Ines", "hi"), &now));
    // The conversation says all: it beats its account.
    let here = conversation_scope(&channel().key);
    set(&mut values, &here, settings::NOTIFY_ABOUT, "all");
    assert!(posts(&values, &channel(), &chatter, &now));
    // A DM set to mentions only means it.
    set(&mut values, &conversation_scope(&dm().key), settings::NOTIFY_ABOUT, "mentions");
    assert!(!posts(&values, &dm(), &message("Ines", "hi"), &now) && posts(&values, &dm(), &mention("Ines", "@me"), &now));
    // Off, for the account or the conversation, is nothing at all.
    set(&mut values, &here, settings::NOTIFY_ABOUT, "off");
    assert!(!posts(&values, &channel(), &mention("Tom", "@me"), &now));
    set(&mut values, &account, settings::NOTIFY_ABOUT, "off");
    assert!(!posts(&values, &row(Network::Slack, "C2", ConversationKind::Channel, "random"), &mention("Tom", "@me"), &now));
}

#[test]
fn the_level_chosen_on_the_network_stands_until_one_is_chosen_here() {
    let mut values = Values::default();
    let chatter = message("Tom", "lunch?");
    let on_network = |level| Moment { network_level: Some(level), ..moment() };
    assert!(posts(&values, &channel(), &chatter, &on_network(protocol::Notify::All)), "all new messages, as set on the network");
    assert!(!posts(&values, &channel(), &mention("Tom", "@me"), &on_network(protocol::Notify::Nothing)), "nothing, not even a mention");
    assert!(!posts(&values, &channel(), &chatter, &on_network(protocol::Notify::Mentions)));
    assert!(posts(&values, &channel(), &mention("Tom", "@me"), &on_network(protocol::Notify::Mentions)));
    // This device's own choice for the conversation comes first.
    set(&mut values, &conversation_scope(&channel().key), settings::NOTIFY_ABOUT, "mentions");
    assert!(!posts(&values, &channel(), &chatter, &on_network(protocol::Notify::All)));
    // So does its choice for the whole account, and the one for everything.
    for scope in [account_scope(&channel().key.account()), GLOBAL.to_owned()] {
        let mut values = Values::default();
        set(&mut values, &scope, settings::NOTIFY_ABOUT, "mentions");
        assert!(!posts(&values, &channel(), &chatter, &on_network(protocol::Notify::All)), "{scope}");
        set(&mut values, &scope, settings::NOTIFY_ABOUT, "all");
        assert!(posts(&values, &channel(), &chatter, &on_network(protocol::Notify::Nothing)), "{scope}");
    }
    // A thread is not its channel.
    let thread = row(Network::Slack, "C1:1.2", ConversationKind::Thread, "platform");
    assert!(!posts(&Values::default(), &thread, &chatter, &on_network(protocol::Notify::All)));
}

#[test]
fn each_kind_has_its_own_switch_and_tiny_servers_one_more() {
    let mut values = Values::default();
    let now = moment();
    set(&mut values, GLOBAL, settings::NOTIFY_DIRECT, "off");
    assert!(!posts(&values, &dm(), &message("Ines", "hi"), &now));
    let group = row(Network::Slack, "G1", ConversationKind::Group, "Lisbon trip");
    assert!(posts(&values, &group, &message("Odile", "tickets"), &now));
    set(&mut values, GLOBAL, settings::NOTIFY_GROUPS, "off");
    assert!(!posts(&values, &group, &message("Odile", "tickets"), &now));
    set(&mut values, GLOBAL, settings::NOTIFY_MENTIONS, "off");
    assert!(!posts(&values, &channel(), &mention("Tom", "@me"), &now));

    let values = Values::default();
    let room = row(Network::Tiny, "R1", ConversationKind::Channel, "lobby");
    assert!(posts(&values, &room, &mention("Kai", "@me"), &now));
    let mut values = Values::default();
    set(&mut values, GLOBAL, settings::NOTIFY_TINY, "off");
    assert!(!posts(&values, &room, &mention("Kai", "@me"), &now));
    // A direct message on a Tiny server is a direct message.
    assert!(posts(&values, &row(Network::Tiny, "D9", ConversationKind::Direct, "Kai"), &message("Kai", "hi"), &now));
}

#[test]
fn quiet_hours_cross_midnight_and_a_pause_holds_until_its_time() {
    assert!(in_window(22 * 60, 8 * 60, 23 * 60) && in_window(22 * 60, 8 * 60, 7 * 60 + 59));
    assert!(!in_window(22 * 60, 8 * 60, 8 * 60) && !in_window(22 * 60, 8 * 60, 12 * 60));
    assert!(in_window(9 * 60, 17 * 60, 9 * 60) && !in_window(9 * 60, 17 * 60, 17 * 60));
    assert!(!in_window(600, 600, 600), "an empty window holds nothing");

    let mut values = Values::default();
    let hi = message("Ines", "hi");
    set(&mut values, GLOBAL, settings::QUIET_HOURS, "on");
    let night = Moment { minute: 23 * 60, ..moment() };
    assert!(!posts(&values, &dm(), &hi, &night) && posts(&values, &dm(), &hi, &moment()));

    let mut values = Values::default();
    set(&mut values, GLOBAL, settings::PAUSED_UNTIL, &(NOW + 3_600).to_string());
    assert!(!posts(&values, &dm(), &hi, &moment()));
    let later = Message { sent: NOW + 3_600, ..hi.clone() };
    assert!(posts(&values, &dm(), &later, &Moment { now: NOW + 3_600, ..moment() }));
    set(&mut values, GLOBAL, settings::PAUSED_UNTIL, "resume");
    assert!(!posts(&values, &dm(), &hi, &moment()));
}

#[test]
fn the_systems_do_not_disturb_keeps_the_banner_and_drops_our_own_sound_and_ring() {
    let values = Values::default();
    let quiet = Moment { os_quiet: true, ..moment() };
    assert_eq!(decide(&values, &dm(), &message("Ines", "hi"), &quiet).map(|v| v.sound), Some(None));
    let ring = decide_ring(&values, &key(Network::Discord, "D7"), &quiet).expect("the banner is still posted");
    assert!(ring.banner && ring.sound.is_none());
}

#[test]
fn the_networks_own_do_not_disturb_is_followed() {
    let values = Values::default();
    assert!(!posts(&values, &dm(), &message("Ines", "hi"), &Moment { dnd: true, ..moment() }));
    assert!(!posts(&values, &channel(), &mention("Tom", "@me look"), &Moment { dnd: true, ..moment() }));
    assert!(posts(&values, &channel(), &mention("Tom", "@me look"), &Moment { dnd: false, ..moment() }));
}

#[test]
fn in_a_call_banners_are_silent_unless_asked_and_can_be_off() {
    let mut values = Values::default();
    let hi = message("Ines", "hi");
    let calling = Moment { in_call: true, ..moment() };
    assert_eq!(decide(&values, &dm(), &hi, &calling).map(|v| v.sound), Some(None));
    set(&mut values, GLOBAL, settings::IN_CALL, "sounds");
    assert_eq!(sound(&values, &dm(), &hi, &calling).as_deref(), Some("pebble"));
    set(&mut values, GLOBAL, settings::IN_CALL, "nothing");
    assert!(!posts(&values, &dm(), &hi, &calling));
}

#[test]
fn sounds_follow_play_sounds_and_the_picks_from_conversation_to_account_to_global() {
    let mut values = Values::default();
    let now = moment();
    let at_me = mention("Tom", "@me");
    assert_eq!(sound(&values, &channel(), &at_me, &now).as_deref(), Some("pebble"), "same as messages");
    set(&mut values, GLOBAL, settings::MENTION_SOUND, "glass");
    assert_eq!(sound(&values, &channel(), &at_me, &now).as_deref(), Some("glass"));
    assert_eq!(sound(&values, &dm(), &message("Ines", "hi"), &now).as_deref(), Some("pebble"));
    set(&mut values, &account_scope(&dm().key.account()), settings::SOUND, "tap");
    assert_eq!(sound(&values, &dm(), &message("Ines", "hi"), &now).as_deref(), Some("tap"));
    set(&mut values, &conversation_scope(&dm().key), settings::SOUND, "chime");
    assert_eq!(sound(&values, &dm(), &message("Ines", "hi"), &now).as_deref(), Some("chime"));
    set(&mut values, &conversation_scope(&dm().key), settings::SOUND, "none");
    assert_eq!(decide(&values, &dm(), &message("Ines", "hi"), &now).map(|v| v.sound), Some(None));
    set(&mut values, GLOBAL, settings::SOUNDS, "off");
    assert_eq!(decide(&values, &channel(), &at_me, &now).map(|v| v.sound), Some(None));
}

#[test]
fn a_sound_is_not_repeated_within_ten_seconds_here_or_three_anywhere() {
    let values = Values::default();
    let hi = message("Ines", "hi");
    assert_eq!(decide(&values, &dm(), &hi, &Moment { sounded_here: true, ..moment() }).map(|v| v.sound), Some(None));
    assert_eq!(decide(&values, &dm(), &hi, &Moment { sounded_any: true, ..moment() }).map(|v| v.sound), Some(None));

    let fake = Fake::default();
    let mut notes = unlocked(&fake);
    let verdict = decide(&values, &dm(), &hi, &moment()).unwrap();
    let start = Instant::now();
    assert_eq!(notes.message(&dm(), &hi, &verdict, start).as_deref(), ours("pebble"));
    assert_eq!(notes.quiet(&dm().key, start + Duration::from_secs(2)), (true, true));
    assert_eq!(notes.quiet(&channel().key, start + Duration::from_secs(4)), (false, false));
    assert_eq!(notes.quiet(&dm().key, start + Duration::from_secs(9)), (true, false));
    assert_eq!(notes.quiet(&dm().key, start + Duration::from_secs(11)), (false, false));
}

#[test]
fn the_preview_is_what_the_settings_allow_and_less_on_a_locked_screen() {
    let mut values = Values::default();
    // Out of the box a notification names the sender and carries no text, locked or not.
    assert_eq!(decide(&values, &dm(), &message("Ines", "hi"), &moment()).unwrap().preview, Preview::Sender);
    assert_eq!(decide(&values, &dm(), &message("Ines", "hi"), &Moment { locked: true, ..moment() }).unwrap().preview, Preview::Sender);
    // A person who wants the text has to ask for it, and gets it.
    set(&mut values, GLOBAL, settings::PREVIEW, "full");
    assert_eq!(decide(&values, &dm(), &message("Ines", "hi"), &moment()).unwrap().preview, Preview::Full);
    assert_eq!(decide(&values, &dm(), &message("Ines", "hi"), &Moment { locked: true, ..moment() }).unwrap().preview, Preview::Sender, "the lock screen stays on its own setting");
    set(&mut values, GLOBAL, settings::PREVIEW_LOCKED, "nothing");
    assert_eq!(decide(&values, &dm(), &message("Ines", "hi"), &Moment { locked: true, ..moment() }).unwrap().preview, Preview::Nothing);
    set(&mut values, GLOBAL, settings::PREVIEW, "nothing");
    assert_eq!(decide(&values, &dm(), &message("Ines", "hi"), &moment()).unwrap().preview, Preview::Nothing);
}

#[test]
fn a_preview_word_nobody_can_read_is_never_more_than_the_sender() {
    assert_eq!(Preview::of("full"), Preview::Full);
    assert_eq!(Preview::of("sender"), Preview::Sender);
    assert_eq!(Preview::of("nothing"), Preview::Nothing);
    assert_eq!(Preview::of("everything"), Preview::Sender, "unknown text shows the least that is still useful, not the most");
}
fn post(notes: &mut Notes, conversation: &Conversation, message: &Message, preview: Preview) {
    let verdict = Verdict { banner: true, sound: None, preview, mention: message.mentions_me };
    notes.message(conversation, message, &verdict, Instant::now());
}

#[test]
fn one_notification_per_conversation_with_its_newest_three_lines() {
    let fake = Fake::default();
    let mut notes = unlocked(&fake);
    let id = note_id(&dm().key);
    post(&mut notes, &dm(), &message("Ines Varga", "are we on"), Preview::Full);
    {
        let log = fake.log();
        let shown = &log.shown[&id];
        assert_eq!((shown.title.as_str(), shown.subtitle.as_str(), shown.body.as_str()), ("Ines Varga", "", "are we on"));
        assert_eq!((shown.kind, shown.reply_hint.as_str()), (Kind::Message, "Reply to Ines"));
    }
    for text in ["for 3", "at the cafe", "bring the slides"] {
        post(&mut notes, &dm(), &message("Ines Varga", text), Preview::Full);
    }
    assert_eq!(fake.log().shown[&id].body, "for 3\nat the cafe\nbring the slides");
    assert_eq!(fake.log().shown.len(), 1, "replaced in place");
    // Several senders: each line says who.
    post(&mut notes, &channel(), &mention("Tom Brandt", "@me deploy?"), Preview::Full);
    post(&mut notes, &channel(), &mention("Odile Ferrand", "+1"), Preview::Full);
    let channel_id = note_id(&channel().key);
    let shown = fake.log().shown[&channel_id].clone();
    assert_eq!((shown.title.as_str(), shown.subtitle.as_str()), ("Odile Ferrand", "#platform · Northwind"));
    assert_eq!(shown.body, "Tom Brandt: @me deploy?\nOdile Ferrand: +1");
    assert_eq!(notes.conversation(&channel_id), Some(&channel().key));
}

#[test]
fn a_read_only_group_is_posted_without_a_reply() {
    let fake = Fake::default();
    let mut notes = unlocked(&fake);
    let mut group = row(Network::Telegram, "c9", ConversationKind::Group, "/g/'s Tech Memes Chat");
    group.read_only = true;
    post(&mut notes, &group, &message("Graw", "emacs"), Preview::Full);
    let shown = &fake.log().shown[&note_id(&group.key)];
    assert_eq!(shown.subtitle, "/g/'s Tech Memes Chat");
    assert!(shown.reply_hint.is_empty(), "reply hint was {}", shown.reply_hint);
    assert_eq!(shown.kind, Kind::ReadOnly);
}

#[test]
fn sender_only_and_nothing_keep_the_text_off_the_screen() {
    let fake = Fake::default();
    let mut notes = unlocked(&fake);
    post(&mut notes, &channel(), &mention("Tom Brandt", "the password is hunter2"), Preview::Sender);
    let shown = fake.log().shown[&note_id(&channel().key)].clone();
    assert_eq!((shown.title.as_str(), shown.body.as_str()), ("Tom Brandt", "New mention"));
    post(&mut notes, &dm(), &message("Ines Varga", "secret"), Preview::Nothing);
    let shown = fake.log().shown[&note_id(&dm().key)].clone();
    assert_eq!((shown.title.as_str(), shown.subtitle.as_str(), shown.body.as_str()), ("Slack", "", "New message"));
    assert!(fake.log().posted.iter().all(|note| !note.body.contains("hunter2") && !note.body.contains("secret")));
}

#[test]
fn reading_the_conversation_anywhere_withdraws_it_and_starts_its_lines_over() {
    let fake = Fake::default();
    let mut notes = unlocked(&fake);
    post(&mut notes, &dm(), &message("Ines Varga", "one"), Preview::Full);
    assert!(notes.has(&dm().key));
    notes.read(&dm().key);
    notes.read(&dm().key);
    assert_eq!(fake.log().withdrawn, [note_id(&dm().key)]);
    assert!(!notes.has(&dm().key) && notes.conversation(&note_id(&dm().key)).is_none());
    post(&mut notes, &dm(), &message("Ines Varga", "two"), Preview::Full);
    assert_eq!(fake.log().shown[&note_id(&dm().key)].body, "two");
}

#[test]
fn a_refused_notification_plays_no_sound() {
    let fake = Fake::default();
    fake.log().refuse = Some("turned off".into());
    let mut notes = unlocked(&fake);
    let verdict = Verdict { banner: true, sound: Some("pebble".into()), preview: Preview::Full, mention: false };
    assert_eq!(notes.message(&dm(), &message("Ines", "hi"), &verdict, Instant::now()), None);
    assert!(!notes.test(&Values::default(), false).0);
}

#[test]
fn otp_notification_offers_copy_only_when_previews_are_shown() {
    let fake = Fake::default();
    let mut notes = unlocked(&fake);
    let otp = message("Bank", "Your verification code is 482910.");
    let full = Verdict { banner: true, sound: None, preview: Preview::Full, mention: false };
    notes.message(&dm(), &otp, &full, Instant::now());
    let id = note_id(&dm().key);
    assert_eq!(fake.log().shown[&id].copy_code.as_deref(), Some("482910"));
    assert_eq!(notes.code(&id), Some("482910"));

    // Hidden previews: neither the body nor copy_code exposes the code.
    let hidden = Verdict { banner: true, sound: None, preview: Preview::Sender, mention: false };
    notes.message(&dm(), &otp, &hidden, Instant::now());
    assert_eq!(fake.log().shown[&id].copy_code, None);
    assert!(!fake.log().shown[&id].body.contains("482910"));
    assert_eq!(notes.code(&id), None);

    let nothing = Verdict { banner: true, sound: None, preview: Preview::Nothing, mention: false };
    notes.message(&dm(), &otp, &nothing, Instant::now());
    assert_eq!(fake.log().shown[&id].copy_code, None);
    assert!(!fake.log().shown[&id].body.contains("482910"));
}

fn ringing(conversation: &Key, from: &str) -> Call {
    serde_json::from_value(serde_json::json!({
        "conversation": conversation,
        "state": "ringing_in",
        "from": from,
        "participants": [],
        "muted": false,
        "deafened": false,
        "joined": 0,
        "engine_linked": false,
        "video": [],
    }))
    .expect("a call")
}

#[test]
fn a_ring_follows_incoming_calls_and_quiet_time_lets_it_through_by_default() {
    let mut values = Values::default();
    let room = key(Network::Discord, "D7");
    assert_eq!(decide_ring(&values, &room, &moment()).and_then(|v| v.sound).as_deref(), Some("soft_ring"));
    let paused = Moment { now: NOW, ..moment() };
    set(&mut values, GLOBAL, settings::PAUSED_UNTIL, "resume");
    assert!(decide_ring(&values, &room, &paused).is_some(), "N9 is on");
    set(&mut values, GLOBAL, settings::CALLS_THROUGH, "off");
    assert!(decide_ring(&values, &room, &paused).is_none());

    let mut values = Values::default();
    set(&mut values, GLOBAL, settings::CALLS, "silent");
    assert_eq!(decide_ring(&values, &room, &moment()).map(|v| v.sound), Some(None));
    set(&mut values, GLOBAL, settings::CALLS, "off");
    assert!(decide_ring(&values, &room, &moment()).is_none());

    let mut values = Values::default();
    set(&mut values, GLOBAL, settings::SOUNDS, "off");
    assert_eq!(decide_ring(&values, &room, &moment()).map(|v| v.sound), Some(None));
    let values = Values::default();
    // The window has focus: its own card shows the call, so no banner, but it is heard.
    let focused = Moment { watching: Watching { focused: true, ..Watching::default() }, ..moment() };
    let verdict = decide_ring(&values, &room, &focused).unwrap();
    assert!(!verdict.banner && verdict.sound.is_some());
}

#[test]
fn a_tiny_direct_rings_when_server_notifications_are_off() {
    let mut values = Values::default();
    set(&mut values, GLOBAL, settings::NOTIFY_TINY, "off");
    let room = key(Network::Tiny, "R1");
    assert!(decide_ring(&values, &room, &moment()).is_none());
    assert!(decide_ring_in(&values, &room, &moment(), true).is_some());
}

#[test]
fn tiny_channel_local_notify_levels_and_muted_direct_ring() {
    let mut values = Values::default();
    let now = moment();
    let chan = row(Network::Tiny, "C1", ConversationKind::Channel, "general");
    let chan_scope = conversation_scope(&chan.key);

    // Off: posts nothing, even mentions.
    set(&mut values, &chan_scope, settings::NOTIFY_ABOUT, "off");
    assert!(!posts(&values, &chan, &message("Kai", "hello"), &now));
    assert!(!posts(&values, &chan, &mention("Kai", "@me hi"), &now));

    // Mentions: posts mentions, not plain messages.
    set(&mut values, &chan_scope, settings::NOTIFY_ABOUT, "mentions");
    assert!(!posts(&values, &chan, &message("Kai", "hello"), &now));
    assert!(posts(&values, &chan, &mention("Kai", "@me hi"), &now));

    // All: posts plain messages too.
    set(&mut values, &chan_scope, settings::NOTIFY_ABOUT, "all");
    assert!(posts(&values, &chan, &message("Kai", "hello"), &now));

    // A muted Tiny direct silences message notifications, but still rings for a call.
    let direct = row(Network::Tiny, "D1", ConversationKind::Direct, "Bea");
    let direct_scope = conversation_scope(&direct.key);
    set(&mut values, &direct_scope, settings::NOTIFY_ABOUT, "off");
    assert!(!posts(&values, &direct, &message("Bea", "ping"), &now));
    assert!(decide_ring_in(&values, &direct.key, &now, true).is_some());
}

#[test]
fn a_waiting_ring_notification_opens_the_ui_for_confirmation() {
    let fake = Fake::default();
    let mut notes = unlocked(&fake);
    let room = key(Network::Tiny, "direct");
    let call = ringing(&room, "Bea");
    let verdict = || decide_ring_in(&Values::default(), &room, &moment(), true);
    notes.call_while_busy(Some(&call), verdict(), "", "Tiny server", true);
    let id = ring_id(&room);
    assert_eq!(fake.log().shown[&id].kind, Kind::Plain,
        "a waiting banner must open the app, not advertise an Accept action that cannot confirm leaving");
    assert_eq!(notes.conversation(&id), Some(&room));
    // Once the other call ends, the same ring may offer direct accept/decline.
    notes.call_while_busy(Some(&call), verdict(), "", "Tiny server", false);
    assert_eq!(fake.log().shown[&id].kind, Kind::Call);
    // Starting another call while it still rings must remove those actions again.
    notes.call_while_busy(Some(&call), verdict(), "", "Tiny server", true);
    assert_eq!(fake.log().shown[&id].kind, Kind::Plain);
}

#[test]
fn a_ring_is_posted_once_with_accept_and_decline_and_withdrawn_when_it_stops() {
    let fake = Fake::default();
    let mut notes = unlocked(&fake);
    let room = key(Network::Discord, "D7");
    let call = ringing(&room, "Ines Varga");
    let verdict = || decide_ring(&Values::default(), &room, &moment());
    assert_eq!(notes.call(Some(&call), verdict(), "", "Discord").as_deref(), ours("soft_ring"));
    assert_eq!(notes.call(Some(&call), verdict(), "", "Discord"), None, "the same ring");
    let shown: Vec<Note> = fake.log().shown.values().cloned().collect();
    assert_eq!(shown.len(), 1);
    assert_eq!((shown[0].title.as_str(), shown[0].subtitle.as_str(), shown[0].kind), ("Ines Varga", "Discord · Incoming call", Kind::Call));
    let id = shown[0].id.clone();
    assert_eq!(notes.conversation(&id), Some(&room));
    // Answered elsewhere, declined, or the caller gave up: withdrawn, and the ring stops.
    assert_eq!(notes.call(None, None, "", "").as_deref(), Some(""));
    assert!(fake.log().shown.is_empty() && notes.conversation(&id).is_none());
    assert_eq!(notes.call(None, None, "", ""), None);
}

#[test]
fn a_call_answered_on_the_phone_posts_one_action_and_a_newer_ring_takes_the_slot() {
    let fake = Fake::default();
    let mut notes = unlocked(&fake);
    let room = key(Network::Signal, "b2b2");
    let verdict = |room| decide_ring(&Values::default(), room, &moment());
    assert_eq!(notes.phone_ring(&room, "Grace Ombra", verdict(&room), "", "Signal").as_deref(), ours("soft_ring"));
    let id = ring_id(&room);
    let shown = fake.log().shown[&id].clone();
    assert_eq!((shown.title.as_str(), shown.subtitle.as_str(), shown.kind), ("Grace Ombra", "Signal · Incoming call", Kind::CallOnPhone));
    assert_eq!(notes.conversation(&id), Some(&room));
    // A newer offer takes the one ring: the note that was showing goes with it.
    let other = key(Network::Signal, "c3c3");
    assert_eq!(notes.phone_ring(&other, "Alan Trend", verdict(&other), "", "Signal").as_deref(), ours("soft_ring"));
    assert!(fake.log().shown.get(&id).is_none(), "the newer ring withdraws the note it replaces");
    assert_eq!(notes.conversation(&ring_id(&other)), Some(&other));
    // The displaced call's hangup finds nothing of its own: the newer ring still stands.
    assert_eq!(notes.phone_ring_stopped(&room), None);
    assert_eq!(notes.conversation(&ring_id(&other)), Some(&other));
    // The newer caller gave up: withdrawn, and the ring sound stops.
    assert_eq!(notes.phone_ring_stopped(&other).as_deref(), Some(""));
    assert!(fake.log().shown.is_empty() && notes.conversation(&ring_id(&other)).is_none());
    assert_eq!(notes.phone_ring_stopped(&other), None);
    // A call whose rules are off (calls off) is not shown at all.
    let mut values = Values::default();
    set(&mut values, GLOBAL, settings::CALLS, "off");
    assert_eq!(notes.phone_ring(&room, "Grace Ombra", decide_ring_in(&values, &room, &moment(), true), "", "Signal"), None);
    assert!(fake.log().shown.is_empty());
}

#[test]
fn the_test_notification_uses_the_preview_and_the_message_sound() {
    let fake = Fake::default();
    let mut notes = unlocked(&fake);
    let (posted, detail, sound) = notes.test(&Values::default(), false);
    assert!(posted && detail.is_empty());
    assert_eq!(sound.as_deref(), if notifier::SYSTEM_PLAYS_SOUND { None } else { Some("pebble") });
    assert_eq!(fake.log().shown["test"].body, "New message", "the default preview carries no text");
    let mut full = Values::default();
    set(&mut full, GLOBAL, settings::PREVIEW, "full");
    notes.test(&full, false);
    assert_eq!(fake.log().shown["test"].body, "This is how messages will look and sound.");
    let mut values = Values::default();
    set(&mut values, GLOBAL, settings::PREVIEW, "nothing");
    set(&mut values, GLOBAL, settings::SOUNDS, "off");
    let (_, _, sound) = notes.test(&values, false);
    assert_eq!((fake.log().shown["test"].body.as_str(), sound), ("New message", None));
}

#[test]
fn the_bundled_files_are_named_as_the_bundle_carries_them() {
    assert_eq!(sound_file("pebble").as_deref(), Some("tinyclient-pebble"));
    assert_eq!(sound_file("soft_ring").as_deref(), Some("tinyclient-soft-ring"));
    assert_eq!(sound_file("none"), None);
    let minute = local_minute(NOW);
    assert!(minute < 24 * 60);
}

/// The sound chatd plays itself: none where the system plays the notification's own (macOS).
fn ours(sound: &str) -> Option<&str> {
    (!notifier::SYSTEM_PLAYS_SOUND).then_some(sound)
}

#[test]
fn a_ring_back_plays_while_i_call_and_stops_when_the_settings_or_the_call_do() {
    let values = Values::default();
    assert_eq!(ringback_word(&values).as_deref(), Some("ringback"), "dedicated outgoing call tone on by default");
    let mut off = Values::default();
    set(&mut off, GLOBAL, settings::RINGBACK, "off");
    assert_eq!(ringback_word(&off), None, "S14 off is silence");
    let mut quiet = Values::default();
    set(&mut quiet, GLOBAL, settings::SOUNDS, "off");
    assert_eq!(ringback_word(&quiet), None, "S1 off silences the ring back too");
    let mut silent_ring = Values::default();
    set(&mut silent_ring, GLOBAL, settings::RING_SOUND, "none");
    assert_eq!(ringback_word(&silent_ring), None, "a ring of None rings back as nothing");
    let mut chosen = Values::default();
    set(&mut chosen, GLOBAL, settings::RING_SOUND, "classic_ring");
    assert_eq!(ringback_word(&chosen).as_deref(), Some("ringback"), "built-in rings still use the dedicated outgoing ringback");
    let mut custom = Values::default();
    set(&mut custom, GLOBAL, settings::RING_SOUND, "custom:0123456789abcdef");
    assert_eq!(ringback_word(&custom).as_deref(), Some("custom:0123456789abcdef"), "a custom ringtone rings back as itself");
}

#[test]
fn a_sound_with_no_file_of_its_own_is_played_by_chatd_on_every_platform() {
    // The seven shipped files ride a macOS notification. Anything added since, and any file
    // the user brought, has no name the system knows, so chatd plays it itself.
    assert_eq!(system_plays("pebble"), notifier::SYSTEM_PLAYS_SOUND);
    assert_eq!(system_plays("soft_ring"), notifier::SYSTEM_PLAYS_SOUND);
    assert!(!system_plays("marimba") && !system_plays("bell") && !system_plays("ripple"));
    assert!(!system_plays("custom:0123456789abcdef"));
    assert_eq!(sound_file("ripple"), None);
}

#[test]
fn a_ring_with_the_window_in_focus_is_still_heard() {
    // Its own card shows it, so no banner is posted. On macOS that would also mean no sound,
    // and an incoming call in front of me would be silent.
    let fake = Fake::default();
    let mut notes = unlocked(&fake);
    let call = ringing(&key(Network::Slack, "D1"), "Ines Varga");
    let values = Values::default();
    let mut focused = moment();
    focused.watching.focused = true;
    let verdict = decide_ring(&values, &call.conversation, &focused).expect("a ring");
    assert!(!verdict.banner);
    assert_eq!(notes.call(Some(&call), Some(verdict), "", "Slack"), Some("soft_ring".to_owned()));
    assert!(fake.log().shown.is_empty(), "the card is all the window shows");
}

#[test]
fn an_app_lock_names_the_message_and_refuses_the_reply() {
    let (title, subtitle, body, reply) = redact_for_app_lock("Ines".into(), "Tiny".into(), "the plan".into(), true, true);
    assert_eq!(title, "New message");
    assert!(subtitle.is_empty() && body.is_empty() && !reply);
    let (title, subtitle, body, reply) = redact_for_app_lock("Ines".into(), "Tiny".into(), "the plan".into(), true, false);
    assert_eq!((title, subtitle, body, reply), ("Ines".into(), "Tiny".into(), "the plan".into(), true));
}

#[test]
fn a_message_under_the_app_lock_says_new_message_offers_no_reply_and_no_code() {
    let bank = row(Network::Slack, "D9", ConversationKind::Direct, "Bank");
    let otp = message("Bank", "Your verification code is 482910.");
    let full = Verdict { banner: true, sound: None, preview: Preview::Full, mention: false };
    let id = note_id(&bank.key);

    // The window's lock is held, and the settings would show the whole text.
    let fake = Fake::default();
    let mut notes = Notes::asking(Box::new(fake.clone()), || true);
    notes.message(&bank, &otp, &full, Instant::now());
    {
        let log = fake.log();
        let shown = &log.shown[&id];
        assert_eq!((shown.title.as_str(), shown.subtitle.as_str(), shown.body.as_str()), ("New message", "", ""), "a message under the lock names the message");
        assert_eq!((shown.kind, shown.reply_hint.as_str()), (Kind::ReadOnly, ""), "a message under the lock offers no reply");
        assert_eq!(shown.copy_code.as_deref(), None, "the one-time code is not offered under the lock");
        assert_eq!(shown.locked_body.as_str(), "New message");
    }
    assert_eq!(notes.code(&id), None);

    // The same message with no lock held: what the settings allow.
    let fake = Fake::default();
    let mut notes = unlocked(&fake);
    notes.message(&bank, &otp, &full, Instant::now());
    {
        let log = fake.log();
        let shown = &log.shown[&id];
        assert_eq!((shown.title.as_str(), shown.body.as_str()), ("Bank", "Your verification code is 482910."));
        assert_eq!((shown.kind, shown.copy_code.as_deref()), (Kind::Message, Some("482910")));
    }
    assert_eq!(notes.code(&id), Some("482910"));
}

#[test]
fn a_due_reminder_posts_silent_and_is_taken_out_but_waits_out_a_hush() {
    let hub = std::sync::Arc::new(crate::hub::Hub::new(crate::store::Store::open(std::path::Path::new(":memory:")).unwrap()));
    let account = protocol::AccountKey { network: Network::Slack, account: "T1".into() };
    hub.store().upsert_conversation(&account, &crate::store::ConversationRow::new("later", ConversationKind::Channel, "#later")).unwrap();
    let conversation = Key { network: Network::Slack, account: "T1".into(), id: "later".into() };
    let saved: Message = serde_json::from_value(serde_json::json!({
        "id": "m1", "sender": { "id": "u1", "name": "Mara" }, "sent": NOW, "text": "read this"
    }))
    .unwrap();
    hub.store().ingest(&conversation, &saved, false).unwrap();
    hub.store().remind(&conversation, "m1", Some(now())).unwrap();
    let fake = Fake::default();
    let mut notes = unlocked(&fake);
    // A pause holds the reminder back: nothing posts, nothing is lost.
    let mut paused = Values::default();
    set(&mut paused, GLOBAL, settings::PAUSED_UNTIL, "resume");
    due(&hub, &mut notes, &paused);
    assert!(fake.log().posted.is_empty(), "a pause holds a reminder back");
    assert_eq!(hub.store().reminders(&conversation).unwrap().len(), 1);
    // Once the hush lifts it posts one silent note, and the store forgets it.
    let values = Values::default();
    due(&hub, &mut notes, &values);
    let posted = fake.log().posted.clone();
    assert_eq!(posted.len(), 1);
    assert_eq!(posted[0].id, reminder_id(&conversation, "m1"));
    assert_eq!((posted[0].kind, posted[0].sound.as_deref(), posted[0].body.as_str()), (Kind::Plain, None, "read this"));
    assert!(hub.store().reminders(&conversation).unwrap().is_empty(), "a fired reminder is gone");
    assert_eq!(hub.store().next_reminder_due().unwrap(), None);
}

#[test]
fn reactions_to_my_messages_notify_according_to_scope_and_withdraw_when_read() {
    let mut values = Values::default();
    let now = moment();
    // Default is off.
    assert!(decide_reaction(&values, &dm(), true, &now).is_none());
    // "direct" notifies in DMs only, never in channels or on muted chats or on others' messages.
    set(&mut values, GLOBAL, settings::NOTIFY_REACTIONS, "direct");
    assert!(decide_reaction(&values, &dm(), true, &now).is_some());
    assert!(decide_reaction(&values, &dm(), false, &now).is_none());
    assert!(decide_reaction(&values, &channel(), true, &now).is_none());
    assert!(decide_reaction(&values, &Conversation { muted: true, ..dm() }, true, &now).is_none());
    // "everywhere" notifies in channels too, unless muted.
    set(&mut values, GLOBAL, settings::NOTIFY_REACTIONS, "everywhere");
    assert!(decide_reaction(&values, &channel(), true, &now).is_some());
    assert!(decide_reaction(&values, &Conversation { muted: true, ..channel() }, true, &now).is_none());
    // An age-restricted channel downgrades a full preview to the sender, as a message does.
    set(&mut values, GLOBAL, settings::PREVIEW, "full");
    let nsfw = Conversation { age_restricted: true, ..channel() };
    let gated = decide_reaction(&values, &nsfw, true, &now).expect("still notifies");
    assert_eq!(gated.preview, Preview::Sender);

    // Posting formats "Ines reacted 👍 to: <snippet>" and reading withdraws it.
    set(&mut values, GLOBAL, settings::PREVIEW, "full");
    let fake = Fake::default();
    let mut notes = unlocked(&fake);
    let verdict = decide_reaction(&values, &dm(), true, &now).expect("reaction verdict");
    notes.reaction(&dm(), Some("Ines"), "👍", "looks good", &verdict, Instant::now());
    assert_eq!(fake.log().posted.len(), 1);
    assert_eq!(fake.log().posted[0].body, "Ines reacted 👍 to: looks good");
    assert!(notes.has(&dm().key));
    notes.read(&dm().key);
    assert!(!notes.has(&dm().key));
    assert!(fake.log().shown.is_empty());
}

#[test]
fn followed_thread_replies_and_keyword_hits_notify_unless_muted() {
    let mut values = Values::default();
    let now = moment();
    let mut thread = row(Network::Slack, "T1", ConversationKind::Thread, "release-notes");
    thread.followed = true;
    assert!(posts(&values, &thread, &message("Tom", "shipped it"), &now));
    // Muted thread never notifies.
    assert!(!posts(&values, &Conversation { muted: true, ..thread.clone() }, &message("Tom", "shipped it"), &now));
    // Turning off NOTIFY_THREADS silences unmentioned followed thread replies.
    set(&mut values, GLOBAL, settings::NOTIFY_THREADS, "off");
    assert!(!posts(&values, &thread, &message("Tom", "shipped it"), &now));

    // Keywords match on word boundaries in channels, case-insensitively, and respect mutes.
    set(&mut values, GLOBAL, settings::NOTIFY_KEYWORDS, "outage, deploy");
    assert!(posts(&values, &channel(), &message("Tom", "Production OUTAGE alert"), &now));
    assert!(!posts(&values, &channel(), &message("Tom", "redeploying soon"), &now));
    assert!(!posts(&values, &Conversation { muted: true, ..channel() }, &message("Tom", "deploy now"), &now));
}

#[test]
fn urgent_messages_bypass_conversation_mute_and_prefix_notifications() {
    let mut values = Values::default();
    let now = moment();
    let muted_dm = Conversation { muted: true, ..dm() };

    let normal = message("Ana", "ping");
    let mut important = message("Ana", "need review");
    important.importance = protocol::Importance::Important;
    let mut urgent = message("Ana", "prod outage");
    urgent.importance = protocol::Importance::Urgent;

    assert!(!posts(&values, &muted_dm, &normal, &now));
    assert!(!posts(&values, &muted_dm, &important, &now));
    assert!(posts(&values, &muted_dm, &urgent, &now), "urgent messages bypass conversation mute");

    // Notification body surfaces importance/urgent prefix.
    set(&mut values, GLOBAL, settings::PREVIEW, "full");
    let fake = Fake::default();
    let mut notes = unlocked(&fake);
    let verdict = decide(&values, &muted_dm, &urgent, &now).expect("urgent verdict");
    notes.message(&muted_dm, &urgent, &verdict, Instant::now());
    assert_eq!(fake.log().posted.last().unwrap().body, "URGENT: prod outage");

    let imp_verdict = decide(&values, &dm(), &important, &now).expect("important verdict");
    notes.message(&dm(), &important, &imp_verdict, Instant::now());
    assert_eq!(fake.log().posted.last().unwrap().body, "URGENT: prod outage\nIMPORTANT: need review");
}

#[test]
fn streamer_mode_silences_notifications_and_calls_while_sharing_or_on() {
    let mut values = Values::default();
    set(&mut values, GLOBAL, settings::NOTIFY_REACTIONS, "direct");

    let idle = moment();
    let sharing = Moment { in_call: true, sharing: true, ..moment() };
    let obs = Moment { obs_running: true, ..moment() };

    // Default mode is "while_sharing": normal notifications fire when idle, silenced while sharing.
    assert!(posts(&values, &dm(), &message("Ines", "hi"), &idle));
    assert!(decide_reaction(&values, &dm(), true, &idle).is_some());
    assert!(decide_ring_in(&values, &dm().key, &idle, true).is_some());

    assert!(!posts(&values, &dm(), &message("Ines", "hi"), &sharing));
    assert!(decide_reaction(&values, &dm(), true, &sharing).is_none());
    assert!(decide_ring_in(&values, &dm().key, &sharing, true).is_none());

    // OBS detection is opt-in: off by default, silences notifications once enabled.
    assert!(posts(&values, &dm(), &message("Ines", "hi"), &obs));
    set(&mut values, GLOBAL, settings::STREAMER_DETECT_OBS, "on");
    assert!(!posts(&values, &dm(), &message("Ines", "hi"), &obs));
    assert!(decide_ring_in(&values, &dm().key, &obs, true).is_none());

    // Explicit "on" silences even when idle; explicit "off" lets notifications through even while sharing.
    set(&mut values, GLOBAL, settings::STREAMER_MODE, "on");
    assert!(!posts(&values, &dm(), &message("Ines", "hi"), &idle));
    assert!(decide_reaction(&values, &dm(), true, &idle).is_none());
    assert!(decide_ring_in(&values, &dm().key, &idle, true).is_none());

    set(&mut values, GLOBAL, settings::STREAMER_MODE, "off");
    assert!(posts(&values, &dm(), &message("Ines", "hi"), &sharing));
    assert!(decide_reaction(&values, &dm(), true, &sharing).is_some());
    assert!(decide_ring_in(&values, &dm().key, &sharing, true).is_some());
}

#[test]
fn built_in_rings_loop_seamlessly_while_custom_sounds_keep_their_gap() {
    for word in ["soft_ring", "classic_ring", "ripple", "ringback"] {
        assert_eq!(repeat_gap(word, RING_GAP), 0, "{word} should repeat seamlessly");
        assert_eq!(repeat_gap(word, RINGBACK_GAP), 0, "{word} should repeat seamlessly");
    }
    assert_eq!(repeat_gap("custom:0123456789abcdef", RING_GAP), RING_GAP);
    assert_eq!(repeat_gap("custom:0123456789abcdef", RINGBACK_GAP), RINGBACK_GAP);
}
