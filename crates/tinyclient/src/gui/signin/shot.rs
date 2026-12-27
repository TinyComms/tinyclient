//! `--shot` only: a made-up step for design review, so every face of the sheet can be drawn
//! with no Telegram and no sign-in begun. `TINYCLIENT_SIGNIN_SHOT` names the state: `qr-waiting`,
//! `qr`, `qr-offline`, `phone`, `phone-error`, `code`, `code-sms`, `code-wrong`, `code-expired`,
//! `code-toomany`, `code-later`, `password`, `password-wrong`, `failed`, `unsupported`; a Tiny
//! server's `tiny` (the code to paste), `tiny-error`, `tiny-invite` (a code pasted) and
//! `tiny-browser` (waiting on the browser); Google Messages' `messages-browser`,
//! `messages-waiting` and `messages-emoji`; Fluxer's `fluxer` (the address), `fluxer-error`,
//! `fluxer-browser` (waiting, with the code) and `fluxer-denied`; and, as a phone draws them, Discord's, Slack's and
//! Teams's own-page sign-in: `discord`, `discord-waiting`, `slack`, `teams`.
//! chatd is never asked about the sign-in while one is on show.

use super::{now, Face};
use crate::gui::time::clock;
use protocol::{CodeVia, Network, SignInProblem, SignInStep, TransferStage};

/// What to draw, and what the fields hold as if it had been typed.
pub(super) struct Canned {
    /// Whose sheet: Telegram's, unless the state is another network's.
    pub network: Network,
    pub face: Face,
    pub number: &'static str,
    pub digits: &'static str,
    pub password: &'static str,
    pub local: Option<SignInProblem>,
    /// The invite code, as if pasted.
    pub invite: String,
}

/// The demo's Tiny server, as its invites name it.
const TINY: &str = "https://nightshift.example";

/// A link of the shape Telegram issues: the scheme, then 43 letters of base64url. It signs
/// nobody in.
const LINK: &str = "tg://login?token=AQJ3kd0P7m2xYbV5cRt8hLwZq1NnEoU6sGfTiKy4DaM";

const PHONE: &str = "+1 555 010 0142";

/// The next 3:42 PM, so the words read as they do in the design.
fn later() -> i64 {
    let minute = now() / 60 + 1;
    (minute..minute + 24 * 60).map(|minute| minute * 60).find(|at| clock(*at) == "3:42 PM").unwrap_or(minute * 60)
}

fn code(via: CodeVia, next: Option<CodeVia>, resend_at: i64, problem: Option<SignInProblem>) -> SignInStep {
    SignInStep::Code {
        via,
        length: 5,
        phone: PHONE.to_owned(),
        email_pattern: String::new(),
        reset_available_at: 0,
        reset_pending_date: 0,
        next,
        resend_at,
        problem,
    }
}

