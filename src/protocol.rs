//! The MQTT contract with the ESP32 relay firmware (`esp32_mqtt_4_relay`).
//!
//! Platform-independent: no Slint or Android imports, so it runs under plain `cargo test` on the
//! host. See the "MQTT contract" section of CLAUDE.md and the firmware's `src/main.rs`.

use std::fmt;
use std::time::Duration;

use serde::Deserialize;

/// Default prefix for command topics: `<prefix>/<n>`. Matches the firmware's `topic_relay_prefix`.
pub const DEFAULT_TOPIC_RELAY_PREFIX: &str = "esp32/relay";
/// Default status topic. Matches the firmware's `topic_status`.
pub const DEFAULT_TOPIC_STATUS: &str = "esp32/relay_status";
/// Default availability topic (retained `online`/`offline`, `offline` being the firmware's Last
/// Will). Matches the firmware's `topic_availability`.
pub const DEFAULT_TOPIC_AVAILABILITY: &str = "esp32/relay_online";
/// The board publishes a heartbeat every 30s; with no status for longer than this, it is offline
/// even if the availability topic still says `online` (e.g. a board that is connected but stuck).
pub const OFFLINE_AFTER: Duration = Duration::from_secs(70);

/// Errors from building topics or parsing payloads.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ProtocolError {
    #[error("relay {relay} is out of range (board reports {count} relays)")]
    RelayOutOfRange { relay: u8, count: usize },
    #[error("topic must not be empty")]
    EmptyTopic,
    #[error("topic must not contain MQTT wildcards (+ or #): {0}")]
    WildcardInTopic(String),
    #[error(
        "topic {status:?} is under the relay prefix {prefix:?}; the board would receive its own messages"
    )]
    StatusUnderRelayPrefix { status: String, prefix: String },
    #[error("status and availability topics must differ: {0:?}")]
    DuplicateTopic(String),
    #[error("invalid status payload: {0}")]
    InvalidStatus(String),
}

/// Topic names, configurable to match the firmware's `cfg.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Topics {
    relay_prefix: String,
    status: String,
    availability: String,
}

impl Default for Topics {
    fn default() -> Self {
        Self {
            relay_prefix: DEFAULT_TOPIC_RELAY_PREFIX.to_owned(),
            status: DEFAULT_TOPIC_STATUS.to_owned(),
            availability: DEFAULT_TOPIC_AVAILABILITY.to_owned(),
        }
    }
}

impl Topics {
    /// Validates and builds a topic configuration. A trailing `/` on the prefix is ignored.
    pub fn new(
        relay_prefix: &str,
        status: &str,
        availability: &str,
    ) -> Result<Self, ProtocolError> {
        let relay_prefix = relay_prefix.trim().trim_end_matches('/');
        let status = status.trim();
        let availability = availability.trim();
        for topic in [relay_prefix, status, availability] {
            if topic.is_empty() {
                return Err(ProtocolError::EmptyTopic);
            }
            if topic.contains(['+', '#']) {
                return Err(ProtocolError::WildcardInTopic(topic.to_owned()));
            }
        }
        // The firmware subscribes to `<prefix>/+`, so a topic it publishes one level under the
        // prefix would loop back to it. Reject anything under the prefix to be safe.
        for topic in [status, availability] {
            if topic.starts_with(&format!("{relay_prefix}/")) {
                return Err(ProtocolError::StatusUnderRelayPrefix {
                    status: topic.to_owned(),
                    prefix: relay_prefix.to_owned(),
                });
            }
        }
        if status == availability {
            return Err(ProtocolError::DuplicateTopic(status.to_owned()));
        }
        Ok(Self {
            relay_prefix: relay_prefix.to_owned(),
            status: status.to_owned(),
            availability: availability.to_owned(),
        })
    }

    pub fn relay_prefix(&self) -> &str {
        &self.relay_prefix
    }

    /// The topic to subscribe to for board status.
    pub fn status(&self) -> &str {
        &self.status
    }

    /// The topic to subscribe to for board availability (`online`/`offline`).
    pub fn availability(&self) -> &str {
        &self.availability
    }

    /// The command topic for 1-based `relay`, checked against the relay count from the last
    /// status (`Status::relays.len()`). The firmware rejects out-of-range relays anyway, but the
    /// app should never send them.
    pub fn command_topic(&self, relay: u8, relay_count: usize) -> Result<String, ProtocolError> {
        if relay == 0 || usize::from(relay) > relay_count {
            return Err(ProtocolError::RelayOutOfRange {
                relay,
                count: relay_count,
            });
        }
        Ok(format!("{}/{relay}", self.relay_prefix))
    }
}

