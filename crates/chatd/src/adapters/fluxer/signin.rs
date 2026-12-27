//! Signing in to a Fluxer instance, in the system browser. The user types the instance's address;
//! chatd reads where its parts are, asks it for a sign-in code, and opens the instance's own
//! sign-in page with that code. Whatever the instance wants happens there: a password, a passkey,
//! an authenticator, a captcha, or a company's single sign-on. The page shows the same code as the
//! sheet, and once the user says they match, chatd's next question is answered with a session.
//!
//! This is the way in that Fluxer's own desktop app uses. Fluxer's OAuth2 is not used, and cannot
//! be: its tokens may read who the user is and nothing more. They cannot read or send a message,
//! open the gateway or join a call.
//!
//! No password is asked for here. The session is answered once and kept at once. The code's
//! secret, the session and the page's address are not logged. One sign-in at a time, in memory;
//! closing the sheet takes the code back.

use super::super::tiny::browser::{self, Opener};
use super::api::{discover, escaped, Api, Fault, Site};
use super::{safe_id, Saved};
use crate::hub::Hub;
use e2ee::Zeroizing;
use protocol::{AccountKey, Change, Network, Reach, SignInInput, SignInProblem, SignInStep};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Keeps a finished session and starts its account.
pub type Adopt = Box<dyn Fn(&str) -> Result<Vec<AccountKey>, String> + Send + Sync>;

/// How often the instance is asked whether the user is done. It allows sixty a minute.
const ASK_EVERY: Duration = Duration::from_secs(2);
/// A code lives this long.
const PATIENCE: Duration = Duration::from_secs(5 * 60);
/// A phone's authentication session wants an address to come back to. Fluxer's page never leaves:
/// the session is asked for from here, so this one is never opened.
const NO_CALLBACK: &str = "http://127.0.0.1:9/callback";

const OVER: &str = "That sign-in is over. Start again.";
const TIMED_OUT: &str = "The sign-in in the browser took too long. Try again.";
const DENIED: &str = "The sign-in was turned down in the browser.";
const BAD_PAGE: &str = "The instance has no sign-in page tinyclient can open.";
const NO_THREAD: &str = "tinyclient could not wait for the browser.";
const UNREAD: &str = "Fluxer signed you in, and tinyclient could not read its answer. Try again.";

struct Flow {
    /// So that work that ends after a cancel, or after a new sign-in, is dropped.
    generation: u64,
    hub: Arc<Hub>,
    adopt: Arc<Adopt>,
    open: Opener,
    every: Duration,
    /// The address as it will be kept, once one was accepted.
    server: String,
    step: SignInStep,
    /// The browser is out: its page, and what stops the asking when it is dropped.
    out: Option<(String, Sender<()>)>,
}

static NEXT: AtomicU64 = AtomicU64::new(1);
static FLOW: Mutex<Option<Flow>> = Mutex::new(None);

fn current() -> MutexGuard<'static, Option<Flow>> {
    FLOW.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Begins a sign-in, or with `input` answers the step on show. The lock is never held while the
/// network, the keychain or the browser is asked.
pub fn step(hub: &Arc<Hub>, input: Option<SignInInput>, adopt: Adopt) -> Result<SignInStep, String> {
    step_with(hub, input, adopt, browser::system, ASK_EVERY)
}

fn step_with(hub: &Arc<Hub>, input: Option<SignInInput>, adopt: Adopt, open: impl FnOnce() -> Opener, every: Duration) -> Result<SignInStep, String> {
    let Some(input) = input else {
        let step = SignInStep::Server { problem: None };
        *current() = Some(Flow {
            generation: NEXT.fetch_add(1, Ordering::Relaxed),
            hub: hub.clone(),
            adopt: Arc::new(adopt),
            open: open(),
            every,
            server: String::new(),
            step: step.clone(),
            out: None,
        });
        return Ok(step);
    };
    enum Work {
        Begin { generation: u64, typed: String },
        Again { generation: u64, open: Opener, url: String },
    }
    let work = {
        let mut held = current();
        let Some(flow) = held.as_mut() else {
            return Ok(SignInStep::Failed { reason: OVER.to_owned() });
        };
        match (&flow.step, input) {
            (SignInStep::Server { .. }, SignInInput::Server { url }) => Work::Begin { generation: flow.generation, typed: url },
            (SignInStep::Browser { .. }, SignInInput::OpenBrowser) => match &flow.out {
                Some((url, _)) => Work::Again { generation: flow.generation, open: flow.open.clone(), url: url.clone() },
                None => Work::Begin { generation: flow.generation, typed: flow.server.clone() },
            },
            (SignInStep::Browser { .. }, SignInInput::Back) => {
                flow.out = None;
                // What is still being asked for this one is no longer wanted.
                flow.generation = NEXT.fetch_add(1, Ordering::Relaxed);
                flow.step = SignInStep::Server { problem: None };
                let step = flow.step.clone();
                drop(held);
                browser::close_auth();
                return Ok(step);
            }
            // Anything else is for a step that is not on show.
            _ => return Ok(flow.step.clone()),
        }
    };
    Ok(match work {
        Work::Begin { generation, typed } => begin(generation, &typed),
        Work::Again { generation, open, url } => opened(generation, &open, &url),
    })
}

