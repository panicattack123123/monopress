#![windows_subsystem = "windows"]

mod app;
mod config;
mod encoder;
mod i18n;
mod probe;
mod tray;
mod win;
mod worker;

use std::path::PathBuf;
use std::sync::Arc;

use app::MonopressApp;
use config::AppConfig;
use eframe::egui;
use win::{stage_ipc_paths, SingleInstanceGuard};

fn main() -> eframe::Result<()> {
    mono_core::updater::cleanup_old_update_files();
    mono_core::win::enable_per_monitor_dpi();

    let mut start_minimized = false;
    let mut force_portable = false;
    let mut cli_paths: Vec<PathBuf> = Vec::new();

    for arg in std::env::args().skip(1) {
        if arg == "--minimized" {
            start_minimized = true;
        } else if arg == "--portable" {
            force_portable = true;
        } else if arg == "--no-tray" {
            // handled by mono_core::win::should_hide_child_tray()
        } else if !arg.starts_with("--") {
            let p = PathBuf::from(&arg);
            if p.exists() {
                cli_paths.push(p);
            }
        }
    }

    config::init_portable(force_portable);

    // Stage CLI file paths BEFORE SingleInstanceGuard::acquire() so if another
    // instance is already running, the paths are on disk the instant it wakes up.
    let staged_ipc_file = stage_ipc_paths(&cli_paths);

    let guard = match SingleInstanceGuard::acquire() {
        Some(g) => {
            // We are the primary instance; remove our own staged IPC file and pass paths directly
            if let Some(f) = staged_ipc_file {
                let _ = std::fs::remove_file(f);
            }
            g
        }
        None => {
            // Running instance was signaled and will drain staged_ipc_file
            return Ok(());
        }
    };

    let config = AppConfig::load();

    let app_icon = Arc::new(egui::IconData {
        rgba: include_bytes!("../assets/icon_64.rgba").to_vec(),
        width: 64,
        height: 64,
    });

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("mono.press")
            .with_icon(app_icon)
            .with_inner_size([460.0, 620.0])
            .with_min_inner_size([420.0, 520.0])
            .with_decorations(false)
            .with_transparent(false)
            .with_active(!start_minimized)
            .with_visible(false),
        ..Default::default()
    };

    eframe::run_native(
        "mono.press",
        options,
        Box::new(move |cc| {
            Ok(Box::new(MonopressApp::new(
                cc,
                config,
                guard,
                cli_paths,
                start_minimized,
            )))
        }),
    )
}
