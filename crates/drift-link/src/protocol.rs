//! The wire vocabulary between a supervisor and a worker. Pure data and validation: no I/O.
//!
//! Three paths on one port, told apart by the request path of the WebSocket upgrade:
//!
//! | path                 | who dials | carries                                                      |
//! |----------------------|-----------|--------------------------------------------------------------|
//! | `/w/control`         | worker    | [`ControlMsg`] JSON text frames, one per worker, long-lived  |
//! | `/w/data/<channel>`  | worker    | ACP lines, byte for byte, one socket per browser connection |
//!
//! A data socket is only accepted for a [`ChannelId`] the supervisor issued to *that* worker.

use std::fmt;

use rand::RngCore;
use serde::{Deserialize, Serialize};

/// Path of the control socket.
pub const CONTROL_PATH: &str = "/w/control";
/// Prefix of a data socket path; the channel id follows.
pub const DATA_PREFIX: &str = "/w/data/";

/// Largest WebSocket message either side accepts. The biggest legitimate ACP frame is a tool
/// result or a diff (each side of a diff is capped at 256 KiB), so 8 MiB leaves ample room while
/// staying well under the library's 64 MiB default, which would let a peer make us buffer far more.
pub const MAX_MESSAGE_BYTES: usize = 8 * 1024 * 1024;
/// Frames queued between a socket and the other end of a link before the connection is dropped
/// rather than letting memory grow without bound.
pub const QUEUE_FRAMES: usize = 256;
/// How often a worker reports it is alive and what it is busy with.
pub const HEARTBEAT_INTERVAL_SECS: u64 = 15;
/// Heartbeats that may be missed before the supervisor treats the worker as dead.
pub const HEARTBEATS_MISSED_BEFORE_DEAD: u32 = 3;
/// How long `open` waits for a worker to attach its data socket (the cold-start budget).
pub const OPEN_TIMEOUT_SECS: u64 = 30;

/// Largest message the control socket may carry. Control messages are a few dozen bytes; the
/// WebSocket layer is configured for the (larger) data limit, so the control reader enforces this one.
pub const MAX_CONTROL_BYTES: usize = 64 * 1024;
/// Workers whose control socket is not yet attached allow at most this many connections to be
/// opening at once, so a flood of browser connections cannot grow the pending table without bound.
pub const MAX_PENDING_OPENS: usize = 64;

/// Every interval and timeout the link uses, in one place so tests can shrink them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LinkTimings {
    /// Period of heartbeats (worker → supervisor) and of pings (supervisor → worker, both sockets).
    pub heartbeat_interval: std::time::Duration,
    /// Silent intervals tolerated before a peer is declared dead.
    pub missed_before_dead: u32,
    /// How long `open` waits for the worker's data socket.
    pub open_timeout: std::time::Duration,
    /// How long one write to a socket or a browser sink may take before the peer counts as stalled.
    pub write_timeout: std::time::Duration,
    /// How long a TLS or WebSocket handshake may take.
    pub handshake_timeout: std::time::Duration,
}

impl Default for LinkTimings {
    fn default() -> Self {
        Self {
            heartbeat_interval: std::time::Duration::from_secs(HEARTBEAT_INTERVAL_SECS),
            missed_before_dead: HEARTBEATS_MISSED_BEFORE_DEAD,
            open_timeout: std::time::Duration::from_secs(OPEN_TIMEOUT_SECS),
            write_timeout: std::time::Duration::from_secs(30),
            handshake_timeout: std::time::Duration::from_secs(10),
        }
    }
}

impl LinkTimings {
    /// Silence longer than this means the peer is gone.
    pub fn dead_after(&self) -> std::time::Duration {
        self.heartbeat_interval * self.missed_before_dead
    }
}

/// An unguessable handle for one browser connection's data socket.
///
/// 128 random bits as 32 lower-case hex digits. Only this exact shape parses, so a channel id can
/// be placed in a URL path and compared without any escaping or traversal concerns.
#[derive(Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ChannelId(String);

impl ChannelId {
    pub fn random() -> Self {
        let mut bytes = [0u8; 16];
        rand::rngs::OsRng.fill_bytes(&mut bytes);
        Self(bytes.iter().map(|b| format!("{b:02x}")).collect())
    }

