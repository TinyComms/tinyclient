//! One Mattermost server's REST API (v4). The session token goes in an `Authorization` header and
//! nowhere else: not in a URL, not in a log line. A redirect is a failure, so the token cannot
//! follow a 3xx to another host.

use serde_json::Value;
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(30);
/// The most a body may be. A page of 200 posts with their metadata is well under this.
const BODY_MAX: u64 = 16 * 1024 * 1024;

/// Why a request failed, in words for the user.
#[derive(Debug)]
pub(super) enum Fault {
    /// The server does not accept the token (any more). Asking again cannot help.
    SignedOut(String),
    /// The server refused permission (403). Retrying the same request cannot help.
    Forbidden(String),
    /// The server could not be reached at all.
    Unreachable(String),
    /// There is no such thing on the server (a 404): an emoji name that is not one.
    Missing(String),
    Failed(String),
}

impl Fault {
    pub(super) fn words(&self) -> &str {
        match self {
            Fault::SignedOut(words) | Fault::Forbidden(words) | Fault::Unreachable(words) | Fault::Missing(words) | Fault::Failed(words) => words,
        }
    }
}

pub(super) struct Api {
    agent: ureq::Agent,
    /// `https://host/api/v4`, no trailing slash.
    base: String,
    bearer: String,
}

impl Api {
    pub(super) fn new(url: &str, token: &str) -> Api {
        let agent = crate::adapters::net::apply_proxy(ureq::Agent::config_builder())
            .tls_config(crate::tls::config())
            .timeout_global(Some(TIMEOUT))
            .http_status_as_error(false)
            .max_redirects(0)
            .max_redirects_will_error(false)
            .user_agent("tinyclient")
            .build()
            .into();
        Api {
            agent,
            base: format!("{}/api/v4", url.trim_end_matches('/')),
            bearer: format!("Bearer {token}"),
        }
    }

    /// Where the live socket is: the same server, over `wss` (or `ws` for a local test).
    pub(super) fn socket_url(&self) -> String {
        let socket = match self.base.strip_prefix("https://") {
            Some(rest) => format!("wss://{rest}"),
            None => self.base.replacen("http://", "ws://", 1),
        };
        format!("{socket}/websocket")
    }

    /// `https://host/api/v4`: every address of a file or a picture starts with it.
    pub(super) fn base(&self) -> &str {
        &self.base
    }

    pub(super) fn bearer(&self) -> &str {
        &self.bearer
    }

    /// Whether the address is a Mattermost server: its ping answers `{"status":"OK"}`. Needs no token.
    pub(super) fn ping(&self) -> Result<(), Fault> {
        let answer = self.agent.get(format!("{}/system/ping", self.base)).call();
        let mut response = answer.map_err(|err| Fault::Unreachable(unreachable(&err)))?;
        let status = response.status().as_u16();
        let body: Value = response.body_mut().with_config().limit(64 * 1024).read_json().unwrap_or(Value::Null);
        if status == 200 && body["status"] == "OK" {
            Ok(())
        } else {
            Err(Fault::Failed("That address does not answer like a Mattermost server.".to_owned()))
        }
    }

    /// The normal login: a user name or email and a password, and the code from an authenticator
    /// app when the account has one. The server answers with a session token in its `Token`
    /// header, which works as a bearer token for everything else. Nothing here is logged: the
    /// request and the answer hold a password and a token.
    pub(super) fn login(&self, login: &str, password: &str, code: Option<&str>) -> Result<(String, Value), Denied> {
        let mut body = serde_json::json!({"login_id": login, "password": password});
        if let Some(code) = code {
            body["token"] = Value::String(code.to_owned());
        }
        let sent = self.agent.post(format!("{}/users/login", self.base)).send_json(&body);
        let mut response = sent.map_err(|err| Denied::Fault(Fault::Unreachable(unreachable(&err))))?;
        let status = response.status().as_u16();
        let token = response.headers().get("Token").and_then(|value| value.to_str().ok()).unwrap_or_default().to_owned();
        let answer: Value = response.body_mut().with_config().limit(BODY_MAX).read_json().unwrap_or(Value::Null);
        match status {
            200..=299 if !token.is_empty() => Ok((token, answer)),
            200..=299 => Err(Denied::Fault(Fault::Failed("Mattermost signed you in but sent no session. Try again.".to_owned()))),
            _ => Err(denial(status, &answer)),
        }
    }

    pub(super) fn get(&self, path: &str, query: &[(&str, &str)]) -> Result<Value, Fault> {
        let mut request = self.agent.get(format!("{}{path}", self.base)).header("Authorization", &self.bearer);
        for (name, value) in query {
            request = request.query(*name, *value);
        }
        self.answer(request.call())
    }

    pub(super) fn post(&self, path: &str, body: &Value) -> Result<Value, Fault> {
        let request = self.agent.post(format!("{}{path}", self.base)).header("Authorization", &self.bearer);
        self.answer(request.send_json(body))
    }

    pub(super) fn put(&self, path: &str, body: &Value) -> Result<Value, Fault> {
        let request = self.agent.put(format!("{}{path}", self.base)).header("Authorization", &self.bearer);
        self.answer(request.send_json(body))
    }

