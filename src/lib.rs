pub mod config;
pub mod mqtt;
pub mod protocol;

use std::rc::Rc;

use rumqttc::{AsyncClient, QoS};
use slint::{Model, ModelRc, SharedString, VecModel};

use crate::config::{CONFIG, Settings};
use crate::mqtt::{MqttEvent, MqttHandle};
use crate::protocol::{Command, Liveness, Reason, Status, Topics};

slint::include_modules!();

/// Creates the main window, starts the MQTT task, and runs the Slint event loop until the window
/// closes.
pub fn run() -> Result<(), slint::PlatformError> {
    let window = AppWindow::new()?;

    // Keep the handle alive while the event loop runs.
    let _mqtt = match start_mqtt(&window) {
        Ok(handle) => Some(handle),
        Err(e) => {
            log::error!("{e}");
            window.set_broker_text(SharedString::from(e));
            None
        }
    };

    window.run()
}

fn start_mqtt(window: &AppWindow) -> Result<MqttHandle, String> {
    let settings =
        Settings::from_config(&CONFIG).map_err(|e| format!("Invalid configuration: {e}"))?;
    window.set_broker_text(
        format!(
            "Connecting to {}:{}…",
            settings.broker_host, settings.broker_port
        )
        .into(),
    );
    let topics = settings.topics.clone();

    let weak = window.as_weak();
    let handle = mqtt::spawn(settings, move |event| {
        let weak = weak.clone();
        // Runs on the MQTT thread; hand the update to the Slint event loop.
        let posted = slint::invoke_from_event_loop(move || {
            if let Some(window) = weak.upgrade() {
                apply_event(&window, event);
            }
        });
        if let Err(e) = posted {
            log::warn!("UI update dropped: {e}");
        }
    })
    .map_err(|e| format!("Failed to start MQTT task: {e}"))?;

    let client = handle.client.clone();
    let weak = window.as_weak();
    window.on_send_command(move |relay, command| {
        if let Some(window) = weak.upgrade() {
            send_command(&window, &client, &topics, relay, command);
        }
    });

    Ok(handle)
}

/// Publishes a command without blocking the UI thread. The relay display only changes when the
/// board's status echo arrives (no optimistic update).
fn send_command(
    window: &AppWindow,
    client: &AsyncClient,
    topics: &Topics,
    relay: i32,
    command: RelayCommand,
) {
    let command = match command {
        RelayCommand::On => Command::On,
        RelayCommand::Off => Command::Off,
        RelayCommand::Toggle => Command::Toggle,
    };
    let relay_count = window.get_relays().row_count();
    let topic = u8::try_from(relay)
        .map_err(|_| format!("invalid relay number {relay}"))
        .and_then(|relay| {
            topics
                .command_topic(relay, relay_count)
                .map_err(|e| e.to_string())
        });
    let result = topic.and_then(|topic| {
        client
            .try_publish(&topic, QoS::AtLeastOnce, false, command.payload())
            .map(|()| topic)
            .map_err(|e| format!("could not send: {e}"))
    });
    match result {
        Ok(topic) => {
            log::info!("Published {command} to {topic}");
            window.set_error_text(SharedString::new());
            window.set_info_text(
                format!("Sent {command} to relay {relay}, waiting for the board…").into(),
            );
        }
        Err(e) => {
            log::warn!("Command {command} for relay {relay} failed: {e}");
            window.set_info_text(SharedString::new());
            window.set_error_text(format!("Command failed: {e}").into());
        }
    }
}

fn apply_event(window: &AppWindow, event: MqttEvent) {
    match event {
        MqttEvent::BrokerConnected => {
            window.set_broker_ok(true);
            window.set_broker_text("Connected to broker".into());
        }
        MqttEvent::BrokerError(e) => {
            window.set_broker_ok(false);
            window.set_broker_text(format!("Broker: {e} (retrying)").into());
        }
        MqttEvent::Status(status) => apply_status(window, &status),
        MqttEvent::BadStatus(e) => window.set_error_text(format!("Ignored bad status: {e}").into()),
        MqttEvent::Liveness(l) => window.set_liveness(
            match l {
                Liveness::Unknown => "unknown",
                Liveness::Online => "online",
                Liveness::Offline => "offline",
            }
            .into(),
        ),
    }
}

fn apply_status(window: &AppWindow, status: &Status) {
    let rows: Vec<RelayRow> = status
        .relays
        .iter()
        .enumerate()
        .map(|(i, state)| RelayRow {
            label: format!("Relay {}", i + 1).into(),
            on: state.is_on(),
        })
        .collect();
    window.set_relays(ModelRc::from(Rc::new(VecModel::from(rows))));

    if let Some(message) = status.rejection_message() {
        window.set_info_text(SharedString::new());
        window.set_error_text(message.into());
    } else if matches!(
        status.reason,
        Reason::SwitchOn | Reason::SwitchOff | Reason::SwitchToggle
    ) {
        // The echo of a command (ours or anyone else's): nothing is pending any more.
        window.set_info_text(SharedString::new());
    }
}

#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
fn android_main(app: slint::android::AndroidApp) {
    android_logger::init_once(
        android_logger::Config::default()
            .with_max_level(log::LevelFilter::Info)
            .with_tag("esp32relay"),
    );
    if let Err(e) = slint::android::init(app) {
        log::error!("failed to initialise the Slint Android backend: {e}");
        return;
    }
    if let Err(e) = run() {
        log::error!("Slint event loop failed: {e}");
    }
}
