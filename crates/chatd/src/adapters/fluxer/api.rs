//! One Fluxer instance: where its parts are, and its REST API (v1).
//!
//! Every instance says where its API, gateway and media live in a discovery document
//! (`/.well-known/fluxer`), so no Fluxer address is written here but the public instance's old
//! names. The session token goes in an `Authorization` header to the API and nowhere else: not in
//! a URL, not in a log line, and not to the media servers. A redirect is a failure, so the token
//! cannot follow a 3xx to another host.

use super::super::net;
use super::super::{Failure, Refusal};
use serde_json::Value;
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(30);
/// The most an answer may be. A hundred messages with their embeds are well under this.
const BODY_MAX: u64 = 16 * 1024 * 1024;
/// The most a discovery document may be: the same cap Fluxer's own client has.
const DISCOVERY_MAX: u64 = 1024 * 1024;
/// A rate limit no longer than this is waited out once; a longer one is said.
const WAIT_OUT: Duration = Duration::from_secs(3);
const MIB: u64 = 1024 * 1024;

/// What the optional parts of Fluxer's API need to hear a client knows about. Without
/// `channel_threads`, threads and forums do not exist for the account.
pub(super) const FEATURES: &str = "view_channel_members_permission,channel_threads,stage_channels,polls";

/// Why a request failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Fault {
    /// The instance does not accept the token (any more). Asking again cannot help, and Fluxer
    /// counts refused tokens against the address they come from.
    SignedOut,
    /// The instance could not be reached at all, in words.
    Unreachable(String),
    /// It answered, and the answer was no: its own code, and words for the user.
    Refused { status: u16, code: String, words: String },
}

impl Fault {
    pub(super) fn words(&self) -> &str {
        match self {
            Fault::SignedOut => SESSION_OVER,
            Fault::Unreachable(words) | Fault::Refused { words, .. } => words,
        }
    }

    pub(super) fn said(words: &str) -> Fault {
        Fault::Refused { status: 0, code: String::new(), words: words.to_owned() }
    }

    pub(super) fn code(&self) -> &str {
        match self {
            Fault::Refused { code, .. } => code,
            _ => "",
        }
    }
}

pub(super) const SESSION_OVER: &str = "Your Fluxer session has ended. Sign in again.";

impl From<Fault> for Failure {
    fn from(fault: Fault) -> Failure {
        match fault {
            Fault::SignedOut => Failure::SignedOut(SESSION_OVER.to_owned()),
            Fault::Unreachable(words) | Fault::Refused { words, .. } => Failure::Dropped(words),
        }
    }
}

impl From<Fault> for Refusal {
    fn from(fault: Fault) -> Refusal {
        Refusal::Refused(fault.words().to_owned())
    }
}

impl From<rusqlite::Error> for Fault {
    fn from(err: rusqlite::Error) -> Fault {
        Fault::said(&format!("tinyclient could not keep that: {err}"))
    }
}

/// Where one instance's parts are, and what it allows. Addresses have no trailing slash.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Site {
    /// The REST API, without its version.
    pub api: String,
    /// The origin of the API the instance's own web app uses. The sign-in page compares it with
    /// its own, so it can differ from `api`: the public instance gives other clients another one.
    pub web_api: String,
    pub gateway: String,
    pub media: String,
    pub static_cdn: String,
    pub webapp: String,
    /// What an invite's link starts with.
    pub invite: String,
    /// `name#1234` tells two people of one name apart here. Off, every tag is `0000`.
    pub tags: bool,
    pub voice: bool,
    /// Every account has a conversation with itself, for notes.
    pub notes: bool,
    /// Custom emoji go in any server without paying.
    pub global_emoji: bool,
    /// Single sign-on is the only way in, so its page is opened at once.
    pub sso_enforced: bool,
    /// What the instance calls its single sign-on.
    pub sso_name: String,
    pub text_limit: u32,
    pub max_file: u64,
    pub max_files: u32,
    /// The same for an account that pays, where the instance has such a thing.
    pub premium_text_limit: u32,
    pub premium_max_file: u64,
}

/// `https://host[:port]` of an address.
pub(super) fn origin(url: &str) -> Option<&str> {
    let start = url.find("://")? + 3;
    let end = url[start..].find(['/', '?', '#']).map_or(url.len(), |end| start + end);
    (end > start).then_some(&url[..end])
}

