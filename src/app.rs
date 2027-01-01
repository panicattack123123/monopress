use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Align, Align2, Color32, ColorImage, FontFamily, FontId, Frame, Id, Key, Layout, Margin,
    Pos2, Rect, RichText, Rounding, ScrollArea, Sense, Stroke, TextureHandle, TextureOptions, Vec2,
    ViewportCommand,
};
use mono_core::theme::{active_tokens, font_mono_medium, handle_frameless_resize, ThemeSync};
use mono_core::updater::UpdaterHandle;
use mono_core::widgets::{
    mini_tag, mono_card, toast_overlay, update_badge_interactive, update_modal_overlay,
};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

use crate::config::{
    AppConfig, AudioOption, FpsOption, OutputSuffix, ScaleOption, SpeedPreset, MAX_TARGET_MB,
    MIN_TARGET_MB,
};
use crate::encoder::{
    build_encode_plan, estimate_encode, AvailableEncoders, ItemEdits, MIN_TRIM_DURATION_SEC,
};
use crate::probe::{
    format_bytes, format_duration, format_timecode, parse_timecode, MediaInfo, ToolPaths,
};
use crate::tray::{AppTray, TrayAction};
use crate::win::{
    apply_dwm_style_for_theme, collect_video_files, copy_file_to_clipboard, drain_ipc_paths,
    hide_hwnd, hide_window_and_restore_focus, is_autostart_enabled, is_context_menu_enabled,
    is_window_visible, open_folder, open_in_explorer, park_hwnd_offscreen, pick_folder,
    pick_video_files, position_hwnd_on_cursor_monitor, set_autostart, set_context_menu,
    should_hide_child_tray, show_window_fullscreen_aware, wake_hidden_hwnd, MonitorTarget,
    RevealOptions, SingleInstanceGuard, WindowAnchor,
};
use crate::worker::{
    EncodeCmd, EncodeJob, OvershootRetrySpec, ProbeCmd, WorkerEvent, WorkerHandle,
};

const GITHUB_REPO: &str = "panicattack123123/monopress";

#[derive(Debug, Clone)]
enum ItemStatus {
    Probing,
    ProbeFailed(String),
    Queued,
    Encoding {
        pct: f32,
        speed: String,
        eta_sec: Option<f64>,
        pass: Option<(u8, u8)>,
    },
    Done {
        out_size: u64,
    },
    Cancelled,
    Error {
        summary: String,
    },
}

struct QueueItem {
    id: u64,
    input_path: PathBuf,
    display_name: String,
    file_size: u64,
    media: Option<MediaInfo>,
    status: ItemStatus,
    output_path: Option<PathBuf>,
    log: Option<String>,
    show_log: bool,
    edits: ItemEdits,
    trim_expanded: bool,
    trim_start_text: String,
    trim_end_text: String,
    filmstrip_requested: bool,
    filmstrip_tex: Option<TextureHandle>,
}

impl QueueItem {
    fn is_ready_to_compress(&self) -> bool {
        self.media.is_some()
            && matches!(
                self.status,
                ItemStatus::Queued | ItemStatus::Cancelled | ItemStatus::Error { .. }
            )
    }

    fn is_done(&self) -> bool {
        matches!(self.status, ItemStatus::Done { .. })
    }

    fn is_encoding(&self) -> bool {
        matches!(self.status, ItemStatus::Encoding { .. })
    }

    fn total_duration(&self) -> f64 {
        self.media.as_ref().map(|m| m.duration_sec).unwrap_or(0.0)
    }

    fn can_trim(&self) -> bool {
        self.total_duration() >= MIN_TRIM_DURATION_SEC
    }

    fn sync_trim_texts(&mut self) {
        let total = self.total_duration();
        let show_h = total >= 3600.0;
        let start = self.edits.trim_start.unwrap_or(0.0).clamp(0.0, total);
        let end = self.edits.trim_end.unwrap_or(total).clamp(start, total);
        self.trim_start_text = format_timecode(start, show_h);
        self.trim_end_text = format_timecode(end, show_h);
    }

    fn on_edited(&mut self) {
        if matches!(self.status, ItemStatus::Done { .. }) {
            self.status = ItemStatus::Queued;
            self.output_path = None;
        }
    }
}


fn canonical_queue_key(path: &std::path::Path) -> String {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf()).to_string_lossy().to_lowercase()
}
fn next_batch_index(queue: &[QueueItem], approved: &HashSet<u64>) -> Option<usize> {
    queue.iter().position(|item| approved.contains(&item.id) && item.media.is_some() && matches!(item.status, ItemStatus::Queued))
}

enum InstanceSignal {
    WakeAndDrainIpc,
}

pub struct MonopressApp {
    config: AppConfig,
    gallery_test: bool,
    gallery_test_snapshot: String,
    target_mb_text: String,
    tools: ToolPaths,
    encoders: AvailableEncoders,
    worker: WorkerHandle,
    queue: Vec<QueueItem>,
    next_item_id: u64,

    batch_active: bool,
    batch_completed: usize,
    batch_failed: usize,
    batch_reserved_outputs: HashSet<String>,
    batch_item_ids: HashSet<u64>,

    show_settings: bool,
    autostart_cached: bool,
    context_menu_cached: bool,
    status_toast: Option<(String, Instant)>,

    _instance_guard: Arc<SingleInstanceGuard>,
    _shutdown_listener: Option<mono_core::win::GracefulShutdownListener>,
    _tray_sync_watcher: Option<mono_core::win::ChildTraySyncWatcher>,
    tray_sync_dirty: Arc<AtomicBool>,
    shutdown_requested: Arc<AtomicBool>,
    instance_rx: Receiver<InstanceSignal>,
    tray: Option<AppTray>,
    updater: UpdaterHandle,
    theme: ThemeSync,
    visible_flag: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,
    check_updates_flag: Arc<AtomicBool>,

    hwnd: isize,
    dwm_applied: bool,
    startup_stage: u8,
    hide_after_first_frame: bool,
    was_visible: bool,
    pending_reveal: bool,
    reveal_queued_this_frame: bool,
    repaint_burst: u8,
    prev_fg_hwnd: isize,
    temp_topmost: bool,
    force_quit: bool,
    manual_update_state: u8,
    last_tray_check: Instant,
}

