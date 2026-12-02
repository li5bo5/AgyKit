//! 主窗口几何状态持久化、多屏 Mixed-DPI 工作区校验、Win32 窗口控制与系统深浅色探测

use crate::modules::{atomic_write, data_paths, logger};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

const STATE_FILE: &str = "main_window_state.json";
pub const MIN_WIDTH: f64 = 900.0;
pub const MIN_HEIGHT: f64 = 320.0;
pub const DEFAULT_WIDTH: f64 = 1280.0;
pub const DEFAULT_HEIGHT: f64 = 620.0;
const MIN_VISIBLE_WIDTH: f64 = 64.0;
const MIN_VISIBLE_HEIGHT: f64 = 48.0;

#[derive(Debug, Clone, Copy)]
struct Rect2D {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PhysicalRect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl PhysicalRect {
    pub fn width(self) -> i32 {
        (self.right - self.left).max(0)
    }

    pub fn height(self) -> i32 {
        (self.bottom - self.top).max(0)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct MainWindowState {
    pub width: f64,
    pub height: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub x: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub y: Option<f64>,
    /// 真实物理像素坐标（避免多屏 Mixed-DPI 缩放因子差异导致的坐标错位）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub physical_x: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub physical_y: Option<i32>,
    #[serde(default)]
    pub maximized: bool,
}

impl Default for MainWindowState {
    fn default() -> Self {
        Self {
            width: DEFAULT_WIDTH,
            height: DEFAULT_HEIGHT,
            x: None,
            y: None,
            physical_x: None,
            physical_y: None,
            maximized: false,
        }
    }
}

fn state_path() -> Result<PathBuf, String> {
    let data_dir = data_paths::resolve_data_dir()?;
    Ok(data_dir.join(STATE_FILE))
}

pub fn clamp_size(width: f64, height: f64) -> (f64, f64) {
    let w = if width.is_finite() && width > 0.0 {
        width.max(MIN_WIDTH)
    } else {
        DEFAULT_WIDTH
    };
    let h = if height.is_finite() && height > 0.0 {
        height.max(MIN_HEIGHT)
    } else {
        DEFAULT_HEIGHT
    };
    (w, h)
}

/// 将窗口物理宽高与左上角位置钳制在目标显示器可用工作区 `rcWork` 内，避免高分屏/缩放溢出任务栏
pub fn clamp_geometry_to_work_area(
    desired_x: Option<i32>,
    desired_y: Option<i32>,
    desired_w: i32,
    desired_h: i32,
    work: PhysicalRect,
) -> (i32, i32, i32, i32) {
    let work_w = work.width().max(320);
    let work_h = work.height().max(240);
    let pw = desired_w.clamp(320, work_w);
    let ph = desired_h.clamp(240, work_h);

    let (px, py) = match (desired_x, desired_y) {
        (Some(x), Some(y)) => {
            let max_x = work.right - pw;
            let max_y = work.bottom - ph;
            (x.clamp(work.left, max_x.max(work.left)), y.clamp(work.top, max_y.max(work.top)))
        }
        _ => (
            work.left + (work_w - pw) / 2,
            work.top + (work_h - ph) / 2,
        ),
    };
    (px, py, pw, ph)
}

fn has_visible_overlap(window: Rect2D, monitor: Rect2D, min_width: f64, min_height: f64) -> bool {
    let overlap_width =
        (window.x + window.width).min(monitor.x + monitor.width) - window.x.max(monitor.x);
    let overlap_height =
        (window.y + window.height).min(monitor.y + monitor.height) - window.y.max(monitor.y);
    overlap_width >= min_width && overlap_height >= min_height
}

pub fn load_main_window_state() -> Option<MainWindowState> {
    let path = state_path().ok()?;
    if !path.exists() {
        return None;
    }
    let content = std::fs::read_to_string(&path).ok()?;
    let mut state: MainWindowState = serde_json::from_str(&content).ok()?;
    let (width, height) = clamp_size(state.width, state.height);
    state.width = width;
    state.height = height;
    if let Some(x) = state.x {
        if !x.is_finite() {
            state.x = None;
        }
    }
    if let Some(y) = state.y {
        if !y.is_finite() {
            state.y = None;
        }
    }
    Some(state)
}

pub fn save_main_window_state(state: &MainWindowState) -> Result<(), String> {
    let (width, height) = clamp_size(state.width, state.height);
    let normalized = MainWindowState {
        width,
        height,
        x: state.x.filter(|v| v.is_finite()),
        y: state.y.filter(|v| v.is_finite()),
        physical_x: state.physical_x,
        physical_y: state.physical_y,
        maximized: state.maximized,
    };
    let path = state_path()?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("创建窗口状态目录失败: {}", e))?;
    }
    let json = serde_json::to_string_pretty(&normalized)
        .map_err(|e| format!("序列化窗口状态失败: {}", e))?;
    atomic_write::write_string_atomic(&path, &json)
}

#[cfg(target_os = "windows")]
mod win {
    use super::*;
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use std::ffi::{c_void, OsStr};
    use std::mem;
    use std::os::windows::ffi::OsStrExt;
    use std::ptr;
    use windows_sys::Win32::Foundation::{BOOL, HWND, LPARAM, POINT, RECT};
    use windows_sys::Win32::Graphics::Gdi::{
        EnumDisplayMonitors, GetMonitorInfoW, MonitorFromPoint, MonitorFromRect, HDC, HMONITOR,
        MONITORINFO, MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTOPRIMARY,
    };
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_CURRENT_USER, KEY_READ, REG_DWORD,
    };
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::ReleaseCapture;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetWindowRect, IsIconic, IsZoomed, SendMessageW, SetForegroundWindow, SetWindowPos,
        ShowWindow, HTCAPTION, SWP_NOACTIVATE, SWP_NOZORDER, SW_MAXIMIZE, SW_MINIMIZE, SW_RESTORE,
        SW_SHOW, WM_NCLBUTTONDOWN,
    };

    const DWMWA_WINDOW_CORNER_PREFERENCE: u32 = 33;
    const DWMWA_BORDER_COLOR: u32 = 34;
    const DWMWCP_ROUND: u32 = 2;

    #[link(name = "dwmapi")]
    extern "system" {
        fn DwmSetWindowAttribute(
            hwnd: HWND,
            dw_attribute: u32,
            pv_attribute: *const c_void,
            cb_attribute: u32,
        ) -> i32;
    }

    pub fn extract_hwnd(window: &slint::Window) -> Option<HWND> {
        let binding = window.window_handle();
        let handle = binding.window_handle().ok()?;
        match handle.as_raw() {
            RawWindowHandle::Win32(h) => Some(h.hwnd.get() as HWND),
            _ => None,
        }
    }

    /// 为无边框主窗口应用 Win11 原生圆角、阴影与主题边框色（Win10 安全无操作）
    pub fn apply_main_window_dwm_style(window: &slint::Window, dark_mode: bool) {
        let Some(hwnd) = extract_hwnd(window) else {
            return;
        };
        let corner = DWMWCP_ROUND;
        // COLORREF 格式 0x00BBGGRR：日间 #E4E4E7 / 夜间 #27272A
        let border_color: u32 = if dark_mode { 0x002A_2727 } else { 0x00E7_E4E4 };
        unsafe {
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_WINDOW_CORNER_PREFERENCE,
                (&corner as *const u32).cast(),
                mem::size_of::<u32>() as u32,
            );
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_BORDER_COLOR,
                (&border_color as *const u32).cast(),
                mem::size_of::<u32>() as u32,
            );
        }
    }

    pub fn is_hwnd_ready(window: &slint::Window) -> bool {
        extract_hwnd(window).is_some()
    }

    /// 探测 Windows 当前应用深浅色偏好（`AppsUseLightTheme == 0` 表示深色模式）
    pub fn detect_system_dark_mode() -> bool {
        let subkey: Vec<u16> = OsStr::new(
            r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize",
        )
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
        let value_name: Vec<u16> = OsStr::new("AppsUseLightTheme")
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();

        let mut hkey: HKEY = ptr::null_mut();
        let opened = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                subkey.as_ptr(),
                0,
                KEY_READ,
                &mut hkey,
            )
        };
        if opened != 0 || hkey.is_null() {
            return false;
        }
        let mut reg_type: u32 = 0;
        let mut data: u32 = 1;
        let mut data_size: u32 = std::mem::size_of::<u32>() as u32;
        let ok = unsafe {
            RegQueryValueExW(
                hkey,
                value_name.as_ptr(),
                ptr::null_mut(),
                &mut reg_type,
                (&mut data as *mut u32).cast(),
                &mut data_size,
            )
        };
        unsafe {
            RegCloseKey(hkey);
        }
        ok == 0 && reg_type == REG_DWORD && data == 0
    }

    fn monitor_work_area(hmon: HMONITOR) -> Option<PhysicalRect> {
        if hmon.is_null() {
            return None;
        }
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            rcMonitor: RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            },
            rcWork: RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            },
            dwFlags: 0,
        };
        let ok = unsafe { GetMonitorInfoW(hmon, &mut info) };
        if ok == 0 {
            return None;
        }
        Some(PhysicalRect {
            left: info.rcWork.left,
            top: info.rcWork.top,
            right: info.rcWork.right,
            bottom: info.rcWork.bottom,
        })
    }

    unsafe extern "system" fn enum_monitor_cb(
        monitor: HMONITOR,
        _hdc: HDC,
        _rect: *mut RECT,
        lparam: LPARAM,
    ) -> BOOL {
        if lparam != 0 {
            if let Some(work) = monitor_work_area(monitor) {
                let rects = &mut *(lparam as *mut Vec<PhysicalRect>);
                rects.push(work);
            }
        }
        1
    }

    fn physical_monitor_work_rects() -> Vec<PhysicalRect> {
        let mut rects: Vec<PhysicalRect> = Vec::new();
        unsafe {
            EnumDisplayMonitors(
                ptr::null_mut(),
                ptr::null(),
                Some(enum_monitor_cb),
                (&mut rects as *mut Vec<PhysicalRect>) as LPARAM,
            );
        }
        rects
    }

    fn primary_monitor_work_area() -> PhysicalRect {
        let hmon = unsafe { MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY) };
        monitor_work_area(hmon).unwrap_or(PhysicalRect {
            left: 0,
            top: 0,
            right: DEFAULT_WIDTH as i32,
            bottom: DEFAULT_HEIGHT as i32,
        })
    }

    /// 在物理像素空间直接比较窗口与全部显示器工作区的交集，避免多屏 Mixed-DPI 换算错位
    fn physical_rect_visible_on_monitors(px: i32, py: i32, pw: i32, ph: i32, scale: f64) -> bool {
        let s = scale.max(0.1);
        let min_w = (MIN_VISIBLE_WIDTH * s).round();
        let min_h = (MIN_VISIBLE_HEIGHT * s).round();
        let win_rect = Rect2D {
            x: px as f64,
            y: py as f64,
            width: pw as f64,
            height: ph as f64,
        };

        physical_monitor_work_rects().into_iter().any(|r| {
            let mon_rect = Rect2D {
                x: r.left as f64,
                y: r.top as f64,
                width: r.width() as f64,
                height: r.height() as f64,
            };
            has_visible_overlap(win_rect, mon_rect, min_w, min_h)
        })
    }

    /// 触发原生 Win32 标题栏拖动（保留 Aero Snap 且绝不吞掉双击最大化），
    /// 拖动结束后立即无防抖落盘并返回最新最大化状态（修复 Aero Snap 拖顶后标题栏图标不同步）
    pub fn start_drag(window: &slint::Window) -> bool {
        if let Some(hwnd) = extract_hwnd(window) {
            unsafe {
                ReleaseCapture();
                SendMessageW(hwnd, WM_NCLBUTTONDOWN, HTCAPTION as usize, 0);
            }
            capture_and_save(window);
            return unsafe { IsZoomed(hwnd) != 0 };
        }
        window.is_maximized()
    }

    pub fn minimize_window(window: &slint::Window) {
        if let Some(hwnd) = extract_hwnd(window) {
            unsafe {
                ShowWindow(hwnd, SW_MINIMIZE);
            }
        } else {
            window.set_minimized(true);
        }
    }

    pub fn is_maximized(window: &slint::Window) -> bool {
        if let Some(hwnd) = extract_hwnd(window) {
            unsafe { IsZoomed(hwnd) != 0 }
        } else {
            window.is_maximized()
        }
    }

    /// 切换最大化前先保存非最大化几何，防止用户刚拖拽过的尺寸位置丢失
    pub fn toggle_maximize(window: &slint::Window) -> bool {
        let currently_max = is_maximized(window);
        if !currently_max {
            capture_and_save_with_maximized(window, true);
        }
        let next = if let Some(hwnd) = extract_hwnd(window) {
            unsafe {
                ShowWindow(hwnd, if currently_max { SW_RESTORE } else { SW_MAXIMIZE });
            }
            !currently_max
        } else {
            let n = !currently_max;
            window.set_maximized(n);
            n
        };
        if !next {
            capture_and_save(window);
        }
        next
    }

    pub fn bring_to_front(window: &slint::Window) {
        if let Some(hwnd) = extract_hwnd(window) {
            unsafe {
                if IsIconic(hwnd) != 0 {
                    ShowWindow(hwnd, SW_RESTORE);
                } else {
                    ShowWindow(hwnd, SW_SHOW);
                }
                SetForegroundWindow(hwnd);
            }
        }
    }

    /// 在 `show()` 之前预置 Slint 逻辑尺寸，避免首帧闪跳
    pub fn preset_initial_size(window: &slint::Window) {
        let state = load_main_window_state().unwrap_or_default();
        let (w, h) = clamp_size(state.width, state.height);
        window.set_size(slint::LogicalSize::new(w as f32, h as f32));
    }

    /// 当底层 `HWND` 就绪后恢复真实物理窗口位置、按目标显示器 `rcWork` 钳制宽高、多屏可见性校验与最大化状态
    pub fn apply_hwnd_geometry(window: &slint::Window) -> bool {
        let Some(hwnd) = extract_hwnd(window) else {
            return false;
        };
        let scale = (window.scale_factor() as f64).max(0.1);
        let state = load_main_window_state().unwrap_or_default();
        let (w, h) = clamp_size(state.width, state.height);
        let raw_pw = (w * scale).round() as i32;
        let raw_ph = (h * scale).round() as i32;

        // 优先使用物理坐标，兼容旧版仅保存逻辑坐标的配置文件
        let candidate_pos = match (state.physical_x, state.physical_y) {
            (Some(px), Some(py)) => Some((px, py)),
            _ => match (state.x, state.y) {
                (Some(x), Some(y)) => Some(((x * scale).round() as i32, (y * scale).round() as i32)),
                _ => None,
            },
        };

        let valid_pos = candidate_pos.filter(|&(px, py)| {
            physical_rect_visible_on_monitors(px, py, raw_pw, raw_ph, scale)
        });

        let (px, py, pw, ph) = match valid_pos {
            Some((cx, cy)) => {
                let cand = RECT {
                    left: cx,
                    top: cy,
                    right: cx + raw_pw,
                    bottom: cy + raw_ph,
                };
                let hmon = unsafe { MonitorFromRect(&cand, MONITOR_DEFAULTTONEAREST) };
                let work = monitor_work_area(hmon).unwrap_or_else(primary_monitor_work_area);
                clamp_geometry_to_work_area(Some(cx), Some(cy), raw_pw, raw_ph, work)
            }
            None => {
                if state.physical_x.is_some()
                    || state.physical_y.is_some()
                    || state.x.is_some()
                    || state.y.is_some()
                {
                    let cleaned = MainWindowState {
                        x: None,
                        y: None,
                        physical_x: None,
                        physical_y: None,
                        ..state.clone()
                    };
                    let _ = save_main_window_state(&cleaned);
                }
                let work = primary_monitor_work_area();
                clamp_geometry_to_work_area(None, None, raw_pw, raw_ph, work)
            }
        };

        unsafe {
            SetWindowPos(
                hwnd,
                ptr::null_mut(),
                px,
                py,
                pw,
                ph,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
            if state.maximized {
                ShowWindow(hwnd, SW_MAXIMIZE);
            }
        }
        bring_to_front(window);
        true
    }

    fn capture_and_save_with_maximized(window: &slint::Window, force_maximized: bool) {
        let Some(hwnd) = extract_hwnd(window) else {
            return;
        };
        if unsafe { IsIconic(hwnd) != 0 } {
            return;
        }
        let maximized = force_maximized || unsafe { IsZoomed(hwnd) != 0 };
        let scale = (window.scale_factor() as f64).max(0.1);

        let state = if unsafe { IsZoomed(hwnd) != 0 } {
            let prev = load_main_window_state().unwrap_or_default();
            MainWindowState {
                maximized: true,
                ..prev
            }
        } else {
            let mut rect = RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            if unsafe { GetWindowRect(hwnd, &mut rect) } == 0 {
                return;
            }
            let (width, height) = clamp_size(
                (rect.right - rect.left) as f64 / scale,
                (rect.bottom - rect.top) as f64 / scale,
            );
            MainWindowState {
                width,
                height,
                x: Some(rect.left as f64 / scale),
                y: Some(rect.top as f64 / scale),
                physical_x: Some(rect.left),
                physical_y: Some(rect.top),
                maximized,
            }
        };
        if let Err(err) = save_main_window_state(&state) {
            logger::log_warn(&format!("[Window] 保存主窗口状态失败: {}", err));
        }
    }

    pub fn capture_and_save(window: &slint::Window) {
        capture_and_save_with_maximized(window, false);
    }
}

