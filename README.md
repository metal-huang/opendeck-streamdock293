# opendeck-streamdock293

Native 5×3 [OpenDeck](https://github.com/nekename/OpenDeck) hardware plugin for **Mirabox StreamDock 293 / 293V2** (`0x5500:0x1001`), written in Rust. Both models share the same USB VID:PID and key/image layout and appear in OpenDeck as **Mirabox StreamDock 293V2** (currently verified on firmware `V2.293V2.00.001`).

## Supported Hardware

| Model | USB VID:PID | Grid | Key Image | Wire Protocol | Tested On |
|---|---|---|---|---|---|
| Mirabox StreamDock 293 / 293V2 (shown in OpenDeck as `Mirabox StreamDock 293V2`) | `0x5500:0x1001` | 5×3 (15 LCD keys) | 100×100 JPEG (180° rotated, ≤10240 bytes / 10 KiB best-effort target; quality steps down, not a hard cap) | HID `0xFFA0/0x0001`, CRT v3 512-byte HID payload (513-byte frame incl. 1-byte report ID) + per-image `STP`, press & release | Windows 11 (fw `V2.293V2.00.001`) |

## Why a Separate Plugin?

`opendeck-akp153` targets 3×6 (18-key, 90°-rotated) boards. The original 5×3 Mirabox 293 / 293V2 (`0x5500:0x1001`) uses a 5×3 row-major grid, 100×100 JPEG tiles rotated 180°, 512-byte HID payload transfers (513 bytes with the leading report ID) with v3 `ACK` press/release events, no USB serial number, and requires per-image `STP` commits with pacing.

## Installation

Requires an [OpenDeck](https://github.com/nekename/OpenDeck) application release supporting OpenAction device plugins (note: the `MinimumVersion` fields in `manifest.json` are informational and are not enforced by OpenDeck).

1. Download the release archive (`io.github.metal-huang.streamdock293.sdPlugin.zip`) or build from source.
2. Place the `io.github.metal-huang.streamdock293.sdPlugin` folder into your OpenDeck plugins directory:
   - **Windows**: `%APPDATA%\opendeck\plugins\`
   - **Linux**: `~/.config/opendeck/plugins/` — additionally install the udev rules file (not bundled inside the release zip) and reload udev, then unplug and replug the device:
     ```bash
     curl -fsSLO https://raw.githubusercontent.com/metal-huang/opendeck-streamdock293/main/40-opendeck-streamdock293.rules
     sudo install -m 644 40-opendeck-streamdock293.rules /etc/udev/rules.d/40-opendeck-streamdock293.rules
     sudo udevadm control --reload-rules && sudo udevadm trigger
     ```
   - **macOS**: `~/Library/Application Support/opendeck/plugins/` (the prebuilt release archive ships an Apple Silicon `arm64` binary only; Intel Mac users should build from source below)
3. Close the vendor `StreamDock.exe` app so it releases the USB HID handle, then start OpenDeck.

## Runtime Configuration

- `STREAMDOCK293_ROTATE`: runtime environment variable read on image upload (`0`, `90`, `270`; defaults to `180`). Use this if a specific hardware revision mounts the panel in a different orientation. Because OpenDeck spawns the plugin as a child process, configure this variable in your user/system environment before starting OpenDeck (and restart OpenDeck after changing it).

## Building from Source

Prerequisites:
- **Rust ≥ 1.85** (`edition = "2024"`)
- **Linux**: `libudev-dev` (e.g. `sudo apt-get install -y libudev-dev`)

Build using the committed `Cargo.lock` and assemble the `.sdPlugin` bundle with the exact `CodePath*` binary name expected by `manifest.json`:

```bash
cargo build --release --locked
```

Then assemble `io.github.metal-huang.streamdock293.sdPlugin/`:

- Copy `manifest.json` and the `assets/` directory into `io.github.metal-huang.streamdock293.sdPlugin/`.
- Copy and rename the compiled binary from `target/release/` into that folder:
  - **Windows**: `target/release/opendeck-streamdock293.exe` → `opendeck-streamdock293-win.exe`
  - **Linux**: `target/release/opendeck-streamdock293` → `opendeck-streamdock293-linux` (then `chmod +x`)
  - **macOS**: `target/release/opendeck-streamdock293` → `opendeck-streamdock293-mac` (then `chmod +x`)
- Move `io.github.metal-huang.streamdock293.sdPlugin/` into your OpenDeck plugins directory listed under [Installation](#installation).

## License

MIT
