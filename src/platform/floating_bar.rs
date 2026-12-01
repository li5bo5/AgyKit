//! Win32 顶栏悬浮窗原生跟随定位与底色实时采样模块
//!
//! 职责：
//! 1. 将悬浮窗配置为无任务栏图标、不抢焦点的置顶工具窗（`WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST`）；
//! 2. 实时追踪前台可见的官方 Antigravity 主窗口客户区坐标与 DPI；
//! 3. 精准计算并贴靠至顶栏第 2 行右侧空白区（与右侧官方 3 个图标按钮圆心严格同线对齐）；
//! 4. 实时采样紧邻顶栏空位的真实背景色 RGB，消除不同主题或浅灰顶栏（`#FAFAFA`）下的外框色差。

/// Antigravity 顶栏第 2 行垂直偏移（逻辑像素）：与官方 28px 右侧图标按钮圆心严格同线对齐
pub const TOP_BAR_OFFSET_Y_LOGICAL: f64 = 33.6;
/// 顶栏右侧 3 个图标按钮（⋮ / 文档 / 右侧栏）预留宽度（逻辑像素，含约 8px 自然分组间距）
pub const TOP_BAR_RIGHT_MARGIN_LOGICAL: f64 = 106.0;
/// 顶栏左侧 Logo + 导航按钮 + 对话标题的最小避让宽度（逻辑像素）
pub const TOP_BAR_LEFT_SAFE_LOGICAL: f64 = 160.0;
/// 悬浮窗固定逻辑高度（逻辑像素，与官方 28×28 顶栏按钮等高）
pub const FLOATING_BAR_HEIGHT_LOGICAL: f64 = 28.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AnchorPlacement {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub scale_milli: u32,
}

/// 纯函数：根据感知亮度判定采样到的顶栏 RGB 是否属于深色顶栏
pub fn is_rgb_dark(r: u8, g: u8, b: u8) -> bool {
    let luma = 299u32 * (r as u32) + 587u32 * (g as u32) + 114u32 * (b as u32);
    luma < 128_000
}

/// 纯函数：根据 Antigravity 客户区物理屏幕矩形、DPI 缩放比与悬浮窗逻辑尺寸计算顶栏右侧贴靠物理坐标。
/// 当目标窗口过窄无法放下悬浮窗（避免遮挡右侧官方图标）时返回 `None`。
pub fn compute_top_bar_anchor_rect(
    client_left: i32,
    client_top: i32,
    client_width: i32,
    client_height: i32,
    dpi: u32,
    bar_logical_width: f64,
    bar_logical_height: f64,
) -> Option<AnchorPlacement> {
    let scale = (dpi.max(96) as f64) / 96.0;
    let bar_w = (bar_logical_width.max(120.0) * scale).round() as i32;
    let bar_h = (bar_logical_height.max(24.0) * scale).round() as i32;
    let right_margin = (TOP_BAR_RIGHT_MARGIN_LOGICAL * scale).round() as i32;
    let left_safe = (TOP_BAR_LEFT_SAFE_LOGICAL * scale).round() as i32;
    let offset_y = (TOP_BAR_OFFSET_Y_LOGICAL * scale).round() as i32;

    if client_width < bar_w + right_margin + 24 || client_height < offset_y + bar_h + 16 {
        return None;
    }

    let ideal_x = client_left + client_width - right_margin - bar_w;
    let min_x = client_left + left_safe;
    let x = if ideal_x >= min_x {
        ideal_x
    } else {
        // 窗口较窄时优先保住右侧官方图标不遮挡，并确保不越出客户区左缘
        ideal_x.max(client_left + 8)
    };
    let y = client_top + offset_y;

    Some(AnchorPlacement {
        x,
        y,
        width: bar_w,
        height: bar_h,
        scale_milli: (scale * 1000.0).round() as u32,
    })
}

/// 纯函数：根据悬浮窗物理位置与锚点中心逻辑偏移，计算悬停提示气泡物理左上角位置
pub fn compute_tooltip_position(
    bar_rect: AnchorPlacement,
    anchor_center_logical_x: f64,
    tip_logical_width: f64,
) -> (i32, i32, i32, i32) {
    let scale = (bar_rect.scale_milli.max(1000) as f64) / 1000.0;
    let tip_w = (tip_logical_width.max(48.0) * scale).round() as i32;
    let tip_h = (24.0 * scale).round() as i32;
    let center_x = bar_rect.x + (anchor_center_logical_x * scale).round() as i32;
    let raw_x = center_x - tip_w / 2;
    let min_x = bar_rect.x - (16.0 * scale).round() as i32;
    let max_x = bar_rect.x + bar_rect.width - tip_w + (8.0 * scale).round() as i32;
    let x = if max_x >= min_x {
        raw_x.clamp(min_x, max_x)
    } else {
        raw_x
    };
    let y = bar_rect.y + bar_rect.height + (6.0 * scale).round() as i32;
    (x, y, tip_w, tip_h)
}

