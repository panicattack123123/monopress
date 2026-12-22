use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::win::CREATE_NO_WINDOW;

#[derive(Debug, Clone, Default)]
pub struct ToolPaths {
    pub ffmpeg: Option<PathBuf>,
    pub ffprobe: Option<PathBuf>,
}

impl ToolPaths {
    pub fn discover(custom_dir: Option<&str>) -> Self {
        let mut search_dirs: Vec<PathBuf> = Vec::new();

        if let Some(dir) = custom_dir {
            let trimmed = dir.trim();
            if !trimmed.is_empty() {
                search_dirs.push(PathBuf::from(trimmed));
            }
        }

        // 1. Directory next to monopress.exe
        if let Ok(exe) = std::env::current_exe() {
            if let Some(parent) = exe.parent() {
                search_dirs.push(parent.to_path_buf());
            }
        }

        // 2. %LOCALAPPDATA%\mono\bin\
        if let Ok(local_app) = std::env::var("LOCALAPPDATA") {
            search_dirs.push(PathBuf::from(local_app).join("mono").join("bin"));
        }

        // 3. %APPDATA%\monocap\ (shared mono suite ffmpeg if installed)
        if let Ok(appdata) = std::env::var("APPDATA") {
            search_dirs.push(PathBuf::from(appdata).join("monocap"));
        }

        // 4. System PATH
        if let Ok(path_var) = std::env::var("PATH") {
            for p in std::env::split_paths(&path_var) {
                search_dirs.push(p);
            }
        }

        let ffmpeg = find_binary(&search_dirs, "ffmpeg.exe");
        let ffprobe = find_binary(&search_dirs, "ffprobe.exe");
        Self { ffmpeg, ffprobe }
    }

    pub fn mono_bin_dir() -> PathBuf {
        if let Ok(local_app) = std::env::var("LOCALAPPDATA") {
            PathBuf::from(local_app).join("mono").join("bin")
        } else {
            PathBuf::from(".")
        }
    }
}