impl MonopressApp {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        config: AppConfig,
        instance_guard: SingleInstanceGuard,
        initial_paths: Vec<PathBuf>,
        start_minimized: bool,
        gallery_test: bool,
    ) -> Self {
        let theme = ThemeSync::load_and_apply(&cc.egui_ctx);

        let hwnd = cc
            .window_handle()
            .ok()
            .and_then(|h| match h.as_raw() {
                RawWindowHandle::Win32(w) => Some(w.hwnd.get()),
                _ => None,
            })
            .unwrap_or(0);

        if start_minimized {
            park_hwnd_offscreen(hwnd);
        } else {
            position_hwnd_on_cursor_monitor(hwnd);
            apply_dwm_style_for_theme(hwnd, theme.tokens.is_dark, theme.tokens.border_colorref());
        }

        let visible_flag = Arc::new(AtomicBool::new(!start_minimized));
        let stop_flag = Arc::new(AtomicBool::new(false));
        let check_updates_flag = Arc::new(AtomicBool::new(config.check_updates));

        let worker = WorkerHandle::spawn(cc.egui_ctx.clone(), visible_flag.clone(), hwnd);
        let _ = worker.probe_tx.send(ProbeCmd::DetectAll {
            custom_ffmpeg_dir: config.custom_ffmpeg_dir.clone(),
        });

        let initial_hide_tray = gallery_test || should_hide_child_tray();
        let tray = if initial_hide_tray {
            None
        } else {
            AppTray::new(cc.egui_ctx.clone(), visible_flag.clone(), hwnd, config.lang).ok()
        };
        let tray_sync_dirty = Arc::new(AtomicBool::new(false));
        let _tray_sync_watcher = if gallery_test { None } else { mono_core::win::ChildTraySyncWatcher::spawn(initial_hide_tray, {
            let dirty = tray_sync_dirty.clone();
            let ctx_t = cc.egui_ctx.clone();
            move |_hide| {
                dirty.store(true, Ordering::SeqCst);
                wake_hidden_hwnd(hwnd);
                ctx_t.request_repaint();
            }
        }) };

        let updater = if gallery_test { UpdaterHandle::disabled(GITHUB_REPO, env!("CARGO_PKG_VERSION")) } else {
            let en = check_updates_flag.clone();
            let stop = stop_flag.clone();
            let vis = visible_flag.clone();
            let ctx_u = cc.egui_ctx.clone();
            UpdaterHandle::spawn(
                GITHUB_REPO,
                env!("CARGO_PKG_VERSION"),
                move || en.load(Ordering::Relaxed),
                move || stop.load(Ordering::Relaxed),
                move || {
                    if vis.load(Ordering::Relaxed) {
                        ctx_u.request_repaint();
                    }
                },
            )
        };

        let guard = Arc::new(instance_guard);
        let (inst_tx, instance_rx) = mpsc::channel::<InstanceSignal>();
        {
            let g = guard.clone();
            let stop = stop_flag.clone();
            let vis = visible_flag.clone();
            let ctx_i = cc.egui_ctx.clone();
            std::thread::spawn(move || {
                while g.wait_show_until_stopped() {
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    vis.store(true, Ordering::Relaxed);
                    let _ = inst_tx.send(InstanceSignal::WakeAndDrainIpc);
                    wake_hidden_hwnd(hwnd);
                    ctx_i.request_repaint();
                }
            });
        }

        let target_mb_text = format_mb_input(config.target_mb);
        let autostart_cached = !gallery_test && is_autostart_enabled();
        let context_menu_cached = !gallery_test && is_context_menu_enabled();

        let shutdown_requested = Arc::new(AtomicBool::new(false));
        let _shutdown_listener = if gallery_test { None } else { mono_core::win::GracefulShutdownListener::spawn({
            let flag = shutdown_requested.clone();
            let ctx_s = cc.egui_ctx.clone();
            move || {
                flag.store(true, Ordering::SeqCst);
                wake_hidden_hwnd(hwnd);
                ctx_s.request_repaint();
            }
        }) };

        let mut app = Self {
            config,
            gallery_test,
            gallery_test_snapshot: String::new(),
            target_mb_text,
            tools: ToolPaths::default(),
            encoders: AvailableEncoders::default(),
            worker,
            queue: Vec::new(),
            next_item_id: 1,
            batch_active: false,
            batch_completed: 0,
            batch_failed: 0,
            batch_reserved_outputs: HashSet::new(),
            batch_item_ids: HashSet::new(),
            show_settings: false,
            autostart_cached,
            context_menu_cached,
            status_toast: None,
            _instance_guard: guard,
            _shutdown_listener,
            _tray_sync_watcher,
            tray_sync_dirty,
            shutdown_requested,
            instance_rx,
            tray,
            updater,
            theme,
            visible_flag,
            stop_flag,
            check_updates_flag,
            hwnd,
            dwm_applied: !start_minimized,
            startup_stage: 0,
            hide_after_first_frame: start_minimized,
            was_visible: !start_minimized,
            pending_reveal: false,
            reveal_queued_this_frame: false,
            repaint_burst: 2,
            prev_fg_hwnd: 0,
            temp_topmost: false,
            force_quit: false,
            manual_update_state: 0,
            last_tray_check: Instant::now(),
        };

        if !initial_paths.is_empty() {
            app.enqueue_paths(&initial_paths);
        }
        let ipc_paths = drain_ipc_paths();
        if !ipc_paths.is_empty() {
            app.enqueue_paths(&ipc_paths);
        }

        app
    }

    fn sync_target_mb_text(&mut self) {
        self.target_mb_text = format_mb_input(self.config.target_mb);
    }

    fn show_toast(&mut self, msg: impl Into<String>) {
        self.status_toast = Some((msg.into(), Instant::now()));
    }

    fn save_config(&self) {
        self.config.save();
    }

    fn write_fixture_snapshot(&mut self) {
        if !self.gallery_test { return; }
        let Some(root) = crate::win::gallery_test_root() else { return; };
        let entries: Vec<_> = self.queue.iter().map(|item| serde_json::json!({
            "path": item.input_path.to_string_lossy(),
            "status": format!("{:?}", item.status),
            "duration": item.media.as_ref().map(|m| m.duration_sec)
        })).collect();
        let data = serde_json::json!({
            "pid": std::process::id(), "batch_active": self.batch_active, "queue": entries
        }).to_string();
        if self.gallery_test_snapshot != data {
            if mono_core::win::atomic_write(&root.join("queue-test.json"), data.as_bytes()).is_ok() {
                self.gallery_test_snapshot = data;
            }
        }
    }

    fn enqueue_paths(&mut self, raw_paths: &[PathBuf]) -> usize {
        let safe_paths;
        let raw_paths = if let Some(root) = crate::win::gallery_test_root() {
            let clips = root.join("clips").canonicalize().unwrap_or_else(|_| root.join("clips"));
            safe_paths = raw_paths.iter().filter_map(|p| p.canonicalize().ok())
                .filter(|p| p.is_file() && p.starts_with(&clips)).collect::<Vec<_>>();
            &safe_paths
        } else { raw_paths };
        let files = collect_video_files(raw_paths);
        let mut existing: HashSet<String> = self
            .queue
            .iter()
            .map(|item| canonical_queue_key(&item.input_path))
            .collect();

        let mut added = 0usize;
        for path in files {
            let path = std::fs::canonicalize(&path).unwrap_or(path);
            let key = canonical_queue_key(&path);
            if !existing.insert(key) {
                continue;
            }
            let display_name = path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("video")
                .to_string();
            let file_size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            let id = self.next_item_id;
            self.next_item_id += 1;

            self.queue.push(QueueItem {
                id,
                input_path: path.clone(),
                display_name,
                file_size,
                media: None,
                status: ItemStatus::Probing,
                output_path: None,
                log: None,
                show_log: false,
                edits: ItemEdits::default(),
                trim_expanded: false,
                trim_start_text: "00:00".to_string(),
                trim_end_text: "00:00".to_string(),
                filmstrip_requested: false,
                filmstrip_tex: None,
            });
            let _ = self.worker.probe_tx.send(ProbeCmd::ProbeFile { id, path });
            added += 1;
        }
        added
    }

    fn start_compression(&mut self) {
        if self.tools.ffmpeg.is_none() {
            let msg = self
                .config
                .lang
                .pick("FFmpeg не найден", "FFmpeg not found")
                .to_string();
            self.show_toast(msg);
            return;
        }

        self.batch_item_ids.clear();
        let mut any_ready = false;
        for item in &mut self.queue {
            if item.is_ready_to_compress() {
                item.status = ItemStatus::Queued;
                item.log = None;
                item.show_log = false;
                self.batch_item_ids.insert(item.id);
                any_ready = true;
            }
        }
        if !any_ready {
            return;
        }

        self.batch_active = true;
        self.batch_completed = 0;
        self.batch_failed = 0;
        self.batch_reserved_outputs.clear();
        self.dispatch_next_job();
    }

    fn dispatch_next_job(&mut self) {
        if !self.batch_active {
            return;
        }
        let Some(ffmpeg_path) = self.tools.ffmpeg.clone() else {
            self.finish_batch(false);
            return;
        };

        let next_idx = next_batch_index(&self.queue, &self.batch_item_ids);

        let Some(idx) = next_idx else {
            self.finish_batch(false);
            return;
        };

        let item = &mut self.queue[idx];
        self.batch_item_ids.remove(&item.id);
        let media = item.media.clone().unwrap();
        let plan = build_encode_plan(
            item.id,
            &item.input_path,
            &media,
            &self.config,
            &self.encoders,
            &item.edits,
            None,
            None,
            &mut self.batch_reserved_outputs,
        );
        let retry_spec = plan.target_bytes_limit.map(|_| OvershootRetrySpec {
            input_path: item.input_path.clone(),
            media,
            cfg: self.config.clone(),
            encoders: self.encoders.clone(),
            edits: item.edits.clone(),
        });

        item.trim_expanded = false;
        item.output_path = Some(plan.output_path.clone());
        item.status = ItemStatus::Encoding {
            pct: 0.0,
            speed: String::new(),
            eta_sec: None,
            pass: None,
        };

        let job = EncodeJob {
            id: item.id,
            plan,
            retry_spec,
        };
        let _ = self
            .worker
            .encode_tx
            .send(EncodeCmd::StartJob { ffmpeg_path, job });
    }

    fn finish_batch(&mut self, cancelled: bool) {
        self.batch_active = false;
        self.batch_item_ids.clear();
        self.batch_reserved_outputs.clear();
        let lang = self.config.lang;
        if let Some(ref tray) = self.tray {
            tray.set_tooltip(lang.pick(
                "mono.press — сжатие видео",
                "mono.press — video compressor",
            ));
        }
        if cancelled {
            self.show_toast(lang.pick("Сжатие отменено", "Compression cancelled"));
        } else if self.batch_completed > 1 && self.batch_failed == 0 {
            let msg = if lang == crate::i18n::Lang::Ru {
                format!("Готово: {} файлов", self.batch_completed)
            } else {
                format!("Done: {} files", self.batch_completed)
            };
            self.show_toast(msg);
        }
    }

    fn reveal_now(&mut self, ctx: &egui::Context) {
        self.theme.sync_now(ctx, self.hwnd);
        let out = show_window_fullscreen_aware(
            self.hwnd,
            RevealOptions {
                width_logical: 460.0,
                height_logical: 620.0,
                anchor: WindowAnchor::Center,
                monitor: MonitorTarget::Cursor,
                always_topmost: false,
                toolwindow: false,
            },
        );
        if out.prev_fg_hwnd != 0 {
            self.prev_fg_hwnd = out.prev_fg_hwnd;
        }
        self.temp_topmost = out.topmost_applied;
        apply_dwm_style_for_theme(
            self.hwnd,
            self.theme.tokens.is_dark,
            self.theme.tokens.border_colorref(),
        );
        self.dwm_applied = true;
    }

    fn set_visible(&mut self, ctx: &egui::Context, show: bool) {
        self.visible_flag.store(show, Ordering::Relaxed);
        if show {
            self.theme.sync_now(ctx, self.hwnd);
            if !self.was_visible || !is_window_visible(self.hwnd) {
                self.was_visible = true;
                self.pending_reveal = true;
                self.reveal_queued_this_frame = true;
                self.dwm_applied = false;
                wake_hidden_hwnd(self.hwnd);
                ctx.request_repaint();
            } else {
                self.reveal_now(ctx);
                self.repaint_burst = 2;
                ctx.request_repaint();
            }
        } else {
            self.was_visible = false;
            self.pending_reveal = false;
            self.reveal_queued_this_frame = false;
            self.repaint_burst = 0;
            let prev = std::mem::take(&mut self.prev_fg_hwnd);
            let drop_tm = std::mem::take(&mut self.temp_topmost);
            hide_window_and_restore_focus(self.hwnd, prev, drop_tm);
        }
    }

    fn cleanup_for_exit(&mut self) {
        if self.force_quit {
            return;
        }
        self.force_quit = true;
        self.batch_active = false;
        self.stop_flag.store(true, Ordering::SeqCst);
        self._instance_guard.signal_waiter();
        self.worker.control.kill_and_cleanup_now();
        let _ = self.worker.probe_tx.send(ProbeCmd::Shutdown);
        let _ = self.worker.encode_tx.send(EncodeCmd::Shutdown);
        self.tray = None;
        self.save_config();
    }

    fn quit_app(&mut self, ctx: &egui::Context) {
        self.cleanup_for_exit();
        ctx.send_viewport_cmd(ViewportCommand::Close);
    }

    fn poll_background(&mut self, ctx: &egui::Context) {
        // 1. Single-instance IPC signals
        while let Ok(sig) = self.instance_rx.try_recv() {
            match sig {
                InstanceSignal::WakeAndDrainIpc => {
                    let paths = drain_ipc_paths();
                    if !paths.is_empty() {
                        let added = self.enqueue_paths(&paths);
                        if added > 0 {
                            let lang = self.config.lang;
                            let msg = if lang == crate::i18n::Lang::Ru {
                                format!("Добавлено: {}", added)
                            } else {
                                format!("Added: {}", added)
                            };
                            self.show_toast(msg);
                        }
                    }
                    if !is_window_visible(self.hwnd) {
                        self.was_visible = false;
                        self.set_visible(ctx, true);
                    } else if self.startup_stage >= 2 {
                        self.reveal_now(ctx);
                        self.repaint_burst = 2;
                    }
                }
            }
        }

        // 2. Tray actions
        let actions = if let Some(ref tray) = self.tray {
            tray.poll_actions()
        } else {
            Vec::new()
        };
        for action in actions {
            match action {
                TrayAction::ToggleWindow => {
                    let currently_open = self.was_visible && is_window_visible(self.hwnd);
                    self.set_visible(ctx, !currently_open);
                }
                TrayAction::ShowWindow => {
                    self.set_visible(ctx, true);
                }
                TrayAction::OpenConfigFolder => {
                    open_folder(&AppConfig::data_dir());
                }
                TrayAction::Quit => {
                    self.quit_app(ctx);
                    return;
                }
            }
        }

        // Sync tray visibility with monohub mutex immediately on watcher signal or periodically
        let tray_dirty = self.tray_sync_dirty.swap(false, Ordering::AcqRel);
        if !self.gallery_test && (tray_dirty || self.last_tray_check.elapsed() >= Duration::from_secs(3)) {
            self.last_tray_check = Instant::now();
            if should_hide_child_tray() {
                self.tray = None;
            } else if self.tray.is_none() {
                self.tray = AppTray::new(
                    ctx.clone(),
                    self.visible_flag.clone(),
                    self.hwnd,
                    self.config.lang,
                )
                .ok();
            }
        }

        // 3. Worker events
        let lang = self.config.lang;
        let mut events = Vec::new();
        while let Ok(ev) = self.worker.event_rx.try_recv() {
            events.push(ev);
        }

        for ev in events {
            match ev {
                WorkerEvent::ToolsReady { tools, encoders } => {
                    self.tools = tools;
                    self.encoders = encoders;
                    if self.tools.ffmpeg.is_some() {
                        for item in &mut self.queue {
                            if matches!(item.status, ItemStatus::ProbeFailed(_)) {
                                item.status = ItemStatus::Probing;
                                let _ = self.worker.probe_tx.send(ProbeCmd::ProbeFile {
                                    id: item.id,
                                    path: item.input_path.clone(),
                                });
                            }
                        }
                    }
                }
                WorkerEvent::ProbeDone { id, info } => {
                    if let Some(item) = self.queue.iter_mut().find(|i| i.id == id) {
                        if info.size_bytes > 0 {
                            item.file_size = info.size_bytes;
                        }
                        item.media = Some(info);
                        item.sync_trim_texts();
                        item.status = ItemStatus::Queued;
                    }
                }
                WorkerEvent::ProbeError { id, error } => {
                    if let Some(item) = self.queue.iter_mut().find(|i| i.id == id) {
                        item.status = ItemStatus::ProbeFailed(error);
                    }
                }
                WorkerEvent::FilmstripReady { id, data } => {
                    if let Some(item) = self.queue.iter_mut().find(|i| i.id == id) {
                        if data.rgba.len() == data.width * data.height * 4 {
                            let img = ColorImage::from_rgba_unmultiplied(
                                [data.width, data.height],
                                &data.rgba,
                            );
                            let tex = ctx.load_texture(
                                format!("filmstrip_{}", id),
                                img,
                                TextureOptions::LINEAR,
                            );
                            item.filmstrip_tex = Some(tex);
                        }
                    }
                }
                WorkerEvent::Started { id, output_path } => {
                    if let Some(item) = self.queue.iter_mut().find(|i| i.id == id) {
                        item.output_path = Some(output_path);
                        item.status = ItemStatus::Encoding {
                            pct: 0.0,
                            speed: String::new(),
                            eta_sec: None,
                            pass: None,
                        };
                    }
                }
                WorkerEvent::Progress {
                    id,
                    pct,
                    speed,
                    eta_sec,
                    pass,
                } => {
                    if let Some(item) = self.queue.iter_mut().find(|i| i.id == id) {
                        item.status = ItemStatus::Encoding {
                            pct,
                            speed,
                            eta_sec,
                            pass,
                        };
                    }
                    if let Some(ref tray) = self.tray {
                        tray.set_tooltip(&format!(
                            "mono.press · {}%",
                            (pct * 100.0).round() as u32
                        ));
                    }
                }
                WorkerEvent::Done {
                    id,
                    output_path,
                    out_size,
                    log,
                } => {
                    self.batch_completed += 1;
                    let mut toast_msg = None;
                    let copied = self.config.auto_copy_output
                        && copy_file_to_clipboard(&output_path).is_ok();
                    if let Some(item) = self.queue.iter_mut().find(|i| i.id == id) {
                        let orig = item.file_size;
                        item.output_path = Some(output_path);
                        item.log = Some(log);
                        item.status = ItemStatus::Done { out_size };
                        if orig > 0 {
                            let delta = savings_percent(orig, out_size);
                            let base = format!(
                                "{}: {}",
                                lang.pick("Сжато", "Compressed"),
                                delta
                            );
                            toast_msg = Some(if copied {
                                format!("{} · {}", base, lang.pick("в буфере", "copied"))
                            } else {
                                base
                            });
                        }
                    }
                    if let Some(m) = toast_msg {
                        self.show_toast(m);
                    }
                    self.dispatch_next_job();
                }
                WorkerEvent::SizeLimitExceeded { id, out_size, limit, log } => {
                    self.batch_failed += 1;
                    if let Some(item) = self.queue.iter_mut().find(|i| i.id == id) {
                        let summary = format!("{}: {} / {} B", lang.pick("Лимит не достигнут", "Target size not reached"), out_size, limit);
                        item.status = ItemStatus::Error { summary };
                        item.log = Some(log);
                        item.output_path = None;
                    }
                    self.show_toast(lang.pick("Лимит не достигнут: увеличь размер или уменьши разрешение/длительность", "Target size not reached: increase limit or reduce resolution/duration"));
                    self.dispatch_next_job();
                }
                WorkerEvent::Cancelled { id, batch } => {
                    if let Some(item) = self.queue.iter_mut().find(|i| i.id == id) {
                        item.status = ItemStatus::Cancelled;
                        item.output_path = None;
                    }
                    if batch {
                        self.finish_batch(true);
                    } else {
                        self.dispatch_next_job();
                    }
                }
                WorkerEvent::Error { id, summary, log } => {
                    self.batch_failed += 1;
                    if let Some(item) = self.queue.iter_mut().find(|i| i.id == id) {
                        item.status = ItemStatus::Error { summary };
                        item.log = Some(log);
                        item.output_path = None;
                    }
                    self.show_toast(lang.pick("Ошибка FFmpeg", "FFmpeg error"));
                    self.dispatch_next_job();
                }
            }
        }

        // 4. Manual update check completion feedback
        if self.manual_update_state > 0 {
            let upd = self.updater.snapshot();
            if self.manual_update_state == 1 && upd.checking {
                self.manual_update_state = 2;
            } else if self.manual_update_state == 2 && !upd.checking {
                self.manual_update_state = 0;
                if let Some(ref info) = upd.info {
                    if info.is_newer {
                        let msg = if lang == crate::i18n::Lang::Ru {
                            format!("Доступно обновление {}", info.latest_tag)
                        } else {
                            format!("Update available: {}", info.latest_tag)
                        };
                        self.show_toast(msg);
                    } else {
                        self.show_toast(lang.pick("Установлена последняя версия", "Up to date"));
                    }
                } else if upd.last_error.is_some() {
                    self.show_toast(lang.pick(
                        "Не удалось проверить обновления",
                        "Update check failed",
                    ));
                }
            }
        }
    }

    fn render_top_bar(&mut self, ctx: &egui::Context) {
        let lang = self.config.lang;
        let th = self.theme.tokens;
        let is_encoding = self.batch_active || self.worker.control.is_encoding();
        let dot_col = if is_encoding { th.ok } else { th.muted };
        let upd = self.updater.snapshot();

        egui::TopBottomPanel::top("monopress_top")
            .frame(
                Frame::none()
                    .fill(th.bg)
                    .inner_margin(Margin::symmetric(14.0, 9.0))
                    .stroke(Stroke::new(1.0_f32, th.border)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;

                    let drag_resp = ui
                        .horizontal(|ui| {
                            let (dot_rect, _) =
                                ui.allocate_exact_size(Vec2::splat(10.0), Sense::hover());
                            ui.painter().circle_filled(dot_rect.center(), 3.5, dot_col);
                            ui.add_space(2.0);
                            ui.label(
                                RichText::new("mono.press")
                                    .font(font_mono_medium(14.0))
                                    .color(th.text),
                            );
                        })
                        .response
                        .interact(Sense::drag());
                    if drag_resp.drag_started() {
                        ctx.send_viewport_cmd(ViewportCommand::StartDrag);
                    }

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 2.0;

                        if ghost_text_btn(
                            ui,
                            "×",
                            14.0,
                            false,
                            true,
                            lang.pick("Закрыть mono.press", "Quit mono.press"),
                        ) {
                            self.quit_app(ctx);
                        }

                        let min_tip = if self.tray.is_some() {
                            lang.pick("Свернуть в трей", "Minimize to tray")
                        } else {
                            lang.pick("Свернуть", "Minimize")
                        };
                        if ghost_text_btn(ui, "—", 12.0, false, true, min_tip) {
                            if self.tray.is_some() {
                                self.set_visible(ctx, false);
                            } else {
                                ctx.send_viewport_cmd(ViewportCommand::Minimized(true));
                            }
                        }

                        if gear_icon_button(
                            ui,
                            self.show_settings,
                            lang.pick("Настройки", "Settings"),
                        ) {
                            self.show_settings = !self.show_settings;
                        }

                        let _ = &upd;
                        update_badge_interactive(ui, &self.updater, lang == crate::i18n::Lang::Ru, 24.0);

                        let avail = ui.available_size();
                        if avail.x > 12.0 {
                            let (_, r) =
                                ui.allocate_exact_size(Vec2::new(avail.x, 22.0), Sense::drag());
                            if r.drag_started() {
                                ctx.send_viewport_cmd(ViewportCommand::StartDrag);
                            }
                        }
                    });
                });
            });
    }

    fn render_settings_drawer(&mut self, ui: &mut egui::Ui) {
        let lang = self.config.lang;
        let th = self.theme.tokens;
        let mut dirty = false;

        mono_card(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 7.0;

            // Encoding speed / quality preset (applies to both H.264 GPU and CPU)
            ui.horizontal(|ui| {
                setting_label(ui, lang.pick("Пресет", "Preset"));
                for sp in [SpeedPreset::Fast, SpeedPreset::Balanced, SpeedPreset::Small] {
                    if pill_toggle(ui, sp.label(lang), self.config.speed == sp) {
                        self.config.speed = sp;
                        dirty = true;
                    }
                }
            });

            // Scale row
            ui.horizontal(|ui| {
                setting_label(ui, lang.pick("Масштаб", "Scale"));
                for opt in [
                    ScaleOption::Keep,
                    ScaleOption::P1080,
                    ScaleOption::P720,
                    ScaleOption::P480,
                ] {
                    if pill_toggle(ui, opt.label(), self.config.scale == opt) {
                        self.config.scale = opt;
                        dirty = true;
                    }
                }
            });

            // FPS row
            ui.horizontal(|ui| {
                setting_label(ui, "FPS");
                for opt in [FpsOption::Keep, FpsOption::Fps60, FpsOption::Fps30] {
                    if pill_toggle(ui, opt.label(), self.config.fps == opt) {
                        self.config.fps = opt;
                        dirty = true;
                    }
                }
            });

            // Audio row
            ui.horizontal(|ui| {
                setting_label(ui, lang.pick("Аудио", "Audio"));
                for opt in [
                    AudioOption::Aac128k,
                    AudioOption::Aac96k,
                    AudioOption::Opus64k,
                    AudioOption::Copy,
                    AudioOption::Mute,
                ] {
                    let opus_unavailable =
                        opt == AudioOption::Opus64k && self.encoders.probed && !self.encoders.opus_audio;
                    let tip = match opt {
                        AudioOption::Aac128k => lang.pick(
                            "AAC 128 kbps — максимальная совместимость",
                            "AAC 128 kbps — universal compatibility",
                        ),
                        AudioOption::Aac96k => lang.pick(
                            "AAC 96 kbps — меньше вес, универсальный формат",
                            "AAC 96 kbps — smaller size, universal compatibility",
                        ),
                        AudioOption::Opus64k if opus_unavailable => lang.pick(
                            "libopus не поддерживается текущей сборкой FFmpeg",
                            "libopus is not available in the detected FFmpeg build",
                        ),
                        AudioOption::Opus64k => lang.pick(
                            "Opus 64 kbps — лучшее качество/размер (Discord, Telegram)",
                            "Opus 64 kbps — better quality/size (Discord, Telegram)",
                        ),
                        AudioOption::Copy => lang.pick(
                            "Оставить исходную аудиодорожку без перекодирования",
                            "Copy original audio stream without re-encoding",
                        ),
                        AudioOption::Mute => lang.pick(
                            "Убрать звук (весь битрейт на видео)",
                            "Remove audio (full bitrate budget for video)",
                        ),
                    };
                    if pill_toggle_enabled(
                        ui,
                        opt.label(),
                        self.config.audio == opt,
                        !opus_unavailable,
                        tip,
                    ) {
                        self.config.audio = opt;
                        dirty = true;
                    }
                }
            });

            // Suffix row
            ui.horizontal(|ui| {
                setting_label(ui, lang.pick("Суффикс", "Suffix"));
                if pill_toggle(ui, "_mono.mp4", self.config.suffix == OutputSuffix::Mono) {
                    self.config.suffix = OutputSuffix::Mono;
                    dirty = true;
                }
                if pill_toggle(
                    ui,
                    "_compressed.mp4",
                    self.config.suffix == OutputSuffix::Compressed,
                ) {
                    self.config.suffix = OutputSuffix::Compressed;
                    dirty = true;
                }
            });

            // Output folder
            ui.horizontal(|ui| {
                setting_label(ui, lang.pick("Папка", "Output"));
                let folder_label = self
                    .config
                    .custom_output_dir
                    .as_deref()
                    .map(|p| truncate_middle(p, 22))
                    .unwrap_or_else(|| {
                        lang.pick("Рядом с оригиналом", "Next to source")
                            .to_string()
                    });
                if pill_button(ui, &folder_label) {
                    if let Some(dir) = pick_folder(
                        self.hwnd,
                        lang.pick("Папка для сжатых видео", "Output folder"),
                    ) {
                        self.config.custom_output_dir = Some(dir.to_string_lossy().into_owned());
                        dirty = true;
                    }
                }
                if self.config.custom_output_dir.is_some() && pill_button(ui, "×") {
                    self.config.custom_output_dir = None;
                    dirty = true;
                }
            });

            // Encoding & privacy toggles
            let is_encoding = self.batch_active || self.worker.control.is_encoding();
            ui.horizontal_wrapped(|ui| {
                let has_gpu = self.encoders.has_gpu();
                let gpu_label = match self.encoders.best_gpu_tag() {
                    Some(tag) => format!("GPU ({})", tag),
                    None => "GPU".to_string(),
                };
                let gpu_tip = if !has_gpu && self.encoders.probed {
                    lang.pick(
                        "Аппаратный H.264 GPU-энкодер не обнаружен",
                        "No hardware H.264 GPU encoder detected",
                    )
                } else {
                    lang.pick(
                        "Аппаратное ускорение H.264 (снимите для CPU 2-pass)",
                        "Hardware H.264 acceleration (uncheck for CPU 2-pass)",
                    )
                };
                if ui
                    .add_enabled(
                        has_gpu && !is_encoding,
                        egui::Checkbox::new(
                            &mut self.config.use_gpu,
                            RichText::new(gpu_label)
                                .font(FontId::new(11.0, FontFamily::Proportional))
                                .color(th.muted),
                        ),
                    )
                    .on_hover_text(gpu_tip)
                    .changed()
                {
                    dirty = true;
                }
                if ui
                    .checkbox(
                        &mut self.config.two_pass,
                        RichText::new("2-pass / Multipass")
                            .font(FontId::new(11.0, FontFamily::Proportional))
                            .color(th.muted),
                    )
                    .changed()
                {
                    dirty = true;
                }
                if ui
                    .checkbox(
                        &mut self.config.auto_downscale,
                        RichText::new(lang.pick("Авто 720p/30fps", "Auto downscale"))
                            .font(FontId::new(11.0, FontFamily::Proportional))
                            .color(th.muted),
                    )
                    .on_hover_text(lang.pick(
                        "Снижать разрешение и FPS, если битрейт слишком низкий",
                        "Lower resolution & FPS automatically at very low bitrates",
                    ))
                    .changed()
                {
                    dirty = true;
                }
                if ui
                    .checkbox(
                        &mut self.config.strip_metadata,
                        RichText::new(lang.pick("Без метаданных", "Strip metadata"))
                            .font(FontId::new(11.0, FontFamily::Proportional))
                            .color(th.muted),
                    )
                    .changed()
                {
                    dirty = true;
                }
                if ui
                    .checkbox(
                        &mut self.config.auto_copy_output,
                        RichText::new(lang.pick("Автокопировать файл", "Auto-copy file"))
                            .font(FontId::new(11.0, FontFamily::Proportional))
                            .color(th.muted),
                    )
                    .on_hover_text(lang.pick(
                        "Копировать готовый файл в буфер (Ctrl+V в Discord/Telegram)",
                        "Copy output file to clipboard for direct Ctrl+V upload",
                    ))
                    .changed()
                {
                    dirty = true;
                }
                if ui
                    .checkbox(
                        &mut self.config.overwrite_existing,
                        RichText::new(lang.pick("Перезаписывать", "Overwrite"))
                            .font(FontId::new(11.0, FontFamily::Proportional))
                            .color(th.muted),
                    )
                    .changed()
                {
                    dirty = true;
                }
            });

            ui.add_space(2.0);
            ui.painter().hline(
                ui.available_rect_before_wrap().x_range(),
                ui.cursor().top(),
                Stroke::new(1.0_f32, th.border),
            );
            ui.add_space(4.0);

            // System integrations are intentionally unavailable in fixture mode.
            ui.add_enabled_ui(!self.gallery_test, |ui| { ui.horizontal_wrapped(|ui| {
                let mut ctx_menu = self.context_menu_cached;
                if ui
                    .checkbox(
                        &mut ctx_menu,
                        RichText::new(lang.pick("Меню Проводника", "Explorer menu"))
                            .font(FontId::new(11.0, FontFamily::Proportional))
                            .color(th.muted),
                    )
                    .changed()
                {
                    let label = lang.pick("Сжать через mono.press", "Compress with mono.press");
                    match set_context_menu(ctx_menu, label) {
                        Ok(()) => {
                            self.context_menu_cached = ctx_menu;
                            self.show_toast(if ctx_menu {
                                lang.pick("Добавлено в меню ПКМ", "Added to Explorer menu")
                            } else {
                                lang.pick("Убрано из меню ПКМ", "Removed from Explorer menu")
                            });
                        }
                        Err(e) => self.show_toast(e),
                    }
                }

                let mut auto = self.autostart_cached;
                if ui
                    .checkbox(
                        &mut auto,
                        RichText::new(lang.pick("Автозапуск", "Autostart"))
                            .font(FontId::new(11.0, FontFamily::Proportional))
                            .color(th.muted),
                    )
                    .changed()
                {
                    match set_autostart(auto) {
                        Ok(()) => self.autostart_cached = auto,
                        Err(e) => self.show_toast(e),
                    }
                }
            }); });

            // Footer row: Lang, FFmpeg folder, Updater
            ui.horizontal(|ui| {
                if pill_button(ui, self.config.lang.code()) {
                    self.config.lang = self.config.lang.toggle();
                    if let Some(ref tray) = self.tray {
                        tray.set_lang(self.config.lang);
                    }
                    if self.context_menu_cached {
                        let label = self
                            .config
                            .lang
                            .pick("Сжать через mono.press", "Compress with mono.press");
                        let _ = set_context_menu(true, label);
                    }
                    dirty = true;
                }

                if pill_button(ui, lang.pick("Путь FFmpeg", "FFmpeg path")) {
                    if let Some(dir) = pick_folder(
                        self.hwnd,
                        lang.pick("Папка с ffmpeg.exe", "Folder containing ffmpeg.exe"),
                    ) {
                        self.config.custom_ffmpeg_dir = Some(dir.to_string_lossy().into_owned());
                        dirty = true;
                        let _ = self.worker.probe_tx.send(ProbeCmd::DetectAll {
                            custom_ffmpeg_dir: self.config.custom_ffmpeg_dir.clone(),
                        });
                    }
                }

                let upd = self.updater.snapshot();
                let upd_lbl = if upd.checking {
                    lang.pick("Проверка...", "Checking...")
                } else {
                    lang.pick("Обновления", "Check update")
                };
                if !self.gallery_test && pill_button(ui, upd_lbl) {
                    self.manual_update_state = 1;
                    self.updater.check_now();
                }

                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let is_portable = AppConfig::is_portable();
                    let ver_text = if is_portable {
                        format!("v{} · portable", env!("CARGO_PKG_VERSION"))
                    } else {
                        format!("v{}", env!("CARGO_PKG_VERSION"))
                    };
                    let lbl = ui.label(
                        RichText::new(ver_text)
                            .font(FontId::new(10.0, FontFamily::Monospace))
                            .color(th.muted),
                    );
                    if is_portable {
                        lbl.on_hover_text(AppConfig::config_path().display().to_string());
                    }
                });
            });
        });

        if dirty {
            self.check_updates_flag
                .store(self.config.check_updates, Ordering::Relaxed);
            self.save_config();
        }
    }

    fn render_ffmpeg_missing_banner(&mut self, ui: &mut egui::Ui) {
        let lang = self.config.lang;
        let th = self.theme.tokens;
        mono_card(ui, |ui| {
            ui.label(
                RichText::new(lang.pick("FFmpeg не найден", "FFmpeg not found"))
                    .font(FontId::new(12.0, FontFamily::Proportional))
                    .color(th.warn)
                    .strong(),
            );
            ui.add_space(3.0);
            let is_portable = AppConfig::is_portable();
            ui.label(
                RichText::new(if is_portable {
                    lang.pick(
                        "Положите ffmpeg.exe рядом с monopress.exe или добавьте в PATH.",
                        "Place ffmpeg.exe next to monopress.exe or in PATH.",
                    )
                } else {
                    lang.pick(
                        "Положите ffmpeg.exe рядом с monopress.exe, в %LOCALAPPDATA%\\mono\\bin или добавьте в PATH.",
                        "Place ffmpeg.exe next to monopress.exe, in %LOCALAPPDATA%\\mono\\bin, or in PATH.",
                    )
                })
                .font(FontId::new(10.5, FontFamily::Proportional))
                .color(th.muted),
            );
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if is_portable {
                    if pill_button(ui, lang.pick("Папка .exe", "App folder")) {
                        open_folder(&AppConfig::data_dir());
                    }
                } else if pill_button(ui, lang.pick("Открыть mono\\bin", "Open mono\\bin")) {
                    open_folder(&ToolPaths::mono_bin_dir());
                }
                if pill_button(ui, lang.pick("Указать папку", "Select folder")) {
                    if let Some(dir) = pick_folder(
                        self.hwnd,
                        lang.pick("Папка с ffmpeg.exe", "Folder containing ffmpeg.exe"),
                    ) {
                        self.config.custom_ffmpeg_dir = Some(dir.to_string_lossy().into_owned());
                        self.save_config();
                        let _ = self.worker.probe_tx.send(ProbeCmd::DetectAll {
                            custom_ffmpeg_dir: self.config.custom_ffmpeg_dir.clone(),
                        });
                    }
                }
                if pill_button(ui, lang.pick("Проверить", "Rescan")) {
                    let _ = self.worker.probe_tx.send(ProbeCmd::DetectAll {
                        custom_ffmpeg_dir: self.config.custom_ffmpeg_dir.clone(),
                    });
                }
            });
        });
    }

    fn render_empty_state(&mut self, ui: &mut egui::Ui) {
        let lang = self.config.lang;
        let th = self.theme.tokens;
        let avail = ui.available_size();
        let zone_h = (avail.y - 4.0).max(200.0);
        let (rect, _) = ui.allocate_exact_size(Vec2::new(avail.x, zone_h), Sense::hover());

        ui.painter()
            .rect_filled(rect, Rounding::same(th.radius_card), th.surface);
        paint_dashed_rounded_rect(
            ui.painter(),
            rect.shrink(1.0),
            th.radius_card,
            th.border_strong,
            6.0,
            5.0,
        );

        let center = rect.center();
        let mut child_ui = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(Rect::from_center_size(
                    center,
                    Vec2::new((rect.width() - 32.0).max(180.0), 165.0),
                ))
                .layout(Layout::top_down(Align::Center)),
        );

        let (icon_rect, _) = child_ui.allocate_exact_size(Vec2::splat(36.0), Sense::hover());
        paint_compress_glyph(child_ui.painter(), icon_rect, th.muted);
        child_ui.add_space(10.0);

        child_ui.label(
            RichText::new(lang.pick("Перетащите видео сюда", "Drop video here"))
                .font(FontId::new(14.5, FontFamily::Proportional))
                .color(th.text),
        );
        child_ui.add_space(4.0);
        child_ui.label(
            RichText::new(".mp4 · .mkv · .mov · .avi · .webm · .flv")
                .font(FontId::new(10.0, FontFamily::Monospace))
                .color(th.muted),
        );
        child_ui.add_space(14.0);

        let select_btn = egui::Button::new(
            RichText::new(lang.pick("Выбрать файлы", "Select files"))
                .font(FontId::new(12.0, FontFamily::Proportional))
                .color(th.text),
        )
        .fill(th.elevated)
        .stroke(Stroke::new(1.0_f32, th.border_strong))
        .rounding(Rounding::same(th.radius_control))
        .min_size(Vec2::new(132.0, 32.0));

        if child_ui.add(select_btn).clicked() {
            let paths = pick_video_files(
                self.hwnd,
                lang.pick("Выберите видеофайлы", "Select video files"),
            );
            if !paths.is_empty() {
                self.enqueue_paths(&paths);
            }
        }
    }

    fn render_queue_list(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let lang = self.config.lang;
        let th = self.theme.tokens;
        let is_encoding = self.batch_active || self.worker.control.is_encoding();
        let done_count = self.queue.iter().filter(|i| i.is_done()).count();
        let global_mute = self.config.audio == AudioOption::Mute;

        // Clean borderless queue header bar
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(format!(
                    "{} ({})",
                    lang.pick("Очередь", "Queue"),
                    self.queue.len()
                ))
                .font(FontId::new(11.0, FontFamily::Monospace))
                .color(th.muted),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                if !is_encoding && subtle_link_btn(ui, lang.pick("Очистить", "Clear")) {
                    self.queue.clear();
                }
                if done_count > 0 && subtle_link_btn(ui, lang.pick("Убрать готовые", "Clear done"))
                {
                    self.queue.retain(|i| !i.is_done());
                }
                if subtle_link_btn(ui, lang.pick("+ Файл", "+ Add")) {
                    let paths = pick_video_files(
                        self.hwnd,
                        lang.pick("Выберите видеофайлы", "Select video files"),
                    );
                    if !paths.is_empty() {
                        self.enqueue_paths(&paths);
                    }
                }
            });
        });
        ui.add_space(6.0);

        let mut remove_id: Option<u64> = None;
        let mut copy_toast: Option<String> = None;
        let mut filmstrip_req: Option<(u64, PathBuf, f64)> = None;

        ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 8.0;

                for item in &mut self.queue {
                    let item_encoding = item.is_encoding();
                    let cfg = &self.config;
                    let enc = &self.encoders;
                    let est = item
                        .media
                        .as_ref()
                        .map(|m| estimate_encode(m, cfg, enc, &item.edits));
                    let total_dur = item.total_duration();
                    let is_trimmed = item.edits.is_trimmed(total_dur);
                    let has_audio = item.media.as_ref().map(|m| m.has_audio).unwrap_or(false);

                    mono_card(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 5.0;

                        // Row 1: filename + quiet resolution + ghost vector actions
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;

                            let name_truncated = truncate_chars(&item.display_name, 22);
                            ui.label(
                                RichText::new(name_truncated)
                                    .font(FontId::new(12.5, FontFamily::Proportional))
                                    .color(th.text)
                                    .strong(),
                            )
                            .on_hover_text(item.input_path.to_string_lossy().to_string());

                            if let Some(ref media) = item.media {
                                ui.label(
                                    RichText::new(media.resolution_badge())
                                        .font(FontId::new(10.0, FontFamily::Monospace))
                                        .color(th.muted),
                                );
                            }

                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                ui.spacing_mut().item_spacing.x = 2.0;

                                // Remove / Cancel item
                                let rm_tip = if item_encoding {
                                    lang.pick("Отменить этот файл", "Cancel this file")
                                } else {
                                    lang.pick("Удалить из очереди", "Remove from queue")
                                };
                                if ghost_text_btn(ui, "×", 13.5, false, true, rm_tip) {
                                    remove_id = Some(item.id);
                                }

                                // Log button (only when log exists)
                                if item.log.is_some()
                                    && ghost_text_btn(
                                        ui,
                                        "LOG",
                                        9.0,
                                        item.show_log,
                                        true,
                                        lang.pick("Показать лог FFmpeg", "Toggle FFmpeg log"),
                                    )
                                {
                                    item.show_log = !item.show_log;
                                }

                                // Open in Explorer
                                let target_path = item
                                    .output_path
                                    .as_deref()
                                    .unwrap_or(item.input_path.as_path());
                                if ghost_text_btn(
                                    ui,
                                    "↗",
                                    12.0,
                                    false,
                                    true,
                                    lang.pick("Открыть в Проводнике", "Show in Explorer"),
                                ) {
                                    open_in_explorer(target_path);
                                }

                                // Copy real file to clipboard (CF_HDROP -> Ctrl+V into Discord/Telegram)
                                if copy_file_icon_btn(
                                    ui,
                                    lang.pick(
                                        "Копировать файл (Ctrl+V в Discord/Telegram)",
                                        "Copy file (Ctrl+V into Discord/Telegram)",
                                    ),
                                ) {
                                    if copy_file_to_clipboard(target_path).is_ok() {
                                        copy_toast = Some(
                                            lang.pick(
                                                "Файл скопирован (Ctrl+V)",
                                                "File copied (Ctrl+V)",
                                            )
                                            .to_string(),
                                        );
                                    } else {
                                        ctx.copy_text(target_path.to_string_lossy().into_owned());
                                        copy_toast = Some(
                                            lang.pick("Путь скопирован", "Path copied")
                                                .to_string(),
                                        );
                                    }
                                }

                                // Per-file Mute toggle
                                let mute_enabled =
                                    item.media.is_some() && has_audio && !global_mute && !item_encoding;
                                let mute_visual = item.edits.mute || global_mute || !has_audio;
                                let mute_tip = if !has_audio && item.media.is_some() {
                                    lang.no_audio_tip()
                                } else if global_mute {
                                    lang.global_mute_tip()
                                } else {
                                    lang.mute_tip(item.edits.mute)
                                };
                                if speaker_icon_btn(
                                    ui,
                                    mute_visual,
                                    item.edits.mute && !global_mute && has_audio,
                                    mute_enabled,
                                    mute_tip,
                                ) {
                                    item.edits.mute = !item.edits.mute;
                                    item.on_edited();
                                }

                                // Per-file Trim toggle (scissors)
                                let trim_enabled =
                                    item.media.is_some() && item.can_trim() && !item_encoding;
                                let trim_tip = if item.media.is_some() && !item.can_trim() {
                                    lang.trim_unavailable_tip()
                                } else {
                                    lang.trim_tip()
                                };
                                if scissors_icon_btn(
                                    ui,
                                    item.trim_expanded || is_trimmed,
                                    trim_enabled,
                                    trim_tip,
                                ) {
                                    item.trim_expanded = !item.trim_expanded;
                                    if item.trim_expanded {
                                        item.sync_trim_texts();
                                        if !item.filmstrip_requested && total_dur >= MIN_TRIM_DURATION_SEC {
                                            item.filmstrip_requested = true;
                                            filmstrip_req = Some((
                                                item.id,
                                                item.input_path.clone(),
                                                total_dur,
                                            ));
                                        }
                                    }
                                }
                            });
                        });

                        // Row 2: JetBrains Mono metadata / live progress / result
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            match &item.status {
                                ItemStatus::Probing => {
                                    ui.label(
                                        RichText::new(lang.pick("Анализ...", "Probing..."))
                                            .font(FontId::new(10.5, FontFamily::Monospace))
                                            .color(th.muted),
                                    );
                                }
                                ItemStatus::ProbeFailed(err) => {
                                    ui.label(
                                        RichText::new(format!(
                                            "{}: {}",
                                            lang.pick("Ошибка", "Error"),
                                            truncate_chars(err, 42)
                                        ))
                                        .font(FontId::new(10.5, FontFamily::Monospace))
                                        .color(th.danger),
                                    );
                                }
                                ItemStatus::Queued | ItemStatus::Cancelled => {
                                    let eff_dur =
                                        est.as_ref().map(|e| e.effective_duration).unwrap_or(total_dur);
                                    let dur_s = if is_trimmed {
                                        format!(
                                            "{} / {}",
                                            format_duration(eff_dur),
                                            format_duration(total_dur)
                                        )
                                    } else {
                                        format_duration(total_dur)
                                    };
                                    let codec_s = item
                                        .media
                                        .as_ref()
                                        .map(|m| m.video_codec.as_str())
                                        .unwrap_or("");
                                    let size_str = match est.as_ref().and_then(|e| e.estimated_bytes)
                                    {
                                        Some(est_b) if item.file_size > 0 && item.edits.stream_copy => {
                                            format!(
                                                "{} → ~{} (COPY)",
                                                format_bytes(item.file_size),
                                                format_bytes(est_b)
                                            )
                                        }
                                        Some(est_b) if item.file_size > 0 => format!(
                                            "{} → ~{} ({})",
                                            format_bytes(item.file_size),
                                            format_bytes(est_b),
                                            savings_percent(item.file_size, est_b)
                                        ),
                                        _ => format_bytes(item.file_size),
                                    };
                                    let meta_line = if codec_s.is_empty() {
                                        format!("{} · {}", dur_s, size_str)
                                    } else {
                                        format!("{} · {} · {}", codec_s, dur_s, size_str)
                                    };
                                    ui.label(
                                        RichText::new(meta_line)
                                            .font(FontId::new(10.5, FontFamily::Monospace))
                                            .color(th.muted),
                                    );

                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        if matches!(item.status, ItemStatus::Cancelled) {
                                            mini_tag(ui, lang.pick("ОТМЕНА", "CANCELLED"));
                                        } else if let Some(ref e) = est {
                                            if let Some(tag) = e.auto_downscale_tag {
                                                ui.label(
                                                    RichText::new(tag)
                                                        .font(FontId::new(
                                                            9.5,
                                                            FontFamily::Monospace,
                                                        ))
                                                        .color(th.muted),
                                                );
                                            } else if e.already_smaller_than_target {
                                                ui.label(
                                                    RichText::new(lang.pick("≤ ЦЕЛИ", "≤ TARGET"))
                                                        .font(FontId::new(
                                                            9.5,
                                                            FontFamily::Monospace,
                                                        ))
                                                        .color(th.muted),
                                                );
                                            } else if e.too_long_for_target {
                                                ui.label(
                                                    RichText::new(lang.pick("НИЗК. БИТ.", "LOW BR"))
                                                        .font(FontId::new(
                                                            9.5,
                                                            FontFamily::Monospace,
                                                        ))
                                                        .color(th.muted),
                                                );
                                            } else if e.audio_auto_lowered {
                                                ui.label(
                                                    RichText::new("AUDIO↓")
                                                        .font(FontId::new(
                                                            9.5,
                                                            FontFamily::Monospace,
                                                        ))
                                                        .color(th.muted),
                                                );
                                            }
                                        }
                                        if item.edits.mute && has_audio && !global_mute {
                                            ui.label(
                                                RichText::new("MUTE")
                                                    .font(FontId::new(9.5, FontFamily::Monospace))
                                                    .color(th.text),
                                            );
                                        }
                                    });
                                }
                                ItemStatus::Encoding {
                                    pct,
                                    speed,
                                    eta_sec,
                                    pass,
                                } => {
                                    if speed == "RETRY" {
                                        ui.label(
                                            RichText::new(lang.pick(
                                                "Подгонка под лимит...",
                                                "Fitting to target limit...",
                                            ))
                                            .font(FontId::new(10.5, FontFamily::Monospace))
                                            .color(th.text),
                                        );
                                    } else {
                                        let mut parts =
                                            vec![format!("{}%", (pct * 100.0).round() as u32)];
                                        if let Some((p, total)) = pass {
                                            parts.push(format!("P{}/{}", p, total));
                                        }
                                        if !speed.is_empty() {
                                            parts.push(speed.clone());
                                        }
                                        if let Some(eta) = eta_sec {
                                            parts.push(format!("ETA {}", format_duration(*eta)));
                                        }
                                        ui.label(
                                            RichText::new(parts.join(" · "))
                                                .font(FontId::new(10.5, FontFamily::Monospace))
                                                .color(th.text),
                                        );
                                    }
                                }
                                ItemStatus::Done { out_size } => {
                                    let txt = if item.file_size > 0 {
                                        format!(
                                            "{} → {} ({})",
                                            format_bytes(item.file_size),
                                            format_bytes(*out_size),
                                            savings_percent(item.file_size, *out_size)
                                        )
                                    } else {
                                        format_bytes(*out_size)
                                    };
                                    ui.label(
                                        RichText::new(txt)
                                            .font(FontId::new(10.5, FontFamily::Monospace))
                                            .color(th.text),
                                    );
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        mini_tag(ui, lang.pick("ГОТОВО", "DONE"));
                                    });
                                }
                                ItemStatus::Error { summary } => {
                                    ui.label(
                                        RichText::new(truncate_chars(summary, 48))
                                            .font(FontId::new(10.5, FontFamily::Monospace))
                                            .color(th.danger),
                                    );
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        mini_tag(ui, "ERR");
                                    });
                                }
                            }
                        });

                        // Row 3: Thin 3px progress bar
                        let (bar_pct, bar_col) = match &item.status {
                            ItemStatus::Encoding { pct, .. } => (*pct, th.accent),
                            ItemStatus::Done { .. } => (1.0, th.ok),
                            _ => (0.0, th.elevated),
                        };
                        let (bar_rect, _) = ui.allocate_exact_size(
                            Vec2::new(ui.available_width(), 3.0),
                            Sense::hover(),
                        );
                        ui.painter()
                            .rect_filled(bar_rect, Rounding::same(2.0), th.elevated);
                        if bar_pct > 0.0 {
                            let fill_w = (bar_rect.width() * bar_pct.clamp(0.0, 1.0)).max(3.0);
                            let fill_rect = Rect::from_min_size(
                                bar_rect.min,
                                Vec2::new(fill_w, bar_rect.height()),
                            );
                            ui.painter()
                                .rect_filled(fill_rect, Rounding::same(2.0), bar_col);
                        }

                        // Optional inline Trimmer Drawer (filmstrip + dual handles + Start/End + Stream Copy)
                        if item.trim_expanded && !item_encoding && item.can_trim() {
                            render_inline_trimmer(ui, ctx, item, lang);
                        }

                        // Optional inline FFmpeg log viewer
                        if item.show_log {
                            if let Some(ref log_text) = item.log {
                                ui.add_space(3.0);
                                Frame::none()
                                    .fill(th.bg)
                                    .stroke(Stroke::new(1.0_f32, th.border))
                                    .rounding(Rounding::same(6.0))
                                    .inner_margin(Margin::same(8.0))
                                    .show(ui, |ui| {
                                        ScrollArea::vertical()
                                            .id_salt(format!("log_{}", item.id))
                                            .max_height(110.0)
                                            .show(ui, |ui| {
                                                ui.add(
                                                    egui::Label::new(
                                                        RichText::new(log_text)
                                                            .font(FontId::new(
                                                                9.5,
                                                                FontFamily::Monospace,
                                                            ))
                                                            .color(th.muted),
                                                    )
                                                    .selectable(true),
                                                );
                                            });
                                    });
                            }
                        }
                    });
                }
            });

        if let Some((id, path, duration_sec)) = filmstrip_req {
            let _ = self.worker.probe_tx.send(ProbeCmd::GenerateFilmstrip {
                id,
                path,
                duration_sec,
            });
        }
        if let Some(id) = remove_id {
            let was_encoding = self
                .queue
                .iter()
                .find(|i| i.id == id)
                .map(|i| i.is_encoding())
                .unwrap_or(false);
            if was_encoding {
                self.worker.control.cancel_item(id);
            } else {
                self.queue.retain(|i| i.id != id);
            }
        }
        if let Some(t) = copy_toast {
            self.show_toast(t);
        }
    }

    /// Minimal Swiss-typographic bottom panel: single Target Size hero card
    /// (live total savings readout + large editable MB number) + full-width Compress CTA.
    fn render_bottom_panel(&mut self, ctx: &egui::Context) {
        let lang = self.config.lang;
        let th = self.theme.tokens;
        let is_encoding = self.batch_active || self.worker.control.is_encoding();
        let ready_count = self.queue.iter().filter(|i| i.is_ready_to_compress()).count();
        let mut dirty = false;

        let mut ready_orig_total: u64 = 0;
        let mut ready_est_total: u64 = 0;
        let mut ready_est_count: usize = 0;
        let mut all_under_target = true;
        for item in &self.queue {
            if item.is_ready_to_compress() {
                if let Some(ref media) = item.media {
                    let est = estimate_encode(media, &self.config, &self.encoders, &item.edits);
                    if let Some(est_b) = est.estimated_bytes {
                        ready_orig_total = ready_orig_total.saturating_add(item.file_size);
                        ready_est_total = ready_est_total.saturating_add(est_b);
                        ready_est_count += 1;
                        if !est.already_smaller_than_target {
                            all_under_target = false;
                        }
                    }
                }
            }
        }

        let summary_line = if ready_est_count > 0 && ready_orig_total > 0 {
            if all_under_target {
                format!(
                    "{} → {}",
                    format_bytes(ready_orig_total),
                    lang.pick("уже меньше цели", "already under target")
                )
            } else {
                format!(
                    "{} → ~{} ({})",
                    format_bytes(ready_orig_total),
                    format_bytes(ready_est_total),
                    savings_percent(ready_orig_total, ready_est_total)
                )
            }
        } else if self.config.audio == AudioOption::Opus64k
            && (!self.encoders.probed || self.encoders.opus_audio)
        {
            "MP4 · H.264 · Opus".to_string()
        } else {
            "MP4 · H.264".to_string()
        };

        egui::TopBottomPanel::bottom("monopress_bottom")
            .frame(
                Frame::none()
                    .fill(th.surface)
                    .inner_margin(Margin::symmetric(14.0, 11.0))
                    .stroke(Stroke::new(1.0_f32, th.border)),
            )
            .show(ctx, |ui| {
                ui.spacing_mut().item_spacing.y = 9.0;

                // Row 1: Swiss typographic target-size card
                let edit_id = Id::new("monopress_target_mb_hero");
                let is_focused = ctx.memory(|m| m.has_focus(edit_id));
                let shift_held = ctx.input(|i| i.modifiers.shift);

                let card_out = Frame::none()
                    .fill(th.bg)
                    .stroke(Stroke::new(1.0_f32, th.border))
                    .rounding(Rounding::same(th.radius_card))
                    .inner_margin(Margin::symmetric(13.0, 10.0))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());

                        ui.horizontal(|ui| {
                            ui.set_min_height(34.0);
                            // Left: Title + live savings summary
                            ui.vertical(|ui| {
                                ui.spacing_mut().item_spacing.y = 2.0;
                                ui.label(
                                    RichText::new(lang.pick("Итоговый вес", "Target size"))
                                        .font(FontId::new(12.5, FontFamily::Proportional))
                                        .color(th.text)
                                        .strong(),
                                );
                                ui.label(
                                    RichText::new(&summary_line)
                                        .font(FontId::new(10.5, FontFamily::Monospace))
                                        .color(th.muted),
                                );
                            });

                            // Right: Compact typographic editable MB pill (pure right_to_left, never stretches)
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                let pill_fill = if is_focused { th.elevated } else { th.surface };
                                let pill_stroke = if is_focused { th.accent } else { th.border };

                                let pill_out = Frame::none()
                                    .fill(pill_fill)
                                    .stroke(Stroke::new(1.0_f32, pill_stroke))
                                    .rounding(Rounding::same(th.radius_control))
                                    .inner_margin(Margin::symmetric(10.0, 5.0))
                                    .show(ui, |ui| {
                                        ui.spacing_mut().item_spacing.x = 5.0;
                                        ui.label(
                                            RichText::new("MB")
                                                .font(FontId::new(11.0, FontFamily::Monospace))
                                                .color(th.muted),
                                        );
                                        let edit = egui::TextEdit::singleline(
                                            &mut self.target_mb_text,
                                        )
                                        .id(edit_id)
                                        .frame(false)
                                        .font(FontId::new(18.0, FontFamily::Monospace))
                                        .text_color(th.text)
                                        .horizontal_align(Align::RIGHT)
                                        .desired_width(64.0)
                                        .margin(Vec2::new(2.0, 0.0));
                                        ui.add(edit)
                                    });

                                let edit_resp = pill_out.inner;
                                let pill_rect = pill_out.response.rect;
                                let pill_interact = ui.interact(
                                    pill_rect,
                                    Id::new("monopress_target_mb_pill"),
                                    Sense::click(),
                                );

                                if !is_focused
                                    && (pill_interact.hovered() || edit_resp.hovered())
                                {
                                    ui.painter().rect_stroke(
                                        pill_rect,
                                        Rounding::same(th.radius_control),
                                        Stroke::new(1.0_f32, th.border_strong),
                                    );
                                }
                                if pill_interact.clicked() && !is_focused {
                                    ctx.memory_mut(|m| m.request_focus(edit_id));
                                }
                                pill_interact
                                    .on_hover_cursor(egui::CursorIcon::Text)
                                    .on_hover_text(lang.pick(
                                        "Введите вес в МБ или покрутите колёсико мыши",
                                        "Type target size in MB or scroll mouse wheel",
                                    ));

                                if edit_resp.changed() {
                                    let clean = self.target_mb_text.replace(',', ".");
                                    if let Ok(v) = clean.trim().parse::<f64>() {
                                        if v.is_finite()
                                            && (MIN_TARGET_MB..=MAX_TARGET_MB).contains(&v)
                                        {
                                            self.config.target_mb = v;
                                            dirty = true;
                                        }
                                    }
                                }
                                if edit_resp.lost_focus() {
                                    self.sync_target_mb_text();
                                }
                            });
                        });
                    });

                // Mouse-wheel adjustment anywhere over the target-size card
                if card_out.response.hovered() || ui.rect_contains_pointer(card_out.response.rect) {
                    let scroll_y = ctx.input(|i| i.raw_scroll_delta.y);
                    if scroll_y.abs() >= 0.5 {
                        let dir = if scroll_y > 0.0 { 1 } else { -1 };
                        self.config.target_mb =
                            step_target_mb(self.config.target_mb, dir, shift_held);
                        self.sync_target_mb_text();
                        dirty = true;
                    }
                }

                // Row 2: Full-width centered primary Compress / Cancel CTA
                ui.with_layout(Layout::top_down_justified(Align::Center), |ui| {
                    let cta_w = ui.available_width().max(120.0);
                    if is_encoding {
                        let cancel_btn = egui::Button::new(
                            RichText::new(lang.pick("Отмена", "Cancel"))
                                .font(FontId::new(12.5, FontFamily::Proportional))
                                .color(th.danger)
                                .strong(),
                        )
                        .fill(th.surface)
                        .stroke(Stroke::new(1.0_f32, th.danger))
                        .rounding(Rounding::same(th.radius_control))
                        .min_size(Vec2::new(cta_w, 38.0));
                        if ui.add(cancel_btn).clicked() {
                            self.worker.control.cancel_all();
                        }
                    } else {
                        let can_start = ready_count > 0 && self.tools.ffmpeg.is_some();
                        let cta_text = if ready_count > 0 {
                            format!("{} ({})", lang.pick("Сжать", "Compress"), ready_count)
                        } else {
                            lang.pick("Сжать", "Compress").to_string()
                        };
                        let cta_btn = egui::Button::new(
                            RichText::new(cta_text)
                                .font(FontId::new(12.5, FontFamily::Proportional))
                                .color(if can_start { th.accent_fg } else { th.muted })
                                .strong(),
                        )
                        .fill(if can_start { th.accent } else { th.elevated })
                        .stroke(Stroke::new(
                            1.0_f32,
                            if can_start { th.accent } else { th.border },
                        ))
                        .rounding(Rounding::same(th.radius_control))
                        .min_size(Vec2::new(cta_w, 38.0));
                        if ui.add_enabled(can_start, cta_btn).clicked() {
                            self.start_compression();
                        }
                    }
                });
            });

        if dirty {
            self.save_config();
        }
    }

    fn render_drop_overlay(&self, ctx: &egui::Context) {
        let lang = self.config.lang;
        let th = self.theme.tokens;
        let screen = ctx.screen_rect();
        let scrim = Color32::from_rgba_unmultiplied(th.bg.r(), th.bg.g(), th.bg.b(), 232);
        egui::Area::new(Id::new("monopress_drop_overlay"))
            .fixed_pos(screen.min)
            .order(egui::Order::Foreground)
            .interactable(false)
            .show(ctx, |ui| {
                let painter = ui.painter();
                painter.rect_filled(screen, Rounding::same(0.0), scrim);
                let inner = screen.shrink(14.0);
                paint_dashed_rounded_rect(painter, inner, th.radius_card, th.accent, 8.0, 6.0);
                painter.text(
                    screen.center(),
                    Align2::CENTER_CENTER,
                    lang.pick("Отпустите, чтобы добавить в очередь", "Drop to add to queue"),
                    FontId::new(14.5, FontFamily::Proportional),
                    th.text,
                );
            });
    }
}

