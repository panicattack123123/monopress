#![cfg_attr(not(test), windows_subsystem = "windows")]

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
    let mut start_minimized = false;
    let mut force_portable = false;
    let mut cli_paths: Vec<PathBuf> = Vec::new();
    let mut gallery_test = false;
    let mut args = std::env::args_os().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--gallery-test-session" {
            let root = args.next().ok_or_else(|| eframe::Error::AppCreation(Box::new(std::io::Error::other("missing fixture root"))))?;
            let root = PathBuf::from(root).canonicalize().map_err(|e| eframe::Error::AppCreation(Box::new(e)))?;
            if !root.join(".mono-gallery-fixture").is_file() {
                return Err(eframe::Error::AppCreation(Box::new(std::io::Error::other("not a Mono gallery fixture"))));
            }
            for (env, folder) in [("APPDATA", "test-roaming"), ("LOCALAPPDATA", "test-local"), ("TEMP", "test-temp"), ("TMP", "test-temp")] {
                let p = root.join(folder);
                std::fs::create_dir_all(&p).map_err(|e| eframe::Error::AppCreation(Box::new(e)))?;
                std::env::set_var(env, p);
            }
            win::init_gallery_test(root);
            gallery_test = true;
        } else if arg == "--minimized" {
            start_minimized = true;
        } else if arg == "--portable" {
            force_portable = true;
        } else if !arg.to_string_lossy().starts_with("--") {
            let p = PathBuf::from(arg);
            if p.exists() { cli_paths.push(p); }
        }
    }

    if !gallery_test { mono_core::updater::cleanup_old_update_files(); }
    mono_core::win::enable_per_monitor_dpi();
    if let Some(root) = win::gallery_test_root() {
        let clips = root.join("clips").canonicalize().map_err(|e| eframe::Error::AppCreation(Box::new(e)))?;
        cli_paths = cli_paths.into_iter().filter_map(|p| p.canonicalize().ok())
            .filter(|p| p.is_file() && p.starts_with(&clips)).collect();
        start_minimized = false;
        force_portable = false;
    }

    config::init_portable(force_portable);

    // Stage CLI file paths BEFORE SingleInstanceGuard::acquire() so if another
    // instance is already running, the paths are on disk the instant it wakes up.
    let staged_ipc_file = stage_ipc_paths(&cli_paths);

    let guard = match SingleInstanceGuard::acquire() {
        Some(g) => {
            // We are the primary instance; remove our own staged IPC file and pass paths directly
            if let Ok(Some(f)) = staged_ipc_file {
                let _ = std::fs::remove_file(f);
            }
            g
        }
        None => {
            // Running instance was signaled and will drain staged IPC.
            staged_ipc_file.map_err(|e| eframe::Error::AppCreation(Box::new(e)))?;
            return Ok(());
        }
    };

    let mut config = if gallery_test { AppConfig::default() } else { AppConfig::load() };
    if gallery_test {
        config.check_updates = false;
        config.auto_copy_output = false;
        config.overwrite_existing = false;
        let sharex = std::path::Path::new(r"C:\Program Files\ShareX\ffmpeg.exe");
        if sharex.is_file() { config.custom_ffmpeg_dir = sharex.parent().map(|p| p.to_string_lossy().into_owned()); }
    }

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
                gallery_test,
            )))
        }),
    )
}
