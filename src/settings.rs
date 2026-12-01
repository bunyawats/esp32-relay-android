//! Broker settings the user can edit, persisted as JSON in the app's internal storage.
//!
//! Platform-independent (no Slint or Android imports) so it is unit-tested on the host. The
//! Android layer passes `AndroidApp::internal_data_path()` as the directory.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::protocol::{DEFAULT_TOPIC_AVAILABILITY, ProtocolError, Topics};

/// File name inside the app's data directory.
pub const SETTINGS_FILE: &str = "settings.json";

#[derive(Debug, thiserror::Error)]
pub enum SettingsError {
    #[error("broker host must not be empty")]
    EmptyHost,
    #[error("broker host must be a hostname or IP, without mqtt:// or a port: {0:?}")]
    BadHost(String),
    #[error("port must be a number from 1 to 65535: {0:?}")]
    BadPort(String),
    #[error(transparent)]
    Topics(#[from] ProtocolError),
    #[error("could not read or write {path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("settings file {path} is corrupt: {source}")]
    Corrupt {
        path: PathBuf,
        source: serde_json::Error,
    },
}

/// What is saved on disk. Fields are kept as entered; `validate` turns them into `Settings`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredSettings {
    pub broker_host: String,
    pub broker_port: u16,
    pub topic_relay_prefix: String,
    pub topic_status: String,
    /// Added with milestone 6; files saved before that don't have it.
    #[serde(default = "default_topic_availability")]
    pub topic_availability: String,
    /// Generated once per install and kept, so the broker always sees the same unique client.
    pub client_id: String,
}

fn default_topic_availability() -> String {
    DEFAULT_TOPIC_AVAILABILITY.to_owned()
}

/// Validated settings for the MQTT connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    pub broker_host: String,
    pub broker_port: u16,
    pub client_id: String,
    pub topics: Topics,
}

impl StoredSettings {
    /// Builds settings from text fields as typed in the settings screen, keeping `client_id`.
    pub fn from_form(
        host: &str,
        port: &str,
        topic_relay_prefix: &str,
        topic_status: &str,
        topic_availability: &str,
        client_id: &str,
    ) -> Result<Self, SettingsError> {
        let port_text = port.trim();
        let broker_port = match port_text.parse::<u16>() {
            Ok(p) if p != 0 => p,
            _ => return Err(SettingsError::BadPort(port_text.to_owned())),
        };
        let stored = Self {
            broker_host: host.trim().to_owned(),
            broker_port,
            topic_relay_prefix: topic_relay_prefix.trim().to_owned(),
            topic_status: topic_status.trim().to_owned(),
            topic_availability: topic_availability.trim().to_owned(),
            client_id: client_id.to_owned(),
        };
        stored.validate()?;
        Ok(stored)
    }

    pub fn validate(&self) -> Result<Settings, SettingsError> {
        let host = self.broker_host.trim();
        if host.is_empty() {
            return Err(SettingsError::EmptyHost);
        }
        // Catch pasted URLs ("mqtt://host:1883") and host:port; IPv6 literals aren't supported.
        if host.contains("://") || host.contains([':', '/', ' ']) {
            return Err(SettingsError::BadHost(host.to_owned()));
        }
        if self.broker_port == 0 {
            return Err(SettingsError::BadPort("0".to_owned()));
        }
        Ok(Settings {
            broker_host: host.to_owned(),
            broker_port: self.broker_port,
            client_id: self.client_id.clone(),
            topics: Topics::new(
                &self.topic_relay_prefix,
                &self.topic_status,
                &self.topic_availability,
            )?,
        })
    }
}

/// Loads settings from `dir`. `Ok(None)` if nothing has been saved yet.
pub fn load(dir: &Path) -> Result<Option<StoredSettings>, SettingsError> {
    let path = dir.join(SETTINGS_FILE);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(source) => return Err(SettingsError::Io { path, source }),
    };
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|source| SettingsError::Corrupt { path, source })
}

