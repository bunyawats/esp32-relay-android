//! The Board setup page (milestone 7): drives the BLE worker (`ble`) from the Slint callbacks
//! and shows its events. Android only, like the worker.
//!
//! The worker runs while the page is open. It is not stopped on Pause, because our own
//! permission and pairing dialogs pause the activity; it stops when the page closes or the app
//! is no longer visible (Android `Stop`).

use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use slint::{ModelRc, SharedString, VecModel};

use crate::ble::{self, ActivityRef, BleCommand, BleEvent, BleHandle};
use crate::ble_protocol::{
    self as proto, FormError, Info, SettingsForm, SettingsPatch, Source, WindowReason, WriteResult,
};
use crate::{APP, App, AppWindow, BoardRow, settings};

/// Page state, owned by `App` on the UI thread.
#[derive(Default)]
pub(crate) struct BoardSetup {
    handle: Option<BleHandle>,
    /// Bumped whenever the worker is replaced; events from an older one are dropped.
    generation: Arc<AtomicU64>,
    boards: Vec<BoardRow>,
    /// The connected board's `info`.
    info: Option<Info>,
    /// The write in flight, to offer a broker sync once it is saved.
    pending: Option<SettingsPatch>,
    /// The broker the board switched to, while the sync offer is shown.
    sync: Option<(String, u16)>,
}

/// Wires the page's callbacks.
pub(crate) fn install(window: &AppWindow, app: &Rc<App>) {
    window.set_ble_supported(true);
    let wire = |f: fn(&Rc<App>)| {
        let app = Rc::clone(app);
        move || f(&app)
    };
    window.on_open_board_setup(wire(open));
    window.on_close_board_setup(wire(close));
    window.on_ble_scan(wire(|app| send(app, BleCommand::Scan)));
    window.on_ble_save(wire(save));
    window.on_ble_disconnect(wire(|app| send(app, BleCommand::Disconnect)));
    window.on_sync_broker(wire(sync_broker));
    window.on_dismiss_sync_broker(wire(|app| {
        app.board.borrow_mut().sync = None;
        if let Some(window) = app.window.upgrade() {
            window.set_sync_broker_text(SharedString::new());
        }
    }));
    let connect_app = Rc::clone(app);
    window.on_ble_connect(move |id| send(&connect_app, BleCommand::Connect(id.into())));
}

fn open(app: &Rc<App>) {
    let Some(window) = app.window.upgrade() else {
        return;
    };
    reset_view(&window);
    window.set_show_board_setup(true);
    ensure_worker(app);
}

fn close(app: &Rc<App>) {
    stop(app);
    if let Some(window) = app.window.upgrade() {
        window.set_show_board_setup(false);
    }
}

/// Stops the worker (it disconnects from the board). Called when the page closes and when the
/// app is no longer visible.
pub(crate) fn stop(app: &App) {
    let mut board = app.board.borrow_mut();
    board.generation.fetch_add(1, Ordering::SeqCst);
    let had_worker = board.handle.take().map(BleHandle::stop).is_some();
    board.info = None;
    board.pending = None;
    // The stopped worker forgets what it found, so the list would offer dead Connect buttons.
    board.boards.clear();
    drop(board);
    if had_worker && let Some(window) = app.window.upgrade() {
        window.set_ble_busy(false);
        window.set_board_connected(false);
        window.set_ble_boards(ModelRc::default());
        window.set_ble_status("Bluetooth stopped. Scan again to reconnect.".into());
    }
}

fn reset_view(window: &AppWindow) {
    window.set_ble_busy(false);
    window.set_ble_status(SharedString::new());
    window.set_ble_error(SharedString::new());
    window.set_ble_result(SharedString::new());
    window.set_sync_broker_text(SharedString::new());
    window.set_board_connected(false);
    window.set_ble_boards(ModelRc::default());
}

