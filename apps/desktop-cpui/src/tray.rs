use cpui::{Bitmap, Waker};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, OnceLock};
use tray_icon::menu::{Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    ShowWindow,
    ManualPush,
    Quit,
}

pub struct TrayController {
    _tray: TrayIcon,
    rx: Receiver<TrayAction>,
}

impl TrayController {
    /// 创建原生系统托盘图标与右键菜单，并在事件到来时主动唤醒 CPUI 主循环
    pub fn try_new(logo: Option<&Bitmap>, waker_slot: Arc<OnceLock<Waker>>) -> Option<Self> {
        let icon = build_tray_icon(logo)?;

        let item_show = MenuItem::new("显示主窗口", true, None);
        let item_push = MenuItem::new("立即手动推送", true, None);
        let item_quit = MenuItem::new("退出日志驿站", true, None);

        let id_show: MenuId = item_show.id().clone();
        let id_push: MenuId = item_push.id().clone();
        let id_quit: MenuId = item_quit.id().clone();

        let menu = Menu::new();
        let _ = menu.append(&item_show);
        let _ = menu.append(&item_push);
        let _ = menu.append(&PredefinedMenuItem::separator());
        let _ = menu.append(&item_quit);

        let tray = TrayIconBuilder::new()
            .with_tooltip("HamLogPost · 日志驿站（后台监听运行中）")
            .with_menu(Box::new(menu))
            .with_icon(icon)
            .build()
            .ok()?;

        let (tx, rx) = mpsc::channel::<TrayAction>();

        let tx_menu = tx.clone();
        let waker_menu = waker_slot.clone();
        MenuEvent::set_event_handler(Some(std::sync::Arc::new(move |event: MenuEvent| {
            let action = if event.id == id_show {
                Some(TrayAction::ShowWindow)
            } else if event.id == id_push {
                Some(TrayAction::ManualPush)
            } else if event.id == id_quit {
                Some(TrayAction::Quit)
            } else {
                None
            };
            if let Some(act) = action {
                let _ = tx_menu.send(act);
                if let Some(w) = waker_menu.get() {
                    w.wake();
                }
            }
        })));

        let tx_click = tx;
        let waker_click = waker_slot;
        TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                let _ = tx_click.send(TrayAction::ShowWindow);
                if let Some(w) = waker_click.get() {
                    w.wake();
                }
            }
        }));

        Some(Self { _tray: tray, rx })
    }

    pub fn poll_actions(&self) -> Vec<TrayAction> {
        let mut out = Vec::new();
        while let Ok(act) = self.rx.try_recv() {
            out.push(act);
        }
        out
    }
}

fn build_tray_icon(logo: Option<&Bitmap>) -> Option<Icon> {
    if let Some(bmp) = logo {
        let (w, h) = bmp.size();
        if let Ok(icon) = Icon::from_rgba(bmp.rgba().to_vec(), w, h) {
            return Some(icon);
        }
    }
    // 兜底 16x16 青色实心图标
    let mut rgba = Vec::with_capacity(16 * 16 * 4);
    for _ in 0..(16 * 16) {
        rgba.extend_from_slice(&[6, 182, 212, 255]);
    }
    Icon::from_rgba(rgba, 16, 16).ok()
}
