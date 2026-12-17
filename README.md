# esp32-relay-android

An Android app, written entirely in Rust, that controls an ESP32 relay board over MQTT and sets up
the board's WiFi and broker over Bluetooth LE. There is no Kotlin or Java: the UI is
[Slint](https://slint.dev) markup rendered natively, MQTT runs on
[rumqttc](https://github.com/bytebeamio/rumqttc) with tokio, and Bluetooth on
[android-ble](https://crates.io/crates/android-ble).

The board runs the firmware from
[bunyawats/esp32-mqtt-4-relay](https://github.com/bunyawats/esp32-mqtt-4-relay), which defines the
MQTT contract this app follows.

<table>
  <tr>
    <th>Relays</th>
    <th>Settings</th>
  </tr>
  <tr>
    <td><img src="docs/screenshot.png" alt="Main screen with the board online: Lamp shown as a lit light bulb and Fan as an electric fan, both on, each with On, Off and Toggle buttons, and Board setup and Settings buttons at the top" width="300"></td>
    <td><img src="docs/screenshot-settings.png" alt="Settings screen with a name and icon for each relay, the broker host and port, and the MQTT topic names" width="300"></td>
  </tr>
  <tr>
    <th>Board setup: scan</th>
    <th>Board setup: configure</th>
  </tr>
  <tr>
    <td><img src="docs/screenshot-board-setup.png" alt="Board setup screen explaining how to open the board's setup window, with a Scan for boards button" width="300"></td>
    <td><img src="docs/screenshot-board-config.png" alt="Board setup screen connected to a board over Bluetooth, showing the board's state and fields for its WiFi network, password, MQTT broker host, port and client ID, with Save to board and Disconnect buttons" width="300"></td>
  </tr>
</table>

## Features

- Shows each relay's state and whether the board is online, as soon as the app opens (the board
  publishes a retained status).
- Each relay is shown as a light bulb, a toggle switch or an electric fan (which spins while on),
  with a name of your choice (e.g. "Lamp"), both set on the Settings screen.
- Tap the icon to toggle a relay, or use the On / Off / Toggle buttons. The icon only changes when
  the board confirms; the app never flips it on its own.
- Shows the board's rejections (`rejected_invalid_relay`, `rejected_invalid_command`).
- Detects a dropped board through its Last Will (`offline` on `esp32/relay_online`), with a 70s
  heartbeat timeout as a backstop.
- A Settings screen for relay names and icons and for the broker host, port and topic names, saved
  in the app's internal storage.
- Disconnects when the app goes to the background and reconnects when it comes back.
- A Board setup screen that changes the board's WiFi network, password and MQTT broker over
  Bluetooth, without reflashing it. See [Board setup](#board-setup).

## Topology

```mermaid
flowchart TB
    subgraph lan["Home WiFi / LAN"]
        broker["<b>MQTT broker</b><br/>e.g. Mosquitto<br/>mqtt-broker.local:1883"]
        app["<b>Android phone</b><br/>esp32-relay-android<br/>MQTT client + BLE client"]
        board["<b>ESP32 relay board</b><br/>esp32-mqtt-4-relay<br/>MQTT client + BLE setup service"]
    end
    relays["Relays<br/>lamp, fan, ..."]

    app <-->|"MQTT<br/>sends commands, receives status"| broker
    broker <-->|"MQTT<br/>receives commands, sends status"| board
    app <-.->|"Bluetooth LE<br/>board setup only"| board
    board --> relays
```

- **Relay control always goes through the broker.** The app and the board never talk to each other
  directly over WiFi. See [MQTT topics](#mqtt-topics) for the messages.
- **Bluetooth is only for [board setup](#board-setup).** It connects the phone straight to the board,
  so it works even when the board can't reach WiFi or the broker.

## Board setup

The board only accepts Bluetooth configuration while its setup window is open:

1. Hold the board's **IO0** button for 3 seconds until the LED blinks. (A board that can't reach
   WiFi or the broker for 3 minutes opens the window by itself.)
2. In the app, tap **Board setup**, then **Scan for boards**. The board shows up as
   `relay-setup-XXXX`. The first time, Android asks for the Nearby devices and Location
   permissions; both are needed to see the board.
3. Tap **Connect**. The first time, Android asks for the board's 6-digit passkey (`ble_passkey` in
   the firmware's `cfg.toml`).
4. Edit the fields and tap **Save to board**. Only the fields you changed are sent; leave the
   password empty to keep the current one. The board restarts with the new settings.

If you changed the broker host or port, the app offers to switch its own broker to match. A board
given wrong WiFi or broker settings reopens its setup window by itself after 3 minutes, so it can
always be fixed from the app.

## MQTT topics

| Direction | Topic | Payload |
|---|---|---|
| App → board | `esp32/relay/<n>` | `on` \| `off` \| `toggle` |
| Board → app | `esp32/relay_status` (retained) | `{"relays":["on","off"],"relay":1,"reason":"switch_on"}` |
| Board → app | `esp32/relay_online` (retained, Last Will) | `online` \| `offline` |

The number of relays comes from the length of the `relays` array, so the app adapts to the board.
All topic names can be changed in `cfg.toml` or on the Settings screen.

## Requirements

- macOS or Linux as the build machine (these steps were written on an Apple Silicon Mac).
- An arm64 Android phone (Android 12 / API 31 or newer) with Bluetooth LE and USB debugging enabled.
- An MQTT broker on your network (for example Mosquitto) and the relay board running the firmware
  above.

## Setup

1. Install Rust (stable) and the Android target:

   ```bash
   rustup target add aarch64-linux-android
   cargo install cargo-apk
   ```

2. Install the Android SDK and NDK, for example with Homebrew:

   ```bash
   brew install --cask android-commandlinetools
   sdkmanager "platform-tools" "platforms;android-35" "build-tools;35.0.0" "ndk;30.0.16248370"
   ```

   Use **NDK r30 or newer**. With r29, the app installs but crashes at launch with
   `cannot locate symbol "_ZNSt6__ndk113__hash_memoryEPKvm"`, because Slint's prebuilt Skia
   needs a newer libc++. After switching NDKs, run `cargo clean --target aarch64-linux-android`.

3. Point the build at them (add these to your shell profile):

   ```bash
   export ANDROID_HOME="$HOME/Library/Android/sdk"
   export ANDROID_NDK_ROOT="$ANDROID_HOME/ndk/30.0.16248370"
   export PATH="$ANDROID_HOME/platform-tools:$PATH"
   ```

4. Optionally set your own defaults. Without `cfg.toml`, the built-in defaults apply, and
   everything except the client ID prefix can also be changed in the app:

   ```bash
   cp cfg.toml.example cfg.toml   # gitignored
   ```

   ```toml
   [esp32-relay-android]
   broker_host = "mqtt-broker.local"   # or an IP if the phone can't resolve .local names
   broker_port = 1883
   client_id_prefix = "esp32-relay-android"
   topic_relay_prefix = "esp32/relay"
   topic_status = "esp32/relay_status"
   topic_availability = "esp32/relay_online"
   ```

## Build and run

With the phone plugged in over USB (check with `adb devices`):

```bash
cargo apk run --target aarch64-linux-android --lib
```

This builds the APK, installs it, launches it and then tails logcat (stop it with Ctrl-C).

To build and install without tailing the log:

```bash
cargo apk build --target aarch64-linux-android --lib     # -> target/debug/apk/esp32-relay-android.apk
adb install -r target/debug/apk/esp32-relay-android.apk
adb shell am start -n dev.bunyawat.esp32relay/android.app.NativeActivity
adb logcat -s esp32relay:V RustStdoutStderr:V             # app logs
```

## Tests

The MQTT contract (topics, status parsing, the online/offline rule), the Bluetooth configuration
contract and the settings code have no Android dependencies, so they run on the build machine:

```bash
cargo test
cargo clippy
```

To try the app against the real board, watch the traffic from another terminal:

```bash
mosquitto_sub -h mqtt-broker.local -t 'esp32/#' -v
mosquitto_pub -h mqtt-broker.local -t esp32/relay/1 -m toggle   # the app should update
```

## Troubleshooting

- **The status line stays on "Connecting to …" and never says "Connected to broker":** the phone may not resolve the broker's `.local`
  name. Enter the broker's IP address on the Settings screen.
- **The board shows "offline":** the broker holds the board's Last Will. Check that the board is
  powered and on WiFi; it publishes `online` again when it reconnects.
- **Two apps keep kicking each other off:** each install gets its own client ID, saved in
  `files/settings.json`. Don't reuse the firmware's client ID.
- **Board setup finds no boards:** the setup window is closed (hold IO0 for 3 s again; it also
  closes after a save and 5 minutes after the last disconnect), or the Location permission was
  denied. Android hides Bluetooth scan results from apps without it.
- **Connect fails after the board was reflashed:** reflashing erases the board's pairing. Tap
  Connect again; if it still fails, remove `relay-setup-XXXX` under Android's Bluetooth settings.
- **Inspect the saved settings:**

  ```bash
  adb shell "run-as dev.bunyawat.esp32relay cat /data/user/0/dev.bunyawat.esp32relay/files/settings.json"
  ```

## Project layout

| Path | Contents |
|---|---|
| `src/protocol.rs` | MQTT contract: topics, status parsing, online/offline rule (unit-tested) |
| `src/settings.rs` | User settings, validation, atomic JSON save/load (unit-tested) |
| `src/config.rs` | `cfg.toml` defaults and client ID generation |
| `src/mqtt.rs` | MQTT task: rumqttc event loop, liveness watchdog |
| `src/ble_protocol.rs` | Bluetooth configuration contract: `info`/`result` parsing, building and validating the settings write (unit-tested) |
| `src/ble.rs` | Bluetooth worker: permissions, scan, connect and pair, read and write |
| `src/board_setup.rs` | The Board setup screen's logic |
| `src/lib.rs` | Slint glue and the `android_main` entry point, lifecycle handling |
| `ui/app-window.slint` | The UI |

## Limitations

- Plain `mqtt://` only (no TLS). TLS support is left out on purpose, because it pulls C code into the
  Android build; add it back if your broker needs it.
- The connection only lives while the app is in the foreground. Staying connected in the background
  would need an Android foreground Service, which needs Java.
