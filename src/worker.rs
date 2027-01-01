use eframe::egui;
use std::collections::HashSet;
use std::io::{BufRead, BufReader};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::CloseHandle;
use windows_sys::Win32::System::Threading::{OpenProcess, TerminateProcess, PROCESS_TERMINATE};

use crate::config::AppConfig;
use crate::encoder::{
    build_encode_plan, cleanup_pass_logs, detect_encoders, AvailableEncoders, EncodePlan, ItemEdits,
};
use crate::probe::{generate_filmstrip, probe_media, FilmstripData, MediaInfo, ToolPaths};
use crate::win::CREATE_NO_WINDOW;

#[derive(Debug, Clone)]
pub struct OvershootRetrySpec {
    pub input_path: PathBuf,
    pub media: MediaInfo,
    pub cfg: AppConfig,
    pub encoders: AvailableEncoders,
    pub edits: ItemEdits,
}

#[derive(Debug, Clone)]
pub struct EncodeJob {
    pub id: u64,
    pub plan: EncodePlan,
    pub retry_spec: Option<OvershootRetrySpec>,
}

pub enum ProbeCmd {
    DetectAll { custom_ffmpeg_dir: Option<String> },
    ProbeFile { id: u64, path: PathBuf },
    GenerateFilmstrip { id: u64, path: PathBuf, duration_sec: f64 },
    Shutdown,
}

pub enum EncodeCmd {
    StartJob {
        ffmpeg_path: PathBuf,
        job: EncodeJob,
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
    FilmstripReady {
        id: u64,
        data: FilmstripData,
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
    SizeLimitExceeded {
        id: u64,
        out_size: u64,
        limit: u64,
        log: String,
    },
    Cancelled {
        id: u64,
        batch: bool,
    },
    Error {
        id: u64,
        summary: String,
        log: String,
    },
}

#[derive(Clone)]
pub struct WorkerControl {
    cancel_batch: Arc<AtomicBool>,
    cancel_item_id: Arc<AtomicU64>,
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

    pub fn cancel_item(&self, id: u64) {
        if self.active_job_id.load(Ordering::SeqCst) == id {
            self.cancel_item_id.store(id, Ordering::SeqCst);
            self.kill_active_process();
        }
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

#[derive(Clone)]
struct UiNotifier {
    ctx: egui::Context,
    visible: Arc<AtomicBool>,
    hwnd: isize,
}

impl UiNotifier {
    /// Prevents `eframe` `ControlFlow::Poll` 100% CPU core spin when `hwnd` is hidden:
    /// only calls `ctx.request_repaint()` while visible; uses a single `WM_PAINT` wake
    /// only for state transitions (batch advance/completion) while hidden.
    fn notify(&self, wake_if_hidden: bool) {
        if self.visible.load(Ordering::Relaxed) {
            self.ctx.request_repaint();
        } else if wake_if_hidden {
            crate::win::wake_hidden_hwnd(self.hwnd);
        }
    }
}

impl WorkerHandle {
    pub fn spawn(ctx: egui::Context, visible: Arc<AtomicBool>, hwnd: isize) -> Self {
        let (probe_tx, probe_rx) = mpsc::channel::<ProbeCmd>();
        let (encode_tx, encode_rx) = mpsc::channel::<EncodeCmd>();
        let (event_tx, event_rx) = mpsc::channel::<WorkerEvent>();
        let control = WorkerControl::new();
        let notifier = UiNotifier { ctx, visible, hwnd };

        // Thread 1: Tool discovery, GPU 1-frame probing, and file metadata probing
        {
            let ev_tx = event_tx.clone();
            let ui_p = notifier.clone();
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
                            ui_p.notify(false);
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
                            ui_p.notify(false);
                        }
                        ProbeCmd::GenerateFilmstrip {
                            id,
                            path,
                            duration_sec,
                        } => {
                            if let Some(ref ff) = cached_tools.ffmpeg {
                                if let Ok(data) = generate_filmstrip(ff, &path, duration_sec) {
                                    let _ = ev_tx.send(WorkerEvent::FilmstripReady { id, data });
                                    ui_p.notify(false);
                                }
                            }
                        }
                    }
                }
            });
        }

