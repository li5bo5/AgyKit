//! Win32 顶栏悬浮窗原生跟随定位、右侧动态避让与底色实时采样模块
//!
//! 职责：
//! 1. 将悬浮窗配置为无任务栏图标、不抢焦点的置顶工具窗（`WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST`）；
//! 2. 实时追踪前台可见的官方 Antigravity 主窗口客户区坐标与 DPI；
//! 3. 基于 Win32 GDI 顶栏小条带像素扫描动态识别右侧官方按钮集群（含蓝色 `Update →` 更新按钮）的左边界，精准贴靠其左侧空白区；
//! 4. 实时采样紧邻顶栏空位的真实背景色 RGB，消除不同主题或浅灰顶栏（`#FAFAFA`）下的外框色差。

/// Antigravity 顶栏第 2 行垂直偏移（逻辑像素）：与官方 28px 右侧图标按钮圆心严格同线对齐
pub const TOP_BAR_OFFSET_Y_LOGICAL: f64 = 33.6;
/// 顶栏右侧 3 个常规图标按钮（⋮ / 文档 / 右侧栏）最小预留宽度（逻辑像素，含约 8px 自然分组间距）
pub const TOP_BAR_RIGHT_MARGIN_LOGICAL: f64 = 106.0;
/// 顶栏右侧动态避让上限宽度（逻辑像素，避免极端情况下误将左侧标题纳入右侧集群）
pub const TOP_BAR_MAX_RIGHT_MARGIN_LOGICAL: f64 = 360.0;
/// 顶栏左侧 Logo + 导航按钮 + 对话标题的最小避让宽度（逻辑像素）
pub const TOP_BAR_LEFT_SAFE_LOGICAL: f64 = 160.0;
/// 悬浮窗固定逻辑高度（逻辑像素，与官方 28×28 顶栏按钮等高）
pub const FLOATING_BAR_HEIGHT_LOGICAL: f64 = 28.0;