#[cfg(target_os = "windows")]
mod win {
    use super::*;
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use std::ptr;
    use windows_sys::Win32::Foundation::{HWND, POINT, RECT};
    use windows_sys::Win32::Graphics::Gdi::{ClientToScreen, GetDC, GetPixel, ReleaseDC};
    use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetClientRect, GetForegroundWindow, GetWindowLongPtrW, GetWindowThreadProcessId,
        IsIconic, IsWindowVisible, SetWindowLongPtrW, SetWindowPos, ShowWindow, GWL_EXSTYLE,
        HWND_TOPMOST, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW,
        SW_HIDE, WS_EX_APPWINDOW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
        WS_EX_TRANSPARENT,
    };

    const CLR_INVALID: u32 = 0xFFFF_FFFF;

    fn extract_hwnd(window: &slint::Window) -> Option<HWND> {
        let binding = window.window_handle();
        let handle = binding.window_handle().ok()?;
        match handle.as_raw() {
            RawWindowHandle::Win32(h) => Some(h.hwnd.get() as HWND),
            _ => None,
        }
    }

    fn apply_ex_style(window: &slint::Window, click_through: bool) -> bool {
        let Some(hwnd) = extract_hwnd(window) else {
            return false;
        };
        unsafe {
            let mut ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
            ex &= !(WS_EX_APPWINDOW as isize);
            ex |= (WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST) as isize;
            if click_through {
                ex |= WS_EX_TRANSPARENT as isize;
            }
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex);
            SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_FRAMECHANGED,
            );
        }
        true
    }

    pub fn configure_floating_bar(window: &slint::Window) -> bool {
        apply_ex_style(window, false)
    }

    pub fn configure_floating_tooltip(window: &slint::Window) -> bool {
        apply_ex_style(window, true)
    }

    pub fn place_topmost_no_activate(window: &slint::Window, x: i32, y: i32, w: i32, h: i32) {
        let Some(hwnd) = extract_hwnd(window) else {
            return;
        };
        unsafe {
            SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                x,
                y,
                w,
                h,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
        }
    }

    pub fn hide_without_activate(window: &slint::Window) {
        if let Some(hwnd) = extract_hwnd(window) {
            unsafe {
                ShowWindow(hwnd, SW_HIDE);
            }
        } else {
            let _ = window.hide();
        }
    }

    /// 采样悬浮窗左缘外侧紧邻顶栏空白处的真实像素 RGB（自动兼容浅色 `#FAFAFA` 与任意官方深色主题）
    pub fn sample_top_bar_bg_rgb(anchor: AnchorPlacement) -> Option<(u8, u8, u8)> {
        let sample_x = anchor.x - 6;
        let sample_y = anchor.y + 2;
        unsafe {
            let hdc = GetDC(ptr::null_mut());
            if hdc.is_null() {
                return None;
            }
            let colorref = GetPixel(hdc, sample_x, sample_y);
            ReleaseDC(ptr::null_mut(), hdc);
            if colorref == CLR_INVALID {
                return None;
            }
            let r = (colorref & 0xFF) as u8;
            let g = ((colorref >> 8) & 0xFF) as u8;
            let b = ((colorref >> 16) & 0xFF) as u8;
            Some((r, g, b))
        }
    }

    /// 探测当前前台是否为官方 Antigravity 主窗口（或其悬浮窗自身），若是则返回其顶栏贴靠物理坐标
    pub fn resolve_foreground_antigravity_anchor(
        antigravity_pids: &[u32],
        bar_window: Option<&slint::Window>,
        tip_window: Option<&slint::Window>,
        last_antigravity_hwnd: &mut Option<isize>,
        bar_logical_width: f64,
        bar_logical_height: f64,
    ) -> Option<AnchorPlacement> {
        if antigravity_pids.is_empty() {
            *last_antigravity_hwnd = None;
            return None;
        }
        let fg = unsafe { GetForegroundWindow() };
        if fg.is_null() {
            return None;
        }

        let bar_hwnd = bar_window.and_then(extract_hwnd);
        let tip_hwnd = tip_window.and_then(extract_hwnd);

        let target_hwnd = if Some(fg) == bar_hwnd || Some(fg) == tip_hwnd {
            let prev = (*last_antigravity_hwnd)? as HWND;
            if prev.is_null() {
                return None;
            }
            prev
        } else {
            let mut fg_pid: u32 = 0;
            unsafe {
                GetWindowThreadProcessId(fg, &mut fg_pid);
            }
            if !antigravity_pids.contains(&fg_pid) {
                return None;
            }
            *last_antigravity_hwnd = Some(fg as isize);
            fg
        };

        unsafe {
            if IsWindowVisible(target_hwnd) == 0 || IsIconic(target_hwnd) != 0 {
                return None;
            }
            let mut client = RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            if GetClientRect(target_hwnd, &mut client) == 0 {
                return None;
            }
            let mut origin = POINT { x: 0, y: 0 };
            if ClientToScreen(target_hwnd, &mut origin) == 0 {
                return None;
            }
            let dpi = GetDpiForWindow(target_hwnd);
            compute_top_bar_anchor_rect(
                origin.x,
                origin.y,
                client.right - client.left,
                client.bottom - client.top,
                dpi,
                bar_logical_width,
                bar_logical_height,
            )
        }
    }
}

