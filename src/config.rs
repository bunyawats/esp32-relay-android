//! Compile-time configuration from `cfg.toml` (gitignored; see `cfg.toml.example`).

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};

use crate::protocol::{ProtocolError, Topics};

#[toml_cfg::toml_config]
pub struct Config {
    #[default("mqtt-broker.local")]
    broker_host: &'static str,
    #[default(1883)]
    broker_port: u16,
    #[default("esp32-relay-android")]
    client_id_prefix: &'static str,
    #[default("esp32/relay")]
    topic_relay_prefix: &'static str,
    #[default("esp32/relay_status")]
    topic_status: &'static str,
}

/// Validated runtime settings for the MQTT connection.
#[derive(Debug, Clone)]
pub struct Settings {
    pub broker_host: String,
    pub broker_port: u16,
    pub client_id: String,
    pub topics: Topics,
}

impl Settings {
    pub fn from_config(cfg: &Config) -> Result<Self, ProtocolError> {
        Ok(Self {
            broker_host: cfg.broker_host.to_owned(),
            broker_port: cfg.broker_port,
            client_id: format!("{}-{:08x}", cfg.client_id_prefix, random_u32()),
            topics: Topics::new(cfg.topic_relay_prefix, cfg.topic_status)?,
        })
    }
}

/// A random suffix without an extra dependency: `RandomState` is seeded randomly per process.
fn random_u32() -> u32 {
    let mut hasher = RandomState::new().build_hasher();
    hasher.write_u8(0);
    hasher.finish() as u32
}
