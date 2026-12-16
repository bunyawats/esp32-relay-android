//! The BLE worker: talks to the board's configuration service (see `ble_protocol`) with
//! android-ble, on its own thread with a current-thread tokio runtime.
//!
//! No Slint imports: the UI sends `BleCommand`s through a `BleHandle` and gets `BleEvent`s
//! through a callback (`sink`), which it forwards to the Slint event loop. Commands run one at a
//! time; `stop` cancels the one in progress and disconnects.
//!
//! Findings from the spike (2026-12-16, vivo V2610, Android 17) that shape this code:
//! - Scanning needs ACCESS_FINE_LOCATION as well: cargo-apk can't declare BLUETOOTH_SCAN with
//!   `neverForLocation`, and without it Android silently drops every scan result.
//! - android-ble's `scan()` only returns once a first result arrives, so the whole scan sits
//!   inside a timeout.
//! - Pair before the first encrypted read: android-ble gives up on a read after 5 s, while
//!   Bluetooth gives the user 30 s to type the passkey.
//! - After the board is reflashed, the first connect drops at once and Android deletes its stale
//!   bond by itself; the second attempt pairs fresh. So connecting is tried twice.
//! - The permission and pairing dialogs pause the activity, so the caller must not stop this
//!   worker on Pause.

use std::collections::HashMap;
use std::time::Duration;

use android_ble::error::ErrorKind;
use android_ble::{Adapter, Characteristic, Device, Uuid};
use futures_lite::StreamExt;
use jni::objects::JObject;
use jni_min_helper::{PermissionRequest, jni_with_env};
use tokio::sync::{mpsc, oneshot};
use tokio::time::timeout;

use crate::ble_protocol::{self as proto, Info, SettingsPatch, WriteResult};

/// How long one scan pass listens. A pass that finds nothing is repeated once, since the board
/// restarts advertising within a second after a failed connection attempt.
const SCAN_TIME: Duration = Duration::from_secs(6);
const SCAN_PASSES: usize = 2;
/// Covers the user typing the passkey (Bluetooth itself gives up after 30 s).
const PAIR_TIMEOUT: Duration = Duration::from_secs(45);
const RESULT_TIMEOUT: Duration = Duration::from_secs(10);
const CONNECT_ATTEMPTS: usize = 2;
const RETRY_DELAY: Duration = Duration::from_secs(1);

/// The runtime permissions BLE needs on Android 12+ (min SDK 31).
const PERMISSIONS: [&str; 3] = [
    "android.permission.BLUETOOTH_SCAN",
    "android.permission.BLUETOOTH_CONNECT",
    "android.permission.ACCESS_FINE_LOCATION",
];

/// What the UI asks the worker to do. `Debug` leaves out the settings values, which can
/// include the WiFi password.
#[derive(Clone)]
pub enum BleCommand {
    /// Look for boards with their configuration window open.
    Scan,
    /// Connect to a board from the last scan (by `BleEvent::Found::id`), pair if needed and
    /// read its `info`.
    Connect(String),
    /// Write settings to the connected board and wait for its `result`.
    Write(SettingsPatch),
    Disconnect,
}

impl std::fmt::Debug for BleCommand {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Scan => f.write_str("Scan"),
            Self::Connect(id) => write!(f, "Connect({id})"),
            Self::Write(patch) => write!(f, "Write({})", field_names(patch)),
            Self::Disconnect => f.write_str("Disconnect"),
        }
    }
}

/// What the worker reports.
#[derive(Debug, Clone)]
pub enum BleEvent {
    /// A command started; the UI can show this and disable its buttons.
    Busy(String),
    /// A board advertising the configuration service.
    Found {
        id: String,
        name: String,
        rssi: Option<i16>,
    },
    ScanFinished {
        found: usize,
    },
    /// Android's pairing dialog is up: the user types the board's passkey.
    Pairing,
    /// Connected and paired; the board's settings and state.
    Info {
        name: String,
        info: Info,
    },
    /// The board's answer to a write. After `Saved` the board restarts and `Disconnected`
    /// follows.
    Result(WriteResult),
    Disconnected,
    /// A command failed; the message is for the user.
    Error(String),
}

/// The activity as the raw JNI global reference android-activity keeps for the app's lifetime
/// (`AndroidApp::activity_as_ptr`), needed to ask for permissions.
#[derive(Clone, Copy, Debug)]
pub struct ActivityRef(pub usize);

