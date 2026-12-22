# monopress

Minimalist monochrome native Windows 11 video compressor in Rust — built for hitting exact Discord / Telegram file-size limits with hardware-accelerated GPU encoding (`NVENC`, `QSV`, `AMF`) or accurate 2-pass CPU encoding (`libx264`, `libx265`, `libsvtav1`).

## Features

- **Three Compression Modes**:
  - **Target Size (`MB`)**: Presets (`10 / 25 / 50 / 100 MB`) plus custom manual input — automatically computes safe video/audio bitrates with NVENC `multipass fullres` + tight VBV buffer or true 2-pass CPU encoding.
  - **Quality (`CRF 18–34`)**: Constant quality with `Fast / Balanced / Small` presets.
  - **Ratio (`25% / 50% / 75%`)**: Compress relative to original file size.
- **Smart Hardware Detection**: Background 1-frame hardware sanity probe verifies real GPU support (`NVENC / QSV / AMF`) per codec so unsupported codecs (e.g. AV1 NVENC on RTX 30-series) automatically fall back to CPU.
- **Discord / Telegram Ready**: Always outputs universal MP4 (`-movflags +faststart`, `-pix_fmt yuv420p`, `-tag:v hvc1` for H.265, even dimensions, cover-art skip via `-map 0:V:0`). Originals are never overwritten or deleted.
- **Batch Queue & Explorer Integration**: Drag & drop files or folders, optional Explorer right-click menu (`HKCU`, no UAC) with single-instance IPC queuing, live `-progress pipe:1` ETA/speed readout, and inline FFmpeg log viewer.
- **Native Windows UX**: Frameless Windows 11 DWM rounded dark chrome (`mono-core`), zero-CPU idle, bilingual RU/EN UI, system tray (auto-hides when managed by `monohub`), Windows autostart (`--minimized`), and silent GitHub Releases update checker.

## Download

Grab the portable single-file executable for Windows 10/11 from [Releases](https://github.com/panicattack123123/monopress/releases/latest) or install it in 1 click via **[monohub](https://github.com/panicattack123123/monohub)**.

> **FFmpeg:** `monopress` automatically locates `ffmpeg.exe` (and optional `ffprobe.exe`) next to `monopress.exe`, in `%LOCALAPPDATA%\mono\bin`, `%APPDATA%\monocap`, `PATH`, or a custom folder set in Settings. If `ffprobe.exe` is absent, metadata is parsed via `ffmpeg -i`.

## Build from Source

Requires Rust (`x86_64-pc-windows-gnu` recommended so `windres` embeds `monopress.ico` and `VERSIONINFO` via `build.rs`).

```powershell
cargo build --release
```

The compiled binary will be at `target/release/monopress.exe`.

## Data Storage & Privacy

100% local with zero telemetry. Configuration is stored at `%APPDATA%\monopress\config.json`.

## mono suite

Part of a minimalist monochrome Windows utility suite:

- **[monohub](https://github.com/panicattack123123/monohub)** — Unified launcher, updater & tray consolidator
- **[monobar](https://github.com/panicattack123123/monobar)** — Quick-bar for clipboard history, inline calculator, notes, and timers
- **[monomix](https://github.com/panicattack123123/monomix)** — Per-app audio mixer, `Alt+Wheel` volume control, native OSD, and voice ducking
- **[monotrack](https://github.com/panicattack123123/monotrack)** — Screen-time & activity tracker with smart media AFK bypass
- **[monoled](https://github.com/panicattack123123/monoled)** — Bluetooth LE LED strip controller with Ambilight & WASAPI Music Sync
- **[monovpn](https://github.com/panicattack123123/monovpn)** — Minimalist sing-box VPN client (VLESS/Reality, TUN & System Proxy)
- **[monocap](https://github.com/panicattack123123/monocap)** — Instant replay buffer & annotated screenshots
- **[monopress](https://github.com/panicattack123123/monopress)** — Native GPU/CPU video compressor for Discord & Telegram limits

## License

[MIT](LICENSE)
