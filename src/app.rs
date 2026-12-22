use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Align, Align2, Color32, FontFamily, FontId, Frame, Id, Key, Layout, Margin, Pos2, Rect,
    RichText, Rounding, ScrollArea, Sense, Stroke, Vec2, ViewportCommand,
};
use mono_core::theme::{
    clear_color, configure_fonts_and_style, handle_frameless_resize, BAR_EMPTY, BG_CANVAS, BG_CARD,
    BG_HOVER, BG_SURFACE, BORDER_STRONG, BORDER_SUBTLE, TEXT_MUTED, TEXT_PRIMARY, TEXT_SECONDARY,
};
use mono_core::updater::UpdaterHandle;
use mono_core::widgets::{mini_tag, mono_card, toast_overlay, update_badge_button};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

use crate::config::{
    AppConfig, AudioOption, CompressMode, FpsOption, OutputSuffix, ScaleOption, SpeedPreset,
    VideoCodec,
};
use crate::encoder::{build_encode_plan, estimate_encode, AvailableEncoders};
use crate::probe::{format_bytes, format_duration, MediaInfo, ToolPaths};
use crate::tray::{AppTray, TrayAction};
use crate::win::{
    apply_dwm_style, collect_video_files, drain_ipc_paths, hide_hwnd, is_autostart_enabled,
    is_context_menu_enabled, is_window_visible, open_folder, open_in_explorer, park_hwnd_offscreen,
    pick_folder, pick_video_files, position_hwnd_on_cursor_monitor, set_autostart,
    set_context_menu, should_hide_child_tray, show_hwnd_on_cursor_monitor, spawn_hidden_poll_guard,
    wake_hidden_hwnd, SingleInstanceGuard,
};
use crate::worker::{EncodeCmd, EncodeJob, ProbeCmd, WorkerEvent, WorkerHandle};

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

#[derive(Debug, Clone)]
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
}

enum InstanceSignal {
    WakeAndDrainIpc,
}

pub struct MonopressApp {
    config: AppConfig,
    target_mb_text: String,
    tools: ToolPaths,
    encoders: AvailableEncoders,
    worker: WorkerHandle,
    queue: Vec<QueueItem>,
    next_item_id: u64,

    show_settings: bool,
    autostart_cached: bool,
    context_menu_cached: bool,
    status_toast: Option<(String, Instant)>,

    _instance_guard: Arc<SingleInstanceGuard>,
    instance_rx: Receiver<InstanceSignal>,
    tray: Option<AppTray>,
    updater: UpdaterHandle,
    visible_flag: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,
    check_updates_flag: Arc<AtomicBool>,