/// Handle to the BLE worker. Dropping it (or calling `stop`) ends the worker, cancels what it
/// is doing and disconnects.
pub struct BleHandle {
    commands: mpsc::UnboundedSender<BleCommand>,
    shutdown: Option<oneshot::Sender<()>>,
}

impl BleHandle {
    /// Queues a command. Returns false if the worker has ended.
    pub fn send(&self, command: BleCommand) -> bool {
        self.commands.send(command).is_ok()
    }

    pub fn stop(mut self) {
        self.signal_shutdown();
    }

    fn signal_shutdown(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            // Err means the worker has already ended.
            let _ = tx.send(());
        }
    }
}

impl Drop for BleHandle {
    fn drop(&mut self) {
        self.signal_shutdown();
    }
}

/// Starts the worker on a new thread.
pub fn spawn<F>(activity: ActivityRef, sink: F) -> std::io::Result<BleHandle>
where
    F: Fn(BleEvent) + Send + 'static,
{
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()?;
    let (commands, rx) = mpsc::unbounded_channel();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    std::thread::Builder::new()
        .name("ble".to_owned())
        .spawn(move || {
            let mut worker = Worker {
                sink: Box::new(sink),
                activity,
                adapter: None,
                found: HashMap::new(),
                conn: None,
            };
            runtime.block_on(worker.run(rx, shutdown_rx));
        })?;
    Ok(BleHandle {
        commands,
        shutdown: Some(shutdown_tx),
    })
}

/// A board seen in the last scan.
struct Found {
    device: Device,
    name: String,
}

/// The connected board.
struct Connection {
    device: Device,
    settings: Characteristic,
    result: Characteristic,
}

struct Worker {
    sink: Box<dyn Fn(BleEvent) + Send>,
    activity: ActivityRef,
    adapter: Option<Adapter>,
    found: HashMap<String, Found>,
    conn: Option<Connection>,
}

/// A failed command, as the message the user sees.
type Failed = String;

impl Worker {
    async fn run(
        &mut self,
        mut commands: mpsc::UnboundedReceiver<BleCommand>,
        mut shutdown: oneshot::Receiver<()>,
    ) {
        log::info!("BLE worker started");
        loop {
            let command = tokio::select! {
                _ = &mut shutdown => break,
                command = commands.recv() => match command {
                    Some(command) => command,
                    None => break,
                },
            };
            log::info!("BLE command: {command:?}");
            let outcome = tokio::select! {
                _ = &mut shutdown => break,
                outcome = self.handle(command) => outcome,
            };
            if let Err(message) = outcome {
                log::warn!("BLE: {message}");
                (self.sink)(BleEvent::Error(message));
            }
        }
        self.disconnect().await;
        log::info!("BLE worker stopped");
    }

    async fn handle(&mut self, command: BleCommand) -> Result<(), Failed> {
        match command {
            BleCommand::Scan => self.scan().await,
            BleCommand::Connect(id) => self.connect(&id).await,
            BleCommand::Write(patch) => self.write(&patch).await,
            BleCommand::Disconnect => {
                self.disconnect().await;
                Ok(())
            }
        }
    }

    /// Asks for the permissions if needed, then returns the adapter.
    async fn adapter(&mut self) -> Result<Adapter, Failed> {
        self.ensure_permissions()?;
        if self.adapter.is_none() {
            self.adapter = Some(Adapter::default().await.map_err(describe)?);
        }
        let adapter = self.adapter.clone().ok_or("no Bluetooth adapter")?;
        if !adapter.is_available().await.map_err(describe)? {
            return Err("Bluetooth is off. Turn it on and try again.".into());
        }
        Ok(adapter)
    }

    /// Blocks this thread while Android's permission dialog is up; nothing else runs on it.
    fn ensure_permissions(&self) -> Result<(), Failed> {
        let request = jni_with_env(|env| {
            // SAFETY: a global reference android-activity holds for the app's lifetime; JObject
            // doesn't delete it when dropped.
            let activity = unsafe { JObject::from_raw(env, self.activity.0 as jni::sys::jobject) };
            PermissionRequest::request_with_activity(&activity, PERMISSIONS)
        })
        .map_err(|e| format!("Could not ask for Bluetooth permissions: {e}"))?;
        let Some(request) = request else {
            return Ok(());
        };
        (self.sink)(BleEvent::Busy("Waiting for Bluetooth permissions…".into()));
        let denied: Vec<String> = request
            .wait()
            .into_iter()
            .filter(|(_, granted)| !granted)
            .map(|(name, _)| name.rsplit('.').next().unwrap_or(&name).to_owned())
            .collect();
        if denied.is_empty() {
            Ok(())
        } else {
            Err(format!(
                "Permission denied: {}. Allow \"Nearby devices\" and \"Location\" for this app in Android's settings.",
                denied.join(", ")
            ))
        }
    }

