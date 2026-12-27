//! The audio subset of LiveKit's livekit_rtc.proto and livekit_models.proto.
//! Keep the wire tags even where adjacent fields are unused.

use prost::{Message, Oneof};
use std::collections::HashMap;

#[derive(Message)]
pub(super) struct Request {
    #[prost(oneof = "Send", tags = "1, 2, 3, 4, 5, 6, 8, 14, 16")]
    pub body: Option<Send>,
}

#[derive(Oneof)]
pub(super) enum Send {
    #[prost(message, tag = "1")]
    Offer(Sdp),
    #[prost(message, tag = "2")]
    Answer(Sdp),
    #[prost(message, tag = "3")]
    Trickle(Trickle),
    #[prost(message, tag = "4")]
    AddTrack(AddTrack),
    #[prost(message, tag = "5")]
    Mute(Mute),
    #[prost(message, tag = "6")]
    Subscribe(Subscribe),
    #[prost(message, tag = "8")]
    Leave(Leave),
    #[prost(int64, tag = "14")]
    LegacyPing(i64),
    #[prost(message, tag = "16")]
    Ping(Ping),
}

#[derive(Message)]
pub(super) struct Response {
    #[prost(oneof = "Recv", tags = "1, 2, 3, 4, 5, 6, 8, 9, 16, 17, 18, 20")]
    pub body: Option<Recv>,
}

#[derive(Oneof)]
pub(super) enum Recv {
    #[prost(message, tag = "1")]
    Join(Join),
    #[prost(message, tag = "2")]
    Answer(Sdp),
    #[prost(message, tag = "3")]
    Offer(Sdp),
    #[prost(message, tag = "4")]
    Trickle(Trickle),
    #[prost(message, tag = "5")]
    Update(Update),
    #[prost(message, tag = "6")]
    Published(Published),
    #[prost(message, tag = "8")]
    Leave(Leave),
    #[prost(message, tag = "9")]
    Mute(Mute),
    #[prost(string, tag = "16")]
    RefreshToken(String),
    #[prost(message, tag = "17")]
    Unpublished(Unpublished),
    #[prost(int64, tag = "18")]
    LegacyPong(i64),
    #[prost(message, tag = "20")]
    Pong(Pong),
}

#[derive(Message)]
pub(super) struct Join {
    #[prost(message, optional, tag = "2")]
    pub participant: Option<Participant>,
    #[prost(message, repeated, tag = "3")]
    pub others: Vec<Participant>,
    #[prost(bool, tag = "6")]
    pub subscriber_primary: bool,
    #[prost(message, optional, tag = "8")]
    pub configuration: Option<Configuration>,
    #[prost(int32, tag = "10")]
    pub ping_timeout: i32,
    #[prost(int32, tag = "11")]
    pub ping_interval: i32,
    #[prost(bytes, tag = "13")]
    pub sif_trailer: Vec<u8>,
}

#[derive(Message)]
pub(super) struct Configuration {
    #[prost(int32, tag = "5")]
    pub force_relay: i32,
}

#[derive(Message)]
pub(super) struct Sdp {
    #[prost(string, tag = "1")]
    pub kind: String,
    #[prost(string, tag = "2")]
    pub sdp: String,
    #[prost(uint32, tag = "3")]
    pub id: u32,
    #[prost(map = "string, string", tag = "4")]
    pub mid_to_track_id: HashMap<String, String>,
}

#[derive(Message)]
pub(super) struct Trickle {
    #[prost(string, tag = "1")]
    pub candidate_init: String,
    #[prost(int32, tag = "2")]
    pub target: i32,
    #[prost(bool, tag = "3")]
    pub final_candidate: bool,
}