    hwnd: isize,
    dwm_applied: bool,
    startup_stage: u8,
    hide_after_first_frame: bool,
    was_visible: bool,
    pending_reveal: bool,
    repaint_burst: u8,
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
    ) -> Self {
        configure_fonts_and_style(
            &cc.egui_ctx,
            include_bytes!("../assets/fonts/Inter-Regular.ttf"),
            include_bytes!("../assets/fonts/JetBrainsMono-Regular.ttf"),
        );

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
            apply_dwm_style(hwnd);
        }

        let visible_flag = Arc::new(AtomicBool::new(!start_minimized));
        let stop_flag = Arc::new(AtomicBool::new(false));
        let check_updates_flag = Arc::new(AtomicBool::new(config.check_updates));

        let worker = WorkerHandle::spawn(cc.egui_ctx.clone());
        let _ = worker.probe_tx.send(ProbeCmd::DetectAll {
            custom_ffmpeg_dir: config.custom_ffmpeg_dir.clone(),
        });

        let tray = if should_hide_child_tray() {
            None
        } else {
            AppTray::new(cc.egui_ctx.clone(), visible_flag.clone(), hwnd, config.lang).ok()
        };

        let updater = {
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
                while !stop.load(Ordering::Relaxed) {
                    if g.wait_show_requested(200) {
                        if stop.load(Ordering::Relaxed) {
                            break;
                        }
                        vis.store(true, Ordering::Relaxed);
                        let _ = inst_tx.send(InstanceSignal::WakeAndDrainIpc);
                        wake_hidden_hwnd(hwnd);
                        ctx_i.request_repaint();
                    }
                }
            });
        }

        spawn_hidden_poll_guard(
            hwnd,
            {
                let v = visible_flag.clone();
                move || v.load(Ordering::Relaxed)
            },
            {
                let s = stop_flag.clone();
                move || s.load(Ordering::Relaxed)
            },
        );

        let target_mb_text = format_mb_input(config.target_mb);
        let autostart_cached = is_autostart_enabled();
        let context_menu_cached = is_context_menu_enabled();

        let mut app = Self {
            config,
            target_mb_text,
            tools: ToolPaths::default(),
            encoders: AvailableEncoders::default(),
            worker,
            queue: Vec::new(),
            next_item_id: 1,
            show_settings: false,
            autostart_cached,
            context_menu_cached,
            status_toast: None,
            _instance_guard: guard,
            instance_rx,
            tray,
            updater,
            visible_flag,
            stop_flag,
            check_updates_flag,
            hwnd,
            dwm_applied: !start_minimized,
            startup_stage: 0,
            hide_after_first_frame: start_minimized,
            was_visible: !start_minimized,
            pending_reveal: false,
            repaint_burst: 2,
            force_quit: false,
            manual_update_state: 0,
            last_tray_check: Instant::now(),
        };

        if !initial_paths.is_empty() {
            app.enqueue_paths(&initial_paths);
        }
        // Also drain any leftover IPC files queued while launching
        let ipc_paths = drain_ipc_paths();
        if !ipc_paths.is_empty() {
            app.enqueue_paths(&ipc_paths);
        }

        app
    }

    fn show_toast(&mut self, msg: impl Into<String>) {
        self.status_toast = Some((msg.into(), Instant::now()));
    }

    fn save_config(&self) {
        self.config.save();
    }

    fn enqueue_paths(&mut self, raw_paths: &[PathBuf]) -> usize {
        let files = collect_video_files(raw_paths);
        let mut existing: HashSet<String> = self
            .queue
            .iter()
            .map(|item| item.input_path.to_string_lossy().to_ascii_lowercase())
            .collect();

        let mut added = 0usize;
        for path in files {
            let key = path.to_string_lossy().to_ascii_lowercase();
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
            });
            let _ = self.worker.probe_tx.send(ProbeCmd::ProbeFile { id, path });
            added += 1;
        }
        added
    }

    fn start_compression(&mut self) {
        let Some(ref ffmpeg_path) = self.tools.ffmpeg else {
            let msg = self
                .config
                .lang
                .pick("FFmpeg не найден", "FFmpeg not found")
                .to_string();
            self.show_toast(msg);
            return;
        };

        let mut jobs = Vec::new();
        let mut reserved_outputs = HashSet::new();
        for item in &mut self.queue {
            if item.is_ready_to_compress() {
                if let Some(ref media) = item.media {
                    let plan = build_encode_plan(
                        item.id,
                        &item.input_path,
                        media,
                        &self.config,
                        &self.encoders,
                        &mut reserved_outputs,
                    );
                    item.status = ItemStatus::Queued;
                    item.log = None;
                    item.show_log = false;
                    jobs.push(EncodeJob {
                        id: item.id,
                        duration_sec: media.duration_sec,
                        plan,
                    });
                }
            }
        }

        if jobs.is_empty() {
            return;
        }

        let _ = self.worker.encode_tx.send(EncodeCmd::StartBatch {
            ffmpeg_path: ffmpeg_path.clone(),
            jobs,
        });
    }

    fn set_visible(&mut self, ctx: &egui::Context, show: bool) {
        self.visible_flag.store(show, Ordering::Relaxed);
        if show {
            if !self.was_visible {
                self.was_visible = true;
                self.pending_reveal = true;
                self.dwm_applied = false;
                ctx.request_repaint();
            } else {
                show_hwnd_on_cursor_monitor(self.hwnd, false);
                apply_dwm_style(self.hwnd);
                self.dwm_applied = true;
                self.repaint_burst = 2;
                ctx.request_repaint();
            }
        } else {
            self.was_visible = false;
            self.pending_reveal = false;
            self.repaint_burst = 0;
            hide_hwnd(self.hwnd);
        }
    }

    fn cleanup_for_exit(&mut self) {
        if self.force_quit {
            return;
        }
        self.force_quit = true;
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
                        show_hwnd_on_cursor_monitor(self.hwnd, false);
                        apply_dwm_style(self.hwnd);
                        self.dwm_applied = true;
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

        // Sync tray visibility with monohub mutex periodically
        if self.last_tray_check.elapsed() >= Duration::from_secs(3) {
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
                    // Retry any items that failed probing once ffmpeg is available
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
                        item.status = ItemStatus::Queued;
                    }
                }
                WorkerEvent::ProbeError { id, error } => {
                    if let Some(item) = self.queue.iter_mut().find(|i| i.id == id) {
                        item.status = ItemStatus::ProbeFailed(error);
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
                            "monopress · {}%",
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
                    let mut toast_msg = None;
                    if let Some(item) = self.queue.iter_mut().find(|i| i.id == id) {
                        let orig = item.file_size;
                        item.output_path = Some(output_path);
                        item.log = Some(log);
                        item.status = ItemStatus::Done { out_size };
                        if orig > 0 {
                            let delta = savings_percent(orig, out_size);
                            toast_msg = Some(format!(
                                "{}: {}",
                                lang.pick("Сжато", "Compressed"),
                                delta
                            ));
                        }
                    }
                    if let Some(m) = toast_msg {
                        self.show_toast(m);
                    }
                }
                WorkerEvent::Cancelled { id } => {
                    if let Some(item) = self.queue.iter_mut().find(|i| i.id == id) {
                        item.status = ItemStatus::Cancelled;
                        item.output_path = None;
                    }
                }
                WorkerEvent::Error { id, summary, log } => {
                    if let Some(item) = self.queue.iter_mut().find(|i| i.id == id) {
                        item.status = ItemStatus::Error { summary };
                        item.log = Some(log);
                        item.output_path = None;
                    }
                    self.show_toast(lang.pick("Ошибка FFmpeg", "FFmpeg error"));
                }
                WorkerEvent::BatchFinished {
                    completed,
                    failed,
                    cancelled,
                } => {
                    if let Some(ref tray) = self.tray {
                        tray.set_tooltip(lang.pick(
                            "monopress — сжатие видео",
                            "monopress — video compressor",
                        ));
                    }
                    if cancelled {
                        self.show_toast(lang.pick("Сжатие отменено", "Compression cancelled"));
                    } else if completed > 1 && failed == 0 {
                        let msg = if lang == crate::i18n::Lang::Ru {
                            format!("Готово: {} файлов", completed)
                        } else {
                            format!("Done: {} files", completed)
                        };
                        self.show_toast(msg);
                    }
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
                        self.show_toast(lang.pick(
                            "Установлена последняя версия",
                            "Up to date",
                        ));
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
        let upd = self.updater.snapshot();

        egui::TopBottomPanel::top("monopress_top")
            .frame(
                Frame::none()
                    .fill(BG_CANVAS)
                    .inner_margin(Margin::symmetric(12.0, 9.0))
                    .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;

                    // Brand + window drag area
                    let drag_resp = ui
                        .horizontal(|ui| {
                            let (dot_rect, _) =
                                ui.allocate_exact_size(Vec2::splat(10.0), Sense::hover());
                            ui.painter().rect_filled(
                                dot_rect.shrink(1.0),
                                Rounding::same(3.0),
                                TEXT_PRIMARY,
                            );
                            ui.add_space(2.0);
                            ui.label(
                                RichText::new("monopress")
                                    .font(FontId::new(14.0, FontFamily::Monospace))
                                    .color(TEXT_PRIMARY)
                                    .strong(),
                            );
                        })
                        .response
                        .interact(Sense::drag());
                    if drag_resp.drag_started() {
                        ctx.send_viewport_cmd(ViewportCommand::StartDrag);
                    }

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        // Close (Quit) button
                        let quit_btn = ui.add(
                            egui::Button::new(
                                RichText::new("×")
                                    .font(FontId::new(14.0, FontFamily::Monospace))
                                    .color(TEXT_SECONDARY),
                            )
                            .fill(BG_SURFACE)
                            .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
                            .rounding(Rounding::same(6.0))
                            .min_size(Vec2::new(26.0, 24.0)),
                        );
                        if quit_btn
                            .on_hover_text(lang.pick("Закрыть monopress", "Quit monopress"))
                            .clicked()
                        {
                            self.quit_app(ctx);
                        }

                        // Minimize to tray button
                        let min_btn = ui.add(
                            egui::Button::new(
                                RichText::new("—")
                                    .font(FontId::new(12.0, FontFamily::Monospace))
                                    .color(TEXT_SECONDARY),
                            )
                            .fill(BG_SURFACE)
                            .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
                            .rounding(Rounding::same(6.0))
                            .min_size(Vec2::new(26.0, 24.0)),
                        );
                        let min_tip = if self.tray.is_some() {
                            lang.pick("Свернуть в трей", "Minimize to tray")
                        } else {
                            lang.pick("Свернуть", "Minimize")
                        };
                        if min_btn.on_hover_text(min_tip).clicked() {
                            if self.tray.is_some() {
                                self.set_visible(ctx, false);
                            } else {
                                ctx.send_viewport_cmd(ViewportCommand::Minimized(true));
                            }
                        }

                        // Settings gear button (custom crisp vector icon)
                        if gear_icon_button(
                            ui,
                            self.show_settings,
                            lang.pick("Настройки", "Settings"),
                        ) {
                            self.show_settings = !self.show_settings;
                        }

                        // Quiet GitHub Releases update pill
                        if let Some(ref info) = upd.info {
                            update_badge_button(
                                ui,
                                info,
                                &self.config.skipped_update_tag,
                                lang.pick(
                                    "Доступно обновление на GitHub Releases — открыть",
                                    "New release available on GitHub — click to open",
                                ),
                                24.0,
                            );
                        }

                        // Flexible drag space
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
        let mut dirty = false;

        mono_card(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 7.0;

            // Codec row
            ui.horizontal(|ui| {
                setting_label(ui, lang.pick("Кодек", "Codec"));
                for codec in [VideoCodec::H264, VideoCodec::H265, VideoCodec::Av1] {
                    let active = self.config.codec == codec;
                    let has_gpu = self.encoders.gpu_for(codec).is_some();
                    let label = if self.config.use_gpu && !has_gpu && self.encoders.probed {
                        format!("{} (CPU)", codec.label())
                    } else {
                        codec.label().to_string()
                    };
                    if pill_toggle(ui, &label, active) {
                        self.config.codec = codec;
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

            // FPS + Audio row
            ui.horizontal(|ui| {
                setting_label(ui, "FPS");
                for opt in [FpsOption::Keep, FpsOption::Fps60, FpsOption::Fps30] {
                    if pill_toggle(ui, opt.label(), self.config.fps == opt) {
                        self.config.fps = opt;
                        dirty = true;
                    }
                }
            });

            ui.horizontal(|ui| {
                setting_label(ui, lang.pick("Аудио", "Audio"));
                for opt in [
                    AudioOption::Aac128k,
                    AudioOption::Aac96k,
                    AudioOption::Copy,
                    AudioOption::Mute,
                ] {
                    if pill_toggle(ui, opt.label(), self.config.audio == opt) {
                        self.config.audio = opt;
                        dirty = true;
                    }
                }
            });

            // 2-Pass / Multipass + Suffix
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
                    .unwrap_or_else(|| lang.pick("Рядом с оригиналом", "Next to source").to_string());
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

            ui.horizontal_wrapped(|ui| {
                if ui
                    .checkbox(
                        &mut self.config.two_pass,
                        RichText::new(lang.pick(
                            "2-pass (CPU) / Multipass (NVENC)",
                            "2-pass (CPU) / Multipass (NVENC)",
                        ))
                        .font(FontId::new(11.0, FontFamily::Proportional))
                        .color(TEXT_SECONDARY),
                    )
                    .changed()
                {
                    dirty = true;
                }
                if ui
                    .checkbox(
                        &mut self.config.overwrite_existing,
                        RichText::new(lang.pick("Перезаписывать", "Overwrite"))
                            .font(FontId::new(11.0, FontFamily::Proportional))
                            .color(TEXT_SECONDARY),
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
                Stroke::new(1.0_f32, BORDER_SUBTLE),
            );
            ui.add_space(4.0);

            // System integrations: Context Menu, Autostart, Language, Updates
            ui.horizontal_wrapped(|ui| {
                let mut ctx_menu = self.context_menu_cached;
                if ui
                    .checkbox(
                        &mut ctx_menu,
                        RichText::new(lang.pick("Меню Проводника", "Explorer menu"))
                            .font(FontId::new(11.0, FontFamily::Proportional))
                            .color(TEXT_SECONDARY),
                    )
                    .changed()
                {
                    let label = lang.pick("Сжать через monopress", "Compress with monopress");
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
                            .color(TEXT_SECONDARY),
                    )
                    .changed()
                {
                    match set_autostart(auto) {
                        Ok(()) => self.autostart_cached = auto,
                        Err(e) => self.show_toast(e),
                    }
                }
            });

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
                            .pick("Сжать через monopress", "Compress with monopress");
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
                if pill_button(ui, upd_lbl) {
                    self.manual_update_state = 1;
                    self.updater.check_now();
                }

                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(
                        RichText::new(format!("v{}", env!("CARGO_PKG_VERSION")))
                            .font(FontId::new(10.0, FontFamily::Monospace))
                            .color(TEXT_MUTED),
                    );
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
        mono_card(ui, |ui| {
            ui.label(
                RichText::new(lang.pick("FFmpeg не найден", "FFmpeg not found"))
                    .font(FontId::new(12.0, FontFamily::Proportional))
                    .color(TEXT_PRIMARY)
                    .strong(),
            );
            ui.add_space(3.0);
            ui.label(
                RichText::new(lang.pick(
                    "Положите ffmpeg.exe рядом с monopress.exe, в %LOCALAPPDATA%\\mono\\bin или добавьте в PATH.",
                    "Place ffmpeg.exe next to monopress.exe, in %LOCALAPPDATA%\\mono\\bin, or in PATH.",
                ))
                .font(FontId::new(10.5, FontFamily::Proportional))
                .color(TEXT_SECONDARY),
            );
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if pill_button(ui, lang.pick("Открыть mono\\bin", "Open mono\\bin")) {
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
        let avail = ui.available_size();
        let zone_h = (avail.y - 4.0).max(200.0);
        let (rect, _) = ui.allocate_exact_size(Vec2::new(avail.x, zone_h), Sense::hover());

        // Crisp monochrome card fill + dashed border
        ui.painter()
            .rect_filled(rect, Rounding::same(12.0), BG_CARD);
        paint_dashed_rounded_rect(ui.painter(), rect.shrink(1.0), 12.0, BORDER_STRONG, 6.0, 5.0);

        let center = rect.center();
        let mut child_ui = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(Rect::from_center_size(
                    center,
                    Vec2::new((rect.width() - 32.0).max(180.0), 165.0),
                ))
                .layout(Layout::top_down(Align::Center)),
        );

        // Minimalist compression glyph matching app icon
        let (icon_rect, _) = child_ui.allocate_exact_size(Vec2::splat(36.0), Sense::hover());
        paint_compress_glyph(child_ui.painter(), icon_rect, TEXT_SECONDARY);
        child_ui.add_space(10.0);

        child_ui.label(
            RichText::new(lang.pick("Перетащите видео сюда", "Drop video here"))
                .font(FontId::new(14.5, FontFamily::Proportional))
                .color(TEXT_PRIMARY),
        );
        child_ui.add_space(4.0);
        child_ui.label(
            RichText::new(".mp4 · .mkv · .mov · .avi · .webm · .flv")
                .font(FontId::new(10.0, FontFamily::Monospace))
                .color(TEXT_MUTED),
        );
        child_ui.add_space(14.0);

        let select_btn = egui::Button::new(
            RichText::new(lang.pick("Выбрать файлы", "Select files"))
                .font(FontId::new(12.0, FontFamily::Proportional))
                .color(TEXT_PRIMARY),
        )
        .fill(BG_SURFACE)
        .stroke(Stroke::new(1.0_f32, BORDER_STRONG))
        .rounding(Rounding::same(8.0))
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
        let is_encoding = self.worker.control.is_encoding();
        let done_count = self.queue.iter().filter(|i| i.is_done()).count();

        // Compact queue header bar
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(format!(
                    "{} ({})",
                    lang.pick("Очередь", "Queue"),
                    self.queue.len()
                ))
                .font(FontId::new(11.0, FontFamily::Monospace))
                .color(TEXT_MUTED),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 5.0;
                if !is_encoding && pill_button(ui, lang.pick("Очистить", "Clear")) {
                    self.queue.clear();
                }
                if done_count > 0 && pill_button(ui, lang.pick("Убрать готовые", "Clear done")) {
                    self.queue.retain(|i| !i.is_done());
                }
                if pill_button(ui, lang.pick("+ Файл", "+ Add")) {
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

        ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 8.0;

                for item in &mut self.queue {
                    let cfg = &self.config;
                    let enc = &self.encoders;
                    let est = item.media.as_ref().map(|m| estimate_encode(m, cfg, enc));

                    mono_card(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 5.0;

                        // Row 1: filename + resolution badge + compact actions
                        ui.horizontal(|ui| {
                            let name_truncated = truncate_chars(&item.display_name, 26);
                            ui.label(
                                RichText::new(name_truncated)
                                    .font(FontId::new(12.5, FontFamily::Proportional))
                                    .color(TEXT_PRIMARY)
                                    .strong(),
                            )
                            .on_hover_text(item.input_path.to_string_lossy().to_string());

                            if let Some(ref media) = item.media {
                                mini_tag(ui, &media.resolution_badge());
                            }

                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                ui.spacing_mut().item_spacing.x = 3.0;

                                // Remove / Cancel item
                                let rm_tip = if item.is_encoding() {
                                    lang.pick("Отменить этот файл", "Cancel this file")
                                } else {
                                    lang.pick("Удалить из очереди", "Remove from queue")
                                };
                                if card_action_btn(ui, "×", rm_tip) {
                                    remove_id = Some(item.id);
                                }

                                // Log button (shown when error or log exists)
                                if item.log.is_some()
                                    && card_action_btn(
                                        ui,
                                        "LOG",
                                        lang.pick("Показать лог FFmpeg", "Toggle FFmpeg log"),
                                    )
                                {
                                    item.show_log = !item.show_log;
                                }

                                // Copy path
                                let target_path = item
                                    .output_path
                                    .as_deref()
                                    .unwrap_or(item.input_path.as_path());
                                if card_action_btn(
                                    ui,
                                    "CP",
                                    lang.pick("Копировать путь", "Copy path"),
                                ) {
                                    ctx.copy_text(target_path.to_string_lossy().into_owned());
                                    copy_toast = Some(
                                        lang.pick("Путь скопирован", "Path copied").to_string(),
                                    );
                                }

                                // Open in Explorer
                                if card_action_btn(
                                    ui,
                                    "↗",
                                    lang.pick("Открыть в Проводнике", "Show in Explorer"),
                                ) {
                                    open_in_explorer(target_path);
                                }
                            });
                        });

                        // Row 2: JetBrains Mono metadata / live progress / result
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            match &item.status {
                                ItemStatus::Probing => {
                                    ui.label(
                                        RichText::new(lang.pick("Анализ метаданных...", "Probing..."))
                                            .font(FontId::new(10.5, FontFamily::Monospace))
                                            .color(TEXT_MUTED),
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
                                        .color(TEXT_SECONDARY),
                                    );
                                }
                                ItemStatus::Queued | ItemStatus::Cancelled => {
                                    let dur_s = item
                                        .media
                                        .as_ref()
                                        .map(|m| format_duration(m.duration_sec))
                                        .unwrap_or_else(|| "--:--".to_string());
                                    let codec_s = item
                                        .media
                                        .as_ref()
                                        .map(|m| m.video_codec.as_str())
                                        .unwrap_or("");
                                    let size_str = match est.as_ref().and_then(|e| e.estimated_bytes) {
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
                                            .color(TEXT_SECONDARY),
                                    );

                                    if matches!(item.status, ItemStatus::Cancelled) {
                                        mini_tag(ui, lang.pick("ОТМЕНЕНО", "CANCELLED"));
                                    } else if let Some(ref e) = est {
                                        if e.already_smaller_than_target {
                                            mini_tag(ui, lang.pick("≤ ЦЕЛИ", "≤ TARGET"));
                                        } else if e.too_long_for_target {
                                            mini_tag(ui, lang.pick("НИЗК. БИТРЕЙТ", "LOW BITRATE"));
                                        } else if e.audio_auto_lowered {
                                            mini_tag(ui, "AUDIO↓");
                                        }
                                    }
                                }
                                ItemStatus::Encoding {
                                    pct,
                                    speed,
                                    eta_sec,
                                    pass,
                                } => {
                                    let mut parts = vec![format!("{}%", (pct * 100.0).round() as u32)];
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
                                            .color(TEXT_PRIMARY),
                                    );
                                }
                                ItemStatus::Done { out_size, .. } => {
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
                                            .color(TEXT_PRIMARY),
                                    );
                                    mini_tag(ui, lang.pick("ГОТОВО", "DONE"));
                                }
                                ItemStatus::Error { summary } => {
                                    ui.label(
                                        RichText::new(truncate_chars(summary, 52))
                                            .font(FontId::new(10.5, FontFamily::Monospace))
                                            .color(TEXT_SECONDARY),
                                    );
                                    mini_tag(ui, "ERR");
                                }
                            }
                        });

                        // Row 3: Thin 3.5px monochrome progress bar
                        let (bar_pct, bar_col) = match &item.status {
                            ItemStatus::Encoding { pct, .. } => (*pct, TEXT_PRIMARY),
                            ItemStatus::Done { .. } => (1.0, TEXT_SECONDARY),
                            _ => (0.0, BAR_EMPTY),
                        };
                        let (bar_rect, _) = ui.allocate_exact_size(
                            Vec2::new(ui.available_width(), 3.5),
                            Sense::hover(),
                        );
                        ui.painter()
                            .rect_filled(bar_rect, Rounding::same(2.0), BAR_EMPTY);
                        if bar_pct > 0.0 {
                            let fill_w = (bar_rect.width() * bar_pct.clamp(0.0, 1.0)).max(3.0);
                            let fill_rect = Rect::from_min_size(
                                bar_rect.min,
                                Vec2::new(fill_w, bar_rect.height()),
                            );
                            ui.painter()
                                .rect_filled(fill_rect, Rounding::same(2.0), bar_col);
                        }

                        // Optional inline FFmpeg log viewer
                        if item.show_log {
                            if let Some(ref log_text) = item.log {
                                ui.add_space(3.0);
                                Frame::none()
                                    .fill(BG_CANVAS)
                                    .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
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
                                                            .color(TEXT_MUTED),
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

        if let Some(id) = remove_id {
            let was_encoding = self
                .queue
                .iter()
                .find(|i| i.id == id)
                .map(|i| i.is_encoding())
                .unwrap_or(false);
            self.worker.control.cancel_or_skip_item(id);
            if !was_encoding {
                self.queue.retain(|i| i.id != id);
            }
        }
        if let Some(t) = copy_toast {
            self.show_toast(t);
        }
    }

    fn render_bottom_panel(&mut self, ctx: &egui::Context) {
        let lang = self.config.lang;
        let is_encoding = self.worker.control.is_encoding();
        let ready_count = self.queue.iter().filter(|i| i.is_ready_to_compress()).count();
        let mut dirty = false;

        egui::TopBottomPanel::bottom("monopress_bottom")
            .frame(
                Frame::none()
                    .fill(BG_CANVAS)
                    .inner_margin(Margin::symmetric(14.0, 10.0))
                    .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE)),
            )
            .show(ctx, |ui| {
                ui.spacing_mut().item_spacing.y = 8.0;

                // Row 1: Mode switcher
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    if mode_tab(
                        ui,
                        lang.pick("Размер (MB)", "Target Size"),
                        self.config.mode == CompressMode::TargetSize,
                    ) {
                        self.config.mode = CompressMode::TargetSize;
                        dirty = true;
                    }
                    if mode_tab(
                        ui,
                        lang.pick("Качество", "Quality"),
                        self.config.mode == CompressMode::Quality,
                    ) {
                        self.config.mode = CompressMode::Quality;
                        dirty = true;
                    }
                    if mode_tab(
                        ui,
                        lang.pick("Доля (%)", "Ratio (%)"),
                        self.config.mode == CompressMode::Ratio,
                    ) {
                        self.config.mode = CompressMode::Ratio;
                        dirty = true;
                    }
                });

                // Row 2: Mode-specific compact controls
                match self.config.mode {
                    CompressMode::TargetSize => {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 5.0;
                            let edit = egui::TextEdit::singleline(&mut self.target_mb_text)
                                .font(FontId::new(12.0, FontFamily::Monospace))
                                .desired_width(54.0)
                                .margin(Vec2::new(6.0, 4.0));
                            let resp = ui.add(edit);
                            if resp.changed() {
                                let clean = self.target_mb_text.replace(',', ".");
                                if let Ok(v) = clean.trim().parse::<f64>() {
                                    if v.is_finite() && v >= 0.5 && v <= 100_000.0 {
                                        self.config.target_mb = v;
                                        dirty = true;
                                    }
                                }
                            }
                            if resp.lost_focus() {
                                self.target_mb_text = format_mb_input(self.config.target_mb);
                            }
                            ui.label(
                                RichText::new("MB")
                                    .font(FontId::new(10.5, FontFamily::Monospace))
                                    .color(TEXT_MUTED),
                            );
                            ui.add_space(2.0);
                            for preset in [10.0_f64, 25.0, 50.0, 100.0] {
                                let active = (self.config.target_mb - preset).abs() < 0.01;
                                if pill_toggle(ui, &format!("{} MB", preset as u32), active) {
                                    self.config.target_mb = preset;
                                    self.target_mb_text = format_mb_input(preset);
                                    dirty = true;
                                }
                            }
                        });
                    }
                    CompressMode::Quality => {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            ui.label(
                                RichText::new(format!("CRF {}", self.config.crf))
                                    .font(FontId::new(11.0, FontFamily::Monospace))
                                    .color(TEXT_PRIMARY),
                            );
                            let slider = egui::Slider::new(&mut self.config.crf, 18..=34)
                                .show_value(false);
                            if ui.add_sized([120.0, 18.0], slider).changed() {
                                dirty = true;
                            }
                            for sp in [SpeedPreset::Fast, SpeedPreset::Balanced, SpeedPreset::Small]
                            {
                                if pill_toggle(ui, sp.label(lang), self.config.speed == sp) {
                                    self.config.speed = sp;
                                    dirty = true;
                                }
                            }
                        });
                    }
                    CompressMode::Ratio => {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            ui.label(
                                RichText::new(lang.pick("Доля от исходного:", "Of original:"))
                                    .font(FontId::new(11.0, FontFamily::Proportional))
                                    .color(TEXT_MUTED),
                            );
                            for pct in [25u32, 50, 75] {
                                if pill_toggle(
                                    ui,
                                    &format!("{}%", pct),
                                    self.config.ratio_pct == pct,
                                ) {
                                    self.config.ratio_pct = pct;
                                    dirty = true;
                                }
                            }
                        });
                    }
                }

                // Row 3: Active tags summary (shown cleanly once instead of per card)
                let resolved = self.encoders.resolve(self.config.codec, self.config.use_gpu);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 5.0;
                    mini_tag(ui, self.config.codec.label());
                    mini_tag(ui, resolved.backend_tag);
                    let is_size_mode =
                        matches!(self.config.mode, CompressMode::TargetSize | CompressMode::Ratio);
                    if is_size_mode && self.config.two_pass {
                        if resolved.gpu_vendor.is_none()
                            && matches!(self.config.codec, VideoCodec::H264 | VideoCodec::H265)
                        {
                            mini_tag(ui, "2-PASS");
                        } else if resolved.gpu_vendor == Some(crate::encoder::GpuVendor::Nvenc) {
                            mini_tag(ui, "MULTIPASS");
                        }
                    }
                    if self.config.scale != ScaleOption::Keep {
                        mini_tag(ui, self.config.scale.label());
                    }
                    if self.config.fps != FpsOption::Keep {
                        mini_tag(ui, &format!("{}FPS", self.config.fps.label()));
                    }
                    if self.config.audio == AudioOption::Mute {
                        mini_tag(ui, "MUTE");
                    } else if self.config.audio == AudioOption::Copy {
                        mini_tag(ui, "AUDIO COPY");
                    }
                });

                // Row 4: GPU/CPU toggle + primary Compress (N) / Cancel button
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;

                    let has_gpu = self.encoders.has_any_gpu();
                    let gpu_label = if self.config.use_gpu && has_gpu {
                        format!("GPU · {}", self.encoders.best_gpu_tag().unwrap_or("HW"))
                    } else {
                        "CPU".to_string()
                    };
                    let gpu_active = self.config.use_gpu && has_gpu;
                    let gpu_btn = egui::Button::new(
                        RichText::new(gpu_label)
                            .font(FontId::new(11.0, FontFamily::Monospace))
                            .color(if gpu_active {
                                TEXT_PRIMARY
                            } else {
                                TEXT_SECONDARY
                            }),
                    )
                    .fill(if gpu_active { BG_HOVER } else { BG_SURFACE })
                    .stroke(Stroke::new(
                        1.0_f32,
                        if gpu_active {
                            BORDER_STRONG
                        } else {
                            BORDER_SUBTLE
                        },
                    ))
                    .rounding(Rounding::same(8.0))
                    .min_size(Vec2::new(104.0, 34.0));

                    let gpu_tip = if !has_gpu && self.encoders.probed {
                        lang.pick(
                            "Аппаратные GPU-энкодеры не обнаружены",
                            "No hardware GPU encoder detected",
                        )
                    } else {
                        lang.pick("Переключить GPU / CPU", "Toggle GPU / CPU encoding")
                    };
                    if ui.add_enabled(has_gpu && !is_encoding, gpu_btn).on_hover_text(gpu_tip).clicked()
                    {
                        self.config.use_gpu = !self.config.use_gpu;
                        dirty = true;
                    }

                    let cta_w = ui.available_width().max(120.0);
                    if is_encoding {
                        let cancel_btn = egui::Button::new(
                            RichText::new(lang.pick("Отмена", "Cancel"))
                                .font(FontId::new(12.5, FontFamily::Proportional))
                                .color(TEXT_PRIMARY)
                                .strong(),
                        )
                        .fill(BG_SURFACE)
                        .stroke(Stroke::new(1.2_f32, TEXT_PRIMARY))
                        .rounding(Rounding::same(8.0))
                        .min_size(Vec2::new(cta_w, 34.0));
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
                                .color(if can_start { BG_CANVAS } else { TEXT_MUTED })
                                .strong(),
                        )
                        .fill(if can_start { TEXT_PRIMARY } else { BG_SURFACE })
                        .stroke(Stroke::new(
                            1.0_f32,
                            if can_start {
                                TEXT_PRIMARY
                            } else {
                                BORDER_SUBTLE
                            },
                        ))
                        .rounding(Rounding::same(8.0))
                        .min_size(Vec2::new(cta_w, 34.0));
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
        let screen = ctx.screen_rect();
        egui::Area::new(Id::new("monopress_drop_overlay"))
            .fixed_pos(screen.min)
            .order(egui::Order::Foreground)
            .interactable(false)
            .show(ctx, |ui| {
                let painter = ui.painter();
                painter.rect_filled(screen, Rounding::same(0.0), Color32::from_black_alpha(205));
                let inner = screen.shrink(14.0);
                paint_dashed_rounded_rect(painter, inner, 12.0, TEXT_PRIMARY, 8.0, 6.0);
                painter.text(
                    screen.center(),
                    Align2::CENTER_CENTER,
                    lang.pick("Отпустите, чтобы добавить в очередь", "Drop to add to queue"),
                    FontId::new(14.5, FontFamily::Proportional),
                    TEXT_PRIMARY,
                );
            });
    }
}