    async fn scan(&mut self) -> Result<(), Failed> {
        let adapter = self.adapter().await?;
        self.disconnect().await; // the board doesn't advertise while a phone is connected
        self.found.clear();
        (self.sink)(BleEvent::Busy("Looking for boards…".into()));
        let service = Uuid::from_u128(proto::SERVICE_UUID);
        for pass in 0..SCAN_PASSES {
            // scan() itself only returns once a first result arrives, so it is inside the
            // timeout too. Running out of time is how a pass ends.
            let pass_result = timeout(SCAN_TIME, async {
                let mut scan = adapter.scan(&[service]).await?;
                while let Some(seen) = scan.next().await {
                    let id = seen.device.id().to_string();
                    if self.found.contains_key(&id) {
                        continue;
                    }
                    let name = seen
                        .adv_data
                        .local_name
                        .clone()
                        .or_else(|| seen.device.name().ok())
                        .unwrap_or_else(|| id.clone());
                    log::info!("BLE found {name} ({id}), rssi {:?}", seen.rssi);
                    (self.sink)(BleEvent::Found {
                        id: id.clone(),
                        name: name.clone(),
                        rssi: seen.rssi,
                    });
                    self.found.insert(
                        id,
                        Found {
                            device: seen.device,
                            name,
                        },
                    );
                }
                Ok::<_, android_ble::Error>(())
            })
            .await;
            if let Ok(Err(e)) = pass_result {
                return Err(describe(e));
            }
            if !self.found.is_empty() {
                break;
            }
            log::info!("BLE scan pass {} found nothing", pass + 1);
        }
        (self.sink)(BleEvent::ScanFinished {
            found: self.found.len(),
        });
        Ok(())
    }

    async fn connect(&mut self, id: &str) -> Result<(), Failed> {
        let adapter = self.adapter().await?;
        let (device, name) = match self.found.get(id) {
            Some(found) => (found.device.clone(), found.name.clone()),
            None => return Err("That board is no longer in the list. Scan again.".into()),
        };
        self.disconnect().await;
        (self.sink)(BleEvent::Busy(format!("Connecting to {name}…")));

        let mut attempt = 1;
        let (settings, result, info) = loop {
            match self.open(&adapter, &device, &name).await {
                Ok(chars) => break chars,
                Err(e) if attempt < CONNECT_ATTEMPTS && e.retry => {
                    // Typically a stale bond after the board was reflashed: Android drops it
                    // after the first attempt, and the next one pairs fresh.
                    log::info!(
                        "BLE connect attempt {attempt} failed ({}); retrying",
                        e.message
                    );
                    let _ = adapter.disconnect_device(&device).await;
                    tokio::time::sleep(RETRY_DELAY).await;
                    attempt += 1;
                }
                Err(e) => {
                    let _ = adapter.disconnect_device(&device).await;
                    return Err(e.message);
                }
            }
        };
        self.conn = Some(Connection {
            device,
            settings,
            result,
        });
        (self.sink)(BleEvent::Info { name, info });
        Ok(())
    }

    /// One connection attempt: connect, find the characteristics, pair if needed, read `info`.
    async fn open(
        &self,
        adapter: &Adapter,
        device: &Device,
        name: &str,
    ) -> Result<(Characteristic, Characteristic, Info), OpenError> {
        adapter
            .connect_device(device)
            .await
            .map_err(OpenError::retry)?;
        let service = device
            .discover_services_with_uuid(Uuid::from_u128(proto::SERVICE_UUID))
            .await
            .map_err(OpenError::retry)?
            .into_iter()
            .next()
            .ok_or_else(|| OpenError::fatal(format!("{name} has no configuration service")))?;
        let chars = service.characteristics().await.map_err(OpenError::retry)?;
        let find = |uuid: u128| {
            chars
                .iter()
                .find(|c| c.uuid() == Uuid::from_u128(uuid))
                .cloned()
                .ok_or_else(|| {
                    OpenError::fatal(format!("{name} is missing a characteristic ({uuid:x})"))
                })
        };
        let (info, settings, result) = (
            find(proto::INFO_UUID)?,
            find(proto::SETTINGS_UUID)?,
            find(proto::RESULT_UUID)?,
        );

        if !device.is_paired().await.map_err(OpenError::retry)? {
            (self.sink)(BleEvent::Pairing);
            match timeout(PAIR_TIMEOUT, device.pair()).await {
                Err(_) => {
                    return Err(OpenError::fatal(
                        "Pairing timed out. Type the passkey within 30 seconds.".into(),
                    ));
                }
                Ok(Err(e)) if e.kind() == ErrorKind::NotAuthorized => {
                    return Err(OpenError::fatal(format!(
                        "Pairing failed. Check the passkey. If it keeps failing, forget {name} in Android's Bluetooth settings and try again."
                    )));
                }
                Ok(Err(e)) => return Err(OpenError::retry(e)),
                Ok(Ok(())) => log::info!("BLE paired with {name}"),
            }
        }

        let data = info.read().await.map_err(OpenError::retry)?;
        let info = proto::parse_info(&data).map_err(|e| OpenError::fatal(e.to_string()))?;
        log::info!("BLE info from {name}: {info:?}");
        Ok((settings, result, info))
    }

