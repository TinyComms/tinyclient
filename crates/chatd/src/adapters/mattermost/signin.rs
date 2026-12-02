//! Signing in to Mattermost the ordinary way: the server's address, then the user name or email
//! and password, then the code from an authenticator app if the account has one. No browser, no
//! administrator. The server answers with a session token, and that token is all that is kept:
//! the password is held only between the password step and the code step, and is never put in a
//! step, a log or a URL. The session ends when the server says so (30 days idle by default),
//! and the account then asks to sign in again.

use super::api::{Api, Denied, Fault};
use super::model::User;
use super::{safe_id, Saved};
use e2ee::Zeroizing;
use protocol::{AccountKey, Network, Reach, SignInInput, SignInProblem, SignInStep};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// Keeps a finished session and starts its account.
pub type Adopt = Box<dyn Fn(&str) -> Result<Vec<AccountKey>, String> + Send + Sync>;

struct Flow {
    /// Generation tag so a concurrent cancel or new sign-in invalidates any in-flight I/O.
    generation: u64,
    /// The address as it will be kept, once the first step has accepted it.
    server: String,
    /// The login and zeroized password, held only while the code step is on show.
    held: Option<(String, Zeroizing<String>)>,
    step: SignInStep,
    adopt: Arc<Adopt>,
}

static NEXT_GEN: AtomicU64 = AtomicU64::new(1);
static FLOW: Mutex<Option<Flow>> = Mutex::new(None);

fn current() -> std::sync::MutexGuard<'static, Option<Flow>> {
    FLOW.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

const OVER: &str = "That sign-in is over. Start again.";

/// Begins a sign-in, or with `input` answers the step on show.
/// `FLOW` is never held across network I/O or keychain adoption.
pub fn step(input: Option<SignInInput>, adopt: Adopt) -> Result<SignInStep, String> {
    let Some(input) = input else {
        let generation = NEXT_GEN.fetch_add(1, Ordering::Relaxed);
        let step = SignInStep::Server { problem: None };
        let mut held = current();
        *held = Some(Flow { generation, server: String::new(), held: None, step: step.clone(), adopt: Arc::new(adopt) });
        return Ok(step);
    };

    enum Work {
        Done(SignInStep),
        Server { generation: u64, typed: String },
        Login { generation: u64, server: String, login: String, password: Zeroizing<String>, code: Option<String>, adopt: Arc<Adopt> },
    }

    let work = {
        let mut guard = current();
        let Some(flow) = guard.as_mut() else {
            return Ok(SignInStep::Failed { reason: OVER.to_owned() });
        };
        match (&flow.step, input) {
            (SignInStep::Server { .. }, SignInInput::Server { url }) => Work::Server { generation: flow.generation, typed: url },
            (SignInStep::Login { .. }, SignInInput::Login { login, password }) => {
                flow.held = None;
                Work::Login {
                    generation: flow.generation,
                    server: flow.server.clone(),
                    login: login.trim().to_owned(),
                    password: Zeroizing::new(password),
                    code: None,
                    adopt: flow.adopt.clone(),
                }
            }
            (SignInStep::Mfa { .. }, SignInInput::Mfa { code }) => match flow.held.take() {
                Some((login, password)) => Work::Login {
                    generation: flow.generation,
                    server: flow.server.clone(),
                    login,
                    password,
                    code: Some(code.trim().to_owned()),
                    adopt: flow.adopt.clone(),
                },
                None => {
                    *guard = None;
                    Work::Done(SignInStep::Failed { reason: OVER.to_owned() })
                }
            },
            (SignInStep::Login { .. } | SignInStep::Mfa { .. }, SignInInput::Back) => {
                flow.server.clear();
                flow.held = None;
                let next = SignInStep::Server { problem: None };
                flow.step = next.clone();
                Work::Done(next)
            }
            // Anything else is for a step that is not on show.
            _ => Work::Done(flow.step.clone()),
        }
    };

    match work {
        Work::Done(step) => Ok(step),
        Work::Server { generation, typed } => Ok(run_server_step(generation, &typed)),
        Work::Login { generation, server, login, password, code, adopt } => Ok(run_login_step(generation, server, login, password, code, adopt)),
    }
}