        // Thread 2: Single-job encoding executor (UI dispatches next item on completion
        // so queued items below remain live-editable while active item encodes)
        {
            let ev_tx = event_tx;
            let ui_e = notifier;
            let ctrl = control.clone();
            std::thread::spawn(move || {
                while let Ok(cmd) = encode_rx.recv() {
                    match cmd {
                        EncodeCmd::Shutdown => break,
                        EncodeCmd::StartJob { ffmpeg_path, job } => {
                            ctrl.cancel_batch.store(false, Ordering::SeqCst);
                            ctrl.cancel_item_id.store(0, Ordering::SeqCst);
                            ctrl.encoding_active.store(true, Ordering::SeqCst);

                            let _ = run_encode_job(&ffmpeg_path, &job, &ctrl, &ev_tx, &ui_e);

                            ctrl.active_job_id.store(0, Ordering::SeqCst);
                            ctrl.active_pid.store(0, Ordering::SeqCst);
                            ctrl.encoding_active.store(false, Ordering::SeqCst);
                            ui_e.notify(true);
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

fn execute_plan_passes(
    ffmpeg: &Path,
    job_id: u64,
    plan: &EncodePlan,
    ctrl: &WorkerControl,
    ev_tx: &Sender<WorkerEvent>,
    ui: &UiNotifier,
    combined_log: &mut String,
) -> Result<u64, JobOutcome> {
    if let Ok(mut g) = ctrl.active_pass_prefix.lock() {
        *g = plan.pass_log_prefix.clone();
    }

    // Pass 1 (only for CPU 2-pass)
    if let Some(ref p1_args) = plan.pass1_args {
        let res = run_ffmpeg_step(
            ffmpeg,
            p1_args,
            job_id,
            plan.effective_duration_sec,
            Some((1, 2)),
            ctrl,
            ev_tx,
            ui,
        );
        combined_log.push_str(&format!("=== PASS 1/2 ===\n{}\n", res.stderr_log));
        if res.cancelled_batch || res.cancelled_item {
            cleanup_after_cancel(&plan.output_path, plan.pass_log_prefix.as_deref(), ctrl);
            let _ = ev_tx.send(WorkerEvent::Cancelled {
                id: job_id,
                batch: res.cancelled_batch,
            });
            ui.notify(true);
            return Err(if res.cancelled_batch {
                JobOutcome::CancelledBatch
            } else {
                JobOutcome::CancelledItem
            });
        }
        if !res.success {
            cleanup_after_cancel(&plan.output_path, plan.pass_log_prefix.as_deref(), ctrl);
            let summary = extract_error_summary(&res.stderr_log, res.exit_desc);
            let _ = ev_tx.send(WorkerEvent::Error {
                id: job_id,
                summary,
                log: combined_log.clone(),
            });
            ui.notify(true);
            return Err(JobOutcome::Error);
        }
    }

    // Pass 2 or Single Pass
    let pass_tag = if plan.is_two_pass {
        Some((2, 2))
    } else {
        None
    };
    let res = run_ffmpeg_step(
        ffmpeg,
        &plan.final_args,
        job_id,
        plan.effective_duration_sec,
        pass_tag,
        ctrl,
        ev_tx,
        ui,
    );
    if plan.is_two_pass {
        combined_log.push_str(&format!("=== PASS 2/2 ===\n{}", res.stderr_log));
    } else {
        combined_log.push_str(&res.stderr_log);
    }

    // Always clean up 2-pass temp logs
    if let Some(ref prefix) = plan.pass_log_prefix {
        cleanup_pass_logs(prefix);
    }
    if let Ok(mut g) = ctrl.active_pass_prefix.lock() {
        *g = None;
    }

    if res.cancelled_batch || res.cancelled_item {
        cleanup_after_cancel(&plan.output_path, None, ctrl);
        let _ = ev_tx.send(WorkerEvent::Cancelled {
            id: job_id,
            batch: res.cancelled_batch,
        });
        ui.notify(true);
        return Err(if res.cancelled_batch {
            JobOutcome::CancelledBatch
        } else {
            JobOutcome::CancelledItem
        });
    }

    if !res.success {
        cleanup_after_cancel(&plan.output_path, None, ctrl);
        let summary = extract_error_summary(&res.stderr_log, res.exit_desc);
        let _ = ev_tx.send(WorkerEvent::Error {
            id: job_id,
            summary,
            log: combined_log.clone(),
        });
        ui.notify(true);
        return Err(JobOutcome::Error);
    }

    let out_size = std::fs::metadata(&plan.output_path)
        .map(|m| m.len())
        .unwrap_or(0);
    if out_size == 0 {
        cleanup_after_cancel(&plan.output_path, None, ctrl);
        let _ = ev_tx.send(WorkerEvent::Error {
            id: job_id,
            summary: "FFmpeg produced an empty output file".to_string(),
            log: combined_log.clone(),
        });
        ui.notify(true);
        return Err(JobOutcome::Error);
    }

    Ok(out_size)
}

fn run_encode_job(
    ffmpeg: &Path,
    job: &EncodeJob,
    ctrl: &WorkerControl,
    ev_tx: &Sender<WorkerEvent>,
    ui: &UiNotifier,
) -> JobOutcome {
    run_encode_job_with(ffmpeg, job, ctrl, ev_tx, ui, execute_plan_passes)
}

fn run_encode_job_with(
    ffmpeg: &Path,
    job: &EncodeJob,
    ctrl: &WorkerControl,
    ev_tx: &Sender<WorkerEvent>,
    ui: &UiNotifier,
    execute: impl Fn(&Path, u64, &EncodePlan, &WorkerControl, &Sender<WorkerEvent>, &UiNotifier, &mut String) -> Result<u64, JobOutcome>,
) -> JobOutcome {
    ctrl.active_job_id.store(job.id, Ordering::SeqCst);

    // FFmpeg must never write the intended destination directly. Even the
    // first pass may fail while an older successful export is still there.
    let mut staged = match stage_output(&job.plan) {
        Ok(plan) => plan,
        Err(e) => {
            let _ = ev_tx.send(WorkerEvent::Error {
                id: job.id, summary: format!("Cannot prepare temporary output: {}", e), log: String::new(),
            });
            ui.notify(true);
            return JobOutcome::Error;
        }
    };
    if let Ok(mut g) = ctrl.active_output.lock() {
        *g = Some(staged.output_path.clone());
    }

    let _ = ev_tx.send(WorkerEvent::Started {
        id: job.id,
        output_path: job.plan.output_path.clone(),
    });
    ui.notify(false);

    let mut combined_log = String::new();
    let mut out_size = match execute(
        ffmpeg,
        job.id,
        &staged,
        ctrl,
        ev_tx,
        ui,
        &mut combined_log,
    ) {
        Ok(sz) => sz,
        Err(outcome) => return outcome,
    };

    // Automatic 1-shot overshoot retry when Target Size output slightly exceeds limit (e.g. NVENC VBR burst)
    if let (Some(limit), Some(planned_vbps), Some(ref spec)) = (
        job.plan.target_bytes_limit,
        job.plan.planned_video_bps,
        &job.retry_spec,
    ) {
        if out_size > limit && planned_vbps > 110_000 {
            let scale = (limit as f64 / out_size as f64) * 0.94;
            let retry_vbps = ((planned_vbps as f64 * scale) as u64).max(100_000);
            if retry_vbps < planned_vbps {
                combined_log.push_str(&format!(
                    "\n=== OVERSHOOT RETRY ({} > {} B, bitrate {} -> {} bps) ===\n",
                    out_size, limit, planned_vbps, retry_vbps
                ));
                let _ = ev_tx.send(WorkerEvent::Progress {
                    id: job.id,
                    pct: 0.0,
                    speed: "RETRY".to_string(),
                    eta_sec: None,
                    pass: None,
                });
                ui.notify(false);

                let mut dummy_reserved = HashSet::new();
                let retry_plan = build_encode_plan(
                    job.id.wrapping_add(1_000_000),
                    &spec.input_path,
                    &spec.media,
                    &spec.cfg,
                    &spec.encoders,
                    &spec.edits,
                    Some(retry_vbps),
                    Some(staged.output_path.clone()),
                    &mut dummy_reserved,
                );
                match execute(
                    ffmpeg,
                    job.id,
                    &retry_plan,
                    ctrl,
                    ev_tx,
                    ui,
                    &mut combined_log,
                ) {
                    Ok(retry_sz) => { out_size = retry_sz; staged = retry_plan; },
                    Err(outcome) => return outcome,
                }
            }
        }
    }

    // Do not publish or auto-copy an oversized file as a successful job.
    if let Err(limit) = validate_output_size(out_size, job.plan.target_bytes_limit) {
        cleanup_after_cancel(&staged.output_path, None, ctrl);
        combined_log.push_str(&format!("\nTarget size not reached: {} bytes, limit {} bytes.", out_size, limit));
        let _ = ev_tx.send(WorkerEvent::SizeLimitExceeded { id: job.id, out_size, limit, log: combined_log });
        ui.notify(true);
        return JobOutcome::Error;
    }

    // Serialize the publication with emergency cleanup, and test cancellation
    // again at the commit boundary (after the encoder has exited).
    let publish = {
        let mut active = ctrl.active_output.lock().unwrap_or_else(|e| e.into_inner());
        let cancelled_batch = ctrl.cancel_batch.load(Ordering::SeqCst);
        let cancelled_item = ctrl.cancel_item_id.load(Ordering::SeqCst) == job.id;
        let result = if cancelled_batch || cancelled_item {
            Err((cancelled_batch, None))
        } else {
            publish_staged(&staged.output_path, &job.plan.output_path, job.plan.overwrite_existing)
                .map_err(|e| (false, Some(format!("Cannot publish output: {}", e))))
        };
        *active = None;
        result
    };
    if let Err((batch, error)) = publish {
        remove_file_with_retry(&staged.output_path);
        if let Some(summary) = error {
            let _ = ev_tx.send(WorkerEvent::Error { id: job.id, summary, log: combined_log });
            ui.notify(true);
            return JobOutcome::Error;
        }
        let _ = ev_tx.send(WorkerEvent::Cancelled { id: job.id, batch });
        ui.notify(true);
        return if batch { JobOutcome::CancelledBatch } else { JobOutcome::CancelledItem };
    }
    let _ = ev_tx.send(WorkerEvent::Done {
        id: job.id,
        output_path: job.plan.output_path.clone(),
        out_size,
        log: combined_log,
    });
    ui.notify(true);
    JobOutcome::Done
}


fn stage_output(plan: &EncodePlan) -> std::io::Result<EncodePlan> {
    static NONCE: AtomicU64 = AtomicU64::new(0);
    let dir = plan.output_path.parent().filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(dir)?;
    for _ in 0..100 {
        let nonce = NONCE.fetch_add(1, Ordering::Relaxed);
        let path = dir.join(format!(".monopress-{}-{}.tmp.mp4", std::process::id(), nonce));
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(_) => {
                let mut staged = plan.clone();
                staged.output_path = path.clone();
                let Some(arg) = staged.final_args.last_mut() else {
                    remove_file_with_retry(&path);
                    return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "missing final output argument"));
                };
                *arg = path.to_string_lossy().into_owned();
                return Ok(staged);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::new(std::io::ErrorKind::AlreadyExists, "could not reserve a temporary output"))
}

fn validate_output_size(size: u64, limit: Option<u64>) -> Result<(), u64> {
    if let Some(limit) = limit.filter(|limit| size > *limit) {
        return Err(limit);
    }
    Ok(())
}

fn publish_staged(from: &Path, to: &Path, overwrite: bool) -> std::io::Result<()> {
    // Same-directory rename: fully written video is published atomically.
    // The std Windows rename replaces existing files, even when overwrite is off.
    if overwrite {
        return std::fs::rename(from, to);
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn MoveFileExW(existing: *const u16, new: *const u16, flags: u32) -> i32;
    }
    let from: Vec<u16> = from.as_os_str().encode_wide().chain(Some(0)).collect();
    let to: Vec<u16> = to.as_os_str().encode_wide().chain(Some(0)).collect();
    if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), 0) } != 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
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
    ui: &UiNotifier,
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

    // Bind FFmpeg to a KILL_ON_JOB_CLOSE Job Object so an unexpected monopress crash
    // or Task Manager kill can never leave orphaned ffmpeg.exe encoders running.
    let _child_job = mono_core::win::ChildProcessJob::new();
    if let Some(ref job) = _child_job {
        job.assign_pid(child.id());
    }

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
                                    ui.notify(false);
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

    // Explicitly supplied synthetic replay; CPU only and no real capture.
    #[test]
    #[ignore]
    fn gallery_fixture_cpu_encode_preserves_source() {
        let ffmpeg = PathBuf::from(std::env::var_os("MONO_GALLERY_FFMPEG").unwrap());
        let src = PathBuf::from(std::env::var_os("MONO_GALLERY_FIXTURE").unwrap());
        let original = std::fs::read(&src).unwrap();
        let tools = ToolPaths { ffmpeg: Some(ffmpeg.clone()), ffprobe: None };
        let media = probe_media(&tools, &src).unwrap();
        let dir = std::env::temp_dir().join(format!("monopress_gallery_output_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut cfg = AppConfig::default();
        cfg.use_gpu = false; cfg.two_pass = true; cfg.target_mb = 1.0;
        cfg.audio = crate::config::AudioOption::Mute;
        cfg.custom_output_dir = Some(dir.to_string_lossy().into_owned());
        let enc = AvailableEncoders { h264_cpu: true, ..Default::default() };
        let edits = ItemEdits::default();
        let plan = build_encode_plan(990, &src, &media, &cfg, &enc, &edits, None, None, &mut HashSet::new());
        let dest = plan.output_path.clone();
        let retry = OvershootRetrySpec { input_path: src.clone(), media, cfg, encoders: enc, edits };
        let job = EncodeJob { id: 990, plan, retry_spec: Some(retry) };
        let (tx, rx) = mpsc::channel();
        let ui = UiNotifier { ctx: egui::Context::default(), visible: Arc::new(AtomicBool::new(true)), hwnd: 0 };
        let result = run_encode_job(&ffmpeg, &job, &WorkerControl::new(), &tx, &ui);
        assert!(matches!(result, JobOutcome::Done));
        assert!(rx.try_iter().any(|e| matches!(e, WorkerEvent::Done { .. })));
        assert_eq!(std::fs::read(&src).unwrap(), original);
        let size = std::fs::metadata(&dest).unwrap().len();
        assert!(size > 0 && size <= 1024 * 1024);
        std::fs::remove_file(dest).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }


    fn review_plan(path: PathBuf, overwrite_existing: bool) -> EncodePlan {
        EncodePlan {
            final_args: vec![path.to_string_lossy().into_owned()],
            output_path: path,
            overwrite_existing,
            effective_duration_sec: 1.0,
            target_bytes_limit: Some(10),
            planned_video_bps: Some(100_000),
            is_two_pass: true,
            pass1_args: Some(vec![]),
            pass_log_prefix: None,
        }
    }

    #[test]
    fn failed_first_pass_keeps_previous_export() {
        let dir = std::env::temp_dir().join(format!("monopress_previous_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let out = dir.join("old.mp4");
        std::fs::write(&out, b"old export").unwrap();
        let (tx, rx) = mpsc::channel();
        let job = EncodeJob { id: 987, plan: review_plan(out.clone(), true), retry_spec: None };
        let ui = UiNotifier { ctx: egui::Context::default(), visible: Arc::new(AtomicBool::new(true)), hwnd: 0 };
        let result = run_encode_job(&dir.join("nonexistent-encoder.exe"), &job, &WorkerControl::new(), &tx, &ui);
        assert!(matches!(result, JobOutcome::Error));
        assert!(rx.try_iter().any(|e| matches!(e, WorkerEvent::Error { .. })));
        assert_eq!(std::fs::read(&out).unwrap(), b"old export");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_file(out).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }


    #[test]
    fn oversized_job_does_not_report_done_or_replace_previous_export() {
        let dir = std::env::temp_dir().join(format!("monopress_overshoot_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let out = dir.join("old.mp4");
        std::fs::write(&out, b"old export").unwrap();
        let job = EncodeJob { id: 988, plan: review_plan(out.clone(), true), retry_spec: None };
        let (tx, rx) = mpsc::channel();
        let ui = UiNotifier { ctx: egui::Context::default(), visible: Arc::new(AtomicBool::new(true)), hwnd: 0 };
        let result = run_encode_job_with(
            Path::new("unused"), &job, &WorkerControl::new(), &tx, &ui,
            |_, _, plan, _, _, _, _| {
                assert_ne!(plan.output_path, out);
                std::fs::write(&plan.output_path, [0u8; 20]).unwrap();
                Ok(20)
            },
        );
        assert!(matches!(result, JobOutcome::Error));
        let events: Vec<_> = rx.try_iter().collect();
        assert!(events.iter().any(|e| matches!(e, WorkerEvent::SizeLimitExceeded { out_size: 20, limit: 10, .. })));
        assert!(!events.iter().any(|e| matches!(e, WorkerEvent::Done { .. })));
        assert_eq!(std::fs::read(&out).unwrap(), b"old export");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_file(out).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }


    #[test]
    fn cancellation_before_publication_preserves_previous_export() {
        let dir = std::env::temp_dir().join(format!("monopress_cancel_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let out = dir.join("old.mp4");
        std::fs::write(&out, b"old export").unwrap();
        let job = EncodeJob { id: 989, plan: review_plan(out.clone(), true), retry_spec: None };
        let (tx, rx) = mpsc::channel();
        let ui = UiNotifier { ctx: egui::Context::default(), visible: Arc::new(AtomicBool::new(true)), hwnd: 0 };
        let result = run_encode_job_with(
            Path::new("unused"), &job, &WorkerControl::new(), &tx, &ui,
            |_, _, plan, ctrl, _, _, _| {
                std::fs::write(&plan.output_path, b"new").unwrap();
                ctrl.cancel_batch.store(true, Ordering::SeqCst);
                Ok(3)
            },
        );
        assert!(matches!(result, JobOutcome::CancelledBatch));
        assert!(rx.try_iter().any(|e| matches!(e, WorkerEvent::Cancelled { batch: true, .. })));
        assert_eq!(std::fs::read(&out).unwrap(), b"old export");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_file(out).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn staged_publication_checks_size_and_no_overwrite() {
        let dir = std::env::temp_dir().join(format!("monopress_publish_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("video.mp4");
        std::fs::write(&dest, b"old").unwrap();
        let staged = stage_output(&review_plan(dest.clone(), false)).unwrap();
        std::fs::write(&staged.output_path, b"new").unwrap();
        assert!(validate_output_size(20, Some(10)).is_err());
        assert!(validate_output_size(10, Some(10)).is_ok());
        assert!(validate_output_size(99, None).is_ok());
        assert!(publish_staged(&staged.output_path, &dest, false).is_err());
        assert_eq!(std::fs::read(&dest).unwrap(), b"old");
        publish_staged(&staged.output_path, &dest, true).unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"new");
        std::fs::remove_file(dest).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }


    #[test]
    fn parses_progress_values() {
        assert_eq!(parse_speed_x("2.41x"), Some(2.41));
        assert_eq!(parse_speed_x("N/A"), None);
        assert!((parse_progress_hms("00:01:12.500000").unwrap() - 72.5).abs() < 0.001);
        let eta = compute_eta(100.0, 50.0, Some(2.0), 25.0, None).unwrap();
        assert!((eta - 25.0).abs() < 0.01);
    }
}