impl eframe::App for MonopressApp {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        self.theme.tokens.clear_color()
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_background(ctx);
        self.write_fixture_snapshot();
        if self.shutdown_requested.swap(false, Ordering::SeqCst) {
            self.quit_app(ctx);
            return;
        }
        if self.force_quit {
            return;
        }

        if ctx.input(|i| i.viewport().close_requested()) && !self.force_quit {
            self.cleanup_for_exit();
            return;
        }

        let dropped = ctx.input(|i| i.raw.dropped_files.clone());
        if !dropped.is_empty() {
            let paths: Vec<PathBuf> = dropped.into_iter().filter_map(|f| f.path).collect();
            let added = self.enqueue_paths(&paths);
            if added == 0 && !paths.is_empty() {
                self.show_toast(self.config.lang.pick(
                    "Нет поддерживаемых видеофайлов",
                    "No supported video files",
                ));
            }
        }

        let queued_now = std::mem::take(&mut self.reveal_queued_this_frame);
        let mut is_vis = self.visible_flag.load(Ordering::Relaxed);

        if self.startup_stage >= 2 {
            if is_vis && !self.was_visible {
                self.was_visible = true;
                self.pending_reveal = true;
                self.dwm_applied = false;
            } else if !is_vis && self.was_visible {
                self.set_visible(ctx, false);
            } else if self.pending_reveal && is_vis && !queued_now {
                // Deferred strictly to Frame N+1 so a fresh frame is painted before showing the HWND.
                self.pending_reveal = false;
                self.reveal_now(ctx);
                self.repaint_burst = 3;
            }
        }