/// A command for one relay, sent as the payload on its command topic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    On,
    Off,
    Toggle,
}

impl Command {
    pub fn payload(self) -> &'static str {
        match self {
            Self::On => "on",
            Self::Off => "off",
            Self::Toggle => "toggle",
        }
    }
}

impl fmt::Display for Command {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.payload())
    }
}

/// The state of one relay as reported by the board.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RelayState {
    On,
    Off,
}

impl RelayState {
    pub fn is_on(self) -> bool {
        self == Self::On
    }
}

/// Why the board published a status message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    SwitchOn,
    SwitchOff,
    SwitchToggle,
    Connected,
    Heartbeat,
    RejectedInvalidRelay,
    RejectedInvalidCommand,
    /// A reason this app doesn't know yet (newer firmware). The relay states are still valid.
    #[serde(other)]
    Unknown,
}

impl Reason {
    pub fn is_rejection(self) -> bool {
        matches!(
            self,
            Self::RejectedInvalidRelay | Self::RejectedInvalidCommand
        )
    }
}

/// One message on the status topic, e.g.
/// `{"relays":["on","off"],"relay":1,"reason":"switch_on"}`.
///
/// Every message is a full snapshot, so applying a duplicate (QoS 1) is harmless.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Status {
    /// `relays[i]` is relay `i + 1`. The length is the board's relay count.
    pub relays: Vec<RelayState>,
    /// The relay this event was about: `None` for heartbeat, connected and
    /// rejected_invalid_relay.
    pub relay: Option<u8>,
    pub reason: Reason,
}

impl Status {
    /// Parses a status payload. Rejects an empty relay list and a `relay` outside it.
    pub fn parse(payload: &[u8]) -> Result<Self, ProtocolError> {
        let status: Self = serde_json::from_slice(payload)
            .map_err(|e| ProtocolError::InvalidStatus(e.to_string()))?;
        if status.relays.is_empty() {
            return Err(ProtocolError::InvalidStatus("relays is empty".to_owned()));
        }
        if let Some(relay) = status.relay
            && (relay == 0 || usize::from(relay) > status.relays.len())
        {
            return Err(ProtocolError::InvalidStatus(format!(
                "relay {relay} is outside 1..={}",
                status.relays.len()
            )));
        }
        Ok(status)
    }

    /// A message to show the user when the board rejected a command, else `None`.
    pub fn rejection_message(&self) -> Option<String> {
        match (self.reason, self.relay) {
            (Reason::RejectedInvalidRelay, _) => {
                Some("Board rejected the command: invalid relay number".to_owned())
            }
            (Reason::RejectedInvalidCommand, Some(relay)) => Some(format!(
                "Board rejected the command for relay {relay}: invalid command"
            )),
            (Reason::RejectedInvalidCommand, None) => {
                Some("Board rejected the command: invalid command".to_owned())
            }
            _ => None,
        }
    }
}

/// The board's availability as announced on the availability topic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Availability {
    /// Published (retained) by the board each time it connects.
    Online,
    /// The board's Last Will: the broker publishes it when the board drops off.
    Offline,
}

impl Availability {
    pub fn parse(payload: &[u8]) -> Result<Self, ProtocolError> {
        match std::str::from_utf8(payload).map(str::trim) {
            Ok("online") => Ok(Self::Online),
            Ok("offline") => Ok(Self::Offline),
            _ => Err(ProtocolError::InvalidStatus(format!(
                "availability must be online or offline, got {:?}",
                String::from_utf8_lossy(payload)
            ))),
        }
    }
}

/// Whether the board is reachable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Liveness {
    /// No status received yet. With a retained status this lasts only until the subscription
    /// is acknowledged; with older firmware (not retained) up to ~30s.
    Unknown,
    Online,
    Offline,
}

