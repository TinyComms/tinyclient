//! The Telegram, Signal, Messages, Tiny server, Mattermost and Fluxer sign-in sheet (`docs/design/08-first-run-settings.md`, section 2).
//! tinyclient draws each step and opens web sign-in where needed. Telegram: a code to
//! scan, or a phone number, the code Telegram sends and, for accounts that have one, the two-step
//! password. Signal: only the code to scan from the phone, which links this computer as one more
//! device; a number typed here would take the account from the phone, so none is asked.
//! Messages pairs either by scanning a QR code from Google Messages on an Android phone (with no
//! Google account in a browser) or through Google account sign-in in a browser and an emoji
//! confirmation on the phone. A Tiny
//! server takes the code someone on it gave, or the address of one you already belong to; the
//! rest happens in the system browser, at the server's sign-in provider, while the sheet waits.
//! Fluxer takes the instance's address, then waits on the browser too, and shows the code the
//! page there has to show.
//!
//! chatd owns the sign-in. The sheet asks it to begin, draws the step it is told
//! (`protocol::SignInStep`) and answers it; while the sheet is open its own loop asks `Wait` and
//! picks out `Change::SignIn`, because a step also moves by itself: the code is replaced when it
//! expires, and scanning it ends the sign-in from the phone. Every socket call is off the main
//! thread.
//!
//! The shell knows two things about this file: `open`, which `Shell::sign_in` tries first, and
//! `layer`, which the root draws over everything. The state is an entity in a GPUI global.
//!
//! What is typed (a code, a password) is held only by its field, is cleared from it the moment
//! it is sent, and is never logged.

mod page;
pub(in crate::gui) mod qr;
#[cfg(feature = "gui-shot")]
mod shot;
pub(super) mod welcome;

use super::components::{button, button_disabled, fade_in, field, glyph, modal_close_button, network_icon, scrim, ButtonKind};
use super::input::{InputEvent, InputKey, TextInput};
use super::phone;
use super::phone::tokens::PhoneType;
use super::state::Shell;
use super::theme::{self, Type};
use super::time::clock;
use crate::client::ask_async;
use gpui::{
    canvas, deferred, div, fill, point, prelude::*, px, rgb, size, App, Bounds, Context, Deferred, Div, Entity,
    FocusHandle, Focusable, Global, MouseButton, Rgba, SharedString, Stateful, Task, WeakEntity, Window,
};
use protocol::{AccountKey, Change, CodeVia, ErrorCode, Network, Request, Response, SignInInput, SignInProblem, SignInStep, TransferStage};
use std::io;
use std::rc::Rc;
use std::sync::{Arc, atomic::{AtomicBool, Ordering}};
use std::time::Duration;

/// The QR tile only: a phone reads dark on white, whatever the theme around it.
const QR_PAPER: u32 = 0xffffff;
const QR_INK: u32 = 0x0c0d11;
/// The tile, the quiet zone inside it, and so the room the code is drawn in.
const TILE: f32 = 232.;
const TILE_PAD: f32 = 16.;
const TILE_RADIUS: f32 = 14.;
const CODE_ROOM: f32 = TILE - 2. * TILE_PAD;
/// A text field of the sheet.
const FIELD: f32 = 40.;
/// One box of the code.
const BOX: (f32, f32) = (48., 56.);
/// How long to wait before asking chatd again when it did not answer.
const RETRY: Duration = Duration::from_secs(2);
/// Above everything else in the window, including menus, modals, and the transfer sheet.
const PRIORITY: usize = super::components::place::Layer::SignIn as usize;

/// Valid Signal device-linking URI that the primary Signal app can open directly on the same
/// phone or tablet (`sgnl://linkdevice?uuid=...&pub_key=...`).
pub(super) fn is_signal_link_uri(link: &str) -> bool {
    let Some(query) = link.strip_prefix("sgnl://linkdevice?") else {
        return false;
    };
    if query.is_empty() || query.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return false;
    }
    let mut has_uuid = false;
    let mut has_pub_key = false;
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if k == "uuid" && !v.is_empty() {
                has_uuid = true;
            } else if k == "pub_key" && !v.is_empty() {
                has_pub_key = true;
            }
        }
    }
    has_uuid && has_pub_key
}

/// Clear disclosure shown when linking Signal on a phone or tablet: companion devices receive
/// messages over a websocket only while the app is open, with no background push notifications.
pub(super) const SIGNAL_MOBILE_DELIVERY_NOTE: &str =
    "Linked Signal devices do not receive background push notifications on phones or tablets. New Signal messages arrive while tinyclient is open.";

/// The invite, when present, is authoritative even if another server was typed first.
fn invite_notice(input: &str, server: &str) -> String {
    if let Some((origin, _)) = protocol::parse_invite_link(input) {
        let transport = if origin.starts_with("http://") {
            " This server uses an unencrypted HTTP connection."
        } else {
            ""
        };
        format!("Join {origin}?{transport} Continue only if you trust this server. If you already signed in to it, signing in again will replace that account on this device.")
    } else if server.is_empty() {
        "Paste the invite link or code you were given.".to_owned()
    } else {
        format!("{} — signing in again will replace any existing account for this server on this device.", protocol::join_host(server))
    }
}

/// A warning for an address that is plain `http` and not on this computer: what is sent to it,
/// the sign-in included, can be read on the way. Nothing for https, and nothing for this computer.
/// Whether the address is on the person's own network changes the words, and chatd refuses the
/// ones that are not until they have agreed (`SignInProblem::Other`, from chatd).
fn plain_http_note(address: &str) -> Option<&'static str> {
    protocol::plain_http_words(protocol::reach(address))
}

fn note_line(words: &'static str) -> Div {
    div().type_small().text_color(theme::warning()).mt(px(8.)).child(words)
}

/// What the sheet shows.
#[derive(Clone, PartialEq, Eq)]
enum Face {
    Step(SignInStep),
    /// This build cannot sign in to the network at all. chatd's words; only "Close".
    Unsupported(String),
    /// Phone only: Discord, Slack or Teams, which sign in on the network's own page. The page
    /// says what happens, then hands over to the shell's sign-in; `started` once it has.
    Web { started: bool },
}

/// The sheet's state: an entity of its own, so the shell holds nothing for it.
pub struct Sheet {
    network: Network,
    /// `None`: closed, and nothing is drawn.
    face: Option<Face>,
    /// An answer is on its way to chatd: the primary button is off and nothing else is sent.
    busy: bool,
    /// A problem found here, before or instead of chatd's: a number too short to send, or
    /// chatd not answering.
    local: Option<SignInProblem>,
    /// Counts opens and restarts, so an answer to an earlier one is dropped.
    epoch: u64,
    /// Changes from the listener supersede a submission still awaiting its reply.
    revision: u64,
    /// The code on show and the link it was made from: encoded once, redrawn only on rotation.
    code: Option<(String, Rc<qr::Qr>)>,
    /// Hears `Change::SignIn` while the sheet is open. Dropping it stops the loop.
    listener: Option<Task<()>>,
    /// Begin waits for preceding cancellation requests, including after immediate reopen.
    pending_cancel: Option<Arc<AtomicBool>>,
    /// Fires once, when Telegram allows another code, to swap the link in.
    resend_timer: Option<Task<()>>,
    country: Entity<TextInput>,
    number: Entity<TextInput>,
    /// The one field behind the code's boxes.
    digits: Entity<TextInput>,
    /// The field behind the password's bullets.
    password: Entity<TextInput>,
    /// A Tiny server's address.
    url: Entity<TextInput>,
    /// An invite code for that server.
    invite: Entity<TextInput>,
    /// A Mattermost user name or email, its masked password, and the authenticator code. The
    /// password and the code are cleared with the other typed secrets.
    login: Entity<TextInput>,
    mm_password: Entity<TextInput>,
    mm_code: Entity<TextInput>,
    /// None while local saved servers are being read; Err if they could not be checked.
    local_servers: Option<Result<Vec<(AccountKey, String)>, ()>>,
    open_existing: Option<AccountKey>,
    /// Has the keys when no field does, so Escape still closes the sheet.
    focus: FocusHandle,
    /// The step changed: put the keys where typing goes, on the next frame.
    refocus: bool,
    /// What had the keys before the sheet opened; it gets them back when it closes.
    before: Option<FocusHandle>,
    /// `TINYCLIENT_SIGNIN` has been looked at.
    launched: bool,
    /// A made-up step for a screenshot: chatd is never asked.
    canned: bool,
    /// The shell that opened the sheet: a web sign-in on a phone is the shell's to run.
    shell: Option<WeakEntity<Shell>>,
    /// The next `open` of this network is the shell going on to its own sign-in: let it through.
    pass: Option<Network>,
    /// When re-authenticating an existing Tiny server account, its account key and known host/origin.
    reauth: Option<(AccountKey, Option<String>)>,
    /// A sign-in link's server, not yet on this device: put on the address step for the user to confirm.
    signin_server: Option<String>,
    /// The browser step's code that was last copied, so its button can say so.
    copied: Option<String>,
}

struct Holder(Entity<Sheet>);

impl Global for Holder {}

fn holder(cx: &mut App) -> Entity<Sheet> {
    if let Some(holder) = cx.try_global::<Holder>() {
        return holder.0.clone();
    }
    let sheet = cx.new(Sheet::new);
    cx.set_global(Holder(sheet.clone()));
    sheet
}

/// Opens the sheet for a network that signs in here. `false` for one that signs in through its
/// own web page, so the caller goes on to the helper window.
pub fn open(network: Network, cx: &mut Context<Shell>) -> bool {
    open_target(network, None, cx)
}

/// Opens the sheet to re-authenticate an existing account (e.g. an expired Tiny server), skipping
/// the invite/host prompt and launching the browser straight to that server's sign-in URL.
pub fn open_account(account: AccountKey, server: Option<String>, cx: &mut Context<Shell>) -> bool {
    let network = account.network;
    open_target(network, Some((account, server)), cx)
}

fn open_target(network: Network, reauth: Option<(AccountKey, Option<String>)>, cx: &mut Context<Shell>) -> bool {
    let sheet = holder(cx);
    // The phone's own page for a web sign-in handed over: the shell goes on.
    if sheet.update(cx, |sheet, _| sheet.pass.take_if(|pass| *pass == network).is_some()) {
        return false;
    }
    // On a phone there is no helper window to come back from: Discord, Slack and Teams get a page
    // of their own that says what happens next, then hand over (`Face::Web`).
    let native = matches!(network, Network::Telegram | Network::Signal | Network::Messages | Network::Tiny | Network::Mattermost | Network::Fluxer);
    if !native && !phone::active() {
        return false;
    }
    let shell = cx.entity().downgrade();
    sheet.update(cx, |sheet, cx| {
        sheet.shell = Some(shell);
        sheet.open_with(network, reauth, cx);
    });
    cx.notify();
    true
}

/// Prepare an invite for explicit confirmation, without contacting its server.
pub fn open_invite(link: &str, cx: &mut App) -> bool {
    let Some((origin, token)) = protocol::parse_invite_link(link) else { return false; };
    let Some(code) = protocol::pack_join(&origin, &token) else { return false; };
    holder(cx).update(cx, |sheet, cx| {
        if sheet.face.is_some() { return false; }
        sheet.open(Network::Tiny, cx);
        sheet.invite.update(cx, |input, cx| input.set_text(&code, cx));
        true
    })
}

/// Offer a sign-in link's server on the address step, filled in, for the user to confirm.
/// Nothing is sent to that server until they choose to continue.
pub fn open_signin(origin: &str, cx: &mut App) -> bool {
    holder(cx).update(cx, |sheet, cx| {
        if sheet.face.is_some() { return false; }
        sheet.open(Network::Tiny, cx);
        // An https address is shown as its host; an http one keeps its scheme, so it stays http.
        let typed = if origin.starts_with("https://") { shown_host(origin) } else { origin.to_owned() };
        sheet.url.update(cx, |input, cx| input.set_text(&typed, cx));
        sheet.signin_server = Some(typed);
        true
    })
}

/// The sheet, when it is open: drawn after everything else in the window, so it covers the
/// first-run screen and the full shell alike.
pub fn layer(window: &mut Window, cx: &mut App) -> Option<Deferred> {
    let sheet = holder(cx);
    let (open, restore) = sheet.update(cx, |sheet, cx| {
        if !std::mem::replace(&mut sheet.launched, true) {
            sheet.launch(cx);
        }
        let open = sheet.face.is_some();
        (open, if open { None } else { sheet.before.take() })
    });
    if let Some(before) = restore {
        window.defer(cx, move |window, cx| window.focus(&before, cx));
    }
    open.then(|| deferred(sheet).priority(PRIORITY))
}

pub(super) fn take_open_existing(cx: &mut App) -> Option<AccountKey> {
    holder(cx).update(cx, |sheet, _| sheet.open_existing.take())
}

fn matching_server(input: &str, servers: &[(AccountKey, String)]) -> Option<AccountKey> {
    let (origin, _) = protocol::parse_invite_link(input)?;
    servers.iter().find_map(|(account, saved)| {
        let normalized = protocol::invite_url(saved, "x")
            .and_then(|link| protocol::parse_invite_link(&link))
            .map(|(origin, _)| origin);
        (normalized.as_deref() == Some(origin.as_str())).then(|| account.clone())
    })
}

fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |since| since.as_secs() as i64)
}

