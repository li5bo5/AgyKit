//! 系统托盘图标与右键菜单管理（左键唤醒主窗口，右键仅保留「退出」）

use crate::events::{self, AppEvent};
use tray_icon::menu::{Menu, MenuEvent, MenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

const MENU_QUIT_ID: &str = "tray_quit";

pub struct TrayController {
    tray: TrayIcon,
    _menu: Menu,
}

#[cfg(target_os = "windows")]
fn load_tray_icon() -> Result<Icon, String> {
    Icon::from_resource(1, None)
        .or_else(|_| Icon::from_resource_name("1", None))
        .map_err(|e| format!("加载内嵌托盘图标资源失败: {}", e))
}

#[cfg(not(target_os = "windows"))]
fn load_tray_icon() -> Result<Icon, String> {
    Icon::from_rgba(vec![0u8; 16 * 16 * 4], 16, 16)
        .map_err(|e| format!("构造托盘图标失败: {}", e))
}

impl TrayController {
    pub fn new(initially_visible: bool) -> Result<Self, String> {
        let icon = load_tray_icon()?;
        let quit_item = MenuItem::with_id(MENU_QUIT_ID, "退出", true, None);
        let menu = Menu::new();
        menu.append(&quit_item)
            .map_err(|e| format!("添加托盘退出菜单失败: {}", e))?;

        MenuEvent::set_event_handler(Some(|event: MenuEvent| {
            if event.id().as_ref() == MENU_QUIT_ID {
                events::emit(AppEvent::QuitRequested);
            }
        }));

        TrayIconEvent::set_event_handler(Some(|event: TrayIconEvent| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                events::emit(AppEvent::ShowMainWindow);
            }
        }));

        let tray = TrayIconBuilder::new()
            .with_tooltip("AgyKit - Antigravity 助手")
            .with_menu(Box::new(menu.clone()))
            .with_menu_on_left_click(false)
            .with_icon(icon)
            .build()
            .map_err(|e| format!("创建系统托盘失败: {}", e))?;

        if !initially_visible {
            let _ = tray.set_visible(false);
        }

        Ok(Self { tray, _menu: menu })
    }

    pub fn set_visible(&self, visible: bool) -> Result<(), String> {
        self.tray
            .set_visible(visible)
            .map_err(|e| format!("更新托盘显示状态失败: {}", e))
    }
}