#[cfg(not(target_os = "windows"))]
mod win {
    use super::*;

    pub fn configure_floating_bar(_window: &slint::Window) -> bool {
        true
    }
    pub fn configure_floating_tooltip(_window: &slint::Window) -> bool {
        true
    }
    pub fn place_topmost_no_activate(_window: &slint::Window, _x: i32, _y: i32, _w: i32, _h: i32) {}
    pub fn hide_without_activate(window: &slint::Window) {
        let _ = window.hide();
    }
    pub fn sample_top_bar_bg_rgb(_anchor: AnchorPlacement) -> Option<(u8, u8, u8)> {
        None
    }
    pub fn resolve_foreground_antigravity_anchor(
        _antigravity_pids: &[u32],
        _bar_window: Option<&slint::Window>,
        _tip_window: Option<&slint::Window>,
        _last_antigravity_hwnd: &mut Option<isize>,
        _bar_logical_width: f64,
        _bar_logical_height: f64,
    ) -> Option<AnchorPlacement> {
        None
    }
}

pub use win::{
    configure_floating_bar, configure_floating_tooltip, hide_without_activate,
    place_topmost_no_activate, resolve_foreground_antigravity_anchor, sample_top_bar_bg_rgb,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn anchor_rect_aligns_right_on_100_and_125_and_150_dpi() {
        // 100% DPI (96), 客户区 1280×800 从 (100, 50) 起，悬浮窗 260×28
        let p100 = compute_top_bar_anchor_rect(100, 50, 1280, 800, 96, 260.0, 28.0).unwrap();
        assert_eq!(p100.width, 260);
        assert_eq!(p100.height, 28);
        assert_eq!(p100.x, 100 + 1280 - 106 - 260);
        assert_eq!(p100.y, 50 + 34);

        // 125% DPI (120)
        let p125 = compute_top_bar_anchor_rect(0, 0, 1600, 1000, 120, 260.0, 28.0).unwrap();
        assert_eq!(p125.height, 35);
        assert_eq!(p125.y, 42);

        // 150% DPI (144)
        let p150 = compute_top_bar_anchor_rect(0, 0, 1920, 1200, 144, 260.0, 28.0).unwrap();
        assert_eq!(p150.width, 390);
        assert_eq!(p150.height, 42);
        assert_eq!(p150.x, 1920 - 159 - 390);
        assert_eq!(p150.y, 50);
    }

    #[test]
    fn anchor_rect_hides_when_window_too_narrow() {
        assert!(compute_top_bar_anchor_rect(0, 0, 360, 600, 96, 260.0, 28.0).is_none());
        assert!(compute_top_bar_anchor_rect(0, 0, 1200, 60, 96, 260.0, 28.0).is_none());
    }

    #[test]
    fn is_rgb_dark_distinguishes_light_and_dark_top_bars() {
        assert!(!is_rgb_dark(0xFA, 0xFA, 0xFA));
        assert!(!is_rgb_dark(0xFF, 0xFF, 0xFF));
        assert!(is_rgb_dark(0x18, 0x18, 0x18));
        assert!(is_rgb_dark(0x1E, 0x1F, 0x22));
    }

    #[test]
    fn tooltip_position_centers_under_anchor_and_clamps() {
        let bar = AnchorPlacement {
            x: 800,
            y: 84,
            width: 280,
            height: 28,
            scale_milli: 1000,
        };
        let (tx, ty, tw, th) = compute_tooltip_position(bar, 140.0, 80.0);
        assert_eq!((tx, ty, tw, th), (900, 118, 80, 24));
    }
}
