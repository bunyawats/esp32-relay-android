//! The board's BLE configuration contract (firmware `docs/ble-config.md`, "GATT interface"):
//! parsing `info` and `result`, and building the `settings` write from the edit form.
//! Plain Rust, no Android imports, so it is unit-tested on the host.
//!
//! The validation rules mirror the firmware's `src/settings.rs`; the board still has the final
//! word and answers a bad write with a `rejected` result.

use serde::{Deserialize, Serialize};

/// The configuration service, advertised so the app can scan by it.
pub const SERVICE_UUID: u128 = 0x5e2a0000_7c1b_4d0e_9a51_3f7b2c8d1e00;
/// Read, encrypted: the board's settings and state as JSON.
pub const INFO_UUID: u128 = 0x5e2a0001_7c1b_4d0e_9a51_3f7b2c8d1e00;
/// Write, encrypted: a JSON object with only the fields to change.
pub const SETTINGS_UUID: u128 = 0x5e2a0002_7c1b_4d0e_9a51_3f7b2c8d1e00;
/// Read and notify: the outcome of the last `settings` write.
pub const RESULT_UUID: u128 = 0x5e2a0003_7c1b_4d0e_9a51_3f7b2c8d1e00;

/// The `proto` this app understands. A board reporting a newer one is refused.
pub const PROTO: u32 = 1;
/// The largest `settings` write the board accepts.
pub const MAX_WRITE: usize = 512;

const SSID_MAX: usize = 32;
const PASS_MIN: usize = 8;
const PASS_MAX: usize = 63;
const HOST_MAX: usize = 253;
const LABEL_MAX: usize = 63;
const CLIENT_ID_MAX: usize = 64;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum BleProtoError {
    #[error("not UTF-8")]
    NotUtf8,
    #[error("bad JSON: {0}")]
    Json(String),
    #[error("the board speaks protocol {0}, this app only knows {PROTO}; update the app")]
    UnsupportedProto(u32),
}

/// The `info` characteristic. Unknown fields are ignored, so the board can add some without a
/// new `proto`.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Info {
    pub proto: u32,
    pub fw: String,
    pub mac: String,
    pub settings: BoardSettings,
    pub source: Source,
    pub state: BoardState,
    pub window: WindowReason,
}

/// The board's current settings. The WiFi password is never readable.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct BoardSettings {
    pub wifi_ssid: String,
    pub wifi_pass_set: bool,
    pub mqtt_host: String,
    pub mqtt_port: u16,
    pub mqtt_client_id: String,
}

/// Where the board's settings come from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    /// Saved over BLE (NVS).
    Saved,
    /// The firmware's cfg.toml defaults only.
    Defaults,
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct BoardState {
    /// `up` or `down`.
    pub wifi: String,
    pub ip: Option<String>,
    /// `subscribed` or `disconnected`.
    pub mqtt: String,
}

/// Why the board's configuration window is open.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WindowReason {
    /// IO0 was held.
    Button,
    /// WiFi or MQTT was down for 3 minutes.
    Auto,
    #[serde(other)]
    Unknown,
}

/// Parses `info`, refusing a `proto` newer than this app knows.
pub fn parse_info(data: &[u8]) -> Result<Info, BleProtoError> {
    let text = std::str::from_utf8(data).map_err(|_| BleProtoError::NotUtf8)?;
    // Check proto before the shape: a newer board may have changed the rest.
    let value: serde_json::Value =
        serde_json::from_str(text).map_err(|e| BleProtoError::Json(e.to_string()))?;
    let proto = value
        .get("proto")
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| BleProtoError::Json("missing proto".into()))?;
    if proto > u64::from(PROTO) {
        return Err(BleProtoError::UnsupportedProto(
            u32::try_from(proto).unwrap_or(u32::MAX),
        ));
    }
    serde_json::from_value(value).map_err(|e| BleProtoError::Json(e.to_string()))
}

/// The `result` characteristic.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(tag = "status", rename_all = "lowercase")]
pub enum WriteResult {
    /// Saved; the board restarts after `restart_ms`, so the connection drops. That is success.
    Saved { restart_ms: u64 },
    /// Bad input, nothing saved. `field` is `None` for bad JSON or an unknown field.
    Rejected {
        #[serde(default)]
        field: Option<String>,
        reason: String,
    },
    /// The board couldn't save (an NVS error).
    Error { reason: String },
}

impl WriteResult {
    /// A line for the UI.
    pub fn message(&self) -> String {
        match self {
            Self::Saved { restart_ms } => {
                format!(
                    "Saved. The board restarts in {:.1} s.",
                    *restart_ms as f64 / 1000.0
                )
            }
            Self::Rejected {
                field: Some(field),
                reason,
            } => format!("The board rejected {}: {reason}", field_label(field)),
            Self::Rejected {
                field: None,
                reason,
            } => format!("The board rejected the change: {reason}"),
            Self::Error { reason } => format!("The board could not save: {reason}"),
        }
    }
}