/// The user closed the sheet. The code is taken back, and nothing is kept.
pub fn cancel() {
    NEXT.fetch_add(1, Ordering::Relaxed);
    if current().take().is_some_and(|flow| flow.out.is_some()) {
        browser::close_auth();
    }
}

/// Puts `step` on show when `generation` is still the sign-in under way, and answers it.
fn show(generation: u64, step: SignInStep) -> SignInStep {
    let mut held = current();
    let Some(flow) = held.as_mut().filter(|flow| flow.generation == generation) else {
        return SignInStep::Failed { reason: OVER.to_owned() };
    };
    if matches!(step, SignInStep::Done { .. } | SignInStep::Failed { .. }) {
        *held = None;
    } else {
        flow.step = step.clone();
    }
    step
}

/// A handoff the instance started: the code both sides show, and the secret that asks after it.
struct Handoff {
    code: String,
    secret: Zeroizing<String>,
}

/// Asks the instance where it is and for a code, then opens its page.
fn begin(generation: u64, typed: &str) -> SignInStep {
    // The first try is answered on the address; a try again, on the browser's step.
    let stay = |problem: SignInProblem| {
        let retrying = current().as_ref().map(|flow| flow.step.clone());
        let step = match retrying {
            Some(SignInStep::Browser { server, provider, .. }) => SignInStep::Browser { server, provider, waiting: false, problem: Some(problem), code: String::new() },
            _ => SignInStep::Server { problem: Some(problem) },
        };
        show(generation, step)
    };
    let Some(server) = address(typed) else {
        return stay(SignInProblem::UrlInvalid);
    };
    let problem = |fault: Fault| match fault {
        Fault::Unreachable(_) => SignInProblem::Unreachable,
        fault => SignInProblem::Other { reason: fault.words().to_owned() },
    };
    let site = match discover(&server) {
        Ok(site) => site,
        Err(fault) => return stay(problem(fault)),
    };
    let handoff = match initiate(&site) {
        Ok(handoff) => handoff,
        Err(fault) => return stay(problem(fault)),
    };
    let url = page(&site, &handoff.code);
    if !browser::web_link(&url) {
        return stay(SignInProblem::Other { reason: BAD_PAGE.to_owned() });
    }
    let provider = if site.sso_enforced && !site.sso_name.is_empty() { site.sso_name.clone() } else { Network::Fluxer.label().to_owned() };
    let (stop, stopped) = channel();
    let (open, code) = {
        let mut held = current();
        let Some(flow) = held.as_mut().filter(|flow| flow.generation == generation) else {
            return SignInStep::Failed { reason: OVER.to_owned() };
        };
        let code = handoff.code.clone();
        let wait = Wait {
            generation,
            hub: flow.hub.clone(),
            adopt: flow.adopt.clone(),
            every: flow.every,
            server: server.clone(),
            provider: provider.clone(),
            api: Api::new(&site, ""),
            site,
            handoff,
        };
        if std::thread::Builder::new().name("fluxer-signin".into()).spawn(move || wait.run(&stopped)).is_err() {
            drop(held);
            return stay(SignInProblem::Other { reason: NO_THREAD.to_owned() });
        }
        flow.server = server.clone();
        flow.out = Some((url.clone(), stop));
        flow.step = SignInStep::Browser { server, provider, waiting: true, problem: None, code: code.clone() };
        (flow.open.clone(), code)
    };
    debug_assert!(!code.is_empty());
    opened(generation, &open, &url)
}