    pub(super) fn delete(&self, path: &str) -> Result<Value, Fault> {
        let request = self.agent.delete(format!("{}{path}", self.base)).header("Authorization", &self.bearer);
        self.answer(request.call())
    }

    fn answer(&self, sent: Result<ureq::http::Response<ureq::Body>, ureq::Error>) -> Result<Value, Fault> {
        let mut response = sent.map_err(|err| Fault::Unreachable(unreachable(&err)))?;
        let status = response.status().as_u16();
        // The body is not logged: an answer can hold a token (`/users/me/tokens`).
        let body: Value = response
            .body_mut()
            .with_config()
            .limit(BODY_MAX)
            .read_json()
            .unwrap_or(Value::Null);
        match status {
            200..=299 => Ok(body),
            300..=399 => Err(Fault::Failed("The server moved. Sign in again with its new address.".to_owned())),
            401 => Err(Fault::SignedOut("Your Mattermost session has ended. Sign in again.".to_owned())),
            403 => Err(Fault::Forbidden(refusal(status, &body))),
            404 => Err(Fault::Missing(refusal(status, &body))),
            _ => Err(Fault::Failed(refusal(status, &body))),
        }
    }
}

/// Why a login was not accepted.
#[derive(Debug)]
pub(super) enum Denied {
    /// The user name, email or password is wrong.
    Credentials,
    /// The account has an authenticator app and wants its code, or the code given was wrong.
    Mfa,
    Fault(Fault),
}

fn denial(status: u16, body: &Value) -> Denied {
    let id = body["id"].as_str().unwrap_or_default();
    if id.starts_with("mfa.") {
        return Denied::Mfa;
    }
    let words = |text: &str| Denied::Fault(Fault::Failed(text.to_owned()));
    match (status, id) {
        (_, id) if id.contains("use_auth_service") => words("This account signs in with single sign-on, which tinyclient cannot use yet."),
        (_, id) if id.contains("not_verified") => words("Verify your email address in Mattermost first, then sign in."),
        (_, id) if id.contains("attempt_too_many") || status == 429 => words("Too many sign-in attempts. Wait a few minutes and try again."),
        (401, _) => Denied::Credentials,
        _ => Denied::Fault(Fault::Failed(refusal(status, body))),
    }
}

/// What the server said, or what the status means.
fn refusal(status: u16, body: &Value) -> String {
    match status {
        403 => "Mattermost says you may not do that.".to_owned(),
        // Its own words say what: a post that is gone, an emoji it does not know, a missing channel.
        404 => match body["message"].as_str().filter(|words| !words.is_empty()) {
            Some(words) => format!("Mattermost could not find that: {}", words.chars().take(160).collect::<String>()),
            None => "Mattermost could not find that.".to_owned(),
        },
        413 => "That is too big for this Mattermost server.".to_owned(),
        429 => "Mattermost asks to slow down. Try again in a moment.".to_owned(),
        500..=599 => "Mattermost is having a problem. Try again in a moment.".to_owned(),
        _ => match body["message"].as_str().filter(|words| !words.is_empty()) {
            Some(words) => words.chars().take(200).collect(),
            None => format!("Mattermost answered {status}."),
        },
    }
}

fn unreachable(err: &ureq::Error) -> String {
    format!("Could not reach the Mattermost server ({}).", crate::adapters::net::redact(&err.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_socket_is_the_same_server_over_wss() {
        assert_eq!(Api::new("https://chat.example.com/", "t").socket_url(), "wss://chat.example.com/api/v4/websocket");
        assert_eq!(Api::new("http://127.0.0.1:8065", "t").socket_url(), "ws://127.0.0.1:8065/api/v4/websocket");
    }

    #[test]
    fn a_login_the_server_turns_down_says_why() {
        let id = |id: &str| json!({"id": id});
        assert!(matches!(denial(401, &id("api.user.login.invalid_credentials_email_username")), Denied::Credentials));
        assert!(matches!(denial(401, &id("mfa.validate_token.authenticate.app_error")), Denied::Mfa));
        assert!(matches!(denial(400, &id("api.user.login.use_auth_service.app_error")), Denied::Fault(Fault::Failed(words)) if words.contains("single sign-on")));
        assert!(matches!(denial(429, &Value::Null), Denied::Fault(Fault::Failed(words)) if words.contains("Too many")));
        assert!(matches!(denial(401, &Value::Null), Denied::Credentials));
    }

    #[test]
    fn a_refusal_is_in_words_and_never_an_error_code() {
        assert_eq!(refusal(403, &Value::Null), "Mattermost says you may not do that.");
        assert_eq!(refusal(404, &json!({"message": "Unable to find the emoji."})), "Mattermost could not find that: Unable to find the emoji.");
        assert_eq!(refusal(404, &Value::Null), "Mattermost could not find that.");
        assert!(refusal(500, &Value::Null).contains("problem"));
        assert_eq!(refusal(400, &json!({"message": "Message is too long."})), "Message is too long.");
        assert_eq!(refusal(418, &Value::Null), "Mattermost answered 418.");
    }
}