/// Parses `result`. The board's initial value is `{}`, which is `Ok(None)`.
pub fn parse_result(data: &[u8]) -> Result<Option<WriteResult>, BleProtoError> {
    let text = std::str::from_utf8(data).map_err(|_| BleProtoError::NotUtf8)?;
    let value: serde_json::Value =
        serde_json::from_str(text).map_err(|e| BleProtoError::Json(e.to_string()))?;
    if value.as_object().is_some_and(serde_json::Map::is_empty) {
        return Ok(None);
    }
    serde_json::from_value(value)
        .map(Some)
        .map_err(|e| BleProtoError::Json(e.to_string()))
}

/// The `settings` write: only the fields that change.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct SettingsPatch {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wifi_ssid: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wifi_pass: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mqtt_host: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mqtt_port: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mqtt_client_id: Option<String>,
}

impl SettingsPatch {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// The bytes to write to `settings`.
    pub fn to_json(&self) -> String {
        // A struct of strings and a u16 always serializes.
        serde_json::to_string(self).unwrap_or_default()
    }

    /// The broker the board will use after this patch, if the patch changes it. The app offers
    /// to switch its own broker setting to match.
    pub fn new_broker(&self, current: &BoardSettings) -> Option<(String, u16)> {
        if self.mqtt_host.is_none() && self.mqtt_port.is_none() {
            return None;
        }
        Some((
            self.mqtt_host
                .clone()
                .unwrap_or_else(|| current.mqtt_host.clone()),
            self.mqtt_port.unwrap_or(current.mqtt_port),
        ))
    }
}

/// The edit form as typed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SettingsForm {
    pub wifi_ssid: String,
    /// Empty keeps the board's current password (it can't be read back).
    pub wifi_pass: String,
    /// Switch to an open network: sends an empty password. `wifi_pass` must be empty.
    pub open_network: bool,
    pub mqtt_host: String,
    pub mqtt_port: String,
    pub mqtt_client_id: String,
}

impl SettingsForm {
    /// The form filled from the board's current settings.
    pub fn from_board(s: &BoardSettings) -> Self {
        Self {
            wifi_ssid: s.wifi_ssid.clone(),
            wifi_pass: String::new(),
            open_network: false,
            mqtt_host: s.mqtt_host.clone(),
            mqtt_port: s.mqtt_port.to_string(),
            mqtt_client_id: s.mqtt_client_id.clone(),
        }
    }
}

/// A form field that failed validation, named as in the JSON.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{}: {reason}", field_label(.field))]
pub struct Invalid {
    pub field: &'static str,
    pub reason: &'static str,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum FormError {
    #[error("{0}")]
    Invalid(Invalid),
    #[error("nothing changed")]
    NothingChanged,
    #[error("the change is longer than {MAX_WRITE} bytes")]
    TooLong,
}

/// Validates the form and builds the write with only the fields that differ from `current`.
/// SSID and password are taken as typed (spaces are allowed there); host, port and client ID
/// are trimmed.
pub fn build_patch(
    current: &BoardSettings,
    form: &SettingsForm,
) -> Result<SettingsPatch, FormError> {
    let host = form.mqtt_host.trim();
    let client_id = form.mqtt_client_id.trim();
    validate_ssid(&form.wifi_ssid)?;
    if form.open_network && !form.wifi_pass.is_empty() {
        return Err(invalid("wifi_pass", "must be empty for an open network").into());
    }
    if !form.wifi_pass.is_empty() {
        validate_pass(&form.wifi_pass)?;
    }
    validate_host(host)?;
    let port = parse_port(&form.mqtt_port)?;
    validate_client_id(client_id)?;

    let changed = |new: &str, old: &str| (new != old).then(|| new.to_owned());
    let patch = SettingsPatch {
        wifi_ssid: changed(&form.wifi_ssid, &current.wifi_ssid),
        wifi_pass: if form.open_network {
            Some(String::new())
        } else {
            (!form.wifi_pass.is_empty()).then(|| form.wifi_pass.clone())
        },
        mqtt_host: changed(host, &current.mqtt_host),
        mqtt_port: (port != current.mqtt_port).then_some(port),
        mqtt_client_id: changed(client_id, &current.mqtt_client_id),
    };
    if patch.is_empty() {
        return Err(FormError::NothingChanged);
    }
    if patch.to_json().len() > MAX_WRITE {
        return Err(FormError::TooLong);
    }
    Ok(patch)
}