    pub fn parse(s: &str) -> Result<Self, ProtocolError> {
        let ok = s.len() == 32 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
        ok.then(|| Self(s.to_string())).ok_or(ProtocolError::BadChannelId)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The request path a worker dials for this channel.
    pub fn data_path(&self) -> String {
        format!("{DATA_PREFIX}{}", self.0)
    }

    /// Extracts the channel id from a data-socket request path.
    pub fn from_data_path(path: &str) -> Result<Self, ProtocolError> {
        Self::parse(path.strip_prefix(DATA_PREFIX).ok_or(ProtocolError::BadChannelId)?)
    }
}

impl TryFrom<String> for ChannelId {
    type Error = ProtocolError;
    fn try_from(s: String) -> Result<Self, Self::Error> {
        Self::parse(&s)
    }
}
impl From<ChannelId> for String {
    fn from(c: ChannelId) -> String {
        c.0
    }
}
// Never print the full id into logs: it is a capability for one connection.
impl fmt::Debug for ChannelId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ChannelId({}…)", &self.0[..8])
    }
}

/// What a worker is doing, reported with every heartbeat. The supervisor's idle reaper decides from
/// this alone, so it never needs to know a worker's wakeup schedule.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Busy {
    pub turns: u32,
    pub background_tasks: u32,
    pub pending_wakeups: u32,
}

impl Busy {
    pub fn is_idle(&self) -> bool {
        self.turns == 0 && self.background_tasks == 0 && self.pending_wakeups == 0
    }
}

/// Messages on the control socket, in both directions, as JSON text frames.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case", deny_unknown_fields)]
pub enum ControlMsg {
    /// Supervisor → worker: dial `/w/data/<channel>` now.
    Open { channel: ChannelId },
    /// Worker → supervisor: still alive; this is what I am doing.
    Heartbeat { busy: Busy },
    /// Supervisor → worker: finish up and exit.
    Shutdown,
}

impl ControlMsg {
    pub fn to_text(&self) -> String {
        // Serialising these plain data types cannot fail.
        serde_json::to_string(self).unwrap_or_default()
    }

    pub fn parse(text: &str) -> Result<Self, ProtocolError> {
        let bad = |e: String| ProtocolError::BadControl(e);
        let msg: Self = serde_json::from_str(text).map_err(|e| bad(e.to_string()))?;
        // serde's `deny_unknown_fields` does not reach the unit variants of an internally tagged
        // enum (`{"t":"shutdown","extra":1}` parses), and silently ignoring extra data on a control
        // channel is how protocol drift goes unnoticed. So require the exact re-serialised shape:
        // same keys, nothing more. Compared as parsed values, so key order and spacing don't matter.
        let sent: serde_json::Value = serde_json::from_str(text).map_err(|e| bad(e.to_string()))?;
        let canonical: serde_json::Value =
            serde_json::from_str(&msg.to_text()).map_err(|e| bad(e.to_string()))?;
        if sent != canonical {
            return Err(bad("unexpected fields".to_string()));
        }
        Ok(msg)
    }

