# monopress

Minimalist monochrome native Windows 11 video compressor in Rust — built for hitting exact Discord / Telegram file-size limits with hardware-accelerated GPU encoding (`NVENC`, `QSV`, `AMF`) or accurate 2-pass CPU encoding (`libx264`, `libx265`, `libsvtav1`), plus built-in 1-click SHA-256 auto-updates.

[![Download](https://img.shields.io/badge/Download-Latest_.exe-FAFAFA?style=flat-square&labelColor=09090B)](https://github.com/panicattack123123/monopress/releases/latest)
[![monohub](https://img.shields.io/badge/Install_via-monohub-18181B?style=flat-square&labelColor=09090B)](https://github.com/panicattack123123/monohub/releases/latest)
[![Platform](https://img.shields.io/badge/Platform-Windows_11-18181B?style=flat-square&labelColor=09090B)](https://panicattack123123.github.io/mono/)
[![License](https://img.shields.io/badge/License-MIT-18181B?style=flat-square&labelColor=09090B)](LICENSE)

![monopress screenshot](assets/screenshot.png)

## Features

- **1-Click Platform Presets & Custom Modes**:
  - **Discord (`10 MB · H.264`)**: Guaranteed inline player playback + automatic Target Size overshoot retry so clips strictly fit under 10 MB.
  - **Telegram (`50 MB · H.265`)**: Crisp `hvc1` clips (combine with per-file `Mute` for auto-looping Telegram GIFs).
  - **Custom (`MB ⇄ CRF` + `Ratio %`)**: Inline custom size/CRF card plus power-user Speed/Ratio options in Settings.
- **Per-File Trim & Mute Before Encoding**:
  - **Inline Filmstrip Trimmer**: 6-frame keyframe filmstrip (~0.18s extraction on demand, 0% CPU idle), draggable dual range handles, mouse-wheel timecode inputs (`±1s` / `Shift ±0.1s` / `Ctrl ±5s`), optional instant **Stream Copy (`-c copy`)**, and exact `-ss` (before `-i`) + `-t` passed identically to both 2-pass steps.
  - **Per-File Mute (`-an`)**: Allocates 100% of the Target Size bitrate budget to video.
- **Smart Quality & Clipboard UX**:
  - **Direct File Clipboard (`CF_HDROP`)**: Copy button (and optional auto-copy on finish) puts the actual `.mp4` file in the Windows clipboard for instant `Ctrl+V` into Discord or Telegram.
  - **Auto Downscale & Privacy**: Optional automatic `720p30` / `480p30` downscale when Target Size forces very low bitrates, plus optional `-map_metadata -1` metadata stripping.
- **Smart Hardware Detection**: Background 1-frame hardware sanity probe verifies real GPU support (`NVENC / QSV / AMF`) per codec so unsupported codecs (e.g. AV1 NVENC on RTX 30-series) automatically fall back to CPU.
- **Native Windows UX**: Frameless Windows 11 DWM rounded dark chrome (`mono-core`), zero-CPU idle, bilingual RU/EN UI, Explorer right-click menu (`HKCU`, no UAC) with single-instance IPC queuing, system tray (auto-hides when managed by `monohub`), Windows autostart (`--minimized`), and silent GitHub Releases update checker.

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