impl From<Invalid> for FormError {
    fn from(e: Invalid) -> Self {
        Self::Invalid(e)
    }
}

fn invalid(field: &'static str, reason: &'static str) -> Invalid {
    Invalid { field, reason }
}

/// A name for the UI.
pub fn field_label(field: &str) -> &str {
    match field {
        "wifi_ssid" => "WiFi network",
        "wifi_pass" => "WiFi password",
        "mqtt_host" => "broker host",
        "mqtt_port" => "broker port",
        "mqtt_client_id" => "client ID",
        other => other,
    }
}

fn validate_ssid(ssid: &str) -> Result<(), Invalid> {
    if ssid.is_empty() || ssid.len() > SSID_MAX {
        return Err(invalid("wifi_ssid", "must be 1-32 bytes"));
    }
    Ok(())
}

fn validate_pass(pass: &str) -> Result<(), Invalid> {
    if !(PASS_MIN..=PASS_MAX).contains(&pass.len()) {
        return Err(invalid("wifi_pass", "must be 8-63 bytes"));
    }
    Ok(())
}

/// A DNS hostname or an IPv4 address: 1-253 chars of letters, digits, '-' and '.', with no
/// empty label and no label starting or ending with '-'. Same rule as the firmware.
fn validate_host(host: &str) -> Result<(), Invalid> {
    let bad = invalid("mqtt_host", "must be a hostname or IPv4 address");
    if host.is_empty() || host.len() > HOST_MAX {
        return Err(bad);
    }
    let labels_ok = host.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= LABEL_MAX
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
    });
    if labels_ok { Ok(()) } else { Err(bad) }
}

fn parse_port(text: &str) -> Result<u16, Invalid> {
    match text.trim().parse::<u16>() {
        Ok(port) if port > 0 => Ok(port),
        _ => Err(invalid("mqtt_port", "must be 1-65535")),
    }
}

