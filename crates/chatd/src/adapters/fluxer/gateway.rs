//! The live connection: one websocket to the instance's gateway, in JSON. What is sent is built
//! from the Fluxer SDK's own types (`neptunium-model`); what arrives is handed on as it is, one
//! event at a time, for [`super::live`] to read.
//!
//! The thread sleeps in the kernel until the socket has something, something is queued to send,
//! or the next heartbeat is due. Nothing polls.

use super::super::discord::gateway::{random, Lost, WakePair, Wire};
use super::api::SESSION_OVER;
use super::Fluxer;
use crate::adapters::{net, Failure};
use crate::hub::lock;
use e2ee::Zeroizing;
use neptunium_model::gateway::payload::outgoing::{Heartbeat, Identify, IdentifyProperties, InitialPresence, OutgoingGatewayMessage, Resume, SessionFlags};
use neptunium_model::gateway::payload::outgoing::PresenceStatus;
use serde::Deserialize;
use serde_json::value::RawValue;
use serde_json::Value;
use std::collections::VecDeque;
use std::io;
use std::sync::atomic::Ordering;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// What this session is told about, as bits: many reactions at once in one event, threads and
/// forums, and stage channels. Without the second an account has no threads at all.
const SESSION: u32 = 1 << 1 | 1 << 2 | 1 << 4;
/// Sends kept while the gateway is away. What waits longer than this is stale anyway.
const QUEUE: usize = 64;
/// How long the gateway may take to say hello.
const HELLO: Duration = Duration::from_secs(20);
/// A client's frame may be this long, and a longer one ends the session.
const FRAME: usize = 16 * 1024;

/// What waits to be sent, and what wakes the socket's thread to send it.
pub(super) struct Outbox {
    queue: Mutex<VecDeque<String>>,
    wake: WakePair,
}

impl Outbox {
    pub(super) fn new() -> io::Result<Outbox> {
        Ok(Outbox { queue: Mutex::new(VecDeque::new()), wake: WakePair::new()? })
    }

    pub(super) fn wake(&self) {
        self.wake.signal();
    }
}

/// The session a dropped connection can go back to, and the last event heard in it.
#[derive(Default)]
pub(super) struct Session {
    pub id: Zeroizing<String>,
    pub seq: u64,
}

#[derive(Deserialize)]
struct Frame<'a> {
    op: u8,
    s: Option<u64>,
    t: Option<&'a str>,
    #[serde(borrow)]
    d: Option<&'a RawValue>,
}

/// What to do about a closed connection.
#[derive(Debug, PartialEq, Eq)]
enum After {
    Resume,
    Identify,
    SignedOut,
}

fn after(code: u16) -> After {
    match code {
        4004 => After::SignedOut,
        // The session is over, or it was never taken: a new one.
        1000 | 1001 | 4001 | 4002 | 4003 | 4005 | 4007 | 4010..=4012 => After::Identify,
        _ => After::Resume,
    }
}

/// The gateway's address with what this client speaks: version 1, plain JSON.
fn address(gateway: &str) -> String {
    let join = if gateway.contains('?') { '&' } else { '?' };
    format!("{gateway}{join}v=1&encoding=json")
}

impl Fluxer {
    /// Queues something for the gateway. It goes once a session is up, after what it holds has
    /// been read.
    pub(super) fn tell(&self, message: &OutgoingGatewayMessage) {
        if let Ok(text) = serde_json::to_string(message) {
            self.tell_text(text);
        }
    }

    pub(super) fn tell_text(&self, text: String) {
        if text.len() > FRAME {
            return;
        }
        {
            let mut queue = lock(&self.outbox.queue);
            if queue.len() == QUEUE {
                queue.pop_front();
            }
            queue.push_back(text);
        }
        self.outbox.wake();
    }