        let mut force_render_frame = false;
        if self.startup_stage == 0 {
            force_render_frame = true;
            self.startup_stage = 1;
            if self.hide_after_first_frame {
                self.was_visible = false;
                self.visible_flag.store(false, Ordering::Relaxed);
                is_vis = false;
            }
            ctx.request_repaint();
        } else if self.startup_stage == 1 {
            self.startup_stage = 2;
            if self.hide_after_first_frame {
                self.hide_after_first_frame = false;
                self.was_visible = false;
                self.visible_flag.store(false, Ordering::Relaxed);
                hide_hwnd(self.hwnd);
                return;
            }
            self.reveal_now(ctx);
            self.was_visible = true;
            self.repaint_burst = 2;
        }

        if is_vis && !self.pending_reveal && !self.dwm_applied {
            apply_dwm_style_for_theme(
                self.hwnd,
                self.theme.tokens.is_dark,
                self.theme.tokens.border_colorref(),
            );
            self.dwm_applied = true;
        }

        if is_vis && !self.pending_reveal {
            self.theme.poll(ctx, self.hwnd);
            if ctx.input(|i| i.key_pressed(Key::Escape))
                && !ctx.wants_keyboard_input()
                && !self.updater.snapshot().modal_open
            {
                if self.show_settings {
                    self.show_settings = false;
                } else if self.tray.is_some() {
                    self.set_visible(ctx, false);
                    is_vis = false;
                }
            }
            handle_frameless_resize(ctx);
        }

