#[cfg(target_os = "android")]
pub mod ble;
pub mod ble_protocol;
#[cfg(target_os = "android")]
mod board_setup;
pub mod config;
pub mod mqtt;
pub mod protocol;
pub mod settings;

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use rumqttc::QoS;
use slint::{Model, ModelRc, SharedString, VecModel};

use crate::mqtt::{MqttEvent, MqttHandle};
use crate::protocol::{Command, Liveness, Reason, Status, Topics};
use crate::settings::{RelayIcon, StoredSettings};

slint::include_modules!();

/// App lifecycle changes the platform layer reports (Android Pause/Resume).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lifecycle {
    Paused,
    Resumed,
    /// No longer visible (Android `Stop`). Pause alone also comes with system dialogs, such
    /// as the permission and Bluetooth pairing dialogs.
    Stopped,
}

/// Receives lifecycle changes on the UI thread.
type LifecycleHandler = Box<dyn Fn(Lifecycle)>;

thread_local! {
    /// Set by `run` while the app is running; called on the UI thread.
    static LIFECYCLE_HANDLER: RefCell<Option<LifecycleHandler>> = RefCell::new(None);
    /// The running app, for MQTT events posted to the UI thread. Set by `run`.
    static APP: RefCell<Option<Rc<App>>> = const { RefCell::new(None) };
}

/// Forwards a lifecycle change to the running app. Call it on the UI thread; it does nothing
/// before `run` has set up the app.
pub fn on_lifecycle(event: Lifecycle) {
    LIFECYCLE_HANDLER.with(|handler| {
        if let Some(handler) = handler.borrow().as_ref() {
            handler(event);
        }
    });
}

/// A running MQTT connection and the topics it was started with.
struct Connection {
    handle: MqttHandle,
    topics: Topics,
    /// `host:port`, shown with broker errors so a stale or mistyped host is visible.
    broker: String,
}

/// UI-thread state shared by the Slint callbacks.
struct App {
    window: slint::Weak<AppWindow>,
    /// Where settings are saved (`AndroidApp::internal_data_path()`); `None` disables saving.
    data_dir: Option<PathBuf>,
    stored: RefCell<StoredSettings>,
    connection: RefCell<Option<Connection>>,
    /// Bumped on every reconnect and pause; events from an older MQTT task are dropped.
    generation: Arc<AtomicU64>,
    /// True between Pause and Resume, while no connection is held.
    paused: Cell<bool>,
    /// The Board setup page and its BLE worker.
    #[cfg(target_os = "android")]
    board: RefCell<board_setup::BoardSetup>,
}

/// Creates the main window, starts the MQTT task, and runs the Slint event loop until the window
/// closes. `data_dir` is where settings are saved; `None` keeps them in memory only.
pub fn run(data_dir: Option<PathBuf>) -> Result<(), slint::PlatformError> {
    let window = AppWindow::new()?;
    let (stored, load_error) = load_settings(data_dir.as_deref());

    let app = Rc::new(App {
        window: window.as_weak(),
        data_dir,
        stored: RefCell::new(stored),
        connection: RefCell::new(None),
        generation: Arc::new(AtomicU64::new(0)),
        paused: Cell::new(false),
        #[cfg(target_os = "android")]
        board: RefCell::default(),
    });

    {
        let app = Rc::clone(&app);
        window.on_send_command(move |relay, command| app.send_command(relay, command));
    }
    {
        let app = Rc::clone(&app);
        window.on_open_settings(move || app.open_settings());
    }
    {
        let app = Rc::clone(&app);
        window.on_save_settings(move || app.save_settings());
    }
    {
        let app = Rc::clone(&app);
        window.on_reset_settings(move || app.reset_settings());
    }
    #[cfg(target_os = "android")]
    board_setup::install(&window, &app);
    APP.with(|slot| *slot.borrow_mut() = Some(Rc::clone(&app)));

    {
        let app = Rc::clone(&app);
        LIFECYCLE_HANDLER.with(|handler| {
            *handler.borrow_mut() = Some(Box::new(move |event| match event {
                Lifecycle::Paused => app.pause(),
                Lifecycle::Resumed => app.resume(),
                Lifecycle::Stopped => app.stopped(),
            }));
        });
    }

    app.connect();
    if let Some(e) = load_error {
        window.set_error_text(e.into());
    }

    let result = window.run();
    LIFECYCLE_HANDLER.with(|handler| handler.borrow_mut().take());
    APP.with(|slot| slot.borrow_mut().take());
    if let Some(connection) = app.connection.borrow_mut().take() {
        connection.handle.stop();
    }
    result
}

