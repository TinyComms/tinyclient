//! The legacy room socket carries one protobuf envelope per binary WebSocket message.
//! Errors here never include the URL, response body, or protobuf contents.

use super::proto::{Request, Response, Send, Trickle};
use crate::gateway;
use prost::Message as _;
use std::io::{self, ErrorKind};
use std::net::{IpAddr, TcpStream};
use std::time::Duration;
use str0m::Candidate;
use tungstenite::protocol::WebSocketConfig;
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Message, WebSocket};
use url::Url;

const FRAME_LIMIT: usize = 256 * 1024;

pub(super) fn url(endpoint: &str, token: &str) -> Option<Url> {
    let mut url = Url::parse(endpoint).ok()?;
    let scheme = match url.scheme() {
        "http" | "ws" => "ws",
        "https" | "wss" => "wss",
        _ => return None,
    };
    if url.host().is_none() || !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    url.set_scheme(scheme).ok()?;
    url.set_fragment(None);
    url.path_segments_mut().ok()?.pop_if_empty().push("rtc");
    // A grant can carry proxy parameters, but cannot override our signaling parameters.
    let reserved = ["access_token", "auto_subscribe", "sdk", "version", "protocol", "client_protocol", "reconnect", "sid"];
    let pairs: Vec<_> = url.query_pairs().filter(|(key, _)| !reserved.contains(&key.as_ref()))
        .map(|(key, value)| (key.into_owned(), value.into_owned())).collect();
    url.query_pairs_mut().clear().extend_pairs(pairs)
        .append_pair("access_token", token)
        .append_pair("auto_subscribe", "0")
        .append_pair("sdk", "rust")
        .append_pair("version", env!("CARGO_PKG_VERSION"))
        .append_pair("protocol", "17")
        .append_pair("client_protocol", "0");
    Some(url)
}

pub(super) struct Socket(WebSocket<MaybeTlsStream<TcpStream>>);

fn quiet(err: &tungstenite::Error) -> bool {
    matches!(err, tungstenite::Error::Io(err) if err.kind() == ErrorKind::WouldBlock)
}

// Tungstenite can trace the request and received messages. Both can carry a room token.
// The app bridges the log facade into tracing, so give those calls a silent dispatcher.
fn private<T>(work: impl FnOnce() -> T) -> T {
    tracing::dispatcher::with_default(&tracing::Dispatch::none(), work)
}

impl Socket {
    pub fn connect(endpoint: &str, token: &str) -> io::Result<(Self, IpAddr)> {
        let url = url(endpoint, token).ok_or_else(|| io::Error::other("Invalid LiveKit voice URL"))?;
        let host = url.host_str().unwrap();
        let port = url.port_or_known_default().unwrap();
        let within = Duration::from_secs(3);
        let addresses = gateway::resolve_all(format!("{host}:{port}"), within)?;
        let deadline = std::time::Instant::now() + within;
        let stream = addresses.into_iter().find_map(|address| {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            let timeout = left.min(Duration::from_secs(1));
            TcpStream::connect_timeout(&address, timeout).ok()
        }).ok_or_else(|| io::Error::other("Could not reach the LiveKit voice server"))?;
        let local = stream.local_addr()?.ip();
        stream.set_nodelay(true)?;
        stream.set_read_timeout(Some(within))?;
        stream.set_write_timeout(Some(within))?;
        let config = WebSocketConfig::default()
            .max_message_size(Some(FRAME_LIMIT))
            .max_frame_size(Some(FRAME_LIMIT))
            .write_buffer_size(0)
            .max_write_buffer_size(2 * FRAME_LIMIT);
        let stream = gateway::secure(url.as_str(), host.trim_matches(['[', ']']), stream)?;
        let (ws, _) = private(|| tungstenite::client::client_with_config(url.as_str(), stream, Some(config)))
            .map_err(|_| io::Error::other("The LiveKit voice server refused the WebSocket"))?;
        let socket = Self(ws);
        socket.tcp().set_nonblocking(true)?;
        Ok((socket, local))
    }

