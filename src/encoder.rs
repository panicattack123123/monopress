use std::collections::HashSet;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::config::{AppConfig, AudioOption, CompressMode, SpeedPreset, VideoCodec};
use crate::probe::MediaInfo;
use crate::win::CREATE_NO_WINDOW;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuVendor {
    Nvenc,
    Qsv,
    Amf,
}

impl GpuVendor {
    pub fn tag(self) -> &'static str {
        match self {
            GpuVendor::Nvenc => "NVENC",
            GpuVendor::Qsv => "QSV",
            GpuVendor::Amf => "AMF",
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct AvailableEncoders {
    pub h264_gpu: Option<GpuVendor>,
    pub h265_gpu: Option<GpuVendor>,
    pub av1_gpu: Option<GpuVendor>,
    pub h264_cpu: bool,
    pub h265_cpu: bool,
    pub av1_cpu: bool,
    pub av1_cpu_name: String,
    pub probed: bool,
}

impl AvailableEncoders {
    pub fn has_any_gpu(&self) -> bool {
        self.h264_gpu.is_some() || self.h265_gpu.is_some() || self.av1_gpu.is_some()
    }

    pub fn gpu_for(&self, codec: VideoCodec) -> Option<GpuVendor> {
        match codec {
            VideoCodec::H264 => self.h264_gpu,
            VideoCodec::H265 => self.h265_gpu,
            VideoCodec::Av1 => self.av1_gpu,
        }
    }

    pub fn best_gpu_tag(&self) -> Option<&'static str> {
        self.h265_gpu
            .or(self.h264_gpu)
            .or(self.av1_gpu)
            .map(GpuVendor::tag)
    }

    pub fn resolve(&self, codec: VideoCodec, prefer_gpu: bool) -> ResolvedEncoder {
        if prefer_gpu {
            if let Some(vendor) = self.gpu_for(codec) {
                let name = gpu_encoder_name(codec, vendor);
                return ResolvedEncoder {
                    ffmpeg_name: name.to_string(),
                    gpu_vendor: Some(vendor),
                    backend_tag: vendor.tag(),
                };
            }
        }

        let name = match codec {
            VideoCodec::H264 => "libx264".to_string(),
            VideoCodec::H265 => "libx265".to_string(),
            VideoCodec::Av1 => {
                if !self.av1_cpu_name.is_empty() {
                    self.av1_cpu_name.clone()
                } else {
                    "libsvtav1".to_string()
                }
            }
        };
        ResolvedEncoder {
            ffmpeg_name: name,
            gpu_vendor: None,
            backend_tag: "CPU",
        }
    }
}

#[derive(Debug, Clone)]
pub struct ResolvedEncoder {
    pub ffmpeg_name: String,
    pub gpu_vendor: Option<GpuVendor>,
    pub backend_tag: &'static str,
}

fn gpu_encoder_name(codec: VideoCodec, vendor: GpuVendor) -> &'static str {
    match (codec, vendor) {
        (VideoCodec::H264, GpuVendor::Nvenc) => "h264_nvenc",
        (VideoCodec::H264, GpuVendor::Qsv) => "h264_qsv",
        (VideoCodec::H264, GpuVendor::Amf) => "h264_amf",
        (VideoCodec::H265, GpuVendor::Nvenc) => "hevc_nvenc",
        (VideoCodec::H265, GpuVendor::Qsv) => "hevc_qsv",
        (VideoCodec::H265, GpuVendor::Amf) => "hevc_amf",
        (VideoCodec::Av1, GpuVendor::Nvenc) => "av1_nvenc",
        (VideoCodec::Av1, GpuVendor::Qsv) => "av1_qsv",
        (VideoCodec::Av1, GpuVendor::Amf) => "av1_amf",
    }
}