/// Opens the page, and answers the step on show: by now it may be done already.
fn opened(generation: u64, open: &Opener, url: &str) -> SignInStep {
    browser::set_callback(NO_CALLBACK);
    let trouble = open(url).err();
    let mut held = current();
    let Some(flow) = held.as_mut().filter(|flow| flow.generation == generation) else {
        return SignInStep::Failed { reason: OVER.to_owned() };
    };
    if let (Some(reason), SignInStep::Browser { waiting: true, problem, .. }) = (trouble, &mut flow.step) {
        *problem = Some(SignInProblem::Other { reason });
    }
    flow.step.clone()
}

fn initiate(site: &Site) -> Result<Handoff, Fault> {
    let answer = Api::new(site, "").post("/auth/handoff/initiate", &json!({}))?;
    let text = |name: &str| answer[name].as_str().filter(|text| !text.is_empty() && text.len() <= 512);
    let plain = |code: &&str| code.len() <= 32 && code.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-');
    match (text("code").filter(plain), text("poll_secret")) {
        (Some(code), Some(secret)) => Ok(Handoff { code: code.to_owned(), secret: Zeroizing::new(secret.to_owned()) }),
        _ => Err(Fault::said("This Fluxer instance is too old for tinyclient to sign in to.")),
    }
}

/// The instance's sign-in page, for one code.
fn page(site: &Site, code: &str) -> String {
    let sso = if site.sso_enforced { "&sso=1" } else { "" };
    format!("{}/login?handoff=1&code={code}&api={}{sso}", site.webapp, escaped(&site.web_api))
}

/// One wait for the user to be done in the browser, on a thread of its own.
struct Wait {
    generation: u64,
    hub: Arc<Hub>,
    adopt: Arc<Adopt>,
    every: Duration,
    server: String,
    provider: String,
    api: Api,
    site: Site,
    handoff: Handoff,
}

impl Wait {
    fn run(self, stopped: &Receiver<()>) {
        let Some(step) = self.wait(stopped) else {
            // The sheet was closed, or the user went back: the code must not outlive it.
            let _ = self.api.call("DELETE", &self.path(""), Some(&self.secret()));
            return;
        };
        browser::close_auth();
        let step = {
            let mut held = current();
            let Some(flow) = held.as_mut().filter(|flow| flow.generation == self.generation) else {
                return;
            };
            flow.out = None;
            drop(held);
            show(self.generation, step)
        };
        self.hub.changed(Change::SignIn { network: Network::Fluxer, step });
    }

    fn path(&self, end: &str) -> String {
        format!("/auth/handoff/{}{end}", self.handoff.code)
    }

    fn secret(&self) -> Value {
        json!({"poll_secret": self.handoff.secret.as_str()})
    }

    /// Asks until there is an answer. `None` when the sign-in was dropped meanwhile.
    fn wait(&self, stopped: &Receiver<()>) -> Option<SignInStep> {
        let over = |problem: SignInProblem| {
            Some(SignInStep::Browser { server: self.server.clone(), provider: self.provider.clone(), waiting: false, problem: Some(problem), code: String::new() })
        };
        let words = |reason: &str| SignInProblem::Other { reason: reason.to_owned() };
        let began = Instant::now();
        loop {
            match stopped.recv_timeout(self.every) {
                Err(RecvTimeoutError::Timeout) => {}
                _ => return None,
            }
            let answer = match self.api.post(&self.path("/status"), &self.secret()) {
                Ok(answer) => answer,
                // The line may be back before the code runs out.
                Err(Fault::Unreachable(_)) if began.elapsed() < PATIENCE => continue,
                Err(Fault::Refused { status: 429 | 500..=599, .. }) if began.elapsed() < PATIENCE => continue,
                Err(Fault::Unreachable(_)) => return over(SignInProblem::Unreachable),
                Err(fault) => return over(words(fault.words())),
            };
            match answer["status"].as_str().unwrap_or_default() {
                "completed" => return self.keep(&answer),
                "denied" => return over(words(DENIED)),
                "expired" => return over(words(TIMED_OUT)),
                _ if began.elapsed() >= PATIENCE => return over(words(TIMED_OUT)),
                _ => {}
            }
        }
    }