/// An address the instance gave, if it may be used: over TLS, or on a private line when the
/// instance itself was reached that way. No user part, no fragment, nothing that is not a URL.
fn endpoint(given: &Value, schemes: [&str; 2]) -> Option<String> {
    let url = given.as_str()?.trim().trim_end_matches('/');
    if url.len() > 2048 || url.chars().any(|c| c.is_whitespace() || c.is_control() || matches!(c, '@' | '#' | '\\' | '"')) {
        return None;
    }
    let [secure, clear] = schemes;
    let ok = match url.strip_prefix(secure) {
        Some(rest) => !rest.is_empty(),
        None => url.strip_prefix(clear).is_some_and(|rest| protocol::reach(&format!("http://{rest}")) != protocol::Reach::Open),
    };
    ok.then(|| url.to_owned())
}

impl Site {
    /// Reads a discovery document that `served` (an origin) answered with. The API must be on the
    /// address that was asked, so an instance cannot send a session to somebody else's; and of the
    /// two it may name, the one for other clients comes first.
    fn read(served: &str, document: &Value) -> Option<Site> {
        // An instance reached over TLS cannot send anybody to an address without it.
        let secure = served.starts_with("https://");
        let web = ["https://", if secure { "https://" } else { "http://" }];
        let socket = ["wss://", if secure { "wss://" } else { "ws://" }];
        let ends = &document["endpoints"];
        let own = |name: &str| endpoint(&ends[name], web).filter(|url| origin(url) == Some(served));
        let api = own("api_public").or_else(|| own("api"))?;
        let web_api = endpoint(&ends["api"], web).unwrap_or_else(|| api.clone());
        let gateway = endpoint(&ends["gateway"], socket)?;
        // The two that only show things may be missing, and then nothing is shown from them.
        let shown = |name: &str| endpoint(&ends[name], web).unwrap_or_default();
        let features = &document["features"];
        let sso = &document["sso"];
        let on = |value: &Value| value.as_bool().unwrap_or(false);
        let hosted = !on(&features["self_hosted"]);
        let rule = |id: &str, name: &str| {
            let rules = document["limits"]["rules"].as_array()?;
            rules.iter().find(|rule| rule["id"] == id)?["overrides"][name].as_u64().filter(|limit| *limit > 0)
        };
        let max_file = rule("default", "max_attachment_file_size").unwrap_or(if hosted { 25 * MIB } else { 500 * MIB });
        let text = rule("default", "max_message_length").unwrap_or(if hosted { 2000 } else { 4000 });
        let short = |limit: u64| u32::try_from(limit).unwrap_or(u32::MAX);
        Some(Site {
            web_api: origin(&web_api)?.to_owned(),
            api,
            gateway,
            media: shown("media"),
            static_cdn: shown("static_cdn"),
            webapp: endpoint(&ends["webapp"], web).unwrap_or_else(|| served.to_owned()),
            invite: shown("invite"),
            tags: features["tag_style"] != "none",
            voice: on(&features["voice_enabled"]),
            notes: on(&document["community"]["personal_notes_enabled"]),
            global_emoji: !hosted || rule("default", "feature_global_expressions").is_some(),
            sso_enforced: on(&sso["enabled"]) && on(&sso["enforced"]),
            sso_name: sso["display_name"].as_str().unwrap_or_default().chars().take(60).collect(),
            text_limit: short(text),
            max_file,
            max_files: short(rule("default", "max_attachments_per_message").unwrap_or(10)).min(10),
            premium_text_limit: short(rule("premium", "max_message_length").unwrap_or(text).max(text)),
            premium_max_file: rule("premium", "max_attachment_file_size").unwrap_or(max_file).max(max_file),
        })
    }

    /// Whether `url` is under one of the addresses this instance named, with nothing in its path
    /// that could climb out of it.
    pub(super) fn holds(&self, url: &str) -> bool {
        [&self.api, &self.media, &self.static_cdn].into_iter().any(|base| under(base, url))
    }

    /// Whether the session may go with a request for `url`: only to the API.
    pub(super) fn wants_session(&self, url: &str) -> bool {
        under(&self.api, url)
    }
}