/// Loads saved settings, or creates and saves defaults on first launch. Returns a message to
/// show if the saved file couldn't be used.
fn load_settings(data_dir: Option<&std::path::Path>) -> (StoredSettings, Option<String>) {
    let Some(dir) = data_dir else {
        return (config::default_settings(None), None);
    };
    match settings::load(dir) {
        Ok(Some(stored)) => {
            log::info!("Loaded settings from {}", dir.display());
            (stored, None)
        }
        Ok(None) => {
            let stored = config::default_settings(None);
            // Save now so the generated client ID stays the same on every launch.
            let error = settings::save(dir, &stored)
                .err()
                .map(|e| format!("Could not save settings: {e}"));
            (stored, error)
        }
        Err(e) => {
            log::error!("{e}");
            (
                config::default_settings(None),
                Some(format!("Saved settings ignored: {e}")),
            )
        }
    }
}

impl App {
    /// The app went to the background: drop the connection instead of letting Android abort the
    /// socket. Status isn't retained, so nothing seen now would be trusted after resuming anyway.
    fn pause(&self) {
        if self.paused.replace(true) {
            return;
        }
        log::info!("Paused: disconnecting from the broker");
        self.generation.fetch_add(1, Ordering::SeqCst);
        if let Some(connection) = self.connection.borrow_mut().take() {
            connection.handle.stop();
        }
        if let Some(window) = self.window.upgrade() {
            window.set_broker_ok(false);
            window.set_broker_text("Paused".into());
            window.set_liveness("unknown".into());
        }
    }

    /// No longer visible: stop Bluetooth. MQTT was already dropped on Pause.
    fn stopped(&self) {
        #[cfg(target_os = "android")]
        board_setup::stop(self);
    }

    /// Back in the foreground: reconnect and show "unknown" until fresh status arrives. The
    /// Resume that Android sends at startup is ignored, since `run` already connected.
    fn resume(self: &Rc<Self>) {
        if self.paused.replace(false) {
            log::info!("Resumed: reconnecting");
            self.connect();
        }
    }

    /// (Re)starts the MQTT task with the current settings. The UI shows "unknown" until a fresh
    /// status arrives.
    fn connect(self: &Rc<Self>) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        if let Some(old) = self.connection.borrow_mut().take() {
            old.handle.stop();
        }
        let generation = self.generation.fetch_add(1, Ordering::SeqCst) + 1;

        window.set_broker_ok(false);
        window.set_liveness("unknown".into());
        window.set_relays(ModelRc::default());
        window.set_info_text(SharedString::new());
        window.set_error_text(SharedString::new());

        let settings = match self.stored.borrow().validate() {
            Ok(settings) => settings,
            Err(e) => {
                window.set_broker_text(format!("Invalid settings: {e}").into());
                return;
            }
        };
        let broker = format!("{}:{}", settings.broker_host, settings.broker_port);
        window.set_broker_text(format!("Connecting to {broker}…").into());
        let topics = settings.topics.clone();