    pub fn tcp(&self) -> &TcpStream {
        match self.0.get_ref() {
            MaybeTlsStream::Plain(stream) => stream,
            #[cfg(not(target_os = "android"))]
            MaybeTlsStream::NativeTls(stream) => stream.get_ref(),
            #[cfg(target_os = "android")]
            MaybeTlsStream::Rustls(stream) => stream.get_ref(),
            _ => unreachable!("the voice TLS connector chooses the stream type"),
        }
    }

    pub fn send(&mut self, body: Send) -> io::Result<()> {
        let bytes = Request { body: Some(body) }.encode_to_vec();
        // On WouldBlock tungstenite already owns the frame. A full write buffer ends the
        // connection, because dropping a signaling message would leave the PCs out of sync.
        match private(|| self.0.send(Message::binary(bytes))) {
            Ok(()) => Ok(()),
            Err(err) if quiet(&err) => Ok(()),
            Err(_) => Err(io::Error::other("The LiveKit voice socket could not send")),
        }
    }

    pub fn flush(&mut self) -> io::Result<()> {
        match private(|| self.0.flush()) {
            Ok(()) => Ok(()),
            Err(err) if quiet(&err) => Ok(()),
            Err(_) => Err(io::Error::other("The LiveKit voice socket could not send")),
        }
    }

    pub fn close(&mut self) {
        private(|| {
            // Draining the close handshake also drains pongs or updates already in flight.
            // Closing TCP with unread data can send a reset before the peer reads our Leave.
            let _ = self.0.close(None);
            let deadline = std::time::Instant::now() + Duration::from_millis(120);
            for _ in 0..64 {
                if std::time::Instant::now() >= deadline {
                    break;
                }
                match self.0.read() {
                    Ok(Message::Close(_)) => break,
                    Ok(_) => {}
                    Err(err) if quiet(&err) => std::thread::sleep(Duration::from_millis(5)),
                    Err(_) => break,
                }
                let _ = self.0.flush();
            }
        });
    }

    pub fn read(&mut self) -> io::Result<Option<Response>> {
        match private(|| self.0.read()) {
            Ok(Message::Binary(bytes)) => Response::decode(bytes).map(Some)
                .map_err(|_| io::Error::other("The LiveKit voice server sent an invalid message")),
            Ok(Message::Close(_)) | Err(tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed) =>
                Err(io::Error::other("The LiveKit voice socket closed")),
            Ok(_) => Ok(Some(Response::default())),
            Err(err) if quiet(&err) => Ok(None),
            Err(_) => Err(io::Error::other("The LiveKit voice socket stopped answering")),
        }
    }
}

pub(super) fn trickle(candidate: &Candidate, sdp: &str, target: i32) -> Trickle {
    let mid = sdp.lines().find_map(|line| line.strip_prefix("a=mid:")).unwrap_or("0");
    let ufrag = sdp.lines().find_map(|line| line.strip_prefix("a=ice-ufrag:"));
    let candidate_init = serde_json::json!({
        "candidate": candidate.to_sdp_string(),
        "sdpMid": mid,
        "sdpMLineIndex": 0,
        "usernameFragment": ufrag,
    }).to_string();
    Trickle { candidate_init, target, final_candidate: false }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_prefix_and_proxy_query() {
        let built = url("http://[::1]:7880/a%20b/?proxy=a%2Bb&auto_subscribe=1", "x+y/z").unwrap();
        assert_eq!(built.scheme(), "ws");
        assert_eq!(built.port(), Some(7880));
        assert_eq!(built.path(), "/a%20b/rtc");
        let pairs: std::collections::HashMap<_, _> = built.query_pairs().collect();
        assert_eq!(pairs["proxy"], "a+b");
        assert_eq!(pairs["auto_subscribe"], "0");
        assert_eq!(pairs["access_token"], "x+y/z");
        assert_eq!(url("https://test.invalid", "t").unwrap().scheme(), "wss");
        assert!(url("ftp://test.invalid", "t").is_none());
    }
}