    async fn write(&mut self, patch: &SettingsPatch) -> Result<(), Failed> {
        let conn = self
            .conn
            .as_ref()
            .ok_or("Not connected to a board. Scan and connect first.")?;
        (self.sink)(BleEvent::Busy("Sending to the board…".into()));
        let json = patch.to_json();
        // Log the fields, not the values: the patch can hold the WiFi password.
        log::info!("BLE writing {} bytes ({})", json.len(), field_names(patch));

        // Subscribe before writing, so the result can't slip past.
        let outcome = {
            let mut notes = conn.result.notify().await.map_err(describe)?;
            conn.settings
                .write(json.as_bytes())
                .await
                .map_err(describe)?;
            match timeout(RESULT_TIMEOUT, notes.next()).await {
                Ok(Some(Ok(data))) => proto::parse_result(&data),
                // No notification: the result is readable too.
                _ => {
                    log::warn!("BLE no result notification; reading it");
                    let data = conn.result.read().await.map_err(describe)?;
                    proto::parse_result(&data)
                }
            }
        };
        let result = outcome
            .map_err(|e| format!("The board's answer didn't parse: {e}"))?
            .ok_or("The board didn't answer the write.")?;
        log::info!("BLE result: {result:?}");
        let saved = matches!(result, WriteResult::Saved { .. });
        (self.sink)(BleEvent::Result(result));
        if saved {
            // The board restarts now; the dropped connection is expected.
            self.disconnect().await;
        }
        Ok(())
    }

    async fn disconnect(&mut self) {
        let Some(conn) = self.conn.take() else {
            return;
        };
        if let Some(adapter) = &self.adapter
            && let Err(e) = adapter.disconnect_device(&conn.device).await
        {
            log::warn!("BLE disconnect failed: {e}");
        }
        (self.sink)(BleEvent::Disconnected);
    }
}

/// A failed connection attempt, and whether trying again could help.
struct OpenError {
    message: String,
    retry: bool,
}

impl OpenError {
    fn retry(e: android_ble::Error) -> Self {
        Self {
            message: describe(e),
            retry: true,
        }
    }

    fn fatal(message: String) -> Self {
        Self {
            message,
            retry: false,
        }
    }
}

/// An android-ble error as a message for the user.
fn describe(e: android_ble::Error) -> String {
    match e.kind() {
        ErrorKind::AdapterUnavailable => "Bluetooth is off or unavailable.".into(),
        ErrorKind::NotConnected => {
            "The board disconnected. Is its setup window still open? (Hold IO0 for 3 s.)".into()
        }
        ErrorKind::Timeout => "The board didn't answer in time.".into(),
        ErrorKind::NotAuthorized => format!("Bluetooth permission or pairing problem: {e}"),
        _ => format!("Bluetooth error: {e}"),
    }
}

fn field_names(patch: &SettingsPatch) -> String {
    let fields = [
        ("wifi_ssid", patch.wifi_ssid.is_some()),
        ("wifi_pass", patch.wifi_pass.is_some()),
        ("mqtt_host", patch.mqtt_host.is_some()),
        ("mqtt_port", patch.mqtt_port.is_some()),
        ("mqtt_client_id", patch.mqtt_client_id.is_some()),
    ];
    fields
        .iter()
        .filter(|(_, set)| *set)
        .map(|(name, _)| *name)
        .collect::<Vec<_>>()
        .join(", ")
}