fn find_binary(dirs: &[PathBuf], exe_name: &str) -> Option<PathBuf> {
    for dir in dirs {
        let candidate = dir.join(exe_name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

#[derive(Debug, Clone, Default)]
pub struct MediaInfo {
    pub duration_sec: f64,
    pub size_bytes: u64,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub video_codec: String,
    pub video_bitrate: u64,
    pub has_audio: bool,
    pub audio_bitrate: u64,
}

impl MediaInfo {
    pub fn resolution_badge(&self) -> String {
        let res = if self.height >= 2100 {
            "4K".to_string()
        } else if self.height >= 1400 {
            "1440p".to_string()
        } else if self.height > 0 {
            format!("{}p", self.height)
        } else {
            "?".to_string()
        };

        if self.fps >= 1.0 {
            format!("{}·{}", res, self.fps.round() as u32)
        } else {
            res
        }
    }
}

pub fn probe_media(tools: &ToolPaths, path: &Path) -> Result<MediaInfo, String> {
    let size_bytes = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);

    if let Some(ref ffprobe) = tools.ffprobe {
        if let Ok(mut info) = probe_with_ffprobe(ffprobe, path) {
            if info.size_bytes == 0 {
                info.size_bytes = size_bytes;
            }
            return Ok(info);
        }
    }

    if let Some(ref ffmpeg) = tools.ffmpeg {
        let mut info = probe_with_ffmpeg_fallback(ffmpeg, path)?;
        info.size_bytes = size_bytes;
        return Ok(info);
    }

    Err("FFmpeg / FFprobe not found".to_string())
}

fn probe_with_ffprobe(ffprobe: &Path, path: &Path) -> Result<MediaInfo, String> {
    let output = Command::new(ffprobe)
        .args([
            "-v",
            "quiet",
            "-print_format",
            "json",
            "-show_format",
            "-show_streams",
        ])
        .arg(path)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("Failed to run ffprobe: {}", e))?;

    if !output.status.success() {
        return Err(format!("ffprobe exited with {}", output.status));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    parse_ffprobe_json(&stdout)
}

pub fn parse_ffprobe_json(json_str: &str) -> Result<MediaInfo, String> {
    let root: serde_json::Value =
        serde_json::from_str(json_str).map_err(|e| format!("Invalid ffprobe JSON: {}", e))?;

    let mut info = MediaInfo::default();

    if let Some(fmt) = root.get("format") {
        if let Some(dur) = fmt.get("duration").and_then(parse_f64) {
            info.duration_sec = dur;
        }
        if let Some(sz) = fmt.get("size").and_then(parse_u64) {
            info.size_bytes = sz;
        }
        if let Some(br) = fmt.get("bit_rate").and_then(parse_u64) {
            info.video_bitrate = br;
        }
    }

    if let Some(streams) = root.get("streams").and_then(|s| s.as_array()) {
        for s in streams {
            let codec_type = s.get("codec_type").and_then(|v| v.as_str()).unwrap_or("");
            if codec_type == "video" && info.width == 0 {
                // Skip attached picture thumbnails (e.g., cover art in mp4/mkv)
                let attached = s
                    .get("disposition")
                    .and_then(|d| d.get("attached_pic"))
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0);
                if attached == 1 {
                    continue;
                }

                info.width = s.get("width").and_then(parse_u64).unwrap_or(0) as u32;
                info.height = s.get("height").and_then(parse_u64).unwrap_or(0) as u32;
                let raw_codec = s.get("codec_name").and_then(|v| v.as_str()).unwrap_or("");
                info.video_codec = normalize_codec_name(raw_codec);

                let avg_fps = s
                    .get("avg_frame_rate")
                    .and_then(|v| v.as_str())
                    .and_then(parse_fraction)
                    .unwrap_or(0.0);
                let r_fps = s
                    .get("r_frame_rate")
                    .and_then(|v| v.as_str())
                    .and_then(parse_fraction)
                    .unwrap_or(0.0);
                info.fps = if avg_fps > 0.1 && avg_fps < 1000.0 {
                    avg_fps
                } else if r_fps > 0.1 && r_fps < 1000.0 {
                    r_fps
                } else {
                    0.0
                };

                if let Some(vbr) = s.get("bit_rate").and_then(parse_u64) {
                    if vbr > 0 {
                        info.video_bitrate = vbr;
                    }
                }
                if info.duration_sec <= 0.0 {
                    if let Some(dur) = s.get("duration").and_then(parse_f64) {
                        info.duration_sec = dur;
                    }
                }
            } else if codec_type == "audio" && !info.has_audio {
                info.has_audio = true;
                if let Some(abr) = s.get("bit_rate").and_then(parse_u64) {
                    info.audio_bitrate = abr;
                }
            }
        }
    }

    if info.width == 0 || info.height == 0 {
        return Err("No video stream detected".to_string());
    }

    Ok(info)
}

fn probe_with_ffmpeg_fallback(ffmpeg: &Path, path: &Path) -> Result<MediaInfo, String> {
    let output = Command::new(ffmpeg)
        .args(["-hide_banner", "-i"])
        .arg(path)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("Failed to run ffmpeg probe: {}", e))?;

    let stderr = String::from_utf8_lossy(&output.stderr);
    parse_ffmpeg_probe_stderr(&stderr)
}

pub fn parse_ffmpeg_probe_stderr(stderr: &str) -> Result<MediaInfo, String> {
    let mut info = MediaInfo::default();

    for line in stderr.lines() {
        let trimmed = line.trim();

        // Duration: 00:01:24.53, start: 0.000000, bitrate: 8421 kb/s
        if let Some(rest) = trimmed.strip_prefix("Duration:") {
            if let Some(dur_part) = rest.split(',').next() {
                if let Some(secs) = parse_hms_duration(dur_part.trim()) {
                    info.duration_sec = secs;
                }
            }
            if let Some(br_idx) = rest.find("bitrate:") {
                let br_str = &rest[br_idx + 8..];
                if let Some(kbps) = br_str
                    .split_whitespace()
                    .next()
                    .and_then(|s| s.parse::<u64>().ok())
                {
                    info.video_bitrate = kbps * 1000;
                }
            }
        }

        // Stream #0:0[0x1](und): Video: h264 (High) (avc1 / ...), yuv420p(...), 1920x1080 [SAR ...], 8123 kb/s, 60 fps, ...
        if trimmed.starts_with("Stream #")
            && trimmed.contains("Video:")
            && info.width == 0
            && !trimmed.contains("(attached pic)")
        {
            if let Some(v_idx) = trimmed.find("Video:") {
                let after = trimmed[v_idx + 6..].trim();
                let parts: Vec<&str> = after.split(',').map(|p| p.trim()).collect();
                if let Some(first) = parts.first() {
                    let codec_tok = first.split_whitespace().next().unwrap_or("");
                    info.video_codec = normalize_codec_name(codec_tok);
                }
                for part in &parts[1..] {
                    if info.width == 0 {
                        if let Some((w, h)) = parse_WxH(part) {
                            info.width = w;
                            info.height = h;
                        }
                    }
                    if let Some(fps_str) = part.strip_suffix("fps") {
                        if let Ok(f) = fps_str.trim().parse::<f64>() {
                            if f > 0.1 && f < 1000.0 {
                                info.fps = f;
                            }
                        }
                    } else if info.fps == 0.0 {
                        if let Some(tbr_str) = part.strip_suffix("tbr") {
                            if let Ok(f) = tbr_str.trim().parse::<f64>() {
                                if f > 0.1 && f < 1000.0 {
                                    info.fps = f;
                                }
                            }
                        }
                    }
                    if let Some(kb_str) = part.strip_suffix("kb/s") {
                        if let Ok(kbps) = kb_str.trim().parse::<u64>() {
                            info.video_bitrate = kbps * 1000;
                        }
                    }
                }
            }
        }

        // Stream #0:1[0x2](und): Audio: aac (LC) (...), 48000 Hz, stereo, fltp, 128 kb/s
        if trimmed.starts_with("Stream #") && trimmed.contains("Audio:") && !info.has_audio {
            info.has_audio = true;
            if let Some(a_idx) = trimmed.find("Audio:") {
                let after = trimmed[a_idx + 6..].trim();
                for part in after.split(',').map(|p| p.trim()) {
                    if let Some(kb_str) = part.strip_suffix("kb/s") {
                        if let Ok(kbps) = kb_str.trim().parse::<u64>() {
                            info.audio_bitrate = kbps * 1000;
                        }
                    }
                }
            }
        }
    }

    if info.width == 0 || info.height == 0 {
        return Err("No video stream detected".to_string());
    }

    Ok(info)
}

