//! The right pane's Details: a person ("Profile"), a conversation or a Space ("Details"), in the
//! one fixed order of `design/polish/05-profile-info.md`. Everything above the first hairline
//! is drawn from the row in the first frame; the one answer only extends the pane downward.
//!
//! For the pane frame (slice C): `Shell::details_person`, `Shell::details_conversation`,
//! `Shell::details_space` open it, and `draw_details` is the body the frame draws.

#[path = "../profile/mod.rs"]
pub(in crate::gui) mod profile;

use super::card::Float;
use super::presence::Ring;
use super::{existing_direct, in_call, only_draws, person_avatar, shown_presence, Hub, Scene};
use crate::gui::components::{button, glyph, icon_button, sensitive_cover, tint_of, tip, ButtonKind};
use crate::gui::input::{InputEvent, TextInput};
use crate::gui::layout::{RightKind, RightPane};
use crate::gui::state::Shell;
use crate::gui::theme::{self, Type};
use gpui::{div, prelude::*, px, AnyElement, App, ClipboardItem, Context, Div, Entity, Focusable, MouseButton, SharedString, WeakEntity, Window};
use profile::draw;
use profile::facts::{self, Act, Call, Seen, Surface};
use profile::shared::{self, Shared};
use protocol::{
    AccountKey, Contact, ContactKind, Conversation, ConversationInfo, Key, Link, Network, Notify, Person, Profile, RelateAction,
    Request, Response, Space, SpaceInfo,
};
use std::collections::HashSet;
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// What the pane is about.
#[derive(Clone, PartialEq)]
pub(in crate::gui) enum Subject {
    /// A person, and the Space they were opened from (its key and name), for their nickname,
    /// roles and join date there.
    Person { key: Key, space: Option<(Key, String)> },
    Conversation(Key),
    Space(Key),
}

/// An answer, or why there is none.
#[derive(Clone, Default, PartialEq)]
enum Answer<T> {
    #[default]
    Waiting,
    Got(T),
    Failed,
}

impl<T> Answer<T> {
    fn got(&self) -> Option<&T> {
        match self {
            Answer::Got(value) => Some(value),
            _ => None,
        }
    }

    fn got_mut(&mut self) -> Option<&mut T> {
        match self {
            Answer::Got(value) => Some(value),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::gui) enum ManageKind {
    Rename,
    Topic,
    Description,
    AddMembers,
    Nickname,
}

/// Pending destructive moderation / management confirmation in Details.
#[derive(Clone)]
pub(in crate::gui) enum PendingMod {
    Ban {
        conversation: Key,
        person_id: String,
        person_name: String,
    },
    Promote {
        conversation: Key,
        person_id: String,
        person_name: String,
        rank: Entity<crate::gui::input::TextInput>,
    },
    TransferOwner {
        conversation: Key,
        person_id: String,
        person_name: String,
        password: Entity<crate::gui::input::TextInput>,
    },
}

impl PendingMod {
    pub fn conversation(&self) -> &Key {
        match self {
            PendingMod::Ban { conversation, .. }
            | PendingMod::Promote { conversation, .. }
            | PendingMod::TransferOwner { conversation, .. } => conversation,
        }
    }
}

pub struct InfoPane {
    shell: WeakEntity<Shell>,
    hub: Hub,
    media_seen: u64,
    scene: Scene,
    subject: Option<Subject>,
    profile: Answer<Profile>,
    /// The conversation in Details, or the DM with the person in Profile.
    row: Option<Conversation>,
    info: Answer<ConversationInfo>,
    space: Option<Space>,
    space_info: Answer<SpaceInfo>,
    /// A small group's people, listed inline.
    members: Vec<Person>,
    asked: u64,
    asked_at: Instant,
    shared: Shared,
    /// Show was clicked: the phone numbers read in full until the pane shows someone else.
    phones_shown: bool,
    about_open: bool,
    /// Mutual friends list expanded in the "In common" section.
    friends_open: bool,
    /// Bio, note, and other contacts the user chose to reveal in Streamer mode.
    revealed_sensitive: HashSet<String>,
    /// What the user set here, drawn before the row says so.
    notify_set: Option<(Key, Notify)>,
    /// What the user set for a Space's notifications, drawn before SpaceInfo reloads.
    space_notify_set: Option<(Key, Notify)>,
    /// Inline conversation management input (rename, topic, add people).
    manage: Option<(Key, ManageKind, Entity<crate::gui::input::TextInput>)>,
    /// History sharing mode when adding people to a Teams group chat.
    share_history: protocol::HistoryShare,
    /// Pending confirmation to remove a member: (conversation, person_id, person_name).
    pending_remove: Option<(Key, String, String)>,
    /// Pending confirmation for ban, admin promotion, or ownership transfer.
    pending_mod: Option<PendingMod>,
    /// Read-only recent admin actions fetched on demand (`Request::AdminLog`).
    admin_log: Option<(Key, Vec<protocol::AdminLogEntry>)>,
    admin_log_loading: bool,
    /// A Telegram channel's boost level, loaded when its Details open.
    boosts: Option<(Key, Answer<protocol::ChannelBoosts>)>,
    /// A Telegram group's or channel's invite links, loaded when its Details open and this
    /// account may make them (`Request::ChatInvites`).
    invites: Option<(Key, Answer<Vec<protocol::ChatInviteLink>>)>,
    /// A Telegram group's or channel's pending join requests, loaded when its "Requests" row is
    /// unfolded (`Request::JoinRequests`).
    requests: Option<(Key, Answer<Vec<protocol::JoinRequest>>)>,
    /// The conversation whose "Requests" row is unfolded, its requests listed under it.
    requests_open: Option<Key>,
    /// The Boost button is waiting for a yes.
    boost_confirm: bool,
    /// The conversation's picture for the top of its Details: the file it is, and where it lies
    /// once one large enough is here.
    hero: Option<(String, Option<PathBuf>)>,
    /// The content width, from the pane's.
    width: f32,
    /// See `layout::State::right_alone`.
    pub(in crate::gui) alone: bool,
    /// The shell's Spaces, for In common and Details' icons.
    spaces: Vec<Space>,
    /// Editable private note on the person on show (`Capabilities::person_notes`).
    note_input: Option<(Key, Entity<TextInput>)>,
    note_baseline: String,
    note_saving: bool,
    note_saved: bool,
    note_error: Option<String>,
    /// True when the current conversation's age gate was already passed this session.
    age_gate_passed: bool,
    /// Details' Sound row is unfolded for this conversation, its choices showing.
    sound_open: Option<Key>,
}

/// The least a picture may be to be stretched across the pane, and what the network is asked for.
const HERO_LEAST: u32 = 256;
const HERO_ASKED: u32 = 512;

fn large_enough(path: &str) -> Option<PathBuf> {
    let (width, height) = image::image_dimensions(path).ok()?;
    (width.min(height) >= HERO_LEAST).then(|| PathBuf::from(path))
}

/// The Space a person is seen from, when the open conversation is in one: what the network
/// says of them there. A DM has none.
pub(super) fn space_of(open: Option<&Conversation>, person: &Key) -> Option<(Key, String)> {
    let open = open.filter(|open| open.key.account() == person.account())?;
    let id = open.space.clone()?;
    if open.kind.is_direct() || !matches!(person.network, Network::Discord | Network::Telegram) {
        return None;
    }
    Some((Key { id, ..open.key.clone() }, open.space_title.clone()))
}

/// The override to keep after a notification change. A refusal puts the previous one back.
fn kept_notify(
    previous: Option<(Key, Notify)>,
    conversation: &Key,
    chosen: Notify,
    accepted: bool,
) -> Option<(Key, Notify)> {
    if accepted {
        Some((conversation.clone(), chosen))
    } else {
        previous
    }
}

impl InfoPane {
    pub fn new(shell: WeakEntity<Shell>, hub: Hub) -> InfoPane {
        InfoPane {
            shell,
            media_seen: hub.media_rev(),
            hub,
            scene: Scene::default(),
            subject: None,
            profile: Answer::Waiting,
            row: None,
            info: Answer::Waiting,
            space: None,
            space_info: Answer::Waiting,
            members: Vec::new(),
            asked: 0,
            asked_at: Instant::now(),
            shared: Shared::default(),
            phones_shown: false,
            about_open: false,
            friends_open: false,
            revealed_sensitive: HashSet::new(),
            notify_set: None,
            space_notify_set: None,
            manage: None,
            share_history: protocol::HistoryShare::None,
            pending_remove: None,
            pending_mod: None,
            admin_log: None,
            admin_log_loading: false,
            boosts: None,
            invites: None,
            requests: None,
            requests_open: None,
            boost_confirm: false,
            hero: None,
            width: 268.,
            alone: false,
            spaces: Vec::new(),
            note_input: None,
            note_baseline: String::new(),
            note_saving: false,
            note_saved: false,
            note_error: None,
            age_gate_passed: false,
            sound_open: None,
        }
    }

    /// The person on show, if the pane is about one.
    pub fn person(&self) -> Option<&Key> {
        match &self.subject {
            Some(Subject::Person { key, .. }) => Some(key),
            _ => None,
        }
    }

    pub(in crate::gui) fn subject(&self) -> Option<&Subject> {
        self.subject.as_ref()
    }

    pub fn see(&mut self, scene: Scene, cx: &mut Context<Self>) {
        let media_rev = self.hub.media_rev();
        let media_changed = media_rev != self.media_seen;
        if media_changed {
            self.media_seen = media_rev;
        }
        if scene != self.scene || media_changed {
            self.scene = scene;
            cx.notify();
        }
    }

    fn set_width(&mut self, pane: f32) {
        self.width = (pane - 2. * theme::PANE_PAD).max(200.);
    }

    /// From the People hooks: a person, with the Space inferred from the open conversation.
    /// Those hooks run inside the shell's own update, so what the shell holds is read a moment
    /// later; the head is drawn at once.
    pub fn show(&mut self, person: Key, cx: &mut Context<Self>) {
        self.release_note(Some(&person), cx);
        let subject = Subject::Person { key: person.clone(), space: None };
        if self.subject.as_ref().and_then(|subject| match subject {
            Subject::Person { key, .. } => Some(key),
            _ => None,
        }) != Some(&person)
        {
            self.subject = Some(subject);
            self.profile = Answer::Waiting;
            self.row = None;
        }
        cx.notify();
        let (shell, this) = (self.shell.clone(), cx.weak_entity());
        cx.spawn(async move |_, cx| {
            let held = shell.read_with(cx, |shell, _| {
                let open = shell.held_rows().next().cloned();
                (space_of(open.as_ref(), &person), shell.direct_with(&person))
            });
            let Ok((space, direct)) = held else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                if this.person() == Some(&person) {
                    this.show_person(person, space, None, direct, cx);
                }
            });
        })
        .detach();
    }

    /// Puts a person in the pane. `given` is an answer already in hand (the card's), so
    /// nothing is asked twice; `direct` is the DM with them, when one is held.
    pub(in crate::gui) fn show_person(
        &mut self,
        person: Key,
        space: Option<(Key, String)>,
        given: Option<Profile>,
        direct: Option<Conversation>,
        cx: &mut Context<Self>,
    ) {
        self.release_note(Some(&person), cx);
        let subject = Subject::Person { key: person.clone(), space: space.clone() };
        // Their presence is drawn, so it is watched for as long as the pane shows them.
        self.hub.watch("info", [person.clone()], cx);
        let same = self.subject.as_ref() == Some(&subject);
        self.subject = Some(subject);
        self.row = direct;
        if !same {
            self.phones_shown = false;
            self.about_open = false;
            self.friends_open = false;
            self.revealed_sensitive.clear();
        }
        let entity = cx.entity();
        self.shared.show(self.row.as_ref().map(|row| row.key.clone()), &entity, cx, |pane: &mut InfoPane| &mut pane.shared);
        if let Some(profile) = given {
            self.sync_note_input(&profile.person.key, &profile.note, cx);
            self.profile = Answer::Got(profile);
            cx.notify();
            return;
        }
        // The same person again keeps the answer; chatd holds it five minutes in any case.
        let held = self.profile.got().is_some_and(|profile| profile.person.key == person);
        if same && held {
            if let Some(profile) = self.profile.got().cloned() {
                self.sync_note_input(&profile.person.key, &profile.note, cx);
            }
            cx.notify();
            return;
        }
        self.profile = Answer::Waiting;
        self.ask_profile(person, space.map(|(key, _)| key), cx);
    }

    fn ask_profile(&mut self, person: Key, space: Option<Key>, cx: &mut Context<Self>) {
        let asked = self.begin(cx);
        let this = cx.weak_entity();
        super::ask_later(cx, Request::Profile { person, space }, move |answer, cx| {
            let _ = this.update(cx, |this, cx| {
                if this.asked != asked {
                    return;
                }
                this.profile = match answer {
                    Ok(Response::Profile { profile }) => {
                        this.hub.learn(std::slice::from_ref(&profile.person));
                        this.sync_note_input(&profile.person.key, &profile.note, cx);
                        if !profile.mutual_people.is_empty() {
                            this.hub.learn(&profile.mutual_people);
                        }
                        Answer::Got(*profile)
                    }
                    _ => Answer::Failed,
                };
                cx.notify();
            });
        });
    }

    fn can_note(&self, person: &Key) -> bool {
        self.scene.accounts.iter().any(|own| own.key == person.account() && own.can.person_notes)
    }

