use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use crate::i18n::Lang;

pub const DEFAULT_TARGET_MB: f64 = 20.0;
pub const MIN_TARGET_MB: f64 = 0.5;
pub const MAX_TARGET_MB: f64 = 100_000.0;

static FORCE_PORTABLE: OnceLock<bool> = OnceLock::new();

/// Initializes explicit `--portable` CLI override before `AppConfig::load()`.
pub fn init_portable(force: bool) {
    let _ = FORCE_PORTABLE.set(force);
}

fn resolve_data_dir(
    exe_dir: Option<&Path>,
    force_portable: bool,
    appdata: Option<&str>,
) -> (PathBuf, bool) {
    if let Some(dir) = exe_dir {
        let has_marker = dir.join("portable").exists()
            || dir.join("portable.txt").exists()
            || dir.join("config.json").is_file();
        if force_portable || has_marker {
            return (dir.to_path_buf(), true);
        }
    } else if force_portable {
        return (PathBuf::from("."), true);
    }

    if let Some(appdata) = appdata.filter(|s| !s.trim().is_empty()) {
        (PathBuf::from(appdata).join("monopress"), false)
    } else {
        (PathBuf::from(".").join("monopress_data"), true)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum SpeedPreset {
    Fast,
    #[default]
    Balanced,
    Small,
}

impl SpeedPreset {
    pub fn label(self, lang: Lang) -> &'static str {
        match self {
            SpeedPreset::Fast => lang.pick("Быстро", "Fast"),
            SpeedPreset::Balanced => lang.pick("Баланс", "Balanced"),
            SpeedPreset::Small => lang.pick("Качество", "Quality"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum ScaleOption {
    #[default]
    Keep,
    P1080,
    P720,
    P480,
}

impl ScaleOption {
    pub fn label(self) -> &'static str {
        match self {
            ScaleOption::Keep => "Keep",
            ScaleOption::P1080 => "1080p",
            ScaleOption::P720 => "720p",
            ScaleOption::P480 => "480p",
        }
    }

    pub fn max_height(self) -> Option<u32> {
        match self {
            ScaleOption::Keep => None,
            ScaleOption::P1080 => Some(1080),
            ScaleOption::P720 => Some(720),
            ScaleOption::P480 => Some(480),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum FpsOption {
    #[default]
    Keep,
    Fps60,
    Fps30,
}

impl FpsOption {
    pub fn label(self) -> &'static str {
        match self {
            FpsOption::Keep => "Keep",
            FpsOption::Fps60 => "60",
            FpsOption::Fps30 => "30",
        }
    }

    pub fn max_fps(self) -> Option<f64> {
        match self {
            FpsOption::Keep => None,
            FpsOption::Fps60 => Some(60.0),
            FpsOption::Fps30 => Some(30.0),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum AudioOption {
    #[default]
    Aac128k,
    Aac96k,
    Opus64k,
    Copy,
    Mute,
}

impl AudioOption {
    pub fn label(self) -> &'static str {
        match self {
            AudioOption::Aac128k => "128k",
            AudioOption::Aac96k => "96k",
            AudioOption::Opus64k => "Opus 64k",
            AudioOption::Copy => "Copy",
            AudioOption::Mute => "Mute",
        }
    }

    pub fn estimated_bps(self, source_audio_bps: u64) -> u64 {
        match self {
            AudioOption::Aac128k => 128_000,
            AudioOption::Aac96k => 96_000,
            AudioOption::Opus64k => 64_000,
            AudioOption::Copy => {
                if source_audio_bps > 0 {
                    source_audio_bps
                } else {
                    128_000
                }
            }
            AudioOption::Mute => 0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum OutputSuffix {
    #[default]
    Mono,
    Compressed,
}

impl OutputSuffix {
    pub fn as_str(self) -> &'static str {
        match self {
            OutputSuffix::Mono => "_mono",
            OutputSuffix::Compressed => "_compressed",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub lang: Lang,
    pub target_mb: f64,
    pub speed: SpeedPreset,
    pub use_gpu: bool,
    pub two_pass: bool,
    pub scale: ScaleOption,
    pub fps: FpsOption,
    pub audio: AudioOption,
    pub suffix: OutputSuffix,
    pub custom_output_dir: Option<String>,
    pub overwrite_existing: bool,
    pub auto_downscale: bool,
    pub strip_metadata: bool,
    pub auto_copy_output: bool,
    pub check_updates: bool,
    pub skipped_update_tag: String,
    pub custom_ffmpeg_dir: Option<String>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            lang: Lang::Ru,
            target_mb: DEFAULT_TARGET_MB,
            speed: SpeedPreset::Balanced,
            use_gpu: true,
            two_pass: true,
            scale: ScaleOption::Keep,
            fps: FpsOption::Keep,
            audio: AudioOption::Aac128k,
            suffix: OutputSuffix::Mono,
            custom_output_dir: None,
            overwrite_existing: false,
            auto_downscale: true,
            strip_metadata: false,
            auto_copy_output: false,
            check_updates: true,
            skipped_update_tag: String::new(),
            custom_ffmpeg_dir: None,
        }
    }
}

impl AppConfig {
    fn resolved_storage() -> (PathBuf, bool) {
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.to_path_buf()));
        let force_portable = *FORCE_PORTABLE.get().unwrap_or(&false);
        let appdata = std::env::var("APPDATA").ok();
        resolve_data_dir(exe_dir.as_deref(), force_portable, appdata.as_deref())
    }

    pub fn is_portable() -> bool {
        Self::resolved_storage().1
    }

    pub fn data_dir() -> PathBuf {
        Self::resolved_storage().0
    }

    pub fn config_path() -> PathBuf {
        Self::data_dir().join("config.json")
    }

    pub fn load() -> Self {
        let path = Self::config_path();
        if let Ok(raw) = std::fs::read_to_string(&path) {
            if let Ok(mut cfg) = serde_json::from_str::<AppConfig>(raw.trim_start_matches('\u{feff}'))
            {
                cfg.sanitize();
                return cfg;
            }
        }
        Self::default()
    }

    pub fn save(&self) {
        if let Ok(json) = serde_json::to_string_pretty(self) {
            let _ = mono_core::win::atomic_write(&Self::config_path(), json.as_bytes());
        }
    }

    pub fn sanitize(&mut self) {
        if !self.target_mb.is_finite() || self.target_mb < MIN_TARGET_MB {
            self.target_mb = DEFAULT_TARGET_MB;
        }
        self.target_mb = self.target_mb.clamp(MIN_TARGET_MB, MAX_TARGET_MB);
        if let Some(ref d) = self.custom_output_dir {
            if d.trim().is_empty() {
                self.custom_output_dir = None;
            }
        }
        if let Some(ref d) = self.custom_ffmpeg_dir {
            if d.trim().is_empty() {
                self.custom_ffmpeg_dir = None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_sanitize_clamps_invalid_values() {
        let mut cfg = AppConfig {
            target_mb: f64::NAN,
            custom_output_dir: Some("   ".into()),
            custom_ffmpeg_dir: Some("".into()),
            ..Default::default()
        };
        cfg.sanitize();
        assert!((cfg.target_mb - DEFAULT_TARGET_MB).abs() < 1e-6);
        assert!((AppConfig::default().target_mb - 20.0).abs() < 1e-6);
        assert!(cfg.custom_output_dir.is_none());
        assert!(cfg.custom_ffmpeg_dir.is_none());
    }

    #[test]
    fn opus_audio_option_roundtrips_and_estimates_64k() {
        let cfg = AppConfig {
            audio: AudioOption::Opus64k,
            ..Default::default()
        };
        let json = serde_json::to_string(&cfg).unwrap();
        let parsed: AppConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.audio, AudioOption::Opus64k);
        assert_eq!(parsed.audio.label(), "Opus 64k");
        assert_eq!(parsed.audio.estimated_bps(192_000), 64_000);
    }

    #[test]
    fn portable_storage_resolves_markers_flag_and_appdata_fallback() {
        let base = std::env::temp_dir().join(format!(
            "monopress_portable_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        // No markers, no flag -> %APPDATA%\monopress
        let (dir, portable) = resolve_data_dir(Some(&base), false, Some("C:\\Users\\test\\AppData\\Roaming"));
        assert!(!portable);
        assert_eq!(dir, PathBuf::from("C:\\Users\\test\\AppData\\Roaming").join("monopress"));

        // Explicit --portable flag -> exe dir without any marker file
        let (dir, portable) = resolve_data_dir(Some(&base), true, Some("C:\\Users\\test\\AppData\\Roaming"));
        assert!(portable);
        assert_eq!(dir, base);

        // `portable` marker file next to exe
        std::fs::write(base.join("portable"), "").unwrap();
        let (dir, portable) = resolve_data_dir(Some(&base), false, Some("C:\\Users\\test\\AppData\\Roaming"));
        assert!(portable);
        assert_eq!(dir, base);
        let _ = std::fs::remove_file(base.join("portable"));

        // `portable.txt` marker file next to exe
        std::fs::write(base.join("portable.txt"), "").unwrap();
        let (dir, portable) = resolve_data_dir(Some(&base), false, Some("C:\\Users\\test\\AppData\\Roaming"));
        assert!(portable);
        assert_eq!(dir, base);
        let _ = std::fs::remove_file(base.join("portable.txt"));

        // Existing `config.json` next to exe
        std::fs::write(base.join("config.json"), "{}").unwrap();
        let (dir, portable) = resolve_data_dir(Some(&base), false, Some("C:\\Users\\test\\AppData\\Roaming"));
        assert!(portable);
        assert_eq!(dir, base);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn legacy_config_json_ignores_removed_codec_and_mode_fields() {
        let legacy = r#"{
            "lang": "Ru",
            "mode": "Quality",
            "target_mb": 25.0,
            "crf": 24,
            "ratio_pct": 50,
            "codec": "H265",
            "use_gpu": true,
            "auto_downscale": false
        }"#;
        let mut cfg: AppConfig = serde_json::from_str(legacy).unwrap();
        cfg.sanitize();
        assert!((cfg.target_mb - 25.0).abs() < 1e-6);
        assert!(cfg.use_gpu);
        assert!(!cfg.auto_downscale);
    }
}
