//! Compile-time defaults from `cfg.toml` (gitignored; see `cfg.toml.example`). The user can
//! override them on the settings screen (see `settings.rs`).

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};

use crate::settings::StoredSettings;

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
    #[default("esp32/relay_online")]
    topic_availability: &'static str,
}

/// Default settings from `cfg.toml`, keeping `client_id` if one exists already.
pub fn default_settings(client_id: Option<&str>) -> StoredSettings {
    StoredSettings {
        broker_host: CONFIG.broker_host.to_owned(),
        broker_port: CONFIG.broker_port,
        topic_relay_prefix: CONFIG.topic_relay_prefix.to_owned(),
        topic_status: CONFIG.topic_status.to_owned(),
        topic_availability: CONFIG.topic_availability.to_owned(),
        client_id: client_id.map_or_else(new_client_id, str::to_owned),
        relays: Vec::new(),
    }
}

/// A unique client ID: the configured prefix plus a random suffix. If the app reused the
/// firmware's client ID, the broker would kick one of them off.
pub fn new_client_id() -> String {
    format!("{}-{:08x}", CONFIG.client_id_prefix, random_u32())
}

/// A random number without an extra dependency: `RandomState` is seeded randomly per process.
fn random_u32() -> u32 {
    let mut hasher = RandomState::new().build_hasher();
    hasher.write_u8(0);
    hasher.finish() as u32
}