    fn sync_note_input(&mut self, person: &Key, note: &str, cx: &mut Context<Self>) {
        if !self.can_note(person) {
            self.note_input = None;
            return;
        }
        let same = self.note_input.as_ref().is_some_and(|(k, _)| k == person);
        if same {
            let current = self.note_input.as_ref().map(|(_, e)| e.read(cx).text().to_owned()).unwrap_or_default();
            if current == self.note_baseline {
                if let Some((_, input)) = &self.note_input {
                    input.update(cx, |i, cx| i.set_text(note, cx));
                }
                self.note_baseline = note.to_owned();
            }
            return;
        }
        let input = cx.new(|cx| {
            let mut field = TextInput::new("Add a note…", cx);
            field.set_text(note, cx);
            field
        });
        cx.subscribe(&input, |this, _, event: &InputEvent, cx| match event {
            InputEvent::Changed => {
                this.note_saved = false;
                this.note_error = None;
                cx.notify();
            }
            InputEvent::Submit => this.save_note(cx),
        })
        .detach();
        self.note_input = Some((person.clone(), input));
        self.note_baseline = note.to_owned();
        self.note_saving = false;
        self.note_saved = false;
        self.note_error = None;
    }

    /// Saves a dirty note. `force` sends even when a save is already in flight, so switching
    /// the subject does not drop the latest text.
    fn write_note(&mut self, cx: &mut Context<Self>, force: bool) {
        let Some((person, input)) = self.note_input.clone() else {
            return;
        };
        let text = input.read(cx).text().to_owned();
        if text == self.note_baseline || only_draws() || (!force && self.note_saving) {
            return;
        }
        if text.chars().count() > 256 {
            self.note_error = Some("Notes can be at most 256 characters.".to_owned());
            cx.notify();
            return;
        }
        self.note_saving = true;
        self.note_saved = false;
        self.note_error = None;
        cx.notify();
        let this = cx.weak_entity();
        let saved_text = text.clone();
        super::ask_later(cx, Request::SetNote { person: person.clone(), text }, move |answer, cx| {
            let _ = this.update(cx, |this, cx| {
                let still = this.note_input.as_ref().is_some_and(|(key, _)| key == &person);
                let profile_hit = matches!(&this.profile, Answer::Got(profile) if profile.person.key == person);
                if still {
                    this.note_saving = false;
                    match &answer {
                        Ok(Response::Ok) => {
                            this.note_baseline = saved_text.clone();
                            this.note_saved = true;
                            this.note_error = None;
                        }
                        Ok(Response::Error { detail, .. }) => this.note_error = Some(detail.clone()),
                        Ok(_) => this.note_error = Some("Could not save note.".to_owned()),
                        Err(err) => this.note_error = Some(err.to_string()),
                    }
                }
                if profile_hit {
                    if let (Ok(Response::Ok), Answer::Got(profile)) = (&answer, &mut this.profile) {
                        profile.note = saved_text;
                    }
                }
                if still || profile_hit {
                    cx.notify();
                }
            });
        });
    }

    fn save_note(&mut self, cx: &mut Context<Self>) {
        self.write_note(cx, false);
    }

    /// Sends the latest note, then forgets the editor when `next` is not that person.
    fn release_note(&mut self, next: Option<&Key>, cx: &mut Context<Self>) {
        let current = self.note_input.as_ref().map(|(key, _)| key);
        if current == next {
            return;
        }
        if current.is_some() {
            self.write_note(cx, true);
            self.note_input = None;
            self.note_baseline.clear();
            self.note_saving = false;
            self.note_saved = false;
            self.note_error = None;
        }
    }

    /// Re-fetches the open person's profile when `Change::People` signals a live update (e.g. `USER_NOTE_UPDATE`).
    pub fn refresh_profile(&mut self, account: &AccountKey, cx: &mut Context<Self>) {
        let Some(Subject::Person { key, space }) = self.subject.clone() else {
            return;
        };
        if key.account() != *account || self.note_saving {
            return;
        }
        self.ask_profile(key, space.map(|(k, _)| k), cx);
    }

    /// A new subject: counts the ask, and repaints at 150 ms (skeletons) and 1 s (Shared).
    fn begin(&mut self, cx: &mut Context<Self>) -> u64 {
        self.asked += 1;
        self.asked_at = Instant::now();
        let (asked, this) = (self.asked, cx.weak_entity());
        cx.spawn(async move |_, cx| {
            for wait in [150, 850] {
                cx.background_executor().timer(Duration::from_millis(wait)).await;
                let still = this.update(cx, |this, cx| {
                    if this.asked == asked {
                        cx.notify();
                    }
                    this.asked == asked
                });
                if !matches!(still, Ok(true)) {
                    break;
                }
            }
        })
        .detach();
        asked
    }

    /// Puts a conversation's details in the pane. `row` is drawn at once; the answer adds the rest.
    pub(in crate::gui) fn show_conversation(&mut self, key: Key, row: Option<Conversation>, cx: &mut Context<Self>) {
        self.release_note(None, cx);
        self.hub.watch("info", [], cx);
        let same = self.subject.as_ref() == Some(&Subject::Conversation(key.clone()));
        self.subject = Some(Subject::Conversation(key.clone()));
        if !same {
            self.boosts = None;
            self.boost_confirm = false;
            self.invites = None;
            self.requests = None;
            self.requests_open = None;
        }
        self.row = row.or_else(|| self.row.clone().filter(|_| same));
        self.want_hero(cx);
        let gated = self.row.as_ref().is_some_and(|r| r.age_restricted) && !self.age_gate_passed;
        let entity = cx.entity();
        self.shared.show((!gated).then(|| key.clone()), &entity, cx, |pane: &mut InfoPane| &mut pane.shared);
        if same && matches!(self.info, Answer::Got(_)) {
            cx.notify();
            return;
        }
        self.info = Answer::Waiting;
        self.members.clear();
        let asked = self.begin(cx);
        let this = cx.weak_entity();
        super::ask_later(cx, Request::ConversationInfo { conversation: key.clone() }, move |answer, cx| {
            let _ = this.update(cx, |this, cx| {
                if this.asked != asked {
                    return;
                }
                this.info = match answer {
                    Ok(Response::ConversationInfo { info }) => {
                        this.row = Some(info.conversation.clone());
                        this.want_hero(cx);
                        if info.conversation.age_restricted && !this.age_gate_passed {
                            let entity = cx.entity();
                            this.shared.show(None, &entity, cx, |pane: &mut InfoPane| &mut pane.shared);
                        }
                        let small = matches!(facts::members_shown(&info.conversation, Some(&info)), facts::MembersShown::Inline);
                        if small {
                            this.ask_members(key.clone(), asked, cx);
                        }
                        this.load_boosts(key.clone(), cx);
                        this.load_invites(key.clone(), cx);
                        // Names stay out of the log: the kind of conversation is enough to see Details answered.
                        if let Some(noun) = facts::tiny_channel_noun(&info.conversation) {
                            tracing::info!("tinyclient: details: {noun} on a Tiny server");
                        }
                        Answer::Got(*info)
                    }
                    _ => Answer::Failed,
                };
                cx.notify();
            });
        });
    }

    pub(in crate::gui) fn unlock_age_gate(&mut self, key: &Key, cx: &mut Context<Self>) {
        if self.subject.as_ref() == Some(&Subject::Conversation(key.clone())) {
            self.age_gate_passed = true;
            let entity = cx.entity();
            self.shared.show(Some(key.clone()), &entity, cx, |pane: &mut InfoPane| &mut pane.shared);
            cx.notify();
        }
    }