impl eframe::App for MonopressApp {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        clear_color()
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_background(ctx);
        if self.force_quit {
            return;
        }

        // OS window close (Alt+F4, taskbar close, monohub WM_CLOSE) -> clean quit with ffmpeg kill + partial cleanup
        if ctx.input(|i| i.viewport().close_requested()) && !self.force_quit {
            self.cleanup_for_exit();
            return;
        }

        // Handle Drag & Drop anywhere on the window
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

        let mut is_vis = self.visible_flag.load(Ordering::Relaxed);

        if self.startup_stage >= 2 {
            if is_vis && !self.was_visible {
                self.was_visible = true;
                self.pending_reveal = true;
                self.dwm_applied = false;
            } else if !is_vis && self.was_visible {
                self.was_visible = false;
                self.pending_reveal = false;
                self.repaint_burst = 0;
                hide_hwnd(self.hwnd);
            } else if self.pending_reveal && is_vis {
                self.pending_reveal = false;
                show_hwnd_on_cursor_monitor(self.hwnd, false);
                apply_dwm_style(self.hwnd);
                self.dwm_applied = true;
                self.repaint_burst = 3;
            }
        }

        let mut force_render_frame = false;
        if self.startup_stage == 0 {
            force_render_frame = true;
            if self.hide_after_first_frame {
                self.startup_stage = 2;
                self.hide_after_first_frame = false;
                self.was_visible = false;
                self.visible_flag.store(false, Ordering::Relaxed);
                is_vis = false;
                ctx.send_viewport_cmd(ViewportCommand::Visible(false));
            } else {
                self.startup_stage = 1;
                ctx.request_repaint();
            }
        } else if self.startup_stage == 1 {
            self.startup_stage = 2;
            show_hwnd_on_cursor_monitor(self.hwnd, false);
            apply_dwm_style(self.hwnd);
            self.dwm_applied = true;
            self.was_visible = true;
            self.repaint_burst = 2;
        }