/// Saves settings to `dir` atomically (write a temp file, then rename over the old one), so a
/// crash mid-write never leaves a half-written file.
pub fn save(dir: &Path, settings: &StoredSettings) -> Result<(), SettingsError> {
    let io_err = |path: &Path| {
        let path = path.to_owned();
        move |source| SettingsError::Io { path, source }
    };
    fs::create_dir_all(dir).map_err(io_err(dir))?;
    let path = dir.join(SETTINGS_FILE);
    let tmp = dir.join(format!("{SETTINGS_FILE}.tmp"));
    let json = serde_json::to_vec_pretty(settings).map_err(|source| SettingsError::Corrupt {
        path: path.clone(),
        source,
    })?;
    {
        let mut file = fs::File::create(&tmp).map_err(io_err(&tmp))?;
        file.write_all(&json).map_err(io_err(&tmp))?;
        file.sync_all().map_err(io_err(&tmp))?;
    }
    fs::rename(&tmp, &path).map_err(io_err(&path))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> StoredSettings {
        StoredSettings {
            broker_host: "mqtt-broker.local".to_owned(),
            broker_port: 1883,
            topic_relay_prefix: "esp32/relay".to_owned(),
            topic_status: "esp32/relay_status".to_owned(),
            topic_availability: "esp32/relay_online".to_owned(),
            client_id: "esp32-relay-android-0000abcd".to_owned(),
        }
    }

    /// A fresh, empty directory under the system temp dir, removed on drop.
    struct TempDir(PathBuf);
    impl TempDir {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "esp32-relay-settings-{name}-{}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&dir);
            Self(dir)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn load_returns_none_when_nothing_saved() {
        let dir = TempDir::new("none");
        assert!(load(&dir.0).unwrap().is_none());
    }

    #[test]
    fn save_then_load_round_trips() {
        let dir = TempDir::new("roundtrip");
        save(&dir.0, &sample()).unwrap();
        assert_eq!(load(&dir.0).unwrap(), Some(sample()));
        // Saving again overwrites and leaves no temp file behind.
        let mut changed = sample();
        changed.broker_host = "192.168.1.40".to_owned();
        save(&dir.0, &changed).unwrap();
        assert_eq!(load(&dir.0).unwrap(), Some(changed));
        assert!(!dir.0.join(format!("{SETTINGS_FILE}.tmp")).exists());
    }

    #[test]
    fn corrupt_file_is_an_error() {
        let dir = TempDir::new("corrupt");
        fs::create_dir_all(&dir.0).unwrap();
        fs::write(dir.0.join(SETTINGS_FILE), b"{not json").unwrap();
        assert!(matches!(load(&dir.0), Err(SettingsError::Corrupt { .. })));
    }

    #[test]
    fn files_from_before_availability_get_the_default() {
        let dir = TempDir::new("old-format");
        fs::create_dir_all(&dir.0).unwrap();
        fs::write(
            dir.0.join(SETTINGS_FILE),
            br#"{"broker_host":"h","broker_port":1883,"topic_relay_prefix":"esp32/relay",
                "topic_status":"esp32/relay_status","client_id":"id"}"#,
        )
        .unwrap();
        let loaded = load(&dir.0).unwrap().unwrap();
        assert_eq!(loaded.topic_availability, "esp32/relay_online");
        assert_eq!(loaded.client_id, "id");
    }

    #[test]
    fn validate_accepts_hostnames_and_ips() {
        let s = sample().validate().unwrap();
        assert_eq!(s.broker_host, "mqtt-broker.local");
        assert_eq!(s.topics.status(), "esp32/relay_status");
        let mut ip = sample();
        ip.broker_host = " 192.168.1.40 ".to_owned();
        assert_eq!(ip.validate().unwrap().broker_host, "192.168.1.40");
    }

    #[test]
    fn validate_rejects_bad_hosts() {
        for bad in [
            "",
            "   ",
            "mqtt://host",
            "host:1883",
            "my host",
            "host/path",
        ] {
            let mut s = sample();
            s.broker_host = bad.to_owned();
            assert!(
                matches!(
                    s.validate(),
                    Err(SettingsError::EmptyHost | SettingsError::BadHost(_))
                ),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn validate_rejects_bad_topics() {
        let mut s = sample();
        s.topic_status = "esp32/relay/status".to_owned();
        assert!(matches!(
            s.validate(),
            Err(SettingsError::Topics(
                ProtocolError::StatusUnderRelayPrefix { .. }
            ))
        ));
    }

    #[test]
    fn from_form_parses_and_trims() {
        let s = StoredSettings::from_form(
            " 192.168.1.40 ",
            " 1884 ",
            "home/relay/",
            "home/status",
            "home/online",
            "id-1",
        )
        .unwrap();
        assert_eq!(s.broker_host, "192.168.1.40");
        assert_eq!(s.broker_port, 1884);
        assert_eq!(s.topic_relay_prefix, "home/relay/");
        assert_eq!(s.client_id, "id-1");
        assert_eq!(
            s.validate().unwrap().topics.command_topic(1, 1).unwrap(),
            "home/relay/1"
        );
    }

    #[test]
    fn from_form_rejects_bad_ports() {
        for bad in ["", "0", "65536", "-1", "abc", "18 83"] {
            assert!(
                matches!(
                    StoredSettings::from_form("h", bad, "p", "s", "a", "id"),
                    Err(SettingsError::BadPort(_))
                ),
                "{bad:?}"
            );
        }
    }
}