        if !is_vis && !force_render_frame {
            return;
        }

        let mut toast_repaint_in: Option<Duration> = None;
        if let Some((_, t)) = &self.status_toast {
            let elapsed = t.elapsed();
            if elapsed >= Duration::from_millis(3200) {
                self.status_toast = None;
            } else {
                toast_repaint_in = Some(Duration::from_millis(3200) - elapsed);
            }
        }

        self.render_top_bar(ctx);
        self.render_bottom_panel(ctx);

        egui::CentralPanel::default()
            .frame(
                Frame::none()
                    .fill(self.theme.tokens.bg)
                    .inner_margin(Margin::symmetric(14.0, 10.0)),
            )
            .show(ctx, |ui| {
                if self.show_settings {
                    self.render_settings_drawer(ui);
                    ui.add_space(8.0);
                }

                if self.encoders.probed && self.tools.ffmpeg.is_none() {
                    self.render_ffmpeg_missing_banner(ui);
                    ui.add_space(8.0);
                }

                if self.queue.is_empty() {
                    self.render_empty_state(ui);
                } else {
                    self.render_queue_list(ui, ctx);
                }
            });

        if ctx.input(|i| !i.raw.hovered_files.is_empty()) {
            self.render_drop_overlay(ctx);
        }

        if let Some((ref msg, _)) = self.status_toast {
            toast_overlay(ctx, "monopress_toast", msg);
        }

