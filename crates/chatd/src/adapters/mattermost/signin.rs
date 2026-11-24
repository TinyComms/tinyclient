//! Signing in to Mattermost the ordinary way: the server's address, then the user name or email
//! and password, then the code from an authenticator app if the account has one. No browser, no
//! administrator. The server answers with a session token, and that token is all that is kept:
//! the password is held only between the password step and the code step, and is never put in a
//! step, a log or a URL. The session ends when the server says so (30 days idle by default),
//! and the account then asks to sign in again.

use super::api::{Api, Denied, Fault};
use super::model::User;
use super::Saved;
use protocol::{AccountKey, Network, Reach, SignInInput, SignInProblem, SignInStep};
use std::sync::{Arc, Mutex};

/// Keeps a finished session and starts its account.
pub type Adopt = Box<dyn Fn(&str) -> Result<Vec<AccountKey>, String> + Send + Sync>;

struct Flow {
    /// The address as it will be kept, once the first step has accepted it.
    server: String,
    /// The login and password, held only while the code step is on show.
    held: Option<(String, String)>,
    step: SignInStep,
    adopt: Arc<Adopt>,
}

static FLOW: Mutex<Option<Flow>> = Mutex::new(None);

fn current() -> std::sync::MutexGuard<'static, Option<Flow>> {
    FLOW.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

const OVER: &str = "That sign-in is over. Start again.";

/// Begins a sign-in, or with `input` answers the step on show.
pub fn step(input: Option<SignInInput>, adopt: Adopt) -> Result<SignInStep, String> {
    let mut held = current();
    let Some(input) = input else {
        let flow = held.insert(Flow { server: String::new(), held: None, step: SignInStep::Server { problem: None }, adopt: Arc::new(adopt) });
        return Ok(flow.step.clone());
    };
    let Some(flow) = held.as_mut() else {
        return Ok(SignInStep::Failed { reason: OVER.to_owned() });
    };
    let next = flow.answer(input);
    if matches!(next, SignInStep::Done { .. } | SignInStep::Failed { .. }) {
        *held = None;
    } else {
        flow.step = next.clone();
    }
    Ok(next)
}

pub fn cancel() {
    *current() = None;
}

impl Flow {
    fn answer(&mut self, input: SignInInput) -> SignInStep {
        match (&self.step, input) {
            (SignInStep::Server { .. }, SignInInput::Server { url }) => self.server_step(&url),
            (SignInStep::Login { .. }, SignInInput::Login { login, password }) => self.login_step(login.trim(), &password, None),
            (SignInStep::Mfa { .. }, SignInInput::Mfa { code }) => match self.held.clone() {
                Some((login, password)) => self.login_step(&login, &password, Some(code.trim())),
                None => SignInStep::Failed { reason: OVER.to_owned() },
            },
            (SignInStep::Login { .. } | SignInStep::Mfa { .. }, SignInInput::Back) => {
                self.server.clear();
                self.held = None;
                SignInStep::Server { problem: None }
            }
            // Anything else is for a step that is not on show.
            _ => self.step.clone(),
        }
    }

    fn server_step(&mut self, typed: &str) -> SignInStep {
        let again = |problem| SignInStep::Server { problem: Some(problem) };
        let Some(server) = address(typed) else {
            return again(SignInProblem::UrlInvalid);
        };
        match Api::new(&server, "").ping() {
            Ok(()) => {
                self.server = server.clone();
                SignInStep::Login { server, problem: None }
            }
            Err(Fault::Unreachable(_)) => again(SignInProblem::Unreachable),
            Err(_) => again(SignInProblem::UrlInvalid),
        }
    }

    fn login_step(&mut self, login: &str, password: &str, code: Option<&str>) -> SignInStep {
        let login_again = |flow: &Flow, problem: SignInProblem| SignInStep::Login { server: flow.server.clone(), problem: Some(problem) };
        if login.is_empty() || password.is_empty() {
            return login_again(self, SignInProblem::PasswordInvalid);
        }
        let (token, answer) = match Api::new(&self.server, "").login(login, password, code) {
            Ok(done) => done,
            Err(Denied::Mfa) if code.is_some() => return SignInStep::Mfa { server: self.server.clone(), problem: Some(SignInProblem::CodeInvalid) },
            Err(Denied::Mfa) => {
                self.held = Some((login.to_owned(), password.to_owned()));
                return SignInStep::Mfa { server: self.server.clone(), problem: None };
            }
            Err(Denied::Credentials) => {
                self.held = None;
                return login_again(self, SignInProblem::PasswordInvalid);
            }
            Err(Denied::Fault(Fault::Unreachable(_))) => return login_again(self, SignInProblem::Unreachable),
            Err(Denied::Fault(fault)) => return login_again(self, SignInProblem::Other { reason: fault.words().to_owned() }),
        };
        self.held = None;
        let user: User = match serde_json::from_value::<User>(answer) {
            Ok(user) if !user.id.is_empty() => user,
            _ => return login_again(self, SignInProblem::Other { reason: "That address answered, but not like Mattermost.".to_owned() }),
        };
        let saved = Saved { url: self.server.clone(), token, user_id: user.id.clone(), username: user.username.clone(), name: user.display() };
        let Ok(session) = serde_json::to_string(&saved) else {
            return SignInStep::Failed { reason: "The server's answer could not be kept.".to_owned() };
        };
        match (self.adopt)(&session) {
            Ok(_) => SignInStep::Done { account: Some(AccountKey { network: Network::Mattermost, account: saved.account() }) },
            Err(reason) => SignInStep::Failed { reason },
        }
    }
}

/// The server's address as it is kept: `https://host[:port][/path]`, no trailing slash. A host
/// typed with no scheme is `https`. `http` is kept only where the line is private; a token sent in
/// the clear over the open internet is refused.
fn address(typed: &str) -> Option<String> {
    let typed = typed.trim().trim_end_matches('/');
    let full = if typed.contains("://") { typed.to_owned() } else { format!("https://{typed}") };
    let rest = full.strip_prefix("https://").or_else(|| full.strip_prefix("http://"))?;
    if rest.contains(char::is_whitespace) || rest.contains(['@', '?', '#']) {
        return None;
    }
    let authority = rest.split('/').next().unwrap_or_default();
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
        for bad in ["", "   ", "chat example.com", "user:pass@chat.example.com", "chat.example.com?x=1", "ftp://chat.example.com", "chat.example.com:0", "chat.example.com:99999", "-bad.example.com"] {
            assert_eq!(address(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn a_password_over_the_open_internet_in_the_clear_is_refused() {
        assert_eq!(address("http://chat.example.com"), None);
    }
}