        let current = Arc::clone(&self.generation);
        let spawned = mqtt::spawn(settings, move |event| {
            if current.load(Ordering::SeqCst) != generation {
                return; // from a connection that has been replaced
            }
            let current = Arc::clone(&current);
            // Runs on the MQTT thread; hand the update to the Slint event loop.
            let posted = slint::invoke_from_event_loop(move || {
                if current.load(Ordering::SeqCst) != generation {
                    return;
                }
                // Cloned out so the slot isn't borrowed while the event is applied.
                let app = APP.with(|slot| slot.borrow().clone());
                if let Some(app) = app {
                    app.apply_event(event);
                }
            });
            if let Err(e) = posted {
                log::warn!("UI update dropped: {e}");
            }
        });
        match spawned {
            Ok(handle) => {
                *self.connection.borrow_mut() = Some(Connection {
                    handle,
                    topics,
                    broker,
                });
            }
            Err(e) => {
                log::error!("Failed to start MQTT task: {e}");
                window.set_broker_text(format!("Failed to start MQTT task: {e}").into());
            }
        }
    }

    /// Publishes a command without blocking the UI thread. The relay display only changes when
    /// the board's status echo arrives (no optimistic update).
    fn send_command(&self, relay: i32, command: RelayCommand) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let command = match command {
            RelayCommand::On => Command::On,
            RelayCommand::Off => Command::Off,
            RelayCommand::Toggle => Command::Toggle,
        };
        let relay_count = window.get_relays().row_count();
        let connection = self.connection.borrow();
        let result = connection
            .as_ref()
            .ok_or_else(|| "not connected".to_owned())
            .and_then(|c| {
                let topic = u8::try_from(relay)
                    .map_err(|_| format!("invalid relay number {relay}"))
                    .and_then(|r| {
                        c.topics
                            .command_topic(r, relay_count)
                            .map_err(|e| e.to_string())
                    })?;
                c.handle
                    .client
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

    fn open_settings(&self) {
        if let Some(window) = self.window.upgrade() {
            let stored = self.stored.borrow();
            fill_form(&window, &stored);
            // One entry per relay the board reported; none before the first status.
            let forms: Vec<RelayForm> = (0..window.get_relays().row_count())
                .map(|i| {
                    let prefs = stored.relay_prefs(i);
                    RelayForm {
                        name: prefs.name.into(),
                        icon: to_icon_kind(prefs.icon),
                    }
                })
                .collect();
            window.set_form_relays(ModelRc::from(Rc::new(VecModel::from(forms))));
            window.set_settings_error(SharedString::new());
            window.set_show_settings(true);
        }
    }

    /// Fills the form with the cfg.toml defaults. Nothing is saved until "Save & reconnect".
    fn reset_settings(&self) {
        if let Some(window) = self.window.upgrade() {
            let defaults = config::default_settings(Some(&self.stored.borrow().client_id));
            fill_form(&window, &defaults);
            window.set_settings_error(SharedString::new());
        }
    }

    fn save_settings(self: &Rc<Self>) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let client_id = self.stored.borrow().client_id.clone();
        let mut stored = match StoredSettings::from_form(
            &window.get_form_host(),
            &window.get_form_port(),
            &window.get_form_relay_prefix(),
            &window.get_form_status_topic(),
            &window.get_form_availability_topic(),
            &client_id,
        ) {
            Ok(stored) => stored,
            Err(e) => {
                window.set_settings_error(e.to_string().into());
                return;
            }
        };
        let old = self.stored.borrow().clone();
        // Relays the form doesn't list (the board reported fewer) keep their names.
        stored.relays = old.relays.clone();
        for (i, form) in window.get_form_relays().iter().enumerate() {
            let icon = match form.icon {
                IconKind::Bulb => RelayIcon::Bulb,
                IconKind::Switch => RelayIcon::Switch,
                IconKind::Fan => RelayIcon::Fan,
            };
            if let Err(e) = stored.set_relay(i, &form.name, icon) {
                window.set_settings_error(format!("Relay {}: {e}", i + 1).into());
                return;
            }
        }
        if let Some(dir) = &self.data_dir
            && let Err(e) = settings::save(dir, &stored)
        {
            log::error!("{e}");
            window.set_settings_error(format!("Could not save: {e}").into());
            return;
        }
        // Only reconnect when a broker field changed; a rename just redraws the rows.
        let reconnect = old.validate().ok() != stored.validate().ok();
        *self.stored.borrow_mut() = stored;
        window.set_show_settings(false);
        if reconnect {
            log::info!("Settings saved; reconnecting");
            self.connect();
        } else {
            log::info!("Relay names saved");
            let states: Vec<bool> = window.get_relays().iter().map(|row| row.on).collect();
            self.show_relays(&window, states.into_iter());
        }
    }
}