pub fn cancel() {
    NEXT_GEN.fetch_add(1, Ordering::Relaxed);
    *current() = None;
}

fn run_server_step(generation: u64, typed: &str) -> SignInStep {
    let again = |problem| SignInStep::Server { problem: Some(problem) };
    let outcome = match address(typed) {
        None => Err(again(SignInProblem::UrlInvalid)),
        Some(server) => match Api::new(&server, "").ping() {
            Ok(()) => Ok(server),
            Err(Fault::Unreachable(_)) => Err(again(SignInProblem::Unreachable)),
            Err(_) => Err(again(SignInProblem::UrlInvalid)),
        },
    };
    let mut guard = current();
    let Some(flow) = guard.as_mut().filter(|flow| flow.generation == generation) else {
        return SignInStep::Failed { reason: OVER.to_owned() };
    };
    let next = match outcome {
        Ok(server) => {
            flow.server = server.clone();
            flow.held = None;
            SignInStep::Login { server, problem: None }
        }
        Err(step) => step,
    };
    flow.step = next.clone();
    next
}

fn run_login_step(generation: u64, server: String, login: String, password: Zeroizing<String>, code: Option<String>, adopt: Arc<Adopt>) -> SignInStep {
    let login_again = |problem: SignInProblem| SignInStep::Login { server: server.clone(), problem: Some(problem) };
    let finish_step = |step: SignInStep, keep_held: Option<(String, Zeroizing<String>)>| -> SignInStep {
        let mut guard = current();
        let Some(flow) = guard.as_mut().filter(|flow| flow.generation == generation) else {
            return SignInStep::Failed { reason: OVER.to_owned() };
        };
        flow.held = keep_held;
        if matches!(step, SignInStep::Done { .. } | SignInStep::Failed { .. }) {
            *guard = None;
        } else {
            flow.step = step.clone();
        }
        step
    };

    if login.is_empty() || password.is_empty() {
        return finish_step(login_again(SignInProblem::PasswordInvalid), None);
    }
    let result = Api::new(&server, "").login(&login, &password, code.as_deref());
    let (token, answer) = match result {
        Ok(done) => {
            // Password is no longer needed; zeroize it immediately.
            drop(password);
            done
        }
        Err(Denied::Mfa) if code.is_some() => {
            return finish_step(SignInStep::Mfa { server: server.clone(), problem: Some(SignInProblem::CodeInvalid) }, Some((login, password)));
        }
        Err(Denied::Mfa) => {
            return finish_step(SignInStep::Mfa { server: server.clone(), problem: None }, Some((login, password)));
        }
        Err(Denied::Credentials) => {
            drop(password);
            return finish_step(login_again(SignInProblem::PasswordInvalid), None);
        }
        Err(Denied::Fault(Fault::Unreachable(_))) => {
            drop(password);
            return finish_step(login_again(SignInProblem::Unreachable), None);
        }
        Err(Denied::Fault(fault)) => {
            drop(password);
            return finish_step(login_again(SignInProblem::Other { reason: fault.words().to_owned() }), None);
        }
    };
    let user: User = match serde_json::from_value::<User>(answer) {
        Ok(user) if safe_id(&user.id) => user,
        _ => return finish_step(login_again(SignInProblem::Other { reason: "That address answered, but not like Mattermost.".to_owned() }), None),
    };
    let saved = Saved { url: server, token, user_id: user.id.clone(), username: user.username.clone(), name: user.display() };
    let Ok(session) = serde_json::to_string(&saved).map(Zeroizing::new) else {
        return finish_step(SignInStep::Failed { reason: "The server's answer could not be kept.".to_owned() }, None);
    };
    // Ensure the sign-in wasn't cancelled while the login request was in flight before touching the keychain.
    {
        let guard = current();
        if !guard.as_ref().is_some_and(|flow| flow.generation == generation) {
            return SignInStep::Failed { reason: OVER.to_owned() };
        }
    }
    // Adopt outside the `FLOW` lock so keychain I/O cannot block cancellation or other requests.
    let adopted = (adopt)(&session);
    let step = match adopted {
        Ok(_) => SignInStep::Done { account: Some(AccountKey { network: Network::Mattermost, account: saved.account() }) },
        Err(reason) => SignInStep::Failed { reason },
    };
    let mut guard = current();
    if guard.as_ref().is_some_and(|flow| flow.generation == generation) {
        *guard = None;
    }
    step
}

