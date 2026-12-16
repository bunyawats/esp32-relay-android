//! Milestone 7 spike: scan for the board's BLE configuration service, connect, pair, read
//! `info`, subscribe to `result` and write two payloads the board rejects (nothing is saved).
//! Temporary; replaced by the real BLE module once the spike has answered its questions.

use std::error::Error;
use std::time::Duration;

use android_ble::{Adapter, Uuid};
use futures_lite::StreamExt;
use jni::objects::JObject;
use jni_min_helper::{PermissionRequest, jni_with_env};
use slint::android::AndroidApp;

const SERVICE: Uuid = Uuid::from_u128(0x5e2a0000_7c1b_4d0e_9a51_3f7b2c8d1e00);
const INFO: Uuid = Uuid::from_u128(0x5e2a0001_7c1b_4d0e_9a51_3f7b2c8d1e00);
const SETTINGS: Uuid = Uuid::from_u128(0x5e2a0002_7c1b_4d0e_9a51_3f7b2c8d1e00);
const RESULT: Uuid = Uuid::from_u128(0x5e2a0003_7c1b_4d0e_9a51_3f7b2c8d1e00);

// cargo-apk can't declare BLUETOOTH_SCAN with usesPermissionFlags="neverForLocation", and
// without that flag Android silently drops every scan result unless location is granted too.
const PERMISSIONS: [&str; 3] = [
    "android.permission.BLUETOOTH_SCAN",
    "android.permission.BLUETOOTH_CONNECT",
    "android.permission.ACCESS_FINE_LOCATION",
];

static RUNNING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

type Report = Box<dyn Fn(String) + Send>;

/// Runs the spike on its own thread; `report` gets each step (also logged).
pub fn start(app: AndroidApp, report: impl Fn(String) + Send + 'static) {
    let report: Report = Box::new(move |s: String| {
        log::info!("BLE spike: {s}");
        report(s);
    });
    if RUNNING.swap(true, std::sync::atomic::Ordering::SeqCst) {
        report("already running".into());
        return;
    }
    std::thread::spawn(move || {
        if let Err(e) = run(&app, &report) {
            report(format!("failed: {e}"));
        }
        RUNNING.store(false, std::sync::atomic::Ordering::SeqCst);
    });
}

fn run(app: &AndroidApp, report: &Report) -> Result<(), Box<dyn Error>> {
    let request = jni_with_env(|env| {
        // A global ref owned by android-activity, valid while the app runs.
        let activity = unsafe { JObject::from_raw(env, app.activity_as_ptr().cast()) };
        PermissionRequest::request_with_activity(&activity, PERMISSIONS)
    })?;
    if let Some(request) = request {
        report("asking for Bluetooth permissions".into());
        for (name, granted) in request.wait() {
            if !granted {
                return Err(format!("{name} denied").into());
            }
        }
    }
    report("permissions granted".into());

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()?;
    runtime.block_on(gatt(report))
}

async fn gatt(report: &Report) -> Result<(), Box<dyn Error>> {
    use tokio::time::timeout;

    let adapter = Adapter::default().await?;
    timeout(Duration::from_secs(5), adapter.wait_available())
        .await
        .map_err(|_| "Bluetooth is off")??;

    report("scanning".into());
    // android-ble's scan() itself only returns once the first result arrives.
    let found = timeout(Duration::from_secs(15), async {
        let mut scan = adapter.scan(&[SERVICE]).await?;
        Ok::<_, android_ble::Error>(scan.next().await)
    })
    .await
    .map_err(|_| "no board found in 15 s (is the config window open?)")??
    .ok_or("scan ended")?;
    let device = found.device;
    let name = device.name().unwrap_or_else(|_| "?".into());
    report(format!(
        "found {name} ({}), rssi {:?}, paired {:?}",
        device.id(),
        found.rssi,
        device.is_paired().await
    ));

    adapter.connect_device(&device).await?;
    report("connected".into());
    let service = device
        .discover_services_with_uuid(SERVICE)
        .await?
        .into_iter()
        .next()
        .ok_or("service not found")?;
    let chars = service.characteristics().await?;
    let find = |uuid| {
        chars
            .iter()
            .find(|c| c.uuid() == uuid)
            .ok_or(format!("characteristic {uuid} not found"))
    };
    let (info, settings, result) = (find(INFO)?, find(SETTINGS)?, find(RESULT)?);
    report(format!("max write len {:?}", settings.max_write_len()));

    // Pair before the first encrypted read: android-ble gives up on a read after 5 s, and
    // pairing needs the user to type the passkey (Bluetooth's pairing timeout is 30 s).
    if !device.is_paired().await? {
        report("pairing: type the board's passkey in Android's dialog".into());
        timeout(Duration::from_secs(60), device.pair())
            .await
            .map_err(|_| "pairing timed out")??;
        report("paired".into());
    }
    let value = info.read().await?;
    report(format!("info: {}", String::from_utf8_lossy(&value)));

    let mut notes = result.notify().await?;
    report("subscribed to result".into());

    let long_id = "x".repeat(70);
    let payloads = [
        r#"{"mqtt_port":0}"#.to_string(),
        format!(r#"{{"mqtt_client_id":"{long_id}"}}"#),
    ];
    for payload in payloads {
        report(format!("writing {} bytes: {payload}", payload.len()));
        settings.write(payload.as_bytes()).await?;
        match timeout(Duration::from_secs(10), notes.next()).await {
            Ok(Some(Ok(v))) => report(format!("result: {}", String::from_utf8_lossy(&v))),
            Ok(Some(Err(e))) => report(format!("result error: {e}")),
            Ok(None) => report("result stream ended".into()),
            Err(_) => report("no result within 10 s".into()),
        }
    }
    drop(notes);

    adapter.disconnect_device(&device).await?;
    report("done, disconnected".into());
    Ok(())
}
