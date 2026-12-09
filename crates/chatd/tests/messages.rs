//! The Messages adapter through chatd's real socket, with a scripted phone
//! (`adapters/messages/fake.rs`). It proves what the adapter asks for and how that maps into
//! the contract. It proves nothing about Google's relay, which needs a real phone.

use protocol::{
    read_frame, write_frame, AccountKey, CallSupport, Change, ChatStream, ConversationKind, Encryption, ErrorCode, GroupTransport, Key,
    Link, MediaKind, Message, MessageKind, Network, Notify, Outgoing, OutgoingFile, Page, ReactionSet, RelateAction, Request, Response,
    SendState, SharedKind, Shelf, SignInInput, SignInStep, Special,
};
use std::io::Write;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::sleep;
use std::time::{Duration, Instant};

const ME: &str = "phone-ada";
const GRACE: &str = "phone-grace";
const ALAN: &str = "phone-alan";
const CLUB: &str = "phone-club";
const SESSION: &str = r#"{"account":"phone-ada","name":"Ada Quill"}"#;
/// The same account paired through its Google account, which names a pairing attempt to revoke.
/// `SESSION` alone is a QR pairing, which has none.
const GOOGLE_SESSION: &str = r#"{"account":"phone-ada","name":"Ada Quill","pairing_id":"attempt-1"}"#;
/// What a sign-out says when the phone was not asked to drop this computer.
const STILL_LISTED: &str = "This computer may still be listed under Device pairing on your phone. Remove it there.";

fn key(id: &str) -> Key {
    Key {
        network: Network::Messages,
        account: ME.into(),
        id: id.into(),
    }
}

fn account() -> AccountKey {
    AccountKey {
        network: Network::Messages,
        account: ME.into(),
    }
}

struct World {
    child: Child,
    dir: PathBuf,
    /// Whether the phone scripts a conversation of 100 messages.
    many: bool,
}

impl World {
    fn linked() -> World {
        World::start(Some(SESSION))
    }

    /// Paired through the Google account, so a sign-out has a pairing attempt to revoke.
    fn google() -> World {
        World::start(Some(GOOGLE_SESSION))
    }

    /// A scripted conversation of 100 messages, so a scroll can ask for the pages under the newest.
    fn many() -> World {
        World::open(Some(SESSION), true, false)
    }

    /// The phone never answers, so sign-out cannot ask it to drop this computer.
    fn offline_phone() -> World {
        World::open(Some(SESSION), false, true)
    }

    fn start(session: Option<&str>) -> World {
        World::open(session, false, false)
    }

    fn with_relay(relay_url: &str, qr_ttl_ms: Option<u64>) -> World {
        World::open_inner(None, false, false, Some((relay_url, qr_ttl_ms)))
    }

    fn open(session: Option<&str>, many: bool, offline: bool) -> World {
        World::open_inner(session, many, offline, None)
    }

