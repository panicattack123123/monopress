use eframe::egui;
use std::collections::HashSet;
use std::io::{BufRead, BufReader};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::CloseHandle;
use windows_sys::Win32::System::Threading::{OpenProcess, TerminateProcess, PROCESS_TERMINATE};

use crate::encoder::{cleanup_pass_logs, detect_encoders, AvailableEncoders, EncodePlan};
use crate::probe::{probe_media, MediaInfo, ToolPaths};
use crate::win::CREATE_NO_WINDOW;

#[derive(Debug, Clone)]
pub struct EncodeJob {
    pub id: u64,
    pub duration_sec: f64,
    pub plan: EncodePlan,
}

pub enum ProbeCmd {
    DetectAll { custom_ffmpeg_dir: Option<String> },
    ProbeFile { id: u64, path: PathBuf },
    Shutdown,
}

pub enum EncodeCmd {
    StartBatch {
        ffmpeg_path: PathBuf,
        jobs: Vec<EncodeJob>,
    },
    Shutdown,
}

#[derive(Debug, Clone)]
pub enum WorkerEvent {
    ToolsReady {
        tools: ToolPaths,
        encoders: AvailableEncoders,
    },
    ProbeDone {
        id: u64,
        info: MediaInfo,
    },
    ProbeError {
        id: u64,
        error: String,
    },
    Started {
        id: u64,
        output_path: PathBuf,
    },
    Progress {
        id: u64,
        pct: f32,
        speed: String,
        eta_sec: Option<f64>,
        pass: Option<(u8, u8)>,
    },
    Done {
        id: u64,
        output_path: PathBuf,
        out_size: u64,
        log: String,
    },
    Cancelled {
        id: u64,
    },
    Error {
        id: u64,
        summary: String,
        log: String,
    },
    BatchFinished {
        completed: usize,
        failed: usize,
        cancelled: bool,
    },
}

#[derive(Clone)]
pub struct WorkerControl {
    cancel_batch: Arc<AtomicBool>,
    cancel_item_id: Arc<AtomicU64>,
    skipped_ids: Arc<Mutex<HashSet<u64>>>,
    active_pid: Arc<AtomicU32>,
    active_job_id: Arc<AtomicU64>,
    active_output: Arc<Mutex<Option<PathBuf>>>,
    active_pass_prefix: Arc<Mutex<Option<PathBuf>>>,
    encoding_active: Arc<AtomicBool>,
}