/// Whether `url` is `base` or a path below it. A lookalike host (`base.evil.net`), another host
/// behind a user part (`base@evil.net`) and a path that climbs are not.
pub(super) fn under(base: &str, url: &str) -> bool {
    if base.is_empty() || url.chars().any(|c| c.is_control() || c.is_whitespace() || matches!(c, '\\' | '#')) {
        return false;
    }
    let Some(rest) = url.strip_prefix(base).and_then(|rest| rest.strip_prefix('/')) else {
        return false;
    };
    let path = rest.split('?').next().unwrap_or_default().to_ascii_lowercase();
    let path = path.replace("%2e", ".").replace("%2f", "/").replace("%5c", "/");
    !path.split('/').any(|part| matches!(part, "." | ".."))
}

fn agent() -> ureq::Agent {
    net::apply_proxy(ureq::Agent::config_builder())
        // The system's certificate store: an instance inside a company may have its own authority.
        .tls_config(crate::tls::config())
        .timeout_global(Some(TIMEOUT))
        .http_status_as_error(false)
        .max_redirects(0)
        .max_redirects_will_error(false)
        .user_agent("tinyclient")
        .build()
        .into()
}

/// The public instance under names it had before: they answer with a redirect, which is not
/// followed. Any other instance is asked as it was typed.
fn renamed(server: &str) -> &str {
    match server {
        "https://fluxer.app" | "https://www.fluxer.app" | "https://web.fluxer.app" | "https://www.fluxer.com" => "https://fluxer.com",
        other => other,
    }
}

/// Asks an address where its parts are. `server` is as [`super::signin::address`] keeps it.
pub(super) fn discover(server: &str) -> Result<Site, Fault> {
    let server = renamed(server);
    let served = origin(server).ok_or_else(|| Fault::said(NOT_FLUXER))?;
    let mut places = vec![served.to_owned()];
    if server != served {
        places.push(server.to_owned());
    }
    places.push(format!("{served}/api"));
    let agent = agent();
    let mut reached = false;
    let mut why = String::new();
    for place in places {
        match agent.get(format!("{place}/.well-known/fluxer")).call() {
            Ok(mut answer) => {
                reached = true;
                if answer.status().as_u16() != 200 {
                    continue;
                }
                let document: Value = answer.body_mut().with_config().limit(DISCOVERY_MAX).read_json().unwrap_or(Value::Null);
                if let Some(site) = Site::read(served, &document) {
                    return Ok(site);
                }
            }
            Err(err) => why = unreachable(&err),
        }
    }
    Err(if reached { Fault::said(NOT_FLUXER) } else { Fault::Unreachable(why) })
}

pub(super) const NOT_FLUXER: &str = "That address does not answer like a Fluxer instance.";

pub(super) struct Api {
    agent: ureq::Agent,
    /// `https://host/api/v1`.
    base: String,
    /// Empty before a sign-in is done.
    token: String,
}

impl Api {
    pub(super) fn new(site: &Site, token: &str) -> Api {
        Api { agent: agent(), base: format!("{}/v1", site.api), token: token.to_owned() }
    }

    pub(super) fn base(&self) -> &str {
        &self.base
    }

    pub(super) fn token(&self) -> &str {
        &self.token
    }

    pub(super) fn post(&self, path: &str, body: &Value) -> Result<Value, Fault> {
        self.call("POST", path, Some(body))
    }

