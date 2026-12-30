# monopress

Minimalist monochrome native Windows 11 video compressor in Rust — built for hitting exact file-size limits in universal **H.264** with hardware-accelerated GPU encoding (`h264_nvenc`, `h264_qsv`, `h264_amf`) or accurate 2-pass CPU encoding (`libx264`), plus built-in 1-click SHA-256 auto-updates.

[![Download](https://img.shields.io/badge/Download-Latest_.exe-FAFAFA?style=flat-square&labelColor=09090B)](https://github.com/panicattack123123/monopress/releases/latest)
[![monohub](https://img.shields.io/badge/Install_via-monohub-18181B?style=flat-square&labelColor=09090B)](https://github.com/panicattack123123/monohub/releases/latest)
[![Platform](https://img.shields.io/badge/Platform-Windows_11-18181B?style=flat-square&labelColor=09090B)](https://panicattack123123.github.io/mono/)
[![License](https://img.shields.io/badge/License-MIT-18181B?style=flat-square&labelColor=09090B)](LICENSE)

<img src="assets/screenshot.png" alt="mono.press Neutral Studio UI" width="420" />

## Features

- **Unified Target Size (`MB · H.264`)**:
  - Minimal typographic Target Size card (defaults to **20 MB** for Discord's standard upload limit) with live before/after savings summary, direct numeric MB input, and mouse-wheel adjustment (`Shift` for fine step).
  - Universal **H.264 (`yuv420p` + `+faststart`)** video output with **AAC (`128k` / `96k`)** or optional **Opus (`64k`, via `libopus`)** audio, automatic GPU acceleration (toggleable in Settings), and automatic Target Size overshoot retry so clips strictly fit under the chosen limit.
- **Per-File Trim & Mute Before Encoding**:
  - **Inline Filmstrip Trimmer**: 6-frame keyframe filmstrip (~0.18s extraction on demand, 0% CPU idle), draggable dual range handles, mouse-wheel timecode inputs (`±1s` / `Shift ±0.1s` / `Ctrl ±5s`), optional instant **Stream Copy (`-c copy`)**, and exact `-ss` (before `-i`) + `-t` passed identically to both 2-pass steps.
  - **Per-File Mute (`-an`)**: Allocates 100% of the Target Size bitrate budget to video.
- **Smart Quality & Clipboard UX**:
  - **Direct File Clipboard (`CF_HDROP`)**: Copy button (and optional auto-copy on finish) puts the actual `.mp4` file in the Windows clipboard for instant `Ctrl+V` into Discord or Telegram.
  - **Auto Downscale & Privacy**: Optional automatic `720p30` / `480p30` downscale when Target Size forces very low bitrates, plus optional `-map_metadata -1` metadata stripping.
- **Smart Hardware Detection**: Background 1-frame hardware sanity probe verifies real H.264 GPU support (`NVENC / QSV / AMF`) and automatically falls back to 2-pass `libx264` CPU encoding when unavailable.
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

100% local with zero telemetry.

- **Standard mode:** Configuration is stored at `%APPDATA%\monopress\config.json`.
- **100% Portable mode (zero `%APPDATA%` writes):** Place an empty `portable` (or `portable.txt`) file or a `config.json` next to `monopress.exe`, or launch with `--portable`. Configuration is then read and saved exclusively in `config.json` next to `monopress.exe` (and `ffmpeg.exe` placed in the same folder is picked up automatically).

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