/// 悬浮窗右缘与右侧官方按钮之间的目标自然间距（逻辑像素）
const RIGHT_OBSTACLE_GAP_LOGICAL: f64 = 10.0;
/// 可见状态下触发微调左移的最小舒适间距（逻辑像素，配合 4px 死区抑制按钮 hover 抖动）
const RIGHT_OBSTACLE_MIN_GAP_LOGICAL: f64 = 6.0;
/// 右侧按钮集群内部相邻图标间的最大空白阈值（逻辑像素）：连续空白达到该宽度即视为右侧集群结束
const RIGHT_CLUSTER_BREAK_GAP_LOGICAL: f64 = 36.0;
/// 悬浮窗右缘与按钮直接碰撞/遮挡时的单次左移步长（逻辑像素）
const COLLISION_STEP_LEFT_LOGICAL: f64 = 48.0;
/// 可见状态下判定右侧空间可向右回收的最小变化阈值（逻辑像素）
const SHRINK_HYSTERESIS_LOGICAL: f64 = 6.0;
/// 判定像素与顶栏背景色存在明显差异的单通道阈值
const BG_COLOR_DIFF_THRESHOLD: u8 = 18;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TargetClientGeometry {
    pub hwnd: isize,
    pub client_left: i32,
    pub client_top: i32,
    pub client_width: i32,
    pub client_height: i32,
    pub dpi: u32,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DynamicMarginDecision {
    /// 无需调整（处于死区或未发生变化）
    Keep,
    /// 立即向左避让（发现右侧按钮更宽或与悬浮窗发生遮挡）
    ExpandLeft(f64),
    /// 候选向右回收（右侧空白变宽，交由控制器经防抖确认后贴回）
    ShrinkRight(f64),
}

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

/// 纯函数：使用自定义右侧预留宽度，根据 Antigravity 客户区物理屏幕矩形与 DPI 计算顶栏贴靠坐标。
/// 当目标窗口过窄无法放下悬浮窗（避免遮挡右侧官方图标）时返回 `None`。
#[allow(clippy::too_many_arguments)]
pub fn compute_top_bar_anchor_rect_with_right_margin(
    client_left: i32,
    client_top: i32,
    client_width: i32,
    client_height: i32,
    dpi: u32,
    bar_logical_width: f64,
    bar_logical_height: f64,
    right_margin_logical: f64,
) -> Option<AnchorPlacement> {
    let scale = (dpi.max(96) as f64) / 96.0;
    let clamped_margin = right_margin_logical
        .clamp(TOP_BAR_RIGHT_MARGIN_LOGICAL, TOP_BAR_MAX_RIGHT_MARGIN_LOGICAL);
    let bar_w = (bar_logical_width.max(120.0) * scale).round() as i32;
    let bar_h = (bar_logical_height.max(24.0) * scale).round() as i32;
    let right_margin = (clamped_margin * scale).round() as i32;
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

/// 纯函数：使用默认右侧预留宽度计算顶栏贴靠物理坐标（仅单元测试辅助）。
#[cfg(test)]
pub fn compute_top_bar_anchor_rect(
    client_left: i32,
    client_top: i32,
    client_width: i32,
    client_height: i32,
    dpi: u32,
    bar_logical_width: f64,
    bar_logical_height: f64,
) -> Option<AnchorPlacement> {
    compute_top_bar_anchor_rect_with_right_margin(
        client_left,
        client_top,
        client_width,
        client_height,
        dpi,
        bar_logical_width,
        bar_logical_height,
        TOP_BAR_RIGHT_MARGIN_LOGICAL,
    )
}

#[inline]
fn pixel_differs_from_bg(r: u8, g: u8, b: u8, bg: (u8, u8, u8)) -> bool {
    r.abs_diff(bg.0)
        .max(g.abs_diff(bg.1))
        .max(b.abs_diff(bg.2))
        >= BG_COLOR_DIFF_THRESHOLD
}

struct ColorBucket {
    key: (u8, u8, u8),
    count: u32,
    r_sum: u64,
    g_sum: u64,
    b_sum: u64,
}

/// 纯函数：从顶栏条带的首尾采样行中提取占比最高的主背景 RGB（按 4 级步长合并微弱抗锯齿噪声）。
pub fn detect_dominant_bg_rgb(bgra: &[u8], strip_w: usize, strip_h: usize) -> Option<(u8, u8, u8)> {
    if strip_w == 0 || strip_h == 0 || bgra.len() < strip_w * strip_h * 4 {
        return None;
    }
    let mut buckets: Vec<ColorBucket> = Vec::new();
    let sample_rows: &[usize] = if strip_h >= 2 {
        &[0, strip_h - 1]
    } else {
        &[0]
    };
    for &row in sample_rows {
        let row_off = row * strip_w * 4;
        for col in 0..strip_w {
            let idx = row_off + col * 4;
            let b = bgra[idx];
            let g = bgra[idx + 1];
            let r = bgra[idx + 2];
            let key = (r >> 2, g >> 2, b >> 2);
            if let Some(entry) = buckets.iter_mut().find(|e| e.key == key) {
                entry.count += 1;
                entry.r_sum += r as u64;
                entry.g_sum += g as u64;
                entry.b_sum += b as u64;
            } else {
                buckets.push(ColorBucket {
                    key,
                    count: 1,
                    r_sum: r as u64,
                    g_sum: g as u64,
                    b_sum: b as u64,
                });
            }
        }
    }
    let best = buckets.into_iter().max_by_key(|e| e.count)?;
    let cnt = best.count as u64;
    Some((
        (best.r_sum / cnt) as u8,
        (best.g_sum / cnt) as u8,
        (best.b_sum / cnt) as u8,
    ))
}

/// 纯函数：根据顶栏第 2 行右侧 BGRA 像素条带，自右向左扫描官方按钮集群的左边界并决策动态右边距。
#[allow(clippy::too_many_arguments)]
pub fn resolve_dynamic_right_margin_from_strip(
    bgra: &[u8],
    strip_x: i32,
    strip_w: usize,
    strip_h: usize,
    client_right: i32,
    dpi: u32,
    bg_rgb: (u8, u8, u8),
    bar_right_if_visible: Option<i32>,
    current_margin_logical: f64,
) -> DynamicMarginDecision {
    if strip_w == 0 || strip_h == 0 || bgra.len() < strip_w * strip_h * 4 {
        return DynamicMarginDecision::Keep;
    }

    let scale = (dpi.max(96) as f64) / 96.0;
    let current = current_margin_logical
        .clamp(TOP_BAR_RIGHT_MARGIN_LOGICAL, TOP_BAR_MAX_RIGHT_MARGIN_LOGICAL);
    let min_col_hits = if strip_h <= 2 { 1 } else { 2 };
    let cluster_break_px = (RIGHT_CLUSTER_BREAK_GAP_LOGICAL * scale).round() as i32;
    let min_margin_px = (TOP_BAR_RIGHT_MARGIN_LOGICAL * scale).round() as i32;

    let mut leftmost_occupied_x: Option<i32> = None;
    let mut blank_run: i32 = 0;

    for col in (0..strip_w).rev() {
        let mut hits = 0usize;
        for row in 0..strip_h {
            let idx = (row * strip_w + col) * 4;
            let b = bgra[idx];
            let g = bgra[idx + 1];
            let r = bgra[idx + 2];
            if pixel_differs_from_bg(r, g, b, bg_rgb) {
                hits += 1;
                if hits >= min_col_hits {
                    break;
                }
            }
        }
        let x = strip_x + col as i32;
        if hits >= min_col_hits {
            leftmost_occupied_x = Some(x);
            blank_run = 0;
        } else {
            blank_run += 1;
            if (client_right - x) >= min_margin_px && blank_run >= cluster_break_px {
                break;
            }
        }
    }

    match bar_right_if_visible {
        None => {
            let target = match leftmost_occupied_x {
                Some(occ_x) => (((client_right - occ_x) as f64) / scale
                    + RIGHT_OBSTACLE_GAP_LOGICAL)
                    .ceil(),
                None => TOP_BAR_RIGHT_MARGIN_LOGICAL,
            }
            .clamp(TOP_BAR_RIGHT_MARGIN_LOGICAL, TOP_BAR_MAX_RIGHT_MARGIN_LOGICAL);

            if target > current + 1.0 {
                DynamicMarginDecision::ExpandLeft(target)
            } else if current - target > 1.0 {
                DynamicMarginDecision::ShrinkRight(target)
            } else {
                DynamicMarginDecision::Keep
            }
        }
        Some(bar_right) => {
            let touch_px = (3.0 * scale).round() as i32;
            let min_gap_px = (RIGHT_OBSTACLE_MIN_GAP_LOGICAL * scale).round() as i32;

            if let Some(occ_x) = leftmost_occupied_x {
                // 按钮像素直接紧贴悬浮窗右缘（可能被悬浮窗遮挡左半部）：先快速向左让出视野
                if occ_x <= strip_x + touch_px {
                    let stepped = (current + COLLISION_STEP_LEFT_LOGICAL)
                        .min(TOP_BAR_MAX_RIGHT_MARGIN_LOGICAL)
                        .ceil();
                    return if stepped > current + 0.5 {
                        DynamicMarginDecision::ExpandLeft(stepped)
                    } else {
                        DynamicMarginDecision::Keep
                    };
                }

                let target = (((client_right - occ_x) as f64) / scale + RIGHT_OBSTACLE_GAP_LOGICAL)
                    .ceil()
                    .clamp(TOP_BAR_RIGHT_MARGIN_LOGICAL, TOP_BAR_MAX_RIGHT_MARGIN_LOGICAL);

                if occ_x < bar_right + min_gap_px && target > current + 1.0 {
                    DynamicMarginDecision::ExpandLeft(target)
                } else if current - target >= SHRINK_HYSTERESIS_LOGICAL {
                    DynamicMarginDecision::ShrinkRight(target)
                } else {
                    DynamicMarginDecision::Keep
                }
            } else if current - TOP_BAR_RIGHT_MARGIN_LOGICAL >= SHRINK_HYSTERESIS_LOGICAL {
                DynamicMarginDecision::ShrinkRight(TOP_BAR_RIGHT_MARGIN_LOGICAL)
            } else {
                DynamicMarginDecision::Keep
            }
        }
    }
}

/// 纯函数：根据悬浮窗物理位置与锚点中心逻辑偏移，计算悬停提示气泡物理左上角位置
pub fn compute_tooltip_position(
    bar_rect: AnchorPlacement,
    anchor_center_logical_x: f64,
    tip_logical_width: f64,
) -> (i32, i32, i32, i32) {
    let scale = (bar_rect.scale_milli.max(1000) as f64) / 1000.0;
    let tip_w = (tip_logical_width.max(48.0) * scale).round() as i32;
    let tip_h = (26.0 * scale).round() as i32;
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
    use std::ffi::c_void;
    use std::mem;
    use std::ptr;
    use windows_sys::Win32::Foundation::{HWND, POINT, RECT};
    use windows_sys::Win32::Graphics::Gdi::{
        BitBlt, ClientToScreen, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject,
        GetDC, GetMonitorInfoW, GetPixel, MonitorFromWindow, ReleaseDC, SelectObject, BITMAPINFO,
        BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, MONITORINFO, MONITOR_DEFAULTTONEAREST, SRCCOPY,
    };
    use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetClassNameW, GetClientRect, GetForegroundWindow, GetWindow, GetWindowLongPtrW,
        GetWindowThreadProcessId, IsIconic, IsWindowVisible, SetWindowLongPtrW, SetWindowPos,
        ShowWindow, GWL_EXSTYLE, GW_OWNER, HWND_TOPMOST, SWP_FRAMECHANGED, SWP_NOACTIVATE,
        SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW, SW_HIDE, WS_EX_APPWINDOW, WS_EX_NOACTIVATE,
        WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT,
    };

    const CLR_INVALID: u32 = 0xFFFF_FFFF;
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

    fn extract_hwnd(window: &slint::Window) -> Option<HWND> {
        let binding = window.window_handle();
        let handle = binding.window_handle().ok()?;
        match handle.as_raw() {
            RawWindowHandle::Win32(h) => Some(h.hwnd.get() as HWND),
            _ => None,
        }
    }

    /// 为悬停提示气泡开启 Win11 原生平滑圆角、系统阴影与主题匹配的 1px 细边（Win10 安全无操作）
    pub fn apply_tooltip_dwm_style(window: &slint::Window, dark_mode: bool) {
        let Some(hwnd) = extract_hwnd(window) else {
            return;
        };
        let corner = DWMWCP_ROUND;
        // COLORREF 格式为 0x00BBGGRR：日间 #E4E4E7 / 夜间 #3F3F46
        let border_color: u32 = if dark_mode { 0x0046_3F3F } else { 0x00E7_E4E4 };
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

    /// 通过单次 Win32 GDI `BitBlt` 扫描顶栏第 2 行右侧区域，自动识别右侧官方按钮/更新按钮左边界并返回动态避让决策
    pub fn probe_top_bar_right_margin(
        geom: TargetClientGeometry,
        known_bg_rgb: Option<(u8, u8, u8)>,
        bar_right_if_visible: Option<i32>,
        current_margin_logical: f64,
    ) -> Option<DynamicMarginDecision> {
        let scale = (geom.dpi.max(96) as f64) / 96.0;
        let offset_y = (TOP_BAR_OFFSET_Y_LOGICAL * scale).round() as i32;
        let bar_h = (FLOATING_BAR_HEIGHT_LOGICAL * scale).round() as i32;
        let left_safe = (TOP_BAR_LEFT_SAFE_LOGICAL * scale).round() as i32;
        if geom.client_height < offset_y + bar_h + 16 {
            return None;
        }

        let pad_y = (3.0 * scale).round() as i32;
        let strip_y = geom.client_top + offset_y + pad_y;
        let strip_h = (bar_h - pad_y * 2).max(8);

        let client_right = geom.client_left + geom.client_width;
        let scan_right = client_right - (12.0 * scale).round() as i32;
        let min_left = geom.client_left + left_safe;

        let strip_x = match bar_right_if_visible {
            Some(bar_right) => (bar_right + 2).max(min_left),
            None => {
                let max_span = ((TOP_BAR_MAX_RIGHT_MARGIN_LOGICAL
                    + RIGHT_CLUSTER_BREAK_GAP_LOGICAL)
                    * scale)
                    .round() as i32;
                (client_right - max_span).max(min_left)
            }
        };

        let strip_w = scan_right - strip_x + 1;
        if strip_w < 6 || strip_h < 4 {
            return None;
        }

        let w_usize = strip_w as usize;
        let h_usize = strip_h as usize;
        let byte_len = w_usize.checked_mul(h_usize)?.checked_mul(4)?;

        unsafe {
            let screen_dc = GetDC(ptr::null_mut());
            if screen_dc.is_null() {
                return None;
            }
            let mem_dc = CreateCompatibleDC(screen_dc);
            if mem_dc.is_null() {
                ReleaseDC(ptr::null_mut(), screen_dc);
                return None;
            }

            let mut bmi: BITMAPINFO = mem::zeroed();
            bmi.bmiHeader = BITMAPINFOHEADER {
                biSize: mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: strip_w,
                biHeight: -strip_h, // 负值表示自顶向下扫描行序
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                biSizeImage: 0,
                biXPelsPerMeter: 0,
                biYPelsPerMeter: 0,
                biClrUsed: 0,
                biClrImportant: 0,
            };

            let mut bits_ptr: *mut c_void = ptr::null_mut();
            let hbmp = CreateDIBSection(
                mem_dc,
                &bmi,
                DIB_RGB_COLORS,
                &mut bits_ptr,
                ptr::null_mut(),
                0,
            );
            if hbmp.is_null() || bits_ptr.is_null() {
                if !hbmp.is_null() {
                    DeleteObject(hbmp);
                }
                DeleteDC(mem_dc);
                ReleaseDC(ptr::null_mut(), screen_dc);
                return None;
            }

            let old_obj = SelectObject(mem_dc, hbmp);
            let blt_ok = BitBlt(
                mem_dc,
                0,
                0,
                strip_w,
                strip_h,
                screen_dc,
                strip_x,
                strip_y,
                SRCCOPY,
            ) != 0;

            let decision = if blt_ok {
                let pixels = std::slice::from_raw_parts(bits_ptr as *const u8, byte_len);
                // 无遮挡首扫时从宽条带直接提取最新主题底色；可见状态下优先用悬浮窗左侧实时采样底色
                let bg_rgb = match bar_right_if_visible {
                    None => detect_dominant_bg_rgb(pixels, w_usize, h_usize).or(known_bg_rgb),
                    Some(_) => known_bg_rgb.or_else(|| detect_dominant_bg_rgb(pixels, w_usize, h_usize)),
                };
                bg_rgb.map(|bg| {
                    resolve_dynamic_right_margin_from_strip(
                        pixels,
                        strip_x,
                        w_usize,
                        h_usize,
                        client_right,
                        geom.dpi,
                        bg,
                        bar_right_if_visible,
                        current_margin_logical,
                    )
                })
            } else {
                None
            };

            SelectObject(mem_dc, old_obj);
            DeleteObject(hbmp);
            DeleteDC(mem_dc);
            ReleaseDC(ptr::null_mut(), screen_dc);
            decision
        }
    }

    fn is_antigravity_main_window(hwnd: HWND, antigravity_pids: &[u32]) -> bool {
        if hwnd.is_null() {
            return false;
        }
        unsafe {
            let mut pid: u32 = 0;
            GetWindowThreadProcessId(hwnd, &mut pid);
            if !antigravity_pids.contains(&pid) {
                return false;
            }
            // 过滤归属同进程的原生文件选择框、模态子对话框等有 Owner 的窗口
            if !GetWindow(hwnd, GW_OWNER).is_null() {
                return false;
            }
            // 精准锁定 Electron/Chromium 主窗口类，排除 #32770 等原生系统对话框
            let mut cls_buf = [0u16; 64];
            let len = GetClassNameW(hwnd, cls_buf.as_mut_ptr(), cls_buf.len() as i32);
            if len <= 0 {
                return false;
            }
            let cls = String::from_utf16_lossy(&cls_buf[..len as usize]);
            cls == "Chrome_WidgetWin_1"
        }
    }

    fn is_client_rect_fullscreen(
        hwnd: HWND,
        left: i32,
        top: i32,
        width: i32,
        height: i32,
    ) -> bool {
        unsafe {
            let hmon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
            if hmon.is_null() {
                return false;
            }
            let mut mi = MONITORINFO {
                cbSize: mem::size_of::<MONITORINFO>() as u32,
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
            if GetMonitorInfoW(hmon, &mut mi) == 0 {
                return false;
            }
            left <= mi.rcMonitor.left
                && top <= mi.rcMonitor.top
                && left + width >= mi.rcMonitor.right
                && top + height >= mi.rcMonitor.bottom
        }
    }

    /// 探测当前前台是否为官方 Antigravity 主窗口（或其悬浮窗自身），若是则返回其客户区几何与 DPI
    pub fn resolve_foreground_antigravity_geometry(
        antigravity_pids: &[u32],
        bar_window: Option<&slint::Window>,
        tip_window: Option<&slint::Window>,
        last_antigravity_hwnd: &mut Option<isize>,
    ) -> Option<TargetClientGeometry> {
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
            if !is_antigravity_main_window(prev, antigravity_pids) {
                *last_antigravity_hwnd = None;
                return None;
            }
            prev
        } else {
            if !is_antigravity_main_window(fg, antigravity_pids) {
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
            let client_width = client.right - client.left;
            let client_height = client.bottom - client.top;
            // F11 全屏隐藏顶栏时自动隐藏悬浮窗，避免遮挡代码编辑区
            if is_client_rect_fullscreen(target_hwnd, origin.x, origin.y, client_width, client_height)
            {
                return None;
            }
            let dpi = GetDpiForWindow(target_hwnd);
            Some(TargetClientGeometry {
                hwnd: target_hwnd as isize,
                client_left: origin.x,
                client_top: origin.y,
                client_width,
                client_height,
                dpi,
            })
        }
    }
}

#[cfg(not(target_os = "windows"))]
mod win {
    use super::*;

    pub fn apply_tooltip_dwm_style(_window: &slint::Window, _dark_mode: bool) {}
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
    pub fn probe_top_bar_right_margin(
        _geom: TargetClientGeometry,
        _known_bg_rgb: Option<(u8, u8, u8)>,
        _bar_right_if_visible: Option<i32>,
        _current_margin_logical: f64,
    ) -> Option<DynamicMarginDecision> {
        None
    }
    pub fn resolve_foreground_antigravity_geometry(
        _antigravity_pids: &[u32],
        _bar_window: Option<&slint::Window>,
        _tip_window: Option<&slint::Window>,
        _last_antigravity_hwnd: &mut Option<isize>,
    ) -> Option<TargetClientGeometry> {
        None
    }
}

pub use win::{
    apply_tooltip_dwm_style, configure_floating_bar, configure_floating_tooltip,
    hide_without_activate, place_topmost_no_activate, probe_top_bar_right_margin,
    resolve_foreground_antigravity_geometry, sample_top_bar_bg_rgb,
};

#[cfg(test)]
mod tests {
    use super::*;

    fn make_bgra_strip(w: usize, h: usize, bg: (u8, u8, u8)) -> Vec<u8> {
        let mut buf = vec![0u8; w * h * 4];
        for px in buf.as_chunks_mut::<4>().0 {
            px[0] = bg.2;
            px[1] = bg.1;
            px[2] = bg.0;
            px[3] = 255;
        }
        buf
    }

    fn paint_rect(
        buf: &mut [u8],
        strip_size: (usize, usize),
        xs: std::ops::Range<usize>,
        ys: std::ops::Range<usize>,
        rgb: (u8, u8, u8),
    ) {
        let (strip_w, strip_h) = strip_size;
        for y in ys.start.min(strip_h)..ys.end.min(strip_h) {
            for x in xs.start.min(strip_w)..xs.end.min(strip_w) {
                let idx = (y * strip_w + x) * 4;
                buf[idx] = rgb.2;
                buf[idx + 1] = rgb.1;
                buf[idx + 2] = rgb.0;
                buf[idx + 3] = 255;
            }
        }
    }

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
    fn anchor_rect_respects_dynamic_right_margin() {
        let p = compute_top_bar_anchor_rect_with_right_margin(
            0, 0, 1280, 800, 96, 260.0, 28.0, 140.0,
        )
        .unwrap();
        assert_eq!(p.x, 1280 - 140 - 260);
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
        assert_eq!((tx, ty, tw, th), (900, 118, 80, 26));
    }

    #[test]
    fn dynamic_margin_detects_update_pill_on_unobstructed_scan() {
        // 100% DPI，客户区右缘 x=1000，条带覆盖 x=600..988（宽 388，高 20），深色顶栏
        let bg = (18, 17, 19);
        let blue = (43, 117, 225);
        let icon = (188, 191, 197);
        let strip_x = 600;
        let strip_w = 388;
        let strip_h = 20;
        let mut buf = make_bgra_strip(strip_w, strip_h, bg);

        // 模拟右侧 ⋮ (x=978..981) 与 Update 按钮 (x=876..956)
        paint_rect(&mut buf, (strip_w, strip_h), 378..381, 4..16, icon);
        paint_rect(&mut buf, (strip_w, strip_h), 276..356, 2..18, blue);
        // 模拟左侧长标题在更远处 (x=610..670)，中间空白 > 36px，不应被误纳入右侧集群
        paint_rect(&mut buf, (strip_w, strip_h), 10..70, 5..15, icon);

        assert_eq!(detect_dominant_bg_rgb(&buf, strip_w, strip_h), Some(bg));

        let decision = resolve_dynamic_right_margin_from_strip(
            &buf,
            strip_x,
            strip_w,
            strip_h,
            1000,
            96,
            bg,
            None,
            TOP_BAR_RIGHT_MARGIN_LOGICAL,
        );
        // Update 左缘在 x=876（距右缘 124px），加上 10px 间距 = 134px
        assert_eq!(decision, DynamicMarginDecision::ExpandLeft(134.0));
    }

    #[test]
    fn dynamic_margin_keeps_default_for_standard_three_icons() {
        let bg = (250, 250, 250);
        let icon = (80, 80, 85);
        let strip_x = 600;
        let strip_w = 388;
        let strip_h = 20;
        let mut buf = make_bgra_strip(strip_w, strip_h, bg);

        // 常规 3 图标占据 x=906..982（距右缘 94px，加 10px = 104px <= 默认 106px）
        paint_rect(&mut buf, (strip_w, strip_h), 378..382, 4..16, icon);
        paint_rect(&mut buf, (strip_w, strip_h), 342..356, 4..16, icon);
        paint_rect(&mut buf, (strip_w, strip_h), 306..320, 4..16, icon);

        let decision = resolve_dynamic_right_margin_from_strip(
            &buf,
            strip_x,
            strip_w,
            strip_h,
            1000,
            96,
            bg,
            None,
            TOP_BAR_RIGHT_MARGIN_LOGICAL,
        );
        assert_eq!(decision, DynamicMarginDecision::Keep);
    }

    #[test]
    fn dynamic_margin_steps_left_on_collision_and_shrinks_after_button_disappears() {
        let bg = (18, 17, 19);
        let blue = (43, 117, 225);
        let icon = (188, 191, 197);

        // 场景 1：悬浮窗已显示在 bar_right=894（margin=106），Update 按钮突然出现紧贴 bar_right
        let bar_right = 894;
        let strip_x = bar_right + 2; // 896
        let strip_w = 988 - strip_x + 1; // 93
        let strip_h = 20;
        let mut buf = make_bgra_strip(strip_w as usize, strip_h, bg);
        paint_rect(&mut buf, (strip_w as usize, strip_h), 0..62, 2..18, blue);
        paint_rect(&mut buf, (strip_w as usize, strip_h), 82..85, 4..16, icon);

        let collide = resolve_dynamic_right_margin_from_strip(
            &buf,
            strip_x,
            strip_w as usize,
            strip_h,
            1000,
            96,
            bg,
            Some(bar_right),
            106.0,
        );
        assert_eq!(collide, DynamicMarginDecision::ExpandLeft(154.0));

        // 场景 2：左移后 Update 消失，仅剩 ⋮ (x=978..981)，右侧空出大片区域，应触发右移回收至 106
        let shifted_bar_right = 846; // margin=154
        let strip_x2 = shifted_bar_right + 2; // 848
        let strip_w2 = (988 - strip_x2 + 1) as usize;
        let mut buf2 = make_bgra_strip(strip_w2, strip_h, bg);
        paint_rect(&mut buf2, (strip_w2, strip_h), 130..133, 4..16, icon);

        let shrink = resolve_dynamic_right_margin_from_strip(
            &buf2,
            strip_x2,
            strip_w2,
            strip_h,
            1000,
            96,
            bg,
            Some(shifted_bar_right),
            154.0,
        );
        assert_eq!(shrink, DynamicMarginDecision::ShrinkRight(106.0));
    }
}