/// The server's address as it is kept: `https://host[:port][/path]`, no trailing slash. A host
/// typed with no scheme is `https`. `http` is kept only where the line is private; a token sent in
/// the clear over the open internet is refused.
pub(super) fn address(typed: &str) -> Option<String> {
    let typed = typed.trim().trim_end_matches('/');
    let full = if typed.contains("://") { typed.to_owned() } else { format!("https://{typed}") };
    let rest = full.strip_prefix("https://").or_else(|| full.strip_prefix("http://"))?;
    if rest.contains(char::is_whitespace) || rest.contains(|c: char| c.is_control() || matches!(c, '@' | '?' | '#' | '\\')) {
        return None;
    }
    let (authority, path) = match rest.split_once('/') {
        Some((authority, path)) => (authority, path),
        None => (rest, ""),
    };
    if path.split('/').any(|seg| seg == "." || seg == "..") {
        return None;
    }
    let (host, port) = authority.rsplit_once(':').map_or((authority, None), |(host, port)| (host, Some(port)));
    let host_ok = !host.is_empty() && host.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-') && !host.starts_with(['.', '-']);
    let port_ok = port.is_none_or(|port| port.parse::<u16>().is_ok_and(|port| port > 0));
    // `[::1]` and the like are not typed for a server; `reach` would take them, but nothing here
    // does.
    if !host_ok || !port_ok || (full.starts_with("http://") && protocol::reach(&full) == Reach::Open) {
        return None;
    }
    Some(full)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_typed_address_becomes_one_the_server_can_be_asked_at() {
        assert_eq!(address("chat.example.com").as_deref(), Some("https://chat.example.com"));
        assert_eq!(address("  https://chat.example.com/  ").as_deref(), Some("https://chat.example.com"));
        assert_eq!(address("chat.example.com:8065/team").as_deref(), Some("https://chat.example.com:8065/team"));
        assert_eq!(address("http://127.0.0.1:8065").as_deref(), Some("http://127.0.0.1:8065"));
        assert_eq!(address("http://192.168.1.20:8065").as_deref(), Some("http://192.168.1.20:8065"));
    }

    #[test]
    fn what_cannot_be_an_address_is_refused() {
        for bad in [
            "",
            "   ",
            "chat example.com",
            "user:pass@chat.example.com",
            "chat.example.com?x=1",
            "chat.example.com#frag",
            "chat.example.com\\path",
            "chat.example.com/a/../b",
            "chat.example.com/a\r\nb",
            "ftp://chat.example.com",
            "chat.example.com:0",
            "chat.example.com:99999",
            "-bad.example.com",
        ] {
            assert_eq!(address(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn a_password_over_the_open_internet_in_the_clear_is_refused() {
        assert_eq!(address("http://chat.example.com"), None);
    }

    #[test]
    fn mfa_fault_clears_held_password() {
        // Bind and drop a listener so any login attempt fails with Unreachable.
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = closed.local_addr().unwrap().port();
        drop(closed);
        let server = format!("http://127.0.0.1:{port}");
        let generation = NEXT_GEN.fetch_add(1, Ordering::Relaxed);
        {
            let mut guard = current();
            *guard = Some(Flow {
                generation,
                server: server.clone(),
                held: Some(("sam".to_owned(), Zeroizing::new("secret-pw".to_owned()))),
                step: SignInStep::Mfa { server: server.clone(), problem: None },
                adopt: Arc::new(Box::new(|_| Ok(Vec::new()))),
            });
        }
        let next = step(Some(SignInInput::Mfa { code: "123456".to_owned() }), Box::new(|_| Ok(Vec::new()))).unwrap();
        assert!(matches!(next, SignInStep::Login { problem: Some(SignInProblem::Unreachable), .. }));
        let guard = current();
        assert!(guard.as_ref().is_some_and(|flow| flow.held.is_none()), "held password must be cleared on MFA fault");
        drop(guard);
        cancel();
    }
}
