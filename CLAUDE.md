# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Project

Android app, written **entirely in Rust** (no Kotlin/Java source), that controls the user's ESP32
relay board over MQTT and configures the board's WiFi and broker over Bluetooth LE. The firmware lives in the sibling repo
[`bunyawats/esp32-mqtt-4-relay`](https://github.com/bunyawats/esp32-mqtt-4-relay) and is the
source of truth for the MQTT contract below. If the two disagree, check that repo's README and
`src/main.rs` before changing anything here.

Local checkout: `../esp32_mqtt_4_relay` (underscores, unlike the GitHub name). The relevant code
in its `src/main.rs` is `publish_status`, `parse_relay_topic` and `HEARTBEAT_SECS`.

**Current status:** all 7 milestones done. Milestone 7 (Board setup screen, BLE configuration of
the board) is verified on the phone against `relay-setup-7740`: scan, connect, read `info`,
"nothing changed", and a client ID change saved and reverted. Not yet tried on the phone: the
broker-sync offer (needs a host/port change) and first-time pairing through the page (pairing itself
worked in the spike). See [Board setup (BLE)](#board-setup-ble) below.

Milestones 1-6: On the phone (vivo V2610, Android 17) the app connects to the
broker, shows relay states and board online/offline, sends On/Off/Toggle per relay (buttons enabled
only while the broker is connected and the board is online), shows the board's rejections, and has a
settings screen (relay names and icons, broker) saved to internal storage. Each relay is drawn as a
light bulb, a toggle switch or a fan (`ui/icons/fan.svg`, spins while on); tapping it sends `toggle`. Milestone 6 (firmware `dc8ceef`:
retained status and a Last Will on `esp32/relay_online`) is flashed and verified: the app shows relay
states and "online" right at launch. Lifecycle is handled: on Android `Pause` the app stops the MQTT task (no socket held in the
background) and on `Resume` it reconnects and shows "unknown" until fresh status arrives.

Code map:
- `src/protocol.rs`: pure MQTT contract (topics, status parsing, offline rule), unit-tested.
- `src/settings.rs`: user settings (`StoredSettings`, including per-relay `RelayPrefs` name and icon),
  validation, atomic JSON save/load, unit-tested.
- `src/config.rs`: `cfg.toml` defaults via toml-cfg, client-ID generation.
- `src/mqtt.rs`: tokio thread, rumqttc loop, liveness watchdog, `stop()`. Reports `MqttEvent`s
  through a callback, no Slint imports.
- `src/ble_protocol.rs`: pure BLE configuration contract (UUIDs, `info`/`result` parsing, building
  the `settings` write from the form with only changed fields, validation mirroring the firmware),
  unit-tested.
- `src/ble.rs` (Android only): BLE worker thread on android-ble. `BleCommand`s in, `BleEvent`s out
  through a callback, no Slint imports, like `mqtt.rs`. Asks for the runtime permissions itself.
- `src/board_setup.rs` (Android only): the Board setup page, drives the worker from the Slint
  callbacks and offers the broker sync.
- `src/lib.rs`: Slint glue (`App` state). `android_main` uses `init_with_event_listener` and
  forwards Pause/Resume/Stop to `on_lifecycle`, which runs on the UI thread. Android sends a Resume at
  startup too; `resume()` ignores it unless the app was paused. Reconnecting bumps a generation counter so events from the
  stopped task are ignored.

Settings live in `files/settings.json` in the app's internal storage, written on first launch so
the client ID stays the same per install. Inspect them with
`adb shell "run-as dev.bunyawat.esp32relay cat /data/user/0/dev.bunyawat.esp32relay/files/settings.json"`.

Slint text fields on Android: the keyboard's in-progress word is only committed to `text` when the
field loses focus. Call `clear-focus()` on the `LineEdit`s before reading them in a button handler,
or the last word typed can be missing.

Development machine: macOS (Mac mini, Apple Silicon). Target: a physical Android phone (arm64)
over USB/adb. The emulator is optional.

## Stack

- **UI:** [Slint](https://slint.dev) with its Android backend (`android-activity`). The UI is
  declared in `.slint` markup and rendered natively, with no WebView.
- **MQTT:** `rumqttc` (async, tokio) with `default-features = false`, plain `mqtt://` only. Its default
  `use-rustls` feature pulls in aws-lc-rs (C code); add TLS back only when the broker needs it. Never
  pull in OpenSSL, which is painful to cross-compile for Android.
- **Async:** `tokio` multi-thread runtime, running on its own thread next to the Slint event loop.
- **JSON:** `serde` + `serde_json` for the status payload.
- **BLE:** [`android-ble`](https://crates.io/crates/android-ble) 0.2 (bluest-compatible API).
  `BluetoothGattCallback` and `ScanCallback` are abstract Java classes, so no crate can do GATT
  from pure JNI: android-ble's `build.rs` compiles two tiny forwarding classes with the SDK's
  javac/d8 into a dex that is embedded in our `.so` and loaded in memory (no Gradle, nothing extra
  for cargo-apk). The user accepted this as compatible with the Rust-only rule (2026-12-16): this
  repo has no Java source. Runtime permissions use `jni-min-helper`'s
  `PermissionRequest::request_with_activity` with `AndroidApp::activity_as_ptr`.
- **Packaging:** `cargo-apk` first. If it causes trouble, try `xbuild` (`x build --platform android`).
- Slint's Android backend feature (and `android-activity`) does not compile for a macOS host. Put it
  under `[target.'cfg(target_os = "android")'.dependencies]` and put `android_main` behind
  `#[cfg(target_os = "android")]`, or host `cargo test` will fail to build.
- Android draws the app edge-to-edge (target SDK 35), so pad top-level layouts with the `Window`'s
  `safe-area-insets`. On this phone the insets only arrive after the first frame.
- The crate is a `cdylib` with an `android_main(app: slint::android::AndroidApp)` entry point.

Slint renames its Android feature between releases (`backend-android-activity-05`, `-06`, ...).
Before editing `Cargo.toml`, check the current name in the Slint docs for the version you use.

## MQTT contract (from the firmware)

| Direction | Topic | Payload | Retained |
|---|---|---|---|
| App → board | `esp32/relay/<n>` (n = 1..2) | `on` \| `off` \| `toggle` | no |
| Board → app | `esp32/relay_status` | JSON, see below | yes, except `rejected_*` |
| Board → app | `esp32/relay_online` | `online` \| `offline` (Last Will) | yes |

```json
{"relays":["on","off"],"relay":1,"reason":"switch_on"}
{"relays":["on","off"],"relay":null,"reason":"heartbeat"}
```

- `relay` is `null` for `heartbeat`, `connected` and `rejected_invalid_relay`, and the relay
  number for `switch_*` and `rejected_invalid_command`. Parse it as `Option<u8>`.
- `relays[i]` is the state of relay `i+1`. Treat the array length as the relay count; don't
  hardcode 2.
- `reason` is one of `switch_on`, `switch_off`, `switch_toggle`, `connected`, `heartbeat`,
  `rejected_invalid_relay`, `rejected_invalid_command`. Show the two `rejected_*` reasons to the
  user, e.g. as a toast or error line.
- Status is published after every command, on every (re)connect of the board, and **every 30s as
  a heartbeat**. Since milestone 6 it is **retained** (rejections aren't), so a new subscriber gets
  the current state at once. Don't optimistically flip a switch in the UI; wait for the echo.
- Availability: the board publishes retained `online` right before its `connected` status, and
  registers retained `offline` as its **Last Will** with a 15s keepalive, so the broker announces
  a dropped board within about 22s.
- Online/offline rule (`Liveness::evaluate`): `offline` on the availability topic means offline
  at once. Otherwise the board is online while a status arrived within the last 70s, and unknown
  before the first one. The heartbeat rule stays as a backstop for a board that is connected but
  stuck, and it keeps the app working with older firmware that has no availability topic.
- Topic names come from the firmware's `cfg.toml` (`topic_relay_prefix`, `topic_status`,
  `topic_availability`). Keep them configurable here as well, with these values as defaults.
- Messages are published at **QoS 1** (at least once), so duplicates can arrive. Each status is a
  full snapshot, so applying it twice is harmless.
- The firmware subscribes to `<topic_relay_prefix>/+`. A relay number outside `1..=relays.len()`
  gets `rejected_invalid_relay`, so only build command topics for known relays. Don't show relay
  buttons until the first status has told you how many relays there are.
- The firmware trims whitespace from command payloads before matching `on`/`off`/`toggle`.
- `topic_status` and `topic_availability` must **not** be under `topic_relay_prefix/`, or the
  board receives its own messages. The settings screen validates this.

## Board setup (BLE)

The contract is the firmware's `docs/ble-config.md`, section "GATT interface" (service
`5e2a0000-7c1b-4d0e-9a51-3f7b2c8d1e00`, characteristics `info` read, `settings` write, `result`
notify; `proto` 1). The board advertises as `relay-setup-XXXX` only while its setup window is open
(hold IO0 for 3 s, or automatically after 3 minutes without WiFi/MQTT; it closes 5 minutes after
the last disconnect, and after a save, since the board restarts). Pairing is LE Secure Connections
with a 6-digit passkey from the firmware's gitignored `cfg.toml` (`ble_passkey`); never commit it.

What the spike and the tests on the vivo found (all handled in `src/ble.rs`):
- **Location permission:** cargo-apk 0.10 can't set `usesPermissionFlags="neverForLocation"` on
  `BLUETOOTH_SCAN`, and without it Android silently drops every scan result unless
  `ACCESS_FINE_LOCATION` is granted too. So the app asks for scan, connect and fine location.
- android-ble's `scan()` only returns once a first result arrives; keep the whole scan inside a
  timeout.
- android-ble gives up on a read after 5 s, but the user needs up to 30 s to type the passkey, so
  call `Device::pair()` before the first encrypted read.
- After the board is reflashed (bonds erased), the first connect drops at once and Android 17 deletes
  its stale bond by itself; the second attempt pairs fresh. The worker connects twice.
- MTU negotiates to 256 (251-byte writes); writes of 15-91 bytes got their `result` in 0.2 s. The
  nRF Connect "first write, then nothing" stall did not happen with this app.
- The permission and pairing dialogs **pause** the activity, so the BLE worker is stopped on Android
  `Stop` and when the page closes, never on `Pause`.
- Never log a `SettingsPatch` with its values: it can hold the WiFi password (`BleCommand`'s
  `Debug` prints only field names).
- After a saved `mqtt_host`/`mqtt_port` change the page offers to switch the app's own broker
  (user decision, 2026-12-16).

Driving the page from adb: see the phone memory for tap scaling; to edit a `LineEdit`, clear it
with its x button and `adb shell input text <value>` (repeated delete keyevents are unreliable).

## Architecture

- **Slint event loop (main thread):** owns the UI. Never block it.
- **MQTT task (tokio):** owns the `rumqttc` `EventLoop` and calls `poll()` in a loop. On
  `ConnAck` it (re)subscribes to the status topic; with a clean session, subscriptions are lost on
  every reconnect. On errors it sleeps about 2s and keeps polling, which is how rumqttc reconnects.
- **UI → MQTT:** Slint callbacks call `AsyncClient::try_publish` (non-blocking) or send over a
  channel to the MQTT task.
- **MQTT → UI:** parse the JSON in the MQTT task, then update the UI with
  `slint::invoke_from_event_loop` through a `Weak<AppWindow>` handle.
- **Offline watchdog:** a tokio interval (e.g. every 5s) compares the time since the last status
  with the 70s threshold and updates an `online` property.
- Keep protocol logic (topic building, payload parsing, the `Status` struct, the offline rule) in
  a **platform-independent module** (e.g. `src/protocol.rs`) with no Slint or Android imports, so
  it can be unit-tested on the Mac with plain `cargo test`.

## Configuration

Broker URL, port, client ID and topic names. Start with compile-time constants or a gitignored
`cfg.toml` (same pattern as the firmware, via `toml-cfg`), with a `cfg.toml.example` committed.
A later step can add a settings screen that persists to the app's internal storage
(`AndroidApp::internal_data_path()`).

Use a **unique client ID** per app install (e.g. append a random suffix). If the app reuses the
firmware's client ID, the broker kicks one of them off.

The firmware connects to the broker by `.local` mDNS hostname. Android's resolver may not resolve
`.local` names from native code on every Android version. The vivo V2610 (Android 17) does resolve
`mqtt-broker.local`. If another phone can't, set an IP as `broker_host` in `cfg.toml`, let the user
enter one, or add mDNS discovery with the `mdns-sd` crate.

`cfg.toml` (gitignored; copy `cfg.toml.example`), section `[esp32-relay-android]`, sets the defaults:
`broker_host`, `broker_port`, `client_id_prefix`, `topic_relay_prefix`, `topic_status`. Without the
file, the defaults in `src/config.rs` apply. The user can override host, port and topics on the
Settings screen (an IP works when `.local` doesn't resolve).

## Android specifics

- `INTERNET` permission is required. Set it under `[package.metadata.android]` in `Cargo.toml`.
- Plain `mqtt://` (port 1883) is cleartext. If the connection fails silently, add a network
  security config, or set `uses_cleartext_traffic = true` in the cargo-apk metadata.
- The connection only lives while the app is in the foreground. A foreground Service would need a
  Java class, which breaks the "Rust only" rule, so it is out of scope unless the user asks.
- Handle lifecycle events (`Resume`/`Pause`). On resume, reconnect if needed and keep showing
  "unknown" until fresh status arrives. BLE stops on `Stop`, not `Pause` (see above).
- `min_sdk_version` is 31 (Android 12): only the Android 12+ Bluetooth permissions are handled.
  Permissions in the manifest: `INTERNET`, `BLUETOOTH_SCAN`, `BLUETOOTH_CONNECT`,
  `ACCESS_FINE_LOCATION`, plus the `android.hardware.bluetooth_le` feature.

## Build & run (macOS)

One-time setup:

```bash
brew install --cask android-commandlinetools   # or install Android Studio
# Installed on this Mac: platforms android-35/36, build-tools 34-36, NDK 30.0.16248370 (r30).
# Use NDK r30 or newer. The prebuilt skia-binaries that Slint's Android renderer links need
# `std::__ndk1::__hash_memory`, which r29 libc++ lacks: the app then installs but dies at launch
# with `dlopen failed: cannot locate symbol "_ZNSt6__ndk113__hash_memoryEPKvm"`.
# After switching NDKs, run `cargo clean --target aarch64-linux-android`.
export ANDROID_HOME="$HOME/Library/Android/sdk"
export ANDROID_NDK_ROOT="$ANDROID_HOME/ndk/30.0.16248370"
export PATH="$ANDROID_HOME/platform-tools:$PATH"         # adb is not on PATH otherwise
rustup target add aarch64-linux-android
cargo install cargo-apk
```

Day to day:

```bash
cargo test                                         # host tests (protocol, settings, ble_protocol)
cargo test protocol::                              # only the protocol module
cargo test parses_heartbeat -- --nocapture         # one test by name, with output
cargo clippy
cargo apk run --target aarch64-linux-android --lib # build, install and launch on USB phone
cargo apk build --target aarch64-linux-android --lib # APK only -> target/debug/apk/
# `cargo apk run` tails logcat and never exits. In scripts, build, then:
adb install -r target/debug/apk/esp32-relay-android.apk
adb shell am start -n dev.bunyawat.esp32relay/android.app.NativeActivity
adb logcat -s esp32relay:V RustStdoutStderr:V       # app logs (android_logger tag is `esp32relay`)
```

Use the normal stable toolchain. Don't copy the firmware's `esp` toolchain or its
`.cargo/config.toml` into this repo.

## Testing against the real board

With the board online, watch traffic from the Mac while using the app:

```bash
mosquitto_sub -h <broker-host>.local -t 'esp32/#' -v
mosquitto_pub -h <broker-host>.local -t esp32/relay/1 -m toggle   # app UI should update
```

For the global MQTT/broker troubleshooting skills, see the firmware repo's CLAUDE.md
(`local-mqtt-broker`).

## Milestones

1. Scaffold: Slint window builds and runs on the phone (`cargo apk run`).
2. `src/protocol.rs` + unit tests (status JSON parsing, topic building, offline rule).
3. MQTT connect, subscribe to status, show relay states and online/offline.
4. On/Off/Toggle buttons per relay; show rejections.
5. Broker settings screen + persistence; resolve the `.local` question.
6. (Optional, firmware repo) retained status + Last Will, then simplify the app.
7. BLE configuration screen (phase 2 of the firmware's `docs/ble-config.md`): scan, pair, read
   `info`, edit and write the board's WiFi/MQTT settings. Done; the original handoff is
   [`docs/ble-config-phase2.md`](docs/ble-config-phase2.md).

## Conventions

- Rust only (no Java/Kotlin source in this repo), idiomatic, with no `unwrap()` on network or parse paths. Surface errors in the UI or
  logs.
- `cargo clippy` and `cargo test` must pass before committing. Also run
  `cargo clippy --target aarch64-linux-android` for the Android-only modules; it reports a false
  `missing_const_for_thread_local` on `lib.rs`'s `thread_local!` (both statics already are `const`
  or can't be), which can be ignored.
- Keep this file up to date when the MQTT contract or the build steps change.
