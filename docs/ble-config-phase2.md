# Phase 2: BLE configuration screen (handoff)

Written 2026-12-16 from the firmware repo session. This is the next piece of work for this app.

> **Status (2026-12-16): done.** Implemented in `src/ble_protocol.rs`, `src/ble.rs` and
> `src/board_setup.rs`. Answers to the questions below: android-ble for GATT, `min_sdk` 31, and the
> app offers to switch its own broker after a saved host/port change. What the board tests found is
> in `CLAUDE.md`, section "Board setup (BLE)". Tests 1-5 below passed (3 and 5 in the spike);
> changing `mqtt_host` from the app is still untried.

## What it is

The relay board's firmware (`../esp32_mqtt_4_relay`, phase 1, merged as PR #5) can now change its
WiFi and MQTT settings over Bluetooth LE, without a rebuild or a reflash. Phase 2 is a setup screen
in this app that does the same from the phone: scan for the board, pair, show its current settings
and state, let the user edit them, and write them back.

**The contract is `../esp32_mqtt_4_relay/docs/ble-config.md`, section "GATT interface".** It is the
source of truth, the same way the firmware's README is for MQTT. Read it before writing code. The
summary below is only for orientation.

## The contract in short

- One primary service, advertised, UUID `5e2a0000-7c1b-4d0e-9a51-3f7b2c8d1e00`. Scan by this UUID.
  Characteristics share the base `5e2a00XX-7c1b-4d0e-9a51-3f7b2c8d1e00`:
  - `5e2a0001` `info`: read, encrypted and authenticated. JSON: `proto`, `fw`, `mac`,
    `settings` (`wifi_ssid`, `wifi_pass_set`, `mqtt_host`, `mqtt_port`, `mqtt_client_id`; the
    WiFi password is never readable), `source` (`saved`|`defaults`), `state` (`wifi`, `ip`,
    `mqtt`: `subscribed`|`disconnected`), `window` (`button`|`auto`).
  - `5e2a0002` `settings`: write, encrypted and authenticated, up to 512 bytes (long write).
    A JSON object with **only the fields to change** (`wifi_ssid`, `wifi_pass`, `mqtt_host`,
    `mqtt_port`, `mqtt_client_id`). Unknown fields are rejected. Nothing is saved unless every
    field is valid.
  - `5e2a0003` `result`: read and notify. `{"status":"saved","restart_ms":1000}`,
    `{"status":"rejected","field":"mqtt_port","reason":"..."}` or `{"status":"error","reason":"..."}`.
    **Subscribe to `result` before writing `settings`.** On `saved` the board restarts, so the
    connection drops; that is success, not an error.
- `proto` is 1. Refuse a newer `proto` the app doesn't know.
- Validation rules (mirror them in the UI, but the board has the final word): SSID 1-32 bytes;
  password empty (open network) or 8-63 bytes; host 1-253 chars (hostname or IPv4); port 1-65535;
  client ID 1-64 chars. The firmware's rules are in `../esp32_mqtt_4_relay/src/settings.rs`.
- Pairing: LE Secure Connections with MITM. The board is DisplayOnly with a fixed 6-digit passkey,
  so Android shows its own dialog and the user types the passkey. The passkey is in the firmware's
  gitignored `cfg.toml` (`ble_passkey`); ask the user for it, and never commit it here either.

## How the board behaves

- BLE is off unless the configuration window is open. It opens when IO0 is held for 3 s (only
  once the firmware runs, about 5 s after power-on), or by itself after WiFi or MQTT has been down
  for 3 minutes. It closes 5 minutes after the last disconnect once the board is healthy.
- Advertised (and GAP) name: `relay-setup-XXXX`, last two bytes of the WiFi MAC. This board is
  `relay-setup-7740` (MAC `70:4b:ca:5b:77:40`).
- Relays and MQTT keep working while the window is open.
- The MQTT topics are not configurable over BLE; this app's MQTT side is unaffected.

## Things found on the board that the app must handle

- **nRF Connect on Android delivered the first write and then nothing**, not even an MTU request,
  until the phone disconnected, while a Mac worked on the same firmware. Test this app's writes
  early. Request an MTU of 247 right after connecting; writes longer than MTU-3 need a long
  (prepared) write. A long write at the default MTU of 23 has never been tested on the board.
- **A merged-image flash erases the board's bonds**, but the phone keeps its half, so the next
  connect fails until the user forgets `relay-setup-XXXX` in Android's Bluetooth settings. When
  pairing or encryption fails, tell the user to do that.
- A failed connection attempt used to stop advertising silently; the firmware now restarts it
  within a second. If the board disappears from a scan, rescan once before giving up.

## Android side, to decide and check

- **This app is Rust-only, and that is the main design question.** Android's BLE API is Java
  (`BluetoothGatt` reports through `BluetoothGattCallback`, which has to be subclassed), so pure
  JNI calls from Rust may not be enough. Check the options before building the screen, for example
  `btleplug`'s Android support (check what Java code it needs in the APK and whether cargo-apk can
  package it) or a small helper class. Anything that adds Java/Kotlin breaks the "Rust only" rule
  in `CLAUDE.md`, so ask the user before choosing that. A small spike (scan, connect, read
  `info`) on the vivo phone is the right first step, like the firmware's `ble_spike`.
- Permissions: Android 12+ needs the runtime permissions `BLUETOOTH_SCAN` (it can be declared with
  `neverForLocation`) and `BLUETOOTH_CONNECT`. The app's `min_sdk_version` is 26, so Android 8-11
  would need `BLUETOOTH`, `BLUETOOTH_ADMIN` and location instead; consider raising `min_sdk` to 31
  if only this phone matters (ask the user). A NativeActivity doesn't get
  `onRequestPermissionsResult`, so request them through JNI and re-check on `Resume`.
- Firmware open question that lands here: after the user changes the board's `mqtt_host`/port,
  should the app offer to update its own broker setting to match? Ask the user.

## Reference client

`../esp32_mqtt_4_relay/tools/ble_config.py` (`uv run tools/ble_config.py scan|info|set '<json>'`)
is a working client on the Mac: scan by service UUID, connect, read `info` (retrying while the OS
pairing dialog is up), subscribe to `result`, write `settings`. Follow its flow, and use it to
check the board when the app misbehaves.

## Testing on the board

Open the window (hold IO0 for 3 s, or ask the user to), then from the app:

1. Scan finds `relay-setup-7740`; connect and pair with the passkey.
2. `info` shows the current settings and state.
3. Write a bad value (e.g. `{"mqtt_port":0}`): `result` is `rejected` with the field, and nothing
   changes.
4. Write a valid change: `result` is `saved`, the board restarts and comes back on MQTT with it.
   Changing `mqtt_host` has never been tested on the board; set it back afterwards (or use the Mac
   tool if the board ends up unreachable).
5. A long value (e.g. a 60+ byte payload) goes through.

Watch the board's serial log through the firmware repo (see its `CLAUDE.md` and memory) when
something fails; it logs connects, pairing, writes and results.