    fn ask_members(&mut self, conversation: Key, asked: u64, cx: &mut Context<Self>) {
        let this = cx.weak_entity();
        let request = Request::Members { conversation: conversation.clone(), offset: 0, limit: facts::INLINE_MEMBERS };
        super::ask_later(cx, request, move |answer, cx| {
            let Ok(Response::Members { members, pending, .. }) = answer else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                if this.asked == asked {
                    if pending {
                        cx.spawn(async move |this, cx| {
                            cx.background_executor().timer(std::time::Duration::from_millis(250)).await;
                            let _ = this.update(cx, |this, cx| {
                                if this.asked == asked { this.ask_members(conversation, asked, cx); }
                            });
                        }).detach();
                        return;
                    }
                    this.hub.learn(&members);
                    this.hub.watch("info", members.iter().map(|person| person.key.clone()).collect::<Vec<_>>(), cx);
                    this.members = members;
                    cx.notify();
                }
            });
        });
    }

    /// Puts a Space's own details in the pane.
    pub(in crate::gui) fn show_space(&mut self, space: Key, known: Option<Space>, cx: &mut Context<Self>) {
        self.release_note(None, cx);
        self.hub.watch("info", [], cx);
        let same = self.subject.as_ref() == Some(&Subject::Space(space.clone()));
        self.subject = Some(Subject::Space(space.clone()));
        self.space = known.or_else(|| self.space.clone().filter(|_| same));
        if same && matches!(self.space_info, Answer::Got(_)) {
            cx.notify();
            return;
        }
        self.space_info = Answer::Waiting;
        let asked = self.begin(cx);
        let this = cx.weak_entity();
        super::ask_later(cx, Request::SpaceInfo { space }, move |answer, cx| {
            let _ = this.update(cx, |this, cx| {
                if this.asked == asked {
                    this.space_info = match answer {
                        Ok(Response::SpaceInfo { info }) => {
                            this.space = Some(info.space.clone());
                            Answer::Got(*info)
                        }
                        _ => Answer::Failed,
                    };
                    cx.notify();
                }
            });
        });
    }

    /// The pane was closed: nobody in it is drawn any more.
    pub fn hide(&mut self, cx: &mut Context<Self>) {
        self.release_note(None, cx);
        self.hub.watch("info", [], cx);
        self.subject = None;
    }

    /// Takes a bookmark off the channel's bar, then reads the channel's details again.
    pub(in crate::gui) fn remove_bookmark(&mut self, conversation: Key, bookmark_id: String, cx: &mut Context<Self>) {
        let this = cx.weak_entity();
        super::ask_later(cx, Request::BookmarkRemove { conversation, bookmark_id }, move |answer, cx| {
            let _ = this.update(cx, |pane, cx| match answer {
                Ok(Response::Error { detail, .. }) => {
                    pane.shell_do(cx, |shell, cx| shell.toast(Some(("icons/circle-alert.svg", theme::danger())), format!("Can't remove the bookmark: {detail}"), cx));
                }
                _ => pane.retry(cx),
            });
        });
    }

    fn retry(&mut self, cx: &mut Context<Self>) {
        match self.subject.clone() {
            Some(Subject::Person { key, space }) => {
                self.profile = Answer::Waiting;
                self.ask_profile(key, space.map(|(key, _)| key), cx);
            }
            Some(Subject::Conversation(key)) => {
                self.info = Answer::Waiting;
                self.subject = None;
                let row = self.row.clone();
                self.show_conversation(key, row, cx);
            }
            Some(Subject::Space(key)) => {
                self.space_info = Answer::Waiting;
                self.subject = None;
                let known = self.space.clone();
                self.show_space(key, known, cx);
            }
            None => {}
        }
    }

    fn online(&self, network: Network) -> bool {
        self.scene.links.iter().find(|(net, _)| *net == network).is_none_or(|(_, link)| *link == Link::Connected)
    }

    fn waited(&self, millis: u64) -> bool {
        self.asked_at.elapsed() >= Duration::from_millis(millis)
    }

    /// What the row says of notifications, or what the user just set here.
    fn notify_of(&self, row: &Conversation, told: Option<Notify>) -> Notify {
        match &self.notify_set {
            Some((key, notify)) if *key == row.key => *notify,
            _ => told.unwrap_or(if row.muted { Notify::Nothing } else { Notify::All }),
        }
    }

    fn set_notify(&mut self, conversation: Key, notify: Notify, cx: &mut Context<Self>) {
        let previous = self.notify_set.clone();
        self.notify_set = Some((conversation.clone(), notify));
        cx.notify();
        if only_draws() {
            return;
        }
        let pane = cx.weak_entity();
        let shell = self.shell.clone();
        let saved = conversation.clone();
        super::ask_later(cx, Request::SetMute { conversation, notify, until: None }, move |answer, cx| {
            let accepted = matches!(&answer, Ok(Response::Ok));
            let _ = pane.update(cx, |this, cx| {
                let still = this.notify_set.as_ref().is_some_and(|(key, set)| key == &saved && *set == notify);
                if still {
                    this.notify_set = kept_notify(previous, &saved, notify, accepted);
                    cx.notify();
                }
            });
            if accepted {
                return;
            }
            let detail = match answer {
                Ok(Response::Error { detail, .. }) => detail,
                Err(err) => crate::client::trouble_words("save", &err),
                _ => crate::client::OTHER_ANSWER.to_owned(),
            };
            let _ = shell.update(cx, |shell, cx| {
                shell.toast(Some(("icons/circle-alert.svg", theme::danger())), format!("Can't change notifications: {detail}"), cx);
            });
        });
    }

    /// Sends `Request::SetSpaceOptions` after optimistically applying `apply` to the shown `SpaceInfo`.
    /// On failure, restores the prior `SpaceInfo` and displays an error toast.
    pub(in crate::gui) fn set_space_options(
        &mut self,
        request: Request,
        apply: impl FnOnce(&mut SpaceInfo),
        cx: &mut Context<Self>,
    ) {
        let previous = self.space_info.clone();
        if let Answer::Got(ref mut info) = self.space_info {
            apply(info);
        }
        cx.notify();
        if only_draws() {
            return;
        }
        let pane = cx.weak_entity();
        let shell = self.shell.clone();
        super::ask_later(cx, request, move |answer, cx| {
            if matches!(&answer, Ok(Response::Ok)) {
                return;
            }
            let _ = pane.update(cx, |this, cx| {
                this.space_info = previous;
                cx.notify();
            });
            let detail = match answer {
                Ok(Response::Error { detail, .. }) => detail,
                Err(err) => crate::client::trouble_words("save", &err),
                _ => crate::client::OTHER_ANSWER.to_owned(),
            };
            let _ = shell.update(cx, |shell, cx| {
                shell.toast(
                    Some(("icons/circle-alert.svg", theme::danger())),
                    format!("Can't change server settings: {detail}"),
                    cx,
                );
            });
        });
    }

    fn with_shell(&self, cx: &mut App, then: impl FnOnce(&mut Shell, &mut Context<Shell>)) {
        let _ = self.shell.update(cx, then);
    }

    fn copy(&self, words: String, what: &'static str, cx: &mut App) {
        cx.write_to_clipboard(ClipboardItem::new_string(words));
        self.with_shell(cx, |shell, cx| shell.toast(Some(("icons/check.svg", theme::text_soft())), format!("{what} copied"), cx));
    }

    fn seen(&self, person: &Person) -> Seen {
        Seen {
            native_calls: super::can_call(&self.scene, &person.key),
            in_their_dm: self.scene.peer.as_ref() == Some(&person.key),
            direct: self.row.as_ref().map(|row| (row.call, self.notify_of(row, None) == Notify::Nothing)),
            online: self.online(person.key.network),
            close_direct: super::scene_can_close_direct(&self.scene, &person.key),
            can_block: self.scene.blocks_accounts.contains(&person.key.account()),
            can_friend_nickname: self.scene.accounts.iter().any(|own| own.key == person.key.account() && own.can.friend_nickname),
            moderate: None,
        }
    }

    // The person.

    fn person_body(&self, person: &Person, space: Option<&(Key, String)>, window: &Window, cx: &mut Context<Self>) -> Div {
        let network = person.key.network;
        let profile = self.profile.got().filter(|profile| profile.person.key == person.key);
        let seen = self.seen(person);
        let online = seen.online;
        let calling = in_call(&self.hub, &self.scene, &person.key);
        let presence = if online { shown_presence(&self.hub, person) } else { protocol::Presence::Unknown };
        let status = match self.hub.status_of(&person.key) {
            status if status.is_empty() => person.status.clone(),
            status => status,
        };
        let line = draw::presence_line_for(person, profile, presence, &status, calling);
        let place = space.map(|(_, name)| name.as_str());
        let accent = profile.and_then(|profile| profile.accent);
        let banner_path = profile
            .and_then(|p| p.banner.as_ref())
            .and_then(|file| self.hub.file(&person.key.account(), file, cx).path);
        let badges: Vec<(String, Option<String>)> = profile
            .map(|p| {
                p.badges
                    .iter()
                    .map(|b| {
                        let path = b.icon.as_ref().and_then(|file| self.hub.file(&person.key.account(), file, cx).path);
                        (b.name.clone(), path)
                    })
                    .collect()
            })
            .unwrap_or_default();
        let mark = draw::mark_of(person).or_else(|| {
            profile
                .map(|p| p.server_tag.as_str())
                .filter(|t| !t.is_empty())
                .map(|t| draw::tag(t.to_owned(), false))
        });
        let actions = facts::actions(person, &seen, Surface::Pane);

        // "…" alone never opens a row of its own at the left: it sits at the head's right.
        let lone = actions.more && !actions.message && !actions.request && actions.call.is_none();
        let more = actions.more.then(|| self.more_button(person, &seen));
        let (more_in_head, more_in_row) = if lone { (more, None) } else { (None, more) };
        let shown_person = profile.map(|p| &p.person).unwrap_or(person);
        let head = self.head(shown_person, banner_path, accent, calling, more_in_head, cx);
        let mut top = div()
            .px(px(theme::PANE_PAD))
            .flex()
            .flex_col()
            .child(draw::name_line(person.name.clone(), mark).mt(px(12.)))
            .children(profile.filter(|p| p.server_profile).and_then(|_| draw::soft_line("Server profile".to_owned())))
            .children(draw::soft_line(facts::handle_line(person, profile)))
            .children(draw::badge_strip("info-badge", &badges))
            .children(draw::presence_row(&line, theme::pane(), 2));
        if !lone && (actions.more || actions.message || actions.request || actions.call.is_some()) {
            top = top.child(self.person_actions(person, &actions, &seen, more_in_row, cx).mt(px(16.)));
        }
        let is_self = self.scene.accounts.iter().any(|own| own.key == person.key.account() && own.me == person.key.id);
        let can_edit_self = is_self
            && self
                .scene
                .accounts
                .iter()
                .any(|own| own.key == person.key.account() && own.can.can_edit_profile());
        if can_edit_self {
            top = top.child(
                button("info-edit-profile", ButtonKind::Secondary, "Edit profile")
                    .w_full()
                    .mt(px(12.))
                    .on_click(|_, _, cx| {
                        crate::gui::settings::open(crate::gui::settings::Section::Accounts, cx);
                    }),
            );
        }
        if let Some((action, label)) = facts::friendship_action(person).filter(|_| !is_self) {
            let who = person.clone();
            let friendship = button("info-friendship", ButtonKind::Secondary, label).w_full();
            let friendship = if seen.online {
                friendship.on_click(cx.listener(move |this, _, _, cx| {
                    let who = who.clone();
                    this.with_shell(cx, move |shell, cx| shell.relate(&who, action, cx));
                }))
            } else {
                friendship.opacity(0.4).cursor_default()
                    .tooltip(tip(format!("{} is offline", person.key.network.label()), None))
            };
            if person.relation == protocol::Relation::Outgoing {
                top = top.children(draw::soft_line("Request sent".to_owned()));
            }
            top = top.child(friendship.mt(px(12.)));
        }
        if actions.notifications {
            if let Some(row) = self.row.clone() {
                let local = row.key.network == Network::Tiny;
                let on = if local {
                    profile::details::local_notify_shown(&row) != Notify::Nothing
                } else {
                    self.notify_of(&row, None) != Notify::Nothing
                };
                let key = row.key.clone();
                top = top.child(
                    draw::notifications_row(draw::switch("info-notify", on).on_click(cx.listener(move |this, _, _, cx| {
                        let to = if on { Notify::Nothing } else { Notify::All };
                        if local {
                            profile::details::set_local_notify(&key, to, cx);
                            cx.notify();
                        } else {
                            this.set_notify(key.clone(), to, cx);
                        }
                    })))
                    .mt(px(12.)),
                );
                if local {
                    top = top.child(div().type_small().text_color(theme::text_faint()).child("Kept on this device."));
                }
            }
        }
        if let Some(row) = self.row.clone().filter(|r| r.kind == protocol::ConversationKind::Direct) {
            if let Some(disappearing) = profile::details::disappearing_row(self, &row, None, cx) {
                top = top.child(disappearing.mt(px(12.)));
            }
        }
        if network == Network::Discord && online && person.relation == protocol::Relation::Friend {
            if let Some(row) = self.row.as_ref().filter(|r| r.kind == protocol::ConversationKind::Direct) {
                let dm_key = row.key.clone();
                top = top.child(
                    div().mt(px(8.)).child(
                        button("info-dm-add-people", ButtonKind::Secondary, "Add people…")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.start_manage(
                                    dm_key.clone(),
                                    ManageKind::AddMembers,
                                    "",
                                    "Friend IDs (comma-separated)",
                                    cx,
                                );
                            })),
                    ),
                );
                if let Some((mkey, ManageKind::AddMembers, input)) = self.managing() {
                    if mkey == &row.key {
                        top = top.child(
                            div()
                                .mt(px(8.))
                                .p(px(8.))
                                .rounded(px(theme::R_CONTROL))
                                .bg(theme::raised())
                                .flex()
                                .flex_col()
                                .gap(px(6.))
                                .child(
                                    div()
                                        .type_micro()
                                        .text_color(theme::text_faint())
                                        .child("Only Discord friends can be added (creates a group DM, up to 10 people)."),
                                )
                                .child(
                                    crate::gui::components::field_on(input.focus_handle(cx).is_focused(window), theme::raised())
                                        .child(div().flex_1().min_w_0().child(input.clone())),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .justify_end()
                                        .gap(px(6.))
                                        .child(
                                            button("dm-manage-cancel", ButtonKind::Ghost, "Cancel")
                                                .h(px(24.))
                                                .px(px(8.))
                                                .type_small()
                                                .on_click(cx.listener(|this, _, _, cx| this.cancel_manage(cx))),
                                        )
                                        .child(
                                            button("dm-manage-save", ButtonKind::Primary, "Create group")
                                                .h(px(24.))
                                                .px(px(10.))
                                                .type_small()
                                                .on_click(cx.listener(|this, _, _, cx| this.submit_manage(cx))),
                                        ),
                                ),
                        );
                    }
                }
            }
        }
        if let Some(heads_up) = facts::heads_up(person, profile, online) {
            let words = facts::heads_up_words(&heads_up, &person.name, network, crate::view::now());
            // CONTRACT: `RelateAction` has no Unblock, so the Blocked banner offers none.
            top = top.child(draw::heads_up_banner(&words, None).mt(px(12.)));
        }

        let mut body = div().flex().flex_col().pb(px(theme::PANE_PAD)).child(head).child(top);
        let answered = match (&self.profile, online) {
            (_, false) => None,
            (Answer::Got(profile), _) if profile.person.key == person.key => Some(profile),
            _ => None,
        };
        let mut sections = div().px(px(theme::PANE_PAD)).flex().flex_col();
        let mut any = false;
        if let Some(profile) = answered {
            let ours = super::card::own_offset(crate::view::now());
            for (ix, fact) in facts::right_now(person, Some(profile), &line, crate::view::now(), ours).into_iter().enumerate() {
                any = true;
                let opens = fact.opens.clone();
                let url = fact.url.clone().filter(|_| opens.is_none());
                let title = fact.words.clone();
                let art_path = fact
                    .art
                    .as_ref()
                    .and_then(|file| self.hub.file(&person.key.account(), file, cx).path);
                let row = match art_path {
                    Some(path) => draw::fact_inline_art(("info-now", ix), path, fact.words, fact.soft),
                    None => draw::fact_inline(("info-now", ix), fact.glyph, fact.words, fact.soft),
                };
                sections = sections.child(
                    row.when_some(opens, |row, key| {
                        row.cursor_pointer().hover(|row| row.bg(theme::hover())).on_click(cx.listener(move |this, _, _, cx| {
                            let (key, title) = (key.clone(), title.clone());
                            this.with_shell(cx, move |shell, cx| shell.select(key, &title, cx));
                        }))
                    })
                    .when_some(url, |row, url| {
                        row.cursor_pointer().hover(|row| row.bg(theme::hover())).on_click(cx.listener(move |this, _, window, cx| {
                            let url = url.clone();
                            this.with_shell(cx, move |shell, cx| shell.open_external_link(&url, window, cx));
                        }))
                    }),
                );
            }
            if let Some(role) = facts::role(person, profile, place) {
                sections = sections.child(draw::label("Role"));
                any = true;
                let icon = space.map(|(key, name)| {
                    let file = self.spaces.iter().find(|known| known.key == *key).and_then(|known| known.icon.clone());
                    let file = file.map(|file| self.hub.file(&key.account(), &file, cx));
                    crate::gui::components::Avatar::new(key, name, 16.).shape(crate::gui::components::Shape::Place).image(file.as_ref()).build()
                });
                sections = sections.child(draw::role(&role, icon, None));
            }
            if !profile.office.is_empty() {
                if !any {
                    sections = sections.child(draw::label("Role"));
                }
                any = true;
                sections = sections.child(draw::fact_inline("info-office", "icons/building-2.svg", profile.office.clone(), String::new()));
            }
            if profile.manager.is_some() || !profile.reports.is_empty() {
                sections = sections.child(draw::label("Organization"));
                any = true;
                let mut org = div().flex().flex_col().gap(px(4.));
                if let Some(manager) = profile.manager.as_ref() {
                    let mgr_key = manager.key.clone();
                    let label = if manager.title.is_empty() {
                        format!("Reports to {}", manager.name)
                    } else {
                        format!("Reports to {} · {}", manager.name, manager.title)
                    };
                    org = org.child(
                        draw::fact_inline("info-manager", "icons/user.svg", label, String::new())
                            .cursor_pointer()
                            .hover(|row| row.bg(theme::hover()))
                            .on_click(cx.listener(move |this, _, _, cx| this.show(mgr_key.clone(), cx))),
                    );
                }
                if !profile.reports.is_empty() {
                    org = org.child(
                        div()
                            .pt(px(4.))
                            .type_small()
                            .text_color(theme::text_faint())
                            .child(format!("Direct reports ({})", profile.reports.len())),
                    );
                    for (rix, report) in profile.reports.iter().enumerate() {
                        let rep_key = report.key.clone();
                        let label = if report.title.is_empty() {
                            report.name.clone()
                        } else {
                            format!("{} · {}", report.name, report.title)
                        };
                        org = org.child(
                            draw::fact_inline(("info-report", rix), "icons/users.svg", label, String::new())
                                .cursor_pointer()
                                .hover(|row| row.bg(theme::hover()))
                                .on_click(cx.listener(move |this, _, _, cx| this.show(rep_key.clone(), cx))),
                        );
                    }
                }
                sections = sections.child(org);
            }
            let shown = facts::sections(person, profile, place, crate::view::now(), ours);
            let editable_note = self.note_input.as_ref().filter(|(k, _)| *k == person.key);
            if shown.about && (editable_note.is_none() || !profile.bio.trim().is_empty()) {
                sections = sections.child(draw::label("About"));
                any = true;
                sections = sections.child(self.about(profile, editable_note.is_none(), cx));
            }
            if let Some((_, input)) = editable_note {
                sections = sections.child(draw::label("Note"));
                any = true;
                let focused = input.focus_handle(cx).is_focused(window);
                let dirty = input.read(cx).text() != self.note_baseline;
                let status = if self.note_saving {
                    Some("Saving…")
                } else if self.note_saved && !dirty {
                    Some("Saved")
                } else {
                    None
                };
                sections = sections.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(4.))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .child(div().type_micro().text_color(theme::text_faint()).child("Only you see this"))
                                .children(status.map(|s| div().type_micro().text_color(theme::text_faint()).child(s))),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(6.))
                                .child(
                                    crate::gui::components::field(focused)
                                        .flex_1()
                                        .min_w_0()
                                        .child(div().flex_1().min_w_0().child(input.clone())),
                                )
                                .when(dirty && !self.note_saving, |row| {
                                    row.child(
                                        button("info-note-save", ButtonKind::Secondary, "Save")
                                            .h(px(24.))
                                            .px(px(8.))
                                            .type_small()
                                            .on_click(cx.listener(|this, _, _, cx| this.save_note(cx))),
                                    )
                                }),
                        )
                        .children(self.note_error.as_ref().map(|err| div().type_micro().text_color(theme::danger()).child(err.clone()))),
                );
            }
            if shown.contact {
                let contacts = facts::contacts(person, profile);
                sections = sections.child(draw::label("Contact"));
                any = true;
                for (ix, contact) in contacts.into_iter().enumerate() {
                    sections = sections.child(self.contact_row(ix, contact, cx));
                }
            }
            let common = facts::in_common(network, profile);
            let has_mutual_friends = profile.mutual_friends > 0 || !profile.mutual_people.is_empty();
            if common.is_some() || has_mutual_friends {
                sections = sections.child(draw::label("In common"));
                any = true;
                sections = sections.child(self.in_common(person, profile, common.as_ref(), cx));
            }
            if !profile.connections.is_empty() {
                sections = sections.child(draw::label("Connections"));
                any = true;
                for (ix, conn) in profile.connections.iter().enumerate() {
                    let url = conn.url.clone();
                    let row = draw::connection_row(("info-conn", ix), conn).when(!url.is_empty(), |row| {
                        row.on_click(cx.listener(move |this, _, window, cx| {
                            let url = url.clone();
                            let _ = this.shell.update(cx, |shell, cx| shell.open_web_link(&url, window, cx));
                        }))
                    });
                    sections = sections.child(row);
                }
            }
            let safety_digits = profile
                .fields
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("Safety number"))
                .map(|(_, v)| v.clone());
            let safety_status = profile
                .fields
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("Safety status"))
                .map(|(_, v)| v.clone());
            let extra_fields: Vec<(String, String)> = profile
                .fields
                .iter()
                .filter(|(k, v)| {
                    !v.trim().is_empty()
                        && !k.eq_ignore_ascii_case("Safety number")
                        && !k.eq_ignore_ascii_case("Safety status")
                        && !k.eq_ignore_ascii_case("About emoji")
                })
                .cloned()
                .collect();
            if !extra_fields.is_empty() {
                sections = sections.child(draw::label("Details"));
                any = true;
                for (ix, (label, value)) in extra_fields.into_iter().enumerate() {
                    sections = sections.child(draw::fact(("info-field", ix), "icons/info.svg", label, value));
                }
            }
            if let Some(digits) = safety_digits.filter(|d| !d.trim().is_empty() && !is_self) {
                sections = sections.child(draw::label("Safety number"));
                any = true;
                sections = sections.child(self.safety_section(person, digits, safety_status.as_deref().unwrap_or(""), online, cx));
            }
        }
        let failed = matches!(self.profile, Answer::Failed) && online;
        let waiting = matches!(self.profile, Answer::Waiting) && online;
        if any {
            body = body.child(sections.mt(px(12.)));
        } else if failed {
            body = body.child(self.failed_line(cx));
        } else if waiting && self.waited(150) {
            body = body.child(div().px(px(theme::PANE_PAD)).pt(px(16.)).child(draw::skeleton()));
        }
        // Shared waits for the answer (or a second), so it appends rather than inserts.
        let shared_ready = !waiting || self.waited(1000);
        if let (Some(_), true) = (self.row.as_ref(), shared_ready) {
            body = body.child(self.shared_part(network, window, cx));
        }
        let foot = answered.map(|profile| facts::foot(person, profile, place)).unwrap_or_default();
        let link = (!person.link.is_empty()).then(|| person.link.clone());
        if !waiting || !foot.is_empty() {
            body = body.child(
                div()
                    .px(px(theme::PANE_PAD))
                    .pt(px(16.))
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .children(draw::foot_line(foot))
                    .children(link.map(|url| draw::open_in("info-open", network).on_click(move |_, _, cx| cx.open_url(&url)))),
            );
        }
        body
    }

    fn head(&self, person: &Person, banner_path: Option<String>, accent: Option<u32>, calling: bool, more: Option<AnyElement>, cx: &mut Context<Self>) -> Div {
        let ring = Ring::on(theme::pane());
        // The band's slot is kept with or without a colour, so nothing below moves.
        div()
            .relative()
            .h(px(16. + draw::AVATAR))
            .children(draw::banner_band(banner_path, accent, theme::pane()))
            .child(
                div()
                    .absolute()
                    .top(px(16.))
                    .left(px(theme::PANE_PAD))
                    .child(person_avatar(&self.hub, person, draw::AVATAR, &ring, calling, cx)),
            )
            .children(more.map(draw::head_more))
    }

    /// The person's "…".
    fn more_button(&self, person: &Person, seen: &Seen) -> AnyElement {
        let (key, seen) = (person.key.clone(), seen.clone());
        let shell = self.shell.clone();
        icon_button("info-more", "icons/ellipsis.svg", false)
            .tooltip(tip("More", None))
            .on_mouse_down(MouseButton::Left, move |event, window, cx| {
                cx.stop_propagation();
                let alt = window.modifiers().alt;
                let float = Float::Person { person: key.clone(), seen: seen.clone(), alt };
                let _ = shell.update(cx, |shell, cx| shell.open_float(float, event.position, cx));
            })
            .into_any_element()
    }

    fn person_actions(&self, person: &Person, actions: &facts::Actions, seen: &Seen, more: Option<AnyElement>, cx: &mut Context<Self>) -> Div {
        let mut row = div().flex().items_center().gap(px(8.));
        if actions.request {
            let (accept, ignore) = (person.clone(), person.clone());
            row = row
                .child(
                    button("info-accept", ButtonKind::Primary, "Accept").flex_1().on_click(cx.listener(move |this, _, _, cx| {
                        let person = accept.clone();
                        this.with_shell(cx, move |shell, cx| shell.relate(&person, RelateAction::Accept, cx));
                    })),
                )
                .child(
                    button("info-ignore", ButtonKind::Secondary, "Ignore").flex_1().on_click(cx.listener(move |this, _, _, cx| {
                        let person = ignore.clone();
                        this.with_shell(cx, move |shell, cx| shell.relate(&person, RelateAction::Ignore, cx));
                    })),
                );
        }
        if actions.message {
            let message = person.clone();
            row = row.child(
                draw::action("info-message", ButtonKind::Primary, "icons/message-square.svg", "Message".into(), false).on_click(
                    cx.listener(move |this, _, _, cx| {
                        let person = message.clone();
                        this.with_shell(cx, move |shell, cx| shell.open_person(&person, cx));
                    }),
                ),
            );
        }
        if let Some(call) = &actions.call {
            let restricted = matches!(call, Call::Restricted);
            let enabled = seen.online && !restricted;
            let (who, direct) = (person.clone(), self.row.as_ref().map(|row| row.key.clone()));
            let network = person.key.network;
            let icon = if restricted {
                "icons/phone-off.svg"
            } else if matches!(call, Call::Handoff(_)) && network == Network::Slack {
                "icons/headphones.svg"
            } else {
                "icons/phone.svg"
            };
            let words = facts::call_label(call, network, actions.message);
            let button = draw::action("info-call", ButtonKind::Secondary, icon, words, matches!(call, Call::Handoff(_)));
            let button = match call {
                Call::Handoff(full) if enabled => button.tooltip(tip(full.clone(), None)),
                _ => button,
            };
            let handoff = matches!(call, Call::Handoff(_));
            row = row.child(if enabled {
                button.on_click(cx.listener(move |this, _, _, cx| {
                    let (who, direct) = (who.clone(), direct.clone());
                    this.with_shell(cx, move |shell, cx| match (handoff, direct) {
                        (true, Some(direct)) => shell.call_handoff(direct, cx),
                        // No DM held yet: open it; its header hands the call off.
                        (true, None) => shell.open_person(&who, cx),
                        _ if !only_draws() => shell.call_person(&who, cx),
                        _ => {}
                    });
                }))
            } else if restricted {
                button
                    .opacity(0.4)
                    .cursor_default()
                    .tooltip(tip(format!("{} restricts calls", person.name), None))
            } else {
                button
                    .opacity(0.4)
                    .cursor_default()
                    .tooltip(tip(format!("{} is offline", person.key.network.label()), None))
            });
        }
        row.children(more)
    }

    fn about(&self, profile: &Profile, show_note: bool, cx: &mut Context<Self>) -> Div {
        let bio = profile.bio.trim().to_owned();
        let note = profile.note.trim().to_owned();
        let streamer = crate::gui::streamer::is_active();
        let hide_bio = streamer && crate::gui::streamer::contains_sensitive(&bio) && !self.revealed_sensitive.contains("bio");
        let hide_note = streamer && crate::gui::streamer::contains_sensitive(&note) && !self.revealed_sensitive.contains("note");
        let long = bio.chars().count() > 180 || bio.lines().count() > 4;
        let folded = long && !self.about_open;
        div()
            .flex()
            .flex_col()
            .when(!bio.is_empty(), |about| {
                if hide_bio {
                    about.child(sensitive_cover("info-reveal-bio", cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        this.revealed_sensitive.insert("bio".into());
                        cx.notify();
                    })))
                } else {
                    about.child(div().type_ui().when(folded, |text| text.line_clamp(4)).child(bio)).when(long, |about| {
                        about.child(
                            div()
                                .id("info-more-bio")
                                .type_ui()
                                .text_color(theme::accent_text())
                                .cursor_pointer()
                                .child(if folded { "more" } else { "less" })
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.about_open = !this.about_open;
                                    cx.notify();
                                })),
                        )
                    })
                }
            })
            .when(show_note && !note.is_empty(), |about| {
                about
                    .child(div().mt(px(8.)).type_micro().text_color(theme::text_faint()).child("Note · only you see this"))
                    .child(if hide_note {
                        sensitive_cover("info-reveal-note", cx.listener(|this, _, _, cx| {
                            cx.stop_propagation();
                            this.revealed_sensitive.insert("note".into());
                            cx.notify();
                        }))
                        .into_any_element()
                    } else {
                        div().type_ui().text_color(theme::text_soft()).child(note).into_any_element()
                    })
            })
    }

    fn contact_row(&self, ix: usize, contact: Contact, cx: &mut Context<Self>) -> impl IntoElement {
        let streamer = crate::gui::streamer::is_active();
        let phone = contact.kind == ContactKind::Phone || contact.masked;
        let streamer_locked = streamer && (phone || contact.kind == ContactKind::Email);
        let masked = streamer_locked || (phone && !self.phones_shown);
        let icon = match contact.kind {
            ContactKind::Email => "icons/mail.svg",
            ContactKind::Phone => "icons/phone.svg",
            ContactKind::Other => "icons/link.svg",
        };
        let what = match contact.kind {
            ContactKind::Email => "Email",
            ContactKind::Phone => "Phone number",
            ContactKind::Other => "Contact",
        };
        let words = facts::contact_words_for(&contact, self.phones_shown, streamer);
        let other_key = format!("other:{}", contact.value);
        let hide_other = streamer
            && contact.kind == ContactKind::Other
            && crate::gui::streamer::contains_sensitive(&contact.value)
            && !self.revealed_sensitive.contains(&other_key);
        let value = contact.value.clone();
        div()
            .id(("info-contact", ix))
            .when(!hide_other, |row| row.h(px(theme::ROW_ONE)))
            .when(hide_other, |row| row.min_h(px(theme::ROW_ONE)).py(px(4.)))
            .mx(px(-8.))
            .px(px(8.))
            .rounded(px(theme::R_CONTROL))
            .flex()
            .items_center()
            .gap(px(8.))
            .type_ui()
            .when(!streamer_locked, |row| row.cursor_pointer().hover(|row| row.bg(theme::hover())))
            .child(glyph(icon, 16., theme::text_soft()))
            .child(if hide_other {
                let key = other_key;
                sensitive_cover(
                    SharedString::from(format!("info-reveal-other-{ix}")),
                    cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.revealed_sensitive.insert(key.clone());
                        cx.notify();
                    }),
                )
                .into_any_element()
            } else {
                div().flex_1().min_w_0().truncate().child(words).into_any_element()
            })
            .when(masked && !streamer_locked, |row| {
                row.child(
                    button(("info-show", ix), ButtonKind::Ghost, "Show").h(px(24.)).px(px(6.)).type_small().on_click(cx.listener(
                        |this, _, _, cx| {
                            cx.stop_propagation();
                            this.phones_shown = true;
                            cx.notify();
                        },
                    )),
                )
            })
            // A masked number is not copied: the click that shows it is the one that reveals it.
            // In Streamer mode, phone numbers and emails stay masked and cannot be revealed or copied.
            .on_click(cx.listener(move |this, _, _, cx| {
                if streamer_locked || hide_other {
                    return;
                }
                if masked {
                    this.phones_shown = true;
                    cx.notify();
                } else {
                    this.copy(value.clone(), what, cx);
                }
            }))
    }

    fn in_common(&self, person: &Person, profile: &Profile, common: Option<&facts::InCommon>, cx: &mut Context<Self>) -> Div {
        let spaces = &self.spaces;
        let account = person.key.account();
        let mut rows = div().flex().flex_col();
        let friend_count = profile.mutual_friends.max(profile.mutual_people.len() as u32);
        if friend_count > 0 {
            let expandable = !profile.mutual_people.is_empty();
            let ring = Ring::on(theme::pane());
            let faces: Vec<Div> = profile
                .mutual_people
                .iter()
                .take(3)
                .map(|friend| person_avatar(&self.hub, friend, 18., &ring, false, cx))
                .collect();
            let toggle = div()
                .id("info-mutual-friends")
                .h(px(theme::ROW_ONE))
                .mx(px(-8.))
                .px(px(8.))
                .rounded(px(theme::R_CONTROL))
                .flex()
                .items_center()
                .gap(px(8.))
                .type_ui()
                .when(faces.is_empty(), |row| row.child(glyph("icons/users.svg", 16., theme::text_soft())))
                .when(!faces.is_empty(), |row| row.child(div().flex().items_center().gap(px(2.)).children(faces)))
                .child(div().flex_1().min_w_0().truncate().child(facts::mutual_friends_words(friend_count)))
                .when(expandable, |row| {
                    let icon = if self.friends_open { "icons/chevron-down.svg" } else { "icons/chevron-right.svg" };
                    row.cursor_pointer()
                        .hover(|r| r.bg(theme::hover()))
                        .child(glyph(icon, 14., theme::text_faint()))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.friends_open = !this.friends_open;
                            cx.notify();
                        }))
                });
            rows = rows.child(toggle);
            if self.friends_open && expandable {
                for (ix, friend) in profile.mutual_people.iter().enumerate() {
                    let key = friend.key.clone();
                    let ring = Ring::row(theme::pane(), false, "mutual-friend");
                    rows = rows.child(
                        div()
                            .id(("info-mutual-friend", ix))
                            .group("mutual-friend")
                            .h(px(theme::ROW_ONE))
                            .mx(px(-8.))
                            .pl(px(20.))
                            .pr(px(8.))
                            .rounded(px(theme::R_CONTROL))
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .type_ui()
                            .cursor_pointer()
                            .hover(|r| r.bg(theme::hover()))
                            .child(person_avatar(&self.hub, friend, 20., &ring, false, cx))
                            .child(div().flex_1().min_w_0().truncate().child(friend.name.clone()))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                let key = key.clone();
                                this.with_shell(cx, move |shell, cx| shell.details_person(key, None, cx));
                            })),
                    );
                }
            }
        }
        if !profile.mutual_space_items.is_empty() {
            for (ix, item) in profile.mutual_space_items.iter().take(facts::SPACES_SHOWN).enumerate() {
                let known = spaces.iter().find(|space| space.key == item.key);
                let icon = known.and_then(|space| space.icon.as_ref()).map(|icon| self.hub.file(&account, icon, cx));
                let key = item.key.clone();
                let mut row = draw::place_row(("info-space", ix), &item.key, &item.name, icon.as_ref());
                if !item.nickname.is_empty() {
                    row = row.child(
                        div()
                            .flex_none()
                            .max_w(px(100.))
                            .truncate()
                            .type_small()
                            .text_color(theme::text_faint())
                            .child(item.nickname.clone()),
                    );
                }
                rows = rows.child(row.cursor_pointer().hover(|row| row.bg(theme::hover())).on_click(cx.listener(
                    move |this, _, _, cx| {
                        let key = key.clone();
                        this.with_shell(cx, move |shell, cx| shell.go(crate::gui::sidebar::Mode::Space(key), cx));
                    },
                )));
            }
            if let Some(common) = common.filter(|c| c.more > 0) {
                rows = rows.child(
                    div().h(px(theme::ROW_ONE)).flex().items_center().type_ui().text_color(theme::text_soft()).child(format!("{} more", common.more)),
                );
            }
            return rows;
        }
        let Some(common) = common else {
            return rows;
        };
        if common.names.is_empty() {
            // CONTRACT: no request names the groups behind `mutual_total`, so the count stays a line.
            return rows.child(draw::fact("info-common", "icons/users.svg", common.words.clone(), ""));
        }
        for (ix, name) in common.names.iter().enumerate() {
            let known = spaces.iter().find(|space| space.key.account() == account && space.name == *name);
            let key = known.map(|space| space.key.clone()).unwrap_or_else(|| Key { id: name.clone(), ..person.key.clone() });
            let icon = known.and_then(|space| space.icon.as_ref()).map(|icon| self.hub.file(&account, icon, cx));
            let row = draw::place_row(("info-space", ix), &key, name, icon.as_ref());
            rows = rows.child(match known {
                Some(_) => row.cursor_pointer().hover(|row| row.bg(theme::hover())).on_click(cx.listener(move |this, _, _, cx| {
                    let key = key.clone();
                    this.with_shell(cx, move |shell, cx| shell.go(crate::gui::sidebar::Mode::Space(key), cx));
                })),
                None => row,
            });
        }
        if common.more > 0 {
            rows = rows.child(
                div().h(px(theme::ROW_ONE)).flex().items_center().type_ui().text_color(theme::text_soft()).child(format!("{} more", common.more)),
            );
        }
        rows
    }

    fn safety_section(&self, person: &Person, digits: String, status: &str, online: bool, cx: &mut Context<Self>) -> Div {
        let copy_digits = digits.clone();
        let changed = status.to_ascii_lowercase().contains("changed");
        let verified = status.eq_ignore_ascii_case("verified");
        let mut block = div()
            .flex()
            .flex_col()
            .gap(px(6.))
            .child(
                div()
                    .id("info-safety-digits")
                    .p(px(8.))
                    .rounded(px(theme::R_CONTROL))
                    .bg(theme::raised())
                    .type_small()
                    .text_color(theme::text())
                    .cursor_pointer()
                    .hover(|row| row.bg(theme::hover()))
                    .child(digits)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.copy(copy_digits.clone(), "Safety number", cx);
                    })),
            );
        if !status.is_empty() {
            let color = if changed { theme::danger() } else { theme::text_soft() };
            block = block.child(div().type_small().text_color(color).child(status.to_owned()));
        }
        if person.key.network == Network::Signal && online {
            let (label, prefix) = if changed {
                ("Approve new safety number", "\u{1}signal-safety-approve\u{1}")
            } else if verified {
                ("Clear verification", "\u{1}signal-safety-unverify\u{1}")
            } else {
                ("Mark as verified", "\u{1}signal-safety-verify\u{1}")
            };
            let cmd = format!("{prefix}{}", person.key.id);
            let account = person.key.account();
            block = block.child(
                button("info-safety-action", ButtonKind::Secondary, label)
                    .w_full()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let pane = cx.weak_entity();
                        let shell = this.shell.clone();
                        let request = Request::Handoff {
                            conversation: Key::new(&account, cmd.clone()),
                        };
                        super::ask_later(cx, request, move |answer, cx| {
                            if matches!(answer, Ok(Response::Link { .. })) {
                                let _ = pane.update(cx, |this, cx| this.retry(cx));
                            } else if let Ok(Response::Error { detail, .. }) = answer {
                                let _ = shell.update(cx, |shell, cx| {
                                    shell.toast(Some(("icons/circle-alert.svg", theme::danger())), detail, cx);
                                });
                            }
                        });
                    })),
            );
        }
        block
    }

    fn failed_line(&self, cx: &mut Context<Self>) -> Div {
        div()
            .px(px(theme::PANE_PAD))
            .pt(px(12.))
            .flex()
            .items_center()
            .justify_between()
            .type_small()
            .text_color(theme::text_soft())
            .child("Couldn't load the rest")
            .child(
                button("info-retry", ButtonKind::Ghost, "Retry")
                    .h(px(24.))
                    .px(px(6.))
                    .type_small()
                    .on_click(cx.listener(|this, _, _, cx| this.retry(cx))),
            )
    }

    /// Finds the picture for the top of a conversation's Details. The hub's pictures are the small
    /// ones lists draw, so the network's larger one is asked for, once for each picture.
    fn want_hero(&mut self, cx: &mut Context<Self>) {
        let Some((account, file)) = self.row.as_ref().and_then(|row| Some((row.key.account(), row.avatar.clone()?))) else {
            self.hero = None;
            return;
        };
        if self.hero.as_ref().is_some_and(|(id, _)| *id == file.id) {
            return;
        }
        let here = file.path.as_deref().and_then(large_enough);
        let found = here.is_some();
        self.hero = Some((file.id.clone(), here));
        if found {
            return;
        }
        let this = cx.weak_entity();
        let request = Request::Fetch { retry: false, size: Some(HERO_ASKED), account, ids: vec![file.id.clone()], span: None };
        super::ask_later(cx, request, move |answer, cx| {
            let Ok(Response::Media { files }) = answer else {
                return;
            };
            let Some(path) = files.iter().find_map(|file| file.path.as_deref()).and_then(large_enough) else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                if let Some((_, slot)) = this.hero.as_mut().filter(|(id, _)| *id == file.id) {
                    *slot = Some(path);
                    cx.notify();
                }
            });
        });
    }

    /// The picture across the top of a conversation's Details, when there is one large enough.
    pub(in crate::gui) fn hero(&self) -> Option<PathBuf> {
        let details = matches!(self.subject, Some(Subject::Conversation(_)));
        self.hero.as_ref().filter(|_| details).and_then(|(_, path)| path.clone())
    }

    /// The pane draws "Open in" at its foot: a person with a link, or a conversation whose
    /// network has a foot and a link.
    fn foot_opens(&self, network: Network) -> bool {
        match &self.subject {
            Some(Subject::Person { key, .. }) => self.hub.person(key).is_some_and(|person| !person.link.is_empty()),
            _ => facts::foot_opens(network) && self.row.as_ref().and_then(|row| facts::conversation_link(row, self.info.got())).is_some(),
        }
    }

    fn shared_part(&self, network: Network, _: &Window, cx: &mut Context<Self>) -> Div {
        if self.row.as_ref().is_some_and(|row| row.age_restricted) && !self.age_gate_passed {
            return div()
                .px(px(theme::PANE_PAD))
                .py(px(12.))
                .type_small()
                .text_color(theme::text_faint())
                .child("Confirm the age warning to view shared media.");
        }
        let entity = cx.entity();
        let (pick_to, search_to) = (entity.clone(), entity.clone());
        let link = self.row.as_ref().and_then(|row| facts::conversation_link(row, self.info.got()));
        let hooks = shared::Hooks {
            pick: Box::new(move |tab, _, cx| {
                let entity = pick_to.clone();
                pick_to.update(cx, |pane, cx| pane.shared.pick(tab, &entity, cx, |pane: &mut InfoPane| &mut pane.shared));
            }),
            search: Box::new(move |_, cx| {
                let entity = search_to.clone();
                search_to.update(cx, |pane, cx| pane.shared.search(&entity, cx, |pane: &mut InfoPane| &mut pane.shared));
            }),
            // The pane's foot says "Open in" whenever it can; Shared does not say it again.
            open_in: link.filter(|_| !self.foot_opens(network)).map(|url| Box::new(move |_: &mut Window, cx: &mut App| cx.open_url(&url)) as shared::Hook),
        };
        let has_pins = self
            .row
            .as_ref()
            .is_some_and(|row| self.scene.pins_accounts.contains(&row.key.account()));
        // A thing shared carries its sender's name only: who that is, is looked up among the
        // people listed here.
        let person = self.person().and_then(|key| self.hub.person(key));
        let ink = |name: &str| {
            let known = self.members.iter().chain(person.as_ref()).find(|person| person.name == name);
            known.map_or(theme::text_soft(), |person| theme::person_ink(tint_of(&person.name)))
        };
        shared::draw(&self.shared, network, has_pins, &self.hub, self.width, &ink, hooks, cx)
    }
}