fn parse_f64(v: &serde_json::Value) -> Option<f64> {
    v.as_f64()
        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
}

fn parse_u64(v: &serde_json::Value) -> Option<u64> {
    v.as_u64()
        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
}

fn parse_fraction(s: &str) -> Option<f64> {
    let mut parts = s.trim().split('/');
    let num: f64 = parts.next()?.parse().ok()?;
    let den: f64 = parts.next().unwrap_or("1").parse().ok()?;
    if den.abs() < f64::EPSILON {
        None
    } else {
        Some(num / den)
    }
}

fn parse_hms_duration(s: &str) -> Option<f64> {
    let mut parts = s.split(':');
    let h: f64 = parts.next()?.trim().parse().ok()?;
    let m: f64 = parts.next()?.trim().parse().ok()?;
    let sec: f64 = parts.next()?.trim().parse().ok()?;
    Some(h * 3600.0 + m * 60.0 + sec)
}

#[allow(non_snake_case)]
fn parse_WxH(s: &str) -> Option<(u32, u32)> {
    // e.g. "1920x1080 [SAR 1:1 DAR 16:9]" or "1920x1080"
    let first_tok = s.split_whitespace().next()?;
    let (w_str, h_str) = first_tok.split_once('x')?;
    let w: u32 = w_str.parse().ok()?;
    let h: u32 = h_str.parse().ok()?;
    if w >= 16 && h >= 16 {
        Some((w, h))
    } else {
        None
    }
}

fn normalize_codec_name(raw: &str) -> String {
    match raw.to_ascii_lowercase().as_str() {
        "h264" | "avc1" | "avc" => "H.264".to_string(),
        "hevc" | "h265" | "hvc1" | "hev1" => "HEVC".to_string(),
        "av1" | "av01" => "AV1".to_string(),
        "vp9" => "VP9".to_string(),
        "vp8" => "VP8".to_string(),
        "mpeg4" => "MPEG4".to_string(),
        "prores" => "ProRes".to_string(),
        "" => "VIDEO".to_string(),
        other => other.to_ascii_uppercase(),
    }
}

pub fn format_duration(secs: f64) -> String {
    if !secs.is_finite() || secs <= 0.0 {
        return "00:00".to_string();
    }
    let total = secs.round() as u64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 {
        format!("{:02}:{:02}:{:02}", h, m, s)
    } else {
        format!("{:02}:{:02}", m, s)
    }
}

/// Formats a trim timecode (`MM:SS`, `MM:SS.d`, or `HH:MM:SS` when `show_hours` or `>= 1h`).
pub fn format_timecode(secs: f64, show_hours: bool) -> String {
    if !secs.is_finite() || secs <= 0.0 {
        return if show_hours {
            "00:00:00".to_string()
        } else {
            "00:00".to_string()
        };
    }
    let tenths_total = (secs * 10.0).round() as u64;
    let frac = tenths_total % 10;
    let whole = tenths_total / 10;
    let h = whole / 3600;
    let m = (whole % 3600) / 60;
    let s = whole % 60;
    if show_hours || h > 0 {
        if frac > 0 {
            format!("{:02}:{:02}:{:02}.{}", h, m, s, frac)
        } else {
            format!("{:02}:{:02}:{:02}", h, m, s)
        }
    } else if frac > 0 {
        format!("{:02}:{:02}.{}", m, s, frac)
    } else {
        format!("{:02}:{:02}", m, s)
    }
}