        let mut restart_for_update = false;
        let is_ru = self.config.lang == crate::i18n::Lang::Ru;
        update_modal_overlay(ctx, &self.updater, "mono.press", is_ru, || {
            restart_for_update = true;
        });
        if restart_for_update {
            self.quit_app(ctx);
            return;
        }

        if self.pending_reveal {
            ctx.request_repaint();
            wake_hidden_hwnd(self.hwnd);
        } else if self.startup_stage < 2 {
            ctx.request_repaint();
        } else if self.repaint_burst > 0 {
            self.repaint_burst -= 1;
            ctx.request_repaint();
        } else if let Some(delay) = toast_repaint_in {
            ctx.request_repaint_after(delay);
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.cleanup_for_exit();
    }
}

// ---------------------------------------------------------------------------
// Inline Trimmer Drawer (6-frame filmstrip + dual range handles + time inputs)
// ---------------------------------------------------------------------------

fn render_inline_trimmer(
    ui: &mut egui::Ui,
    ctx: &egui::Context,
    item: &mut QueueItem,
    lang: crate::i18n::Lang,
) {
    let th = active_tokens(ctx);
    let total = item.total_duration();
    if total < MIN_TRIM_DURATION_SEC {
        return;
    }
    let show_h = total >= 3600.0;
    let mut start = item
        .edits
        .trim_start
        .unwrap_or(0.0)
        .clamp(0.0, (total - MIN_TRIM_DURATION_SEC).max(0.0));
    let mut end = item
        .edits
        .trim_end
        .unwrap_or(total)
        .clamp((start + MIN_TRIM_DURATION_SEC).min(total), total);

    ui.add_space(4.0);
    ui.painter().hline(
        ui.available_rect_before_wrap().x_range(),
        ui.cursor().top(),
        Stroke::new(1.0_f32, th.border),
    );
    ui.add_space(6.0);

    // 1. Filmstrip timeline + dual-handle range slider
    let track_h = 38.0;
    let (rect, resp) = ui.allocate_exact_size(
        Vec2::new(ui.available_width(), track_h),
        Sense::click_and_drag(),
    );
    let painter = ui.painter();

    painter.rect(
        rect,
        Rounding::same(th.radius_card),
        th.bg,
        Stroke::new(1.0_f32, th.border_strong),
    );

    let inner = rect.shrink(1.0);
    if let Some(ref tex) = item.filmstrip_tex {
        painter.image(
            tex.id(),
            inner,
            Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
            Color32::from_rgba_unmultiplied(255, 255, 255, 255),
        );
    } else {
        // Subtle 6-tile placeholder while FFmpeg extracts frames (~180ms)
        let tile_w = inner.width() / 6.0;
        for i in 0..6 {
            let x = inner.left() + i as f32 * tile_w;
            let fill = if i % 2 == 0 { th.surface } else { th.elevated };
            painter.rect_filled(
                Rect::from_min_size(Pos2::new(x + 0.5, inner.top()), Vec2::new(tile_w - 1.0, inner.height())),
                Rounding::ZERO,
                fill,
            );
        }
    }

    // Handle pointer interaction (drag nearest handle; lock side for entire drag)
    let drag_id = Id::new(("trim_drag_side", item.id));
    let mut changed = false;

    if resp.drag_started() || resp.clicked() {
        if let Some(pos) = resp.interact_pointer_pos() {
            let frac = ((pos.x - inner.left()) / inner.width().max(1.0)).clamp(0.0, 1.0) as f64;
            let t = frac * total;
            let side: u8 = if (t - start).abs() <= (t - end).abs() {
                1
            } else {
                2
            };
            ctx.data_mut(|d| d.insert_temp(drag_id, side));
            if side == 1 {
                start = t.clamp(0.0, (end - MIN_TRIM_DURATION_SEC).max(0.0));
            } else {
                end = t.clamp((start + MIN_TRIM_DURATION_SEC).min(total), total);
            }
            changed = true;
        }
    } else if resp.dragged() {
        if let (Some(pos), Some(side)) = (
            resp.interact_pointer_pos(),
            ctx.data(|d| d.get_temp::<u8>(drag_id)),
        ) {
            let frac = ((pos.x - inner.left()) / inner.width().max(1.0)).clamp(0.0, 1.0) as f64;
            let t = frac * total;
            if side == 1 {
                start = t.clamp(0.0, (end - MIN_TRIM_DURATION_SEC).max(0.0));
            } else {
                end = t.clamp((start + MIN_TRIM_DURATION_SEC).min(total), total);
            }
            changed = true;
        }
    }
    if resp.drag_stopped() {
        ctx.data_mut(|d| d.remove::<u8>(drag_id));
    }
    if resp.hovered() || resp.dragged() {
        ctx.set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
    }

    // Paint dimmed masks outside [start, end], accent selection frame, and handles
    let x_l = inner.left() + (start / total) as f32 * inner.width();
    let x_r = inner.left() + (end / total) as f32 * inner.width();
    let dim = Color32::from_rgba_unmultiplied(th.bg.r(), th.bg.g(), th.bg.b(), 185);

    if x_l > inner.left() {
        painter.rect_filled(
            Rect::from_min_max(inner.min, Pos2::new(x_l, inner.bottom())),
            Rounding::ZERO,
            dim,
        );
    }
    if x_r < inner.right() {
        painter.rect_filled(
            Rect::from_min_max(Pos2::new(x_r, inner.top()), inner.max),
            Rounding::ZERO,
            dim,
        );
    }

    // Top & bottom selection border
    painter.line_segment(
        [Pos2::new(x_l, inner.top() + 1.0), Pos2::new(x_r, inner.top() + 1.0)],
        Stroke::new(2.0_f32, th.accent),
    );
    painter.line_segment(
        [Pos2::new(x_l, inner.bottom() - 1.0), Pos2::new(x_r, inner.bottom() - 1.0)],
        Stroke::new(2.0_f32, th.accent),
    );

    // Left & right handles
    let hw = 8.0;
    for hx in [x_l, x_r] {
        let hrect = Rect::from_min_max(
            Pos2::new((hx - hw * 0.5).max(rect.left()), rect.top()),
            Pos2::new((hx + hw * 0.5).min(rect.right()), rect.bottom()),
        );
        painter.rect_filled(hrect, Rounding::same(3.0), th.accent);
        painter.line_segment(
            [
                Pos2::new(hrect.center().x, hrect.center().y - 6.0),
                Pos2::new(hrect.center().x, hrect.center().y + 6.0),
            ],
            Stroke::new(1.4_f32, th.accent_fg),
        );
    }

    if changed {
        apply_trim_bounds(item, start, end, total);
    }

    ui.add_space(5.0);

    // 2. Manual Start / End inputs (with mouse-wheel fine tuning) + Duration + Reset
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 5.0;

        let wheel_tip = lang.pick(
            "Колесо мыши: ±1с (Shift ±0.1с, Ctrl ±5с)",
            "Mouse wheel: ±1s (Shift ±0.1s, Ctrl ±5s)",
        );

        let start_edit = egui::TextEdit::singleline(&mut item.trim_start_text)
            .font(FontId::new(10.5, FontFamily::Monospace))
            .desired_width(if show_h { 64.0 } else { 50.0 })
            .margin(Vec2::new(5.0, 2.0));
        let r_start = ui.add(start_edit).on_hover_text(format!(
            "{} · {}",
            lang.trim_start_lbl(),
            wheel_tip
        ));

        if r_start.hovered() {
            let delta = wheel_time_step(ctx);
            if delta.abs() > 0.0 {
                let next_s = (start + delta).clamp(0.0, (end - MIN_TRIM_DURATION_SEC).max(0.0));
                apply_trim_bounds(item, next_s, end, total);
                start = next_s;
            }
        }
        if r_start.lost_focus() || (r_start.has_focus() && ctx.input(|i| i.key_pressed(Key::Enter)))
        {
            if let Some(parsed) = parse_timecode(&item.trim_start_text) {
                if parsed < end - MIN_TRIM_DURATION_SEC + 1e-6 && parsed >= 0.0 {
                    apply_trim_bounds(item, parsed, end, total);
                    start = parsed;
                } else {
                    item.sync_trim_texts();
                }
            } else {
                item.sync_trim_texts();
            }
        }

        ui.label(
            RichText::new("–")
                .font(FontId::new(10.5, FontFamily::Monospace))
                .color(th.muted),
        );

        let end_edit = egui::TextEdit::singleline(&mut item.trim_end_text)
            .font(FontId::new(10.5, FontFamily::Monospace))
            .desired_width(if show_h { 64.0 } else { 50.0 })
            .margin(Vec2::new(5.0, 2.0));
        let r_end = ui
            .add(end_edit)
            .on_hover_text(format!("{} · {}", lang.trim_end_lbl(), wheel_tip));

        if r_end.hovered() {
            let delta = wheel_time_step(ctx);
            if delta.abs() > 0.0 {
                let next_e = (end + delta).clamp((start + MIN_TRIM_DURATION_SEC).min(total), total);
                apply_trim_bounds(item, start, next_e, total);
                end = next_e;
            }
        }
        if r_end.lost_focus() || (r_end.has_focus() && ctx.input(|i| i.key_pressed(Key::Enter))) {
            if let Some(parsed) = parse_timecode(&item.trim_end_text) {
                if parsed > start + MIN_TRIM_DURATION_SEC - 1e-6 && parsed <= total + 0.05 {
                    let clamped_e = parsed.min(total);
                    apply_trim_bounds(item, start, clamped_e, total);
                    end = clamped_e;
                } else {
                    item.sync_trim_texts();
                }
            } else {
                item.sync_trim_texts();
            }
        }

        let eff = (end - start).max(MIN_TRIM_DURATION_SEC);
        ui.label(
            RichText::new(format!(
                "{}: {}",
                lang.trim_total_lbl(),
                format_timecode(eff, show_h)
            ))
            .font(FontId::new(10.5, FontFamily::Monospace))
            .color(th.muted),
        );

        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if subtle_link_btn(ui, lang.trim_reset_lbl()) {
                item.edits.trim_start = None;
                item.edits.trim_end = None;
                item.sync_trim_texts();
                item.on_edited();
            }
        });
    });

    ui.add_space(3.0);

    // 3. Fast lossless stream copy option (`-c copy`)
    if ui
        .checkbox(
            &mut item.edits.stream_copy,
            RichText::new(lang.stream_copy_lbl())
                .font(FontId::new(10.5, FontFamily::Proportional))
                .color(th.muted),
        )
        .on_hover_text(lang.pick(
            "Мгновенная обрезка (-c copy) без сжатия и потери качества (точность по ключевым кадрам)",
            "Instant lossless trim (-c copy) without re-encoding (keyframe-aligned)",
        ))
        .changed()
    {
        item.on_edited();
    }
}