impl Render for InfoPane {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut hero = None;
        let body = match self.subject.clone() {
            None => None,
            Some(Subject::Person { key, space }) => {
                let profiled = self.profile.got().filter(|profile| profile.person.key == key).map(|profile| profile.person.clone());
                // Someone seen only as a message's sender is still a profile: the id is all that is known.
                let person = self.hub.person(&key).or(profiled).unwrap_or_else(|| Person::new(key.clone(), key.id.clone()));
                Some(self.person_body(&person, space.as_ref(), window, cx))
            }
            Some(Subject::Conversation(_)) => self.row.clone().map(|row| {
                let (picture, body) = profile::details::conversation(self, &row, window, cx);
                hero = picture;
                body
            }),
            Some(Subject::Space(key)) => Some(profile::details::space(self, &key, window, cx)),
        };
        // The picture stays while the page scrolls: the pane's close and the window's own buttons
        // lie over it, and would lie over the page's words otherwise.
        // The page is as wide as the pane: its own margin has room for the scrollbar.
        let page = crate::gui::components::scroll::scroll_page("info-scroll-frame", div().id("info-scroll").size_full().min_w(px(self.width + 2. * theme::PANE_PAD)).overflow_y_scroll().pb(px(crate::gui::phone::tokens::safe_bottom())).children(body));
        div().size_full().flex().flex_col().children(hero).child(div().flex_1().min_h_0().child(page))
    }
}