impl Liveness {
    /// `availability` is the last message on the availability topic since (re)connecting, if any
    /// (older firmware has none). `since_last_status` is `None` if no status has arrived since
    /// (re)connecting.
    ///
    /// The Last Will makes a dropped board show as offline within ~22s. The heartbeat rule stays
    /// as a backstop for a board that is connected but no longer publishing status.
    pub fn evaluate(
        availability: Option<Availability>,
        since_last_status: Option<Duration>,
    ) -> Self {
        if availability == Some(Availability::Offline) {
            return Self::Offline;
        }
        match since_last_status {
            None => Self::Unknown,
            Some(elapsed) if elapsed > OFFLINE_AFTER => Self::Offline,
            Some(_) => Self::Online,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(json: &str) -> Result<Status, ProtocolError> {
        Status::parse(json.as_bytes())
    }

    // --- Status parsing: the exact payloads the firmware's publish_status() produces ---

    #[test]
    fn parses_switch_on() {
        let s = parse(r#"{"relays":["on","off"],"relay":1,"reason":"switch_on"}"#).unwrap();
        assert_eq!(s.relays, vec![RelayState::On, RelayState::Off]);
        assert_eq!(s.relay, Some(1));
        assert_eq!(s.reason, Reason::SwitchOn);
        assert_eq!(s.rejection_message(), None);
    }

    #[test]
    fn parses_heartbeat() {
        let s = parse(r#"{"relays":["on","off"],"relay":null,"reason":"heartbeat"}"#).unwrap();
        assert_eq!(s.relay, None);
        assert_eq!(s.reason, Reason::Heartbeat);
    }

    #[test]
    fn parses_every_known_reason() {
        for (text, reason) in [
            ("switch_on", Reason::SwitchOn),
            ("switch_off", Reason::SwitchOff),
            ("switch_toggle", Reason::SwitchToggle),
            ("connected", Reason::Connected),
            ("heartbeat", Reason::Heartbeat),
            ("rejected_invalid_relay", Reason::RejectedInvalidRelay),
            ("rejected_invalid_command", Reason::RejectedInvalidCommand),
        ] {
            let json = format!(r#"{{"relays":["off"],"relay":null,"reason":"{text}"}}"#);
            assert_eq!(parse(&json).unwrap().reason, reason, "{text}");
        }
    }

    #[test]
    fn unknown_reason_still_parses() {
        let s = parse(r#"{"relays":["on"],"relay":null,"reason":"brownout"}"#).unwrap();
        assert_eq!(s.reason, Reason::Unknown);
        assert_eq!(s.relays, vec![RelayState::On]);
    }

    #[test]
    fn relay_count_follows_array_length() {
        let s =
            parse(r#"{"relays":["on","off","off","on"],"relay":4,"reason":"switch_on"}"#).unwrap();
        assert_eq!(s.relays.len(), 4);
    }

    #[test]
    fn rejected_invalid_relay_has_null_relay() {
        let s = parse(r#"{"relays":["off","off"],"relay":null,"reason":"rejected_invalid_relay"}"#)
            .unwrap();
        assert!(s.reason.is_rejection());
        assert_eq!(
            s.rejection_message().as_deref(),
            Some("Board rejected the command: invalid relay number")
        );
    }

    #[test]
    fn rejected_invalid_command_names_the_relay() {
        let s = parse(r#"{"relays":["off","off"],"relay":2,"reason":"rejected_invalid_command"}"#)
            .unwrap();
        assert!(s.reason.is_rejection());
        assert_eq!(
            s.rejection_message().as_deref(),
            Some("Board rejected the command for relay 2: invalid command")
        );
    }

    #[test]
    fn rejects_malformed_payloads() {
        for bad in [
            "",
            "not json",
            r#"{"relays":["on"],"relay":null}"#,      // no reason
            r#"{"relay":null,"reason":"heartbeat"}"#, // no relays
            r#"{"relays":["maybe"],"relay":null,"reason":"heartbeat"}"#, // bad state
            r#"{"relays":[],"relay":null,"reason":"heartbeat"}"#, // empty
            r#"{"relays":["on","off"],"relay":3,"reason":"switch_on"}"#, // relay out of range
            r#"{"relays":["on","off"],"relay":0,"reason":"switch_on"}"#, // relay 0
            r#"{"relays":["on","off"],"relay":-1,"reason":"switch_on"}"#, // negative
        ] {
            assert!(
                matches!(parse(bad), Err(ProtocolError::InvalidStatus(_))),
                "should reject {bad:?}"
            );
        }
    }

    #[test]
    fn ignores_unknown_fields() {
        let s =
            parse(r#"{"relays":["on"],"relay":null,"reason":"heartbeat","uptime":12}"#).unwrap();
        assert_eq!(s.reason, Reason::Heartbeat);
    }

    // --- Topics ---

    #[test]
    fn default_topics_match_firmware() {
        let t = Topics::default();
        assert_eq!(t.relay_prefix(), "esp32/relay");
        assert_eq!(t.status(), "esp32/relay_status");
        assert_eq!(t.availability(), "esp32/relay_online");
        assert_eq!(
            Topics::new("esp32/relay", "esp32/relay_status", "esp32/relay_online").unwrap(),
            t
        );
    }

    #[test]
    fn builds_command_topics_within_relay_count() {
        let t = Topics::default();
        assert_eq!(t.command_topic(1, 2).unwrap(), "esp32/relay/1");
        assert_eq!(t.command_topic(2, 2).unwrap(), "esp32/relay/2");
        assert_eq!(
            t.command_topic(3, 2),
            Err(ProtocolError::RelayOutOfRange { relay: 3, count: 2 })
        );
        assert_eq!(
            t.command_topic(0, 2),
            Err(ProtocolError::RelayOutOfRange { relay: 0, count: 2 })
        );
        // Before the first status the relay count is unknown (0): nothing may be sent.
        assert!(t.command_topic(1, 0).is_err());
    }

    #[test]
    fn trailing_slash_on_prefix_is_ignored() {
        let t = Topics::new("home/relay/", "home/status", "home/online").unwrap();
        assert_eq!(t.command_topic(1, 1).unwrap(), "home/relay/1");
    }

    #[test]
    fn status_topic_under_relay_prefix_is_rejected() {
        assert!(matches!(
            Topics::new("esp32/relay", "esp32/relay/status", "esp32/online"),
            Err(ProtocolError::StatusUnderRelayPrefix { .. })
        ));
        // A sibling that merely shares the prefix text is fine (the firmware default).
        assert!(Topics::new("esp32/relay", "esp32/relay_status", "esp32/relay_online").is_ok());
    }

    #[test]
    fn status_and_availability_must_differ() {
        assert_eq!(
            Topics::new("p", "same", "same"),
            Err(ProtocolError::DuplicateTopic("same".to_owned()))
        );
    }

    #[test]
    fn availability_under_relay_prefix_is_rejected() {
        assert!(matches!(
            Topics::new("esp32/relay", "esp32/relay_status", "esp32/relay/online"),
            Err(ProtocolError::StatusUnderRelayPrefix { .. })
        ));
    }

    #[test]
    fn empty_or_wildcard_topics_are_rejected() {
        assert_eq!(Topics::new("", "s", "a"), Err(ProtocolError::EmptyTopic));
        assert_eq!(Topics::new("p", "  ", "a"), Err(ProtocolError::EmptyTopic));
        assert!(matches!(
            Topics::new("esp32/+", "s", "a"),
            Err(ProtocolError::WildcardInTopic(_))
        ));
        assert!(matches!(
            Topics::new("p", "esp32/#", "a"),
            Err(ProtocolError::WildcardInTopic(_))
        ));
    }

    #[test]
    fn command_payloads_match_firmware() {
        assert_eq!(Command::On.payload(), "on");
        assert_eq!(Command::Off.payload(), "off");
        assert_eq!(Command::Toggle.payload(), "toggle");
        assert_eq!(Command::Toggle.to_string(), "toggle");
    }

    // --- Availability and the offline rule ---

    #[test]
    fn parses_availability() {
        assert_eq!(
            Availability::parse(b"online").unwrap(),
            Availability::Online
        );
        assert_eq!(
            Availability::parse(b"offline\n").unwrap(),
            Availability::Offline
        );
        assert!(Availability::parse(b"ONLINE").is_err());
        assert!(Availability::parse(b"").is_err());
        assert!(Availability::parse(&[0xff]).is_err());
    }

    #[test]
    fn liveness_is_unknown_before_first_status() {
        assert_eq!(Liveness::evaluate(None, None), Liveness::Unknown);
        assert_eq!(
            Liveness::evaluate(Some(Availability::Online), None),
            Liveness::Unknown
        );
    }

    #[test]
    fn last_will_means_offline_immediately() {
        let fresh = Some(Duration::from_secs(1));
        assert_eq!(
            Liveness::evaluate(Some(Availability::Offline), fresh),
            Liveness::Offline
        );
        assert_eq!(
            Liveness::evaluate(Some(Availability::Offline), None),
            Liveness::Offline
        );
    }

    #[test]
    fn heartbeat_rule_still_applies_when_online_or_without_availability() {
        let secs = |s| Some(Duration::from_secs(s));
        for availability in [None, Some(Availability::Online)] {
            assert_eq!(Liveness::evaluate(availability, secs(0)), Liveness::Online);
            assert_eq!(Liveness::evaluate(availability, secs(31)), Liveness::Online);
            assert_eq!(Liveness::evaluate(availability, secs(70)), Liveness::Online);
            assert_eq!(
                Liveness::evaluate(availability, Some(Duration::from_millis(70_001))),
                Liveness::Offline
            );
        }
    }
}