/// Starts the worker if it isn't running.
fn ensure_worker(app: &Rc<App>) -> bool {
    if app.board.borrow().handle.is_some() {
        return true;
    }
    let Some(android) = crate::ANDROID_APP.get() else {
        show_error(app, "The Android activity isn't available.");
        return false;
    };
    let activity = ActivityRef(android.activity_as_ptr() as usize);
    let current = Arc::clone(&app.board.borrow().generation);
    let generation = current.fetch_add(1, Ordering::SeqCst) + 1;
    let spawned = ble::spawn(activity, move |event| {
        if current.load(Ordering::SeqCst) != generation {
            return; // from a worker that has been stopped
        }
        let current = Arc::clone(&current);
        // Runs on the BLE thread; hand the event to the Slint event loop.
        let posted = slint::invoke_from_event_loop(move || {
            if current.load(Ordering::SeqCst) != generation {
                return;
            }
            let app = APP.with(|slot| slot.borrow().clone());
            if let Some(app) = app {
                apply(&app, event);
            }
        });
        if let Err(e) = posted {
            log::warn!("BLE UI update dropped: {e}");
        }
    });
    match spawned {
        Ok(handle) => {
            app.board.borrow_mut().handle = Some(handle);
            true
        }
        Err(e) => {
            show_error(app, &format!("Could not start Bluetooth: {e}"));
            false
        }
    }
}

fn send(app: &Rc<App>, command: BleCommand) {
    if !ensure_worker(app) {
        return;
    }
    if let Some(window) = app.window.upgrade() {
        window.set_ble_error(SharedString::new());
        if matches!(command, BleCommand::Scan | BleCommand::Connect(_)) {
            window.set_ble_result(SharedString::new());
        }
        if matches!(command, BleCommand::Scan) {
            app.board.borrow_mut().boards.clear();
            window.set_ble_boards(ModelRc::default());
        }
    }
    let sent = app
        .board
        .borrow()
        .handle
        .as_ref()
        .is_some_and(|h| h.send(command));
    if !sent {
        // The worker ended (it shouldn't); start a fresh one next time.
        app.board.borrow_mut().handle = None;
        show_error(app, "Bluetooth stopped unexpectedly. Try again.");
    }
}

fn save(app: &Rc<App>) {
    let Some(window) = app.window.upgrade() else {
        return;
    };
    let Some(current) = app.board.borrow().info.as_ref().map(|i| i.settings.clone()) else {
        return;
    };
    let form = SettingsForm {
        wifi_ssid: window.get_board_form_ssid().into(),
        wifi_pass: window.get_board_form_pass().into(),
        open_network: window.get_board_form_open_network(),
        mqtt_host: window.get_board_form_host().into(),
        mqtt_port: window.get_board_form_port().into(),
        mqtt_client_id: window.get_board_form_client_id().into(),
    };
    match proto::build_patch(&current, &form) {
        Ok(patch) => {
            window.set_ble_result(SharedString::new());
            app.board.borrow_mut().pending = Some(patch.clone());
            send(app, BleCommand::Write(patch));
        }
        Err(FormError::NothingChanged) => {
            window.set_ble_error("Nothing changed, so nothing was sent.".into());
        }
        Err(e) => window.set_ble_error(e.to_string().into()),
    }
}

/// Switches this app's broker to the one the board now uses, and reconnects.
fn sync_broker(app: &Rc<App>) {
    let Some(window) = app.window.upgrade() else {
        return;
    };
    let Some((host, port)) = app.board.borrow_mut().sync.take() else {
        return;
    };
    window.set_sync_broker_text(SharedString::new());
    let mut stored = app.stored.borrow().clone();
    stored.broker_host = host.clone();
    stored.broker_port = port;
    if let Err(e) = stored.validate() {
        window.set_ble_error(format!("This app can't use {host}:{port}: {e}").into());
        return;
    }
    if let Some(dir) = &app.data_dir
        && let Err(e) = settings::save(dir, &stored)
    {
        log::error!("{e}");
        window.set_ble_error(format!("Could not save the app's settings: {e}").into());
        return;
    }
    *app.stored.borrow_mut() = stored;
    log::info!("Broker switched to {host}:{port} to match the board");
    window.set_ble_status(format!("This app now uses {host}:{port}.").into());
    app.connect();
}

fn show_error(app: &App, message: &str) {
    if let Some(window) = app.window.upgrade() {
        window.set_ble_busy(false);
        window.set_ble_error(message.into());
    }
}