    /// The session, which the instance answers once.
    fn keep(&self, answer: &Value) -> Option<SignInStep> {
        let token = Zeroizing::new(answer["token"].as_str().unwrap_or_default().to_owned());
        if token.is_empty() || token.chars().any(|c| c.is_control() || c.is_whitespace()) {
            return Some(SignInStep::Failed { reason: UNREAD.to_owned() });
        }
        let api = Api::new(&self.site, &token);
        if !current().as_ref().is_some_and(|flow| flow.generation == self.generation) {
            // Closed while the answer was on its way: the session nobody will use is ended.
            let _ = api.post("/auth/logout", &json!({}));
            return None;
        }
        let user = &answer["user"];
        let id = answer["user_id"].as_str().or_else(|| user["id"].as_str()).unwrap_or_default();
        if !safe_id(id) {
            let _ = api.post("/auth/logout", &json!({}));
            return Some(SignInStep::Failed { reason: UNREAD.to_owned() });
        }
        let text = |name: &str| user[name].as_str().unwrap_or_default().to_owned();
        let saved = Saved { url: self.server.clone(), token: token.to_string(), user_id: id.to_owned(), username: text("username"), name: text("global_name") };
        let account = saved.account();
        let kept = serde_json::to_string(&saved).map(Zeroizing::new).map_err(|_| UNREAD.to_owned()).and_then(|session| (self.adopt)(&session));
        Some(match kept {
            Ok(_) => SignInStep::Done { account: Some(AccountKey { network: Network::Fluxer, account }) },
            Err(reason) => SignInStep::Failed { reason },
        })
    }
}

/// The instance's address as it is kept: `https://host[:port][/path]`, no trailing slash. A host
/// typed with no scheme is `https`. `http` is kept only where the line is private: a session sent
/// in the clear over the open internet is refused.
pub(super) fn address(typed: &str) -> Option<String> {
    let typed = typed.trim().trim_end_matches('/');
    let full = if typed.contains("://") { typed.to_owned() } else { format!("https://{typed}") };
    let (scheme, rest) = full.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    if !matches!(scheme.as_str(), "https" | "http") || rest.chars().any(|c| c.is_whitespace() || c.is_control() || matches!(c, '@' | '?' | '#' | '\\' | '"')) {
        return None;
    }
    let (authority, path) = match rest.split_once('/') {
        Some((authority, path)) => (authority.to_ascii_lowercase(), format!("/{path}")),
        None => (rest.to_ascii_lowercase(), String::new()),
    };
    if path.split('/').any(|part| part == "." || part == "..") {
        return None;
    }
    let (host, port) = authority.rsplit_once(':').map_or((authority.as_str(), None), |(host, port)| (host, Some(port)));
    let host_ok = !host.is_empty() && !host.starts_with(['.', '-']) && host.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-');
    let port_ok = port.is_none_or(|port| port.parse::<u16>().is_ok_and(|port| port > 0));
    let full = format!("{scheme}://{authority}{path}");
    let clear = scheme == "http" && protocol::reach(&full) == Reach::Open;
    (host_ok && port_ok && !clear).then_some(full)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_typed_address_becomes_one_the_instance_can_be_asked_at() {
        assert_eq!(address("chat.example.com").as_deref(), Some("https://chat.example.com"));
        assert_eq!(address("  HTTPS://Chat.Example.com/  ").as_deref(), Some("https://chat.example.com"));
        assert_eq!(address("chat.example.com:8443/fluxer").as_deref(), Some("https://chat.example.com:8443/fluxer"));
        assert_eq!(address("http://192.168.1.20:8080").as_deref(), Some("http://192.168.1.20:8080"));
        for bad in ["", "   ", "http://chat.example.com", "ftp://chat.example.com", "user:pass@chat.example.com", "chat.example.com?x=1", "chat.example.com/a/../b", "chat example.com", "chat.example.com:0", "-chat.example.com"] {
            assert_eq!(address(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn the_page_carries_the_code_and_the_api_its_own_web_app_uses() {
        let mut site = Site { webapp: "https://chat.example.com".into(), web_api: "https://chat.example.com:8443".into(), ..Site::default() };
        assert_eq!(page(&site, "ABCDEF-GHJKMN"), "https://chat.example.com/login?handoff=1&code=ABCDEF-GHJKMN&api=https%3A%2F%2Fchat.example.com%3A8443");
        site.sso_enforced = true;
        assert!(page(&site, "ABCDEF-GHJKMN").ends_with("&sso=1"), "the company's page opens at once");
    }
}