/// What `details` reads of the pane: the hub, the scene, the answers, the Space and the
/// inline members.
type Parts<'a> = (&'a Hub, &'a Scene, Option<&'a ConversationInfo>, Option<&'a SpaceInfo>, Option<&'a Space>, &'a [Person]);

impl InfoPane {
    pub(in crate::gui) fn parts(&self) -> Parts<'_> {
        (&self.hub, &self.scene, self.info.got(), self.space_info.got(), self.space.as_ref(), &self.members)
    }

    /// Draws the new RSVP before the next info read. The request itself is fire-and-forget.
    pub(in crate::gui) fn note_meeting_response(&mut self, response: protocol::MeetingResponse) {
        if let Answer::Got(info) = &mut self.info {
            if let Some(meeting) = info.meeting.as_mut() {
                meeting.response = response;
            }
        }
    }

    pub(in crate::gui) fn waiting(&self) -> (bool, bool, bool) {
        let waiting = match self.subject {
            Some(Subject::Space(_)) => matches!(self.space_info, Answer::Waiting),
            _ => matches!(self.info, Answer::Waiting),
        };
        let failed = match self.subject {
            Some(Subject::Space(_)) => matches!(self.space_info, Answer::Failed),
            _ => matches!(self.info, Answer::Failed),
        };
        (waiting, failed, self.waited(150))
    }

    pub(in crate::gui) fn notify_shown(&self, row: &Conversation) -> Notify {
        self.notify_of(row, self.info.got().map(|info| info.notify))
    }

    pub(in crate::gui) fn notify_to(&mut self, conversation: Key, notify: Notify, cx: &mut Context<Self>) {
        self.set_notify(conversation, notify, cx);
    }

    pub(in crate::gui) fn space_notify_shown(&self, space: &Key, told: Notify) -> Notify {
        match &self.space_notify_set {
            Some((key, notify)) if key == space => *notify,
            _ => told,
        }
    }

    pub(in crate::gui) fn space_notify_to(&mut self, space: Key, notify: Notify, cx: &mut Context<Self>) {
        let previous = self.space_notify_set.clone();
        self.space_notify_set = Some((space.clone(), notify));
        cx.notify();
        if only_draws() {
            return;
        }
        let pane = cx.weak_entity();
        let shell = self.shell.clone();
        let saved = space.clone();
        super::ask_later(
            cx,
            Request::SetSpaceNotify { space, notify, until: None, category: None },
            move |answer, cx| {
                let accepted = matches!(&answer, Ok(Response::Ok));
                let _ = pane.update(cx, |this, cx| {
                    let still = this.space_notify_set.as_ref().is_some_and(|(key, set)| key == &saved && *set == notify);
                    if still {
                        this.space_notify_set = kept_notify(previous, &saved, notify, accepted);
                        if accepted {
                            if let Answer::Got(info) = &mut this.space_info {
                                if info.space.key == saved {
                                    info.notify = notify;
                                }
                            }
                        }
                        cx.notify();
                    }
                });
                if accepted {
                    return;
                }
                let detail = match answer {
                    Ok(Response::Error { detail, .. }) => detail,
                    Err(err) => crate::client::trouble_words("save", &err),
                    _ => crate::client::OTHER_ANSWER.to_owned(),
                };
                let _ = shell.update(cx, |shell, cx| {
                    shell.toast(Some(("icons/circle-alert.svg", theme::danger())), format!("Can't change notifications: {detail}"), cx);
                });
            },
        );
    }

    pub(in crate::gui) fn shared_of(&self, network: Network, window: &Window, cx: &mut Context<Self>) -> Div {
        self.shared_part(network, window, cx)
    }

    pub(in crate::gui) fn failed_of(&self, cx: &mut Context<Self>) -> Div {
        self.failed_line(cx)
    }

    pub(in crate::gui) fn shell_do(&self, cx: &mut App, then: impl FnOnce(&mut Shell, &mut Context<Shell>)) {
        self.with_shell(cx, then);
    }

    pub(in crate::gui) fn online_of(&self, network: Network) -> bool {
        self.online(network)
    }

    pub(in crate::gui) fn shell_weak(&self) -> WeakEntity<Shell> {
        self.shell.clone()
    }

    pub(in crate::gui) fn managing(&self) -> Option<&(Key, ManageKind, Entity<crate::gui::input::TextInput>)> {
        self.manage.as_ref()
    }

    pub(in crate::gui) fn channel_boosts(&self, key: &Key) -> Option<&protocol::ChannelBoosts> {
        match self.boosts.as_ref() {
            Some((held, Answer::Got(status))) if held == key => Some(status),
            _ => None,
        }
    }

    pub(in crate::gui) fn boosts_waiting(&self, key: &Key) -> bool {
        matches!(&self.boosts, Some((held, Answer::Waiting)) if held == key)
    }

    pub(in crate::gui) fn boost_confirming(&self, key: &Key) -> bool {
        self.boost_confirm && self.boosts.as_ref().is_some_and(|(held, _)| held == key)
    }

    pub(in crate::gui) fn ask_boost_confirm(&mut self, cx: &mut Context<Self>) {
        self.boost_confirm = true;
        cx.notify();
    }

    pub(in crate::gui) fn cancel_boost(&mut self, cx: &mut Context<Self>) {
        self.boost_confirm = false;
        cx.notify();
    }

    pub(in crate::gui) fn confirm_boost(&mut self, cx: &mut Context<Self>) {
        let Some(key) = self.boosts.as_ref().map(|(key, _)| key.clone()) else {
            return;
        };
        self.boost_confirm = false;
        let this = cx.weak_entity();
        super::ask_later(cx, Request::ApplyBoost { conversation: key.clone() }, move |answer, cx| {
            let _ = this.update(cx, |this, cx| {
                if let Ok(Response::Boosts { status, conversation }) = answer {
                    if this.boosts.as_ref().is_some_and(|(held, _)| held == &conversation) {
                        this.boosts = Some((key, Answer::Got(status)));
                    }
                }
                cx.notify();
            });
        });
    }

    fn load_boosts(&mut self, key: Key, cx: &mut Context<Self>) {
        let channel = self.row.as_ref().is_some_and(|row| row.key == key && row.key.network == Network::Telegram && row.kind == protocol::ConversationKind::Channel);
        if !channel {
            return;
        }
        if self.boosts.as_ref().is_some_and(|(held, answer)| held == &key && !matches!(answer, Answer::Failed)) {
            return;
        }
        self.boosts = Some((key.clone(), Answer::Waiting));
        let this = cx.weak_entity();
        super::ask_later(cx, Request::GetBoosts { conversation: key.clone() }, move |answer, cx| {
            let _ = this.update(cx, |this, cx| {
                let Some((held, slot)) = this.boosts.as_mut() else {
                    return;
                };
                if held != &key {
                    return;
                }
                *slot = match answer {
                    Ok(Response::Boosts { status, .. }) => Answer::Got(status),
                    _ => Answer::Failed,
                };
                cx.notify();
            });
        });
    }

    /// Asks for the invite links this account made in a Telegram group or channel it may make
    /// them for, once per Details: they are the links the pane copies and revokes.
    fn load_invites(&mut self, key: Key, cx: &mut Context<Self>) {
        if !self.row.as_ref().is_some_and(|row| row.key == key && facts::can_create_invite(row)) {
            return;
        }
        if self.invites.as_ref().is_some_and(|(held, answer)| held == &key && !matches!(answer, Answer::Failed)) {
            return;
        }
        self.invites = Some((key.clone(), Answer::Waiting));
        let this = cx.weak_entity();
        super::ask_later(cx, Request::ChatInvites { conversation: key.clone(), revoked: false }, move |answer, cx| {
            let _ = this.update(cx, |this, cx| {
                let Some((held, slot)) = this.invites.as_mut() else {
                    return;
                };
                if held != &key {
                    return;
                }
                *slot = match answer {
                    Ok(Response::ChatInvites { invites, .. }) => Answer::Got(invites),
                    _ => Answer::Failed,
                };
                cx.notify();
            });
        });
    }

    /// Asks for the join requests waiting in a Telegram group or channel (`Request::JoinRequests`),
    /// at most the hundred chatd answers with. A list already shown stays until the answer.
    fn load_requests(&mut self, key: Key, cx: &mut Context<Self>) {
        if matches!(self.requests, Some((ref held, Answer::Waiting)) if *held == key) {
            return;
        }
        if !self.requests.as_ref().is_some_and(|(held, _)| *held == key) {
            self.requests = Some((key.clone(), Answer::Waiting));
        }
        let this = cx.weak_entity();
        super::ask_later(cx, Request::JoinRequests { conversation: key.clone(), link: None, limit: 100 }, move |answer, cx| {
            let _ = this.update(cx, |this, cx| {
                let Some((held, slot)) = this.requests.as_mut() else {
                    return;
                };
                if held != &key {
                    return;
                }
                *slot = match answer {
                    Ok(Response::JoinRequests { requests, .. }) => Answer::Got(requests),
                    // A list already shown stays when asking again comes to nothing.
                    _ if slot.got().is_none() => Answer::Failed,
                    _ => slot.clone(),
                };
                cx.notify();
            });
        });
    }

    /// Folds or unfolds the "Requests" row of a Telegram group or channel. Unfolding asks for
    /// the waiting requests, so what it lists is what the network holds now.
    pub(in crate::gui) fn toggle_requests(&mut self, conversation: &Key, cx: &mut Context<Self>) {
        self.requests_open = if self.requests_open(conversation) { None } else { Some(conversation.clone()) };
        if self.requests_open(conversation) {
            self.load_requests(conversation.clone(), cx);
        }
        cx.notify();
    }

    /// The join requests waiting in the conversation, once asked.
    pub(in crate::gui) fn requests_for(&self, conversation: &Key) -> Option<&[protocol::JoinRequest]> {
        self.requests.as_ref().filter(|(key, _)| key == conversation).and_then(|(_, answer)| answer.got()).map(Vec::as_slice)
    }

    /// Whether asking for the conversation's join requests came to nothing.
    pub(in crate::gui) fn requests_failed(&self, conversation: &Key) -> bool {
        matches!(&self.requests, Some((held, Answer::Failed)) if held == conversation)
    }

    /// Whether Details' "Requests" row is unfolded for this conversation.
    pub(in crate::gui) fn requests_open(&self, conversation: &Key) -> bool {
        self.requests_open.as_ref() == Some(conversation)
    }

    /// The invite links this account made in the conversation, once asked.
    pub(in crate::gui) fn invites_for(&self, conversation: &Key) -> Option<&[protocol::ChatInviteLink]> {
        self.invites.as_ref().filter(|(key, _)| key == conversation).and_then(|(_, answer)| answer.got()).map(Vec::as_slice)
    }

    /// Makes an invite link for a Telegram group or channel (`Request::CreateInvite`), as the
    /// network makes one with nothing set. The pane lists it once chatd answers.
    pub(in crate::gui) fn create_invite(&mut self, conversation: Key, cx: &mut Context<Self>) {
        let key = conversation.clone();
        let request = Request::CreateInvite {
            conversation,
            title: None,
            expire_date: None,
            usage_limit: None,
            request_needed: false,
        };
        self.manage_then(request, cx, move |pane, answer, cx| {
            if let Ok(Response::ChatInvite { invite }) = answer {
                pane.link_answered(&key, invite);
                cx.notify();
            }
        });
    }

    /// Revokes one invite link of a Telegram group or channel (`Request::RevokeInvite`). The
    /// pane stops listing it once chatd answers.
    pub(in crate::gui) fn revoke_invite(&mut self, conversation: &Key, link: String, cx: &mut Context<Self>) {
        let key = conversation.clone();
        self.manage_then(Request::RevokeInvite { conversation: key.clone(), link }, cx, move |pane, answer, cx| {
            if let Ok(Response::ChatInvite { invite }) = answer {
                pane.link_answered(&key, invite);
                cx.notify();
            }
        });
    }

    /// Keeps what the pane shows of a chat's links in step with one chatd answered about.
    fn link_answered(&mut self, key: &Key, invite: &protocol::ChatInviteLink) {
        let listed = match self.invites.take() {
            Some((held, Answer::Got(listed))) if held == *key => listed,
            _ => Vec::new(),
        };
        let own = self.info.got_mut().filter(|info| info.conversation.key == *key).map(|info| &mut info.link);
        let listed = match own {
            Some(own) => facts::link_answered(own, listed, invite),
            None => facts::link_answered(&mut String::new(), listed, invite),
        };
        self.invites = Some((key.clone(), Answer::Got(listed)));
    }

    /// Approves or declines one who asked to join a Telegram group or channel. Once chatd says
    /// it is done, the request leaves the list and the "Requests" count goes down by one.
    pub(in crate::gui) fn answer_join_request(&mut self, conversation: &Key, user_id: &str, approved: bool, cx: &mut Context<Self>) {
        let (key, asked) = (conversation.clone(), user_id.to_owned());
        self.manage_then(facts::join_request_answer(conversation, user_id, approved), cx, move |pane, answer, cx| {
            if !matches!(answer, Ok(Response::Ok)) {
                return;
            }
            if let Some((held, Answer::Got(requests))) = pane.requests.as_mut() {
                if held == &key {
                    requests.retain(|request| request.user_id != asked);
                }
            }
            if let Answer::Got(info) = &mut pane.info {
                if info.conversation.key == key {
                    info.pending_requests = info.pending_requests.saturating_sub(1);
                }
            }
            cx.notify();
        });
    }

    pub(in crate::gui) fn share_history(&self) -> protocol::HistoryShare {
        self.share_history
    }

    pub(in crate::gui) fn cycle_share_history(&mut self, cx: &mut Context<Self>) {
        self.share_history = match self.share_history {
            protocol::HistoryShare::None => protocol::HistoryShare::Days { days: 7 },
            protocol::HistoryShare::Days { .. } => protocol::HistoryShare::All,
            protocol::HistoryShare::All => protocol::HistoryShare::None,
        };
        cx.notify();
    }

    pub(in crate::gui) fn pending_remove(&self) -> Option<&(Key, String, String)> {
        self.pending_remove.as_ref()
    }

    pub(in crate::gui) fn start_manage(
        &mut self,
        conversation: Key,
        kind: ManageKind,
        initial: &str,
        placeholder: &'static str,
        cx: &mut Context<Self>,
    ) {
        let initial = initial.to_owned();
        let input = cx.new(|cx| {
            let mut field = crate::gui::input::TextInput::new(placeholder, cx);
            if !initial.is_empty() {
                field.set_text(&initial, cx);
            }
            field
        });
        self.share_history = protocol::HistoryShare::None;
        self.manage = Some((conversation, kind, input));
        cx.notify();
    }

    pub(in crate::gui) fn cancel_manage(&mut self, cx: &mut Context<Self>) {
        self.manage = None;
        self.share_history = protocol::HistoryShare::None;
        cx.notify();
    }

    pub(in crate::gui) fn submit_manage(&mut self, cx: &mut Context<Self>) {
        let Some((conversation, kind, input)) = self.manage.take() else {
            return;
        };
        let chosen_history = self.share_history;
        self.share_history = protocol::HistoryShare::None;
        let value = input.read(cx).text().trim().to_owned();
        // A Tiny group's name may be cleared: it is then called by its people again.
        let clears = conversation.network == Network::Tiny
            && self.row.as_ref().is_some_and(|row| row.key == conversation && row.kind == protocol::ConversationKind::Group);
        let request = match kind {
            ManageKind::Rename if !value.is_empty() || clears => Request::ConversationUpdate {
                conversation,
                title: Some(value),
                topic: None,
                description: None,
            },
            ManageKind::Topic => Request::ConversationUpdate {
                conversation,
                title: None,
                topic: Some(value),
                description: None,
            },
            ManageKind::Description => Request::ConversationUpdate {
                conversation,
                title: None,
                topic: None,
                description: Some(value),
            },
            ManageKind::AddMembers => {
                let people: Vec<String> = value
                    .split(',')
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
                    .collect();
                if people.is_empty() {
                    cx.notify();
                    return;
                }
                if let Some(row) = self.row.as_ref().filter(|r| {
                    r.key == conversation
                        && r.kind == protocol::ConversationKind::Direct
                        && r.key.network == Network::Discord
                }) {
                    let account = row.key.account();
                    let mut keys: Vec<Key> = Vec::new();
                    if let Some(peer) = row.peer.as_deref().filter(|p| !p.is_empty()) {
                        keys.push(Key::new(&account, peer));
                    }
                    for id in people {
                        let k = Key::new(&account, id);
                        if !keys.contains(&k) {
                            keys.push(k);
                        }
                    }
                    let shell = self.shell.clone();
                    super::ask_later(cx, Request::StartGroup { account, people: keys, title: None }, move |answer, cx| {
                        match answer {
                            Ok(Response::Conversation { conversation }) => {
                                let _ = shell.update(cx, |shell, cx| {
                                    shell.select(conversation.key, &conversation.title, cx);
                                });
                            }
                            Ok(Response::Error { detail, .. }) => {
                                let _ = shell.update(cx, |shell, cx| {
                                    shell.toast(Some(("icons/circle-alert.svg", theme::danger())), detail, cx);
                                });
                            }
                            _ => {}
                        }
                    });
                    cx.notify();
                    return;
                }
                let share_history = (conversation.network == Network::Teams
                    && self.row.as_ref().is_some_and(|r| r.kind == protocol::ConversationKind::Group))
                .then_some(chosen_history);
                Request::MembersAdd { conversation, people, share_history }
            }
            ManageKind::Nickname => {
                let space = conversation.clone();
                let req = Request::SetNickname {
                    space: space.clone(),
                    nickname: (!value.is_empty()).then_some(value),
                };
                let this = cx.weak_entity();
                super::ask_later(cx, req, move |answer, cx| {
                    if matches!(answer, Ok(Response::Ok)) {
                        let _ = this.update(cx, |this, cx| {
                            if this.subject == Some(Subject::Space(space.clone())) {
                                this.space_info = Answer::Waiting;
                                let known = this.space.clone();
                                this.show_space(space, known, cx);
                            }
                        });
                    }
                });
                cx.notify();
                return;
            }
            _ => {
                cx.notify();
                return;
            }
        };
        let shell = self.shell.clone();
        super::ask_later(cx, request, move |answer, cx| {
            if let Ok(Response::Error { detail, .. }) = answer {
                let _ = shell.update(cx, |shell, cx| {
                    shell.toast(Some(("icons/circle-alert.svg", theme::danger())), detail, cx);
                });
            }
        });
        cx.notify();
    }

    pub(in crate::gui) fn ask_remove_member(&mut self, conversation: Key, person_id: String, person_name: String, cx: &mut Context<Self>) {
        self.pending_remove = Some((conversation, person_id, person_name));
        cx.notify();
    }

    pub(in crate::gui) fn cancel_remove_member(&mut self, cx: &mut Context<Self>) {
        self.pending_remove = None;
        cx.notify();
    }

    pub(in crate::gui) fn confirm_remove_member(&mut self, cx: &mut Context<Self>) {
        let Some((conversation, person, _)) = self.pending_remove.take() else {
            return;
        };
        let shell = self.shell.clone();
        super::ask_later(cx, Request::MembersRemove { conversation, person }, move |answer, cx| {
            if let Ok(Response::Error { detail, .. }) = answer {
                let _ = shell.update(cx, |shell, cx| {
                    shell.toast(Some(("icons/circle-alert.svg", theme::danger())), detail, cx);
                });
            }
        });
        cx.notify();
    }

    pub(in crate::gui) fn pick_conversation_picture(&mut self, conversation: Key, cx: &mut Context<Self>) {
        let asked = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Choose group picture".into()),
        });
        let shell = self.shell.clone();
        cx.spawn(async move |_, cx| {
            let Ok(Ok(Some(paths))) = asked.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            let req = Request::ConversationPicture {
                conversation,
                path: path.to_string_lossy().into_owned(),
            };
            let answer = cx.background_executor().spawn(async move { crate::client::ask(&req) }).await;
            if let Ok(Response::Error { detail, .. }) = answer {
                let _ = shell.update(cx, |shell, cx| {
                    shell.toast(Some(("icons/circle-alert.svg", theme::danger())), detail, cx);
                });
            }
        })
        .detach();
    }

    pub(in crate::gui) fn clear_conversation_picture(&mut self, conversation: Key, cx: &mut Context<Self>) {
        let shell = self.shell.clone();
        super::ask_later(cx, Request::ConversationPicture { conversation, path: String::new() }, move |answer, cx| {
            if let Ok(Response::Error { detail, .. }) = answer {
                let _ = shell.update(cx, |shell, cx| {
                    shell.toast(Some(("icons/circle-alert.svg", theme::danger())), detail, cx);
                });
            }
        });
    }

    pub(in crate::gui) fn transfer_owner(&mut self, conversation: Key, person: String, cx: &mut Context<Self>) {
        let shell = self.shell.clone();
        super::ask_later(cx, Request::TransferOwner { conversation, person }, move |answer, cx| {
            if let Ok(Response::Error { detail, .. }) = answer {
                let _ = shell.update(cx, |shell, cx| {
                    shell.toast(Some(("icons/circle-alert.svg", theme::danger())), detail, cx);
                });
            }
        });
    }

    pub(in crate::gui) fn pending_mod(&self) -> Option<&PendingMod> {
        self.pending_mod.as_ref()
    }

    pub(in crate::gui) fn admin_log_for(&self, key: &Key) -> Option<&[protocol::AdminLogEntry]> {
        self.admin_log.as_ref().filter(|(k, _)| k == key).map(|(_, entries)| entries.as_slice())
    }

    pub(in crate::gui) fn admin_log_loading(&self) -> bool {
        self.admin_log_loading
    }

    pub(in crate::gui) fn sound_open(&self, conversation: &Key) -> bool {
        self.sound_open.as_ref() == Some(conversation)
    }

    pub(in crate::gui) fn toggle_sound(&mut self, conversation: &Key, cx: &mut Context<Self>) {
        self.sound_open = if self.sound_open(conversation) { None } else { Some(conversation.clone()) };
        cx.notify();
    }

    pub(in crate::gui) fn ask_ban_member(&mut self, conversation: Key, person_id: String, person_name: String, cx: &mut Context<Self>) {
        self.pending_mod = Some(PendingMod::Ban { conversation, person_id, person_name });
        cx.notify();
    }

    pub(in crate::gui) fn ask_promote_admin(&mut self, conversation: Key, person_id: String, person_name: String, cx: &mut Context<Self>) {
        let rank = cx.new(|cx| crate::gui::input::TextInput::new("Custom title (optional)", cx));
        self.pending_mod = Some(PendingMod::Promote { conversation, person_id, person_name, rank });
        cx.notify();
    }

    pub(in crate::gui) fn ask_transfer_owner(&mut self, conversation: Key, person_id: String, person_name: String, cx: &mut Context<Self>) {
        let password = cx.new(|cx| crate::gui::input::TextInput::secret("Two-step verification password", cx));
        self.pending_mod = Some(PendingMod::TransferOwner { conversation, person_id, person_name, password });
        cx.notify();
    }

    pub(in crate::gui) fn cancel_mod(&mut self, cx: &mut Context<Self>) {
        self.pending_mod = None;
        cx.notify();
    }

    pub(in crate::gui) fn confirm_mod(&mut self, cx: &mut Context<Self>) {
        if let Some(PendingMod::TransferOwner { password, .. }) = self.pending_mod.as_ref() {
            if password.read(cx).text().is_empty() {
                cx.notify();
                return;
            }
        }
        let Some(action) = self.pending_mod.take() else {
            return;
        };
        let request = match action {
            PendingMod::Ban { conversation, person_id, .. } => Request::ModerateMember {
                conversation,
                person: person_id,
                action: protocol::MemberModeration::Ban { until: None },
            },
            PendingMod::Promote { conversation, person_id, rank, .. } => {
                let rank = rank.read(cx).text().trim().to_owned();
                Request::SetAdmin {
                    conversation,
                    person: person_id,
                    rights: protocol::AdminRights {
                        change_info: true,
                        delete_messages: true,
                        ban_users: true,
                        invite_users: true,
                        pin_messages: true,
                        rank,
                        ..protocol::AdminRights::default()
                    },
                }
            }
            PendingMod::TransferOwner { conversation, person_id, password, .. } => {
                let password = password.read(cx).text().to_owned();
                Request::TransferOwnership { conversation, person: person_id, password }
            }
        };
        let shell = self.shell.clone();
        super::ask_later(cx, request, move |answer, cx| {
            if let Ok(Response::Error { detail, .. }) = answer {
                let _ = shell.update(cx, |shell, cx| {
                    shell.toast(Some(("icons/circle-alert.svg", theme::danger())), detail, cx);
                });
            }
        });
        cx.notify();
    }

    pub(in crate::gui) fn pick_picture(&mut self, conversation: Key, cx: &mut Context<Self>) {
        if only_draws() {
            return;
        }
        let asked = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Choose photo".into()),
        });
        let shell = self.shell.clone();
        cx.spawn(async move |_, cx| {
            let Ok(Ok(Some(paths))) = asked.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            let path = path.to_string_lossy().into_owned();
            let _ = cx.update(|cx| {
                super::ask_later(cx, Request::ConversationPicture { conversation, path }, move |answer, cx| {
                    if let Ok(Response::Error { detail, .. }) = answer {
                        let _ = shell.update(cx, |shell, cx| {
                            shell.toast(Some(("icons/circle-alert.svg", theme::danger())), detail, cx);
                        });
                    }
                });
            });
        })
        .detach();
    }

    pub(in crate::gui) fn update_chat_settings(&mut self, conversation: Key, settings: protocol::ChatSettings, cx: &mut Context<Self>) {
        self.manage_now(Request::UpdateChatSettings { conversation, settings }, cx);
    }

    /// Sends a group-management request that asks no confirmation, and shows a refusal.
    pub(in crate::gui) fn manage_now(&mut self, request: Request, cx: &mut Context<Self>) {
        self.manage_then(request, cx, |_, _, _| {});
    }

    /// The same, and hands the answer to `then` when the pane is still up. Nothing is sent from
    /// a run that only draws.
    fn manage_then(
        &mut self,
        request: Request,
        cx: &mut Context<Self>,
        then: impl FnOnce(&mut InfoPane, &std::io::Result<Response>, &mut Context<InfoPane>) + 'static,
    ) {
        if only_draws() {
            return;
        }
        let this = cx.weak_entity();
        let shell = self.shell.clone();
        super::ask_later(cx, request, move |answer, cx| {
            if let Ok(Response::Error { detail, .. }) = &answer {
                let _ = shell.update(cx, |shell, cx| {
                    shell.toast(Some(("icons/circle-alert.svg", theme::danger())), detail.clone(), cx);
                });
            }
            let _ = this.update(cx, |this, cx| then(this, &answer, cx));
        });
        cx.notify();
    }

    pub(in crate::gui) fn load_admin_log(&mut self, conversation: Key, cx: &mut Context<Self>) {
        if self.admin_log.as_ref().is_some_and(|(k, _)| k == &conversation) {
            self.admin_log = None;
            cx.notify();
            return;
        }
        self.admin_log_loading = true;
        cx.notify();
        if only_draws() {
            self.admin_log_loading = false;
            return;
        }
        let this = cx.weak_entity();
        let shell = self.shell.clone();
        super::ask_later(cx, Request::AdminLog { conversation: conversation.clone(), limit: 50 }, move |answer, cx| {
            let _ = this.update(cx, |this, cx| {
                this.admin_log_loading = false;
                match answer {
                    Ok(Response::AdminLog { conversation, entries }) => {
                        this.admin_log = Some((conversation, entries));
                    }
                    Ok(Response::Error { detail, .. }) => {
                        let _ = shell.update(cx, |shell, cx| {
                            shell.toast(Some(("icons/circle-alert.svg", theme::danger())), detail, cx);
                        });
                    }
                    _ => {}
                }
                cx.notify();
            });
        });
    }
}