/// Parses manual trim input: `SS`, `SS.d`, `MM:SS`, `MM:SS.d`, `HH:MM:SS`, or `HH:MM:SS.d`.
/// Rejects negative values, non-finite numbers, garbage, and out-of-range minutes/seconds.
pub fn parse_timecode(raw: &str) -> Option<f64> {
    let clean = raw.trim().replace(',', ".");
    if clean.is_empty() || clean.starts_with('-') || clean.starts_with('+') {
        return None;
    }
    let parts: Vec<&str> = clean.split(':').collect();
    let secs = match parts.as_slice() {
        [s] => {
            let v: f64 = s.parse().ok()?;
            if !v.is_finite() || v < 0.0 {
                return None;
            }
            v
        }
        [m, s] => {
            let mv: u64 = m.parse().ok()?;
            let sv: f64 = s.parse().ok()?;
            if !sv.is_finite() || sv < 0.0 || sv >= 60.0 {
                return None;
            }
            mv as f64 * 60.0 + sv
        }
        [h, m, s] => {
            let hv: u64 = h.parse().ok()?;
            let mv: u64 = m.parse().ok()?;
            let sv: f64 = s.parse().ok()?;
            if mv >= 60 || !sv.is_finite() || sv < 0.0 || sv >= 60.0 {
                return None;
            }
            hv as f64 * 3600.0 + mv as f64 * 60.0 + sv
        }
        _ => return None,
    };
    if secs.is_finite() && secs >= 0.0 {
        Some(secs)
    } else {
        None
    }
}

pub const FILMSTRIP_FRAMES: usize = 6;
pub const FILMSTRIP_TILE_W: usize = 64;
pub const FILMSTRIP_TILE_H: usize = 36;

#[derive(Debug, Clone)]
pub struct FilmstripData {
    pub width: usize,
    pub height: usize,
    pub rgba: Vec<u8>,
}

