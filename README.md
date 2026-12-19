# opendeck-streamdock293

Native 5×3 [OpenDeck](https://github.com/nekename/OpenDeck) hardware plugin for **Mirabox StreamDock 293 / 293V2** (`0x5500:0x1001`), written in Rust.

## Supported Hardware

| Model | USB VID:PID | Grid | Key Image | Wire Protocol | Tested On |
|---|---|---|---|---|---|
| Mirabox StreamDock 293 / 293V2 | `0x5500:0x1001` | 5×3 (15 LCD keys) | 100×100 JPEG (180° rotated, ≤10 KB) | HID `0xFFA0/0x0001`, 512-byte CRT v3 + per-image `STP`, press & release | Windows 11 (fw `V2.293V2.00.001`) |

## Why a Separate Plugin?

`opendeck-akp153` targets 3×6 (18-key, 90°-rotated) boards. The original 5×3 Mirabox 293 / 293V2 (`0x5500:0x1001`) uses a 5×3 row-major grid, 100×100 JPEG tiles rotated 180°, 512-byte HID reports with v3 `ACK` press/release events, no USB serial number, and requires per-image `STP` commits with pacing.

## Installation

1. Download the release archive (`io.github.metal-huang.streamdock293.sdPlugin.zip`) or build from source.
2. Place the `io.github.metal-huang.streamdock293.sdPlugin` folder into your OpenDeck plugins directory:
   - **Windows**: `%APPDATA%\opendeck\plugins\`
   - **Linux**: `~/.config/opendeck/plugins/` (also install `40-opendeck-streamdock293.rules` to `/etc/udev/rules.d/` and reload udev)
   - **macOS**: `~/Library/Application Support/opendeck/plugins/`
3. Close the vendor `StreamDock.exe` app so it releases the USB HID handle, then start OpenDeck.

## Building from Source

```bash
cargo build --release
```

Set `STREAMDOCK293_ROTATE=0` (or `90` / `270`) if a specific hardware revision uses a different panel orientation (defaults to `180`).

## License

MIT