/// The body the pane frame draws for Details, whichever subject it holds.
pub(in crate::gui) fn draw_details(shell: &Shell, _: &mut Window, cx: &mut Context<Shell>) -> AnyElement {
    shell.people_state.attach(cx);
    let scene = shell.scene();
    let width = shell.layout_state.right_width;
    let alone = shell.layout_state.right_alone.get();
    let info = shell.details_entity(cx);
    let spaces = &shell.spaces;
    info.update(cx, |info, cx| {
        info.set_width(width);
        info.alone = alone;
        if info.spaces != *spaces {
            info.spaces = spaces.clone();
        }
        info.see(scene, cx);
    });
    info.into_any_element()
}

impl Shell {
    pub(in crate::gui) fn details_entity(&self, cx: &mut Context<Self>) -> Entity<InfoPane> {
        self.info_entity(cx)
    }

    fn open_details(&mut self, title: &'static str, cx: &mut Context<Self>) {
        let same = self.layout_state.right.as_ref().is_some_and(|pane| pane.kind == RightKind::Info && pane.title.as_ref() == title);
        if !same {
            self.open_right(RightPane { kind: RightKind::Info, title: title.into(), count: None, body: draw_details }, cx);
        }
        cx.notify();
    }

    /// A person in the pane ("Profile"). `space`: the Space it was opened from (its tree or
    /// member list), for their nickname, roles and join date there; `None` from a DM.
    pub(in crate::gui) fn details_person(&mut self, person: Key, space: Option<Key>, cx: &mut Context<Self>) {
        self.details_person_with(person, space, None, cx);
    }