pub(super) fn canned() -> Option<Canned> {
    let name = std::env::var("TINYCLIENT_SIGNIN_SHOT").ok().filter(|name| !name.is_empty())?;
    let qr = |link: &str, problem| SignInStep::Qr { link: link.to_owned(), expires: 0, problem };
    let password = |problem| SignInStep::Password { hint: "the old street".to_owned(), has_recovery: true, problem };
    let sms = Some(CodeVia::Sms);
    let mut canned = Canned { network: Network::Telegram, face: Face::Step(qr("", None)), number: "", digits: "", password: "", local: None, invite: String::new() };
    let web = |network, started| Some(Canned { network, face: Face::Web { started }, number: "", digits: "", password: "", local: None, invite: String::new() });
    let step = match name.as_str() {
        "discord" => return web(Network::Discord, false),
        "discord-waiting" => return web(Network::Discord, true),
        "slack" => return web(Network::Slack, false),
        "teams" => return web(Network::Teams, false),
        "tiny" => {
            canned.network = Network::Tiny;
            SignInStep::Invite { server: String::new(), problem: None }
        }
        "tiny-error" => {
            canned.network = Network::Tiny;
            SignInStep::Invite { server: String::new(), problem: Some(SignInProblem::Other { reason: "That code isn't one this server gave out. Ask for a new one.".to_owned() }) }
        }
        "messages-browser" => {
            canned.network = Network::Messages;
            SignInStep::Browser { server: "https://messages.google.com".into(), provider: "Google".into(), waiting: false, problem: None, code: String::new() }
        }
        "messages-waiting" => {
            canned.network = Network::Messages;
            SignInStep::Browser { server: "https://messages.google.com".into(), provider: "Google".into(), waiting: true, problem: None, code: String::new() }
        }
        "messages-qr" => {
            canned.network = Network::Messages;
            qr("https://support.google.com/messages/?p=web_computer#?c=Cj0AfykVEmKirgiiArHB50PkhjgeYDOpTt3b6WA6sMcvlBjKSqO01t0U9seRD9JEr/guOhSjXdDmBdNdjjQgEiB6eK1NUJBpBl8gdj5IKoYsNDZXZWn013SzCK4ATZgSHRogkLrgDh0lXYS9fgIdnhMyVLbHGS7DSb6qTdQnjF2cVt4=", None)
        }
        "messages-emoji" => {
            canned.network = Network::Messages;
            SignInStep::Emoji { emoji: "🐢".into() }
        }
        "qr-waiting" => qr("", None),
        "qr" => qr(LINK, None),
        "qr-offline" => qr("", Some(SignInProblem::Unreachable)),
        "signal-qr" => {
            canned.network = Network::Signal;
            qr("sgnl://linkdevice?uuid=shot-device-1&pub_key=BshotPubKey1&capabilities=transfer", None)
        }
        "signal-transfer-waiting" => {
            canned.network = Network::Signal;
            SignInStep::Transfer {
                stage: TransferStage::Waiting,
                chats: 0,
                messages: 0,
                downloaded_bytes: 0,
                total_bytes: 0,
                detail: String::new(),
            }
        }
        "signal-transfer-downloading" => {
            canned.network = Network::Signal;
            SignInStep::Transfer {
                stage: TransferStage::Downloading,
                chats: 0,
                messages: 0,
                downloaded_bytes: 1_572_864,
                total_bytes: 4_718_592,
                detail: String::new(),
            }
        }
        "signal-transfer-importing" => {
            canned.network = Network::Signal;
            SignInStep::Transfer {
                stage: TransferStage::Importing,
                chats: 8,
                messages: 245,
                downloaded_bytes: 4_718_592,
                total_bytes: 4_718_592,
                detail: String::new(),
            }
        }
        "signal-transfer-declined" => {
            canned.network = Network::Signal;
            SignInStep::Transfer {
                stage: TransferStage::Declined,
                chats: 0,
                messages: 0,
                downloaded_bytes: 0,
                total_bytes: 0,
                detail: "Your phone chose not to transfer message history.".to_owned(),
            }
        }
        "signal-transfer-expired" => {
            canned.network = Network::Signal;
            SignInStep::Transfer {
                stage: TransferStage::Expired,
                chats: 0,
                messages: 0,
                downloaded_bytes: 0,
                total_bytes: 0,
                detail: "The message history transfer archive expired.".to_owned(),
            }
        }
        "phone" => {
            canned.number = "555 010 0142";
            SignInStep::Phone { problem: None }
        }
        "phone-error" => {
            canned.number = "555 01";
            canned.local = Some(SignInProblem::PhoneInvalid);
            SignInStep::Phone { problem: None }
        }
        "phone-unknown" => {
            canned.number = "555 010 0142";
            SignInStep::Phone { problem: Some(SignInProblem::PhoneUnknown) }
        }
        "code" => {
            canned.digits = "419";
            code(CodeVia::App, sms, 0, None)
        }
        "code-sms" => code(CodeVia::Sms, Some(CodeVia::Call), 0, None),
        "code-later" => code(CodeVia::App, sms, later(), None),
        "code-wrong" => code(CodeVia::App, sms, 0, Some(SignInProblem::CodeInvalid)),
        "code-expired" => code(CodeVia::App, sms, 0, Some(SignInProblem::CodeExpired)),
        "code-toomany" => code(CodeVia::App, sms, 0, Some(SignInProblem::TooMany { until: later() })),
        "email-setup" => SignInStep::EmailSetup { phone: PHONE.to_owned(), problem: None },
        "email-verify" => SignInStep::EmailVerify { email_pattern: "m***@example.com".to_owned(), length: 6, problem: None },
        "password" => {
            canned.password = "hunter2!";
            password(None)
        }
        "password-wrong" => password(Some(SignInProblem::PasswordInvalid)),
        // The same handoff as `password`: a recovery email does not open a code that removes the password.
        "password-recovery" => password(None),
        "passkey" => SignInStep::Passkey {
            options: String::new(),
            problem: Some(SignInProblem::Other {
                reason: "Passkey sign-in isn't available in tinyclient. A third-party app cannot use Telegram's passkey domain. Use a QR code or a phone number.".to_owned(),
            }),
        },
        "signup" => SignInStep::SignUp {
            phone: PHONE.to_owned(),
            terms: "By signing up for Telegram, you agree not to send spam or scam users.".to_owned(),
            problem: None,
        },
        "tiny-invite" => {
            canned.network = Network::Tiny;
            canned.invite = protocol::pack_join(TINY, "Nf3kQ8xLw2pZ7rT1").unwrap_or_default();
            SignInStep::Invite { server: String::new(), problem: None }
        }
        "tiny-browser" => {
            canned.network = Network::Tiny;
            SignInStep::Browser { server: TINY.to_owned(), provider: "Pocket ID".to_owned(), waiting: true, problem: None, code: String::new() }
        }
        "fluxer" => {
            canned.network = Network::Fluxer;
            SignInStep::Server { problem: None }
        }
        "fluxer-error" => {
            canned.network = Network::Fluxer;
            SignInStep::Server { problem: Some(SignInProblem::Unreachable) }
        }
        "fluxer-browser" => {
            canned.network = Network::Fluxer;
            SignInStep::Browser { server: "https://fluxer.com".to_owned(), provider: String::new(), waiting: true, problem: None, code: "ABCDEF-GHJKMN".to_owned() }
        }
        "fluxer-denied" => {
            canned.network = Network::Fluxer;
            SignInStep::Browser {
                server: "https://fluxer.com".to_owned(),
                provider: String::new(),
                waiting: false,
                problem: Some(SignInProblem::Other { reason: "The sign-in was turned down in the browser.".to_owned() }),
                code: String::new(),
            }
        }
        "failed" => SignInStep::Failed { reason: "Telegram ended this sign-in. Start again to get a new code.".to_owned() },
        "unsupported" => {
            canned.face = Face::Unsupported("This build of tinyclient has no Telegram app id, so it can't sign in to Telegram.".to_owned());
            return Some(canned);
        }
        _ => return None,
    };
    canned.face = Face::Step(step);
    Some(canned)
}