fn to_icon_kind(icon: RelayIcon) -> IconKind {
    match icon {
        RelayIcon::Bulb => IconKind::Bulb,
        RelayIcon::Switch => IconKind::Switch,
        RelayIcon::Fan => IconKind::Fan,
    }
}

fn fill_form(window: &AppWindow, stored: &StoredSettings) {
    window.set_form_host(stored.broker_host.as_str().into());
    window.set_form_port(stored.broker_port.to_string().into());
    window.set_form_relay_prefix(stored.topic_relay_prefix.as_str().into());
    window.set_form_status_topic(stored.topic_status.as_str().into());
    window.set_form_availability_topic(stored.topic_availability.as_str().into());
    window.set_client_id(stored.client_id.as_str().into());
}

impl App {
    /// Applies an event from the current MQTT task. Runs on the UI thread.
    fn apply_event(&self, event: MqttEvent) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        match event {
            MqttEvent::BrokerConnected => {
                window.set_broker_ok(true);
                window.set_broker_text("Connected to broker".into());
            }
            MqttEvent::BrokerError(e) => {
                window.set_broker_ok(false);
                let broker = self
                    .connection
                    .borrow()
                    .as_ref()
                    .map_or_else(|| "broker".to_owned(), |c| c.broker.clone());
                window.set_broker_text(format!("{broker}: {e} (retrying)").into());
            }
            MqttEvent::Status(status) => self.apply_status(&window, &status),
            MqttEvent::BadStatus(e) => {
                window.set_error_text(format!("Ignored bad status: {e}").into());
            }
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

    fn apply_status(&self, window: &AppWindow, status: &Status) {
        self.show_relays(window, status.relays.iter().map(|state| state.is_on()));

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

    /// Shows one row per relay state, with the saved names and icons.
    fn show_relays(&self, window: &AppWindow, states: impl Iterator<Item = bool>) {
        let stored = self.stored.borrow();
        let rows: Vec<RelayRow> = states
            .enumerate()
            .map(|(i, on)| {
                let prefs = stored.relay_prefs(i);
                RelayRow {
                    name: stored.relay_name(i).into(),
                    icon: to_icon_kind(prefs.icon),
                    on,
                }
            })
            .collect();
        // Update rows in place when the relay count is unchanged, so a switch icon animates
        // instead of being rebuilt on every status.
        let model = window.get_relays();
        if let Some(existing) = model.as_any().downcast_ref::<VecModel<RelayRow>>()
            && existing.row_count() == rows.len()
        {
            for (i, row) in rows.into_iter().enumerate() {
                if existing.row_data(i).as_ref() != Some(&row) {
                    existing.set_row_data(i, row);
                }
            }
        } else {
            window.set_relays(ModelRc::from(Rc::new(VecModel::from(rows))));
        }
    }
}

/// The Android app handle, for JNI calls that need the activity (BLE permissions).
#[cfg(target_os = "android")]
static ANDROID_APP: std::sync::OnceLock<slint::android::AndroidApp> = std::sync::OnceLock::new();

#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
fn android_main(app: slint::android::AndroidApp) {
    android_logger::init_once(
        android_logger::Config::default()
            .with_max_level(log::LevelFilter::Info)
            .with_tag("esp32relay"),
    );
    let _ = ANDROID_APP.set(app.clone());
    let data_dir = app.internal_data_path();
    if data_dir.is_none() {
        log::warn!("No internal data path; settings won't be saved");
    }
    // Lifecycle events arrive on the Slint event loop thread, where `run` installs the handler.
    let listener = |event: &slint::android::android_activity::PollEvent<'_>| {
        use slint::android::android_activity::{MainEvent, PollEvent};
        match event {
            PollEvent::Main(MainEvent::Pause) => on_lifecycle(Lifecycle::Paused),
            PollEvent::Main(MainEvent::Resume { .. }) => on_lifecycle(Lifecycle::Resumed),
            PollEvent::Main(MainEvent::Stop) => on_lifecycle(Lifecycle::Stopped),
            _ => {}
        }
    };
    if let Err(e) = slint::android::init_with_event_listener(app, listener) {
        log::error!("failed to initialise the Slint Android backend: {e}");
        return;
    }
    if let Err(e) = run(data_dir) {
        log::error!("Slint event loop failed: {e}");
    }
}