    /// The same, with an answer already in hand (the card's "View profile"): no second request.
    pub(in crate::gui) fn details_person_with(&mut self, person: Key, space: Option<Key>, given: Option<Profile>, cx: &mut Context<Self>) {
        self.people_state.attach(cx);
        let space = space.map(|key| {
            let name = self.spaces.iter().find(|known| known.key == key).map(|known| known.name.clone()).unwrap_or_default();
            (key, name)
        });
        let direct = self.direct_with(&person);
        let info = self.info_entity(cx);
        info.update(cx, |info, cx| info.show_person(person, space, given, direct, cx));
        self.open_details("Profile", cx);
    }

    /// A conversation's details: a group DM, a channel, a Telegram group or channel. A direct
    /// conversation shows the other person instead.
    pub(in crate::gui) fn details_conversation(&mut self, conversation: Key, cx: &mut Context<Self>) {
        self.people_state.attach(cx);
        let row = self.held_rows().find(|row| row.key == conversation).cloned();
        if let Some(peer) = row.as_ref().filter(|row| row.kind == protocol::ConversationKind::Direct).and_then(super::peer_of) {
            return self.details_person(peer, None, cx);
        }
        let passed = self.age_gate_passed(&conversation);
        let info = self.info_entity(cx);
        info.update(cx, |info, cx| {
            info.age_gate_passed = passed;
            info.show_conversation(conversation, row, cx);
        });
        self.open_details("Details", cx);
    }

