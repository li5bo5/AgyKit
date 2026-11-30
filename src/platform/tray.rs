//! 原生极简系统托盘模块（基于 `tray-icon`，零 Tauri 依赖）
//! 左键单击托盘图标唤醒主窗口，右键菜单仅保留「退出」。

use crate::events::{self, AppEvent};
use tray_icon::menu::{Menu, MenuEvent, MenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

const MENU_QUIT_ID: &str = "tray_quit";
const TRAY_PNG_BYTES: &[u8] = include_bytes!("../../assets/32x32.png");

pub struct TrayController {
    tray: TrayIcon,
    _menu: Menu,
}

fn decode_tray_icon() -> Result<Icon, String> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(TRAY_PNG_BYTES));
    // 兼容索引色/灰度/16位 PNG，统一展开至 8-bit 通道
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder
        .read_info()
        .map_err(|e| format!("读取托盘 PNG 头失败: {}", e))?;
    let mut buf = vec![0; reader.output_buffer_size()];
    let info = reader
        .next_frame(&mut buf)
        .map_err(|e| format!("解码托盘 PNG 帧失败: {}", e))?;
    let bytes = &buf[..info.buffer_size()];

    let rgba = match info.color_type {
        png::ColorType::Rgba => bytes.to_vec(),
        png::ColorType::Rgb => {
            let mut out = Vec::with_capacity((info.width * info.height * 4) as usize);
            let (chunks, _) = bytes.as_chunks::<3>();
            for chunk in chunks {
                out.extend_from_slice(&[chunk[0], chunk[1], chunk[2], 255]);
            }
            out
        }
        png::ColorType::GrayscaleAlpha => {
            let mut out = Vec::with_capacity((info.width * info.height * 4) as usize);
            let (chunks, _) = bytes.as_chunks::<2>();
            for &[g, a] in chunks {
                out.extend_from_slice(&[g, g, g, a]);
            }
            out
        }
        png::ColorType::Grayscale => {
            let mut out = Vec::with_capacity((info.width * info.height * 4) as usize);
            for &g in bytes {
                out.extend_from_slice(&[g, g, g, 255]);
            }
            out
        }
        other => return Err(format!("不支持的托盘图标色彩类型: {:?}", other)),
    };

    Icon::from_rgba(rgba, info.width, info.height)
        .map_err(|e| format!("构造托盘图标失败: {}", e))
}

impl TrayController {
    pub fn new(initially_visible: bool) -> Result<Self, String> {
        let icon = decode_tray_icon()?;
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