    /// One request. A short rate limit is waited out once, which is safe for every request here: a
    /// request that was turned away for its rate did nothing.
    pub(super) fn call(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Value, Fault> {
        match self.once(method, path, body) {
            Err((_, Some(wait))) if wait <= WAIT_OUT => {
                std::thread::sleep(wait);
                self.once(method, path, body).map_err(|(fault, _)| fault)
            }
            done => done.map_err(|(fault, _)| fault),
        }
    }

    fn once(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Value, (Fault, Option<Duration>)> {
        let mut request = ureq::http::Request::builder().method(method).uri(format!("{}{path}", self.base)).header("X-Fluxer-Features", FEATURES);
        if !self.token.is_empty() {
            request = request.header("Authorization", &self.token);
        }
        let sent = match body {
            Some(body) => {
                let request = request.header("Content-Type", "application/json").body(body.to_string());
                request.map_err(ureq::Error::from).and_then(|request| self.agent.run(request))
            }
            // An empty body has a length. None at all goes in chunks, which some proxies refuse.
            None if method != "GET" && method != "DELETE" => request.body(String::new()).map_err(ureq::Error::from).and_then(|request| self.agent.run(request)),
            None => request.body(()).map_err(ureq::Error::from).and_then(|request| self.agent.run(request)),
        };
        let mut answer = sent.map_err(|err| (Fault::Unreachable(unreachable(&err)), None))?;
        let status = answer.status().as_u16();
        let read = answer.body_mut().with_config().limit(BODY_MAX).read_to_string();
        let text = match (status, read) {
            (200..=299, Err(err)) => return Err((Fault::Unreachable(unreachable(&err)), None)),
            (_, read) => read.unwrap_or_default(),
        };
        judge(status, &text)
    }
}

/// What an answer means. Its body is never logged: it can hold a session.
pub(super) fn judge(status: u16, text: &str) -> Result<Value, (Fault, Option<Duration>)> {
    let body: Value = serde_json::from_str(text).unwrap_or(Value::Null);
    if (200..=299).contains(&status) {
        return if body.is_null() && !text.trim().is_empty() { Err((Fault::said("Fluxer answered something tinyclient does not read."), None)) } else { Ok(body) };
    }
    if status == 401 {
        return Err((Fault::SignedOut, None));
    }
    let retry = body["retry_after"].as_f64().filter(|wait| wait.is_finite() && *wait >= 0. && *wait < 1e6);
    let code = body["code"].as_str().unwrap_or_default().to_owned();
    let words = refusal(status, &code, &body, retry);
    // Slow mode is the channel's own rule, said at once: nobody waits for it without knowing.
    let wait = retry.filter(|_| status == 429).map(Duration::from_secs_f64);
    Err((Fault::Refused { status, code, words }, wait))
}

/// What the instance said, or what its answer means.
fn refusal(status: u16, code: &str, body: &Value, retry: Option<f64>) -> String {
    let wait = |retry: Option<f64>| match retry.map(|wait| wait.ceil().max(1.) as u64) {
        Some(1) => "Try again in a second.".to_owned(),
        Some(wait) if wait < 120 => format!("Try again in {wait} seconds."),
        Some(wait) => format!("Try again in {} minutes.", wait.div_ceil(60)),
        None => "Try again in a moment.".to_owned(),
    };
    match (status, code) {
        (_, "SLOWMODE_RATE_LIMITED") => format!("This channel is in slow mode. {}", wait(retry)),
        (_, "COMMUNICATION_DISABLED") => "You are timed out in this server.".to_owned(),
        (429, _) => format!("Fluxer asks to slow down. {}", wait(retry)),
        (300..=399, _) => "The instance moved. Sign in again with its new address.".to_owned(),
        (413, _) => "That is too big for this Fluxer instance.".to_owned(),
        (500..=599, _) => "Fluxer is having a problem. Try again in a moment.".to_owned(),
        _ => {
            // A form that was turned down names the field; the first one says why.
            let first = body["errors"].as_array().and_then(|errors| errors.first()).and_then(|error| error["message"].as_str());
            let said = first.or_else(|| body["message"].as_str()).map(str::trim).filter(|words| !words.is_empty());
            match said {
                Some(words) => words.chars().filter(|c| !c.is_control()).take(200).collect(),
                None if status == 403 => "Fluxer says you may not do that.".to_owned(),
                None if status == 404 => "Fluxer could not find that.".to_owned(),
                None => format!("Fluxer answered {status}."),
            }
        }
    }
}

fn unreachable(err: &ureq::Error) -> String {
    format!("Could not reach the Fluxer instance ({}).", net::redact(&err.to_string()))
}

/// Text as one part of a path: everything but letters, digits and `-._~` as `%XX`.
pub(super) fn escaped(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => out.push(byte as char),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn document(api: &str, public: &str) -> Value {
        json!({"endpoints": {"api": api, "api_public": public, "gateway": "wss://chat.example.com/gateway", "media": "https://chat.example.com/media/",
            "static_cdn": "https://chat.example.com/static", "webapp": "https://chat.example.com"},
            "features": {"self_hosted": true, "voice_enabled": true, "tag_style": "none"},
            "sso": {"enabled": true, "enforced": true, "display_name": "Example ID"}})
    }

    #[test]
    fn a_self_hosted_instance_says_where_its_parts_are() {
        let site = Site::read("https://chat.example.com", &document("https://chat.example.com/api", "https://chat.example.com/api")).unwrap();
        assert_eq!((site.api.as_str(), site.web_api.as_str()), ("https://chat.example.com/api", "https://chat.example.com"));
        assert_eq!(site.media, "https://chat.example.com/media", "no trailing slash");
        assert!(site.voice && site.sso_enforced && !site.tags);
        assert_eq!((site.sso_name.as_str(), site.max_file), ("Example ID", 500 * MIB));
    }

    #[test]
    fn the_public_instance_keeps_its_web_apps_api_apart_from_the_one_for_others() {
        let site = Site::read("https://chat.example.com", &document("https://web.example.org/api", "https://chat.example.com/api")).unwrap();
        assert_eq!((site.api.as_str(), site.web_api.as_str()), ("https://chat.example.com/api", "https://web.example.org"));
    }

    #[test]
    fn an_api_on_an_address_that_was_not_asked_is_refused() {
        assert_eq!(Site::read("https://chat.example.com", &document("https://evil.example.net/api", "https://evil.example.net/api")), None);
        assert_eq!(Site::read("https://chat.example.com", &json!({})), None);
        let mut clear = document("https://chat.example.com/api", "https://chat.example.com/api");
        clear["endpoints"]["gateway"] = json!("ws://chat.example.com/gateway");
        assert_eq!(Site::read("https://chat.example.com", &clear), None, "the session is not sent in the clear");
    }

    #[test]
    fn a_paying_accounts_limits_are_read_apart() {
        let mut document = document("https://chat.example.com/api", "https://chat.example.com/api");
        document["features"]["self_hosted"] = json!(false);
        document["limits"] = json!({"rules": [{"id": "premium", "overrides": {"max_message_length": 4000, "max_attachment_file_size": 524288000}}, {"id": "default", "overrides": {}}]});
        let site = Site::read("https://chat.example.com", &document).unwrap();
        assert_eq!((site.text_limit, site.max_file), (2000, 25 * MIB));
        assert_eq!((site.premium_text_limit, site.premium_max_file), (4000, 500 * MIB));
    }

    #[test]
    fn a_file_is_fetched_only_from_the_instance_and_the_session_goes_only_to_its_api() {
        let site = Site::read("https://chat.example.com", &document("https://chat.example.com/api", "https://chat.example.com/api")).unwrap();
        assert!(site.holds("https://chat.example.com/media/attachments/1/2/a.png?ex=1&hm=2"));
        assert!(site.wants_session("https://chat.example.com/api/v1/channels/1/attachments/2/a.png?mid=3"));
        assert!(!site.wants_session("https://chat.example.com/media/avatars/1/a.webp"));
        for bad in [
            "https://chat.example.com.evil.net/media/a",
            "https://chat.example.com/media@evil.net/a",
            "https://chat.example.com/media/../api/v1/users/@me",
            "https://chat.example.com/media/%2e%2e/api",
            "https://chat.example.com/media/.%2E%2Fapi",
            "https://chat.example.com/mediaother/a",
            "http://chat.example.com/media/a",
        ] {
            assert!(!site.holds(bad), "{bad}");
        }
    }

    #[test]
    fn an_answer_is_read_for_what_it_means() {
        assert_eq!(judge(200, "{\"a\":1}").unwrap()["a"], 1);
        assert_eq!(judge(204, "").unwrap(), Value::Null);
        assert_eq!(judge(401, "").unwrap_err().0, Fault::SignedOut);
        let (fault, wait) = judge(429, "{\"code\":\"RATE_LIMITED\",\"retry_after\":0.5}").unwrap_err();
        assert_eq!((fault.code(), wait), ("RATE_LIMITED", Some(Duration::from_millis(500))));
        let (fault, wait) = judge(400, "{\"code\":\"SLOWMODE_RATE_LIMITED\",\"retry_after\":12}").unwrap_err();
        assert_eq!((fault.words(), wait), ("This channel is in slow mode. Try again in 12 seconds.", None));
        let (fault, _) = judge(400, "{\"code\":\"INVALID_FORM_BODY\",\"message\":\"no\",\"errors\":[{\"path\":\"content\",\"message\":\"Too long\"}]}").unwrap_err();
        assert_eq!(fault.words(), "Too long");
        assert_eq!(escaped("👍"), "%F0%9F%91%8D");
        assert_eq!(escaped("wave:12"), "wave%3A12");
    }
}
