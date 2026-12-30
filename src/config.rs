use serde::{Deserialize, Serialize};
use std::path::PathBuf;

use crate::i18n::Lang;

pub const MIN_TARGET_MB: f64 = 0.5;
pub const MAX_TARGET_MB: f64 = 100_000.0;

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
    Copy,
    Mute,
}

impl AudioOption {
    pub fn label(self) -> &'static str {
        match self {
            AudioOption::Aac128k => "128k",
            AudioOption::Aac96k => "96k",
            AudioOption::Copy => "Copy",
            AudioOption::Mute => "Mute",
        }
    }

    pub fn estimated_bps(self, source_audio_bps: u64) -> u64 {
        match self {
            AudioOption::Aac128k => 128_000,
            AudioOption::Aac96k => 96_000,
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
            target_mb: 10.0,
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
    pub fn data_dir() -> PathBuf {
        if let Ok(appdata) = std::env::var("APPDATA") {
            PathBuf::from(appdata).join("monopress")
        } else {
            PathBuf::from(".").join("monopress_data")
        }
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
            self.target_mb = 10.0;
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
        assert!((cfg.target_mb - 10.0).abs() < 1e-6);
        assert!(cfg.custom_output_dir.is_none());
        assert!(cfg.custom_ffmpeg_dir.is_none());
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