/// Detects compiled FFmpeg encoders and performs a fast 1-frame hardware sanity probe
/// for each GPU candidate so unsupported hardware codecs (e.g. AV1 NVENC on Ampere)
/// are never offered as available GPU encoders.
pub fn detect_encoders(ffmpeg: &Path) -> AvailableEncoders {
    let mut avail = AvailableEncoders {
        h264_cpu: true,
        h265_cpu: true,
        av1_cpu: false,
        av1_cpu_name: "libsvtav1".to_string(),
        probed: true,
        ..Default::default()
    };

    let Ok(out) = Command::new(ffmpeg)
        .args(["-hide_banner", "-encoders"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
    else {
        return avail;
    };

    let list = String::from_utf8_lossy(&out.stdout);
    let has_enc = |name: &str| {
        list.lines().any(|line| {
            let trimmed = line.trim_start();
            // Encoder lines look like: " V....D h264_nvenc  NVIDIA NVENC H.264 encoder"
            trimmed.starts_with('V')
                && trimmed.split_whitespace().nth(1).map(|s| s == name).unwrap_or(false)
        })
    };

    avail.h264_cpu = has_enc("libx264");
    avail.h265_cpu = has_enc("libx265");
    if has_enc("libsvtav1") {
        avail.av1_cpu = true;
        avail.av1_cpu_name = "libsvtav1".to_string();
    } else if has_enc("libaom-av1") {
        avail.av1_cpu = true;
        avail.av1_cpu_name = "libaom-av1".to_string();
    }

    let vendors = [GpuVendor::Nvenc, GpuVendor::Qsv, GpuVendor::Amf];
    for codec in [VideoCodec::H264, VideoCodec::H265, VideoCodec::Av1] {
        let mut chosen = None;
        for vendor in vendors {
            let name = gpu_encoder_name(codec, vendor);
            if has_enc(name) && probe_gpu_encoder_1frame(ffmpeg, name) {
                chosen = Some(vendor);
                break;
            }
        }
        match codec {
            VideoCodec::H264 => avail.h264_gpu = chosen,
            VideoCodec::H265 => avail.h265_gpu = chosen,
            VideoCodec::Av1 => avail.av1_gpu = chosen,
        }
    }

    avail
}

fn probe_gpu_encoder_1frame(ffmpeg: &Path, encoder_name: &str) -> bool {
    let status = Command::new(ffmpeg)
        .args([
            "-hide_banner",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=c=black:s=256x256:d=0.04",
            "-frames:v",
            "1",
            "-pix_fmt",
            "yuv420p",
            "-c:v",
            encoder_name,
            "-f",
            "null",
            "NUL",
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .output();

    matches!(status, Ok(o) if o.status.success())
}

#[derive(Debug, Clone)]
pub struct EstimateSummary {
    pub estimated_bytes: Option<u64>,
    pub target_video_bps: Option<u64>,
    pub effective_audio_bps: u64,
    pub audio_auto_lowered: bool,
    pub already_smaller_than_target: bool,
    pub too_long_for_target: bool,
}

/// Computes target bitrate / size estimate for display in queue cards and command building.
pub fn estimate_encode(media: &MediaInfo, cfg: &AppConfig, encoders: &AvailableEncoders) -> EstimateSummary {
    let resolved = encoders.resolve(cfg.codec, cfg.use_gpu);
    let is_cpu_2pass = resolved.gpu_vendor.is_none()
        && cfg.two_pass
        && matches!(cfg.mode, CompressMode::TargetSize | CompressMode::Ratio)
        && matches!(cfg.codec, VideoCodec::H264 | VideoCodec::H265);

    let initial_audio_bps = if !media.has_audio || cfg.audio == AudioOption::Mute {
        0
    } else {
        cfg.audio.estimated_bps(media.audio_bitrate)
    };

    match cfg.mode {
        CompressMode::Quality => EstimateSummary {
            estimated_bytes: None,
            target_video_bps: None,
            effective_audio_bps: initial_audio_bps,
            audio_auto_lowered: false,
            already_smaller_than_target: false,
            too_long_for_target: false,
        },
        CompressMode::TargetSize | CompressMode::Ratio => {
            let target_bytes = match cfg.mode {
                CompressMode::TargetSize => cfg.target_mb * 1024.0 * 1024.0,
                CompressMode::Ratio => {
                    (media.size_bytes as f64) * (cfg.ratio_pct as f64 / 100.0)
                }
                CompressMode::Quality => unreachable!(),
            };

            let dur = media.duration_sec.max(0.5);
            // 0.96 for precise CPU 2-pass; 0.95 for GPU VBR/multipass (0.89 on ultra-short <6s clips
            // where the initial I-frame + MP4 moov atom take a larger percentage of the target budget)
            let safety = if is_cpu_2pass {
                if dur < 6.0 { 0.93 } else { 0.96 }
            } else if dur < 6.0 {
                0.88
            } else {
                0.95
            };
            let total_bps = (target_bytes * 8.0 * safety) / dur;

            let mut audio_bps = initial_audio_bps;
            let mut audio_auto_lowered = false;
            if audio_bps > 0 && cfg.audio != AudioOption::Copy && total_bps * 0.35 < audio_bps as f64 {
                audio_bps = 64_000;
                audio_auto_lowered = true;
                if total_bps * 0.45 < audio_bps as f64 {
                    audio_bps = 48_000;
                }
            }

            let raw_video_bps = total_bps - audio_bps as f64;
            let too_long_for_target = raw_video_bps < 120_000.0;
            let mut video_bps = raw_video_bps.max(100_000.0) as u64;

            let already_smaller =
                media.size_bytes > 0 && (media.size_bytes as f64) <= target_bytes;
            if already_smaller && media.video_bitrate > 0 {
                video_bps = video_bps.min(media.video_bitrate);
            }

            let est_bytes = (((video_bps + audio_bps) as f64) * dur / 8.0 / safety) as u64;

            EstimateSummary {
                estimated_bytes: Some(est_bytes),
                target_video_bps: Some(video_bps),
                effective_audio_bps: audio_bps,
                audio_auto_lowered,
                already_smaller_than_target: already_smaller,
                too_long_for_target,
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct EncodePlan {
    pub output_path: PathBuf,
    pub is_two_pass: bool,
    pub pass1_args: Option<Vec<String>>,
    pub final_args: Vec<String>,
    pub pass_log_prefix: Option<PathBuf>,
}

pub fn resolve_output_path(
    input: &Path,
    cfg: &AppConfig,
    reserved: &mut HashSet<String>,
) -> PathBuf {
    let dir = cfg
        .custom_output_dir
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| input.parent().unwrap_or_else(|| Path::new(".")).to_path_buf());

    let stem = input
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("video");
    let suffix = cfg.suffix.as_str();

    let mut candidate = dir.join(format!("{}{}.mp4", stem, suffix));
    // Never overwrite the exact source file in place
    if paths_equal(&candidate, input) {
        candidate = dir.join(format!("{}{}_out.mp4", stem, suffix));
    }

    let mut idx = 1u32;
    while paths_equal(&candidate, input)
        || reserved.contains(&candidate.to_string_lossy().to_ascii_lowercase())
        || (!cfg.overwrite_existing && candidate.exists())
    {
        candidate = dir.join(format!("{}{}_{}.mp4", stem, suffix, idx));
        idx += 1;
    }
    reserved.insert(candidate.to_string_lossy().to_ascii_lowercase());
    candidate
}

fn paths_equal(a: &Path, b: &Path) -> bool {
    a.to_string_lossy()
        .eq_ignore_ascii_case(&b.to_string_lossy())
}

pub fn build_encode_plan(
    job_id: u64,
    input: &Path,
    media: &MediaInfo,
    cfg: &AppConfig,
    encoders: &AvailableEncoders,
    reserved_outputs: &mut HashSet<String>,
) -> EncodePlan {
    let resolved = encoders.resolve(cfg.codec, cfg.use_gpu);
    let est = estimate_encode(media, cfg, encoders);
    let output_path = resolve_output_path(input, cfg, reserved_outputs);

    let is_size_mode = matches!(cfg.mode, CompressMode::TargetSize | CompressMode::Ratio);
    let is_cpu_2pass = is_size_mode
        && cfg.two_pass
        && resolved.gpu_vendor.is_none()
        && matches!(cfg.codec, VideoCodec::H264 | VideoCodec::H265);

    let vf = build_video_filter(media, cfg);
    let pass_log_prefix = if is_cpu_2pass {
        let pid = std::process::id();
        Some(
            std::env::temp_dir().join(format!("monopress_2pass_{}_{}", pid, job_id)),
        )
    } else {
        None
    };

    let build_video_args = |pass_num: Option<u8>| -> Vec<String> {
        let mut args: Vec<String> = Vec::new();
        args.extend(["-c:v".into(), resolved.ffmpeg_name.clone()]);
        args.extend(["-pix_fmt".into(), "yuv420p".into()]);

        if let Some(ref f) = vf {
            args.extend(["-vf".into(), f.clone()]);
        }

        if cfg.codec == VideoCodec::H265 {
            args.extend(["-tag:v".into(), "hvc1".into()]);
        }

        match resolved.gpu_vendor {
            Some(GpuVendor::Nvenc) => {
                let preset = match cfg.speed {
                    SpeedPreset::Fast => "p3",
                    SpeedPreset::Balanced => "p5",
                    SpeedPreset::Small => "p7",
                };
                args.extend(["-preset".into(), preset.into()]);
                if let Some(vbps) = est.target_video_bps {
                    let kbps = (vbps / 1000).max(100);
                    // Tight VBV buffer & maxrate prevent NVENC from overshooting Target Size
                    // (especially on short Discord/Telegram clips where a large buffer can burst +20%)
                    let max_kbps = if media.duration_sec < 8.0 {
                        kbps
                    } else {
                        (kbps * 105 / 100).max(kbps + 25)
                    };
                    let buf_factor = (media.duration_sec * 0.15).clamp(0.25, 0.85);
                    let buf_kbps = ((kbps as f64 * buf_factor) as u64).max(150);
                    args.extend(["-rc".into(), "vbr".into()]);
                    if cfg.two_pass {
                        args.extend(["-multipass".into(), "fullres".into()]);
                    }
                    args.extend(["-b:v".into(), format!("{}k", kbps)]);
                    args.extend(["-maxrate".into(), format!("{}k", max_kbps)]);
                    args.extend(["-bufsize".into(), format!("{}k", buf_kbps)]);
                } else {
                    args.extend([
                        "-rc".into(),
                        "vbr".into(),
                        "-cq".into(),
                        cfg.crf.to_string(),
                        "-b:v".into(),
                        "0".into(),
                    ]);
                }
            }
            Some(GpuVendor::Qsv) => {
                let preset = match cfg.speed {
                    SpeedPreset::Fast => "fast",
                    SpeedPreset::Balanced => "medium",
                    SpeedPreset::Small => "slow",
                };
                args.extend(["-preset".into(), preset.into()]);
                if let Some(vbps) = est.target_video_bps {
                    let kbps = (vbps / 1000).max(100);
                    args.extend([
                        "-b:v".into(),
                        format!("{}k", kbps),
                        "-maxrate".into(),
                        format!("{}k", (kbps * 120 / 100).max(kbps + 100)),
                    ]);
                } else {
                    args.extend(["-global_quality".into(), cfg.crf.to_string()]);
                }
            }
            Some(GpuVendor::Amf) => {
                let quality = match cfg.speed {
                    SpeedPreset::Fast => "speed",
                    SpeedPreset::Balanced => "balanced",
                    SpeedPreset::Small => "quality",
                };
                args.extend(["-quality".into(), quality.into()]);
                if let Some(vbps) = est.target_video_bps {
                    let kbps = (vbps / 1000).max(100);
                    args.extend([
                        "-rc".into(),
                        "vbr_peak".into(),
                        "-b:v".into(),
                        format!("{}k", kbps),
                        "-maxrate".into(),
                        format!("{}k", (kbps * 120 / 100).max(kbps + 100)),
                    ]);
                } else {
                    args.extend([
                        "-rc".into(),
                        "cqp".into(),
                        "-qp_i".into(),
                        cfg.crf.to_string(),
                        "-qp_p".into(),
                        cfg.crf.to_string(),
                    ]);
                }
            }
            None => {
                // CPU encoders: libx264 / libx265 / libsvtav1 / libaom-av1
                match cfg.codec {
                    VideoCodec::H264 | VideoCodec::H265 => {
                        let preset = match cfg.speed {
                            SpeedPreset::Fast => "fast",
                            SpeedPreset::Balanced => "medium",
                            SpeedPreset::Small => "slow",
                        };
                        args.extend(["-preset".into(), preset.into()]);
                        if let Some(vbps) = est.target_video_bps {
                            let kbps = (vbps / 1000).max(100);
                            args.extend(["-b:v".into(), format!("{}k", kbps)]);
                            if let Some(p) = pass_num {
                                if let Some(ref prefix) = pass_log_prefix {
                                    if cfg.codec == VideoCodec::H265 {
                                        let stats = format!("{}.log", prefix.display());
                                        args.extend([
                                            "-x265-stats".into(),
                                            stats,
                                            "-x265-params".into(),
                                            format!("pass={}:log-level=error", p),
                                        ]);
                                    } else {
                                        args.extend([
                                            "-pass".into(),
                                            p.to_string(),
                                            "-passlogfile".into(),
                                            prefix.to_string_lossy().into_owned(),
                                        ]);
                                    }
                                }
                            } else {
                                args.extend([
                                    "-maxrate".into(),
                                    format!("{}k", (kbps * 120 / 100).max(kbps + 100)),
                                    "-bufsize".into(),
                                    format!("{}k", (kbps * 2).max(400)),
                                ]);
                            }
                        } else {
                            args.extend(["-crf".into(), cfg.crf.to_string()]);
                        }
                    }
                    VideoCodec::Av1 => {
                        if resolved.ffmpeg_name == "libsvtav1" {
                            let preset = match cfg.speed {
                                SpeedPreset::Fast => "8",
                                SpeedPreset::Balanced => "6",
                                SpeedPreset::Small => "4",
                            };
                            args.extend(["-preset".into(), preset.into()]);
                        }
                        if let Some(vbps) = est.target_video_bps {
                            let kbps = (vbps / 1000).max(100);
                            args.extend(["-b:v".into(), format!("{}k", kbps)]);
                        } else {
                            args.extend(["-crf".into(), cfg.crf.to_string()]);
                            if resolved.ffmpeg_name == "libaom-av1" {
                                args.extend(["-b:v".into(), "0".into()]);
                            }
                        }
                    }
                }
            }
        }
        args
    };

    let build_audio_args = || -> Vec<String> {
        if !media.has_audio || cfg.audio == AudioOption::Mute {
            return vec!["-an".into()];
        }
        match cfg.audio {
            AudioOption::Copy => vec!["-c:a".into(), "copy".into()],
            AudioOption::Mute => vec!["-an".into()],
            AudioOption::Aac128k | AudioOption::Aac96k => {
                let kbps = (est.effective_audio_bps / 1000).max(48);
                vec![
                    "-c:a".into(),
                    "aac".into(),
                    "-b:a".into(),
                    format!("{}k", kbps),
                ]
            }
        }
    };

    let input_str = input.to_string_lossy().into_owned();
    let output_str = output_path.to_string_lossy().into_owned();

    let pass1_args = if is_cpu_2pass {
        let mut a = vec![
            "-hide_banner".into(),
            "-y".into(),
            "-nostats".into(),
            "-progress".into(),
            "pipe:1".into(),
            "-i".into(),
            input_str.clone(),
            "-map".into(),
            "0:V:0".into(),
        ];
        a.extend(build_video_args(Some(1)));
        a.extend(["-an".into(), "-f".into(), "null".into(), "NUL".into()]);
        Some(a)
    } else {
        None
    };

    let mut final_args = vec![
        "-hide_banner".into(),
        "-y".into(),
        "-nostats".into(),
        "-progress".into(),
        "pipe:1".into(),
        "-i".into(),
        input_str,
        "-map".into(),
        "0:V:0".into(),
    ];
    if media.has_audio && cfg.audio != AudioOption::Mute {
        final_args.extend(["-map".into(), "0:a:0?".into()]);
    }
    final_args.extend(build_video_args(if is_cpu_2pass { Some(2) } else { None }));
    final_args.extend(build_audio_args());
    final_args.extend(["-movflags".into(), "+faststart".into(), output_str]);

    EncodePlan {
        output_path,
        is_two_pass: is_cpu_2pass,
        pass1_args,
        final_args,
        pass_log_prefix,
    }
}

fn build_video_filter(media: &MediaInfo, cfg: &AppConfig) -> Option<String> {
    let mut chain: Vec<String> = Vec::new();

    if let Some(max_h) = cfg
        .scale
        .max_height()
        .filter(|&mh| media.height == 0 || media.height > mh)
    {
        // Keep aspect ratio, never upscale, ensure even width/height for yuv420p
        chain.push(format!("scale=-2:'min(trunc(ih/2)*2,{})'", max_h));
    } else if (media.width % 2 != 0) || (media.height % 2 != 0) {
        chain.push("scale=trunc(iw/2)*2:trunc(ih/2)*2".to_string());
    }

    if let Some(max_fps) = cfg.fps.max_fps() {
        if media.fps <= 0.0 || media.fps > max_fps + 0.5 {
            chain.push(format!("fps={}", max_fps as u32));
        }
    }

    if chain.is_empty() {
        None
    } else {
        Some(chain.join(","))
    }
}

pub fn cleanup_pass_logs(prefix: &Path) {
    let base = prefix.to_string_lossy();
    let candidates = [
        format!("{}-0.log", base),
        format!("{}-0.log.mbtree", base),
        format!("{}.log", base),
        format!("{}.log.cutree", base),
        format!("{}.log.temp", base),
        format!("{}.log.cutree.temp", base),
    ];
    for c in candidates {
        let _ = std::fs::remove_file(c);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_media() -> MediaInfo {
        MediaInfo {
            duration_sec: 60.0,
            size_bytes: 100 * 1024 * 1024,
            width: 1920,
            height: 1080,
            fps: 60.0,
            video_codec: "H.264".into(),
            video_bitrate: 13_000_000,
            has_audio: true,
            audio_bitrate: 128_000,
        }
    }

    #[test]
    fn target_size_10mb_calculates_safe_bitrate() {
        let media = sample_media();
        let mut cfg = AppConfig::default();
        cfg.mode = CompressMode::TargetSize;
        cfg.target_mb = 10.0;
        cfg.audio = AudioOption::Aac128k;
        cfg.use_gpu = true;

        let mut enc = AvailableEncoders::default();
        enc.h265_gpu = Some(GpuVendor::Nvenc);

        let est = estimate_encode(&media, &cfg, &enc);
        let vbps = est.target_video_bps.unwrap();
        // (10 MiB * 8 * 0.95) / 60 - 128k = ~1,200,000 bps
        assert!(vbps > 1_100_000 && vbps < 1_300_000, "vbps={}", vbps);
        assert!(!est.audio_auto_lowered);
        assert!(!est.too_long_for_target);
    }

    #[test]
    fn long_video_auto_lowers_audio_bitrate() {
        let mut media = sample_media();
        media.duration_sec = 600.0; // 10 minutes into 10 MB
        let mut cfg = AppConfig::default();
        cfg.mode = CompressMode::TargetSize;
        cfg.target_mb = 10.0;
        cfg.audio = AudioOption::Aac128k;

        let enc = AvailableEncoders::default();
        let est = estimate_encode(&media, &cfg, &enc);
        assert!(est.audio_auto_lowered);
        assert!(est.effective_audio_bps <= 64_000);
    }

    #[test]
    fn cpu_target_size_builds_two_pass_nvenc_uses_multipass() {
        let media = sample_media();
        let mut cfg = AppConfig::default();
        cfg.mode = CompressMode::TargetSize;
        cfg.target_mb = 25.0;
        cfg.codec = VideoCodec::H264;
        cfg.two_pass = true;

        // CPU path -> real 2-pass
        cfg.use_gpu = false;
        let enc_cpu = AvailableEncoders {
            h264_cpu: true,
            ..Default::default()
        };
        let mut reserved = HashSet::new();
        let plan_cpu = build_encode_plan(
            1,
            Path::new("C:\\clip.mp4"),
            &media,
            &cfg,
            &enc_cpu,
            &mut reserved,
        );
        assert!(plan_cpu.is_two_pass);
        assert!(plan_cpu.pass1_args.is_some());
        assert!(plan_cpu.final_args.contains(&"-faststart".to_string()) || plan_cpu.final_args.contains(&"+faststart".to_string()));
        assert!(plan_cpu.final_args.contains(&"yuv420p".to_string()));
        assert!(plan_cpu.final_args.contains(&"0:V:0".to_string()));

        // NVENC path -> single command with -multipass fullres
        cfg.use_gpu = true;
        let enc_gpu = AvailableEncoders {
            h264_gpu: Some(GpuVendor::Nvenc),
            ..Default::default()
        };
        let mut reserved_gpu = HashSet::new();
        let plan_gpu = build_encode_plan(
            2,
            Path::new("C:\\clip.mp4"),
            &media,
            &cfg,
            &enc_gpu,
            &mut reserved_gpu,
        );
        assert!(!plan_gpu.is_two_pass);
        assert!(plan_gpu.pass1_args.is_none());
        assert!(plan_gpu.final_args.contains(&"-multipass".to_string()));
        assert!(plan_gpu.final_args.contains(&"fullres".to_string()));
    }

    #[test]
    fn cpu_h265_two_pass_uses_x265_stats_without_quote_escaping() {
        let media = sample_media();
        let mut cfg = AppConfig::default();
        cfg.mode = CompressMode::TargetSize;
        cfg.target_mb = 10.0;
        cfg.codec = VideoCodec::H265;
        cfg.use_gpu = false;
        cfg.two_pass = true;
        let enc = AvailableEncoders {
            h265_cpu: true,
            ..Default::default()
        };
        let mut reserved = HashSet::new();
        let plan = build_encode_plan(7, Path::new("C:\\clip.mp4"), &media, &cfg, &enc, &mut reserved);
        assert!(plan.is_two_pass);
        let p1 = plan.pass1_args.unwrap();
        assert!(p1.contains(&"-x265-stats".to_string()));
        assert!(p1.contains(&"pass=1:log-level=error".to_string()));
        assert!(plan.final_args.contains(&"-x265-stats".to_string()));
        assert!(plan.final_args.contains(&"pass=2:log-level=error".to_string()));
    }

    #[test]
    fn odd_dimensions_still_truncated_when_scale_target_exceeds_height() {
        let mut media = sample_media();
        media.width = 853;
        media.height = 480;
        let mut cfg = AppConfig::default();
        cfg.scale = crate::config::ScaleOption::P1080;
        let vf = build_video_filter(&media, &cfg);
        assert_eq!(vf.as_deref(), Some("scale=trunc(iw/2)*2:trunc(ih/2)*2"));
    }

    #[test]
    fn batch_output_paths_never_collide() {
        let cfg = AppConfig::default();
        let mut reserved = HashSet::new();
        let p1 = resolve_output_path(Path::new("C:\\vid\\clip.mp4"), &cfg, &mut reserved);
        let p2 = resolve_output_path(Path::new("C:\\vid\\clip.mkv"), &cfg, &mut reserved);
        assert_ne!(
            p1.to_string_lossy().to_ascii_lowercase(),
            p2.to_string_lossy().to_ascii_lowercase()
        );
    }

    #[test]
    #[ignore]
    fn real_ffmpeg_nvenc_and_cpu_2pass_e2e() {
        let ffmpeg = PathBuf::from(
            std::env::var("MONOPRESS_TEST_FFMPEG")
                .expect("Set MONOPRESS_TEST_FFMPEG to ffmpeg.exe"),
        );
        assert!(ffmpeg.is_file());

        // 1. Hardware encoder detection (RTX 3050 should detect NVENC H264/H265, NOT AV1 NVENC)
        let enc = detect_encoders(&ffmpeg);
        eprintln!("Detected encoders: {:?}", enc);
        assert_eq!(enc.h264_gpu, Some(GpuVendor::Nvenc));
        assert_eq!(enc.h265_gpu, Some(GpuVendor::Nvenc));
        assert_ne!(enc.av1_gpu, Some(GpuVendor::Nvenc));

        // 2. Generate a tiny 2s 1080p60 test video with sine audio
        let tmp = std::env::temp_dir().join("monopress_e2e");
        let _ = std::fs::create_dir_all(&tmp);
        let src = tmp.join("sample_src.mp4");
        let gen = Command::new(&ffmpeg)
            .args([
                "-hide_banner", "-y", "-v", "error",
                "-f", "lavfi", "-i", "testsrc2=size=1280x720:rate=60:duration=2",
                "-f", "lavfi", "-i", "sine=frequency=440:duration=2",
                "-c:v", "libx264", "-preset", "ultrafast", "-pix_fmt", "yuv420p",
                "-c:a", "aac", "-b:a", "128k",
            ])
            .arg(&src)
            .creation_flags(CREATE_NO_WINDOW)
            .status()
            .unwrap();
        assert!(gen.success());

        // 3. Probe using ffmpeg-only fallback (ffprobe = None)
        let tools = crate::probe::ToolPaths {
            ffmpeg: Some(ffmpeg.clone()),
            ffprobe: None,
        };
        let media = crate::probe::probe_media(&tools, &src).unwrap();
        eprintln!("Probed (ffmpeg fallback): {:?}", media);
        assert_eq!(media.width, 1280);
        assert_eq!(media.height, 720);
        assert!(media.has_audio);
        assert!((media.duration_sec - 2.0).abs() < 0.3);

        // 4. Run real NVENC HEVC Target Size compression
        let mut cfg_gpu = AppConfig::default();
        cfg_gpu.mode = CompressMode::TargetSize;
        cfg_gpu.target_mb = 1.0;
        cfg_gpu.codec = VideoCodec::H265;
        cfg_gpu.use_gpu = true;
        cfg_gpu.two_pass = true;
        cfg_gpu.overwrite_existing = true;
        let mut reserved = HashSet::new();
        let plan_gpu = build_encode_plan(101, &src, &media, &cfg_gpu, &enc, &mut reserved);
        let st_gpu = Command::new(&ffmpeg)
            .args(&plan_gpu.final_args)
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .unwrap();
        assert!(
            st_gpu.status.success(),
            "NVENC failed: {}",
            String::from_utf8_lossy(&st_gpu.stderr)
        );
        let out_gpu_sz = std::fs::metadata(&plan_gpu.output_path).unwrap().len();
        eprintln!("NVENC HEVC output size: {} bytes", out_gpu_sz);
        assert!(out_gpu_sz > 10_000 && out_gpu_sz <= 1_100_000);

        // 5. Run real CPU H.264 2-pass compression
        let mut cfg_cpu = AppConfig::default();
        cfg_cpu.mode = CompressMode::TargetSize;
        cfg_cpu.target_mb = 1.0;
        cfg_cpu.codec = VideoCodec::H264;
        cfg_cpu.use_gpu = false;
        cfg_cpu.two_pass = true;
        cfg_cpu.suffix = crate::config::OutputSuffix::Compressed;
        cfg_cpu.overwrite_existing = true;
        let plan_cpu = build_encode_plan(102, &src, &media, &cfg_cpu, &enc, &mut reserved);
        assert!(plan_cpu.is_two_pass);
        let st_p1 = Command::new(&ffmpeg)
            .args(plan_cpu.pass1_args.as_ref().unwrap())
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .unwrap();
        assert!(
            st_p1.status.success(),
            "CPU pass1 failed: {}",
            String::from_utf8_lossy(&st_p1.stderr)
        );
        let st_p2 = Command::new(&ffmpeg)
            .args(&plan_cpu.final_args)
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .unwrap();
        assert!(
            st_p2.status.success(),
            "CPU pass2 failed: {}",
            String::from_utf8_lossy(&st_p2.stderr)
        );
        let out_cpu_sz = std::fs::metadata(&plan_cpu.output_path).unwrap().len();
        eprintln!("CPU 2-pass H.264 output size: {} bytes", out_cpu_sz);
        assert!(out_cpu_sz > 10_000 && out_cpu_sz <= 1_100_000);
        if let Some(ref prefix) = plan_cpu.pass_log_prefix {
            cleanup_pass_logs(prefix);
        }

        // Clean up temp test folder
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