    /// One connection, from its first byte to its last.
    pub(super) fn connect(&self) -> Failure {
        let failure = match self.converse() {
            Ok(failure) | Err(failure) => failure,
        };
        self.up.store(false, Ordering::Relaxed);
        // What was queued was for a session that may not come back; a call, the seats given back
        // and a subscription are said again by the next one.
        lock(&self.outbox.queue).clear();
        if matches!(failure, Failure::SignedOut(_)) {
            self.call_over(SESSION_OVER);
        }
        failure
    }

    fn converse(&self) -> Result<Failure, Failure> {
        let resuming = !lock(&self.session).id.is_empty();
        // An instance can move its parts and change its limits: asked again for each new session.
        let home = if resuming { self.home()? } else { self.fresh_home()? };
        let mut wire = Wire::connect(&address(&home.site.gateway), &[("User-Agent", "tinyclient")]).map_err(|err| Failure::Dropped(net::redact(&err.to_string())))?;
        let began = Instant::now();
        let (mut every, mut next) = (None::<Duration>, began + HELLO);
        let mut acked = true;
        loop {
            if self.ctx.stopped() {
                return Ok(Failure::Dropped("stopped".to_owned()));
            }
            if self.expired.load(Ordering::Relaxed) {
                return Ok(Failure::SignedOut(SESSION_OVER.to_owned()));
            }
            self.outbox.wake.drain();
            loop {
                let text = match wire.read() {
                    Ok(Some(text)) => text,
                    Ok(None) => break,
                    Err(Lost::Broken(why)) => return Ok(Failure::Dropped(net::redact(&why))),
                    Err(Lost::Closed(code, _)) => {
                        return Ok(match after(code) {
                            After::SignedOut => Failure::SignedOut(SESSION_OVER.to_owned()),
                            After::Identify => {
                                self.forget_session();
                                Failure::Dropped(format!("the gateway closed the session ({code})"))
                            }
                            After::Resume => Failure::Dropped(format!("the gateway closed the connection ({code})")),
                        });
                    }
                };
                let Ok(frame) = serde_json::from_str::<Frame<'_>>(&text) else { continue };
                if let Some(seq) = frame.s {
                    lock(&self.session).seq = seq;
                }
                match frame.op {
                    10 => {
                        let hello: Value = frame.d.and_then(|d| serde_json::from_str(d.get()).ok()).unwrap_or_default();
                        let beat = hello["heartbeat_interval"].as_u64().unwrap_or(41_250).clamp(1_000, 300_000);
                        let beat = Duration::from_millis(beat);
                        every = Some(beat);
                        // The first one at a random moment, so that many clients do not beat together.
                        next = Instant::now() + beat.mul_f64((random() % 1000) as f64 / 1000.);
                        wire.send(self.hello(&home.api, resuming)?)?;
                    }
                    0 => {
                        let data = frame.d.map_or("null", RawValue::get);
                        match frame.t {
                            Some("READY") => {
                                self.ready(&serde_json::from_str(data)?)?;
                                self.came_up();
                            }
                            Some("RESUMED") => self.came_up(),
                            Some(event) => {
                                // One event that cannot be read is not worth the connection.
                                let Ok(data) = serde_json::from_str::<Value>(data) else { continue };
                                if let Err(fault) = self.event(event, &data) {
                                    tracing::warn!("chatd: Fluxer: {event}: {}", net::redact(&fault.to_string()));
                                }
                            }
                            None => {}
                        }
                    }
                    1 => wire.send(self.heartbeat()?)?,
                    11 => acked = true,
                    7 => return Ok(Failure::Dropped("the gateway asked for a new connection".to_owned())),
                    9 => {
                        // The old session is gone. A new one can begin on this socket.
                        self.forget_session();
                        wire.send(self.hello(&home.api, false)?)?;
                    }
                    12 => {
                        let refused: Value = frame.d.and_then(|d| serde_json::from_str(d.get()).ok()).unwrap_or_default();
                        self.gateway_refused(refused["code"].as_str().unwrap_or_default(), refused["message"].as_str().unwrap_or_default());
                    }
                    _ => {}
                }
            }
            if self.up.load(Ordering::Relaxed) {
                loop {
                    let Some(text) = lock(&self.outbox.queue).pop_front() else { break };
                    wire.send(text)?;
                }
            }
            let now = Instant::now();
            if now >= next {
                let Some(every) = every else {
                    return Ok(Failure::Dropped("the gateway did not answer".to_owned()));
                };
                if !acked {
                    return Ok(Failure::Dropped("the gateway stopped answering".to_owned()));
                }
                wire.send(self.heartbeat()?)?;
                acked = false;
                next = now + every;
            }
            let due = self.tick();
            let until = due.map_or(next, |due| due.min(next));
            wire.wait(self.outbox.wake.poll_read(), until.saturating_duration_since(Instant::now()));
        }
    }