/// The words for a problem, naming the network that is signing in.
fn problem_words(network: Network, problem: &SignInProblem) -> String {
    let name = network.label();
    let tiny = network == Network::Tiny;
    let mattermost = network == Network::Mattermost;
    let fluxer = network == Network::Fluxer;
    match problem {
        SignInProblem::Unreachable if tiny || mattermost || fluxer => "Couldn't reach that server. Check the address and your connection.".to_owned(),
        SignInProblem::Unreachable => format!("Couldn't reach {name}. Check your connection."),
        SignInProblem::PhoneInvalid => "That doesn't look like a phone number.".to_owned(),
        SignInProblem::PhoneUnknown => format!("No {name} account uses this number. Create one in the {name} app first."),
        SignInProblem::PhoneBanned => format!("{name} has blocked this number."),
        SignInProblem::CodeInvalid if mattermost => "That code isn't right. Use the current one from your authenticator app.".to_owned(),
        SignInProblem::CodeInvalid => "That code isn't right. Check it and type it again.".to_owned(),
        SignInProblem::CodeExpired => "That code has expired.".to_owned(),
        SignInProblem::PasswordInvalid if mattermost => "That user name or password isn't right.".to_owned(),
        SignInProblem::PasswordInvalid => "That password isn't right.".to_owned(),
        SignInProblem::UrlInvalid if mattermost => "Type your server's address, like chat.example.com.".to_owned(),
        SignInProblem::UrlInvalid if fluxer => "Type your instance's address, like fluxer.com.".to_owned(),
        SignInProblem::UrlInvalid => "Type a host, like tiny.example.com.".to_owned(),
        SignInProblem::NotMember => "You're not a member of this server yet. Ask for an invite.".to_owned(),
        SignInProblem::TooMany { .. } if tiny => "Too many tries. Wait a minute, then try again.".to_owned(),
        SignInProblem::TooMany { until } => format!("Too many tries. {name} allows another at {}.", clock(*until)),
        SignInProblem::Other { reason } => reason.clone(),
    }
}

/// The sentence under "Enter the code": how the code was sent, and for which number.
fn sent_words(via: CodeVia, length: u8, phone: &str) -> String {
    let phone = phone.trim();
    let code = format!("a {length}-digit code");
    match (via, phone.is_empty()) {
        (CodeVia::App, true) => format!("Telegram sent {code} to the Telegram app on your other devices."),
        (CodeVia::App, false) => format!("Telegram sent {code} to the Telegram app on your other devices, for {phone}."),
        (CodeVia::Sms, true) => format!("Telegram sent {code} by SMS."),
        (CodeVia::Sms, false) => format!("Telegram sent {code} by SMS to {phone}."),
        (CodeVia::Call, true) => format!("Telegram is calling you to read out {code}."),
        (CodeVia::Call, false) => format!("Telegram is calling {phone} to read out {code}."),
        (CodeVia::Email, true) => format!("Telegram sent {code} to the email address on your account."),
        (CodeVia::Email, false) => format!("Telegram sent {code} to the email address on your account, for {phone}."),
        (CodeVia::Other, true) => format!("Telegram sent {code}."),
        (CodeVia::Other, false) => format!("Telegram sent {code} for {phone}."),
    }
}

/// What the link that sends the code again says, when Telegram offers another way.
fn resend_words(next: Option<CodeVia>) -> Option<&'static str> {
    match next? {
        CodeVia::Sms => Some("Send the code by SMS"),
        _ => Some("Send a new code"),
    }
}

/// The number as chatd wants it: `+` and digits only. `None` when there are fewer than seven,
/// which no country's numbers are.
fn looks_like_email(email: &str) -> bool {
    let Some((name, host)) = email.split_once('@') else {
        return false;
    };
    !name.is_empty() && host.contains('.') && !email.contains(char::is_whitespace)
}

/// The first word is the given name. The rest, if any, is the family name.
fn split_name(typed: &str) -> (String, String) {
    let typed = typed.trim();
    match typed.split_once(char::is_whitespace) {
        Some((first, rest)) => (first.trim().to_owned(), rest.trim().to_owned()),
        None => (typed.to_owned(), String::new()),
    }
}

fn phone_number(country: &str, number: &str) -> Option<String> {
    let digits: String = country.chars().chain(number.chars()).filter(char::is_ascii_digit).collect();
    (digits.len() >= 7).then(|| format!("+{digits}"))
}

/// The number as the user reads it: the country code, then the rest as they spaced it.
fn phone_shown(country: &str, number: &str) -> String {
    let code: String = country.chars().filter(char::is_ascii_digit).collect();
    let rest = number.trim().trim_start_matches('+');
    if code.is_empty() { format!("+{rest}") } else { format!("+{code} {rest}") }
}

/// What the boxes keep of what was typed or pasted: the digits, as many as there are boxes.
fn code_digits(typed: &str, length: usize) -> String {
    typed.chars().filter(char::is_ascii_digit).take(length).collect()
}

/// How the code is drawn in `room` points: whole points per module, and the margin that
/// centers it. A module size with a fraction would blur every edge.
fn module_size(modules: usize, room: f32) -> (f32, f32) {
    let module = (room / modules.max(1) as f32).floor().max(1.);
    (module, ((room - module * modules as f32) / 2.).floor().max(0.))
}

fn step_problem(step: &SignInStep) -> Option<&SignInProblem> {
    match step {
        SignInStep::Qr { problem, .. }
        | SignInStep::Phone { problem }
        | SignInStep::Code { problem, .. }
        | SignInStep::EmailSetup { problem, .. }
        | SignInStep::EmailVerify { problem, .. }
        | SignInStep::Password { problem, .. }
        | SignInStep::PasswordRecovery { problem, .. }
        | SignInStep::Passkey { problem, .. }
        | SignInStep::SignUp { problem, .. }
        | SignInStep::Server { problem }
        | SignInStep::Login { problem, .. } | SignInStep::Mfa { problem, .. }
        | SignInStep::Invite { problem, .. }
        | SignInStep::Browser { problem, .. } => problem.as_ref(),
        SignInStep::Emoji { .. } | SignInStep::Transfer { .. } | SignInStep::Done { .. } | SignInStep::Failed { .. } => None,
    }
}

fn waiting() -> SignInStep {
    SignInStep::Qr { link: String::new(), expires: 0, problem: None }
}

/// Instructions shown under the QR tile for each network that supports QR sign-in.
fn qr_steps(network: Network) -> [&'static str; 3] {
    match network {
        Network::Signal => ["Open Signal on your phone.", "Go to Settings > Linked devices > Link new device.", "Point the phone at this code."],
        Network::Messages => ["Open Messages on your Android phone.", "Go to Settings > Device pairing > QR code scanner.", "Point your phone at this code."],
        Network::Tiny => ["Paste the code you were given.", "Continue in your browser.", "Come back here when it's done."],
        Network::Telegram | Network::Discord | Network::Slack | Network::Teams | Network::Mattermost | Network::Fluxer => ["Open Telegram on your phone.", "Go to Settings > Devices > Link Desktop Device.", "Point the phone at this code."],
    }
}

/// Whether Google Messages should skip the desktop browser choice and start directly on QR.
fn messages_starts_on_qr(phone_mode: bool) -> bool {
    phone_mode
}

/// Shown under the Messages QR instructions on a phone or tablet where background long-polls pause.
fn messages_phone_note() -> &'static str {
    "Texts arrive only while tinyclient is open. Your Android phone has to stay online."
}

/// What the sheet draws before chatd has answered. Tiny starts on the code unless re-signing in
/// to an existing server, in which case it waits directly on the browser step.
fn waiting_for_target(network: Network, phone_mode: bool, reauth_server: Option<&str>) -> SignInStep {
    if network == Network::Tiny {
        if let Some(server) = reauth_server {
            return SignInStep::Browser {
                server: server.to_owned(),
                provider: String::new(),
                waiting: false,
                problem: None,
                code: String::new(),
            };
        }
    }
    waiting_for_mode(network, phone_mode)
}

/// Validates a server host typed on the Server step before sending it to chatd.
/// Empty or whitespace-only input produces an inline validation problem instead of failing silently.
fn validate_server_url(raw: &str) -> Option<SignInProblem> {
    if raw.trim().is_empty() {
        Some(SignInProblem::UrlInvalid)
    } else {
        None
    }
}

fn waiting_for_mode(network: Network, phone_mode: bool) -> SignInStep {
    if network == Network::Tiny {
        SignInStep::Invite { server: String::new(), problem: None }
    } else if matches!(network, Network::Mattermost | Network::Fluxer) {
        SignInStep::Server { problem: None }
    } else if network == Network::Messages {
        if messages_starts_on_qr(phone_mode) {
            waiting()
        } else {
            SignInStep::Browser { server: "https://messages.google.com".into(), provider: "Google".into(), waiting: false, problem: None, code: String::new() }
        }
    } else {
        waiting()
    }
}

/// `TINYCLIENT_SIGNIN` names a sheet. Tiny's label is "Tiny server"; `tiny` opens it too.
fn asked_network(word: &str) -> Option<Network> {
    [Network::Telegram, Network::Signal, Network::Messages, Network::Tiny, Network::Mattermost, Network::Fluxer]
        .into_iter()
        .find(|network| network.label().eq_ignore_ascii_case(word) || (*network == Network::Tiny && word.eq_ignore_ascii_case("tiny")))
}

fn failed(reason: &str) -> Face {
    Face::Step(SignInStep::Failed { reason: reason.to_owned() })
}

/// The address the Fluxer sheet starts with. Anyone can run an instance, so it stays editable.
const FLUXER_ADDRESS: &str = "https://fluxer.com";

const NO_CHATD: &str = "tinyclient's background service isn't answering. Try again in a moment.";

