use eframe::egui;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

use crate::i18n::Lang;
use crate::win::{
    get_foreground_hwnd, get_system_dpi, hide_hwnd, is_window_visible, wake_hidden_hwnd,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    ShowWindow,
    OpenConfigFolder,
    Quit,
}

pub struct AppTray {
    tray: TrayIcon,
    rx: Receiver<TrayAction>,
    item_open: MenuItem,
    item_folder: MenuItem,
    item_quit: MenuItem,
}

impl AppTray {
    pub fn new(
        ctx: egui::Context,
        visible_flag: Arc<AtomicBool>,
        hwnd: isize,
        lang: Lang,
    ) -> Result<Self, String> {
        let menu = Menu::new();
        let item_open = MenuItem::new(lang.pick("Открыть mono.press", "Open mono.press"), true, None);
        let item_folder = MenuItem::new(lang.pick("Папка настроек", "Settings folder"), true, None);
        let item_quit = MenuItem::new(lang.pick("Выход", "Quit"), true, None);

        let id_open = item_open.id().clone();
        let id_folder = item_folder.id().clone();
        let id_quit = item_quit.id().clone();

        let _ = menu.append(&item_open);
        let _ = menu.append(&PredefinedMenuItem::separator());
        let _ = menu.append(&item_folder);
        let _ = menu.append(&PredefinedMenuItem::separator());
        let _ = menu.append(&item_quit);

        let icon = if get_system_dpi() <= 108 {
            Icon::from_rgba(include_bytes!("../assets/icon_16.rgba").to_vec(), 16, 16)
        } else {
            Icon::from_rgba(include_bytes!("../assets/icon_32.rgba").to_vec(), 32, 32)
        }
        .map_err(|e| e.to_string())?;
        let tray = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_tooltip(lang.pick("mono.press — сжатие видео", "mono.press — video compressor"))
            .with_icon(icon)
            .build()
            .map_err(|e| e.to_string())?;

        let (tx, rx) = mpsc::channel::<TrayAction>();

        let tx_icon = tx.clone();
        let ctx_icon = ctx.clone();
        let vis_icon = visible_flag.clone();
        TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                let fg = get_foreground_hwnd();
                let open_and_focused = is_window_visible(hwnd) && fg == hwnd;
                if open_and_focused {
                    vis_icon.store(false, Ordering::Relaxed);
                    hide_hwnd(hwnd);
                } else {
                    vis_icon.store(true, Ordering::Relaxed);
                    let _ = tx_icon.send(TrayAction::ShowWindow);
                    wake_hidden_hwnd(hwnd);
                    ctx_icon.request_repaint();
                }
            }
        }));

        let ctx_menu = ctx;
        let vis_menu = visible_flag;
        MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
            if event.id == id_open {
                vis_menu.store(true, Ordering::Relaxed);
                let _ = tx.send(TrayAction::ShowWindow);
                wake_hidden_hwnd(hwnd);
                ctx_menu.request_repaint();
            } else if event.id == id_folder {
                let _ = tx.send(TrayAction::OpenConfigFolder);
                if vis_menu.load(Ordering::Relaxed) {
                    ctx_menu.request_repaint();
                } else {
                    wake_hidden_hwnd(hwnd);
                }
            } else if event.id == id_quit {
                let _ = tx.send(TrayAction::Quit);
                if vis_menu.load(Ordering::Relaxed) {
                    ctx_menu.request_repaint();
                } else {
                    wake_hidden_hwnd(hwnd);
                }
            }
        }));

        Ok(Self {
            tray,
            rx,
            item_open,
            item_folder,
            item_quit,
        })
    }

    pub fn set_lang(&self, lang: Lang) {
        self.item_open
            .set_text(lang.pick("Открыть mono.press", "Open mono.press"));
        self.item_folder
            .set_text(lang.pick("Папка настроек", "Settings folder"));
        self.item_quit.set_text(lang.pick("Выход", "Quit"));
        let _ = self.tray.set_tooltip(Some(
            lang.pick("mono.press — сжатие видео", "mono.press — video compressor"),
        ));
    }

    pub fn set_tooltip(&self, text: &str) {
        let _ = self.tray.set_tooltip(Some(text));
    }

    pub fn poll_actions(&self) -> Vec<TrayAction> {
        let mut actions = Vec::new();
        while let Ok(a) = self.rx.try_recv() {
            actions.push(a);
        }
        actions
    }
}