impl WorkerControl {
    fn new() -> Self {
        Self {
            cancel_batch: Arc::new(AtomicBool::new(false)),
            cancel_item_id: Arc::new(AtomicU64::new(0)),
            skipped_ids: Arc::new(Mutex::new(HashSet::new())),
            active_pid: Arc::new(AtomicU32::new(0)),
            active_job_id: Arc::new(AtomicU64::new(0)),
            active_output: Arc::new(Mutex::new(None)),
            active_pass_prefix: Arc::new(Mutex::new(None)),
            encoding_active: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn is_encoding(&self) -> bool {
        self.encoding_active.load(Ordering::Relaxed)
    }

    pub fn cancel_all(&self) {
        self.cancel_batch.store(true, Ordering::SeqCst);
        self.kill_active_process();
    }

    pub fn cancel_or_skip_item(&self, id: u64) {
        if let Ok(mut g) = self.skipped_ids.lock() {
            g.insert(id);
        }
        if self.active_job_id.load(Ordering::SeqCst) == id {
            self.cancel_item_id.store(id, Ordering::SeqCst);
            self.kill_active_process();
        }
    }

    fn is_skipped(&self, id: u64) -> bool {
        self.skipped_ids
            .lock()
            .map(|g| g.contains(&id))
            .unwrap_or(false)
    }

    pub fn kill_and_cleanup_now(&self) {
        self.cancel_batch.store(true, Ordering::SeqCst);
        self.kill_active_process();
        if let Ok(mut g) = self.active_output.lock() {
            if let Some(p) = g.take() {
                remove_file_with_retry(&p);
            }
        }
        if let Ok(mut g) = self.active_pass_prefix.lock() {
            if let Some(p) = g.take() {
                cleanup_pass_logs(&p);
            }
        }
    }

    fn kill_active_process(&self) {
        let pid = self.active_pid.load(Ordering::SeqCst);
        if pid != 0 {
            terminate_pid(pid);
        }
    }
}

fn terminate_pid(pid: u32) {
    unsafe {
        let handle = OpenProcess(PROCESS_TERMINATE, 0, pid);
        if !handle.is_null() {
            let _ = TerminateProcess(handle, 1);
            let _ = CloseHandle(handle);
        }
    }
}

pub struct WorkerHandle {
    pub probe_tx: Sender<ProbeCmd>,
    pub encode_tx: Sender<EncodeCmd>,
    pub event_rx: Receiver<WorkerEvent>,
    pub control: WorkerControl,
}

impl WorkerHandle {
    pub fn spawn(ctx: egui::Context) -> Self {
        let (probe_tx, probe_rx) = mpsc::channel::<ProbeCmd>();
        let (encode_tx, encode_rx) = mpsc::channel::<EncodeCmd>();
        let (event_tx, event_rx) = mpsc::channel::<WorkerEvent>();
        let control = WorkerControl::new();

        // Thread 1: Tool discovery, GPU 1-frame probing, and file metadata probing
        {
            let ev_tx = event_tx.clone();
            let ctx_p = ctx.clone();
            std::thread::spawn(move || {
                let mut cached_tools = ToolPaths::default();
                while let Ok(cmd) = probe_rx.recv() {
                    match cmd {
                        ProbeCmd::Shutdown => break,
                        ProbeCmd::DetectAll { custom_ffmpeg_dir } => {
                            let tools = ToolPaths::discover(custom_ffmpeg_dir.as_deref());
                            let encoders = if let Some(ref ff) = tools.ffmpeg {
                                detect_encoders(ff)
                            } else {
                                AvailableEncoders {
                                    probed: true,
                                    ..Default::default()
                                }
                            };
                            cached_tools = tools.clone();
                            let _ = ev_tx.send(WorkerEvent::ToolsReady { tools, encoders });
                            ctx_p.request_repaint();
                        }
                        ProbeCmd::ProbeFile { id, path } => {
                            match probe_media(&cached_tools, &path) {
                                Ok(info) => {
                                    let _ = ev_tx.send(WorkerEvent::ProbeDone { id, info });
                                }
                                Err(error) => {
                                    let _ = ev_tx.send(WorkerEvent::ProbeError { id, error });
                                }
                            }
                            ctx_p.request_repaint();
                        }
                    }
                }
            });
        }

        // Thread 2: Sequential encoding queue
        {
            let ev_tx = event_tx;
            let ctx_e = ctx;
            let ctrl = control.clone();
            std::thread::spawn(move || {
                while let Ok(cmd) = encode_rx.recv() {
                    match cmd {
                        EncodeCmd::Shutdown => break,
                        EncodeCmd::StartBatch { ffmpeg_path, jobs } => {
                            ctrl.cancel_batch.store(false, Ordering::SeqCst);
                            ctrl.cancel_item_id.store(0, Ordering::SeqCst);
                            if let Ok(mut g) = ctrl.skipped_ids.lock() {
                                g.clear();
                            }
                            ctrl.encoding_active.store(true, Ordering::SeqCst);

                            let mut completed = 0usize;
                            let mut failed = 0usize;
                            let mut batch_cancelled = false;

                            for job in jobs {
                                if ctrl.cancel_batch.load(Ordering::SeqCst) {
                                    batch_cancelled = true;
                                    break;
                                }
                                if ctrl.is_skipped(job.id) {
                                    continue;
                                }
                                ctrl.cancel_item_id.store(0, Ordering::SeqCst);

                                let outcome =
                                    run_encode_job(&ffmpeg_path, &job, &ctrl, &ev_tx, &ctx_e);
                                match outcome {
                                    JobOutcome::Done => completed += 1,
                                    JobOutcome::Error => failed += 1,
                                    JobOutcome::CancelledItem => {}
                                    JobOutcome::CancelledBatch => {
                                        batch_cancelled = true;
                                        break;
                                    }
                                }
                            }

                            ctrl.active_job_id.store(0, Ordering::SeqCst);
                            ctrl.active_pid.store(0, Ordering::SeqCst);
                            ctrl.encoding_active.store(false, Ordering::SeqCst);
                            let _ = ev_tx.send(WorkerEvent::BatchFinished {
                                completed,
                                failed,
                                cancelled: batch_cancelled,
                            });
                            ctx_e.request_repaint();
                        }
                    }
                }
            });
        }

        Self {
            probe_tx,
            encode_tx,
            event_rx,
            control,
        }
    }
}

enum JobOutcome {
    Done,
    Error,
    CancelledItem,
    CancelledBatch,
}

fn run_encode_job(
    ffmpeg: &Path,
    job: &EncodeJob,
    ctrl: &WorkerControl,
    ev_tx: &Sender<WorkerEvent>,
    ctx: &egui::Context,
) -> JobOutcome {
    ctrl.active_job_id.store(job.id, Ordering::SeqCst);

    if let Some(parent) = job.plan.output_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }

    if let Ok(mut g) = ctrl.active_output.lock() {
        *g = Some(job.plan.output_path.clone());
    }
    if let Ok(mut g) = ctrl.active_pass_prefix.lock() {
        *g = job.plan.pass_log_prefix.clone();
    }

    let _ = ev_tx.send(WorkerEvent::Started {
        id: job.id,
        output_path: job.plan.output_path.clone(),
    });
    ctx.request_repaint();

    let mut combined_log = String::new();

    // Pass 1 (only for CPU 2-pass)
    if let Some(ref p1_args) = job.plan.pass1_args {
        let res = run_ffmpeg_step(
            ffmpeg,
            p1_args,
            job.id,
            job.duration_sec,
            Some((1, 2)),
            ctrl,
            ev_tx,
            ctx,
        );
        combined_log.push_str(&format!("=== PASS 1/2 ===\n{}\n", res.stderr_log));
        if res.cancelled_batch || res.cancelled_item {
            cleanup_after_cancel(&job.plan.output_path, job.plan.pass_log_prefix.as_deref(), ctrl);
            let _ = ev_tx.send(WorkerEvent::Cancelled { id: job.id });
            ctx.request_repaint();
            return if res.cancelled_batch {
                JobOutcome::CancelledBatch
            } else {
                JobOutcome::CancelledItem
            };
        }
        if !res.success {
            cleanup_after_cancel(&job.plan.output_path, job.plan.pass_log_prefix.as_deref(), ctrl);
            let summary = extract_error_summary(&res.stderr_log, res.exit_desc);
            let _ = ev_tx.send(WorkerEvent::Error {
                id: job.id,
                summary,
                log: combined_log,
            });
            ctx.request_repaint();
            return JobOutcome::Error;
        }
    }

    // Pass 2 or Single Pass
    let pass_tag = if job.plan.is_two_pass {
        Some((2, 2))
    } else {
        None
    };
    let res = run_ffmpeg_step(
        ffmpeg,
        &job.plan.final_args,
        job.id,
        job.duration_sec,
        pass_tag,
        ctrl,
        ev_tx,
        ctx,
    );
    if job.plan.is_two_pass {
        combined_log.push_str(&format!("=== PASS 2/2 ===\n{}", res.stderr_log));
    } else {
        combined_log.push_str(&res.stderr_log);
    }

    // Always clean up 2-pass temp logs
    if let Some(ref prefix) = job.plan.pass_log_prefix {
        cleanup_pass_logs(prefix);
    }
    if let Ok(mut g) = ctrl.active_pass_prefix.lock() {
        *g = None;
    }

    if res.cancelled_batch || res.cancelled_item {
        cleanup_after_cancel(&job.plan.output_path, None, ctrl);
        let _ = ev_tx.send(WorkerEvent::Cancelled { id: job.id });
        ctx.request_repaint();
        return if res.cancelled_batch {
            JobOutcome::CancelledBatch
        } else {
            JobOutcome::CancelledItem
        };
    }

    if !res.success {
        cleanup_after_cancel(&job.plan.output_path, None, ctrl);
        let summary = extract_error_summary(&res.stderr_log, res.exit_desc);
        let _ = ev_tx.send(WorkerEvent::Error {
            id: job.id,
            summary,
            log: combined_log,
        });
        ctx.request_repaint();
        return JobOutcome::Error;
    }

    let out_size = std::fs::metadata(&job.plan.output_path)
        .map(|m| m.len())
        .unwrap_or(0);
    if out_size == 0 {
        cleanup_after_cancel(&job.plan.output_path, None, ctrl);
        let _ = ev_tx.send(WorkerEvent::Error {
            id: job.id,
            summary: "FFmpeg produced an empty output file".to_string(),
            log: combined_log,
        });
        ctx.request_repaint();
        return JobOutcome::Error;
    }

    if let Ok(mut g) = ctrl.active_output.lock() {
        *g = None;
    }
    let _ = ev_tx.send(WorkerEvent::Done {
        id: job.id,
        output_path: job.plan.output_path.clone(),
        out_size,
        log: combined_log,
    });
    ctx.request_repaint();
    JobOutcome::Done
}

fn remove_file_with_retry(path: &Path) {
    if !path.exists() {
        return;
    }
    for _ in 0..5 {
        if std::fs::remove_file(path).is_ok() || !path.exists() {
            return;
        }
        std::thread::sleep(Duration::from_millis(40));
    }
}

fn cleanup_after_cancel(output_path: &Path, pass_prefix: Option<&Path>, ctrl: &WorkerControl) {
    remove_file_with_retry(output_path);
    if let Some(prefix) = pass_prefix {
        cleanup_pass_logs(prefix);
    }
    if let Ok(mut g) = ctrl.active_output.lock() {
        *g = None;
    }
    if let Ok(mut g) = ctrl.active_pass_prefix.lock() {
        *g = None;
    }
}

struct StepResult {
    success: bool,
    cancelled_batch: bool,
    cancelled_item: bool,
    stderr_log: String,
    exit_desc: String,
}

#[allow(clippy::too_many_arguments)]
fn run_ffmpeg_step(
    ffmpeg: &Path,
    args: &[String],
    job_id: u64,
    duration_sec: f64,
    pass: Option<(u8, u8)>,
    ctrl: &WorkerControl,
    ev_tx: &Sender<WorkerEvent>,
    ctx: &egui::Context,
) -> StepResult {
    let mut child = match Command::new(ffmpeg)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            return StepResult {
                success: false,
                cancelled_batch: false,
                cancelled_item: false,
                stderr_log: format!("Failed to spawn ffmpeg: {}", e),
                exit_desc: "spawn error".to_string(),
            };
        }
    };

    ctrl.active_pid.store(child.id(), Ordering::SeqCst);
    if ctrl.cancel_batch.load(Ordering::SeqCst)
        || ctrl.cancel_item_id.load(Ordering::SeqCst) == job_id
    {
        let _ = child.kill();
    }

    // Drain stderr concurrently as raw bytes (lossy UTF-8) so non-UTF8 Windows
    // metadata tags can never stop pipe draining or deadlock FFmpeg.
    let stderr_handle = child.stderr.take().map(|err_pipe| {
        std::thread::spawn(move || {
            let mut reader = BufReader::new(err_pipe);
            let mut raw = Vec::new();
            let mut buf = String::new();
            const MAX_LOG_BYTES: usize = 24 * 1024;
            loop {
                raw.clear();
                match reader.read_until(b'\n', &mut raw) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        if buf.len() > MAX_LOG_BYTES {
                            // Keep tail of log so actual error lines are never lost
                            let cut = buf.len() / 2;
                            let safe_cut = buf.ceil_char_boundary(cut);
                            buf.drain(..safe_cut);
                        }
                        let line = String::from_utf8_lossy(&raw);
                        buf.push_str(line.trim_end_matches(['\r', '\n']));
                        buf.push('\n');
                    }
                }
            }
            buf
        })
    });

    let started_at = Instant::now();
    let mut last_emit = Instant::now() - Duration::from_secs(1);
    let mut cur_out_sec: f64 = 0.0;
    let mut got_us_this_tick = false;
    let mut cur_speed_val: Option<f64> = None;
    let mut cur_speed_str = String::new();

    if let Some(stdout) = child.stdout.take() {
        let mut reader = BufReader::new(stdout);
        let mut raw = Vec::new();
        loop {
            raw.clear();
            match reader.read_until(b'\n', &mut raw) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    if ctrl.cancel_batch.load(Ordering::SeqCst)
                        || ctrl.cancel_item_id.load(Ordering::SeqCst) == job_id
                    {
                        let _ = child.kill();
                        break;
                    }

                    let line = String::from_utf8_lossy(&raw);
                    let trimmed = line.trim();
                    if let Some((k, v)) = trimmed.split_once('=') {
                        let key = k.trim();
                        let val = v.trim();
                        match key {
                            "out_time_us" | "out_time_ms" => {
                                // Note: FFmpeg's -progress writes microseconds under BOTH out_time_us and out_time_ms
                                if let Ok(us) = val.parse::<i64>() {
                                    if us >= 0 {
                                        cur_out_sec = us as f64 / 1_000_000.0;
                                        got_us_this_tick = true;
                                    }
                                }
                            }
                            "out_time" => {
                                if !got_us_this_tick {
                                    if let Some(s) = parse_progress_hms(val) {
                                        cur_out_sec = s;
                                    }
                                }
                            }
                            "speed" => {
                                if let Some(s) = parse_speed_x(val) {
                                    cur_speed_val = Some(s);
                                    cur_speed_str = format!("{:.1}x", s);
                                }
                            }
                            "progress" => {
                                got_us_this_tick = false;
                                let is_end = val == "end";
                                if is_end || last_emit.elapsed() >= Duration::from_millis(100) {
                                    last_emit = Instant::now();
                                    let step_pct = if is_end {
                                        1.0
                                    } else if duration_sec > 0.05 {
                                        (cur_out_sec / duration_sec).clamp(0.0, 0.995) as f32
                                    } else {
                                        0.0
                                    };
                                    let overall_pct = match pass {
                                        Some((1, 2)) => step_pct * 0.5,
                                        Some((2, 2)) => 0.5 + step_pct * 0.5,
                                        _ => step_pct,
                                    };
                                    let eta_sec = compute_eta(
                                        duration_sec,
                                        cur_out_sec,
                                        cur_speed_val,
                                        started_at.elapsed().as_secs_f64(),
                                        pass,
                                    );
                                    let _ = ev_tx.send(WorkerEvent::Progress {
                                        id: job_id,
                                        pct: overall_pct,
                                        speed: cur_speed_str.clone(),
                                        eta_sec,
                                        pass,
                                    });
                                    ctx.request_repaint();
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
    }

    let status = child.wait();
    ctrl.active_pid.store(0, Ordering::SeqCst);

    let stderr_log = stderr_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();

    let cancelled_batch = ctrl.cancel_batch.load(Ordering::SeqCst);
    let cancelled_item = ctrl.cancel_item_id.load(Ordering::SeqCst) == job_id;

    let (success, exit_desc) = match status {
        Ok(s) => (s.success(), format!("exit code {:?}", s.code())),
        Err(e) => (false, format!("wait error: {}", e)),
    };

    StepResult {
        success,
        cancelled_batch,
        cancelled_item,
        stderr_log,
        exit_desc,
    }
}

fn parse_progress_hms(val: &str) -> Option<f64> {
    let mut parts = val.split(':');
    let h: f64 = parts.next()?.parse().ok()?;
    let m: f64 = parts.next()?.parse().ok()?;
    let s: f64 = parts.next()?.parse().ok()?;
    if h >= 0.0 && m >= 0.0 && s >= 0.0 {
        Some(h * 3600.0 + m * 60.0 + s)
    } else {
        None
    }
}

fn parse_speed_x(val: &str) -> Option<f64> {
    let clean = val.trim().trim_end_matches('x');
    let v: f64 = clean.parse().ok()?;
    if v.is_finite() && v > 0.01 {
        Some(v)
    } else {
        None
    }
}

fn compute_eta(
    duration_sec: f64,
    cur_out_sec: f64,
    speed_x: Option<f64>,
    elapsed_sec: f64,
    pass: Option<(u8, u8)>,
) -> Option<f64> {
    if duration_sec <= 0.1 || cur_out_sec <= 0.05 {
        return None;
    }
    let rem_media = (duration_sec - cur_out_sec).max(0.0);
    let step_eta = if let Some(sp) = speed_x {
        rem_media / sp
    } else if elapsed_sec > 0.3 {
        let rate = cur_out_sec / elapsed_sec;
        if rate > 0.01 {
            rem_media / rate
        } else {
            return None;
        }
    } else {
        return None;
    };

    // During pass 1 of 2, estimate pass 2 conservatively as ~1.4x pass 1 duration
    let total_eta = match pass {
        Some((1, 2)) => {
            let full_p1 = if let Some(sp) = speed_x {
                duration_sec / sp
            } else {
                step_eta + elapsed_sec
            };
            step_eta + full_p1 * 1.4
        }
        _ => step_eta,
    };
    Some(total_eta.max(0.0))
}

fn extract_error_summary(stderr: &str, fallback: String) -> String {
    for line in stderr.lines().rev() {
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        let low = t.to_ascii_lowercase();
        if low.contains("error")
            || low.contains("failed")
            || low.contains("invalid")
            || low.contains("unknown encoder")
            || low.contains("cannot")
            || low.contains("no such")
            || low.contains("not found")
        {
            return truncate_chars(t, 96);
        }
    }
    stderr
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .map(|l| truncate_chars(l.trim(), 96))
        .unwrap_or(fallback)
}

fn truncate_chars(s: &str, max: usize) -> String {
    let mut out = String::new();
    for (i, ch) in s.chars().enumerate() {
        if i >= max {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_progress_values() {
        assert_eq!(parse_speed_x("2.41x"), Some(2.41));
        assert_eq!(parse_speed_x("N/A"), None);
        assert!((parse_progress_hms("00:01:12.500000").unwrap() - 72.5).abs() < 0.001);
        let eta = compute_eta(100.0, 50.0, Some(2.0), 25.0, None).unwrap();
        assert!((eta - 25.0).abs() < 0.01);
    }

    #[test]
    fn skipped_item_tracked_in_worker_control() {
        let ctrl = WorkerControl::new();
        assert!(!ctrl.is_skipped(42));
        ctrl.cancel_or_skip_item(42);
        assert!(ctrl.is_skipped(42));
    }
}