        if is_vis && !self.pending_reveal && !self.dwm_applied {
            apply_dwm_style(self.hwnd);
            self.dwm_applied = true;
        }

        if is_vis && !self.pending_reveal {
            if ctx.input(|i| i.key_pressed(Key::Escape)) && !ctx.wants_keyboard_input() {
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

        // Expire toast after 3.2s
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
                    .fill(BG_CANVAS)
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

        // Zero-CPU idle repaint scheduling: only wake for startup/reveal/toast expiry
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
// Minimalist monochrome UI helpers
// ---------------------------------------------------------------------------

fn setting_label(ui: &mut egui::Ui, text: &str) {
    ui.add_sized(
        [62.0, 18.0],
        egui::Label::new(
            RichText::new(text)
                .font(FontId::new(11.0, FontFamily::Proportional))
                .color(TEXT_MUTED),
        ),
    );
}

fn mode_tab(ui: &mut egui::Ui, label: &str, active: bool) -> bool {
    let btn = egui::Button::new(
        RichText::new(label)
            .font(FontId::new(11.0, FontFamily::Proportional))
            .color(if active { BG_CANVAS } else { TEXT_SECONDARY }),
    )
    .fill(if active { TEXT_PRIMARY } else { BG_SURFACE })
    .stroke(Stroke::new(
        1.0_f32,
        if active { TEXT_PRIMARY } else { BORDER_SUBTLE },
    ))
    .rounding(Rounding::same(6.0))
    .min_size(Vec2::new(0.0, 24.0));
    ui.add(btn).clicked()
}

fn pill_toggle(ui: &mut egui::Ui, label: &str, active: bool) -> bool {
    let btn = egui::Button::new(
        RichText::new(label)
            .font(FontId::new(10.5, FontFamily::Monospace))
            .color(if active { BG_CANVAS } else { TEXT_SECONDARY }),
    )
    .fill(if active { TEXT_PRIMARY } else { BG_SURFACE })
    .stroke(Stroke::new(
        1.0_f32,
        if active { TEXT_PRIMARY } else { BORDER_SUBTLE },
    ))
    .rounding(Rounding::same(5.0))
    .min_size(Vec2::new(0.0, 22.0));
    ui.add(btn).clicked()
}

fn pill_button(ui: &mut egui::Ui, label: &str) -> bool {
    let btn = egui::Button::new(
        RichText::new(label)
            .font(FontId::new(10.5, FontFamily::Monospace))
            .color(TEXT_SECONDARY),
    )
    .fill(BG_SURFACE)
    .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
    .rounding(Rounding::same(5.0))
    .min_size(Vec2::new(0.0, 22.0));
    ui.add(btn).clicked()
}

fn card_action_btn(ui: &mut egui::Ui, label: &str, tooltip: &str) -> bool {
    let btn = egui::Button::new(
        RichText::new(label)
            .font(FontId::new(9.5, FontFamily::Monospace))
            .color(TEXT_SECONDARY),
    )
    .fill(BG_SURFACE)
    .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
    .rounding(Rounding::same(4.0))
    .min_size(Vec2::new(22.0, 20.0));
    ui.add(btn).on_hover_text(tooltip).clicked()
}

fn gear_icon_button(ui: &mut egui::Ui, active: bool, tooltip: &str) -> bool {
    let size = Vec2::new(26.0, 24.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    let hovered = resp.hovered();
    let fill = if active {
        TEXT_PRIMARY
    } else if hovered {
        BG_HOVER
    } else {
        BG_SURFACE
    };
    let stroke_col = if active {
        TEXT_PRIMARY
    } else if hovered {
        BORDER_STRONG
    } else {
        BORDER_SUBTLE
    };
    let fg = if active { BG_CANVAS } else { TEXT_SECONDARY };

    let p = ui.painter();
    p.rect(rect, Rounding::same(6.0), fill, Stroke::new(1.0_f32, stroke_col));

    // Crisp vector gear (ring + 6 teeth)
    let c = rect.center();
    let r_inner = 3.2_f32;
    let r_tooth_in = 4.2_f32;
    let r_tooth_out = 6.2_f32;
    p.circle_stroke(c, r_inner, Stroke::new(1.5_f32, fg));
    for i in 0..6 {
        let ang = (i as f32) * std::f32::consts::TAU / 6.0;
        let dx = ang.cos();
        let dy = ang.sin();
        p.line_segment(
            [
                Pos2::new(c.x + dx * r_tooth_in, c.y + dy * r_tooth_in),
                Pos2::new(c.x + dx * r_tooth_out, c.y + dy * r_tooth_out),
            ],
            Stroke::new(1.8_f32, fg),
        );
    }

    resp.on_hover_text(tooltip).clicked()
}

fn paint_compress_glyph(painter: &egui::Painter, rect: Rect, color: Color32) {
    let c = rect.center();
    let w = rect.width();
    let h = rect.height();
    let st = Stroke::new(2.0_f32, color);

    // Center compressed line
    painter.line_segment(
        [
            Pos2::new(rect.left() + w * 0.22, c.y),
            Pos2::new(rect.right() - w * 0.22, c.y),
        ],
        st,
    );
    // Top downward chevron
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
    // Bottom upward chevron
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

    // Top, Bottom, Left, Right straight dashed segments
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

    // Subtle corner arcs
    let corners = [
        (Pos2::new(rect.left() + r, rect.top() + r), std::f32::consts::PI, 1.5 * std::f32::consts::PI),
        (Pos2::new(rect.right() - r, rect.top() + r), 1.5 * std::f32::consts::PI, 2.0 * std::f32::consts::PI),
        (Pos2::new(rect.right() - r, rect.bottom() - r), 0.0, 0.5 * std::f32::consts::PI),
        (Pos2::new(rect.left() + r, rect.bottom() - r), 0.5 * std::f32::consts::PI, std::f32::consts::PI),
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
