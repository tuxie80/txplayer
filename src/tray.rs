use std::sync::Arc;

use crossbeam_channel::{Receiver, unbounded};
use eframe::egui;
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayCommand {
    ShowWindow,
    TogglePlay,
    Next,
    Previous,
    Quit,
}

/// Cross-platform System Tray / Menu Bar icon with quick playback controls.
///
/// Uses event handlers hooked directly into `egui::Context::request_repaint()` so
/// clicking the tray icon or menu items wakes the UI immediately even when the window
/// is hidden to tray (`Visible(false)`) or idle on Linux X11/Wayland, macOS, and Windows.
pub struct SystemTrayBridge {
    _tray: Option<TrayIcon>,
    rx: Receiver<TrayCommand>,
}

impl SystemTrayBridge {
    pub fn new(ephemeral_screenshot: bool, egui_ctx: egui::Context) -> Self {
        let (tx, rx) = unbounded::<TrayCommand>();

        if ephemeral_screenshot {
            return Self { _tray: None, rx };
        }

        let show_item = MenuItem::new("Show TxPlayer", true, None);
        let play_item = MenuItem::new("Play / Pause", true, None);
        let next_item = MenuItem::new("Next Track", true, None);
        let prev_item = MenuItem::new("Previous Track", true, None);
        let quit_item = MenuItem::new("Quit TxPlayer", true, None);

        let id_show = show_item.id().clone();
        let id_play = play_item.id().clone();
        let id_next = next_item.id().clone();
        let id_prev = prev_item.id().clone();
        let id_quit = quit_item.id().clone();

        let menu = Menu::new();
        let _ = menu.append(&show_item);
        let _ = menu.append(&PredefinedMenuItem::separator());
        let _ = menu.append(&play_item);
        let _ = menu.append(&next_item);
        let _ = menu.append(&prev_item);
        let _ = menu.append(&PredefinedMenuItem::separator());
        let _ = menu.append(&quit_item);

        let icon = load_tray_icon();
        let tray = icon.and_then(|ic| {
            let builder = TrayIconBuilder::new()
                .with_menu(Box::new(menu))
                .with_tooltip(format!("TxPlayer v{}", crate::APP_VERSION))
                .with_icon(ic);
            #[cfg(target_os = "linux")]
            let builder = builder.with_title("TxPlayer");
            builder.build().ok()
        });

        if tray.is_some() {
            let menu_tx = tx.clone();
            let menu_ctx = egui_ctx.clone();
            MenuEvent::set_event_handler(Some(Arc::new(move |event: MenuEvent| {
                let cmd = if event.id == id_show {
                    Some(TrayCommand::ShowWindow)
                } else if event.id == id_play {
                    Some(TrayCommand::TogglePlay)
                } else if event.id == id_next {
                    Some(TrayCommand::Next)
                } else if event.id == id_prev {
                    Some(TrayCommand::Previous)
                } else if event.id == id_quit {
                    Some(TrayCommand::Quit)
                } else {
                    None
                };
                if let Some(c) = cmd {
                    let _ = menu_tx.send(c);
                    menu_ctx.request_repaint();
                }
            })));

            let icon_tx = tx;
            let icon_ctx = egui_ctx;
            TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| {
                if let TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    ..
                } = event
                {
                    let _ = icon_tx.send(TrayCommand::ShowWindow);
                    icon_ctx.request_repaint();
                }
            }));
        }

        Self { _tray: tray, rx }
    }

    pub fn poll(&self) -> Option<TrayCommand> {
        self._tray.as_ref()?;
        self.rx.try_recv().ok()
    }
}

fn load_tray_icon() -> Option<tray_icon::Icon> {
    let img = image::load_from_memory(crate::APP_ICON_PNG).ok()?;
    let small = img.thumbnail(32, 32).into_rgba8();
    let (w, h) = small.dimensions();
    tray_icon::Icon::from_rgba(small.into_raw(), w, h).ok()
}