fn apply_trim_bounds(item: &mut QueueItem, start: f64, end: f64, total: f64) {
    let start_c = start.clamp(0.0, (total - MIN_TRIM_DURATION_SEC).max(0.0));
    let end_c = end.clamp((start_c + MIN_TRIM_DURATION_SEC).min(total), total);
    if start_c <= 0.01 && (total - end_c) <= 0.01 {
        item.edits.trim_start = None;
        item.edits.trim_end = None;
    } else {
        item.edits.trim_start = Some((start_c * 10.0).round() / 10.0);
        item.edits.trim_end = Some((end_c * 10.0).round() / 10.0);
    }
    item.sync_trim_texts();
    item.on_edited();
}

fn wheel_time_step(ctx: &egui::Context) -> f64 {
    let (scroll_y, mods) = ctx.input(|i| (i.raw_scroll_delta.y, i.modifiers));
    if scroll_y.abs() < 0.5 {
        return 0.0;
    }
    let dir = if scroll_y > 0.0 { 1.0 } else { -1.0 };
    let step = if mods.ctrl {
        5.0
    } else if mods.shift {
        0.1
    } else {
        1.0
    };
    dir * step
}

// ---------------------------------------------------------------------------
// Neutral Studio UI helpers (Design 2C + ghost vector icons)
// ---------------------------------------------------------------------------

fn step_target_mb(current: f64, dir: i32, fine: bool) -> f64 {
    let next = if fine {
        let step = if current < 10.0 || (dir < 0 && current <= 10.0) {
            0.5
        } else {
            1.0
        };
        current + step * (dir as f64)
    } else if dir > 0 {
        if current < 1.0 {
            1.0
        } else {
            let step = if current < 10.0 {
                1.0
            } else if current < 50.0 {
                5.0
            } else if current < 200.0 {
                10.0
            } else {
                50.0
            };
            ((current / step).floor() + 1.0) * step
        }
    } else {
        let step = if current <= 1.0 {
            0.5
        } else if current <= 10.0 {
            1.0
        } else if current <= 50.0 {
            5.0
        } else if current <= 200.0 {
            10.0
        } else {
            50.0
        };
        ((current / step).ceil() - 1.0) * step
    };
    let rounded = (next * 10.0).round() / 10.0;
    rounded.clamp(MIN_TARGET_MB, MAX_TARGET_MB)
}

fn ghost_text_btn(
    ui: &mut egui::Ui,
    text: &str,
    font_size: f32,
    active: bool,
    enabled: bool,
    tooltip: &str,
) -> bool {
    let th = active_tokens(ui.ctx());
    let w = if text.len() > 2 { 30.0 } else { 24.0 };
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 24.0), sense);
    let hovered = enabled && resp.hovered();

    let p = ui.painter();
    if active {
        p.rect(
            rect,
            Rounding::same(th.radius_control),
            th.elevated,
            Stroke::new(1.0_f32, th.border),
        );
    } else if hovered {
        p.rect_filled(rect, Rounding::same(th.radius_control), th.elevated);
    }

    let col = if !enabled {
        th.muted.gamma_multiply(0.45)
    } else if active || hovered {
        th.text
    } else {
        th.muted
    };
    p.text(
        rect.center(),
        Align2::CENTER_CENTER,
        text,
        FontId::new(font_size, FontFamily::Monospace),
        col,
    );

    let r = if enabled {
        resp.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        resp
    };
    r.on_hover_text(tooltip).clicked() && enabled
}

fn scissors_icon_btn(ui: &mut egui::Ui, active: bool, enabled: bool, tooltip: &str) -> bool {
    let th = active_tokens(ui.ctx());
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(24.0), sense);
    let hovered = enabled && resp.hovered();
    let p = ui.painter();
    if active {
        p.rect(
            rect,
            Rounding::same(th.radius_control),
            th.elevated,
            Stroke::new(1.0_f32, th.border),
        );
    } else if hovered {
        p.rect_filled(rect, Rounding::same(th.radius_control), th.elevated);
    }
    let col = if !enabled {
        th.muted.gamma_multiply(0.45)
    } else if active || hovered {
        th.text
    } else {
        th.muted
    };
    let c = rect.center();
    let st = Stroke::new(1.3_f32, col);
    // Two handle rings on left + crossed blades to right
    p.circle_stroke(Pos2::new(c.x - 4.0, c.y - 3.6), 2.1, st);
    p.circle_stroke(Pos2::new(c.x - 4.0, c.y + 3.6), 2.1, st);
    p.line_segment(
        [Pos2::new(c.x - 2.1, c.y + 2.2), Pos2::new(c.x + 5.5, c.y - 4.5)],
        st,
    );
    p.line_segment(
        [Pos2::new(c.x - 2.1, c.y - 2.2), Pos2::new(c.x + 5.5, c.y + 4.5)],
        st,
    );

    let r = if enabled {
        resp.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        resp
    };
    r.on_hover_text(tooltip).clicked() && enabled
}

fn speaker_icon_btn(
    ui: &mut egui::Ui,
    muted: bool,
    accent_active: bool,
    enabled: bool,
    tooltip: &str,
) -> bool {
    let th = active_tokens(ui.ctx());
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(24.0), sense);
    let hovered = enabled && resp.hovered();
    let p = ui.painter();
    if accent_active {
        p.rect(
            rect,
            Rounding::same(th.radius_control),
            th.elevated,
            Stroke::new(1.0_f32, th.border),
        );
    } else if hovered {
        p.rect_filled(rect, Rounding::same(th.radius_control), th.elevated);
    }
    let col = if !enabled {
        th.muted.gamma_multiply(0.45)
    } else if accent_active || hovered {
        th.text
    } else {
        th.muted
    };
    let c = rect.center();
    let st = Stroke::new(1.3_f32, col);
    // Speaker body + cone
    let cone = vec![
        Pos2::new(c.x - 5.5, c.y - 2.0),
        Pos2::new(c.x - 2.8, c.y - 2.0),
        Pos2::new(c.x + 0.4, c.y - 4.6),
        Pos2::new(c.x + 0.4, c.y + 4.6),
        Pos2::new(c.x - 2.8, c.y + 2.0),
        Pos2::new(c.x - 5.5, c.y + 2.0),
    ];
    p.add(egui::Shape::closed_line(cone, st));
    if muted {
        p.line_segment(
            [Pos2::new(c.x + 2.6, c.y - 2.4), Pos2::new(c.x + 6.4, c.y + 2.4)],
            st,
        );
        p.line_segment(
            [Pos2::new(c.x + 6.4, c.y - 2.4), Pos2::new(c.x + 2.6, c.y + 2.4)],
            st,
        );
    } else {
        p.line_segment(
            [Pos2::new(c.x + 3.0, c.y - 2.2), Pos2::new(c.x + 3.0, c.y + 2.2)],
            st,
        );
        p.line_segment(
            [Pos2::new(c.x + 5.2, c.y - 3.8), Pos2::new(c.x + 5.2, c.y + 3.8)],
            st,
        );
    }

    let r = if enabled {
        resp.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        resp
    };
    r.on_hover_text(tooltip).clicked() && enabled
}