#[cfg(not(target_os = "windows"))]
mod win {
    use super::*;
    pub fn apply_main_window_dwm_style(_window: &slint::Window, _dark_mode: bool) {}
    pub fn is_hwnd_ready(_window: &slint::Window) -> bool {
        true
    }
    pub fn detect_system_dark_mode() -> bool {
        false
    }
    pub fn start_drag(window: &slint::Window) -> bool {
        window.is_maximized()
    }
    pub fn minimize_window(window: &slint::Window) {
        window.set_minimized(true);
    }
    pub fn is_maximized(window: &slint::Window) -> bool {
        window.is_maximized()
    }
    pub fn toggle_maximize(window: &slint::Window) -> bool {
        let next = !window.is_maximized();
        window.set_maximized(next);
        next
    }
    pub fn bring_to_front(_window: &slint::Window) {}
    pub fn preset_initial_size(window: &slint::Window) {
        let state = load_main_window_state().unwrap_or_default();
        let (w, h) = clamp_size(state.width, state.height);
        window.set_size(slint::LogicalSize::new(w as f32, h as f32));
    }
    pub fn apply_hwnd_geometry(_window: &slint::Window) -> bool {
        true
    }
    pub fn capture_and_save(_window: &slint::Window) {}
}

pub use win::{
    apply_hwnd_geometry, apply_main_window_dwm_style, bring_to_front, capture_and_save,
    detect_system_dark_mode, is_hwnd_ready, is_maximized, minimize_window, preset_initial_size,
    start_drag, toggle_maximize,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamp_size_enforces_minimum() {
        let (w, h) = clamp_size(100.0, 50.0);
        assert_eq!(w, MIN_WIDTH);
        assert_eq!(h, MIN_HEIGHT);
    }

    #[test]
    fn clamp_size_keeps_valid() {
        let (w, h) = clamp_size(1400.0, 900.0);
        assert_eq!(w, 1400.0);
        assert_eq!(h, 900.0);
    }

    #[test]
    fn clamp_geometry_respects_high_dpi_work_area_and_centers() {
        // 模拟 1920x1080 在 150% 缩放下（实际工作区含任务栏 1920x1032），1280x800*1.5 = 1920x1200 超出高度
        let work = PhysicalRect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1032,
        };
        let (px, py, pw, ph) = clamp_geometry_to_work_area(None, None, 1920, 1200, work);
        assert_eq!(pw, 1920);
        assert_eq!(ph, 1032);
        assert_eq!(px, 0);
        assert_eq!(py, 0);

        // 副屏偏移坐标（如左侧副屏 [-1920, 0]）保留正确物理范围
        let secondary = PhysicalRect {
            left: -1920,
            top: 0,
            right: 0,
            bottom: 1040,
        };
        let (sx, sy, sw, sh) =
            clamp_geometry_to_work_area(Some(-1800), Some(100), 1200, 800, secondary);
        assert_eq!((sx, sy, sw, sh), (-1800, 100, 1200, 800));
    }

    #[test]
    fn visible_overlap_accepts_partially_visible_window() {
        let window = Rect2D {
            x: 1880.0,
            y: 200.0,
            width: 1280.0,
            height: 800.0,
        };
        let monitor = Rect2D {
            x: 0.0,
            y: 0.0,
            width: 1920.0,
            height: 1080.0,
        };
        assert!(!has_visible_overlap(
            window,
            monitor,
            MIN_VISIBLE_WIDTH,
            MIN_VISIBLE_HEIGHT
        ));

        let sufficiently_visible = Rect2D {
            x: 1850.0,
            ..window
        };
        assert!(has_visible_overlap(
            sufficiently_visible,
            monitor,
            MIN_VISIBLE_WIDTH,
            MIN_VISIBLE_HEIGHT
        ));
    }

    #[test]
    fn visible_overlap_rejects_windows_minimized_offscreen() {
        let window = Rect2D {
            x: -32000.0,
            y: -32000.0,
            width: 1280.0,
            height: 800.0,
        };
        let monitor = Rect2D {
            x: 0.0,
            y: 0.0,
            width: 1920.0,
            height: 1080.0,
        };
        assert!(!has_visible_overlap(
            window,
            monitor,
            MIN_VISIBLE_WIDTH,
            MIN_VISIBLE_HEIGHT
        ));
    }
}