    fn came_up(&self) {
        self.up.store(true, Ordering::Relaxed);
        self.ctx.link(protocol::Link::Connected);
        // Neither what is watched nor a call outlives a connection on the gateway's side of it.
        self.rewatch(true);
        self.rejoin();
        self.outbox.wake();
    }

    pub(super) fn forget_session(&self) {
        *lock(&self.session) = Session::default();
    }

    fn heartbeat(&self) -> serde_json::Result<String> {
        let seq = lock(&self.session).seq;
        serde_json::to_string(&OutgoingGatewayMessage::Heartbeat(Heartbeat { last_sequence_number: (seq > 0).then_some(seq) }))
    }

    /// The first thing said: back to the session there was, or a new one.
    fn hello(&self, api: &super::api::Api, resume: bool) -> serde_json::Result<String> {
        let token = neptunium_token(api.token());
        let session = lock(&self.session);
        let message = if resume && !session.id.is_empty() {
            OutgoingGatewayMessage::Resume(Resume { token, session_id: neptunium_token(&session.id), seq: session.seq })
        } else {
            let properties = IdentifyProperties::builder().os(std::env::consts::OS).browser("tinyclient").device("desktop").e2ee_capable(true).mobile(false).build();
            // The status the account has is the one it keeps: this only says somebody is here.
            let presence = InitialPresence::builder().status(self.own_presence().unwrap_or(PresenceStatus::Online)).afk(false).mobile(false).build();
            OutgoingGatewayMessage::Identify(Identify::builder().token(token).properties(properties).presence(presence).flags(SessionFlags::from_bits_retain(SESSION)).build())
        };
        serde_json::to_string(&message)
    }
}

fn neptunium_token(token: &str) -> Zeroizing<String> {
    Zeroizing::new(token.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_closed_connection_is_resumed_begun_again_or_given_up() {
        assert_eq!(after(4004), After::SignedOut);
        assert_eq!((after(4009), after(4000), after(1006), after(4008)), (After::Resume, After::Resume, After::Resume, After::Resume));
        assert_eq!((after(4007), after(1000), after(4012)), (After::Identify, After::Identify, After::Identify));
    }

    #[test]
    fn the_address_keeps_what_the_instance_put_in_it() {
        assert_eq!(address("wss://chat.example.com/gateway"), "wss://chat.example.com/gateway?v=1&encoding=json");
        assert_eq!(address("wss://chat.example.com/gateway?region=a"), "wss://chat.example.com/gateway?region=a&v=1&encoding=json");
    }

    #[test]
    fn what_is_sent_is_what_the_gateway_reads() {
        let beat = serde_json::to_value(OutgoingGatewayMessage::Heartbeat(Heartbeat { last_sequence_number: Some(7) })).unwrap();
        assert_eq!(beat, serde_json::json!({"op": 1, "d": 7}));
        let flags = serde_json::to_value(SessionFlags::from_bits_retain(SESSION)).unwrap();
        assert_eq!(flags, 22);
    }
}