fn copy_file_icon_btn(ui: &mut egui::Ui, tooltip: &str) -> bool {
    let th = active_tokens(ui.ctx());
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(24.0), Sense::click());
    let hovered = resp.hovered();
    let p = ui.painter();
    if hovered {
        p.rect_filled(rect, Rounding::same(th.radius_control), th.elevated);
    }
    let col = if hovered { th.text } else { th.muted };
    let st = Stroke::new(1.25_f32, col);
    let c = rect.center();
    // Back sheet
    p.rect_stroke(
        Rect::from_min_size(Pos2::new(c.x - 4.8, c.y - 5.0), Vec2::new(6.8, 7.6)),
        Rounding::same(1.5),
        st,
    );
    // Front sheet
    let front = Rect::from_min_size(Pos2::new(c.x - 1.8, c.y - 2.2), Vec2::new(6.8, 7.6));
    p.rect_filled(
        front,
        Rounding::same(1.5),
        if hovered { th.elevated } else { th.surface },
    );
    p.rect_stroke(front, Rounding::same(1.5), st);

    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(tooltip)
        .clicked()
}

fn subtle_link_btn(ui: &mut egui::Ui, text: &str) -> bool {
    let th = active_tokens(ui.ctx());
    let font = FontId::new(10.5, FontFamily::Monospace);
    let galley = ui
        .painter()
        .layout_no_wrap(text.to_string(), font, Color32::PLACEHOLDER);
    let (rect, resp) = ui.allocate_exact_size(galley.size() + Vec2::new(4.0, 2.0), Sense::click());
    let col = if resp.hovered() { th.text } else { th.muted };
    ui.painter()
        .galley(rect.min + Vec2::new(2.0, 1.0), galley, col);
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
        .clicked()
}

fn setting_label(ui: &mut egui::Ui, text: &str) {
    let th = active_tokens(ui.ctx());
    ui.add_sized(
        [62.0, 18.0],
        egui::Label::new(
            RichText::new(text)
                .font(FontId::new(11.0, FontFamily::Proportional))
                .color(th.muted),
        ),
    );
}

fn pill_toggle(ui: &mut egui::Ui, label: &str, active: bool) -> bool {
    let th = active_tokens(ui.ctx());
    let btn = egui::Button::new(
        RichText::new(label)
            .font(FontId::new(10.5, FontFamily::Monospace))
            .color(if active { th.accent_fg } else { th.muted }),
    )
    .fill(if active { th.accent } else { th.surface })
    .stroke(Stroke::new(
        1.0_f32,
        if active { th.accent } else { th.border },
    ))
    .rounding(Rounding::same(th.radius_kbd))
    .min_size(Vec2::new(0.0, 22.0));
    ui.add(btn).clicked()
}

fn pill_toggle_enabled(
    ui: &mut egui::Ui,
    label: &str,
    active: bool,
    enabled: bool,
    tooltip: &str,
) -> bool {
    let th = active_tokens(ui.ctx());
    let btn = egui::Button::new(
        RichText::new(label)
            .font(FontId::new(10.5, FontFamily::Monospace))
            .color(if active && enabled {
                th.accent_fg
            } else {
                th.muted
            }),
    )
    .fill(if active && enabled {
        th.accent
    } else {
        th.surface
    })
    .stroke(Stroke::new(
        1.0_f32,
        if active && enabled {
            th.accent
        } else {
            th.border
        },
    ))
    .rounding(Rounding::same(th.radius_kbd))
    .min_size(Vec2::new(0.0, 22.0));
    ui.add_enabled(enabled, btn)
        .on_hover_text(tooltip)
        .on_disabled_hover_text(tooltip)
        .clicked()
}

fn pill_button(ui: &mut egui::Ui, label: &str) -> bool {
    let th = active_tokens(ui.ctx());
    let btn = egui::Button::new(
        RichText::new(label)
            .font(FontId::new(10.5, FontFamily::Monospace))
            .color(th.text),
    )
    .fill(th.surface)
    .stroke(Stroke::new(1.0_f32, th.border))
    .rounding(Rounding::same(th.radius_kbd))
    .min_size(Vec2::new(0.0, 22.0));
    ui.add(btn).clicked()
}

fn gear_icon_button(ui: &mut egui::Ui, active: bool, tooltip: &str) -> bool {
    let th = active_tokens(ui.ctx());
    let size = Vec2::splat(24.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    let hovered = resp.hovered();
    let p = ui.painter();
    if active {
        p.rect(
            rect,
            Rounding::same(th.radius_control),
            th.elevated,
            Stroke::new(1.0_f32, th.border),
        );
    } else if hovered {
        p.rect_filled(rect, Rounding::same(th.radius_control), th.elevated);
    }
    let fg = if active || hovered { th.text } else { th.muted };

    let c = rect.center();
    let r_inner = 3.0_f32;
    let r_tooth_in = 4.0_f32;
    let r_tooth_out = 6.0_f32;
    p.circle_stroke(c, r_inner, Stroke::new(1.4_f32, fg));
    for i in 0..6 {
        let ang = (i as f32) * std::f32::consts::TAU / 6.0;
        let dx = ang.cos();
        let dy = ang.sin();
        p.line_segment(
            [
                Pos2::new(c.x + dx * r_tooth_in, c.y + dy * r_tooth_in),
                Pos2::new(c.x + dx * r_tooth_out, c.y + dy * r_tooth_out),
            ],
            Stroke::new(1.7_f32, fg),
        );
    }

    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(tooltip)
        .clicked()
}

fn paint_compress_glyph(painter: &egui::Painter, rect: Rect, color: Color32) {
    let c = rect.center();
    let w = rect.width();
    let h = rect.height();
    let st = Stroke::new(2.0_f32, color);

    painter.line_segment(
        [
            Pos2::new(rect.left() + w * 0.22, c.y),
            Pos2::new(rect.right() - w * 0.22, c.y),
        ],
        st,
    );
    painter.line_segment(
        [
            Pos2::new(rect.left() + w * 0.30, rect.top() + h * 0.18),
            Pos2::new(c.x, rect.top() + h * 0.36),
        ],
        st,
    );
    painter.line_segment(
        [
            Pos2::new(c.x, rect.top() + h * 0.36),
            Pos2::new(rect.right() - w * 0.30, rect.top() + h * 0.18),
        ],
        st,
    );
    painter.line_segment(
        [
            Pos2::new(rect.left() + w * 0.30, rect.bottom() - h * 0.18),
            Pos2::new(c.x, rect.bottom() - h * 0.36),
        ],
        st,
    );
    painter.line_segment(
        [
            Pos2::new(c.x, rect.bottom() - h * 0.36),
            Pos2::new(rect.right() - w * 0.30, rect.bottom() - h * 0.18),
        ],
        st,
    );
}

fn paint_dashed_rounded_rect(
    painter: &egui::Painter,
    rect: Rect,
    radius: f32,
    color: Color32,
    dash: f32,
    gap: f32,
) {
    let st = Stroke::new(1.2_f32, color);
    let r = radius.min(rect.width() * 0.5).min(rect.height() * 0.5);

    draw_dashed_line(
        painter,
        Pos2::new(rect.left() + r, rect.top()),
        Pos2::new(rect.right() - r, rect.top()),
        dash,
        gap,
        st,
    );
    draw_dashed_line(
        painter,
        Pos2::new(rect.left() + r, rect.bottom()),
        Pos2::new(rect.right() - r, rect.bottom()),
        dash,
        gap,
        st,
    );
    draw_dashed_line(
        painter,
        Pos2::new(rect.left(), rect.top() + r),
        Pos2::new(rect.left(), rect.bottom() - r),
        dash,
        gap,
        st,
    );
    draw_dashed_line(
        painter,
        Pos2::new(rect.right(), rect.top() + r),
        Pos2::new(rect.right(), rect.bottom() - r),
        dash,
        gap,
        st,
    );

    let corners = [
        (
            Pos2::new(rect.left() + r, rect.top() + r),
            std::f32::consts::PI,
            1.5 * std::f32::consts::PI,
        ),
        (
            Pos2::new(rect.right() - r, rect.top() + r),
            1.5 * std::f32::consts::PI,
            2.0 * std::f32::consts::PI,
        ),
        (
            Pos2::new(rect.right() - r, rect.bottom() - r),
            0.0,
            0.5 * std::f32::consts::PI,
        ),
        (
            Pos2::new(rect.left() + r, rect.bottom() - r),
            0.5 * std::f32::consts::PI,
            std::f32::consts::PI,
        ),
    ];
    for (center, a0, a1) in corners {
        let steps = 6;
        let mut pts = Vec::with_capacity(steps + 1);
        for i in 0..=steps {
            let t = a0 + (a1 - a0) * (i as f32 / steps as f32);
            pts.push(Pos2::new(center.x + r * t.cos(), center.y + r * t.sin()));
        }
        painter.add(egui::Shape::line(pts, st));
    }
}

fn draw_dashed_line(
    painter: &egui::Painter,
    a: Pos2,
    b: Pos2,
    dash: f32,
    gap: f32,
    stroke: Stroke,
) {
    let delta = b - a;
    let len = delta.length();
    if len <= 0.1 {
        return;
    }
    let dir = delta / len;
    let mut dist = 0.0;
    while dist < len {
        let seg_end = (dist + dash).min(len);
        painter.line_segment([a + dir * dist, a + dir * seg_end], stroke);
        dist += dash + gap;
    }
}

fn savings_percent(orig: u64, new_size: u64) -> String {
    if orig == 0 {
        return "0%".to_string();
    }
    let diff = ((new_size as f64 - orig as f64) / orig as f64 * 100.0).round() as i64;
    if diff <= 0 {
        format!("{}%", diff)
    } else {
        format!("+{}%", diff)
    }
}

fn format_mb_input(v: f64) -> String {
    if (v - v.round()).abs() < 0.01 {
        format!("{}", v.round() as i64)
    } else {
        format!("{:.1}", v)
    }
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

fn truncate_middle(s: &str, max: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= max {
        return s.to_string();
    }
    let keep = (max.saturating_sub(1)) / 2;
    let head: String = chars[..keep].iter().collect();
    let tail: String = chars[chars.len() - keep..].iter().collect();
    format!("{}…{}", head, tail)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_ipc_items_wait_for_a_new_explicit_batch() {
        let item = |id| QueueItem {
            id, input_path: PathBuf::from(format!("clip-{id}.mp4")), display_name: String::new(),
            file_size: 1, media: Some(MediaInfo::default()), status: ItemStatus::Queued,
            output_path: None, log: None, show_log: false, edits: ItemEdits::default(),
            trim_expanded: false, trim_start_text: String::new(), trim_end_text: String::new(),
            filmstrip_requested: false, filmstrip_tex: None,
        };
        let queue = vec![item(1), item(2)];
        let mut approved = HashSet::from([1]);
        assert_eq!(next_batch_index(&queue, &approved), Some(0));
        approved.remove(&1);
        assert_eq!(next_batch_index(&queue, &approved), None);
        approved.insert(2);
        assert_eq!(next_batch_index(&queue, &approved), Some(1));
    }


    #[test]
    fn step_target_mb_follows_clean_grid_and_clamps() {
        assert!((step_target_mb(10.0, 1, false) - 15.0).abs() < 1e-6);
        assert!((step_target_mb(10.0, -1, false) - 9.0).abs() < 1e-6);
        assert!((step_target_mb(20.0, 1, false) - 25.0).abs() < 1e-6);
        assert!((step_target_mb(20.0, -1, false) - 15.0).abs() < 1e-6);
        assert!((step_target_mb(20.0, 1, true) - 21.0).abs() < 1e-6);
        assert!((step_target_mb(20.0, -1, true) - 19.0).abs() < 1e-6);
        assert!((step_target_mb(1.0, -1, false) - 0.5).abs() < 1e-6);
        assert!((step_target_mb(0.5, -1, false) - 0.5).abs() < 1e-6);
        assert!((step_target_mb(0.5, 1, false) - 1.0).abs() < 1e-6);
        assert!((step_target_mb(12.3, 1, false) - 15.0).abs() < 1e-6);
        assert!((step_target_mb(12.3, -1, false) - 10.0).abs() < 1e-6);
        assert!((step_target_mb(50.0, 1, false) - 60.0).abs() < 1e-6);
        assert!((step_target_mb(50.0, -1, false) - 45.0).abs() < 1e-6);
        assert!((step_target_mb(10.0, 1, true) - 11.0).abs() < 1e-6);
        assert!((step_target_mb(10.0, -1, true) - 9.5).abs() < 1e-6);
    }
}
