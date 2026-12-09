//! What chatd posts while the window's screen lock is held. The window writes `shell-lock` into
//! the support directory (`tinyclient/src/gui/lock.rs`) and chatd reads it (`notify::app_locked`):
//! a reminder's and an event's notification then say "New message" and nothing else, as a
//! message's does. A test binary of its own with one test, because it moves the support
//! directory, which every test in the same process reads.

use chatd::notify::{self, Moment, Notes};
use notifier::{Fake, Kind};
use protocol::settings::Values;
use protocol::{Key, Network};

#[test]
fn a_reminder_and_a_started_event_say_only_new_message_while_the_app_lock_is_held() {
    let dir = std::env::temp_dir().join(format!("chatd-app-lock-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    // A scratch directory: from here on it is this process's support directory.
    std::env::set_var("TINYCLIENT_DIR", &dir);
    std::fs::create_dir_all(&dir).unwrap();
    let lock = protocol::support_dir().join(notify::SHELL_LOCK_FILE);
    assert_eq!(protocol::support_dir(), dir);
    assert!(!notify::app_locked(), "a missing lock file is unlocked");

    let fake = Fake::default();
    let mut notes = Notes::new(Box::new(fake.clone()));
    let later = Key { network: Network::Slack, account: "T1".into(), id: "later".into() };
    let space = Key { network: Network::Discord, account: "g1".into(), id: "northwind".into() };
    let (values, moment) = (Values::default(), Moment::default());

    // Unlocked, each says what it is about.
    notes.reminder(&later, "m1", "#later", "", "read the document");
    let shown = fake.log().posted.last().cloned().expect("the reminder was posted");
    assert_eq!((shown.title.as_str(), shown.subtitle.as_str(), shown.body.as_str()), ("#later", "", "read the document"));
    notes.scheduled_event(&values, &moment, &space, "Northwind", "e1", "Game night", "Stage");
    let shown = fake.log().posted.last().cloned().expect("the event was posted");
    assert_eq!(
        (shown.title.as_str(), shown.subtitle.as_str(), shown.body.as_str()),
        ("Game night", "Northwind · Event started", "Live in Stage")
    );

    // The window covers itself: neither names anything any more, and neither offers a reply.
    std::fs::write(&lock, b"1\n").unwrap();
    assert!(notify::app_locked());
    notes.reminder(&later, "m2", "#later", "", "the door code is 4711");
    let reminder = fake.log().posted.last().cloned().expect("the reminder was posted");
    assert_eq!((reminder.title.as_str(), reminder.subtitle.as_str(), reminder.body.as_str()), ("New message", "", ""), "a reminder under the lock names the message");
    assert_eq!(reminder.kind, Kind::Plain, "a reminder never offers a reply");
    assert_eq!(notes.conversation(&reminder.id), Some(&later), "a click still opens the conversation");
    notes.scheduled_event(&values, &moment, &space, "Northwind", "e2", "Game night", "Stage");
    let event = fake.log().posted.last().cloned().expect("the event was posted");
    assert_eq!((event.title.as_str(), event.subtitle.as_str(), event.body.as_str()), ("New message", "", ""), "an event under the lock names the event");
    assert_eq!(event.kind, Kind::Plain, "an event never offers a reply");

    // The window is unlocked again.
    std::fs::remove_file(&lock).unwrap();
    assert!(!notify::app_locked());
    notes.reminder(&later, "m3", "#later", "", "read this too");
    let shown = fake.log().posted.last().cloned().expect("the reminder was posted");
    assert_eq!((shown.title.as_str(), shown.subtitle.as_str(), shown.body.as_str()), ("#later", "", "read this too"));
    notes.scheduled_event(&values, &moment, &space, "Northwind", "e3", "Game night", "Stage");
    let shown = fake.log().posted.last().cloned().expect("the event was posted");
    assert_eq!((shown.title.as_str(), shown.subtitle.as_str(), shown.body.as_str()), ("Game night", "Northwind · Event started", "Live in Stage"));
    let _ = std::fs::remove_dir_all(&dir);
}