impl Sheet {
    fn new(cx: &mut Context<Sheet>) -> Sheet {
        let country = cx.new(|cx| TextInput::new("+1", cx));
        let number = cx.new(|cx| TextInput::new("Phone number", cx));
        let digits = cx.new(|cx| TextInput::new("", cx));
        let password = cx.new(|cx| TextInput::new("", cx));
        let url = cx.new(|cx| TextInput::new("e.g. chat.example.com", cx));
        let invite = cx.new(|cx| TextInput::new("Paste your invite link or code", cx));
        let login = cx.new(|cx| TextInput::new("Username or email", cx));
        let mm_password = cx.new(|cx| TextInput::secret("Password", cx));
        let mm_code = cx.new(|cx| TextInput::new("6-digit code", cx));
        for input in [&country, &number] {
            cx.subscribe(input, |this, _, event: &InputEvent, cx| match event {
                InputEvent::Submit => this.send_phone(cx),
                InputEvent::Changed => {
                    this.dismiss();
                    cx.notify();
                }
            })
            .detach();
        }
        cx.subscribe(&digits, |this, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Changed) {
                this.code_typed(cx);
            }
        })
        .detach();
        cx.subscribe(&password, |this, _, event: &InputEvent, cx| match event {
            InputEvent::Submit => this.send_password(cx),
            InputEvent::Changed => {
                this.dismiss();
                cx.notify();
            }
        })
        .detach();
        cx.subscribe(&url, |this, _, event: &InputEvent, cx| match event {
            InputEvent::Submit => this.send_free_text(cx),
            InputEvent::Changed => {
                this.dismiss();
                cx.notify();
            }
        })
        .detach();
        cx.subscribe(&invite, |this, _, event: &InputEvent, cx| match event {
            InputEvent::Submit => this.send_invite(cx),
            InputEvent::Changed => {
                this.dismiss();
                cx.notify();
            }
        })
        .detach();
        // Return in either field signs in; in the code field it sends the code.
        for field in [&login, &mm_password] {
            cx.subscribe(field, |this, _, event: &InputEvent, cx| match event {
                InputEvent::Submit => this.send_login(cx),
                InputEvent::Changed => {
                    this.dismiss();
                    cx.notify();
                }
            })
            .detach();
        }
        cx.subscribe(&mm_code, |this, _, event: &InputEvent, cx| match event {
            InputEvent::Submit => this.send_mfa(cx),
            InputEvent::Changed => {
                this.dismiss();
                cx.notify();
            }
        })
        .detach();
        // Escape in a field is the field's key; it hands it on.
        for input in [&country, &number, &digits, &password, &url, &invite, &login, &mm_password, &mm_code] {
            cx.subscribe(input, |this, _, event: &InputKey, cx| {
                if matches!(event, InputKey::Escape) {
                    this.close(true, cx);
                }
            })
            .detach();
        }
        Sheet {
            network: Network::Telegram,
            face: None,
            busy: false,
            local: None,
            epoch: 0,
            revision: 0,
            code: None,
            listener: None,
            pending_cancel: None,
            resend_timer: None,
            country,
            number,
            digits,
            password,
            url,
            invite,
            login,
            mm_password,
            mm_code,
            local_servers: None,
            open_existing: None,
            focus: cx.focus_handle(),
            refocus: false,
            before: None,
            launched: false,
            canned: false,
            shell: None,
            pass: None,
            reauth: None,
            signin_server: None,
            copied: None,
        }
    }

    /// Once, at the first frame: `TINYCLIENT_SIGNIN=telegram` (or `signal`, `messages`, `tiny`) opens
    /// the sheet, which is how it is reached while the first-run row still says "Not available yet".
    /// A screenshot build may ask for a made-up step instead.
    fn launch(&mut self, cx: &mut Context<Sheet>) {
        #[cfg(feature = "gui-shot")]
        if let Some(canned) = shot::canned() {
            self.show_canned(canned, cx);
            return;
        }
        let asked = std::env::var("TINYCLIENT_SIGNIN").ok().as_deref().and_then(asked_network);
        if let Some(network) = asked {
            self.open(network, cx);
        }
    }

    #[cfg(feature = "gui-shot")]
    fn show_canned(&mut self, canned: shot::Canned, cx: &mut Context<Sheet>) {
        self.canned = true;
        self.network = canned.network;
        self.clear_fields(cx);
        match canned.face {
            Face::Step(step) => self.show(step, cx),
            face => self.face = Some(face),
        }
        // After the step, which clears what was typed for the one before it.
        self.number.update(cx, |input, cx| input.set_text(canned.number, cx));
        self.digits.update(cx, |input, cx| input.set_text(canned.digits, cx));
        self.password.update(cx, |input, cx| input.set_text(canned.password, cx));
        self.invite.update(cx, |input, cx| input.set_text(&canned.invite, cx));
        self.local = canned.local;
        self.refocus = true;
        cx.notify();
    }

    fn open(&mut self, network: Network, cx: &mut Context<Sheet>) {
        self.open_with(network, None, cx);
    }

    fn open_with(&mut self, network: Network, reauth: Option<(AccountKey, Option<String>)>, cx: &mut Context<Sheet>) {
        if self.face.is_some() {
            return;
        }
        self.network = network;
        self.reauth = (network == Network::Tiny).then_some(reauth).flatten();
        self.local_servers = None;
        self.clear_fields(cx);
        if !matches!(network, Network::Telegram | Network::Signal | Network::Messages | Network::Tiny | Network::Mattermost | Network::Fluxer) {
            self.face = Some(Face::Web { started: false });
            self.refocus = true;
            cx.notify();
            return;
        }
        if let Some((_, Some(server))) = &self.reauth {
            let shown = shown_host(server);
            if !shown.is_empty() {
                self.url.update(cx, |input, cx| input.set_text(&shown, cx));
            }
        }
        self.fill_address(cx);
        // The tile is up at once, saying a code is on its way (or waiting on the browser for Tiny re-auth).
        let reauth_hint = self.reauth.as_ref().map(|(_, s)| s.as_deref().unwrap_or(""));
        self.face = Some(Face::Step(waiting_for_target(network, phone::active(), reauth_hint)));
        self.refocus = true;
        self.begin(cx);
        if network == Network::Tiny && self.reauth.is_none() {
            let epoch = self.epoch;
            cx.spawn(async move |this, cx| {
                let answer = cx.background_executor().spawn(async { crate::client::ask(&Request::TinyLocalServers) }).await;
                let _ = this.update(cx, |this, cx| {
                    if this.epoch != epoch || this.face.is_none() { return; }
                    this.local_servers = Some(match answer {
                        Ok(Response::TinyLocalServers { servers }) => Ok(servers),
                        _ => Err(()),
                    });
                    cx.notify();
                });
            }).detach();
        }
        cx.notify();
    }

    /// Closes the sheet. `cancel` tells chatd to drop the sign-in; after `Done` there is none.
    fn close(&mut self, cancel: bool, cx: &mut Context<Sheet>) {
        let Some(face) = self.face.take() else {
            return;
        };
        // A web sign-in is the shell's: chatd holds no sheet sign-in to drop.
        let cancel = cancel && !matches!(face, Face::Web { .. });
        self.epoch += 1;
        self.listener = None;
        self.resend_timer = None;
        self.busy = false;
        self.local = None;
        self.code = None;
        self.reauth = None;
        self.signin_server = None;
        self.clear_fields(cx);
        if cancel && !self.canned {
            self.request_cancel(cx);
        }
        cx.notify();
    }

    fn request_cancel(&mut self, cx: &mut Context<Sheet>) {
        let previous = self.pending_cancel.take();
        let complete = Arc::new(AtomicBool::new(false));
        self.pending_cancel = Some(complete.clone());
        let request = Request::SignInCancel { network: self.network };
        cx.spawn(async move |_, cx| {
            let timer = cx.background_executor().clone();
            if let Some(previous) = previous {
                while !previous.load(Ordering::Acquire) { timer.timer(Duration::from_millis(10)).await; }
            }
            drop(ask_async(request).await);
            complete.store(true, Ordering::Release);
        }).detach();
    }

    fn clear_fields(&mut self, cx: &mut Context<Sheet>) {
        self.clear_typed(cx);
        self.number.update(cx, |input, cx| input.set_text("", cx));
        self.country.update(cx, |input, cx| input.set_text("+1", cx));
        self.url.update(cx, |input, cx| input.set_text("", cx));
        self.invite.update(cx, |input, cx| input.set_text("", cx));
        self.login.update(cx, |input, cx| input.set_text("", cx));
    }

    /// Puts Fluxer's own address in an empty address field. What was typed stays.
    fn fill_address(&mut self, cx: &mut Context<Sheet>) {
        if self.network == Network::Fluxer && self.url.read(cx).text().trim().is_empty() {
            self.url.update(cx, |input, cx| input.set_text(FLUXER_ADDRESS, cx));
        }
    }

    /// Drops a typed code and password. They live nowhere else.
    fn clear_typed(&mut self, cx: &mut Context<Sheet>) {
        self.digits.update(cx, |input, cx| input.set_text("", cx));
        self.password.update(cx, |input, cx| input.set_text("", cx));
        self.mm_password.update(cx, |input, cx| input.set_text("", cx));
        self.mm_code.update(cx, |input, cx| input.set_text("", cx));
    }

    /// The red line describes the text that was submitted. Editing that text takes the line away.
    fn dismiss(&mut self) {
        self.local = None;
        let Some(Face::Step(step)) = &mut self.face else {
            return;
        };
        match step {
            SignInStep::Phone { problem }
            | SignInStep::Server { problem }
            | SignInStep::Login { problem, .. } | SignInStep::Mfa { problem, .. }
            | SignInStep::Invite { problem, .. }
            | SignInStep::EmailSetup { problem, .. }
            | SignInStep::SignUp { problem, .. }
            | SignInStep::Password { problem, .. } => *problem = None,
            _ => {}
        }
    }

    // Talking to chatd.

    /// Begins the sign-in, or reads where it stands, then listens for the step moving by itself.
    /// The place to listen from is read before beginning, so no step in between is missed.
    fn begin(&mut self, cx: &mut Context<Sheet>) {
        if self.canned {
            return;
        }
        self.epoch += 1;
        // The initial Tiny face already contains an invite field. Do not let it
        // submit before SignInBegin has created the flow on a slow computer.
        self.busy = true;
        let (epoch, network) = (self.epoch, self.network);
        let (reauth_account, reauth_server) = match &self.reauth {
            Some((account, server)) => (Some(account.clone()), server.clone()),
            None => (None, None),
        };
        let cancelled = self.pending_cancel.clone();
        self.listener = Some(cx.spawn(async move |this, cx| {
            let background = cx.background_executor().clone();
            if let Some(cancelled) = cancelled {
                while !cancelled.load(Ordering::Acquire) { background.timer(Duration::from_millis(10)).await; }
            }
            if !this.update(cx, |this, _| this.epoch == epoch && this.face.is_some()).unwrap_or(false) { return; }
            let seq = || async {
                match ask_async(Request::Status).await {
                    Ok(Response::Status { seq, .. }) => Some(seq),
                    _ => None,
                }
            };
            let begin = || {
                ask_async(Request::SignInBegin {
                    network,
                    account: reauth_account.clone(),
                    server: reauth_server.clone(),
                })
            };
            let mut since = seq().await;
            if !this.update(cx, |this, _| this.epoch == epoch && this.face.is_some()).unwrap_or(false) { return; }
            let begun = begin().await;
            if !this.update(cx, |this, cx| this.begun(epoch, begun, cx)).unwrap_or(false) {
                return;
            }
            loop {
                let Some(from) = since else {
                    background.timer(RETRY).await;
                    since = seq().await;
                    continue;
                };
                let Ok(Response::Changes { seq, reset, changes }) = ask_async(Request::Wait { since: from }).await else {
                    since = None;
                    continue;
                };
                since = Some(seq);
                let steps: Vec<SignInStep> = changes
                    .into_iter()
                    .filter_map(|change| match change {
                        Change::SignIn { network: theirs, step } if theirs == network => Some(step),
                        _ => None,
                    })
                    .collect();
                let heard = this.update(cx, |this, cx| {
                    if this.epoch != epoch || this.face.is_none() {
                        return false;
                    }
                    for step in steps {
                        this.show(step, cx);
                    }
                    this.face.is_some()
                });
                if !heard.unwrap_or(false) {
                    return;
                }
                // chatd lost track of what changed: read the step again.
                if reset {
                    let again = begin().await;
                    if !this.update(cx, |this, cx| this.begun(epoch, again, cx)).unwrap_or(false) {
                        return;
                    }
                }
            }
        }));
    }

    /// chatd's answer to beginning. `false` when there is nothing to listen for.
    fn begun(&mut self, epoch: u64, answer: io::Result<Response>, cx: &mut Context<Sheet>) -> bool {
        if epoch != self.epoch || self.face.is_none() {
            return false;
        }
        self.busy = false;
        cx.notify();
        match answer {
            Ok(Response::SignIn { step, .. }) => {
                if phone::active()
                    && self.network == Network::Messages
                    && matches!(step, SignInStep::Browser { waiting: false, .. })
                {
                    self.answer(SignInInput::UseQr, cx);
                    return self.face.is_some();
                }
                let fresh = matches!(&step, SignInStep::Invite { server, .. } if server.is_empty());
                self.show(step, cx);
                // A sign-in link goes on to the address step, where its server waits to be confirmed.
                if let Some(typed) = self.signin_server.take().filter(|_| fresh) {
                    self.answer(SignInInput::HaveCode { url: String::new() }, cx);
                    self.url.update(cx, |input, cx| input.set_text(&typed, cx));
                }
                self.face.is_some()
            }
            Ok(Response::Error { code: ErrorCode::Unsupported, detail }) => {
                let words = if detail.is_empty() { format!("This build of tinyclient can't sign in to {}.", self.network.label()) } else { detail };
                self.face = Some(Face::Unsupported(words));
                false
            }
            Ok(Response::Error { detail, .. }) if !detail.is_empty() => {
                self.face = Some(failed(&detail));
                false
            }
            Ok(_) => {
                self.face = Some(failed(crate::client::OTHER_ANSWER));
                false
            }
            Err(_) => {
                self.face = Some(failed(NO_CHATD));
                false
            }
        }
    }

    /// Sends what the user did about the step on show and draws the step chatd answers with.
    fn answer(&mut self, input: SignInInput, cx: &mut Context<Sheet>) {
        if self.busy || self.canned {
            return;
        }
        self.busy = true;
        self.local = None;
        let epoch = self.epoch;
        let revision = self.revision;
        let request = Request::SignInAnswer { network: self.network, input };
        cx.spawn(async move |this, cx| {
            // The request holds what was typed. It is moved into the call and dropped there.
            let answer = ask_async(request).await;
            let _ = this.update(cx, |this, cx| this.answered(epoch, revision, answer, cx));
        })
        .detach();
        cx.notify();
    }

    fn answered(&mut self, epoch: u64, revision: u64, answer: io::Result<Response>, cx: &mut Context<Sheet>) {
        if epoch != self.epoch || self.face.is_none() {
            return;
        }
        self.busy = false;
        if revision != self.revision {
            cx.notify();
            return;
        }
        self.refocus = true;
        cx.notify();
        match answer {
            Ok(Response::SignIn { step, .. }) => self.show(step, cx),
            Ok(Response::Error { detail, .. }) if !detail.is_empty() => self.local = Some(SignInProblem::Other { reason: detail }),
            Ok(_) => self.local = Some(SignInProblem::Other { reason: crate::client::OTHER_ANSWER.to_owned() }),
            Err(_) => self.local = Some(SignInProblem::Other { reason: NO_CHATD.to_owned() }),
        }
    }

    /// Draws a step, whoever said it: an answer, or the sign-in moving by itself.
    fn show(&mut self, step: SignInStep, cx: &mut Context<Sheet>) {
        self.revision += 1;
        if matches!(step, SignInStep::Done { .. }) {
            // The shell's own loop hears the new account and draws it.
            self.close(false, cx);
            return;
        }
        let moved = !matches!(&self.face, Some(Face::Step(old)) if std::mem::discriminant(old) == std::mem::discriminant(&step));
        if moved {
            self.local = None;
        }
        // A wrong code starts clean. A password stays, so a long one is not typed again.
        if moved || step_problem(&step).is_some() {
            let keep_password = !moved && matches!(step, SignInStep::Password { .. });
            if keep_password {
                self.digits.update(cx, |input, cx| input.set_text("", cx));
            } else {
                self.clear_typed(cx);
            }
            self.refocus = true;
        }
        match &step {
            SignInStep::Qr { link, .. } if link.is_empty() => self.code = None,
            SignInStep::Qr { link, .. } => {
                if self.code.as_ref().is_none_or(|(old, _)| old != link) {
                    self.code = qr::encode(link.as_bytes()).map(|code| (link.clone(), Rc::new(code)));
                    // Said, not left at "Getting a code" for good.
                    if self.code.is_none() {
                        self.local = Some(SignInProblem::Other { reason: "This code is too long to draw. Try again.".to_owned() });
                    }
                }
            }
            _ => self.code = None,
        }
        self.resend_timer = match &step {
            SignInStep::Code { resend_at, .. } if *resend_at > now() => {
                let wait = Duration::from_secs((*resend_at - now()) as u64);
                Some(cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(wait).await;
                    let _ = this.update(cx, |_, cx| cx.notify());
                }))
            }
            _ => None,
        };
        match &step {
            SignInStep::EmailSetup { .. } => self.url.update(cx, |input, _| input.set_placeholder("name@example.com")),
            SignInStep::SignUp { .. } => self.url.update(cx, |input, _| input.set_placeholder("First and last name")),
            SignInStep::Server { .. } => {
                self.url.update(cx, |input, _| input.set_placeholder("e.g. chat.example.com"));
                self.fill_address(cx);
            }
            SignInStep::Browser { server, .. } if self.network == Network::Tiny && !server.is_empty() => {
                if self.url.read(cx).text().trim().is_empty() {
                    let host = shown_host(server);
                    if !host.is_empty() {
                        self.url.update(cx, |input, cx| input.set_text(&host, cx));
                    }
                }
            }
            _ => {}
        }
        if moved && matches!(step, SignInStep::EmailSetup { .. } | SignInStep::SignUp { .. }) {
            self.url.update(cx, |input, cx| input.set_text("", cx));
        }
        self.face = Some(Face::Step(step));
        cx.notify();
    }

    /// Starts over from nothing: "Try again" where the sign-in cannot go on.
    fn restart(&mut self, cx: &mut Context<Sheet>) {
        if self.canned {
            return;
        }
        self.busy = true;
        self.local = None;
        self.code = None;
        self.clear_typed(cx);
        let reauth_hint = self.reauth.as_ref().map(|(_, s)| s.as_deref().unwrap_or(""));
        self.face = Some(Face::Step(waiting_for_target(self.network, phone::active(), reauth_hint)));
        self.refocus = true;
        // Bumped now, so an answer still on its way to the old sign-in is dropped.
        self.epoch += 1;
        self.listener = None;
        self.request_cancel(cx);
        self.begin(cx);
        cx.notify();
    }

    // What the user does.

    fn send_phone(&mut self, cx: &mut Context<Sheet>) {
        if self.busy {
            return;
        }
        let (country, number) = (self.country.read(cx).text().to_owned(), self.number.read(cx).text().to_owned());
        match phone_number(&country, &number) {
            // Sent as it reads, so the next step can say it back the way it was typed; chatd
            // keeps the digits.
            Some(_) => self.answer(SignInInput::Phone { number: phone_shown(&country, &number) }, cx),
            None => {
                self.local = Some(SignInProblem::PhoneInvalid);
                cx.notify();
            }
        }
    }

    /// The field behind the boxes changed. It keeps digits only; the last one sends the code.
    fn code_typed(&mut self, cx: &mut Context<Sheet>) {
        // A phone code, or a login-email code. A password recovery code is not collected (#542).
        let (length, email) = match &self.face {
            Some(Face::Step(SignInStep::Code { length, .. })) => (*length, false),
            Some(Face::Step(SignInStep::EmailVerify { length, .. })) => (*length, true),
            _ => return,
        };
        let length = usize::from(length).max(1);
        let typed = self.digits.read(cx).text().to_owned();
        let code = code_digits(&typed, length);
        if self.busy {
            // One code at a time: what is typed while an answer is awaited is not kept.
            self.digits.update(cx, |input, cx| input.set_text("", cx));
        } else if code.len() == length {
            self.digits.update(cx, |input, cx| input.set_text("", cx));
            let input = if email { SignInInput::EmailCode { code } } else { SignInInput::Code { code } };
            self.answer(input, cx);
        } else if code != typed {
            self.digits.update(cx, |input, cx| input.set_text(&code, cx));
        }
        cx.notify();
    }

    fn send_password(&mut self, cx: &mut Context<Sheet>) {
        if self.busy {
            return;
        }
        let password = self.password.read(cx).text().to_owned();
        if password.is_empty() {
            return;
        }
        // Left in the field. A miss would make a long password be typed again.
        self.dismiss();
        self.answer(SignInInput::Password { password }, cx);
    }

    /// The free-text field: a Tiny server address, a login email, or a new account's name.
    fn send_free_text(&mut self, cx: &mut Context<Sheet>) {
        match &self.face {
            Some(Face::Step(SignInStep::EmailSetup { .. })) => self.send_email(cx),
            Some(Face::Step(SignInStep::SignUp { .. })) => self.send_name(cx),
            _ => self.send_url(cx),
        }
    }

    fn send_email(&mut self, cx: &mut Context<Sheet>) {
        if self.busy {
            return;
        }
        let email = self.url.read(cx).text().trim().to_owned();
        if !looks_like_email(&email) {
            self.local = Some(SignInProblem::Other { reason: "That doesn't look like an email address.".to_owned() });
            cx.notify();
            return;
        }
        self.dismiss();
        self.answer(SignInInput::Email { email }, cx);
    }

    fn send_name(&mut self, cx: &mut Context<Sheet>) {
        if self.busy {
            return;
        }
        let (first_name, last_name) = split_name(&self.url.read(cx).text());
        if first_name.is_empty() {
            self.local = Some(SignInProblem::Other { reason: "Enter a valid first name.".to_owned() });
            cx.notify();
            return;
        }
        self.dismiss();
        self.answer(SignInInput::SignUp { first_name, last_name }, cx);
    }

    fn send_url(&mut self, cx: &mut Context<Sheet>) {
        if self.busy {
            return;
        }
        let url = self.url.read(cx).text().to_owned();
        if let Some(problem) = validate_server_url(&url) {
            self.local = Some(problem);
            self.refocus = true;
            cx.notify();
            return;
        }
        self.dismiss();
        self.answer(SignInInput::Server { url }, cx);
    }

    fn send_login(&mut self, cx: &mut Context<Sheet>) {
        if self.busy {
            return;
        }
        let login = self.login.read(cx).text().trim().to_owned();
        // The password is sent as typed: a space can be part of one.
        let password = self.mm_password.read(cx).text().to_owned();
        if login.is_empty() || password.is_empty() {
            return;
        }
        self.dismiss();
        self.answer(SignInInput::Login { login, password }, cx);
    }

    fn send_mfa(&mut self, cx: &mut Context<Sheet>) {
        if self.busy {
            return;
        }
        let code = self.mm_code.read(cx).text().trim().to_owned();
        if code.is_empty() {
            return;
        }
        self.dismiss();
        self.answer(SignInInput::Mfa { code }, cx);
    }

    /// From the address, back to the code. The address is not required.
    fn send_have_code(&mut self, cx: &mut Context<Sheet>) {
        if self.busy {
            return;
        }
        self.dismiss();
        self.answer(SignInInput::Back, cx);
    }

    fn send_invite(&mut self, cx: &mut Context<Sheet>) {
        if self.local_servers.is_none() || self.existing_invite(cx).is_some() {
            return;
        }
        self.send_invite_confirmed(cx);
    }

    fn existing_invite(&self, cx: &Context<Sheet>) -> Option<AccountKey> {
        let servers = self.local_servers.as_ref()?.as_ref().ok()?;
        let code = self.invite.read(cx).text();
        if protocol::parse_invite_link(code).is_some() { return matching_server(code, servers); }
        let Some(Face::Step(SignInStep::Invite { server, .. })) = &self.face else { return None; };
        let link = protocol::invite_url(server, "x")?;
        matching_server(&link, servers)
    }

    fn open_existing_invite(&mut self, cx: &mut Context<Sheet>) {
        if let Some(account) = self.existing_invite(cx) {
            self.open_existing = Some(account);
            self.close(true, cx);
            cx.refresh_windows();
        }
    }

    fn send_invite_confirmed(&mut self, cx: &mut Context<Sheet>) {
        if self.busy {
            return;
        }
        let code = self.invite.read(cx).text().to_owned();
        let code = protocol::parse_invite_link(&code)
            .and_then(|(origin, token)| protocol::pack_join(&origin, &token))
            .unwrap_or(code);
        // A code is not kept in the field after it is sent. An empty one still goes to chatd,
        // which stays on this step and says to paste the code.
        self.invite.update(cx, |input, cx| input.set_text("", cx));
        self.dismiss();
        self.answer(SignInInput::Invite { code }, cx);
    }

    /// Where typing goes on the step on show.
    fn target(&self, cx: &App) -> FocusHandle {
        match &self.face {
            Some(Face::Step(SignInStep::Phone { .. })) => self.number.focus_handle(cx),
            Some(Face::Step(SignInStep::Code { .. } | SignInStep::EmailVerify { .. })) => self.digits.focus_handle(cx),
            Some(Face::Step(SignInStep::Password { .. } | SignInStep::PasswordRecovery { .. })) => self.password.focus_handle(cx),
            Some(Face::Step(SignInStep::EmailSetup { .. } | SignInStep::SignUp { .. })) => self.url.focus_handle(cx),
            Some(Face::Step(SignInStep::Server { .. })) => self.url.focus_handle(cx),
            Some(Face::Step(SignInStep::Login { .. })) => self.login.focus_handle(cx),
            Some(Face::Step(SignInStep::Mfa { .. })) => self.mm_code.focus_handle(cx),
            Some(Face::Step(SignInStep::Invite { .. })) => self.invite.focus_handle(cx),
            _ => self.focus.clone(),
        }
    }

    /// Tab on the phone step goes between its two fields, and on the Mattermost login between
    /// the user name and the password.
    fn tab(&mut self, window: &mut Window, cx: &mut Context<Sheet>) {
        let (first, second) = match &self.face {
            Some(Face::Step(SignInStep::Phone { .. })) => (&self.country, &self.number),
            Some(Face::Step(SignInStep::Login { .. })) => (&self.login, &self.mm_password),
            _ => return,
        };
        let (first, second) = (first.focus_handle(cx), second.focus_handle(cx));
        window.focus(if second.is_focused(window) { &first } else { &second }, cx);
    }

    // Drawing.

    /// The first row: the way back on the later steps, the network's icon, the title.
    fn header(&self, title: impl Into<SharedString>, back: bool, cx: &Context<Sheet>) -> Div {
        let title: SharedString = title.into();
        if phone::active() {
            return self.phone_header(title, back, cx);
        }
        let back = back.then(|| {
            div()
                .id("signin-back")
                .flex_none()
                .size(px(28.))
                // The arrow, not its hit area, lines up with the text below.
                .ml(px(-4.))
                .mr(px(-4.))
                .rounded(px(theme::R_CONTROL))
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .hover(|style| style.bg(theme::hover()))
                .active(|style| style.bg(theme::pressed()))
                .child(glyph("icons/arrow-left.svg", 20., theme::text_soft()))
                .on_click(cx.listener(|this, _, _, cx| this.answer(SignInInput::Back, cx)))
        });
        div()
            .flex()
            .items_center()
            .gap(px(12.))
            .children(back)
            .child(network_icon(self.network, 28.))
            .child(div().flex_1().min_w_0().type_title().child(title))
            .child(modal_close_button("signin-close-x", cx.listener(|this, _, _, cx| this.close(true, cx))))
    }

    fn cancel(&self, label: &'static str, cx: &Context<Sheet>) -> Stateful<Div> {
        // A phone page says Cancel once, in its top bar.
        if phone::active() {
            return div().id("signin-cancel");
        }
        button("signin-cancel", ButtonKind::Secondary, label).on_click(cx.listener(|this, _, _, cx| this.close(true, cx)))
    }

    /// A dialog's main action, off while an answer is awaited.
    fn primary(&self, label: impl Into<SharedString>, act: fn(&mut Sheet, &mut Context<Sheet>), cx: &Context<Sheet>) -> gpui::AnyElement {
        if self.busy {
            return page::wide(button_disabled("Please wait…").h(px(32.))).into_any_element();
        }
        page::wide(button("signin-primary", ButtonKind::Primary, label).h(px(32.)))
            .on_click(cx.listener(move |this, _, _, cx| act(this, cx)))
            .into_any_element()
    }

    fn secondary(&self, id: &'static str, label: impl Into<SharedString>, act: fn(&mut Sheet, &mut Context<Sheet>), cx: &Context<Sheet>) -> gpui::AnyElement {
        if self.busy {
            return page::wide(button_disabled(label).h(px(32.))).into_any_element();
        }
        page::wide(button(id, ButtonKind::Secondary, label).h(px(32.)))
            .on_click(cx.listener(move |this, _, _, cx| act(this, cx)))
            .into_any_element()
    }

    /// A link that answers the step. It does nothing while an answer is awaited.
    fn answer_link(&self, id: &'static str, words: &'static str, input: fn() -> SignInInput, cx: &Context<Sheet>) -> Stateful<Div> {
        link(id, words).on_click(cx.listener(move |this, _, _, cx| this.answer(input(), cx)))
    }

    fn qr_step(&self, problem: Option<&SignInProblem>, cx: &Context<Sheet>) -> Div {
        let tile = match (problem, &self.code) {
            (Some(problem), _) => quiet_tile()
                .gap(px(12.))
                .child(div().text_center().child(problem_words(self.network, problem)))
                .child(button("signin-again", ButtonKind::Secondary, "Try again").on_click(cx.listener(|this, _, _, cx| this.restart(cx)))),
            (None, Some((_, code))) => code_tile(code.clone()),
            (None, None) => quiet_tile().child(div().text_center().child(format!("Getting a code from {}", self.network.label()))),
        };
        let phone_only = matches!(self.network, Network::Signal | Network::Messages | Network::Tiny);
        let steps = qr_steps(self.network);
        if phone::active() && self.network == Network::Signal {
            return self.phone_signal_qr_step(tile, problem.is_some(), cx);
        }
        // On a phone Telegram's code cannot be scanned by the phone it is on: the number is the
        // way in, and the code is for linking from another device.
        if phone::active() && !phone_only {
            return self.phone_qr_step(tile, steps, cx);
        }
        let open_signal_uri = (self.network == Network::Signal && phone::HANDHELD && problem.is_none())
            .then(|| self.code.as_ref().map(|(uri, _)| uri.clone()).filter(|uri| is_signal_link_uri(uri)))
            .flatten();
        let other_way: Option<Stateful<Div>> = if self.network == Network::Messages {
            (!phone::active()).then(|| self.answer_link("signin-use-google", "Continue with Google instead", || SignInInput::Back, cx))
        } else if !phone_only {
            Some(self.answer_link("signin-use-phone", "Use a phone number instead", || SignInInput::UsePhone, cx))
        } else {
            open_signal_uri.map(|uri| {
                link("signin-open-signal", "Open Signal to link").on_click(move |_, _, cx| {
                    cx.open_url(&uri);
                })
            })
        };
        let tablet_delivery_note = (self.network == Network::Signal && phone::HANDHELD).then(|| {
            div()
                .mt(px(14.))
                .p(px(10.))
                .rounded(px(theme::R_CONTROL))
                .bg(theme::raised())
                .type_small()
                .whitespace_normal()
                .text_color(theme::text_soft())
                .child(SIGNAL_MOBILE_DELIVERY_NOTE)
        });
        let mobile_note = (self.network == Network::Messages && phone::active()).then(|| {
            div()
                .mt(px(12.))
                .type_small()
                .phone_preview()
                .whitespace_normal()
                .text_color(theme::text_soft())
                .child(messages_phone_note())
        });
        div()
            .flex()
            .flex_col()
            .child(self.header(self.title(), self.network == Network::Messages && !phone::active(), cx))
            .child(div().mt(px(20.)).mb(px(18.)).flex().justify_center().child(tile))
            .child(div().flex().flex_col().gap(px(8.)).children(steps.into_iter().enumerate().map(|(at, words)| numbered(at + 1, words))))
            .children(tablet_delivery_note)
            .children(mobile_note)
            .child(footer(22.).child(other_way.map_or_else(|| div().into_any_element(), IntoElement::into_any_element)).child(self.cancel("Cancel", cx)))
    }

    fn phone_step(&self, problem: Option<&SignInProblem>, window: &mut Window, cx: &Context<Sheet>) -> Div {
        let bad = problem.is_some();
        let input = |entity: &Entity<TextInput>| {
            let focused = entity.focus_handle(cx).is_focused(window);
            tall_field(focused, bad).child(entity.clone())
        };
        let country = input(&self.country).flex_none().w(px(96.));
        let number = input(&self.number).flex_1().min_w_0();
        div()
            .flex()
            .flex_col()
            .child(self.header("Your phone number", true, cx))
            .child(div().mt(px(16.)).flex().gap(px(8.)).child(country).child(number))
            .children(problem.map(|problem| error_line(problem_words(self.network, problem)).mt(px(6.))))
            .child(
                footer(22.)
                    .child(self.answer_link("signin-use-qr", "Scan a code instead", || SignInInput::UseQr, cx))
                    .child(buttons().child(self.cancel("Cancel", cx)).child(self.primary("Send code", Sheet::send_phone, cx))),
            )
    }

    #[allow(clippy::too_many_arguments)]
    fn code_step(
        &self,
        via: CodeVia,
        length: u8,
        phone: &str,
        email_pattern: &str,
        next: Option<CodeVia>,
        resend_at: i64,
        problem: Option<&SignInProblem>,
        window: &mut Window,
        cx: &Context<Sheet>,
    ) -> Div {
        let mut sent = sent_words(via, length, phone);
        if via == CodeVia::Email && !email_pattern.is_empty() {
            sent = format!("Telegram sent a {length}-digit code to {email_pattern}.");
        }
        let length = usize::from(length).max(1);
        let handle = self.digits.focus_handle(cx);
        let focused = handle.is_focused(window);
        let typed: Vec<char> = self.digits.read(cx).text().chars().collect();
        let bad = problem.is_some();
        let surface = theme::over(theme::field(), theme::overlay());
        let boxes = (0..length).map(|at| {
            // The caret is the border of the box the next digit lands in.
            let caret = focused && !self.busy && at == typed.len().min(length - 1);
            let edge = if caret {
                theme::focus()
            } else if bad {
                theme::danger()
            } else {
                theme::border()
            };
            div()
                .flex_none()
                .w(px(BOX.0))
                .h(px(BOX.1))
                .rounded(px(theme::R_CONTROL))
                // Opaque: the one real field is under the first box.
                .bg(surface)
                .border_1()
                .border_color(edge)
                .when(caret, |cell| cell.shadow(theme::field_halo()))
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(24.))
                .line_height(px(30.))
                .font_weight(theme::SEMIBOLD)
                .children(typed.get(at).map(|digit| digit.to_string()))
        });
        let expired = matches!(problem, Some(SignInProblem::CodeExpired));
        let again = || self.answer_link("signin-resend", "Send a new code", || SignInInput::Resend, cx);
        let error = problem.map(|problem| {
            div()
                .mt(px(12.))
                .flex()
                .justify_center()
                .items_center()
                .gap(px(6.))
                .child(error_line(problem_words(self.network, problem)).text_center())
                .children(expired.then(|| again().type_small()))
        });
        // Under the boxes, left: the other way to get a code, or when one may be asked for.
        let resend: gpui::AnyElement = match resend_words(next) {
            // The expired code's own link says the same.
            _ if expired => div().into_any_element(),
            Some(_) if resend_at > now() => {
                let words = format!("You can ask for a new code at {}.", clock(resend_at));
                div().type_ui().text_color(theme::text_soft()).child(words).into_any_element()
            }
            Some(words) => self.answer_link("signin-resend", words, || SignInInput::Resend, cx).into_any_element(),
            None => div().into_any_element(),
        };
        div()
            .flex()
            .flex_col()
            .child(self.header("Enter the code", true, cx))
            .child(div().mt(px(6.)).mb(px(22.)).text_color(theme::text_soft()).child(sent))
            .child(
                div().flex().justify_center().child(
                    div()
                        .relative()
                        .flex()
                        .gap(px(8.))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |_, _, window, cx| {
                                window.focus(&handle, cx);
                                window.prevent_default();
                            }),
                        )
                        .child(hidden(&self.digits, 4., 18., 40.))
                        .children(boxes),
                ),
            )
            .children(error)
            .child(footer(26.).child(resend).child(self.cancel("Cancel", cx)))
    }

    fn password_step(&self, hint: &str, problem: Option<&SignInProblem>, window: &mut Window, cx: &Context<Sheet>) -> Div {
        let handle = self.password.focus_handle(cx);
        let focused = handle.is_focused(window);
        let count = self.password.read(cx).text().chars().count();
        let surface = theme::over(theme::field(), theme::overlay());
        // The field draws no letters: the real one is underneath, and this is what shows.
        let bullets = div()
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .rounded(px(theme::R_CONTROL - 1.))
            .bg(surface)
            .px(px(12.))
            .flex()
            .items_center()
            .overflow_hidden()
            .map(|cover| {
                if count == 0 && !focused {
                    cover.child(div().text_color(theme::text_soft()).child("Password"))
                } else {
                    cover.child(div().flex_none().text_size(px(16.)).child("\u{2022}".repeat(count)))
                }
            })
            .children(focused.then(|| div().flex_none().ml(px(1.)).w(px(2.)).h(px(18.)).bg(theme::accent_text())));
        let secret = tall_field(focused, problem.is_some())
            .relative()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |_, _, window, cx| {
                    window.focus(&handle, cx);
                    window.prevent_default();
                }),
            )
            .child(hidden(&self.password, 12., 10., 64.))
            .child(bullets);
        // Recovery stays in Telegram's own app. Emailing a code would be `auth.recoverPassword`,
        // which with no new settings deletes the cloud password (#542).
        let aside = div().type_ui().text_color(theme::text_soft()).child("Forgot it? Reset it in the Telegram app.");
        div()
            .flex()
            .flex_col()
            .child(self.header("Two-step verification password", true, cx))
            .child(div().mt(px(16.)).child(secret))
            .children(problem.map(|problem| error_line(problem_words(self.network, problem)).mt(px(6.))))
            // `text_faint` does not sit on `overlay` (`01-system.md`, rule 7): one level up.
            .children((!hint.is_empty()).then(|| div().mt(px(6.)).type_small().text_color(theme::text_soft()).child(format!("Hint from Telegram: {hint}"))))
            .child(footer(22.).child(aside).child(buttons().child(self.cancel("Cancel", cx)).child(self.primary("Continue", Sheet::send_password, cx))))
    }

    fn email_setup_step(&self, phone: &str, problem: Option<&SignInProblem>, window: &mut Window, cx: &Context<Sheet>) -> Div {
        let focused = self.url.focus_handle(cx).is_focused(window);
        let input = tall_field(focused, problem.is_some()).child(self.url.clone());
        let sentence = if phone.is_empty() {
            "Telegram needs an email address before it sends a sign-in code.".to_owned()
        } else {
            format!("Telegram needs an email address before it sends a sign-in code for {phone}.")
        };
        div()
            .flex()
            .flex_col()
            .child(self.header("Login email", true, cx))
            .child(div().mt(px(6.)).mb(px(16.)).whitespace_normal().text_color(theme::text_soft()).child(sentence))
            .child(input)
            .children(problem.map(|problem| error_line(problem_words(self.network, problem)).mt(px(6.))))
            .child(footer(22.).child(div()).child(buttons().child(self.cancel("Cancel", cx)).child(self.primary("Send code", Sheet::send_email, cx))))
    }

    fn email_verify_step(&self, pattern: &str, length: u8, problem: Option<&SignInProblem>, window: &mut Window, cx: &Context<Sheet>) -> Div {
        let where_to = if pattern.is_empty() { "your email".to_owned() } else { pattern.to_owned() };
        self.digit_step(
            "Check your email",
            &format!("Telegram sent a {length}-digit code to {where_to}."),
            length,
            problem,
            window,
            cx,
        )
    }

    /// The same boxes as a phone code, with a sentence of our own. The last digit sends it.
    fn digit_step(&self, title: &str, sentence: &str, length: u8, problem: Option<&SignInProblem>, window: &mut Window, cx: &Context<Sheet>) -> Div {
        let length = usize::from(length).max(1);
        let handle = self.digits.focus_handle(cx);
        let focused = handle.is_focused(window);
        let typed: Vec<char> = self.digits.read(cx).text().chars().collect();
        let bad = problem.is_some();
        let surface = theme::over(theme::field(), theme::overlay());
        let boxes = (0..length).map(|at| {
            let caret = focused && !self.busy && at == typed.len().min(length - 1);
            let edge = if caret {
                theme::focus()
            } else if bad {
                theme::danger()
            } else {
                theme::border()
            };
            div()
                .flex_none()
                .w(px(BOX.0))
                .h(px(BOX.1))
                .rounded(px(theme::R_CONTROL))
                .bg(surface)
                .border_1()
                .border_color(edge)
                .when(caret, |cell| cell.shadow(theme::field_halo()))
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(24.))
                .line_height(px(30.))
                .font_weight(theme::SEMIBOLD)
                .children(typed.get(at).map(|digit| digit.to_string()))
        });
        div()
            .flex()
            .flex_col()
            .child(self.header(title.to_owned(), true, cx))
            .child(div().mt(px(6.)).mb(px(22.)).whitespace_normal().text_color(theme::text_soft()).child(sentence.to_owned()))
            .child(
                div().flex().justify_center().child(
                    div()
                        .relative()
                        .flex()
                        .gap(px(8.))
                        .on_mouse_down(MouseButton::Left, cx.listener(move |_, _, window, cx| {
                            window.focus(&handle, cx);
                            window.prevent_default();
                        }))
                        .child(hidden(&self.digits, 4., 18., 40.))
                        .children(boxes),
                ),
            )
            .children(problem.map(|problem| error_line(problem_words(self.network, problem)).mt(px(12.)).text_center()))
            .child(footer(26.).child(div()).child(self.cancel("Cancel", cx)))
    }

    fn signup_step(&self, phone: &str, terms: &str, problem: Option<&SignInProblem>, window: &mut Window, cx: &Context<Sheet>) -> Div {
        let focused = self.url.focus_handle(cx).is_focused(window);
        let input = tall_field(focused, problem.is_some()).child(self.url.clone());
        let sentence = if phone.is_empty() {
            "This number is new to Telegram. What should people call you?".to_owned()
        } else {
            format!("This number, {phone}, is new to Telegram. What should people call you?")
        };
        div()
            .flex()
            .flex_col()
            .child(self.header("Create an account", true, cx))
            .child(div().mt(px(6.)).mb(px(16.)).whitespace_normal().text_color(theme::text_soft()).child(sentence))
            .child(input)
            .children((!terms.is_empty()).then(|| div().mt(px(8.)).type_small().whitespace_normal().text_color(theme::text_soft()).child(terms.to_owned())))
            .children(problem.map(|problem| error_line(problem_words(self.network, problem)).mt(px(6.))))
            .child(footer(22.).child(div()).child(buttons().child(self.cancel("Cancel", cx)).child(self.primary("Create account", Sheet::send_name, cx))))
    }

    fn passkey_step(&self, problem: Option<&SignInProblem>, cx: &Context<Sheet>) -> Div {
        div()
            .flex()
            .flex_col()
            .child(self.header("Passkey", true, cx))
            .child(
                div()
                    .mt(px(6.))
                    .mb(px(16.))
                    .whitespace_normal()
                    .text_color(theme::text_soft())
                    .child("Passkey sign-in isn't available in tinyclient. A third-party app cannot use Telegram's passkey domain."),
            )
            .children(problem.map(|problem| error_line(problem_words(self.network, problem)).mt(px(6.))))
            .child(
                footer(22.)
                    .child(self.answer_link("signin-use-phone", "Use a phone number", || SignInInput::UsePhone, cx))
                    .child(buttons().child(self.cancel("Cancel", cx)).child(self.primary("Scan a code", Sheet::use_qr, cx))),
            )
    }

    fn use_qr(&mut self, cx: &mut Context<Sheet>) {
        self.answer(SignInInput::UseQr, cx);
    }

    fn server_step(&self, problem: Option<&SignInProblem>, window: &mut Window, cx: &Context<Sheet>) -> Div {
        let focused = self.url.focus_handle(cx).is_focused(window);
        let input = tall_field(focused, problem.is_some()).child(self.url.clone());
        let tiny = self.network == Network::Tiny;
        div()
            .flex()
            .flex_col()
            .child(self.header(if tiny { "Sign in to a server" } else { self.title() }, tiny, cx))
            .child(
                div()
                    .mt(px(6.))
                    .mb(px(16.))
                    .whitespace_normal()
                    .text_color(theme::text_soft())
                    .child(match self.network {
                        Network::Mattermost => "Type the address of your Mattermost server. Add a port when it is not the usual one.",
                        Network::Fluxer => "Use fluxer.com, or type the address of your own instance.",
                        _ => "Enter the host address of a Tiny server you already belong to, like chat.example.com. Add :port if it uses a custom port.",
                    }),
            )
            .child(input)
            .children(plain_http_note(self.url.read(cx).text()).map(note_line))
            .children(problem.map(|problem| error_line(problem_words(self.network, problem)).mt(px(6.))))
            .child(
                footer(22.)
                    .child(if tiny { self.have_code(cx).into_any_element() } else { div().into_any_element() })
                    .child(buttons().child(self.cancel("Cancel", cx)).child(self.primary(
                        if self.network == Network::Mattermost { "Continue" } else { "Continue in your browser" },
                        Sheet::send_url,
                        cx,
                    ))),
            )
    }

    fn login_step(&self, server: &str, problem: Option<&SignInProblem>, window: &mut Window, cx: &Context<Sheet>) -> Div {
        let field = |input: &Entity<TextInput>| tall_field(input.focus_handle(cx).is_focused(window), problem.is_some()).child(input.clone());
        div()
            .flex()
            .flex_col()
            .child(self.header("Sign in", true, cx))
            .child(
                div()
                    .mt(px(6.))
                    .mb(px(16.))
                    .whitespace_normal()
                    .text_color(theme::text_soft())
                    .child(format!("Your user name or email and password for {}.", shown_host(server))),
            )
            .child(field(&self.login))
            .child(div().mt(px(8.)).child(field(&self.mm_password)))
            .children(plain_http_note(server).map(note_line))
            .children(problem.map(|problem| error_line(problem_words(self.network, problem)).mt(px(6.))))
            .child(footer(22.).child(div()).child(buttons().child(self.cancel("Cancel", cx)).child(self.primary("Sign in", Sheet::send_login, cx))))
    }

    fn mfa_step(&self, server: &str, problem: Option<&SignInProblem>, window: &mut Window, cx: &Context<Sheet>) -> Div {
        let focused = self.mm_code.focus_handle(cx).is_focused(window);
        div()
            .flex()
            .flex_col()
            .child(self.header("Two-factor code", true, cx))
            .child(
                div()
                    .mt(px(6.))
                    .mb(px(16.))
                    .whitespace_normal()
                    .text_color(theme::text_soft())
                    .child(format!("Type the code from your authenticator app for {}.", shown_host(server))),
            )
            .child(tall_field(focused, problem.is_some()).child(self.mm_code.clone()))
            .children(problem.map(|problem| error_line(problem_words(self.network, problem)).mt(px(6.))))
            .child(footer(22.).child(div()).child(buttons().child(self.cancel("Cancel", cx)).child(self.primary("Continue", Sheet::send_mfa, cx))))
    }

    /// Back to the code. The address field is not read.
    fn have_code(&self, cx: &Context<Sheet>) -> Stateful<Div> {
        link("signin-have-code", "I have a code").on_click(cx.listener(|this, _, _, cx| this.send_have_code(cx)))
    }

    fn invite_step(&self, server: &str, problem: Option<&SignInProblem>, window: &mut Window, cx: &Context<Sheet>) -> Div {
        let focused = self.invite.focus_handle(cx).is_focused(window);
        let input = tall_field(focused, problem.is_some()).child(self.invite.clone());
        let fresh = server.is_empty();
        let aside = invite_notice(self.invite.read(cx).text(), server);
        let account = fresh.then(|| {
            self.answer_link("signin-have-account", "I already have an account", || SignInInput::HaveCode { url: String::new() }, cx)
        });
        let existing = self.existing_invite(cx).is_some();
        div()
            .flex()
            .flex_col()
            .child(self.header(if fresh { "Join a server" } else { "Code" }, !fresh, cx))
            .child(
                div()
                    .mt(px(6.))
                    .mb(px(16.))
                    .whitespace_normal()
                    .text_color(theme::text_soft())
                    .child(aside),
            )
            .child(input)
            .children(existing.then(|| div().mt(px(8.)).type_small().text_color(theme::text_soft())
                .child("You already have this server. Open it, or choose Sign in again to replace the saved account.")))
            .children(self.local_servers.is_none().then(|| div().mt(px(8.)).type_small().child("Checking saved servers…")))
            .children(plain_http_note(&protocol::parse_invite_link(self.invite.read(cx).text()).map_or_else(|| server.to_owned(), |(origin, _)| origin)).map(note_line))
            .children(problem.map(|problem| error_line(problem_words(self.network, problem)).mt(px(6.))))
            .children(fresh.then(run_your_own))
            .child(
                footer(22.)
                    .child(account.map_or_else(|| div().into_any_element(), IntoElement::into_any_element))
                    .child(if existing {
                        buttons().child(self.cancel("Cancel", cx))
                            .child(self.secondary("signin-replace", "Sign in again", Sheet::send_invite_confirmed, cx))
                            .child(self.primary("Open existing server", Sheet::open_existing_invite, cx))
                    } else {
                        buttons().child(self.cancel("Cancel", cx)).child(self.primary("Continue", Sheet::send_invite, cx))
                    }),
            )
    }

    /// The rest is in the browser. While chatd waits: what to do there, and the page again.
    /// After it stopped: why, and a way to begin again with the same provider. `code` is what the
    /// page has to show, where the network gives one.
    fn browser_step(&self, server: &str, provider: &str, code: &str, waiting: bool, problem: Option<&SignInProblem>, cx: &Context<Sheet>) -> Div {
        if self.network == Network::Messages {
            let qr_link = self.answer_link("signin-use-qr", "Scan a QR code", || SignInInput::UseQr, cx);
            return div().flex().flex_col()
                .child(self.header(if waiting { "Sign in with Google" } else { self.title() }, false, cx))
                .child(div().mt(px(12.)).whitespace_normal().text_color(theme::text_soft())
                    .child(if waiting {
                        "Sign in in the browser window using the same Google account as Messages on your Android phone. Then return here to confirm the matching emoji on your phone."
                    } else if phone::active() {
                        "Pair this device by scanning a QR code from Google Messages on your Android phone. Texts arrive only while tinyclient is open."
                    } else {
                        "Sign in with the Google account used by Messages on your Android phone, or scan a QR code without signing in to Google. Keep your phone online."
                    }))
                .children(problem.map(|problem| error_line(problem_words(self.network, problem)).mt(px(12.))))
                .child(if phone::active() {
                    footer(22.).child(div()).child(
                        buttons().child(self.cancel("Cancel", cx))
                            .child(self.primary("Scan a QR code", Sheet::use_qr, cx)),
                    )
                } else {
                    footer(22.).child(qr_link).child(if waiting {
                        buttons().child(self.cancel("Cancel", cx))
                    } else {
                        buttons().child(self.cancel("Cancel", cx))
                            .child(self.primary("Continue with Google", |this, cx| this.answer(SignInInput::OpenBrowser, cx), cx))
                    })
                });
        }
        // A code belongs to the page that is open. Once that stopped, the next one brings its own.
        let code = if waiting { code.trim() } else { "" };
        let (title, line) = if !code.is_empty() {
            ("Waiting for your browser…", code_words(server))
        } else if waiting {
            ("Waiting for your browser…", waiting_words(server, provider))
        } else {
            ("Continue in your browser", stopped_words(server, provider))
        };
        let footer = if waiting {
            footer(22.)
                .child(self.answer_link("signin-open-again", "Open the page again", || SignInInput::OpenBrowser, cx))
                .child(self.cancel("Cancel", cx))
        } else {
            footer(22.).child(div()).child(
                buttons()
                    .child(self.cancel("Cancel", cx))
                    .child(self.primary(if self.network == Network::Fluxer { "Open browser".to_owned() } else { continue_words(provider) }, |this, cx| this.answer(SignInInput::OpenBrowser, cx), cx)),
            )
        };
        div()
            .flex()
            .flex_col()
            .child(self.header(title, true, cx))
            .child(div().mt(px(6.)).whitespace_normal().text_color(theme::text_soft()).child(line))
            .children((!code.is_empty()).then(|| self.browser_code(code, cx)))
            .children(plain_http_note(server).map(note_line))
            .children(problem.map(|problem| error_line(problem_words(self.network, problem)).mt(px(12.))))
            .child(footer)
    }

    /// The code to compare with the one in the browser, large enough to read across the two
    /// windows, and a way to copy it.
    fn browser_code(&self, code: &str, cx: &Context<Sheet>) -> Div {
        let copied = self.copied.as_deref() == Some(code);
        let copy = code.to_owned();
        div()
            .mt(px(16.))
            .px(px(16.))
            .py(px(14.))
            .rounded(px(theme::R_CONTROL))
            .bg(theme::raised())
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(px(12.))
            .child(
                div()
                    .id("signin-browser-code")
                    .role(gpui::Role::Label)
                    .aria_label(format!("Code {code}"))
                    .font_family(theme::MONO)
                    .text_size(theme::sized(24.))
                    .line_height(theme::sized(32.))
                    .text_color(theme::text())
                    .child(code.to_owned()),
            )
            .child(button("signin-copy-code", ButtonKind::Secondary, if copied { "Copied" } else { "Copy" }).on_click(cx.listener(move |this, _, _, cx| {
                cx.write_to_clipboard(gpui::ClipboardItem::new_string(copy.clone()));
                this.copied = Some(copy.clone());
                cx.notify();
            })))
    }

    fn transfer_step(
        &self,
        stage: TransferStage,
        chats: u32,
        messages: u32,
        downloaded_bytes: u64,
        total_bytes: u64,
        detail: &str,
        cx: &Context<Sheet>,
    ) -> Div {
        let (title, body, terminal) = transfer_copy(stage, chats, messages, downloaded_bytes, total_bytes, detail);
        let pct = transfer_progress_ratio(stage, downloaded_bytes, total_bytes);
        let bar = pct.map(|ratio| {
            div()
                .mt(px(14.))
                .w_full()
                .h(px(6.))
                .rounded(px(3.))
                .bg(theme::raised())
                .overflow_hidden()
                .child(div().h_full().w(gpui::relative(ratio)).bg(theme::accent()).rounded(px(3.)))
        });
        let counters = transfer_counters(stage, chats, messages, downloaded_bytes, total_bytes).map(|line| {
            div()
                .mt(px(10.))
                .type_small()
                .text_color(theme::text_soft())
                .child(line)
        });
        let action: gpui::AnyElement = if terminal {
            self.primary("Continue", |this, cx| this.answer(SignInInput::Skip, cx), cx)
        } else if self.busy {
            page::wide(button_disabled("Skipping…").h(px(32.))).into_any_element()
        } else {
            page::wide(button("signin-skip", ButtonKind::Secondary, "Skip").h(px(32.)))
                .on_click(cx.listener(|this, _, _, cx| this.answer(SignInInput::Skip, cx)))
                .into_any_element()
        };
        let note = (!terminal).then(|| {
            div()
                .mt(px(14.))
                .type_small()
                .whitespace_normal()
                .text_color(theme::text_faint())
                .child("This device is already linked. Skipping finishes immediately and shows new messages going forward.")
        });
        div()
            .flex()
            .flex_col()
            .child(self.header(title, false, cx))
            .child(div().mt(px(10.)).whitespace_normal().text_color(theme::text_soft()).child(body))
            .children(bar)
            .children(counters)
            .children(note)
            .child(footer(22.).child(div()).child(action))
    }

    fn title(&self) -> &'static str {
        match self.network {
            Network::Telegram => "Sign in to Telegram",
            Network::Signal => "Sign in to Signal",
            Network::Messages => "Sign in to Messages",
            Network::Tiny => "Sign in to Tiny server",
            Network::Mattermost => "Sign in to Mattermost",
            Network::Fluxer => "Sign in to Fluxer",
            Network::Discord | Network::Slack | Network::Teams => "Sign in to Telegram",
        }
    }

    /// The sign-in cannot go on: chatd's reason, and the way to start over.
    fn failed_step(&self, reason: &str, cx: &Context<Sheet>) -> Div {
        div()
            .flex()
            .flex_col()
            .child(self.header(self.title(), false, cx))
            .child(div().mt(px(8.)).text_color(theme::text_soft()).child(reason.to_owned()))
            .child(footer(20.).child(div()).child(buttons().child(self.cancel("Close", cx)).child(self.primary("Try again", Sheet::restart, cx))))
    }

    fn unsupported(&self, words: &str, cx: &Context<Sheet>) -> Div {
        div()
            .flex()
            .flex_col()
            .child(self.header(self.title(), false, cx))
            .child(div().mt(px(16.)).text_center().text_color(theme::text_soft()).child(words.to_owned()))
            .child(
                footer(20.).child(div()).child(
                    page::wide(button("signin-close", ButtonKind::Secondary, "Close")).on_click(cx.listener(|this, _, _, cx| this.close(false, cx))),
                ),
            )
    }
}