/// Applies an event from the current worker. Runs on the UI thread.
fn apply(app: &Rc<App>, event: BleEvent) {
    let Some(window) = app.window.upgrade() else {
        return;
    };
    match event {
        BleEvent::Busy(text) => {
            window.set_ble_busy(true);
            window.set_ble_status(text.into());
        }
        BleEvent::Found { id, name, rssi } => {
            let detail = rssi.map_or_else(String::new, |r| format!("signal {r} dBm"));
            let mut board = app.board.borrow_mut();
            board.boards.push(BoardRow {
                id: id.into(),
                name: name.into(),
                detail: detail.into(),
            });
            window.set_ble_boards(ModelRc::from(Rc::new(VecModel::from(board.boards.clone()))));
        }
        BleEvent::ScanFinished { found } => {
            window.set_ble_busy(false);
            window.set_ble_status(
                if found == 0 {
                    "No board found. Is its setup window open? Hold IO0 for 3 s until the LED blinks, then scan again."
                } else {
                    "Tap Connect. The first time, Android asks for the board's 6-digit passkey."
                }
                .into(),
            );
        }
        BleEvent::Pairing => {
            window.set_ble_status(
                "Type the board's 6-digit passkey in Android's pairing dialog (within 30 s)."
                    .into(),
            );
        }
        BleEvent::Info { name, info } => {
            window.set_ble_busy(false);
            window.set_ble_status(SharedString::new());
            window.set_board_name(name.into());
            window.set_board_details(details(&info).into());
            let form = SettingsForm::from_board(&info.settings);
            window.set_board_wifi_pass_set(info.settings.wifi_pass_set);
            window.set_board_form_ssid(form.wifi_ssid.into());
            window.set_board_form_pass(SharedString::new());
            window.set_board_form_open_network(false);
            window.set_board_form_host(form.mqtt_host.into());
            window.set_board_form_port(form.mqtt_port.into());
            window.set_board_form_client_id(form.mqtt_client_id.into());
            window.set_board_connected(true);
            app.board.borrow_mut().info = Some(info);
        }
        BleEvent::Result(result) => {
            window.set_ble_busy(false);
            window.set_ble_status(SharedString::new());
            window.set_ble_result(result.message().into());
            window.set_ble_result_ok(matches!(result, WriteResult::Saved { .. }));
            let saved = matches!(result, WriteResult::Saved { .. });
            let mut board = app.board.borrow_mut();
            let pending = board.pending.take();
            if saved {
                // The board restarts with its setup window closed: nothing to connect to now.
                board.boards.clear();
                window.set_ble_boards(ModelRc::default());
                window.set_ble_status(
                    "To change more, hold IO0 for 3 s again after the board has restarted, then scan."
                        .into(),
                );
            }
            if saved
                && let (Some(patch), Some(info)) = (pending, board.info.as_ref())
                && let Some((host, port)) = patch.new_broker(&info.settings)
            {
                let stored = app.stored.borrow();
                if (stored.broker_host.as_str(), stored.broker_port) != (host.as_str(), port) {
                    window.set_sync_broker_text(
                        format!(
                            "The board will now use the broker {host}:{port}. This app uses {}:{}. Switch this app to the board's broker?",
                            stored.broker_host, stored.broker_port
                        )
                        .into(),
                    );
                    board.sync = Some((host, port));
                }
            }
        }
        BleEvent::Disconnected => {
            window.set_ble_busy(false);
            window.set_board_connected(false);
            window.set_board_form_pass(SharedString::new());
            app.board.borrow_mut().info = None;
        }
        BleEvent::Error(message) => {
            window.set_ble_busy(false);
            window.set_ble_status(SharedString::new());
            window.set_ble_error(message.into());
        }
    }
}

/// The board's state, one fact per line.
fn details(info: &Info) -> String {
    let source = match info.source {
        Source::Saved => "saved on the board",
        Source::Defaults => "the firmware's defaults (cfg.toml)",
        Source::Unknown => "unknown",
    };
    let wifi = match &info.state.ip {
        Some(ip) => format!("{}, IP {ip}", info.state.wifi),
        None => info.state.wifi.clone(),
    };
    let window = match info.window {
        WindowReason::Button => "the IO0 button",
        WindowReason::Auto => "itself (WiFi or MQTT was down)",
        WindowReason::Unknown => "unknown",
    };
    format!(
        "Firmware {}, MAC {}\nSettings: {source}\nWiFi: {wifi}\nMQTT: {}\nSetup window opened by {window}",
        info.fw, info.mac, info.state.mqtt
    )
}