    pub(in crate::gui) fn info_age_gate_passed(&mut self, key: &Key, cx: &mut Context<Self>) {
        let info = self.info_entity(cx);
        info.update(cx, |info, cx| info.unlock_age_gate(key, cx));
    }

    /// A Space's own details, opened from its name above its tree.
    /// The hook for the Space's name above its tree (`sidebar.rs`, `layout.rs`'s Space menu):
    /// a click there calls this.
    // CONTRACT: the sidebar owns that click; until it calls this, only staging does.
    #[cfg_attr(not(feature = "gui-shot"), allow(dead_code))]
    pub(in crate::gui) fn details_space(&mut self, space: Key, cx: &mut Context<Self>) {
        self.people_state.attach(cx);
        let known = self.spaces.iter().find(|known| known.key == space).cloned();
        let info = self.info_entity(cx);
        info.update(cx, |info, cx| info.show_space(space, known, cx));
        self.open_details("Details", cx);
    }

    /// Opens a floating menu or confirm of the People views at `anchor`.
    pub(in crate::gui) fn open_float(&mut self, float: Float, anchor: gpui::Point<gpui::Pixels>, cx: &mut Context<Self>) {
        if let Float::Menu(person) | Float::Person { person, .. } = &float {
            self.ask_person_apps(person, cx);
        }
        self.people_state.attach(cx);
        let floating = self.floating_entity(cx);
        floating.update(cx, |floating, cx| floating.open(float, anchor, cx));
        cx.notify();
    }

    /// Leaves a group, after its one confirm. The row goes when the network agrees.
    pub(in crate::gui) fn leave(&mut self, conversation: &Conversation, silent: bool, cx: &mut Context<Self>) {
        self.conversation_act(
            Request::Leave { conversation: conversation.key.clone(), silent },
            format!("Can't leave {}", conversation.title),
            cx,
        );
    }

    /// Where the network's own app opens a row, and whether the user can leave it: what a row's
    /// sheet offers on a phone.
    pub(in crate::gui) fn row_reach(&self, row: &Conversation) -> (Option<String>, bool) {
        (facts::conversation_link(row, None), facts::can_leave(row))
    }

    /// "Copy huddle link", from a row's menu: where Slack's own app opens the conversation's
    /// huddle, on the clipboard. Said as "Copy link" is, since nothing on screen changes.
    pub(in crate::gui) fn copy_huddle_link(&mut self, conversation: &Conversation, cx: &mut Context<Self>) {
        let Some(link) = facts::huddle_link(conversation) else {
            return;
        };
        cx.write_to_clipboard(ClipboardItem::new_string(link));
        self.toast(Some(("icons/check.svg", theme::text_soft())), "Huddle link copied".to_owned(), cx);
    }

    /// Asks once, then leaves: the same confirm Details' "…" asks, from a row's sheet.
    pub(in crate::gui) fn confirm_leave(&mut self, conversation: Conversation, cx: &mut Context<Self>) {
        self.open_float(Float::Leave { conversation, silent: false }, gpui::Point::default(), cx);
    }

    /// Archives or unarchives from a row's menu. Where archiving reaches every member, it asks first.
    pub(in crate::gui) fn archive_row(&mut self, conversation: Conversation, archived: bool, cx: &mut Context<Self>) {
        if archived && facts::archives_for_everyone(&conversation) {
            self.open_float(Float::Archive(conversation), gpui::Point::default(), cx);
        } else {
            self.file_conversation(conversation.key, None, Some(archived), None, None, cx);
        }
    }

    /// A row's notifications, from its menu: everything, or nothing. The row changes when the
    /// network says so (or immediately in local settings for Tiny).
    pub(in crate::gui) fn set_row_mute(&mut self, conversation: Key, mute: bool, cx: &mut Context<Self>) {
        self.set_row_mute_until(conversation, mute, None, cx);
    }

    /// Mute or unmute a conversation, optionally until `until` (Unix seconds; `None` is endless).
    pub(in crate::gui) fn set_row_mute_until(&mut self, conversation: Key, mute: bool, until: Option<i64>, cx: &mut Context<Self>) {
        self.set_row_notify(conversation, if mute { Notify::Nothing } else { Notify::All }, until, cx);
    }

    pub(in crate::gui) fn set_row_notify(&mut self, conversation: Key, notify: Notify, until: Option<i64>, cx: &mut Context<Self>) {
        if conversation.network == Network::Tiny {
            profile::details::set_local_notify(&conversation, notify, cx);
            cx.notify();
            return;
        }
        self.conversation_act(Request::SetMute { conversation, notify, until }, "Can't change notifications".to_owned(), cx);
    }

    /// Sets a Space's (or category's) notifications or timed mute from a menu.
    pub(in crate::gui) fn set_space_notify(
        &mut self,
        space: Key,
        notify: Notify,
        until: Option<i64>,
        category: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.conversation_act(
            Request::SetSpaceNotify { space, notify, until, category },
            "Can't change notifications".to_owned(),
            cx,
        );
    }

    /// Closes a DM as the network's own ×: it leaves the list until a new message.
    pub(in crate::gui) fn close_direct(&mut self, conversation: Key, cx: &mut Context<Self>) {
        self.conversation_act(Request::CloseDirect { conversation }, "Can't close this conversation".to_owned(), cx);
    }

    /// Deletes one Discord forum post or thread.
    pub(in crate::gui) fn delete_thread(&mut self, conversation: Key, cx: &mut Context<Self>) {
        self.conversation_act(Request::DeleteThread { conversation }, "Can't delete post".to_owned(), cx);
    }

    /// Asks once before permanently clearing a chat's history or deleting the chat on the network.
    pub(in crate::gui) fn confirm_clear_history(&mut self, conversation: Conversation, delete_chat: bool, cx: &mut Context<Self>) {
        self.open_float(Float::ClearHistory { conversation, delete_chat, revoke: false }, gpui::Point::default(), cx);
    }

    pub(in crate::gui) fn clear_history(&mut self, conversation: &Conversation, delete_chat: bool, revoke: bool, cx: &mut Context<Self>) {
        let failed = if delete_chat {
            format!("Can't delete {}", conversation.title)
        } else {
            format!("Can't clear {}", conversation.title)
        };
        self.conversation_act(
            Request::ClearHistory { conversation: conversation.key.clone(), delete_chat, revoke },
            failed,
            cx,
        );
    }

    fn conversation_act(&mut self, request: Request, failed: String, cx: &mut Context<Self>) {
        if only_draws() {
            return;
        }
        let this = cx.weak_entity();
        super::ask_later(cx, request, move |answer, cx| {
            let refused = match answer {
                Ok(Response::Error { detail, .. }) => Some(detail),
                Ok(_) => None,
                Err(err) => Some(crate::client::trouble_words("people", &err)),
            };
            if let Some(why) = refused {
                let _ = this.update(cx, |shell, cx| shell.toast(Some(("icons/circle-alert.svg", theme::danger())), format!("{failed}: {why}"), cx));
            }
        });
    }

    /// The DM with a person, among the rows held, with how it calls and whether it is muted.
    pub(in crate::gui) fn direct_with(&self, person: &Key) -> Option<Conversation> {
        existing_direct(self.held_rows(), person).cloned()
    }
}

/// Which confirm a destructive item asks, and of whom.
pub(in crate::gui) fn act_of(action: RelateAction) -> Act {
    match action {
        RelateAction::Block => Act::Block,
        _ => Act::RemoveFriend,
    }
}

#[cfg(feature = "gui-shot")]
impl InfoPane {
    pub fn stage_tab(&mut self, tab: shared::Tab, cx: &mut Context<Self>) {
        let entity = cx.entity();
        self.shared.pick(tab, &entity, cx, |pane: &mut InfoPane| &mut pane.shared);
    }

    pub fn stage_search(&mut self, cx: &mut Context<Self>) {
        let entity = cx.entity();
        self.shared.search(&entity, cx, |pane: &mut InfoPane| &mut pane.shared);
    }

    pub fn stage_phones(&mut self, cx: &mut Context<Self>) {
        self.phones_shown = true;
        cx.notify();
    }

    /// The "…" menu of what is on show, or its destructive item's confirm.
    pub fn stage_float(&self, confirm: bool) -> Option<Float> {
        match self.subject.as_ref()? {
            Subject::Person { key, .. } => {
                let person = self.hub.person(key)?;
                let seen = self.seen(&person);
                if confirm {
                    let can_block = self.scene.blocks_accounts.contains(&person.key.account());
                    let (_, block) = facts::offers_with(&person, can_block);
                    return block.then(|| Float::Confirm(key.clone(), RelateAction::Block));
                }
                Some(Float::Person { person: key.clone(), seen, alt: false })
            }
            Subject::Conversation(_) => {
                let row = self.row.clone()?;
                if confirm {
                    return facts::can_leave(&row).then_some(Float::Leave { conversation: row, silent: false });
                }
                let link = facts::conversation_link(&row, self.info.got());
                Some(Float::Conversation { conversation: row, link, alt: false })
            }
            Subject::Space(_) => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> Key {
        Key {
            network: Network::Slack,
            account: "T".into(),
            id: "C".into(),
        }
    }

    #[test]
    fn a_notification_change_keeps_the_choice_only_when_it_was_saved() {
        let previous = Some((key(), Notify::All));
        assert_eq!(
            kept_notify(previous.clone(), &key(), Notify::Nothing, true),
            Some((key(), Notify::Nothing))
        );
        assert_eq!(
            kept_notify(previous.clone(), &key(), Notify::Nothing, false),
            previous
        );
        assert_eq!(kept_notify(None, &key(), Notify::Mentions, false), None);
    }
}