#[derive(Message)]
pub(super) struct AddTrack {
    #[prost(string, tag = "1")]
    pub cid: String,
    #[prost(string, tag = "2")]
    pub name: String,
    #[prost(bool, tag = "6")]
    pub muted: bool,
    #[prost(bool, tag = "7")]
    pub disable_dtx: bool,
    #[prost(int32, tag = "8")]
    pub source: i32,
    #[prost(bool, tag = "13")]
    pub disable_red: bool,
    #[prost(int32, tag = "14")]
    pub encryption: i32,
    #[prost(int32, repeated, tag = "17")]
    pub audio_features: Vec<i32>,
}

#[derive(Message)]
pub(super) struct Published {
    #[prost(string, tag = "1")]
    pub cid: String,
    #[prost(message, optional, tag = "2")]
    pub track: Option<Track>,
}

#[derive(Message)]
pub(super) struct Unpublished {
    #[prost(string, tag = "1")]
    pub sid: String,
}

#[derive(Message)]
pub(super) struct Mute {
    #[prost(string, tag = "1")]
    pub sid: String,
    #[prost(bool, tag = "2")]
    pub muted: bool,
}

#[derive(Message)]
pub(super) struct Subscribe {
    #[prost(string, repeated, tag = "1")]
    pub track_sids: Vec<String>,
    #[prost(bool, tag = "2")]
    pub subscribe: bool,
}

#[derive(Message)]
pub(super) struct Update {
    #[prost(message, repeated, tag = "1")]
    pub participants: Vec<Participant>,
}

#[derive(Message)]
pub(super) struct Participant {
    #[prost(string, tag = "1")]
    pub sid: String,
    #[prost(string, tag = "2")]
    pub identity: String,
    #[prost(int32, tag = "3")]
    pub state: i32,
    #[prost(message, repeated, tag = "4")]
    pub tracks: Vec<Track>,
    #[prost(message, optional, tag = "11")]
    pub permission: Option<Permission>,
}

#[derive(Message)]
pub(super) struct Permission {
    #[prost(bool, tag = "2")]
    pub can_publish: bool,
    #[prost(int32, repeated, tag = "9")]
    pub can_publish_sources: Vec<i32>,
}

#[derive(Message)]
pub(super) struct Track {
    #[prost(string, tag = "1")]
    pub sid: String,
    #[prost(int32, tag = "2")]
    pub kind: i32,
    #[prost(bool, tag = "4")]
    pub muted: bool,
    #[prost(int32, tag = "9")]
    pub source: i32,
    #[prost(int32, tag = "16")]
    pub encryption: i32,
}

#[derive(Message)]
pub(super) struct Leave {
    #[prost(bool, tag = "1")]
    pub can_reconnect: bool,
    #[prost(int32, tag = "2")]
    pub reason: i32,
    #[prost(int32, tag = "3")]
    pub action: i32,
}

#[derive(Message)]
pub(super) struct Ping {
    #[prost(int64, tag = "1")]
    pub timestamp: i64,
    #[prost(int64, tag = "2")]
    pub rtt: i64,
}

#[derive(Message)]
pub(super) struct Pong {
    #[prost(int64, tag = "1")]
    pub last_ping_timestamp: i64,
}

pub(super) const PUBLISHER: i32 = 0;
pub(super) const SUBSCRIBER: i32 = 1;
pub(super) const AUDIO: i32 = 0;
pub(super) const MICROPHONE: i32 = 2;
pub(super) const DISCONNECTED: i32 = 3;
pub(super) const GCM: i32 = 1;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_tags() {
        let request = Request { body: Some(Send::AddTrack(AddTrack {
            cid: "m".into(), source: MICROPHONE, disable_red: true, encryption: GCM, ..Default::default()
        })) };
        assert_eq!(request.encode_to_vec(), [0x22, 9, 0x0a, 1, b'm', 0x40, 2, 0x68, 1, 0x70, 1]);
        let response = Response::decode(&[0x82, 1, 1, b'x'][..]).unwrap();
        assert!(matches!(response.body, Some(Recv::RefreshToken(token)) if token == "x"));
    }
}