/// A line of words that acts: accent text, underlined under the pointer.
fn link(id: &'static str, words: impl Into<SharedString>) -> Stateful<Div> {
    let words = words.into();
    div()
        .id(id)
        .role(gpui::Role::Link)
        .aria_label(words.clone())
        .tab_index(0)
        .focus_visible(|style| style.shadow(theme::focus_ring()))
        .flex_none()
        .type_ui()
        .text_color(theme::accent_text())
        .cursor_pointer()
        .hover(|style| style.underline())
        .when(phone::active(), page::touch_link)
        .child(words)
}

/// Where someone with no server and no code finds out how to run one.
const TINYSERVER_URL: &str = "https://github.com/itz4blitz/tinyserver";

/// Under the code field on the first Tiny step: a way out for someone who was given no code.
fn run_your_own() -> Div {
    div()
        .mt(px(10.))
        .flex()
        .when(phone::active(), |line| line.flex_wrap().items_center().phone_preview())
        .gap(px(4.))
        .type_small()
        .text_color(theme::text_faint())
        .child("Don't have a server?")
        .child(link("signin-tinyserver", "Run your own with tinyserver").type_small().on_click(|_, _, _| {
            if let Err(why) = super::call::open(TINYSERVER_URL) {
                tracing::warn!("tinyclient: {why}");
            }
        }))
}