    /// Whether a worker may send this (the reverse direction is the supervisor's).
    pub fn is_from_worker(&self) -> bool {
        matches!(self, Self::Heartbeat { .. })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ProtocolError {
    #[error("not a valid channel id (expected 32 lower-case hex digits)")]
    BadChannelId,
    #[error("malformed control message: {0}")]
    BadControl(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channel_ids_are_random_128_bit_hex_and_round_trip_through_a_path() {
        let a = ChannelId::random();
        let b = ChannelId::random();
        assert_ne!(a, b);
        assert_eq!(a.as_str().len(), 32);
        assert_eq!(ChannelId::from_data_path(&a.data_path()).unwrap(), a);
    }

    #[test]
    fn only_the_exact_shape_parses_so_a_path_cannot_smuggle_anything() {
        let good = "0123456789abcdef0123456789abcdef";
        assert!(ChannelId::parse(good).is_ok());
        for bad in [
            "",
            "0123456789ABCDEF0123456789ABCDEF",  // upper case
            "0123456789abcdef0123456789abcde",   // 31
            "0123456789abcdef0123456789abcdef0", // 33
            "../../etc/passwd0123456789abcdef0123456", // traversal, right length
            "0123456789abcdef0123456789abcde/",
            "0123456789abcdef0123456789abcde%",
            "0123456789abcdef0123456789abcdeg",
            "0123456789abcdef0123456789abcde\\0",
        ] {
            assert!(ChannelId::parse(bad).is_err(), "{bad:?} must be refused");
        }
        for bad_path in [
            "/w/data/",
            "/w/data",
            "/w/control",
            "/x/0123456789abcdef0123456789abcdef",
            "/w/data/0123456789abcdef0123456789abcdef/x",
        ] {
            assert!(ChannelId::from_data_path(bad_path).is_err(), "{bad_path:?}");
        }
    }

    #[test]
    fn deserialising_a_channel_id_validates_it_too() {
        assert!(serde_json::from_str::<ChannelId>("\"nope\"").is_err());
        assert!(serde_json::from_str::<ChannelId>("\"0123456789abcdef0123456789abcdef\"").is_ok());
    }

    #[test]
    fn the_debug_form_does_not_reveal_the_whole_capability() {
        let c = ChannelId::random();
        let shown = format!("{c:?}");
        assert!(!shown.contains(c.as_str()), "{shown}");
    }

    #[test]
    fn control_messages_round_trip_and_have_a_stable_wire_form() {
        let id = ChannelId::parse("0123456789abcdef0123456789abcdef").unwrap();
        let open = ControlMsg::Open { channel: id };
        assert_eq!(open.to_text(), r#"{"t":"open","channel":"0123456789abcdef0123456789abcdef"}"#);
        let hb = ControlMsg::Heartbeat {
            busy: Busy { turns: 1, background_tasks: 0, pending_wakeups: 2 },
        };
        assert_eq!(
            hb.to_text(),
            r#"{"t":"heartbeat","busy":{"turns":1,"background_tasks":0,"pending_wakeups":2}}"#
        );
        assert_eq!(ControlMsg::Shutdown.to_text(), r#"{"t":"shutdown"}"#);
        for m in [open, hb, ControlMsg::Shutdown] {
            assert_eq!(ControlMsg::parse(&m.to_text()).unwrap(), m);
        }
        // Key order and whitespace are not part of the contract.
        assert!(
            ControlMsg::parse(r#"{ "channel" : "0123456789abcdef0123456789abcdef", "t":"open" }"#)
                .is_ok()
        );
    }

    #[test]
    fn unknown_or_extra_control_fields_are_refused() {
        for bad in [
            r#"{"t":"reboot"}"#,
            r#"{"t":"shutdown","extra":1}"#,
            r#"{"t":"heartbeat"}"#,
            r#"{"t":"open","channel":"short"}"#,
            "not json",
            "",
        ] {
            assert!(ControlMsg::parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn only_a_heartbeat_is_something_a_worker_may_send() {
        let id = ChannelId::random();
        assert!(ControlMsg::Heartbeat { busy: Busy::default() }.is_from_worker());
        assert!(!ControlMsg::Open { channel: id }.is_from_worker());
        assert!(!ControlMsg::Shutdown.is_from_worker());
    }

    #[test]
    fn idle_means_nothing_at_all_is_pending() {
        assert!(Busy::default().is_idle());
        assert!(!Busy { turns: 1, ..Default::default() }.is_idle());
        assert!(!Busy { background_tasks: 1, ..Default::default() }.is_idle());
        assert!(!Busy { pending_wakeups: 1, ..Default::default() }.is_idle());
    }

    #[test]
    fn the_default_timings_are_the_agreed_ones() {
        let t = LinkTimings::default();
        assert_eq!(t.heartbeat_interval.as_secs(), 15);
        assert_eq!(t.missed_before_dead, 3);
        assert_eq!(t.dead_after().as_secs(), 45);
        assert_eq!(t.open_timeout.as_secs(), 30);
    }

    #[test]
    fn the_limits_are_the_agreed_ones() {
        assert_eq!(QUEUE_FRAMES, 256);
        assert_eq!(MAX_MESSAGE_BYTES, 8 << 20);
        assert_eq!(OPEN_TIMEOUT_SECS, 30);
    }
}