    fn open_inner(
        session: Option<&str>,
        many: bool,
        offline: bool,
        relay: Option<(&str, Option<u64>)>,
    ) -> World {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let dir = std::path::absolute(format!(
            "/tmp/tinyclient-msg-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ))
        .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let child = launch(&dir, session, many, offline, relay);
        World { child, dir, many }
    }

    /// chatd started again on the same directory: a later connection to the same phone, which
    /// finds everything the last connection stored.
    fn restart(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        self.child = launch(&self.dir, Some(SESSION), self.many, false, None);
    }

    fn ask(&self, request: Request) -> Response {
        let mut stream = ChatStream::connect(&self.dir.join("chat.sock")).unwrap();
        write_frame(&mut stream, &request).unwrap();
        read_frame(&mut stream).unwrap()
    }

    fn until<T>(&self, what: &str, look: impl FnMut() -> Option<T>) -> T {
        self.within(Duration::from_secs(20), what, look)
    }

    /// Waits as `until` does, for as long as `time`: for a wait over many steps that come one
    /// after the other, where how long it takes lies in how many they are.
    fn within<T>(&self, time: Duration, what: &str, mut look: impl FnMut() -> Option<T>) -> T {
        let deadline = Instant::now() + time;
        loop {
            if let Some(found) = look() {
                return found;
            }
            if Instant::now() > deadline {
                panic!(
                    "waited for {what}; Messages was asked: {:#?}; chatd said: {}",
                    self.calls(),
                    self.stderr()
                );
            }
            sleep(Duration::from_millis(30));
        }
    }

    fn calls(&self) -> Vec<String> {
        std::fs::read_to_string(self.dir.join("messages.calls"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    /// How many pages of `chat` the phone was asked for.
    fn asked(&self, chat: &str) -> usize {
        self.calls()
            .iter()
            .filter(|call| call.starts_with(&format!("history {chat}")))
            .count()
    }

    fn heard(&self, line: &str) {
        self.until(&format!("Messages to hear {line:?}"), || {
            self.calls().iter().any(|call| call == line).then_some(())
        });
    }

    fn stderr(&self) -> String {
        std::fs::read_to_string(self.dir.join("stderr.log")).unwrap_or_default()
    }

    fn steer(&self, line: &str) {
        self.write_to("messages.ctl", line);
    }

    fn steer_link(&self, line: &str) {
        self.write_to("messages.signin.ctl", line);
    }

    fn write_to(&self, control: &str, line: &str) {
        let path = self.dir.join(control);
        self.until("the fake to listen", || path.exists().then_some(()));
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        writeln!(file, "{line}").unwrap();
        drop(file);
        let end = std::fs::metadata(&path).unwrap().len();
        let mut taken = path.clone().into_os_string();
        taken.push(".taken");
        let taken = PathBuf::from(taken);
        let read = || {
            std::fs::read_to_string(&taken)
                .ok()
                .and_then(|at| at.trim().parse::<u64>().ok())
                .unwrap_or(0)
        };
        self.until("the fake to take the line", || {
            (read() >= end).then_some(())
        });
    }

    fn status(&self) -> (Vec<protocol::AccountStatus>, u64) {
        match self.ask(Request::Status) {
            Response::Status { accounts, seq, .. } => (accounts, seq),
            other => panic!("{other:?}"),
        }
    }

    fn connected(&self) {
        self.until("Messages to connect", || {
            self.status()
                .0
                .iter()
                .any(|account| account.link == Link::Connected)
                .then_some(())
        });
        self.until("the group", || self.conversation(CLUB).map(drop));
        self.heard("list");
    }

    fn conversation(&self, id: &str) -> Option<protocol::Conversation> {
        match self.ask(Request::Conversation {
            conversation: key(id),
        }) {
            Response::Conversation { conversation } => Some(conversation),
            _ => None,
        }
    }

    fn home(&self, shelf: Shelf) -> Vec<protocol::Conversation> {
        match self.ask(Request::Home {
            network: Network::Messages,
            account: Some(account()),
            folder: None,
            shelf,
            offset: 0,
            limit: 200,
        }) {
            Response::Conversations { conversations, .. } => conversations,
            other => panic!("{other:?}"),
        }
    }

    fn attention(&self) -> u32 {
        self.status()
            .0
            .iter()
            .find(|status| status.key == account())
            .map(|status| status.attention)
            .unwrap_or(0)
    }

    fn messages(&self, conversation: &str) -> Vec<Message> {
        self.page(conversation, Page::Newest, 100)
    }

    fn before(&self, id: &str) -> Vec<Message> {
        self.page(GRACE, Page::Before { id: id.to_owned() }, 40)
    }

    fn page(&self, conversation: &str, page: Page, limit: u32) -> Vec<Message> {
        match self.ask(Request::Messages {
            conversation: key(conversation),
            page,
            limit,
        }) {
            Response::Messages { messages, .. } => messages,
            _ => Vec::new(),
        }
    }

    fn lines(&self) -> Vec<Message> {
        self.messages(GRACE)
            .into_iter()
            .filter(|message| message.text.starts_with("line "))
            .collect()
    }

    fn arrived(&self, conversation: &str, text: &str) -> Message {
        self.until(&format!("message {text:?} in {conversation}"), || {
            self.messages(conversation)
                .into_iter()
                .find(|message| message.text == text)
        })
    }

    /// The message with this text, once its link's preview is on it.
    fn previewed(&self, conversation: &str, text: &str) -> Message {
        self.until(&format!("the preview on {text:?} in {conversation}"), || {
            self.messages(conversation)
                .into_iter()
                .find(|message| message.text == text && !message.previews.is_empty())
        })
    }

    fn send(&self, conversation: &str, client_id: &str, text: &str) -> Message {
        self.send_reply(conversation, client_id, text, None)
    }

    fn send_reply(&self, conversation: &str, client_id: &str, text: &str, reply_to: Option<&str>) -> Message {
        let asked = Request::Send {
            conversation: key(conversation),
            client_id: client_id.into(),
            text: text.into(),
            reply_to: reply_to.map(str::to_owned),
            with: Default::default(),
        };
        match self.ask(asked) {
            Response::Sent { message } => message,
            other => panic!("{other:?}"),
        }
    }

    /// Signs the account out and answers with what the answer tells the person: empty when the
    /// phone was asked to drop this computer, a sentence when it was not.
    fn sign_out(&self) -> String {
        match self.ask(Request::SignOut {
            account: account(),
            erase: false,
        }) {
            Response::Status { accounts, notice, .. } => {
                assert!(
                    accounts
                        .iter()
                        .all(|status| status.key != account() || status.link != Link::Connected),
                    "{accounts:?}"
                );
                notice
            }
            other => panic!("{other:?}"),
        }
    }

    fn changed<T>(
        &self,
        mut since: u64,
        what: &str,
        mut find: impl FnMut(&Change) -> Option<T>,
    ) -> T {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            assert!(
                Instant::now() < deadline,
                "no change: {what}; chatd said: {}",
                self.stderr()
            );
            let Response::Changes { seq, changes, .. } = self.ask(Request::Wait { since }) else {
                panic!("no changes");
            };
            since = seq;
            if let Some(found) = changes.iter().find_map(&mut find) {
                return found;
            }
        }
    }

    fn sign_in(&self, input: Option<SignInInput>) -> SignInStep {
        let request = match input {
            None => Request::SignInBegin {
                network: Network::Messages,
                account: None,
                server: None,
            },
            Some(input) => Request::SignInAnswer {
                network: Network::Messages,
                input,
            },
        };
        match self.ask(request) {
            Response::SignIn {
                network: Network::Messages,
                step,
            } => step,
            other => panic!("{other:?}"),
        }
    }
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if !std::thread::panicking() {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
}

/// Starts chatd on `dir` with the scripted phone and waits for its socket.
fn launch(
    dir: &std::path::Path,
    session: Option<&str>,
    many: bool,
    offline: bool,
    relay: Option<(&str, Option<u64>)>,
) -> Child {
    let log = std::fs::File::create(dir.join("stderr.log")).unwrap();
    // `CHATD_TEST_BIN` names a copy of the binary, for a target directory other builds also write to.
    let mut command = Command::new(
        std::env::var("CHATD_TEST_BIN")
            .unwrap_or_else(|_| env!("CARGO_BIN_EXE_chatd").to_owned()),
    );
    command
        .env("TINYCLIENT_DIR", dir)
        .env_remove("TINYCLIENT_MESSAGES_FAKE")
        .env_remove("TINYCLIENT_MESSAGES_RELAY")
        .env_remove("TINYCLIENT_MESSAGES_QR_TTL_MS")
        .env_remove("TINYCLIENT_SESSION_DISCORD")
        .env_remove("TINYCLIENT_SESSION_SLACK")
        .env_remove("TINYCLIENT_SESSION_TELEGRAM")
        .env_remove("TINYCLIENT_SESSION_TEAMS")
        .env_remove("TINYCLIENT_SESSION_SIGNAL")
        .env_remove("TINYCLIENT_SESSION_MESSAGES")
        .env_remove("TINYCLIENT_MESSAGES_OFFLINE")
        .stderr(Stdio::from(log));
    if let Some((url, qr_ttl_ms)) = relay {
        command.env("TINYCLIENT_MESSAGES_RELAY", url);
        if let Some(ms) = qr_ttl_ms {
            command.env("TINYCLIENT_MESSAGES_QR_TTL_MS", ms.to_string());
        }
    } else {
        command.env("TINYCLIENT_MESSAGES_FAKE", "1");
    }
    if offline {
        command.env("TINYCLIENT_MESSAGES_OFFLINE", "1");
    }
    if let Some(session) = session {
        command.env("TINYCLIENT_SESSION_MESSAGES", session);
    }
    if many {
        command.env("TINYCLIENT_MESSAGES_MANY", "100");
    }
    let child = command.spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while ChatStream::connect(&dir.join("chat.sock")).is_err() {
        assert!(Instant::now() < deadline, "chatd did not open its socket");
        sleep(Duration::from_millis(10));
    }
    child
}

#[test]
fn a_paired_phone_lists_its_chats_and_a_text_arrives() {
    let world = World::linked();
    world.connected();
    let (accounts, _) = world.status();
    let mine = accounts
        .iter()
        .find(|status| status.key == account())
        .expect("the Messages account");
    assert_eq!((mine.name.as_str(), mine.me.as_str()), ("Ada Quill", ME));
    let club = world.conversation(CLUB).unwrap();
    assert_eq!(
        (club.kind, club.title.as_str(), club.unread),
        (ConversationKind::Group, "Bridge club", 0)
    );
    let grace = world.conversation(GRACE).unwrap();
    assert_eq!(
        (grace.kind, grace.title.as_str()),
        (ConversationKind::Direct, "Grace Ombra")
    );

    world.steer("incoming grace Are we still on for Tuesday?");
    let first = world.arrived(GRACE, "Are we still on for Tuesday?");
    assert_eq!(
        (first.sender.name.as_str(), first.outgoing),
        ("Grace Ombra", false)
    );

    let pending = world.send(GRACE, "1001", "Yes, seven sharp.");
    assert!(matches!(pending.state, SendState::Pending), "{pending:?}");
    world.heard(&format!("send {GRACE} Yes, seven sharp."));

    world.steer("photo grace");
    let photo = world.until("the photo", || {
        world.messages(GRACE).into_iter().find(|message| {
            message
                .attachments
                .iter()
                .any(|file| file.name == "photo.png")
        })
    });
    assert_eq!(photo.attachments.len(), 1);
    let file = &photo.attachments[0].file;
    assert_eq!(file.kind, MediaKind::Image);
    let path = file.path.as_deref().expect("the photo is on disk");
    assert_eq!(&std::fs::read(path).unwrap()[..8], b"\x89PNG\r\n\x1a\n");

    let Response::Reactions { rules, .. } = world.ask(Request::Reactions {
        conversation: key(GRACE),
    }) else {
        panic!("no rules");
    };
    assert_eq!(
        (rules.set, rules.mine, rules.replaces),
        (ReactionSet::Any, 1, true)
    );
}

#[test]
fn a_chat_on_screen_shows_the_picture_the_phone_keeps_for_its_person() {
    let world = World::linked();
    world.connected();
    world.until("Grace's chat", || world.conversation(GRACE).map(drop));
    assert!(world.conversation(GRACE).unwrap().avatar.is_none());
    let watching = protocol::Watching {
        rows: vec![key(GRACE), key(CLUB)],
        ..Default::default()
    };
    world.ask(Request::Watch(watching.clone()));
    // Only the one-to-one chat's person is asked about; a group has no picture of its own.
    world.heard("thumbnails participant-grace");
    let avatar = world.until("Grace's picture", || {
        world.conversation(GRACE).and_then(|row| row.avatar).filter(|file| file.path.is_some())
    });
    assert_eq!(avatar.kind, MediaKind::Avatar);
    assert_eq!(&std::fs::read(avatar.path.unwrap()).unwrap()[..4], b"\x89PNG");
    assert!(world.conversation(CLUB).unwrap().avatar.is_none());

    // It is not asked for twice on one connection.
    world.ask(Request::Watch(protocol::Watching { rows: vec![key(GRACE)], ..Default::default() }));
    world.ask(Request::Watch(watching));
    sleep(Duration::from_millis(300));
    let asked = world.calls().iter().filter(|call| call.starts_with("thumbnails")).count();
    assert_eq!(asked, 1);
    assert!(world.conversation(GRACE).unwrap().avatar.is_some());
}

#[test]
fn a_named_file_stays_a_line_a_caption_keeps_the_photo_and_a_later_file_is_fetched() {
    let world = World::linked();
    world.connected();
    world.steer("file grace report.pdf");
    let named = world.arrived(GRACE, "report.pdf");
    match named.kind {
        MessageKind::Unsupported { link } => assert!(link.contains(GRACE), "{link}"),
        other => panic!("{other:?}"),
    }
    assert!(named.attachments.is_empty());

    world.steer("caption grace look");
    let caption = world.arrived(GRACE, "look");
    assert_eq!(caption.attachments[0].file.kind, MediaKind::Image);
    assert!(caption.attachments[0].file.path.is_some());

    world.steer("remote grace");
    let remote = world.until("the remote photo", || {
        world
            .messages(GRACE)
            .into_iter()
            .find(|message| message.id.contains("remote"))
    });
    assert!(remote.attachments[0].file.path.is_none());
    let id = remote.attachments[0].file.id.clone();
    let _ = world.ask(Request::Fetch {
        account: account(),
        ids: vec![id.clone()],
        size: None,
        retry: false,
        span: None,
    });
    world.heard(&format!("fetch {} fake-photo", remote.id));
    world.until("the file on disk", || {
        match world.ask(Request::Fetch {
            account: account(),
            ids: vec![id.clone()],
            size: None,
            retry: false,
            span: None,
        }) {
            Response::Media { files } => files
                .into_iter()
                .find(|file| file.id == id)
                .and_then(|file| file.path)
                .filter(|path| std::fs::read(path).unwrap().starts_with(b"\x89PNG")),
            _ => None,
        }
    });
}

#[test]
fn a_reaction_is_shown_and_one_we_send_is_asked_of_the_phone() {
    let world = World::linked();
    world.connected();
    world.steer("react grace Thanks");
    let message = world.arrived(GRACE, "Thanks");
    assert_eq!(message.reactions.len(), 1);
    assert_eq!(
        (
            message.reactions[0].emoji.as_str(),
            message.reactions[0].count,
            message.reactions[0].mine
        ),
        ("👍", 1, false)
    );
    match world.ask(Request::React {
        conversation: key(GRACE),
        message_id: message.id.clone(),
        emoji: "😂".into(),
        on: true,
        burst: false,
    }) {
        Response::Ok => {}
        other => panic!("{other:?}"),
    }
    world.heard(&format!("react {} 😂 1", message.id));
    match world.ask(Request::React {
        conversation: key(GRACE),
        message_id: message.id.clone(),
        emoji: "😂".into(),
        on: false,
        burst: false,
    }) {
        Response::Ok => {}
        other => panic!("{other:?}"),
    }
    world.heard(&format!("react {} 😂 0", message.id));
}

#[test]
fn a_muted_chat_records_no_notification_and_an_open_one_does() {
    let world = World::linked();
    world.connected();
    assert_eq!(
        world.ask(Request::SetMute {
            conversation: key(GRACE),
            notify: Notify::Nothing,
            until: None,
        }),
        Response::Ok
    );
    assert!(world.conversation(GRACE).unwrap().muted);

    world.steer("incoming grace still tuesday?");
    world.arrived(GRACE, "still tuesday?");
    assert_eq!(world.calls().iter().filter(|call| *call == &format!("notify {GRACE}")).count(), 0);

    world.steer("group grace the cards");
    world.arrived(CLUB, "the cards");
    world.heard(&format!("notify {CLUB}"));

    assert_eq!(
        world.ask(Request::SetMute {
            conversation: key(GRACE),
            notify: Notify::All,
            until: None,
        }),
        Response::Ok
    );
    assert!(!world.conversation(GRACE).unwrap().muted);
    world.steer("incoming grace now it rings");
    world.arrived(GRACE, "now it rings");
    world.heard(&format!("notify {GRACE}"));

    assert_eq!(
        world.ask(Request::SetMute {
            conversation: key(GRACE),
            notify: Notify::Mentions,
            until: None,
        }),
        Response::Ok
    );
    assert!(world.conversation(GRACE).unwrap().muted);
    let before = world.calls().iter().filter(|call| *call == &format!("notify {GRACE}")).count();
    world.steer("incoming grace mentions stay quiet");
    world.arrived(GRACE, "mentions stay quiet");
    assert_eq!(
        world.calls().iter().filter(|call| *call == &format!("notify {GRACE}")).count(),
        before
    );
}

#[test]
fn a_file_we_send_is_read_and_shown_back() {
    let world = World::linked();
    world.connected();
    let dir = world.dir.join("outbox");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("note.txt");
    std::fs::write(&path, b"hello").unwrap();
    let asked = Request::Send {
        conversation: key(GRACE),
        client_id: "file-1".into(),
        text: "see this".into(),
        reply_to: None,
        with: Outgoing {
            files: vec![OutgoingFile {
                alt: String::new(),
                path: path.to_string_lossy().into_owned(),
                name: "note.txt".into(),
                spoiler: false,
                as_file: false,
                original: false,
                view_once: false, media: None,
            }],
            ..Outgoing::default()
        },
    };
    match world.ask(asked) {
        Response::Sent { message } => {
            assert!(matches!(message.state, SendState::Pending), "{message:?}")
        }
        other => panic!("{other:?}"),
    }
    world.heard(&format!("file {GRACE} note.txt 5 see this"));
    let sent = world.until("the sent file", || {
        world.messages(GRACE).into_iter().find(|message| {
            message.text == "see this"
                && message
                    .attachments
                    .iter()
                    .any(|file| file.name == "note.txt" && file.file.id.starts_with("messages:"))
        })
    });
    let path = sent.attachments[0].file.path.as_deref().expect("sent file");
    assert_eq!(std::fs::read(path).unwrap(), b"hello");
    assert_eq!(
        (
            sent.attachments[0].file.kind,
            sent.attachments[0].mime.as_str()
        ),
        (MediaKind::File, "text/plain")
    );

    let photo = dir.join("shot.jpg");
    std::fs::write(&photo, b"\xff\xd8\xff jpeg").unwrap();
    match world.ask(Request::Send {
        conversation: key(GRACE),
        client_id: "file-2".into(),
        text: "the picture".into(),
        reply_to: None,
        with: Outgoing {
            files: vec![OutgoingFile {
                alt: String::new(),
                path: photo.to_string_lossy().into_owned(),
                name: "shot.jpg".into(),
                spoiler: false,
                as_file: false,
                original: false,
                view_once: false, media: None,
            }],
            ..Outgoing::default()
        },
    }) {
        Response::Sent { message } => {
            assert!(matches!(message.state, SendState::Pending), "{message:?}")
        }
        other => panic!("{other:?}"),
    }
    let shown = world.until("the sent photo", || {
        world.messages(GRACE).into_iter().find(|message| {
            message.text == "the picture"
                && message
                    .attachments
                    .iter()
                    .any(|file| file.name == "shot.jpg" && file.file.id.starts_with("messages:"))
        })
    });
    assert_eq!(
        (
            shown.attachments[0].file.kind,
            shown.attachments[0].mime.as_str()
        ),
        (MediaKind::Image, "image/jpeg")
    );
}

#[test]
fn a_mov_is_sent_as_a_video() {
    let world = World::linked();
    world.connected();
    let dir = world.dir.join("outbox");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("clip.mov");
    let mut bytes = vec![0, 0, 0, 0x14];
    bytes.extend_from_slice(b"ftypqt  ");
    bytes.extend_from_slice(&[0, 0, 0, 0]);
    std::fs::write(&path, &bytes).unwrap();
    match world.ask(Request::Send {
        conversation: key(GRACE),
        client_id: "file-mov".into(),
        text: "the clip".into(),
        reply_to: None,
        with: Outgoing {
            files: vec![OutgoingFile {
                alt: String::new(),
                path: path.to_string_lossy().into_owned(),
                name: "clip.mov".into(),
                spoiler: false,
                as_file: false,
                original: false,
                view_once: false, media: None,
            }],
            ..Outgoing::default()
        },
    }) {
        Response::Sent { message } => {
            assert!(matches!(message.state, SendState::Pending), "{message:?}")
        }
        other => panic!("{other:?}"),
    }
    let shown = world.until("the sent clip", || {
        world.messages(GRACE).into_iter().find(|message| {
            message.text == "the clip"
                && message
                    .attachments
                    .iter()
                    .any(|file| file.name == "clip.mov" && file.file.id.starts_with("messages:"))
        })
    });
    assert_eq!(
        (
            shown.attachments[0].file.kind,
            shown.attachments[0].mime.as_str()
        ),
        (MediaKind::Video, "video/quicktime")
    );
}

#[test]
fn three_files_are_one_message_and_a_cancel_stops_the_send() {
    let world = World::linked();
    world.connected();
    let mine = world
        .status()
        .0
        .into_iter()
        .find(|status| status.key == account())
        .expect("the Messages account");
    assert_eq!(mine.can.max_files, 10);

    let dir = world.dir.join("outbox");
    std::fs::create_dir_all(&dir).unwrap();
    let mut files = Vec::new();
    for (name, bytes) in [
        ("one.txt", b"aaa".as_slice()),
        ("two.txt", b"bbbb"),
        ("three.txt", b"ccccc"),
    ] {
        let path = dir.join(name);
        std::fs::write(&path, bytes).unwrap();
        files.push(OutgoingFile {
            alt: String::new(),
            path: path.to_string_lossy().into_owned(),
            name: name.into(),
            spoiler: false,
            as_file: false,
            original: false,
            view_once: false, media: None,
        });
    }
    let too_many = vec![files[0].clone(); 11];
    match world.ask(Request::Send {
        conversation: key(GRACE),
        client_id: "too-many".into(),
        text: String::new(),
        reply_to: None,
        with: Outgoing {
            files: too_many,
            ..Outgoing::default()
        },
    }) {
        Response::Error { detail, .. } => assert!(detail.contains("10"), "{detail}"),
        other => panic!("{other:?}"),
    }

    let (_, seq) = world.status();
    match world.ask(Request::Send {
        conversation: key(GRACE),
        client_id: "three".into(),
        text: "picnic".into(),
        reply_to: None,
        with: Outgoing {
            files,
            ..Outgoing::default()
        },
    }) {
        Response::Sent { message } => {
            assert!(matches!(message.state, SendState::Pending), "{message:?}")
        }
        other => panic!("{other:?}"),
    }
    for (name, len) in [("one.txt", 3), ("two.txt", 4), ("three.txt", 5)] {
        world.heard(&format!("file {GRACE} {name} {len} picnic"));
    }
    let sent = world.until("the three files", || {
        world.messages(GRACE).into_iter().find(|message| {
            message.text == "picnic"
                && message.attachments.len() == 3
                && message
                    .attachments
                    .iter()
                    .all(|file| file.file.id.starts_with("messages:"))
        })
    });
    let one = sent
        .attachments
        .iter()
        .find(|file| file.name == "one.txt")
        .expect("one.txt");
    let path = one.file.path.as_deref().expect("one.txt on disk");
    assert_eq!(std::fs::read(path).unwrap(), b"aaa");
    world.changed(seq, "upload progress", |change| match change {
        Change::Upload {
            client_id,
            sent,
            total,
            ..
        } if client_id == "three" && *sent == *total && *total == 12 => Some(()),
        _ => None,
    });

    world.steer("hold");
    world.heard("hold");
    let later = dir.join("later.txt");
    std::fs::write(&later, b"zzzz").unwrap();
    match world.ask(Request::Send {
        conversation: key(GRACE),
        client_id: "stop".into(),
        text: "nope".into(),
        reply_to: None,
        with: Outgoing {
            files: vec![OutgoingFile {
                alt: String::new(),
                path: later.to_string_lossy().into_owned(),
                name: "later.txt".into(),
                spoiler: false,
                as_file: false,
                original: false,
                view_once: false, media: None,
            }],
            ..Outgoing::default()
        },
    }) {
        Response::Sent { .. } => {}
        other => panic!("{other:?}"),
    }
    assert_eq!(
        world.ask(Request::CancelSend {
            conversation: key(GRACE),
            client_id: "stop".into(),
        }),
        Response::Ok
    );
    world.steer("go");
    world.until("the cancelled send", || {
        world.messages(GRACE).into_iter().find(|message| {
            message.client_id.as_deref() == Some("stop")
                && matches!(&message.state, SendState::Failed { reason } if reason == "Cancelled")
        })
    });
    assert!(
        !world.calls().iter().any(|call| call.contains("later.txt")),
        "{:?}",
        world.calls()
    );
}

#[test]
fn an_archived_chat_leaves_the_main_list_and_spam_does_not_notify() {
    let world = World::linked();
    world.connected();
    assert!(world.home(Shelf::Main).iter().any(|row| row.key.id == GRACE));

    world.steer("archive grace");
    world.until("Grace on the archive shelf", || {
        world
            .home(Shelf::Archive)
            .iter()
            .any(|row| row.key.id == GRACE)
            .then_some(())
    });
    assert!(world.home(Shelf::Main).iter().all(|row| row.key.id != GRACE));
    // A later update that does not repeat the status must not put the chat back.
    world.steer("again grace");
    world.until("a status-less update kept the archive", || {
        world
            .conversation(GRACE)
            .filter(|row| row.archived && row.title == "Grace Ombra still")
    });
    assert!(world.home(Shelf::Main).iter().all(|row| row.key.id != GRACE));

    let attention = world.attention();
    world.steer("spam alan");
    world.until("Alan behind requests", || {
        world
            .home(Shelf::Requests)
            .iter()
            .any(|row| row.key.id == ALAN)
            .then_some(())
    });
    assert!(world.home(Shelf::Main).iter().all(|row| row.key.id != ALAN));
    world.steer("incoming alan a blocked note");
    world.arrived(ALAN, "a blocked note");
    let spam = world.conversation(ALAN).expect("the spam chat");
    assert_eq!(spam.special, Special::Request);
    assert_eq!(
        world.attention(),
        attention,
        "a spam chat raises no badge and posts no notification"
    );
}

#[test]
fn blocking_a_person_asks_the_phone() {
    let world = World::linked();
    world.connected();
    match world.ask(Request::Relate {
        person: key(GRACE),
        action: RelateAction::Block,
    }) {
        Response::Ok => {}
        other => panic!("{other:?}"),
    }
    world.heard(&format!("block {GRACE}"));
    let blocked = world.until("Grace off the main list", || {
        world.conversation(GRACE).filter(|row| row.special == Special::Request)
    });
    assert!(blocked.special == Special::Request);
    assert!(world.home(Shelf::Main).iter().all(|row| row.key.id != GRACE));
}

#[test]
fn pairing_uses_google_browser_then_phone_emoji_confirmation() {
    let world = World::start(None);
    assert!(world
        .status()
        .0
        .iter()
        .all(|status| status.key.network != Network::Messages || status.link == Link::SignedOut));
    let (_, seq) = world.status();
    assert!(matches!(world.sign_in(None), SignInStep::Browser { waiting: false, .. }));
    world.sign_in(Some(SignInInput::OpenBrowser));
    let first = world.until("an emoji", || match world.sign_in(None) {
        SignInStep::Emoji { emoji } if !emoji.is_empty() => Some(emoji),
        _ => None,
    });
    assert!(
        !first.starts_with("https://"),
        "{first}"
    );
    let typed = world.sign_in(Some(SignInInput::UsePhone));
    assert!(
        matches!(&typed, SignInStep::Emoji { emoji } if *emoji == first),
        "{typed:?}"
    );
    world.steer_link("expire");
    let second = world.changed(seq, "a fresh emoji", |change| match change {
        Change::SignIn {
            network: Network::Messages,
            step: SignInStep::Emoji { emoji },
        } if !emoji.is_empty() && *emoji != first => Some(emoji.clone()),
        _ => None,
    });
    assert_ne!(first, second);

    let (_, seq) = world.status();
    world.steer_link("confirm");
    let done = world.changed(seq, "the emoji confirmation", |change| match change {
        Change::SignIn {
            network: Network::Messages,
            step: SignInStep::Done { account },
        } => Some(account.clone()),
        _ => None,
    });
    assert_eq!(done, Some(account()));
    world.connected();
}

#[test]
fn google_pairing_can_be_cancelled_and_restarted() {
    let world = World::start(None);
    assert!(matches!(world.sign_in(None), SignInStep::Browser { waiting: false, .. }));
    world.sign_in(Some(SignInInput::OpenBrowser));
    world.until("the emoji challenge", || matches!(world.sign_in(None), SignInStep::Emoji { .. }).then_some(()));
    world.ask(Request::SignInCancel { network: Network::Messages });
    assert!(matches!(world.sign_in(Some(SignInInput::OpenBrowser)), SignInStep::Failed { .. }));
    assert!(matches!(world.sign_in(None), SignInStep::Browser { waiting: false, .. }));
    world.heard("pairing stopped");
    world.sign_in(Some(SignInInput::OpenBrowser));
    world.until("the restarted emoji challenge", || matches!(world.sign_in(None), SignInStep::Emoji { .. }).then_some(()));
    let (_, seq) = world.status();
    world.steer_link("confirm");
    world.changed(seq, "restarted pairing completion", |change| match change {
        Change::SignIn { network: Network::Messages, step: SignInStep::Done { .. } } => Some(()),
        _ => None,
    });
    world.connected();
}

#[test]
fn google_pairing_failure_is_reported_without_adopting_an_account() {
    let world = World::start(None);
    world.sign_in(None);
    world.sign_in(Some(SignInInput::OpenBrowser));
    world.until("the emoji challenge", || matches!(world.sign_in(None), SignInStep::Emoji { .. }).then_some(()));
    let (_, seq) = world.status();
    world.steer_link("fail");
    world.changed(seq, "pairing failure", |change| match change {
        Change::SignIn { network: Network::Messages, step: SignInStep::Failed { reason } } => Some(reason.clone()),
        _ => None,
    });
    assert!(world.status().0.iter().all(|status| status.key.network != Network::Messages || status.link == Link::SignedOut));
}

#[test]
fn an_sms_chat_says_text_and_an_encrypted_rcs_chat_does_not_claim_this_computer_holds_the_keys() {
    let world = World::linked();
    world.connected();
    world.steer("sms grace");
    let sms = world.until("the text label", || {
        world
            .conversation(GRACE)
            .filter(|row| row.topic == "Text message")
    });
    assert_eq!(sms.encryption, Encryption::Unknown);
    world.ask(Request::Typing {
        conversation: key(GRACE),
        activity: protocol::Compose::Typing,
    });
    let quiet = Instant::now() + Duration::from_secs(1);
    while Instant::now() < quiet {
        assert!(
            !world.calls().iter().any(|call| call.starts_with("typing ")),
            "an SMS chat told the phone we were typing"
        );
        sleep(Duration::from_millis(50));
    }
    world.steer("tick grace");
    sleep(Duration::from_millis(400));
    assert!(!world.conversation(GRACE).unwrap().seen);

    world.steer("sealed grace");
    let rcs = world.until("the encrypted RCS label", || {
        world.conversation(GRACE).filter(|row| {
            row.topic.contains("RCS message") && row.topic.contains("Encrypted between phones")
        })
    });
    assert_eq!(rcs.encryption, Encryption::Unknown);
    world.ask(Request::Typing {
        conversation: key(GRACE),
        activity: protocol::Compose::Typing,
    });
    world.heard(&format!("typing {GRACE}"));
    world.steer("tick grace");
    world.until("the read tick", || {
        world.conversation(GRACE).filter(|row| row.seen)
    });

    world.steer("mms grace a picture");
    world.until("the MMS tag", || {
        world
            .messages(GRACE)
            .into_iter()
            .find(|message| message.text == "MMS" && message.kind == MessageKind::System)
    });

    world.steer("sms grace");
    let dir = world.dir.join("outbox");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("note.txt");
    std::fs::write(&path, b"hello").unwrap();
    match world.ask(Request::Send {
        conversation: key(GRACE),
        client_id: "mms-warn".into(),
        text: String::new(),
        reply_to: None,
        with: Outgoing {
            files: vec![OutgoingFile {
                alt: String::new(),
                path: path.to_string_lossy().into_owned(),
                name: "note.txt".into(),
                spoiler: false,
                as_file: false,
                original: false,
                view_once: false, media: None,
            }],
            ..Outgoing::default()
        },
    }) {
        Response::Sent { .. } => {}
        other => panic!("{other:?}"),
    }
    world.until("the MMS warning", || {
        world
            .messages(GRACE)
            .into_iter()
            .find(|message| message.text == "Sends as MMS; may be compressed")
    });
}

#[test]
fn a_quiet_phone_holds_a_text_until_the_phone_answers() {
    chatd::adapters::messages::prove_phone_quiet().expect("the quiet-phone check");
    let world = World::linked();
    world.connected();
    world.steer("silent");
    world.heard("silent");
    let while_quiet = world.calls().iter().filter(|call| call.starts_with("history ")).count();
    let pending = world.send(GRACE, "held-1", "On my way.");
    assert!(matches!(pending.state, SendState::Pending), "{pending:?}");
    let waiting = |text: &str| {
        world.messages(GRACE).into_iter().find(|message| {
            message.text == text
                && matches!(&message.state, SendState::Failed { reason } if reason == chatd::adapters::messages::WAITING)
        })
    };
    world.until("the first text to wait", || waiting("On my way."));
    world.send(GRACE, "held-2", "Still here.");
    world.until("the second text to wait", || waiting("Still here."));
    world.until("the phone banner while the relay stays up", || {
        let (accounts, _) = world.status();
        accounts.into_iter().find(|status| status.key.account == ME).and_then(|status| {
            (status.link == Link::Connected
                && status.required == chatd::adapters::messages::CANT_REACH)
                .then_some(())
        })
    });
    assert_eq!(
        world.calls().iter().filter(|call| call.starts_with("history ")).count(),
        while_quiet,
        "a quiet phone was asked for history: {:?}",
        world.calls()
    );
    assert!(
        world.calls().iter().all(|call| !call.starts_with("send ")),
        "a quiet phone was asked to send: {:?}",
        world.calls()
    );
    world.steer("answer");
    world.until("the held texts to go, then the history", || {
        let calls = world.calls();
        let first = calls.iter().position(|call| call == "send phone-grace On my way.")?;
        let second = calls.iter().position(|call| call == "send phone-grace Still here.")?;
        let between = calls.iter().enumerate().any(|(index, call)| {
            index > first && index < second && call.starts_with("history ")
        });
        let later = calls
            .iter()
            .enumerate()
            .any(|(index, call)| index > second && call.starts_with("history "));
        let earlier = calls.iter().take(first).any(|call| call.starts_with("history "));
        (first < second && !between && (later || earlier)).then_some(())
    });
    world.until("both texts to be sent", || {
        let messages = world.messages(GRACE);
        let first = messages.iter().find(|message| message.text == "On my way.")?;
        let second = messages.iter().find(|message| message.text == "Still here.")?;
        (first.state == SendState::Sent && second.state == SendState::Sent).then_some(())
    });
    world.until("the banner to clear", || {
        let (accounts, _) = world.status();
        accounts.into_iter().find(|status| status.key.account == ME).and_then(|status| {
            (status.link == Link::Connected && status.required.is_empty()).then_some(())
        })
    });
}

#[test]
fn scrolling_back_reads_every_message_and_then_stops_asking() {
    let world = World::many();
    world.connected();
    let oldest = |messages: &[Message]| {
        messages
            .iter()
            .min_by_key(|message| message.sent)
            .map(|message| message.id.clone())
            .unwrap_or_default()
    };
    let first = world.until("the newest forty", || {
        let lines = world.lines();
        (lines.len() >= 40).then_some(lines)
    });
    let _ = world.before(&oldest(&first));
    world.until("the next forty", || (world.lines().len() >= 80).then_some(()));
    let mid = world.lines();
    let _ = world.before(&oldest(&mid));
    let all = world.until("all one hundred", || {
        let lines = world.lines();
        (lines.len() == 100).then_some(lines)
    });
    assert_eq!(all.first().map(|message| message.text.as_str()), Some("line 1"));
    assert_eq!(all.last().map(|message| message.text.as_str()), Some("line 100"));
    let calls = world.calls();
    assert!(
        calls.iter().any(|call| call == "history phone-grace m-0061"),
        "the second page did not start after the first: {calls:?}"
    );
    assert!(
        calls.iter().any(|call| call == "history phone-grace m-0021"),
        "the last page did not start after the second: {calls:?}"
    );
    let asked = world.asked(GRACE);
    let _ = world.before(&oldest(&all));
    world.ask(Request::Typing {
        conversation: key(GRACE),
        activity: protocol::Compose::Typing,
    });
    world.heard(&format!("typing {GRACE}"));
    let after = world.asked(GRACE);
    assert_eq!(
        after, asked,
        "a third scroll asked the phone again: {:?}",
        world.calls()
    );
}

#[test]
fn an_rcs_reply_quotes_the_original_and_an_sms_reply_stays_plain() {
    let world = World::linked();
    world.connected();
    world.steer("rcs grace");
    world.until("the RCS label", || {
        world.conversation(GRACE).filter(|row| row.topic == "RCS message")
    });
    world.steer("incoming grace See you at seven");
    let original = world.arrived(GRACE, "See you at seven");

    let _ = world.send_reply(GRACE, "reply-1", "On my way", Some(&original.id));
    let sent = world.until("the reply to land", || {
        world.messages(GRACE).into_iter().find(|message| {
            message.text == "On my way" && message.state == SendState::Sent
        })
    });
    let quote = sent.reply_to.expect("the sent reply keeps its quote");
    assert_eq!(quote.id, original.id);
    assert_eq!(quote.snippet, "See you at seven");
    assert_eq!(quote.sender, "Grace Ombra");
    world.heard(&format!("reply {GRACE} {}", original.id));
    world.heard(&format!("send {GRACE} On my way"));

    world.steer(&format!("quote grace {} I'll be there", original.id));
    let heard = world.arrived(GRACE, "I'll be there");
    let heard_quote = heard.reply_to.expect("the incoming reply shows its quote");
    assert_eq!(heard_quote.id, original.id);
    assert_eq!(heard_quote.snippet, "See you at seven");
    assert_eq!(heard_quote.sender, "Grace Ombra");

    let dir = world.dir.join("outbox");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("note.txt");
    std::fs::write(&path, b"hello").unwrap();
    match world.ask(Request::Send {
        conversation: key(GRACE),
        client_id: "reply-file".into(),
        text: "the notes".into(),
        reply_to: Some(original.id.clone()),
        with: Outgoing {
            files: vec![OutgoingFile {
                alt: String::new(),
                path: path.to_string_lossy().into_owned(),
                name: "note.txt".into(),
                spoiler: false,
                as_file: false,
                original: false,
                view_once: false, media: None,
            }],
            ..Outgoing::default()
        },
    }) {
        Response::Sent { .. } => {}
        other => panic!("{other:?}"),
    }
    world.heard(&format!("file {GRACE} note.txt 5 the notes"));
    world.heard(&format!("reply {GRACE} {}", original.id));
    let filed = world.until("the file reply to land", || {
        world.messages(GRACE).into_iter().find(|message| {
            message.text == "the notes" && message.state == SendState::Sent
        })
    });
    assert_eq!(filed.reply_to.as_ref().map(|quote| quote.id.as_str()), Some(original.id.as_str()));

    world.steer("sms grace");
    world.until("the text label", || {
        world.conversation(GRACE).filter(|row| row.topic == "Text message")
    });
    let before = world.calls().iter().filter(|call| call.starts_with("reply ")).count();
    let _ = world.send_reply(GRACE, "reply-sms", "Still coming", Some(&original.id));
    let plain = world.until("the SMS send to land", || {
        world.messages(GRACE).into_iter().find(|message| {
            message.text == "Still coming" && message.state == SendState::Sent
        })
    });
    assert!(plain.reply_to.is_none(), "an SMS send kept a quote the phone cannot carry: {plain:?}");
    world.heard(&format!("send {GRACE} Still coming"));
    let after = world.calls().iter().filter(|call| call.starts_with("reply ")).count();
    assert_eq!(after, before, "an SMS chat was handed a reply reference: {:?}", world.calls());
}

#[test]
fn a_revoked_phone_signs_out_and_does_not_connect_again() {
    let world = World::linked();
    world.connected();
    let lists = world.calls().iter().filter(|call| *call == "list").count();
    world.steer("revoke");
    world.until("Messages to ask to pair again", || {
        world.status().0.into_iter().find(|account| {
            account.key.network == Network::Messages
                && account.link == Link::Expired
                && account.detail.contains("Pair again")
        })
    });
    sleep(Duration::from_millis(400));
    let later = world.calls().iter().filter(|call| *call == "list").count();
    assert_eq!(later, lists);
}

#[test]
fn a_phone_revoked_while_offline_does_not_keep_connecting() {
    let world = World::linked();
    world.connected();
    world.steer("revoke-offline");
    world.until("Messages to ask to pair again", || {
        world.status().0.into_iter().find(|account| {
            account.key.network == Network::Messages
                && account.link == Link::Expired
                && account.detail.contains("Pair again")
        })
    });
    let connects = world.calls().iter().filter(|call| *call == "connect").count();
    assert_eq!(connects, 1);
    sleep(Duration::from_millis(400));
    let connects = world.calls().iter().filter(|call| *call == "connect").count();
    assert_eq!(connects, 1);
}

#[test]
fn two_auth_refusals_sign_out_and_one_does_not() {
    let world = World::linked();
    world.connected();
    let lists = world.calls().iter().filter(|call| *call == "list").count();
    world.steer("auth");
    world.until("Messages to connect again after one refusal", || {
        let listed = world.calls().iter().filter(|call| *call == "list").count();
        (listed > lists).then_some(())
    });
    assert!(world.status().0.iter().all(|account| account.link != Link::Expired));
    world.steer("auth");
    world.until("Messages to ask to pair again", || {
        world.status().0.into_iter().find(|account| {
            account.key.network == Network::Messages
                && account.link == Link::Expired
                && account.detail.contains("Pair again")
        })
    });
}

#[test]
fn a_failed_send_is_one_message_and_try_again_uses_the_phone_copy() {
    let world = World::linked();
    world.connected();
    let pending = world.send(GRACE, "c-fail", "too big");
    assert!(matches!(pending.state, SendState::Pending), "{pending:?}");
    world.heard(&format!("send {GRACE} too big"));
    world.until("the pending row", || {
        world.messages(GRACE).into_iter().find(|message| message.id == "c-fail" && message.text == "too big")
    });
    world.steer("status 13");
    let failed = world.until("the failure", || {
        world.messages(GRACE).into_iter().find(|message| {
            message.text == "too big" && matches!(message.state, SendState::Failed { .. })
        })
    });
    assert_eq!(failed.id, "c-fail");
    match &failed.state {
        SendState::Failed { reason } => assert!(reason.contains("too large"), "{reason}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(world.messages(GRACE).iter().filter(|message| message.text == "too big").count(), 1);
    let sends = world.calls().iter().filter(|call| call.starts_with("send ")).count();
    match world.ask(Request::Retry { conversation: key(GRACE), client_id: "c-fail".into() }) {
        Response::Sent { message } => assert!(matches!(message.state, SendState::Pending), "{message:?}"),
        other => panic!("{other:?}"),
    }
    world.until("the phone copy is sent again", || {
        world.calls().iter().any(|call| call.starts_with("resend phone-")).then_some(())
    });
    let calls = world.calls();
    assert_eq!(calls.iter().filter(|call| call.starts_with("send ")).count(), sends);
    assert_eq!(calls.iter().filter(|call| call.starts_with("resend ")).count(), 1);

    world.send(GRACE, "c-wait", "on its way");
    world.heard(&format!("send {GRACE} on its way"));
    world.until("the waiting row", || world.messages(GRACE).into_iter().find(|message| message.id == "c-wait"));
    world.steer("status 5");
    world.until("still sending", || {
        world.messages(GRACE).into_iter().find(|message| {
            message.id == "c-wait" && matches!(message.state, SendState::Pending)
        })
    });
    world.steer("status 8");
    let quiet = world.until("no service", || {
        world.messages(GRACE).into_iter().find(|message| {
            message.id == "c-wait" && matches!(message.state, SendState::Failed { .. })
        })
    });
    match quiet.state {
        SendState::Failed { reason } => assert!(reason.contains("No service"), "{reason}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(world.messages(GRACE).iter().filter(|message| message.id == "c-wait").count(), 1);
}

#[test]
fn a_text_deleted_on_the_phone_leaves_and_delete_reaches_the_phone() {
    let world = World::linked();
    world.connected();
    world.steer("incoming grace hi");
    let mine = world.arrived(GRACE, "hi");
    match world.ask(Request::Delete {
        conversation: key(GRACE),
        message_id: mine.id.clone(),
        scope: protocol::DeleteScope::Me,
    }) {
        Response::Ok => {}
        other => panic!("{other:?}"),
    }
    world.heard(&format!("delete {}", mine.id));
    world.steer("incoming grace hello");
    let message = world.arrived(GRACE, "hello");
    world.steer(&format!("erase grace {}", message.id));
    world.until("the text deleted on the phone", || {
        (!world.messages(GRACE).iter().any(|item| item.id == message.id)).then_some(())
    });
    world.steer("joined grace");
    world.until("someone joined", || {
        world
            .messages(GRACE)
            .into_iter()
            .find(|item| item.text == "Someone joined" && item.kind == MessageKind::System)
    });
    world.steer("gone grace");
    world.until("the chat deleted on the phone", || match world.conversation(GRACE) {
        None => Some(()),
        Some(_) => None,
    });
}

#[test]
fn a_messages_account_deletes_for_me_alone() {
    let world = World::linked();
    world.connected();
    let (accounts, _) = world.status();
    let mine = accounts.iter().find(|status| status.key == account()).expect("Messages account");
    // An SMS cannot be unsent. With `delete` set as well, the window offered "Delete for
    // everyone" on our own texts and said they leave for both sides.
    assert!(!mine.can.delete && mine.can.delete_for_me, "{:?}", mine.can);

    // The phone is asked for that scope only. For everyone the delete is refused in words,
    // the text stays and the phone hears nothing of it.
    world.steer("incoming grace hi");
    let text = world.arrived(GRACE, "hi");
    match world.ask(Request::Delete {
        conversation: key(GRACE),
        message_id: text.id.clone(),
        scope: protocol::DeleteScope::Everyone,
    }) {
        Response::Error { detail, .. } => assert!(detail.contains("only delete messages for you"), "{detail}"),
        other => panic!("a text was unsent: {other:?}"),
    }
    assert!(
        world.messages(GRACE).iter().any(|item| item.id == text.id),
        "a refused delete removed the text"
    );
    assert!(
        world.calls().iter().all(|call| !call.starts_with("delete ")),
        "the phone was asked to unsend a text: {:?}",
        world.calls()
    );
}

#[test]
fn three_texts_count_as_three_and_a_chat_read_on_the_phone_clears() {
    let world = World::linked();
    world.connected();
    let club = world.conversation(CLUB).unwrap();
    assert_eq!(club.unread, 0, "a flag with no messages was shown as a count");
    for text in ["a", "bb", "ccc"] {
        world.steer(&format!("incoming grace {text}"));
        world.arrived(GRACE, text);
    }
    assert_eq!(world.conversation(GRACE).unwrap().unread, 3);
    world.steer("hold grace");
    let held = world.until("the unread flag", || {
        world.conversation(GRACE).filter(|row| row.title == "Held")
    });
    assert_eq!(held.unread, 3, "the unread flag replaced the count with 1");
    world.steer("read grace");
    let read = world.until("the chat read on the phone", || {
        world.conversation(GRACE).filter(|row| row.title == "Read")
    });
    assert_eq!(read.unread, 0);
}

#[test]
fn signing_out_asks_the_phone_to_drop_this_computer_once() {
    let world = World::google();
    world.connected();
    // Asked and answered: there is nothing to tell the person.
    assert_eq!(world.sign_out(), "");
    world.heard("unpair");
    assert_eq!(
        world.calls().iter().filter(|call| *call == "unpair").count(),
        1
    );
}

#[test]
fn signing_out_offline_says_the_phone_may_still_list_this_computer() {
    let world = World::offline_phone();
    // The socket answers before the account's threads exist. Wait until the phone is unreachable.
    world.heard("offline");
    assert_eq!(world.sign_out(), STILL_LISTED);
    world.heard(STILL_LISTED);
}

#[test]
fn signing_out_a_qr_pairing_says_the_phone_may_still_list_this_computer() {
    // Paired by QR code: there is no pairing attempt to revoke, so the phone is never asked.
    let world = World::linked();
    world.connected();
    assert_eq!(world.sign_out(), STILL_LISTED);
    assert!(
        !world.calls().iter().any(|call| call == "unpair"),
        "the phone was asked: {:#?}",
        world.calls()
    );
}

#[test]
fn signing_out_to_a_phone_that_does_not_answer_says_the_phone_may_still_list_this_computer() {
    let world = World::google();
    world.connected();
    // The phone stops answering, as one that is off or out of reach does.
    world.steer("silent");
    world.heard("silent");
    assert_eq!(world.sign_out(), STILL_LISTED);
}

#[test]
fn signing_in_again_gives_the_unpair_an_attempt_only_through_the_google_account() {
    // One chatd, as the window has: signed out, then signed in again, each way once.
    let world = World::start(None);
    // Through the Google account: the pairing names an attempt, so the phone is asked to
    // revoke it, and it answers.
    assert!(matches!(world.sign_in(None), SignInStep::Browser { waiting: false, .. }));
    world.sign_in(Some(SignInInput::OpenBrowser));
    world.until("the emoji challenge", || matches!(world.sign_in(None), SignInStep::Emoji { .. }).then_some(()));
    world.steer_link("confirm");
    world.connected();
    assert_eq!(world.sign_out(), "");
    world.heard("unpair");
    // Through a QR code: no attempt, so the phone is not asked, and the sign-out says so.
    assert!(matches!(world.sign_in(None), SignInStep::Browser { waiting: false, .. }));
    world.sign_in(Some(SignInInput::UseQr));
    world.until("the QR code", || matches!(world.sign_in(None), SignInStep::Qr { link, .. } if !link.is_empty()).then_some(()));
    world.steer_link("confirm");
    world.connected();
    assert_eq!(world.sign_out(), STILL_LISTED);
    assert_eq!(world.calls().iter().filter(|call| *call == "unpair").count(), 1, "{:#?}", world.calls());
}

#[test]
fn a_video_is_a_video_and_a_voice_note_has_a_waveform() {
    chatd::adapters::messages::prove_message_media().expect("a video and a voice note");
    let world = World::linked();
    world.connected();

    world.steer("video grace");
    let clip = world.arrived(GRACE, "clip");
    let video = &clip.attachments[0];
    assert_eq!(video.file.kind, MediaKind::Video);
    assert_eq!(video.duration, 2);
    assert!(video.thumb.is_none());
    assert!(video.waveform.is_empty());
    assert!(video.file.path.is_some());

    world.steer("poster grace");
    let poster = world.arrived(GRACE, "poster");
    let shown = &poster.attachments[0];
    assert_eq!(shown.file.kind, MediaKind::Video);
    let thumb = shown.thumb.as_ref().expect("the still is the poster");
    assert_eq!(thumb.kind, MediaKind::Image);
    assert!(thumb.path.is_some());
    assert!(shown.file.path.is_none());

    world.steer("voice grace");
    let voice = world.arrived(GRACE, "voice");
    let note = &voice.attachments[0];
    assert_eq!(note.file.kind, MediaKind::Audio);
    assert_eq!(note.mime, "audio/amr");
    assert_eq!(note.duration, 1);
    assert!(note.waveform.iter().any(|bar| *bar != 0));
}

#[test]
fn an_older_line_is_found_without_opening_the_chat() {
    let world = World::many();
    world.connected();
    let hit = |query: &str, conversation: Option<Key>| match world.ask(Request::SearchMessages {
        conversation,
        network: Some(Network::Messages),
        space: None,
        query: query.into(),
        limit: 10,
    }) {
        Response::MessageHits { hits, .. } => hits.into_iter().any(|hit| hit.message_id == "m-0011"),
        _ => false,
    };
    world.until("the 90th-newest line", || {
        hit("line 11", Some(key(GRACE))).then_some(())
    });
    assert!(
        hit("line 11", None),
        "the account search missed the older line: {:?}",
        world.calls()
    );
    world.heard("history phone-grace m-0021");
    let mut since = Instant::now();
    let mut seen = world.calls().len();
    world.until("the fill to stop", || {
        let now = world.calls().len();
        if now != seen {
            seen = now;
            since = Instant::now();
            return None;
        }
        (since.elapsed() > Duration::from_millis(500)).then_some(())
    });
    match world.ask(Request::Shared {
        conversation: key(GRACE),
        kind: SharedKind::Media,
        before: None,
        limit: 20,
        search: true,
    }) {
        Response::Shared { items, complete, .. } => {
            assert!(complete, "a finished chat was not the whole list");
            assert!(
                items.iter().any(|item| item.message_id == "m-0011"),
                "the older photo was not in the shared list: {items:?}"
            );
        }
        other => panic!("the shared list was not served: {other:?}"),
    }
}

#[test]
fn a_direct_messages_chat_hands_off_to_tel_and_a_group_has_no_call() {
    let world = World::linked();
    world.connected();
    let grace = world.conversation(GRACE).expect("Grace row");
    let club = world.conversation(CLUB).expect("Club row");
    assert_eq!(grace.call, CallSupport::Handoff);
    assert_eq!(club.call, CallSupport::None);

    match world.ask(Request::Handoff { conversation: key(GRACE) }) {
        Response::Link { url } => assert_eq!(url, "tel:+15550100002"),
        other => panic!("expected tel: handoff, got {other:?}"),
    }
    match world.ask(Request::Handoff { conversation: key(CLUB) }) {
        Response::Error { code: ErrorCode::Unsupported | ErrorCode::Refused, .. } => {}
        other => panic!("expected group handoff to be refused, got {other:?}"),
    }
}

#[test]
fn a_messages_group_answers_its_members_and_info() {
    let world = World::linked();
    world.connected();
    match world.ask(Request::Members {
        conversation: key(CLUB),
        offset: 0,
        limit: 20,
    }) {
        Response::Members { members, .. } => {
            assert_eq!(members.len(), 3, "expected 3 group members: {members:?}");
            let names: Vec<&str> = members.iter().map(|m| m.name.as_str()).collect();
            assert!(names.contains(&"Ada Quill"), "{names:?}");
            assert!(names.contains(&"Grace Ombra"), "{names:?}");
            assert!(names.contains(&"Alan Ferro"), "{names:?}");
        }
        other => panic!("expected Members, got {other:?}"),
    }
    match world.ask(Request::ConversationInfo { conversation: key(CLUB) }) {
        Response::ConversationInfo { info } => {
            assert_eq!(info.members, Some(3));
        }
        other => panic!("expected ConversationInfo, got {other:?}"),
    }
}

#[test]
fn typing_resolves_a_raw_number_to_the_contact_name() {
    let world = World::linked();
    world.connected();

    let (_, since) = world.status();
    world.steer(&format!("typing-raw {GRACE} +15550100002"));
    let direct_typists = world.changed(since, "1:1 raw typing", |change| match change {
        Change::Typing { conversation, typists } if conversation.id == GRACE && !typists.is_empty() => Some(typists.clone()),
        _ => None,
    });
    assert_eq!(direct_typists.len(), 1);
    // Under Grace's participant id, as her messages are, so one arriving clears the line.
    assert_eq!(direct_typists[0].id, "participant-grace");
    assert_eq!(direct_typists[0].name, "Grace Ombra");

    let (_, since) = world.status();
    world.steer(&format!("typing-raw {CLUB} +15550100002"));
    let group_typists = world.changed(since, "group raw typing", |change| match change {
        Change::Typing { conversation, typists } if conversation.id == CLUB && !typists.is_empty() => Some(typists.clone()),
        _ => None,
    });
    assert!(
        group_typists.iter().any(|t| t.name == "Grace Ombra"),
        "expected Grace Ombra in group typists: {group_typists:?}"
    );

    let (_, since) = world.status();
    world.steer(&format!("typing-raw {CLUB} +15550199999"));
    let unknown_typists = world.changed(since, "unknown raw typing", |change| match change {
        Change::Typing { conversation, typists } if conversation.id == CLUB && typists.iter().any(|t| t.name == "Someone" || t.name.contains("99999")) => Some(typists.clone()),
        _ => None,
    });
    assert!(
        unknown_typists.iter().any(|t| t.name == "Someone"),
        "expected unknown number to show Someone: {unknown_typists:?}"
    );
    assert!(
        !unknown_typists.iter().any(|t| t.name.contains("99999")),
        "raw phone number leaked into typist name: {unknown_typists:?}"
    );

    // Our own number typing is us, not Grace: no line is drawn for it. Alan's line after it
    // marks where the phone's events end.
    let (_, since) = world.status();
    world.steer(&format!("typing-raw {GRACE} +15550100001"));
    world.steer(&format!("typing-raw {CLUB} +15550100001"));
    world.steer(&format!("typing-raw {ALAN} +15550199999"));
    let ours = world.changed(since, "Alan's line after ours", |change| match change {
        Change::Typing { conversation, typists } if conversation.id == GRACE || conversation.id == CLUB => {
            typists.iter().any(|t| t.name != "Grace Ombra" || conversation.id == GRACE).then_some(true)
        }
        Change::Typing { conversation, .. } if conversation.id == ALAN => Some(false),
        _ => None,
    });
    assert!(!ours, "our own typing was drawn as someone else's");
}

#[test]
fn alphanumeric_senders_are_read_only_short_codes_stay_replyable_and_emergency_is_blocked() {
    let world = World::linked();
    world.connected();

    // Alphanumeric sender: read_only with exact reason, no call handoff.
    world.steer("noreply phone-bank BANKOTP");
    let bank = world.until("bank chat", || world.conversation("phone-bank"));
    assert!(bank.read_only, "alphanumeric sender should be read_only");
    assert_eq!(bank.read_only_reason, "This sender can't receive replies");
    assert_eq!(bank.call, CallSupport::None);
    match world.ask(Request::Send {
        conversation: key("phone-bank"),
        client_id: "no-reply-1".into(),
        text: "STOP".into(),
        reply_to: None,
        with: Default::default(),
    }) {
        Response::Error { detail, .. } => {
            assert!(detail.contains("can't receive replies"), "{detail}");
        }
        other => panic!("expected send to alphanumeric sender to be refused, got {other:?}"),
    }

    // Numeric short code: stays replyable (e.g. "STOP").
    world.steer("shortcode phone-short 89203");
    let short = world.until("short code chat", || world.conversation("phone-short"));
    assert!(!short.read_only, "numeric short code should stay replyable");

    // Verified business sender: Mark::Verified.
    world.steer("verified phone-biz Acme Bank");
    let biz = world.until("verified biz chat", || world.conversation("phone-biz"));
    assert_eq!(biz.mark, Some(protocol::Mark::Verified));

    // Emergency number: never offer call or text from tinyclient.
    world.steer("emergency phone-911 911");
    let em = world.until("emergency chat", || world.conversation("phone-911"));
    assert!(em.read_only, "emergency number must be read_only");
    assert_eq!(em.call, CallSupport::None);
    assert!(em.read_only_reason.contains("phone"), "{}", em.read_only_reason);
}

#[test]
fn incoming_rcs_edits_are_marked_and_no_edit_is_sent_from_this_computer() {
    let world = World::linked();
    world.connected();

    let (accounts, _) = world.status();
    let mine = accounts
        .iter()
        .find(|status| status.key == account())
        .expect("Messages account");
    assert!(!mine.can.edit && mine.can.edit_window == 0, "no edit control is offered");

    // Switch Grace to RCS.
    world.steer("rcs grace");
    world.until("RCS topic", || {
        world
            .conversation(GRACE)
            .filter(|row| row.topic.contains("RCS message"))
    });

    // Incoming message edited by Grace is marked edited.
    world.steer("incoming grace Typo here");
    let incoming = world.arrived(GRACE, "Typo here");
    assert!(!incoming.edited);
    world.steer(&format!("edited grace {} Fixed text", incoming.id));
    let updated = world.until("incoming edit", || {
        world
            .messages(GRACE)
            .into_iter()
            .find(|m| m.id == incoming.id && m.edited)
    });
    assert_eq!(updated.text, "Fixed text");
    assert!(updated.edited);

    // An edit of an own RCS message is refused, and nothing is asked of the phone.
    let sent = world.send(GRACE, "edit-1", "Original text");
    world.heard(&format!("send {GRACE} Original text"));
    world.until("sent settled", || {
        world
            .messages(GRACE)
            .into_iter()
            .find(|m| m.id == sent.id && m.state == SendState::Sent)
    });
    match world.ask(Request::Edit {
        conversation: key(GRACE),
        message_id: sent.id.clone(),
        text: "Edited text".into(),
        spans: Vec::new(),
        suppress_embeds: false,
        keep_attachments: None,
    }) {
        Response::Error { detail, .. } => assert!(detail.contains("on your phone"), "{detail}"),
        other => panic!("expected the edit to be refused, got {other:?}"),
    }
    let kept = world.messages(GRACE).into_iter().find(|m| m.id == sent.id).expect("the sent message");
    assert!(!kept.edited && kept.text == "Original text");
    assert!(world.calls().iter().all(|c| !c.starts_with("edit ")));
}

#[test]
fn deleting_a_chat_is_the_confirmed_delete_and_closing_one_asks_nothing() {
    let world = World::linked();
    world.connected();
    let (accounts, _) = world.status();
    let mine = accounts.iter().find(|status| status.key == account()).expect("Messages account");
    assert!(!mine.can.close_direct && mine.can.clear_history);

    assert!(matches!(world.ask(Request::CloseDirect { conversation: key(GRACE) }), Response::Error { .. }));
    assert!(matches!(
        world.ask(Request::ClearHistory { conversation: key(GRACE), delete_chat: false, revoke: false }),
        Response::Error { .. }
    ));
    assert!(world.calls().iter().all(|c| !c.starts_with("delete-chat ")));
    assert!(world.conversation(GRACE).is_some());

    assert_eq!(
        world.ask(Request::ClearHistory { conversation: key(GRACE), delete_chat: true, revoke: false }),
        Response::Ok
    );
    world.heard(&format!("delete-chat {GRACE}"));
}

#[test]
fn profile_shows_masked_number_open_group_fetches_member_avatars_and_contacts_search() {
    let world = World::linked();
    world.connected();

    // 1:1 profile shows masked phone number and accent colour.
    match world.ask(Request::Profile {
        person: key("participant-grace"),
        space: None,
    }) {
        Response::Profile { profile } => {
            assert_eq!(profile.contacts.len(), 1, "{:?}", profile.contacts);
            assert_eq!(profile.contacts[0].kind, protocol::ContactKind::Phone);
            assert_eq!(profile.contacts[0].value, "+15550100002");
            assert!(profile.contacts[0].masked, "phone number must be masked by default");
            assert_eq!(profile.accent, Some(0x34A853));
        }
        other => panic!("expected Profile, got {other:?}"),
    }

    // Opening the group requests thumbnails for group participants and populates member avatars.
    world.ask(Request::Watch(protocol::Watching {
        conversation: Some(key(CLUB)),
        ..Default::default()
    }));
    world.until("group participant avatars", || {
        match world.ask(Request::Members {
            conversation: key(CLUB),
            offset: 0,
            limit: 20,
        }) {
            Response::Members { members, .. } => {
                let alan = members.iter().find(|m| m.key.id == "participant-alan")?;
                let grace = members.iter().find(|m| m.key.id == "participant-grace")?;
                (alan.avatar.is_some() && grace.avatar.is_some()).then_some(())
            }
            _ => None,
        }
    });

    // Searching People queries the phone's address book and returns contacts with no existing chat.
    let _ = world.ask(Request::People {
        network: Some(Network::Messages),
        relation: None,
        query: Some("Linnea".into()),
        offset: 0,
        limit: 20,
    });
    world.heard("contacts");
    let linnea = world.until("Linnea Sol contact", || {
        match world.ask(Request::People {
            network: Some(Network::Messages),
            relation: None,
            query: Some("Linnea".into()),
            offset: 0,
            limit: 20,
        }) {
            Response::People { people, .. } => people.into_iter().find(|p| p.name == "Linnea Sol"),
            _ => None,
        }
    });
    assert_eq!(linnea.key.id, "participant-linnea");
}

#[test]
fn start_direct_opens_a_chat_for_a_typed_number_or_contact_and_blocks_emergency() {
    let world = World::linked();
    world.connected();

    // StartDirect with a typed phone number normalizes to E.164 and creates a row with RCS topic.
    match world.ask(Request::StartDirect {
        person: key("(555) 010-0099"),
    }) {
        Response::Conversation { conversation } => {
            assert_eq!(conversation.kind, ConversationKind::Direct);
            assert!(conversation.topic.contains("RCS message"), "{}", conversation.topic);
            let stored = world.conversation(&conversation.key.id).expect("new row stored");
            assert_eq!(stored.key, conversation.key);
        }
        other => panic!("expected Conversation, got {other:?}"),
    }
    world.heard("create +15550100099");

    // StartDirect with a phone contact id resolves their number and creates a chat.
    match world.ask(Request::StartDirect {
        person: key("participant-linnea"),
    }) {
        Response::Conversation { conversation } => {
            assert_eq!(conversation.title, "Linnea Sol");
        }
        other => panic!("expected Conversation for Linnea, got {other:?}"),
    }
    world.heard("create +15550100004");

    // StartDirect with an emergency number is refused.
    match world.ask(Request::StartDirect {
        person: key("911"),
    }) {
        Response::Error { detail, .. } => assert!(detail.contains("phone"), "{detail}"),
        other => panic!("expected emergency refusal, got {other:?}"),
    }
}

#[test]
fn create_group_starts_a_named_group_conversation_with_multiple_numbers() {
    let world = World::linked();
    world.connected();

    match world.ask(Request::CreateGroup {
        account: account(),
        members: vec![
            "participant-grace".into(),
            "participant-alan".into(),
            "(555) 010-0099".into(),
        ],
        name: Some("Weekend trip".into()),
    }) {
        Response::Conversation { conversation } => {
            assert_eq!(conversation.kind, ConversationKind::Group);
            assert_eq!(conversation.title, "Weekend trip");
            assert!(conversation.topic.contains("RCS message"), "{}", conversation.topic);
            let stored = world.conversation(&conversation.key.id).expect("group row stored");
            assert_eq!(stored.title, "Weekend trip");
        }
        other => panic!("expected group Conversation, got {other:?}"),
    }
    world.heard("create +15550100002,+15550100003,+15550100099 Weekend trip");

    // Fewer than two members is refused.
    match world.ask(Request::CreateGroup {
        account: account(),
        members: vec!["+15550100002".into()],
        name: None,
    }) {
        Response::Error { detail, .. } => assert!(detail.contains("two"), "{detail}"),
        other => panic!("expected too-few-members refusal, got {other:?}"),
    }
}

#[test]
fn a_group_started_from_the_sheet_arrives_on_the_update_stream_with_its_name_and_members() {
    let world = World::linked();
    world.connected();

    // The window draws "New group" and "+ Group" only where the account says it may.
    let can = world.status().0.into_iter().find(|status| status.key == account()).map(|status| status.can).expect("the Messages account");
    assert!(can.groups > 0, "a Messages account could not start a group: {can:?}");

    // One person is not a group, and a hundred is past what one may name. The phone hears of neither.
    let hundred: Vec<Key> = (0..100).map(|n| key(&format!("+1555010{n:04}"))).collect();
    for people in [vec![key("participant-grace")], hundred] {
        match world.ask(Request::StartGroup { account: account(), people, title: None }) {
            Response::Error { detail, .. } => assert!(detail.contains("group"), "{detail}"),
            other => panic!("expected a refusal, got {other:?}"),
        }
    }
    assert!(world.calls().iter().all(|call| !call.starts_with("create ")), "the phone was asked for a group that was refused: {:?}", world.calls());

    // The sheet's request, the one every other network's sheet sends: the people picked, and the
    // name typed under them.
    let seq = world.status().1;
    let id = match world.ask(Request::StartGroup {
        account: account(),
        people: vec![key("participant-grace"), key("participant-linnea")],
        title: Some("Weekend trip".into()),
    }) {
        Response::Conversation { conversation } => {
            assert_eq!(conversation.kind, ConversationKind::Group);
            assert_eq!(conversation.title, "Weekend trip");
            conversation.key.id
        }
        other => panic!("expected group Conversation, got {other:?}"),
    };
    world.heard("create +15550100002,+15550100004 Weekend trip");

    // The new row arrives through the update stream, which is how the window's lists hear of it.
    let arrived = world.changed(seq, "the new group on the update stream", |change| match change {
        Change::Conversation { conversation } if conversation.id == id => Some(conversation.clone()),
        _ => None,
    });
    assert_eq!((arrived.network, arrived.account.as_str()), (Network::Messages, ME));

    // The store holds it under that name with those people, and the network's own list shows it.
    let stored = world.conversation(&id).expect("the group row is stored");
    assert_eq!((stored.title.as_str(), stored.kind), ("Weekend trip", ConversationKind::Group));
    match world.ask(Request::Members { conversation: key(&id), offset: 0, limit: 20 }) {
        Response::Members { members, .. } => {
            let names: Vec<&str> = members.iter().map(|member| member.name.as_str()).collect();
            assert_eq!(names, ["Ada Quill", "Grace Ombra", "Linnea Sol"]);
        }
        other => panic!("expected Members, got {other:?}"),
    }
    assert!(world.home(Shelf::Main).iter().any(|row| row.key.id == id), "the Messages home does not list the new group");
}

#[test]
fn a_new_groups_transport_comes_from_the_chats_already_read() {
    let world = World::linked();
    world.connected();
    let transport = |members: &[&str]| {
        match world.ask(Request::GroupTransport {
            account: account(),
            members: members.iter().map(|member| (*member).to_owned()).collect(),
        }) {
            Response::GroupTransport { transport } => Ok(transport),
            Response::Error { detail, .. } => Err(detail),
            other => panic!("expected GroupTransport, got {other:?}"),
        }
    };

    // Nothing has said how Grace or Alan are reached, so chatd cannot say yet.
    assert_eq!(transport(&["participant-grace", "participant-alan"]), Ok(GroupTransport::Unknown));

    // Grace's chat is RCS, but no chat with Alan was read: still unsaid.
    world.steer("rcs grace");
    world.until("Grace's chat to say RCS", || world.conversation(GRACE).filter(|chat| chat.topic.contains("RCS message")).map(drop));
    assert_eq!(transport(&["participant-grace", "participant-alan"]), Ok(GroupTransport::Unknown));

    // A chat with Alan is read, RCS as well: the group will be an RCS chat.
    match world.ask(Request::StartDirect { person: key("participant-alan") }) {
        Response::Conversation { conversation } => assert_eq!(conversation.key.id, "phone-new-15550100003"),
        other => panic!("expected Alan's chat, got {other:?}"),
    }
    assert_eq!(transport(&["participant-grace", "participant-alan"]), Ok(GroupTransport::Rcs));
    assert_eq!(transport(&["+1 (555) 010-0002", "participant-alan"]), Ok(GroupTransport::Rcs), "a typed number is a member too");

    // The phone says Grace gets texts: one such chat makes the group MMS.
    world.steer("sms grace");
    world.until("Grace's chat to say Text", || world.conversation(GRACE).filter(|chat| chat.topic.contains("Text message")).map(drop));
    assert_eq!(transport(&["participant-grace", "participant-alan"]), Ok(GroupTransport::Mms));

    // What cannot be a group is refused in the words of a group that cannot be made, and the
    // phone is asked for nothing. (Its background read of a new chat's history is not that.)
    let asked = |calls: Vec<String>| calls.into_iter().filter(|call| call.starts_with("create ") || call == "contacts").collect::<Vec<_>>();
    let before = asked(world.calls());
    assert!(transport(&["participant-grace"]).unwrap_err().contains("two"), "one person is not a group");
    assert!(transport(&["participant-grace", "911"]).unwrap_err().contains("Emergency"), "an emergency number is never texted");
    assert_eq!(asked(world.calls()), before, "asking what a group would be reached the phone");
}

#[test]
fn a_finished_contacts_search_is_announced_so_the_lists_read_what_the_phone_found() {
    let world = World::linked();
    world.connected();
    let people = || Request::People {
        network: Some(Network::Messages),
        relation: None,
        query: Some("Linnea".into()),
        offset: 0,
        limit: 20,
    };
    // The store answers at once; the phone's address book is asked once the typing has paused.
    let seq = world.status().1;
    let _ = world.ask(people());
    world.heard("contacts");
    // Until the search says it ended, "Asking Messages…" stays up in the People page and in the
    // quick switcher, and neither reads the contact the phone just gave.
    world.changed(seq, "the finished search on the update stream", |change| match change {
        Change::Searched { account: who, query } if *who == account() && query == "Linnea" => Some(()),
        _ => None,
    });
    let found = world.until("Linnea Sol among the people", || match world.ask(people()) {
        Response::People { people, .. } => people.into_iter().find(|person| person.name == "Linnea Sol"),
        _ => None,
    });
    assert_eq!(found.key.id, "participant-linnea");
}

/// A page the loopback page server shows that has no title and no description.
const BARE: &str = r#"<!doctype html><html><head></head><body><p>Nothing to show here.</p></body></html>"#;

/// A page the loopback page server shows that has a title and a description, so it has a preview.
const PAGE: &str = r#"<!doctype html><html><head>
                <meta property="og:title" content="Bridge Schedule">
                <meta property="og:site_name" content="Club News">
                <meta property="og:description" content="Tuesday at seven.">
            </head><body>ok</body></html>"#;

/// A page server on loopback that chatd may look links up at, as a scratch directory lets it.
struct Pages {
    addr: std::net::SocketAddr,
    hits: Arc<AtomicUsize>,
    /// The paths asked for, oldest request first.
    requests: Arc<Mutex<Vec<String>>>,
    /// The most requests that were open at one time.
    peak: Arc<AtomicUsize>,
}

impl Pages {
    /// The paths asked for so far, oldest request first.
    fn asked(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }
}

/// Keeps every answer of a page server back until [`Gate::open`] is called. The flag says
/// whether the gate is open.
#[derive(Clone, Default)]
struct Gate(Arc<(Mutex<bool>, Condvar)>);

impl Gate {
    /// Waits while the gate is shut. Every thread that waited goes on once it is open.
    fn wait(&self) {
        let (open, wake) = &*self.0;
        let mut open = open.lock().unwrap();
        while !*open {
            open = wake.wait(open).unwrap();
        }
    }

    fn open(&self) {
        let (open, wake) = &*self.0;
        *open.lock().unwrap() = true;
        wake.notify_all();
    }
}

/// Starts one. It counts its hits, holds every answer for as long as `hold` waits, answers 404
/// to a link with `dead` in its path, [`BARE`] to one with `bare`, and [`PAGE`] to anything else.
fn pages(hold: impl Fn() + Send + Clone + 'static) -> Pages {
    use std::io::Read;
    use std::net::TcpListener;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let requests = Arc::new(Mutex::new(Vec::new()));
    let open = Arc::new(AtomicUsize::new(0));
    let (counted, highest, busy, logged) = (hits.clone(), peak.clone(), open.clone(), requests.clone());
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let (counted, highest, busy, logged, hold) = (counted.clone(), highest.clone(), busy.clone(), logged.clone(), hold.clone());
            std::thread::spawn(move || {
                counted.fetch_add(1, Ordering::SeqCst);
                highest.fetch_max(busy.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                let mut stream = stream;
                let mut request = Vec::new();
                let mut buf = [0u8; 1024];
                // The request line says which page is asked for.
                while !request.contains(&b'\n') {
                    match stream.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => request.extend_from_slice(&buf[..n]),
                    }
                }
                let path = String::from_utf8_lossy(&request).split(' ').nth(1).unwrap_or("").to_owned();
                logged.lock().unwrap().push(path);
                hold();
                // Counted out before the answer: a client that comes back at once is never two.
                busy.fetch_sub(1, Ordering::SeqCst);
                let (status, body) = if request.starts_with(b"GET /dead") {
                    ("404 Not Found", "")
                } else if request.starts_with(b"GET /bare") {
                    ("200 OK", BARE)
                } else {
                    ("200 OK", PAGE)
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            });
        }
    });
    Pages { addr, hits, requests, peak }
}

/// A page server that answers nothing until the returned `open` is called.
fn gated() -> (Pages, impl Fn() + Send + 'static) {
    let gate = Gate::default();
    let server = pages({
        let gate = gate.clone();
        move || gate.wait()
    });
    (server, move || gate.open())
}

/// Asserts that `holds` stays true for a moment, looked at every 30 ms, so that a write which
/// comes late is caught as well.
fn still(what: &str, mut holds: impl FnMut() -> bool) {
    let until = Instant::now() + Duration::from_millis(1500);
    while Instant::now() < until {
        assert!(holds(), "{what}");
        sleep(Duration::from_millis(30));
    }
}

/// How many notes the store keeps for this account, read from chatd's own file while it runs.
fn notes(dir: &std::path::Path) -> i64 {
    let db = rusqlite::Connection::open(dir.join("chat.sqlite")).unwrap();
    db.query_row("SELECT COUNT(*) FROM name WHERE account = ?1", [ME], |row| row.get(0)).unwrap()
}

#[test]
fn link_previews_unfurl_for_known_contacts_and_skip_unknown_numbers_and_spam() {
    let server = pages(|| {});
    let addr = server.addr;
    let hits = &server.hits;

    let world = World::linked();
    world.connected();

    // 1. Unknown number triggers NO fetch by default.
    let unknown_url = format!("http://{addr}/phish");
    world.steer(&format!("unknown-link +15550199888 Verify now {unknown_url}"));
    let unk_msg = world.arrived("phone-unk-15550199888", &format!("Verify now {unknown_url}"));
    sleep(Duration::from_millis(250));
    assert_eq!(hits.load(Ordering::SeqCst), 0, "unknown number must not trigger a link fetch by default");
    assert!(unk_msg.previews.is_empty());

    // 2. Known contact (Grace) unfurls the link into a preview card.
    let known_url = format!("http://{addr}/schedule");
    world.steer(&format!("incoming grace See {known_url}"));
    let with_card = world.until("link preview card", || {
        world
            .messages(GRACE)
            .into_iter()
            .find(|m| m.text.contains(&known_url) && !m.previews.is_empty())
    });
    assert_eq!(with_card.previews[0].title, "Bridge Schedule");
    assert_eq!(with_card.previews[0].site, "Club News");
    assert_eq!(with_card.previews[0].description, "Tuesday at seven.");
    let hits_after_known = hits.load(Ordering::SeqCst);
    assert!(hits_after_known >= 1);

    // 3. Spam folder never unfurls, even for a previously named sender.
    world.steer("spam grace");
    world.until("Grace in spam", || {
        world
            .conversation(GRACE)
            .filter(|c| c.special == Special::Request)
    });
    let spam_url = format!("http://{addr}/spam-link");
    world.steer(&format!("incoming grace Win {spam_url}"));
    world.arrived(GRACE, &format!("Win {spam_url}"));
    sleep(Duration::from_millis(250));
    assert_eq!(hits.load(Ordering::SeqCst), hits_after_known, "spam conversation must never unfurl links");
}

#[test]
fn a_page_with_no_preview_is_not_fetched_again_after_a_restart() {
    let server = pages(|| {});
    let hits = &server.hits;
    let mut world = World::linked();
    world.connected();
    // A page that answered and has no title and no description. That is kept, so it is not asked for again.
    let bare = format!("See http://{}/bare", server.addr);
    let good = format!("Look at http://{}/good", server.addr);

    world.steer(&format!("incoming grace {bare}"));
    world.steer(&format!("incoming grace {good}"));
    let kept = world.until("link preview card", || {
        world
            .messages(GRACE)
            .into_iter()
            .find(|m| m.text == good && !m.previews.is_empty())
    });
    assert_eq!(kept.previews[0].title, "Bridge Schedule");
    world.until("the page with no preview is looked up too", || (hits.load(Ordering::SeqCst) == 2).then_some(()));
    assert!(world.arrived(GRACE, &bare).previews.is_empty(), "the page with no preview has none to show: {:?}", server.asked());

    // chatd is started again: the page that said it has no preview is still known, and the
    // other keeps its preview on its message, so neither is asked for.
    world.restart();
    world.connected();
    world.steer(&format!("incoming grace {bare}"));
    sleep(Duration::from_millis(500));
    assert_eq!(hits.load(Ordering::SeqCst), 2, "a page that said it has no preview was fetched again after a restart");
    world.steer(&format!("incoming grace {good}"));
    sleep(Duration::from_millis(500));
    assert_eq!(hits.load(Ordering::SeqCst), 2, "a kept preview was fetched again after a restart");
    assert_eq!(world.arrived(GRACE, &good).previews.len(), 1, "the preview did not survive the restart");
}

#[test]
fn a_page_that_could_not_be_got_is_asked_for_again_after_a_restart() {
    let server = pages(|| {});
    let hits = &server.hits;
    let mut world = World::linked();
    world.connected();
    // The site is down: the page answers 404. That says nothing about the link, so it is kept
    // for this connection alone.
    let dead = format!("Gone http://{}/dead", server.addr);
    world.steer(&format!("incoming grace {dead}"));
    world.until("the page is asked for", || (hits.load(Ordering::SeqCst) == 1).then_some(()));
    assert!(world.arrived(GRACE, &dead).previews.is_empty());

    // On the same connection it is not asked for twice.
    world.steer(&format!("incoming grace {dead}"));
    sleep(Duration::from_millis(500));
    assert_eq!(hits.load(Ordering::SeqCst), 1, "a link was looked up twice on one connection");

    // chatd is started again, and the page is asked for again: the site may be up by now.
    world.restart();
    world.connected();
    world.steer(&format!("incoming grace {dead}"));
    world.until("the page is asked for again after a restart", || (hits.load(Ordering::SeqCst) == 2).then_some(()));
    assert!(world.arrived(GRACE, &dead).previews.is_empty(), "a page that is still down has no preview to show");
}

#[test]
fn a_lookup_that_is_running_at_sign_out_writes_nothing_afterwards() {
    // The page has no preview: its link is what the note would keep.
    let (server, answer) = gated();
    let world = World::linked();
    world.connected();
    let bare = format!("See http://{}/bare", server.addr);
    world.steer(&format!("incoming grace {bare}"));
    world.until("the page is asked for", || (server.hits.load(Ordering::SeqCst) == 1).then_some(()));

    // The user signs out while the page is still waited for.
    match world.ask(Request::SignOut {
        account: account(),
        erase: false,
    }) {
        Response::Status { accounts, .. } => {
            assert!(accounts.iter().all(|status| status.key != account() || status.link != Link::Connected), "{accounts:?}");
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(notes(&world.dir), 0, "sign-out left a note of the account behind");

    // The answer comes after sign-out deleted the account's rows. Nothing of the lookup may
    // put them back.
    answer();
    still("a lookup that was running at sign-out wrote its note back", || notes(&world.dir) == 0);
}

#[test]
fn a_preview_is_not_put_on_a_message_edited_to_a_text_without_its_link() {
    let (server, answer) = gated();
    let world = World::linked();
    world.connected();
    let link = format!("See http://{}/held", server.addr);
    world.steer(&format!("incoming grace {link}"));
    let shown = world.arrived(GRACE, &link);
    world.until("the page is asked for", || (server.hits.load(Ordering::SeqCst) == 1).then_some(()));

    // The phone says the message was edited meanwhile, to a text without the link.
    world.steer(&format!("edited grace {} No link here any more", shown.id));
    world.arrived(GRACE, "No link here any more");

    // The answer to the old link comes. The preview belongs to no message now.
    answer();
    let id = shown.id;
    still("the preview of a link the message no longer has was put on it", || {
        world
            .messages(GRACE)
            .into_iter()
            .find(|m| m.id == id)
            .map_or(true, |m| m.previews.is_empty())
    });
}

/// The most links that wait for their preview (crates/chatd/src/unfurl.rs, `QUEUE_CAP`).
const WAITING: usize = 64;

/// How long one of the [`WAITING`] pages may take in the test below. They are looked up one
/// after the other, and on a busy machine each takes a moment: a page a second is slow, a page
/// that never comes is a fault.
const A_PAGE: Duration = Duration::from_secs(1);

#[test]
fn the_newest_link_is_looked_up_first_and_one_that_comes_to_a_full_queue_is_not_left_out() {
    let (server, answer) = gated();
    let hits = &server.hits;
    let world = World::linked();
    world.connected();
    // The scripted phone names a message after the length of its text, so every text here has
    // a length of its own.
    let held = format!("{} http://{}/q/held", "h".repeat(80), server.addr);
    let waiting: Vec<String> = (0..WAITING)
        .map(|n| format!("{}{n} http://{}/queue/{n}", "#".repeat(n), server.addr))
        .collect();
    // Another message with a link that is already waiting.
    let again = format!("{} http://{}/queue/{}", "a".repeat(79), server.addr, WAITING - 1);
    let newest = format!("{} http://{}/q/newest", "z".repeat(81), server.addr);
    let texts: Vec<&str> = std::iter::once(held.as_str())
        .chain(waiting.iter().map(String::as_str))
        .chain([again.as_str(), newest.as_str()])
        .collect();
    let ids: std::collections::HashSet<String> = texts.iter().map(|text| format!("m-phone-grace-{}", text.len())).collect();
    assert_eq!(ids.len(), texts.len(), "two texts are as long as each other, so one message would replace the other");

    // The first link's page is held, so the one thread is busy and every other link waits.
    world.steer(&format!("incoming grace {held}"));
    world.until("the held page is asked for", || (hits.load(Ordering::SeqCst) == 1).then_some(()));
    for link in &waiting {
        world.steer(&format!("incoming grace {link}"));
    }
    world.steer(&format!("incoming grace {again}"));
    // One link more than the queue holds.
    world.steer(&format!("incoming grace {newest}"));
    // Wait for a plain message after `newest` to be stored: the adapter handles incoming messages
    // in order, so once this line arrives, `newest` has already been enqueued before `answer()`.
    world.steer("incoming grace queue-ready");
    world.arrived(GRACE, "queue-ready");

    // Every page but the oldest waiting one is asked for, the newest first. They come one after
    // the other, so the wait grows with their number.
    answer();
    world.within(A_PAGE * WAITING as u32, "every page that is kept is asked for", || {
        (server.asked().len() >= WAITING + 1).then_some(())
    });
    let asked = server.asked();
    assert_eq!(asked.len(), WAITING + 1, "a page was asked for twice: {asked:?}");
    assert_eq!(asked[..2].to_vec(), ["/q/held", "/q/newest"], "the newest link was not looked up first: {asked:?}");
    assert!(!asked.iter().any(|path| path == "/queue/0"), "the oldest waiting link was not dropped: {asked:?}");
    let shared = format!("/queue/{}", WAITING - 1);
    assert_eq!(asked.iter().filter(|path| **path == shared).count(), 1, "a link that waits twice was asked for twice: {asked:?}");

    // The link that just arrived has its preview, and both messages of the link that waits twice.
    // A page that was just asked for is not answered yet, so each is waited for.
    assert_eq!(world.previewed(GRACE, &newest).previews[0].title, "Bridge Schedule");
    for link in &waiting[1..] {
        assert_eq!(world.previewed(GRACE, link).previews[0].title, "Bridge Schedule");
    }
    assert_eq!(world.previewed(GRACE, &again).previews[0].title, "Bridge Schedule");
    // The oldest waiting link was dropped for it, and is looked up once its note comes again.
    assert!(world.arrived(GRACE, &waiting[0]).previews.is_empty());
    world.steer(&format!("incoming grace {}", waiting[0]));
    let late = world.previewed(GRACE, &waiting[0]);
    assert_eq!(late.previews[0].title, "Bridge Schedule");
    assert_eq!(hits.load(Ordering::SeqCst), WAITING + 2, "and the page server was asked for it once");
}

#[test]
fn links_are_looked_up_one_at_a_time_not_a_thread_each() {
    // Every answer waits, so links fetched together are open at the page server together.
    let server = pages(|| sleep(Duration::from_secs(1)));
    let hits = &server.hits;
    let world = World::linked();
    world.connected();

    // The scripted phone names a message after the length of its text, so each text differs.
    let links: Vec<String> = (0..6)
        .map(|n| format!("{}{n} http://{}/slow/{n}", "#".repeat(n), server.addr))
        .collect();
    for link in &links {
        world.steer(&format!("incoming grace {link}"));
    }
    world.until("six previews", || {
        let shown = world
            .messages(GRACE)
            .into_iter()
            .filter(|m| !m.previews.is_empty())
            .count();
        (shown == 6).then_some(())
    });
    for link in &links {
        assert_eq!(world.arrived(GRACE, link).previews[0].title, "Bridge Schedule");
    }
    assert_eq!(hits.load(Ordering::SeqCst), 6, "each link was looked up once");
    assert_eq!(server.peak.load(Ordering::SeqCst), 1, "a page of links was fetched by a thread each");
}

#[test]
fn a_chat_read_to_its_start_is_not_asked_for_again_on_a_later_connection() {
    let mut world = World::many();
    world.connected();
    world.until("all one hundred", || {
        let lines = world.lines();
        (lines.len() == 100).then_some(lines)
    });
    world.heard("history phone-club");
    let (grace, club) = (world.asked(GRACE), world.asked(CLUB));
    assert!(grace >= 3, "a hundred lines of forty take three pages to read: {grace}");

    // chatd connects again. The phone's list says the newest line is still the newest message
    // of the chat, so Grace's chat is left alone. The chat with nothing stored is asked for
    // its newest page, which says the background read has had its turn over the chats.
    world.restart();
    world.connected();
    world.until("the chat with nothing stored is asked for its newest page", || (world.asked(CLUB) > club).then_some(()));
    sleep(Duration::from_millis(600));
    assert_eq!(world.asked(GRACE), grace, "a chat nothing arrived in was asked for its newest page again: {:?}", world.calls());
    assert_eq!(world.lines().len(), 100, "the lines did not survive the restart");
}

#[test]
fn messages_can_be_starred_unstarred_and_listed_under_starred() {
    let world = World::linked();
    world.connected();

    // 1. Incoming starred message carries `starred == true` and appears in Pinned (Starred tab)
    //    and account-wide StarredMessages.
    world.steer("starred grace m-star-1 Gate code is 1234");
    let incoming = world.arrived(GRACE, "Gate code is 1234");
    assert!(incoming.starred, "incoming starred message must set starred=true");

    match world.ask(Request::Pinned {
        conversation: key(GRACE),
    }) {
        Response::Pinned { messages, .. } => {
            assert_eq!(messages.len(), 1);
            assert_eq!(messages[0].id, "m-star-1");
            assert!(messages[0].starred);
        }
        other => panic!("expected Pinned/Starred response, got {other:?}"),
    }

    match world.ask(Request::StarredMessages {
        account: account(),
        conversation: None,
        limit: 50,
    }) {
        Response::Pinned { messages, .. } => {
            assert!(messages.iter().any(|m| m.id == "m-star-1"));
        }
        other => panic!("expected StarredMessages response, got {other:?}"),
    }

    // 2. Starring an ordinary message via Request::StarMessage calls the phone and adds it to Starred.
    world.steer("incoming grace Remember milk");
    let plain = world.arrived(GRACE, "Remember milk");
    assert!(!plain.starred);
    assert_eq!(
        world.ask(Request::StarMessage {
            conversation: key(GRACE),
            message_id: plain.id.clone(),
            starred: true,
        }),
        Response::Ok
    );
    world.heard(&format!("star {GRACE} {} 1", plain.id));
    let starred_plain = world.until("starred flag persisted", || {
        world
            .messages(GRACE)
            .into_iter()
            .find(|m| m.id == plain.id && m.starred)
    });
    assert!(starred_plain.starred);

    // 3. Unstarring removes it from Starred.
    assert_eq!(
        world.ask(Request::StarMessage {
            conversation: key(GRACE),
            message_id: plain.id.clone(),
            starred: false,
        }),
        Response::Ok
    );
    world.heard(&format!("star {GRACE} {} 0", plain.id));
    match world.ask(Request::Pinned {
        conversation: key(GRACE),
    }) {
        Response::Pinned { messages, .. } => {
            assert_eq!(messages.len(), 1);
            assert_eq!(messages[0].id, "m-star-1");
        }
        other => panic!("expected Pinned/Starred response, got {other:?}"),
    }
}

#[test]
fn shared_location_and_vcard_render_as_cards_without_leaking_coordinates() {
    let world = World::linked();
    world.connected();

    // 1. Shared location decodes into a Location card (not Unsupported) with geo: link and
    //    empty message text so notification previews only show the label, not coordinates.
    world.steer("location grace 37.7749 -122.4194 Ferry Building");
    let loc_msg = world.until("location message", || {
        world
            .messages(GRACE)
            .into_iter()
            .find(|m| m.id == "m-phone-grace-loc")
    });
    assert_eq!(loc_msg.kind, MessageKind::Normal);
    assert!(loc_msg.text.is_empty(), "location text stays empty so previews omit coordinates");
    let card = loc_msg.card.as_deref().expect("location card present");
    assert_eq!(card.title, "Ferry Building");
    assert_eq!(card.footer, "Open in Maps");
    assert!(card.text.contains("geo:37.7749,-122.4194"));
    assert_eq!(
        card.fields,
        [
            ("Latitude".to_owned(), "37.7749".to_owned()),
            ("Longitude".to_owned(), "-122.4194".to_owned()),
        ]
    );

    // 2. Inline vCard renders immediately as a masked contact card while keeping the .vcf file.
    world.steer("vcard grace");
    let inline_vc = world.until("inline vcard", || {
        world
            .messages(GRACE)
            .into_iter()
            .find(|m| m.id == "m-vcard-inline")
    });
    let card = inline_vc.card.as_deref().expect("inline vcard card present");
    assert_eq!(card.title, "Linnea Sol");
    assert_eq!(card.text, "Harbor Co");
    assert_eq!(card.footer, "Contact card");
    assert_eq!(card.fields[0].0, "Phone");
    assert!(card.fields[0].1.contains("42"));
    assert!(!card.fields[0].1.contains("555"), "phone number must be masked");
    assert_eq!(card.fields[1], ("Email".to_owned(), "linnea@harbor.example".to_owned()));
    assert_eq!(inline_vc.attachments.len(), 1);
    assert_eq!(inline_vc.attachments[0].name, "linnea.vcf");

    // 3. Remote vCard starts as a downloadable file and upgrades to a contact card once fetched.
    world.steer("vcard grace remote");
    let remote_vc = world.until("remote vcard", || {
        world
            .messages(GRACE)
            .into_iter()
            .find(|m| m.id == "m-vcard-remote")
    });
    assert!(remote_vc.card.is_none());
    let file_id = remote_vc.attachments[0].file.id.clone();
    let _ = world.ask(Request::Fetch {
        account: account(),
        ids: vec![file_id],
        size: None,
        retry: false,
        span: None,
    });
    let upgraded = world.until("fetched vcard card", || {
        world
            .messages(GRACE)
            .into_iter()
            .find(|m| m.id == "m-vcard-remote" && m.card.is_some())
    });
    let card = upgraded.card.as_deref().unwrap();
    assert_eq!(card.title, "Linnea Sol");
    assert_eq!(card.footer, "Contact card");
    assert!(!card.fields[0].1.contains("555"));
}

#[test]
fn voice_note_uploads_with_waveform_and_enforces_mms_cap() {
    let world = World::linked();
    world.connected();

    // 1. Account advertises voice_notes capability.
    let status = world
        .status()
        .0
        .into_iter()
        .find(|a| a.key == account())
        .expect("Messages account status");
    assert!(status.can.voice_notes, "Messages must advertise voice_notes");

    // 2. Recorded voice note uploads on an RCS chat and carries duration + waveform.
    world.steer("rcs grace");
    world.until("grace is RCS", || {
        world
            .conversation(GRACE)
            .filter(|c| c.topic.contains("RCS"))
    });
    let outbox = world.dir.join("outbox");
    std::fs::create_dir_all(&outbox).unwrap();
    let voice_path = outbox.join("voice-1001.opus");
    // Minimal OggS + OpusHead header so mime_of identifies audio/opus.
    let mut ogg = b"OggS\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0OpusHead".to_vec();
    ogg.extend_from_slice(&[0u8; 64]);
    std::fs::write(&voice_path, &ogg).unwrap();
    let res = world.ask(Request::Send {
        conversation: key(GRACE),
        client_id: "c-voice-rcs".into(),
        text: String::new(),
        reply_to: None,
        with: Outgoing {
            files: vec![OutgoingFile {
                path: voice_path.to_string_lossy().into_owned(),
                name: "voice-1001.opus".into(),
                ..OutgoingFile::default()
            }],
            voice: Some(protocol::VoiceNote {
                duration: 4_500,
                waveform: vec![12, 40, 88, 30],
            }),
            ..Outgoing::default()
        },
    });
    assert!(matches!(res, Response::Sent { .. }), "expected Sent, got {res:?}");
    let sent = world.until("voice message settled", || {
        world
            .messages(GRACE)
            .into_iter()
            .find(|m| m.id == "c-voice-rcs" && m.state == SendState::Sent)
    });
    assert_eq!(sent.attachments.len(), 1);
    assert_eq!(sent.attachments[0].file.kind, MediaKind::Audio);
    assert_eq!(sent.attachments[0].duration, 5);
    assert_eq!(sent.attachments[0].waveform, vec![12, 40, 88, 30]);
    assert!(
        world
            .calls()
            .iter()
            .any(|c| c.starts_with(&format!("voice {GRACE} ")) && c.ends_with(" 5")),
        "expected voice call record, got {:?}",
        world.calls()
    );

    // 3. On an SMS/MMS chat, a voice message longer than 60 seconds is refused with a clear reason.
    world.steer("sms grace");
    world.until("grace is SMS", || {
        world
            .conversation(GRACE)
            .filter(|c| c.topic.contains("Text message"))
    });
    let long_voice = outbox.join("voice-1002.opus");
    std::fs::write(&long_voice, &ogg).unwrap();
    let _ = world.ask(Request::Send {
        conversation: key(GRACE),
        client_id: "c-voice-sms-too-long".into(),
        text: String::new(),
        reply_to: None,
        with: Outgoing {
            files: vec![OutgoingFile {
                path: long_voice.to_string_lossy().into_owned(),
                name: "voice-1002.opus".into(),
                ..OutgoingFile::default()
            }],
            voice: Some(protocol::VoiceNote {
                duration: 65_000,
                waveform: vec![20, 20],
            }),
            ..Outgoing::default()
        },
    });
    let failed = world.until("long SMS voice failed", || {
        world
            .messages(GRACE)
            .into_iter()
            .find(|m| m.id == "c-voice-sms-too-long" && matches!(m.state, SendState::Failed { .. }))
    });
    match failed.state {
        SendState::Failed { reason } => {
            assert!(
                reason.contains("60 seconds"),
                "expected 60-second MMS cap reason, got {reason:?}"
            );
        }
        other => panic!("expected Failed, got {other:?}"),
    }
}

#[test]
fn gif_file_capability_mms_gif_warning_and_photomoji_custom_reactions() {
    let world = World::linked();
    world.connected();

    // 1. Messages advertises gif_file so the composer shows the GIF button without a third-party key.
    let status = world
        .status()
        .0
        .into_iter()
        .find(|a| a.key == account())
        .expect("Messages account status");
    assert!(status.can.gif_file, "Messages must advertise gif_file");

    // 2. Incoming Photomoji reaction with media is kept as a custom-emoji reaction (Reaction::file).
    world.steer("photomoji grace inline Nice photo");
    let with_media = world.arrived(GRACE, "Nice photo");
    assert_eq!(with_media.reactions.len(), 1);
    assert_eq!(with_media.reactions[0].emoji, ":photomoji:");
    let file = with_media.reactions[0]
        .file
        .as_ref()
        .expect("Photomoji reaction must carry custom emoji file");
    assert_eq!(file.kind, MediaKind::Emoji);
    assert!(file.path.is_some());

    // 3. Incoming custom reaction without media is kept with a neutral placeholder instead of dropped.
    world.steer("photomoji grace placeholder Still kept");
    let placeholder = world.arrived(GRACE, "Still kept");
    assert_eq!(placeholder.reactions.len(), 1);
    assert_eq!(placeholder.reactions[0].emoji, "🖼️");
    assert!(placeholder.reactions[0].file.is_none());

    // 4. Sending a large GIF (> 1 MB) in an SMS/MMS chat emits the MMS GIF size warning.
    world.steer("sms grace");
    world.until("grace is SMS", || {
        world
            .conversation(GRACE)
            .filter(|c| c.topic.contains("Text message"))
    });
    let outbox = world.dir.join("outbox");
    std::fs::create_dir_all(&outbox).unwrap();
    let gif_path = outbox.join("big.gif");
    let mut gif_bytes = b"GIF89a".to_vec();
    gif_bytes.resize(1024 * 1024 + 64, 0);
    std::fs::write(&gif_path, &gif_bytes).unwrap();
    let _ = world.ask(Request::Send {
        conversation: key(GRACE),
        client_id: "c-big-gif".into(),
        text: String::new(),
        reply_to: None,
        with: Outgoing {
            files: vec![OutgoingFile {
                path: gif_path.to_string_lossy().into_owned(),
                name: "big.gif".into(),
                ..OutgoingFile::default()
            }],
            ..Outgoing::default()
        },
    });
    world.until("MMS GIF warning", || {
        world
            .messages(GRACE)
            .into_iter()
            .find(|m| m.kind == MessageKind::System && m.text.contains("Large GIFs"))
    });
}

#[test]
fn scheduled_send_waits_until_clock_reaches_time_supports_cancel_and_reports_missed() {
    let world = World::linked();
    world.connected();

    // 1. Account advertises schedule capability.
    let status = world
        .status()
        .0
        .into_iter()
        .find(|a| a.key == account())
        .expect("Messages account status");
    assert!(status.can.schedule, "Messages must advertise schedule");

    // 2. Set controlled clock to T0 = 1_800_000_000 (09:00 UTC on a fixed day -> 2027-01-15 08:00:00 UTC).
    //    Use 1_800_003_600 = exact 09:00 UTC so HH:MM is 09:00.
    let t0: i64 = 1_800_000_000;
    let t_due: i64 = t0 + 300;
    let t_cancel: i64 = t0 + 600;
    let t_missed: i64 = 1_800_003_600; // 09:00 UTC
    world.steer(&format!("clock {t0}"));
    world.heard(&format!("clock {t0}"));

    // 3. Schedule a text for t_due: shown as pending/waiting before t_due and NOT sent yet.
    let _ = world.ask(Request::Send {
        conversation: key(GRACE),
        client_id: "c-sched-1".into(),
        text: "Good morning!".into(),
        reply_to: None,
        with: Outgoing {
            schedule: Some(t_due),
            ..Outgoing::default()
        },
    });
    let pending = world.until("scheduled message pending", || {
        world
            .messages(GRACE)
            .into_iter()
            .find(|m| m.id == "c-sched-1" && m.state == SendState::Pending && m.waiting)
    });
    assert_eq!(pending.sent, t_due);
    assert!(
        !world.calls().iter().any(|c| c.contains("Good morning!")),
        "scheduled message must not be sent before T"
    );

    // 4. Schedule a second message and cancel it before its time.
    let _ = world.ask(Request::Send {
        conversation: key(GRACE),
        client_id: "c-sched-cancel".into(),
        text: "Never mind".into(),
        reply_to: None,
        with: Outgoing {
            schedule: Some(t_cancel),
            ..Outgoing::default()
        },
    });
    world.until("cancel target pending", || {
        world
            .messages(GRACE)
            .into_iter()
            .find(|m| m.id == "c-sched-cancel" && m.state == SendState::Pending)
    });
    assert_eq!(
        world.ask(Request::CancelSend {
            conversation: key(GRACE),
            client_id: "c-sched-cancel".into(),
        }),
        Response::Ok
    );
    world.until("cancelled schedule failed", || {
        world
            .messages(GRACE)
            .into_iter()
            .find(|m| m.id == "c-sched-cancel" && matches!(m.state, SendState::Failed { .. }))
    });

    // 5. Schedule a third message for 09:00 UTC (t_missed) to verify missed-while-off reporting.
    let _ = world.ask(Request::Send {
        conversation: key(GRACE),
        client_id: "c-sched-missed".into(),
        text: "Missed reminder".into(),
        reply_to: None,
        with: Outgoing {
            schedule: Some(t_missed),
            ..Outgoing::default()
        },
    });
    world.until("missed target pending", || {
        world
            .messages(GRACE)
            .into_iter()
            .find(|m| m.id == "c-sched-missed" && m.state == SendState::Pending)
    });

    // 6. Advance clock to t_due: first message sends!
    world.steer(&format!("clock {t_due}"));
    world.heard(&format!("send {GRACE} Good morning!"));
    world.until("scheduled message sent", || {
        world
            .messages(GRACE)
            .into_iter()
            .find(|m| m.id == "c-sched-1" && m.state == SendState::Sent)
    });

    // 7. Jump clock far past t_missed (simulating computer sleep): must NOT send, must report off at 09:00.
    let t_late = t_missed + 600;
    world.steer(&format!("clock {t_late}"));
    let missed = world.until("missed schedule failed", || {
        world
            .messages(GRACE)
            .into_iter()
            .find(|m| m.id == "c-sched-missed" && matches!(m.state, SendState::Failed { .. }))
    });
    match missed.state {
        SendState::Failed { reason } => {
            // The time is read on this computer's clock, so its digits depend on the time zone.
            assert!(reason.starts_with("Not sent: this computer was off at "), "{reason}");
        }
        other => panic!("expected Failed, got {other:?}"),
    }
    assert!(
        !world.calls().iter().any(|c| c.contains("Missed reminder")),
        "missed scheduled message must not be silently sent late"
    );
    assert!(
        !world.calls().iter().any(|c| c.contains("Never mind")),
        "cancelled scheduled message must never be sent"
    );

    // 8. Phone-created scheduled message (status 16) shows as pending/waiting in the conversation.
    world.steer(&format!("phone-scheduled grace {} From phone", t_late + 3600));
    let from_phone = world.until("phone scheduled shown", || {
        world
            .messages(GRACE)
            .into_iter()
            .find(|m| m.id == "m-phone-sched")
    });
    assert_eq!(from_phone.state, SendState::Pending);
    assert!(from_phone.waiting);
}

#[test]
fn dual_sim_settings_publish_chooser_and_send_with_sim_2_carries_sim() {
    let world = World::linked();
    world.connected();

    // 1. Before settings update, no send_as chooser is offered.
    let before = world
        .status()
        .0
        .into_iter()
        .find(|a| a.key == account())
        .expect("Messages status");
    assert!(before.send_as.is_empty());

    // 2. Settings update with two SIMs publishes the chooser and updates the account label
    //    with the primary SIM's carrier and masked number.
    world.steer("dual-sim");
    let after = world.until("dual-sim send_as published", || {
        world
            .status()
            .0
            .into_iter()
            .find(|a| a.key == account() && a.send_as.len() == 2)
    });
    assert!(after.name.contains("T-Mobile"), "account label should include carrier: {:?}", after.name);
    assert!(after.name.contains("01"), "account label should include last 2 digits: {:?}", after.name);
    assert!(!after.name.contains("555"), "account label must mask phone number: {:?}", after.name);
    assert_eq!(after.send_as[0].id, "sim-1");
    assert_eq!(after.send_as[0].label, "T-Mobile");
    assert!(after.send_as[0].detail.contains("RCS"));
    assert_eq!(after.send_as[1].id, "sim-2");
    assert_eq!(after.send_as[1].label, "Work");
    assert!(after.send_as[1].detail.contains("SMS"));

    // 3. Plain send with no explicit SIM choice must NOT override SIM.
    let _ = world.ask(Request::Send {
        conversation: key(GRACE),
        client_id: "c-sim-default".into(),
        text: "Default line".into(),
        reply_to: None,
        with: Outgoing::default(),
    });
    world.heard(&format!("send {GRACE} Default line"));
    assert!(
        !world.calls().iter().any(|c| c.starts_with(&format!("sim {GRACE} "))),
        "default send must not pass a SIM override"
    );

    // 4. Send with SIM 2 explicitly picked carries sim-2 in the request and marks sent_via.
    let _ = world.ask(Request::Send {
        conversation: key(GRACE),
        client_id: "c-sim-2".into(),
        text: "From work SIM".into(),
        reply_to: None,
        with: Outgoing {
            send_as: Some("sim-2".into()),
            ..Outgoing::default()
        },
    });
    world.heard(&format!("send {GRACE} From work SIM"));
    world.heard(&format!("sim {GRACE} sim-2"));
    let sent = world.until("sim-2 message stored", || {
        world
            .messages(GRACE)
            .into_iter()
            .find(|m| m.id == "c-sim-2" && m.state == SendState::Sent)
    });
    assert_eq!(sent.sent_via.as_deref(), Some("Work"));

    // 5. Incoming message reporting SIM 2 resolves its label onto sent_via.
    world.steer("incoming-sim grace sim-2 Work reply");
    let incoming = world.arrived(GRACE, "Work reply");
    assert_eq!(incoming.sent_via.as_deref(), Some("Work"));
}

#[test]
fn qr_pairing_shows_a_code_rotates_on_expiry_and_completes_on_scan() {
    let world = World::start(None);
    assert!(matches!(
        world.sign_in(None),
        SignInStep::Browser { waiting: false, .. }
    ));
    let (_, seq) = world.status();
    let initial = world.sign_in(Some(SignInInput::UseQr));
    assert!(matches!(initial, SignInStep::Qr { .. }), "{initial:?}");
    let (first, expires) = world.until("a QR pairing link", || match world.sign_in(None) {
        SignInStep::Qr { link, expires, .. } if !link.is_empty() => Some((link, expires)),
        _ => None,
    });
    assert!(
        first.starts_with("https://support.google.com/messages/?p=web_computer#?c="),
        "{first}"
    );
    assert!(expires > 0, "QR step should carry an expiry timestamp");

    let phone_attempt = world.sign_in(Some(SignInInput::UsePhone));
    assert!(
        matches!(
            &phone_attempt,
            SignInStep::Qr {
                link,
                problem: Some(protocol::SignInProblem::Other { .. }),
                ..
            } if *link == first
        ),
        "{phone_attempt:?}"
    );

    world.steer_link("expire");
    let second = world.changed(seq, "a rotated QR link", |change| match change {
        Change::SignIn {
            network: Network::Messages,
            step: SignInStep::Qr { link, .. },
        } if !link.is_empty() && *link != first => Some(link.clone()),
        _ => None,
    });
    assert!(
        second.starts_with("https://support.google.com/messages/?p=web_computer#?c="),
        "{second}"
    );
    assert_ne!(first, second);

    let (_, seq) = world.status();
    world.steer_link("confirm");
    let done = world.changed(seq, "QR pairing completion", |change| match change {
        Change::SignIn {
            network: Network::Messages,
            step: SignInStep::Done { account },
        } => Some(account.clone()),
        _ => None,
    });
    assert_eq!(done, Some(account()));
    world.connected();
}

#[test]
fn qr_pairing_fails_after_repeated_expiry_and_on_error_without_adopting() {
    let world = World::start(None);
    world.sign_in(None);
    world.sign_in(Some(SignInInput::UseQr));
    world.until("first QR code", || match world.sign_in(None) {
        SignInStep::Qr { link, .. } if !link.is_empty() => Some(()),
        _ => None,
    });
    let (_, seq) = world.status();
    world.steer_link("expire");
    world.steer_link("expire");
    world.steer_link("expire");
    let expired_reason = world.changed(seq, "expiry limit failure", |change| match change {
        Change::SignIn {
            network: Network::Messages,
            step: SignInStep::Failed { reason },
        } => Some(reason.clone()),
        _ => None,
    });
    assert!(
        expired_reason.to_ascii_lowercase().contains("expir"),
        "{expired_reason}"
    );
    assert!(world
        .status()
        .0
        .iter()
        .all(|status| status.key.network != Network::Messages || status.link == Link::SignedOut));

    // Restarting after failure works and reports an explicit pairing error cleanly.
    assert!(matches!(
        world.sign_in(None),
        SignInStep::Browser { waiting: false, .. }
    ));
    world.sign_in(Some(SignInInput::UseQr));
    world.until("restarted QR code", || match world.sign_in(None) {
        SignInStep::Qr { link, .. } if !link.is_empty() => Some(()),
        _ => None,
    });
    let (_, seq) = world.status();
    world.steer_link("fail");
    let failed_reason = world.changed(seq, "QR failure", |change| match change {
        Change::SignIn {
            network: Network::Messages,
            step: SignInStep::Failed { reason },
        } => Some(reason.clone()),
        _ => None,
    });
    assert!(!failed_reason.is_empty());
    assert!(world
        .status()
        .0
        .iter()
        .all(|status| status.key.network != Network::Messages || status.link == Link::SignedOut));
}

#[test]
fn qr_pairing_can_switch_back_to_google_and_complete() {
    let world = World::start(None);
    assert!(matches!(
        world.sign_in(None),
        SignInStep::Browser { waiting: false, .. }
    ));
    world.sign_in(Some(SignInInput::UseQr));
    world.until("QR code before switching", || match world.sign_in(None) {
        SignInStep::Qr { link, .. } if !link.is_empty() => Some(()),
        _ => None,
    });
    assert!(matches!(
        world.sign_in(Some(SignInInput::Back)),
        SignInStep::Browser { waiting: false, .. }
    ));
    world.heard("pairing stopped");
    world.sign_in(Some(SignInInput::OpenBrowser));
    world.until("emoji after switching back", || {
        matches!(world.sign_in(None), SignInStep::Emoji { .. }).then_some(())
    });
    let (_, seq) = world.status();
    world.steer_link("confirm");
    world.changed(seq, "completion after switching", |change| match change {
        Change::SignIn {
            network: Network::Messages,
            step: SignInStep::Done { .. },
        } => Some(()),
        _ => None,
    });
    world.connected();
}

#[test]
fn qr_pairing_over_http_fake_relay_registers_pairs_and_renews_with_signing_key() {
    use base64::Engine;
    use p256::ecdsa::{signature::Verifier, DerSignature, VerifyingKey};
    use p256::pkcs8::DecodePublicKey;
    use std::io::Read;
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    fn pb_varint(out: &mut Vec<u8>, mut n: u64) {
        loop {
            let mut b = (n & 0x7f) as u8;
            n >>= 7;
            if n != 0 {
                b |= 0x80;
            }
            out.push(b);
            if n == 0 {
                break;
            }
        }
    }
    fn pb_int(out: &mut Vec<u8>, field: u32, n: u64) {
        pb_varint(out, ((field as u64) << 3) | 0);
        pb_varint(out, n);
    }
    fn pb_bytes(out: &mut Vec<u8>, field: u32, data: &[u8]) {
        pb_varint(out, ((field as u64) << 3) | 2);
        pb_varint(out, data.len() as u64);
        out.extend_from_slice(data);
    }
    fn read_varint(input: &mut &[u8]) -> Option<u64> {
        let mut n = 0u64;
        let mut shift = 0;
        for _ in 0..10 {
            let b = *input.first()?;
            *input = &input[1..];
            n |= ((b & 0x7f) as u64) << shift;
            if b & 0x80 == 0 {
                return Some(n);
            }
            shift += 7;
        }
        None
    }
    fn parse_fields(mut input: &[u8]) -> Vec<(u32, Option<u64>, Vec<u8>)> {
        let mut out = Vec::new();
        while !input.is_empty() {
            let Some(key) = read_varint(&mut input) else { break };
            let field = (key >> 3) as u32;
            match key & 7 {
                0 => {
                    let Some(v) = read_varint(&mut input) else { break };
                    out.push((field, Some(v), Vec::new()));
                }
                2 => {
                    let Some(len) = read_varint(&mut input) else { break };
                    let len = len as usize;
                    if input.len() < len {
                        break;
                    }
                    let (data, rest) = input.split_at(len);
                    input = rest;
                    out.push((field, None, data.to_vec()));
                }
                _ => break,
            }
        }
        out
    }

    #[derive(Default)]
    struct RelayState {
        public_der: Option<Vec<u8>>,
        refresh_calls: u32,
        verified_refresh: bool,
        saw_renewed_poll_token: bool,
        receive_calls: u32,
    }

    let state = Arc::new(Mutex::new(RelayState::default()));
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();

    let server_state = state.clone();
    let server_stop = stop.clone();
    let server = std::thread::spawn(move || {
        while !server_stop.load(Ordering::Acquire) {
            let Ok((mut stream, _)) = listener.accept() else {
                sleep(Duration::from_millis(10));
                continue;
            };
            let state = server_state.clone();
            let stop = server_stop.clone();
            std::thread::spawn(move || {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let mut raw = Vec::new();
                let mut buf = [0u8; 4096];
                let header_end = loop {
                    match stream.read(&mut buf) {
                        Ok(0) | Err(_) => return,
                        Ok(n) => raw.extend_from_slice(&buf[..n]),
                    }
                    if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        break pos + 4;
                    }
                };
                let head = String::from_utf8_lossy(&raw[..header_end]).into_owned();
                let path = head
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or("")
                    .to_owned();
                let content_len: usize = head
                    .lines()
                    .find_map(|line| {
                        let (k, v) = line.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                while raw.len() < header_end + content_len {
                    match stream.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => raw.extend_from_slice(&buf[..n]),
                    }
                }
                let body = &raw[header_end..(header_end + content_len).min(raw.len())];

                let respond = |stream: &mut std::net::TcpStream, content_type: &str, payload: &[u8]| {
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        payload.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                    let _ = stream.write_all(payload);
                    let _ = stream.flush();
                };

                if path.ends_with(".Pairing/RegisterPhoneRelay") {
                    let top = parse_fields(body);
                    let keys = top
                        .iter()
                        .find(|(f, _, _)| *f == 4)
                        .map(|(_, _, b)| parse_fields(b))
                        .unwrap_or_default();
                    let ecdsa = keys
                        .iter()
                        .find(|(f, _, _)| *f == 6)
                        .map(|(_, _, b)| parse_fields(b))
                        .unwrap_or_default();
                    let pub_der = ecdsa
                        .iter()
                        .find(|(f, _, _)| *f == 2)
                        .map(|(_, _, b)| b.clone())
                        .unwrap_or_default();
                    state.lock().unwrap().public_der = Some(pub_der);

                    let mut dev = Vec::new();
                    pb_int(&mut dev, 1, 7);
                    pb_bytes(&mut dev, 2, b"browser-qr-test");
                    let mut tok = Vec::new();
                    pb_bytes(&mut tok, 1, b"initial-reg-token");
                    pb_int(&mut tok, 2, 86_400_000_000);
                    let mut reply = Vec::new();
                    pb_bytes(&mut reply, 2, &dev);
                    pb_bytes(&mut reply, 3, b"relay-pairing-key-1234567890");
                    pb_bytes(&mut reply, 5, &tok);
                    respond(&mut stream, "application/x-protobuf", &reply);
                } else if path.ends_with(".Registration/RegisterRefresh") {
                    let mut guard = state.lock().unwrap();
                    guard.refresh_calls += 1;
                    let call = guard.refresh_calls;
                    let pub_der = guard.public_der.clone().unwrap_or_default();
                    drop(guard);

                    if call == 1 {
                        // Simulate clock skew on the first attempt to prove retry with server timestamp.
                        let mut skew = Vec::new();
                        pb_int(&mut skew, 3, 1);
                        pb_int(&mut skew, 4, 1_795_000_111_222_333);
                        respond(&mut stream, "application/x-protobuf", &skew);
                    } else {
                        let top = parse_fields(body);
                        let dev = top
                            .iter()
                            .find(|(f, _, _)| *f == 2)
                            .map(|(_, _, b)| parse_fields(b))
                            .unwrap_or_default();
                        let source = dev
                            .iter()
                            .find(|(f, _, _)| *f == 2)
                            .map(|(_, _, b)| String::from_utf8_lossy(b).into_owned())
                            .unwrap_or_default();
                        let ts = top
                            .iter()
                            .find(|(f, _, _)| *f == 3)
                            .and_then(|(_, v, _)| *v)
                            .unwrap_or(0);
                        let sig_bytes = top
                            .iter()
                            .find(|(f, _, _)| *f == 4)
                            .map(|(_, _, b)| b.clone())
                            .unwrap_or_default();
                        let vk = VerifyingKey::from_public_key_der(&pub_der).unwrap();
                        let sig = DerSignature::from_bytes(&sig_bytes).unwrap();
                        let signed = format!("{source}:{ts}");
                        assert_eq!(source, "browser-qr-test");
                        assert_eq!(ts, 1_795_000_111_222_333);
                        vk.verify(signed.as_bytes(), &sig)
                            .expect("RegisterRefresh ECDSA signature must verify");
                        state.lock().unwrap().verified_refresh = true;

                        let mut tok = Vec::new();
                        pb_bytes(&mut tok, 1, b"renewed-tachyon-token");
                        pb_int(&mut tok, 2, 86_400_000_000);
                        let mut ok = Vec::new();
                        pb_bytes(&mut ok, 2, &tok);
                        respond(&mut stream, "application/x-protobuf", &ok);
                    }
                } else if path.ends_with(".Messaging/ReceiveMessages") {
                    let call = {
                        let mut guard = state.lock().unwrap();
                        guard.receive_calls += 1;
                        guard.receive_calls
                    };
                    if call == 1 {
                        // Wait a moment so the test can observe the emitted QR link before scan arrives.
                        sleep(Duration::from_millis(120));
                        let mut mobile = Vec::new();
                        pb_int(&mut mobile, 1, 11);
                        pb_bytes(&mut mobile, 2, b"phone-qr-live");
                        let mut tok = Vec::new();
                        pb_bytes(&mut tok, 1, b"paired-tachyon-token");
                        pb_int(&mut tok, 2, 86_400_000_000);
                        let mut browser = Vec::new();
                        pb_int(&mut browser, 1, 7);
                        pb_bytes(&mut browser, 2, b"browser-qr-test");
                        let mut paired = Vec::new();
                        pb_bytes(&mut paired, 1, &mobile);
                        pb_bytes(&mut paired, 2, &tok);
                        pb_bytes(&mut paired, 3, &browser);
                        let mut rpc_pair = Vec::new();
                        pb_bytes(&mut rpc_pair, 4, &paired);
                        let b64 = base64::engine::general_purpose::STANDARD.encode(&rpc_pair);
                        let payload = serde_json::json!([[
                            [null, ["pair-1", 14, null, null, null, null, null, null, null, null, null, b64]]
                        ]])
                        .to_string();
                        respond(&mut stream, "application/json+protobuf", payload.as_bytes());
                    } else {
                        if let Ok(json) = serde_json::from_slice::<serde_json::Value>(body) {
                            let tok_b64 = json
                                .get(0)
                                .and_then(|a| a.get(5))
                                .and_then(|v| v.as_str())
                                .unwrap_or("");
                            if let Ok(raw_tok) = base64::engine::general_purpose::STANDARD.decode(tok_b64) {
                                if raw_tok == b"renewed-tachyon-token" {
                                    state.lock().unwrap().saw_renewed_poll_token = true;
                                }
                            }
                        }
                        let _ = stream.write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Type: application/json+protobuf\r\nConnection: close\r\n\r\n[[",
                        );
                        let _ = stream.flush();
                        let wait_until = Instant::now() + Duration::from_secs(2);
                        while !stop.load(Ordering::Acquire) && Instant::now() < wait_until {
                            sleep(Duration::from_millis(20));
                        }
                        let _ = stream.write_all(b"]]");
                        let _ = stream.flush();
                    }
                } else {
                    respond(&mut stream, "application/json+protobuf", b"[]");
                }
            });
        }
    });

    let relay_url = format!(
        "http://{addr}/$rpc/google.internal.communications.instantmessaging.v1"
    );
    let world = World::with_relay(&relay_url, Some(15_000));
    let (_, seq) = world.status();
    assert!(matches!(
        world.sign_in(None),
        SignInStep::Browser { waiting: false, .. }
    ));
    let _ = world.sign_in(Some(SignInInput::UseQr));

    // Observe the real QR URL produced from RegisterPhoneRelay.
    let qr_link = world.changed(seq, "QR URL from fake HTTP relay", |change| match change {
        Change::SignIn {
            network: Network::Messages,
            step: SignInStep::Qr { link, .. },
        } if !link.is_empty() => Some(link.clone()),
        _ => None,
    });
    let encoded = qr_link
        .strip_prefix("https://support.google.com/messages/?p=web_computer#?c=")
        .expect("QR URL prefix");
    let qr_proto = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .expect("valid base64 QR payload");
    let qr_fields = parse_fields(&qr_proto);
    assert_eq!(
        qr_fields.iter().find(|(f, _, _)| *f == 1).map(|(_, _, b)| b.as_slice()),
        Some(b"relay-pairing-key-1234567890".as_slice())
    );
    assert_eq!(
        qr_fields.iter().find(|(f, _, _)| *f == 2).map(|(_, _, b)| b.len()),
        Some(32),
        "AES-256 key"
    );
    assert_eq!(
        qr_fields.iter().find(|(f, _, _)| *f == 3).map(|(_, _, b)| b.len()),
        Some(32),
        "HMAC-SHA256 key"
    );

    // Wait for pairing completion from route 14 RPCPairData.
    let done = world.changed(seq, "HTTP QR pairing completion", |change| match change {
        Change::SignIn {
            network: Network::Messages,
            step: SignInStep::Done { account },
        } => Some(account.clone()),
        _ => None,
    });
    assert_eq!(
        done,
        Some(AccountKey {
            network: Network::Messages,
            account: "phone-qr-live".into(),
        })
    );

    // Wait for Session::open to renew the token via signing-key RegisterRefresh (with clock-skew retry)
    // and open ReceiveMessages with the renewed token.
    world.until("signing-key renewal and renewed poll", || {
        let g = state.lock().unwrap();
        (g.verified_refresh && g.saw_renewed_poll_token).then_some(())
    });

    stop.store(true, Ordering::Release);
    drop(world);
    let _ = server.join();
}