/// Extracts 6 evenly-spaced thumbnail tiles in one fast multi-seek FFmpeg call (~0.18s)
/// as raw RGBA bytes ready for `egui::ColorImage::from_rgba_unmultiplied` (zero image crate bloat).
pub fn generate_filmstrip(
    ffmpeg: &Path,
    path: &Path,
    duration_sec: f64,
) -> Result<FilmstripData, String> {
    if duration_sec <= 0.1 {
        return Err("Duration too short for filmstrip".to_string());
    }
    let width = FILMSTRIP_FRAMES * FILMSTRIP_TILE_W;
    let height = FILMSTRIP_TILE_H;
    let expected_bytes = width * height * 4;
    let path_str = path.to_string_lossy().into_owned();

    let mut args: Vec<String> = vec!["-hide_banner".into(), "-v".into(), "error".into()];
    let mut filter_parts: Vec<String> = Vec::with_capacity(FILMSTRIP_FRAMES + 1);
    let mut stack_inputs = String::new();

    for i in 0..FILMSTRIP_FRAMES {
        let t = ((i as f64 + 0.5) / FILMSTRIP_FRAMES as f64 * duration_sec)
            .min((duration_sec - 0.1).max(0.0));
        args.extend([
            "-ss".into(),
            format!("{:.3}", t),
            "-i".into(),
            path_str.clone(),
        ]);
        filter_parts.push(format!(
            "[{}:V:0]scale={}:{}:force_original_aspect_ratio=increase,crop={}:{}[v{}]",
            i, FILMSTRIP_TILE_W, FILMSTRIP_TILE_H, FILMSTRIP_TILE_W, FILMSTRIP_TILE_H, i
        ));
        stack_inputs.push_str(&format!("[v{}]", i));
    }
    filter_parts.push(format!("{}hstack=inputs={}", stack_inputs, FILMSTRIP_FRAMES));

    args.extend([
        "-filter_complex".into(),
        filter_parts.join(";"),
        "-frames:v".into(),
        "1".into(),
        "-f".into(),
        "rawvideo".into(),
        "-pix_fmt".into(),
        "rgba".into(),
        "pipe:1".into(),
    ]);

    let out = Command::new(ffmpeg)
        .args(&args)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("Failed to spawn filmstrip ffmpeg: {}", e))?;

    if !out.status.success() {
        return Err(format!(
            "Filmstrip ffmpeg failed: {}",
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    if out.stdout.len() < expected_bytes {
        return Err(format!(
            "Filmstrip short output ({} < {})",
            out.stdout.len(),
            expected_bytes
        ));
    }
    let mut rgba = out.stdout;
    rgba.truncate(expected_bytes);
    Ok(FilmstripData {
        width,
        height,
        rgba,
    })
}

pub fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.0} KB", b / KB)
    } else {
        format!("{} B", bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ffprobe_json() {
        let sample = r#"{
            "streams": [
                {
                    "codec_type": "video",
                    "codec_name": "h264",
                    "width": 1920,
                    "height": 1080,
                    "avg_frame_rate": "60/1",
                    "bit_rate": "8500000"
                },
                {
                    "codec_type": "audio",
                    "codec_name": "aac",
                    "bit_rate": "128000"
                }
            ],
            "format": {
                "duration": "84.5",
                "size": "91234567"
            }
        }"#;
        let info = parse_ffprobe_json(sample).unwrap();
        assert_eq!(info.width, 1920);
        assert_eq!(info.height, 1080);
        assert_eq!(info.video_codec, "H.264");
        assert!((info.fps - 60.0).abs() < 0.01);
        assert!((info.duration_sec - 84.5).abs() < 0.01);
        assert_eq!(info.size_bytes, 91_234_567);
        assert!(info.has_audio);
        assert_eq!(info.audio_bitrate, 128_000);
        assert_eq!(info.resolution_badge(), "1080p·60");
    }

    #[test]
    fn parses_ffmpeg_stderr_fallback() {
        let stderr = r#"
Input #0, mov,mp4,m4a,3gp,3g2,mj2, from 'clip.mp4':
  Duration: 00:01:24.50, start: 0.000000, bitrate: 8421 kb/s
  Stream #0:0[0x1](und): Video: hevc (Main) (hvc1 / 0x31637668), yuv420p(tv), 2560x1440 [SAR 1:1 DAR 16:9], 8100 kb/s, 59.94 fps, 59.94 tbr
  Stream #0:1[0x2](und): Audio: aac (LC) (mp4a / 0x6134706D), 48000 Hz, stereo, fltp, 160 kb/s
"#;
        let info = parse_ffmpeg_probe_stderr(stderr).unwrap();
        assert_eq!(info.width, 2560);
        assert_eq!(info.height, 1440);
        assert_eq!(info.video_codec, "HEVC");
        assert!((info.fps - 59.94).abs() < 0.01);
        assert!((info.duration_sec - 84.5).abs() < 0.01);
        assert!(info.has_audio);
        assert_eq!(info.audio_bitrate, 160_000);
        assert_eq!(info.resolution_badge(), "1440p·60");
    }

    #[test]
    fn rejects_audio_only_containers_and_ignores_metadata_video_text() {
        let audio_only_json = r#"{
            "streams": [{ "codec_type": "audio", "codec_name": "aac", "bit_rate": "128000" }],
            "format": { "duration": "120.0", "size": "2000000" }
        }"#;
        assert!(parse_ffprobe_json(audio_only_json).is_err());

        let stderr_with_meta = r#"
Input #0, matroska,webm, from 'song.webm':
  Metadata:
    title           : My Video: 1920x1080 Official Audio
  Duration: 00:03:00.00, start: 0.000000, bitrate: 128 kb/s
  Stream #0:0: Audio: opus, 48000 Hz, stereo, fltp
"#;
        assert!(parse_ffmpeg_probe_stderr(stderr_with_meta).is_err());
    }

    #[test]
    fn parses_and_validates_timecodes() {
        assert!((parse_timecode("01:23").unwrap() - 83.0).abs() < 1e-6);
        assert!((parse_timecode("1:23.5").unwrap() - 83.5).abs() < 1e-6);
        assert!((parse_timecode("1:23,5").unwrap() - 83.5).abs() < 1e-6);
        assert!((parse_timecode("01:02:03").unwrap() - 3723.0).abs() < 1e-6);
        assert!((parse_timecode("45.2").unwrap() - 45.2).abs() < 1e-6);
        assert!(parse_timecode("-00:10").is_none());
        assert!(parse_timecode("00:75").is_none());
        assert!(parse_timecode("01:60:00").is_none());
        assert!(parse_timecode("abc").is_none());
        assert!(parse_timecode("").is_none());
        assert_eq!(format_timecode(83.0, false), "01:23");
        assert_eq!(format_timecode(83.5, false), "01:23.5");
        assert_eq!(format_timecode(3723.0, true), "01:02:03");
    }
}