fn validate_client_id(id: &str) -> Result<(), Invalid> {
    if id.is_empty() || id.len() > CLIENT_ID_MAX || id.chars().any(char::is_control) {
        return Err(invalid(
            "mqtt_client_id",
            "must be 1-64 bytes without control characters",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Read from relay-setup-7740 by the spike on 2026-12-16.
    const BOARD_INFO: &str = r#"{"fw":"1cc69cb","mac":"70:4b:ca:5b:77:40","proto":1,"settings":{"mqtt_client_id":"esp32-relay","mqtt_host":"mqtt-broker.local","mqtt_port":1883,"wifi_pass_set":true,"wifi_ssid":"Singchai"},"source":"defaults","state":{"ip":"192.168.1.38","mqtt":"subscribed","wifi":"up"},"window":"button"}"#;

    fn board() -> BoardSettings {
        parse_info(BOARD_INFO.as_bytes()).unwrap().settings
    }

    fn form() -> SettingsForm {
        SettingsForm::from_board(&board())
    }

    #[test]
    fn parses_board_info() {
        let info = parse_info(BOARD_INFO.as_bytes()).unwrap();
        assert_eq!(info.proto, 1);
        assert_eq!(info.fw, "1cc69cb");
        assert_eq!(info.settings.mqtt_port, 1883);
        assert!(info.settings.wifi_pass_set);
        assert_eq!(info.source, Source::Defaults);
        assert_eq!(info.state.ip.as_deref(), Some("192.168.1.38"));
        assert_eq!(info.state.mqtt, "subscribed");
        assert_eq!(info.window, WindowReason::Button);
    }

    #[test]
    fn info_tolerates_null_ip_unknown_values_and_extra_fields() {
        let text = BOARD_INFO
            .replace(r#""ip":"192.168.1.38""#, r#""ip":null"#)
            .replace(r#""window":"button""#, r#""window":"schedule""#)
            .replace(r#""proto":1"#, r#""proto":1,"uptime":12"#);
        let info = parse_info(text.as_bytes()).unwrap();
        assert_eq!(info.state.ip, None);
        assert_eq!(info.window, WindowReason::Unknown);
    }

    #[test]
    fn refuses_newer_proto_even_with_a_new_shape() {
        assert_eq!(
            parse_info(br#"{"proto":2,"something":"else"}"#),
            Err(BleProtoError::UnsupportedProto(2))
        );
        assert!(matches!(parse_info(b"{}"), Err(BleProtoError::Json(_))));
        assert!(matches!(parse_info(b"nope"), Err(BleProtoError::Json(_))));
        assert_eq!(parse_info(&[0xff]), Err(BleProtoError::NotUtf8));
    }

    #[test]
    fn parses_results() {
        assert_eq!(
            parse_result(br#"{"status":"saved","restart_ms":1000}"#),
            Ok(Some(WriteResult::Saved { restart_ms: 1000 }))
        );
        // As the board sent it in the spike.
        let rejected = parse_result(
            br#"{"field":"mqtt_port","reason":"must be 1-65535","status":"rejected"}"#,
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            rejected.message(),
            "The board rejected broker port: must be 1-65535"
        );
        assert_eq!(
            parse_result(br#"{"status":"rejected","field":null,"reason":"bad JSON"}"#),
            Ok(Some(WriteResult::Rejected {
                field: None,
                reason: "bad JSON".into()
            }))
        );
        assert_eq!(
            parse_result(br#"{"status":"error","reason":"ESP_FAIL"}"#),
            Ok(Some(WriteResult::Error {
                reason: "ESP_FAIL".into()
            }))
        );
        assert_eq!(parse_result(b"{}"), Ok(None));
        assert!(parse_result(br#"{"status":"maybe"}"#).is_err());
    }

    #[test]
    fn unchanged_form_is_nothing_to_send() {
        assert_eq!(
            build_patch(&board(), &form()),
            Err(FormError::NothingChanged)
        );
    }

    #[test]
    fn sends_only_changed_fields() {
        let mut f = form();
        f.mqtt_host = " 192.168.1.40 ".into();
        let patch = build_patch(&board(), &f).unwrap();
        assert_eq!(patch.to_json(), r#"{"mqtt_host":"192.168.1.40"}"#);
        assert_eq!(
            patch.new_broker(&board()),
            Some(("192.168.1.40".into(), 1883))
        );
    }

    #[test]
    fn password_is_sent_only_when_typed() {
        let mut f = form();
        f.mqtt_client_id = "esp32-relay-2".into();
        assert_eq!(
            build_patch(&board(), &f).unwrap().to_json(),
            r#"{"mqtt_client_id":"esp32-relay-2"}"#
        );
        f.wifi_pass = "new password".into();
        let json = build_patch(&board(), &f).unwrap().to_json();
        assert!(json.contains(r#""wifi_pass":"new password""#), "{json}");
        assert_eq!(
            build_patch(&board(), &f).unwrap().new_broker(&board()),
            None
        );
    }

    #[test]
    fn open_network_sends_an_empty_password() {
        let mut f = form();
        f.open_network = true;
        assert_eq!(
            build_patch(&board(), &f).unwrap().to_json(),
            r#"{"wifi_pass":""}"#
        );
        f.wifi_pass = "password1".into();
        assert!(matches!(
            build_patch(&board(), &f),
            Err(FormError::Invalid(Invalid {
                field: "wifi_pass",
                ..
            }))
        ));
    }

    #[test]
    fn rejects_what_the_board_would_reject() {
        type Case = (fn(&mut SettingsForm), &'static str);
        let cases: [Case; 8] = [
            (|f| f.wifi_ssid.clear(), "wifi_ssid"),
            (|f| f.wifi_ssid = "x".repeat(33), "wifi_ssid"),
            (|f| f.wifi_pass = "short".into(), "wifi_pass"),
            (|f| f.wifi_pass = "x".repeat(64), "wifi_pass"),
            (|f| f.mqtt_host = "bad host".into(), "mqtt_host"),
            (|f| f.mqtt_port = "0".into(), "mqtt_port"),
            (|f| f.mqtt_port = "70000".into(), "mqtt_port"),
            (|f| f.mqtt_client_id = "x".repeat(65), "mqtt_client_id"),
        ];
        for (change, field) in cases {
            let mut f = form();
            change(&mut f);
            match build_patch(&board(), &f) {
                Err(FormError::Invalid(e)) => assert_eq!(e.field, field, "{f:?}"),
                other => panic!("{f:?}: expected {field} invalid, got {other:?}"),
            }
        }
    }

    #[test]
    fn checks_hostnames_like_the_firmware() {
        for ok in ["mqtt-broker.local", "192.168.1.40", "a", "x1.y2.z3"] {
            assert!(validate_host(ok).is_ok(), "{ok}");
        }
        for bad in ["", "-a.local", "a-.local", "a..b", "a_b", "a b", ".local"] {
            assert!(validate_host(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn port_change_offers_the_new_broker() {
        let mut f = form();
        f.mqtt_port = "1884".into();
        let patch = build_patch(&board(), &f).unwrap();
        assert_eq!(patch.to_json(), r#"{"mqtt_port":1884}"#);
        assert_eq!(
            patch.new_broker(&board()),
            Some(("mqtt-broker.local".into(), 1884))
        );
    }

    #[test]
    fn invalid_message_uses_ui_names() {
        let e = invalid("mqtt_port", "must be 1-65535");
        assert_eq!(e.to_string(), "broker port: must be 1-65535");
    }
}