/// Human-readable byte size for Signal history transfer progress.
fn format_transfer_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.1} GB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MB", b / MIB)
    } else if b >= KIB {
        format!("{:.0} KB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

/// Title, explanatory body, and whether the transfer step is terminal (needs "Continue" instead of "Skip").
fn transfer_copy(
    stage: TransferStage,
    _chats: u32,
    _messages: u32,
    _downloaded_bytes: u64,
    _total_bytes: u64,
    detail: &str,
) -> (&'static str, String, bool) {
    let custom = detail.trim();
    match stage {
        TransferStage::Waiting => (
            "Waiting for your phone",
            "Accept \"Transfer message history\" on your primary phone to bring your existing Signal chats and recent media to this device.".to_owned(),
            false,
        ),
        TransferStage::Downloading => (
            "Transferring message history",
            "Downloading your encrypted Signal message history archive…".to_owned(),
            false,
        ),
        TransferStage::Importing => (
            "Importing message history",
            "Decrypting and importing your chats and messages into this device…".to_owned(),
            false,
        ),
        TransferStage::Declined => (
            "History transfer skipped",
            if custom.is_empty() {
                "Your phone chose not to transfer message history. This device is linked and ready for new messages.".to_owned()
            } else {
                format!("{custom} This device is linked and ready for new messages.")
            },
            true,
        ),
        TransferStage::Expired => (
            "History transfer expired",
            if custom.is_empty() {
                "The history transfer timed out or expired on Signal's servers. This device is linked and ready for new messages.".to_owned()
            } else {
                format!("{custom} This device is linked and ready for new messages.")
            },
            true,
        ),
        TransferStage::Failed => (
            "History transfer failed",
            if custom.is_empty() {
                "Message history could not be imported. This device is linked and ready for new messages.".to_owned()
            } else {
                format!("{custom} This device is linked and ready for new messages.")
            },
            true,
        ),
    }
}

fn transfer_progress_ratio(stage: TransferStage, downloaded_bytes: u64, total_bytes: u64) -> Option<f32> {
    match stage {
        TransferStage::Downloading if total_bytes > 0 => {
            Some((downloaded_bytes as f64 / total_bytes as f64).clamp(0.0, 1.0) as f32)
        }
        TransferStage::Importing => Some(1.0),
        _ => None,
    }
}

fn transfer_counters(
    stage: TransferStage,
    chats: u32,
    messages: u32,
    downloaded_bytes: u64,
    total_bytes: u64,
) -> Option<String> {
    match stage {
        TransferStage::Downloading if total_bytes > 0 => Some(format!(
            "{} of {}",
            format_transfer_bytes(downloaded_bytes.min(total_bytes)),
            format_transfer_bytes(total_bytes)
        )),
        TransferStage::Downloading if downloaded_bytes > 0 => {
            Some(format!("{} downloaded", format_transfer_bytes(downloaded_bytes)))
        }
        TransferStage::Importing if chats > 0 || messages > 0 => Some(format!(
            "{chats} {} · {messages} {}",
            if chats == 1 { "chat" } else { "chats" },
            if messages == 1 { "message" } else { "messages" }
        )),
        _ => None,
    }
}

/// The browser step's button after it stopped: the provider by name, when the server gave one.
fn continue_words(provider: &str) -> String {
    match provider.trim() {
        "" => "Continue in your browser".to_owned(),
        provider => format!("Continue with {provider}"),
    }
}

fn shown_host(server: &str) -> String {
    let host = protocol::join_host(server);
    if host.is_empty() { server.to_owned() } else { host }
}

/// What to do in the browser while the sheet waits.
fn waiting_words(server: &str, provider: &str) -> String {
    let with = match provider.trim() {
        "" => String::new(),
        provider => format!(" with {provider}"),
    };
    format!("Sign in to {}{with} in the page that opened. This moves on by itself when you're done.", shown_host(server))
}

/// The same, where the page shows a code to compare with the sheet's.
fn code_words(server: &str) -> String {
    format!("Sign in to {} in your browser. When it asks, check that it shows this code.", shown_host(server))
}

/// Above the problem, once the browser is no longer waited for.
fn stopped_words(server: &str, provider: &str) -> String {
    match provider.trim() {
        "" => format!("{} signs you in through your browser.", shown_host(server)),
        provider => format!("{} signs you in with {provider}, in your browser.", shown_host(server)),
    }
}

/// A problem, in the sheet's words: 12 in `danger`.
fn error_line(words: String) -> Div {
    div().type_small().when(phone::active(), |line| line.phone_preview()).text_color(theme::danger()).child(words)
}

/// The last row: something quiet on the left, the buttons on the right. On a phone the buttons
/// come first, full width, and the quiet line is centred under them.
fn footer(above: f32) -> Div {
    if phone::active() {
        return div().mt(px(above + 8.)).flex().flex_col_reverse().items_center().gap(px(8.));
    }
    div().mt(px(above)).flex().items_center().justify_between().gap(px(12.))
}

/// Buttons sit 8 apart, the main action last. On a phone the main action is on top.
fn buttons() -> Div {
    if phone::active() {
        return div().w_full().flex().flex_col_reverse().gap(px(10.));
    }
    div().flex_none().flex().items_center().gap(px(8.))
}

/// One instruction: its number on an 18 pt disc, then the words.
fn numbered(number: usize, words: &'static str) -> Div {
    div()
        .flex()
        .gap(px(10.))
        .when(phone::active(), |line| line.gap(px(12.)).phone_row())
        .text_color(theme::text_soft())
        .child(
            div()
                .flex_none()
                .size(px(18.))
                .rounded(px(9.))
                .bg(theme::selected())
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(11.))
                .line_height(px(14.))
                .font_weight(theme::SEMIBOLD)
                .text_color(theme::text())
                .child(number.to_string()),
        )
        .child(words)
}

/// The sheet's text field: the system's field at 40 high. Opaque on the panel, so the halo of
/// a focused one does not show through it.
fn tall_field(focused: bool, bad: bool) -> Div {
    field(focused)
        .h(px(FIELD))
        .px(px(12.))
        .type_body()
        .bg(theme::over(theme::field(), theme::overlay()))
        .when(phone::active(), page::touch_field)
        .when(bad && !focused, |field| field.border_color(theme::danger()))
}

/// A real field placed under something opaque that draws its text another way: it takes the
/// keys, the paste and the input method, and shows nothing. Its own letters are transparent.
fn hidden(input: &Entity<TextInput>, left: f32, top: f32, width: f32) -> Div {
    div()
        .absolute()
        .left(px(left))
        .top(px(top))
        .w(px(width))
        .flex()
        .type_body()
        .text_color(gpui::transparent_black())
        .child(input.clone())
}

/// The tile before there is a code, or when there cannot be one: `raised`, with words.
fn quiet_tile() -> Div {
    div()
        .flex_none()
        .size(px(TILE))
        .rounded(px(TILE_RADIUS))
        .bg(theme::raised())
        .p(px(24.))
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .text_color(theme::text_soft())
}

/// The code on its white tile: one canvas of filled squares, a whole number of points each,
/// centered in the room the padding leaves. The padding is the quiet zone a reader needs.
pub(in crate::gui) fn code_tile(code: Rc<qr::Qr>) -> Div {
    let squares = canvas(
        |_, _, _| (),
        move |bounds, (), window, _| {
            let modules = code.size();
            let (module, margin) = module_size(modules, f32::from(bounds.size.width));
            // On whole device pixels, wherever the sheet landed.
            let scale = window.scale_factor();
            let snap = |at: gpui::Pixels| px((f32::from(at) * scale).round() / scale);
            let origin = point(snap(bounds.origin.x) + px(margin), snap(bounds.origin.y) + px(margin));
            for y in 0..modules {
                // A run of dark modules in a row is one rectangle.
                let mut x = 0;
                while x < modules {
                    let from = x;
                    while x < modules && code.dark(x, y) {
                        x += 1;
                    }
                    if x > from {
                        let at = point(origin.x + px(module * from as f32), origin.y + px(module * y as f32));
                        window.paint_quad(fill(Bounds::new(at, size(px(module * (x - from) as f32), px(module))), ink()));
                    }
                    x += 1;
                }
            }
        },
    )
    .size(px(CODE_ROOM));
    div()
        .flex_none()
        .size(px(TILE))
        .rounded(px(TILE_RADIUS))
        .bg(rgb(QR_PAPER))
        .border_1()
        .border_color(theme::hairline())
        .p(px(TILE_PAD))
        .child(squares)
}

fn ink() -> Rgba {
    rgb(QR_INK)
}

/// The panel: a modal of the system (`overlay`, its edge, radius 12, padding 20, 440 wide).
/// `components::modal` puts a bare title first; this sheet's first row has an icon and a way
/// back, so it builds the same panel around its own.
fn panel() -> Div {
    div()
        .w(px(440.))
        .p(px(20.))
        .rounded(px(theme::R_MODAL))
        .bg(theme::overlay())
        .border_1()
        .border_color(theme::overlay_edge())
        .shadow(theme::shadow_modal())
        .font_family(theme::FONT)
        .type_ui()
        .text_color(theme::text())
        .occlude()
}

/// The shell's keys that must not reach it through the sheet: Return would start another
/// sign-in on the first-run list behind it.
macro_rules! swallow {
    ($root:expr, $($action:ident),*) => {
        $root$(.on_action(|_: &super::$action, _: &mut Window, _: &mut App| {}))*
    };
}

impl Render for Sheet {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Sheet>) -> impl IntoElement {
        if !self.web_moved(cx) {
            return div();
        }
        let Some(face) = self.face.clone() else {
            return div();
        };
        if std::mem::take(&mut self.refocus) {
            if self.before.is_none() && !self.focus.contains_focused(window, cx) {
                self.before = window.focused(cx);
            }
            let target = self.target(cx);
            window.defer(cx, move |window, cx| window.focus(&target, cx));
        }
        let body = match &face {
            Face::Unsupported(words) => self.unsupported(words, cx),
            Face::Web { started } => self.web_step(*started, cx),
            Face::Step(step) => {
                // A problem found here shows where chatd's would.
                let problem = self.local.clone().or_else(|| step_problem(step).cloned());
                let problem = problem.as_ref();
                match step {
                    SignInStep::Qr { .. } => self.qr_step(problem, cx),
                    SignInStep::Phone { .. } => self.phone_step(problem, window, cx),
                    SignInStep::Code { via, length, phone, email_pattern, next, resend_at, .. } => {
                        self.code_step(*via, *length, phone, email_pattern, *next, *resend_at, problem, window, cx)
                    }
                    SignInStep::EmailSetup { phone, .. } => self.email_setup_step(phone, problem, window, cx),
                    SignInStep::EmailVerify { email_pattern, length, .. } => self.email_verify_step(email_pattern, *length, problem, window, cx),
                    SignInStep::Password { hint, .. } => self.password_step(hint, problem, window, cx),
                    // An older chatd may still name this step. It is the same handoff, not a code that removes the password.
                    SignInStep::PasswordRecovery { .. } => self.password_step("", problem, window, cx),
                    SignInStep::Passkey { .. } => self.passkey_step(problem, cx),
                    SignInStep::SignUp { phone, terms, .. } => self.signup_step(phone, terms, problem, window, cx),
                    SignInStep::Server { .. } => self.server_step(problem, window, cx),
            SignInStep::Login { server, .. } => self.login_step(server, problem, window, cx),
            SignInStep::Mfa { server, .. } => self.mfa_step(server, problem, window, cx),
                    SignInStep::Invite { server, .. } => self.invite_step(server, problem, window, cx),
                    SignInStep::Browser { server, provider, waiting, code, .. } => self.browser_step(server, provider, code, *waiting, problem, cx),
                    SignInStep::Emoji { emoji } => div().flex().flex_col()
                        .child(self.header("Confirm on your phone", false, cx))
                        .child(div().mt(px(16.)).mb(px(16.)).text_size(px(64.)).text_center().child(emoji.clone()))
                        .child(div().whitespace_normal().text_color(theme::text_soft())
                            .child("Open Messages on your Android phone and select this matching emoji to finish pairing. Keep your phone online."))
                        .child(footer(22.).child(div()).child(self.cancel("Cancel", cx))),
                    SignInStep::Transfer { stage, chats, messages, downloaded_bytes, total_bytes, detail } => {
                        self.transfer_step(*stage, *chats, *messages, *downloaded_bytes, *total_bytes, detail, cx)
                    }
                    SignInStep::Failed { reason } => self.failed_step(reason, cx),
                    SignInStep::Done { .. } => div(),
                }
            }
        };
        let root = div()
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .track_focus(&self.focus)
            .key_context("SignIn")
            .on_action(cx.listener(|this, _: &super::CloseTop, _, cx| this.close(true, cx)))
            .on_action(cx.listener(|this, _: &super::FocusNext, window, cx| this.tab(window, cx)))
            .on_action(cx.listener(|this, _: &super::FocusPrevious, window, cx| this.tab(window, cx)));
        let root = swallow!(
            root, ListOpen, ListUp, ListDown, ListFold, ListUnfold, MarkRead, Switcher, Back, Forward, UpLevel, ToggleSidebar,
            CloseRight, NextRow, PreviousRow, NextUnread, PreviousUnread, Place1, Place2, Place3, Place4, Place5, Place6, Place7,
            Place8, Place9
        );
        if phone::active() {
            return root.child(fade_in("signin-page", 160, page::page(body, cx)));
        }
        let max_h = (f32::from(window.viewport_size().height) - 32.).max(240.);
        root.child(scrim()).child(
            div()
                .absolute()
                .top_0()
                .left_0()
                .size_full()
                .p(px(16.))
                .flex()
                .items_center()
                .justify_center()
                .child(fade_in(
                    "signin-sheet",
                    160,
                    panel().id("signin-panel-scroll").max_h(px(max_h)).overflow_y_scroll().child(body),
                )),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_phone_number_goes_out_as_plus_and_digits_or_not_at_all() {
        assert_eq!(phone_number("+1", "555 010 0142").as_deref(), Some("+15550100142"));
        assert_eq!(phone_number("44", "(020) 7946-0958").as_deref(), Some("+4402079460958"));
        // The country field may be empty when the number carries its own code.
        assert_eq!(phone_number("", "+49 30 901820").as_deref(), Some("+4930901820"));
        // Fewer than seven digits is not a number anywhere.
        assert_eq!(phone_number("+1", "55501"), None);
        assert_eq!(phone_number("+1", ""), None);
        assert_eq!(phone_number("+1", "call me"), None);
        assert_eq!(phone_shown("+1", " 555 010 0142 "), "+1 555 010 0142");
        assert_eq!(phone_shown("", "+49 30 901820"), "+49 30 901820");
        assert!(looks_like_email("mira@example.com"));
        assert!(!looks_like_email("not-an-email") && !looks_like_email("a@b") && !looks_like_email("mira @example.com"));
        assert_eq!(split_name("  Ada Lovelace  "), ("Ada".to_owned(), "Lovelace".to_owned()));
        assert_eq!(split_name("Ada"), ("Ada".to_owned(), String::new()));
        assert_eq!(split_name("   "), (String::new(), String::new()));
    }

    #[test]
    fn the_boxes_keep_digits_only_and_no_more_than_they_hold() {
        assert_eq!(code_digits("41907", 5), "41907");
        assert_eq!(code_digits("4 1-9", 5), "419");
        // A pasted message fills all of them.
        assert_eq!(code_digits("Login code: 41907. Do not give it to anyone.", 5), "41907");
        assert_eq!(code_digits("123456789", 6), "123456");
        assert_eq!(code_digits("abc", 5), "");
    }

    #[test]
    fn the_sentence_says_how_the_code_was_sent_and_for_which_number() {
        assert_eq!(
            sent_words(CodeVia::App, 5, "+1 555 010 0142"),
            "Telegram sent a 5-digit code to the Telegram app on your other devices, for +1 555 010 0142."
        );
        assert_eq!(sent_words(CodeVia::Sms, 5, "+1 555 010 0142"), "Telegram sent a 5-digit code by SMS to +1 555 010 0142.");
        assert_eq!(sent_words(CodeVia::Sms, 6, ""), "Telegram sent a 6-digit code by SMS.");
        assert_eq!(sent_words(CodeVia::Call, 5, "+15550100142"), "Telegram is calling +15550100142 to read out a 5-digit code.");
        for via in [CodeVia::App, CodeVia::Sms, CodeVia::Call, CodeVia::Email, CodeVia::Other] {
            assert!(sent_words(via, 5, "+1 555").ends_with('.') && sent_words(via, 5, " ").ends_with('.'));
            assert!(!sent_words(via, 5, "").contains("  "));
        }
    }

    #[test]
    fn every_problem_has_the_words_of_the_design() {
        let words = |problem| problem_words(Network::Telegram, &problem);
        assert_eq!(words(SignInProblem::Unreachable), "Couldn't reach Telegram. Check your connection.");
        assert_eq!(words(SignInProblem::PhoneInvalid), "That doesn't look like a phone number.");
        assert_eq!(words(SignInProblem::PhoneUnknown), "No Telegram account uses this number. Create one in the Telegram app first.");
        assert_eq!(words(SignInProblem::PhoneBanned), "Telegram has blocked this number.");
        assert_eq!(words(SignInProblem::CodeInvalid), "That code isn't right. Check it and type it again.");
        assert_eq!(words(SignInProblem::CodeExpired), "That code has expired.");
        assert_eq!(words(SignInProblem::PasswordInvalid), "That password isn't right.");
        assert_eq!(words(SignInProblem::Other { reason: "Telegram is having trouble.".into() }), "Telegram is having trouble.");
        let until = 1_760_000_000;
        assert_eq!(words(SignInProblem::TooMany { until }), format!("Too many tries. Telegram allows another at {}.", clock(until)));
        // Signal is named for itself.
        assert_eq!(problem_words(Network::Signal, &SignInProblem::Unreachable), "Couldn't reach Signal. Check your connection.");
        assert_eq!(problem_words(Network::Tiny, &SignInProblem::UrlInvalid), "Type a host, like tiny.example.com.");
        assert_eq!(problem_words(Network::Tiny, &SignInProblem::NotMember), "You're not a member of this server yet. Ask for an invite.");
        assert_eq!(problem_words(Network::Tiny, &SignInProblem::Unreachable), "Couldn't reach that server. Check the address and your connection.");
        assert_eq!(problem_words(Network::Tiny, &SignInProblem::TooMany { until }), "Too many tries. Wait a minute, then try again.");
        assert_eq!(problem_words(Network::Fluxer, &SignInProblem::UrlInvalid), "Type your instance's address, like fluxer.com.");
        assert_eq!(problem_words(Network::Fluxer, &SignInProblem::Unreachable), "Couldn't reach that server. Check the address and your connection.");
        assert_eq!(asked_network("fluxer"), Some(Network::Fluxer));
        assert_eq!(asked_network("tiny"), Some(Network::Tiny));
        assert_eq!(asked_network("Tiny server"), Some(Network::Tiny));
    }

    #[test]
    fn the_resend_link_names_sms_only_when_that_is_the_next_way() {
        assert_eq!(resend_words(Some(CodeVia::Sms)), Some("Send the code by SMS"));
        assert_eq!(resend_words(Some(CodeVia::Call)), Some("Send a new code"));
        assert_eq!(resend_words(Some(CodeVia::App)), Some("Send a new code"));
        assert_eq!(resend_words(None), None);
    }

    #[test]
    fn the_code_is_drawn_at_a_whole_module_size_and_centered() {
        // 29 to 37 modules in 200 points: 6 or 5 points each, 174 to 198 across.
        assert_eq!(module_size(29, CODE_ROOM), (6., 13.));
        assert_eq!(module_size(33, CODE_ROOM), (6., 1.));
        assert_eq!(module_size(37, CODE_ROOM), (5., 7.));
        // The largest code made here still gets whole points.
        assert_eq!(module_size(57, CODE_ROOM), (3., 14.));
        for modules in (21..=57).step_by(4) {
            let (module, margin) = module_size(modules, CODE_ROOM);
            assert!(module >= 3. && module.fract() == 0. && margin.fract() == 0.);
            assert!(module * modules as f32 + 2. * margin <= CODE_ROOM);
        }
    }

    #[test]
    fn a_step_knows_its_problem() {
        let problem = Some(SignInProblem::CodeInvalid);
        let code = SignInStep::Code {
            via: CodeVia::App,
            length: 5,
            phone: String::new(),
            email_pattern: String::new(),
            reset_available_at: 0,
            reset_pending_date: 0,
            next: None,
            resend_at: 0,
            problem: problem.clone(),
        };
        assert_eq!(step_problem(&code), problem.as_ref());
        assert_eq!(step_problem(&waiting()), None);
        assert_eq!(step_problem(&SignInStep::Failed { reason: "no".into() }), None);
        let told = SignInStep::Browser { server: "https://chat.example".into(), provider: "Tinyauth".into(), waiting: false, problem: Some(SignInProblem::NotMember), code: String::new() };
        assert_eq!(step_problem(&told), Some(&SignInProblem::NotMember));
    }

    #[test]
    fn the_browser_step_names_the_provider_when_the_server_does() {
        assert_eq!(continue_words("Tinyauth"), "Continue with Tinyauth");
        assert_eq!(continue_words("  "), "Continue in your browser");
        assert_eq!(
            waiting_words("https://chat.example", "Tinyauth"),
            "Sign in to chat.example with Tinyauth in the page that opened. This moves on by itself when you're done."
        );
        assert_eq!(
            waiting_words("http://127.0.0.1:8080", ""),
            "Sign in to 127.0.0.1:8080 in the page that opened. This moves on by itself when you're done."
        );
        assert_eq!(code_words("https://fluxer.com"), "Sign in to fluxer.com in your browser. When it asks, check that it shows this code.");
        assert_eq!(code_words("http://localhost:8088"), "Sign in to localhost:8088 in your browser. When it asks, check that it shows this code.");
        assert_eq!(stopped_words("https://chat.example", "Tinyauth"), "chat.example signs you in with Tinyauth, in your browser.");
    }
}

    #[test]
    fn plain_http_off_this_computer_gets_a_warning_in_words_and_nothing_else_does() {
        for quiet in ["", "chat.example", "https://chat.example", "localhost:8080", "http://127.0.0.1:8080", "http://[::1]:8080", "http://localhost"] {
            assert_eq!(plain_http_note(quiet), None, "{quiet:?}");
        }
        let own = plain_http_note("http://192.168.1.120:8080").unwrap();
        assert!(own.contains("http, not https") && own.contains("your network"));
        let open = plain_http_note("http://chat.example").unwrap();
        assert!(open.contains("http, not https") && open.contains("not on your own network"));
        assert_ne!(own, open);
        // What is typed is read as chatd will read it, so the warning is there before Continue.
        assert!(plain_http_note("HTTP://Chat.Example:8080/rooms").is_some());
    }
    #[test]
    fn invite_notice_names_actual_destination_and_warns_about_replacement() {
        let link = protocol::invite_url("http://other.example:8080", "token").unwrap();
        let notice = invite_notice(&link, "https://first.example");
        assert!(notice.contains("http://other.example:8080"));
        assert!(notice.contains("unencrypted HTTP"));
        assert!(notice.contains("replace"));
        assert!(!notice.contains("first.example"));
    }

    #[test]
    fn messages_qr_steps_name_the_android_scanner() {
        let steps = qr_steps(Network::Messages);
        assert!(steps.iter().any(|s| s.contains("Android phone")));
        assert!(steps.iter().any(|s| s.contains("QR code scanner")));
        assert!(matches!(waiting_for_mode(Network::Messages, false), SignInStep::Browser { waiting: false, .. }));
        assert!(matches!(waiting_for_mode(Network::Messages, true), SignInStep::Qr { .. }));
        assert!(messages_starts_on_qr(true) && !messages_starts_on_qr(false));
        assert!(messages_phone_note().contains("while tinyclient is open"));
    }

    #[test]
    fn existing_server_match_uses_the_exact_normalized_origin() {
        let account = AccountKey { network: Network::Tiny, account: "member".into() };
        let servers = vec![(account.clone(), "https://Example.com:443".into())];
        let link = protocol::invite_url("https://example.com", "token").unwrap();
        assert_eq!(matching_server(&link, &servers), Some(account));
        let other = protocol::invite_url("http://example.com", "token").unwrap();
        assert_eq!(matching_server(&other, &servers), None);
    }

    #[test]
    fn signal_link_uri_requires_scheme_uuid_and_pub_key() {
        assert!(is_signal_link_uri("sgnl://linkdevice?uuid=abc-123&pub_key=BpubKey1"));
        assert!(is_signal_link_uri("sgnl://linkdevice?uuid=abc-123&pub_key=BpubKey1&capabilities=transfer"));
        assert!(!is_signal_link_uri(""));
        assert!(!is_signal_link_uri("https://signal.org/linkdevice?uuid=a&pub_key=b"));
        assert!(!is_signal_link_uri("sgnl://linkdevice?uuid=abc-123"));
        assert!(!is_signal_link_uri("sgnl://linkdevice?pub_key=BpubKey1"));
        assert!(!is_signal_link_uri("sgnl://linkdevice?uuid=abc 123&pub_key=BpubKey1"));
        assert!(SIGNAL_MOBILE_DELIVERY_NOTE.contains("background push") && SIGNAL_MOBILE_DELIVERY_NOTE.contains("while tinyclient is open"));
    }

    #[test]
    fn signal_transfer_step_copy_and_progress_cover_all_stages() {
        let (title, body, terminal) = transfer_copy(TransferStage::Waiting, 0, 0, 0, 0, "");
        assert_eq!(title, "Waiting for your phone");
        assert!(body.contains("Transfer message history"));
        assert!(!terminal);
        assert_eq!(transfer_progress_ratio(TransferStage::Waiting, 0, 0), None);
        assert_eq!(transfer_counters(TransferStage::Waiting, 0, 0, 0, 0), None);

        let ratio = transfer_progress_ratio(TransferStage::Downloading, 512 * 1024, 2 * 1024 * 1024).unwrap();
        assert!((ratio - 0.25).abs() < 0.001);
        assert_eq!(
            transfer_counters(TransferStage::Downloading, 0, 0, 1_572_864, 4_718_592).as_deref(),
            Some("1.5 MB of 4.5 MB")
        );

        assert_eq!(
            transfer_counters(TransferStage::Importing, 1, 1, 100, 100).as_deref(),
            Some("1 chat · 1 message")
        );
        assert_eq!(
            transfer_counters(TransferStage::Importing, 3, 42, 100, 100).as_deref(),
            Some("3 chats · 42 messages")
        );

        for stage in [TransferStage::Declined, TransferStage::Expired, TransferStage::Failed] {
            let (_, body, terminal) = transfer_copy(stage, 0, 0, 0, 0, "Reason.");
            assert!(terminal);
            assert!(body.contains("Reason.") && body.contains("device is linked"));
        }
    }

    #[test]
    fn empty_server_host_shows_inline_validation_and_reauth_starts_on_browser_step() {
        assert_eq!(validate_server_url(""), Some(SignInProblem::UrlInvalid));
        assert_eq!(validate_server_url("   \t\n "), Some(SignInProblem::UrlInvalid));
        assert_eq!(validate_server_url("chat.example.com"), None);

        // Fluxer starts on the address, and the address it is filled with is one that may be sent.
        assert_eq!(waiting_for_target(Network::Fluxer, false, None), SignInStep::Server { problem: None });
        assert_eq!(validate_server_url(FLUXER_ADDRESS), None);

        // Fresh Tiny sign-in starts on the invite prompt.
        assert_eq!(
            waiting_for_target(Network::Tiny, false, None),
            SignInStep::Invite { server: String::new(), problem: None }
        );
        // Re-signing in to an existing/expired Tiny server skips directly to the browser step.
        assert_eq!(
            waiting_for_target(Network::Tiny, false, Some("chat.example")),
            SignInStep::Browser {
                server: "chat.example".into(),
                provider: String::new(),
                waiting: false,
                problem: None,
                code: String::new(),
            }
        );
    }
