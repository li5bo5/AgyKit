//! 原生 Win32 分层顶栏悬浮窗、悬停气泡与顶层消息宿主

use crate::platform::floating_bar::{
    compute_tooltip_position, AnchorPlacement, FLOATING_BAR_HEIGHT_LOGICAL,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FloatingBarViewState {
    pub dark_mode: bool,
    /// 窄空间自适应紧凑等级：0=全部4项 / 1=上下文%+缓存+速率 / 2=上下文%+缓存 / 3=缓存
    pub compact_level: u8,
    pub compact_count_text: String,
    pub context_pct_text: String,
    pub cache_countdown_text: String,
    pub cache_expiring: bool,
    pub tps_text: String,
    /// 非空时切换为自动切号倒计时胶囊模式
    pub countdown_text: String,
}

impl Default for FloatingBarViewState {
    fn default() -> Self {
        Self {
            dark_mode: false,
            compact_level: 0,
            compact_count_text: "0".to_string(),
            context_pct_text: "--%".to_string(),
            cache_countdown_text: "--".to_string(),
            cache_expiring: false,
            tps_text: "0 tok/s".to_string(),
            countdown_text: String::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Rgba {
    r: u8,
    g: u8,
    b: u8,
    a: u8,
}

impl Rgba {
    const fn new(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }

    const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b, a: 255 }
    }
}

#[derive(Debug, Clone, PartialEq)]
struct ChipLayout {
    x: f32,
    width: f32,
    text: String,
    tip: &'static str,
    warn: bool,
}

#[derive(Debug, Clone, PartialEq)]
struct CountdownLayout {
    total_width: f32,
    text_x: f32,
    text_w: f32,
    cancel_x: f32,
    cancel_y: f32,
    cancel_w: f32,
    cancel_h: f32,
    text: String,
}

const OUTER_PAD_X_LOGICAL: f32 = 2.0;
const CHIP_SPACING_LOGICAL: f32 = 4.0;
const CHIP_HEIGHT_LOGICAL: f32 = FLOATING_BAR_HEIGHT_LOGICAL as f32;
const CHIP_RADIUS_LOGICAL: f32 = CHIP_HEIGHT_LOGICAL * 0.5;
const COUNTDOWN_PAD_LEFT_LOGICAL: f32 = 10.0;
const COUNTDOWN_PAD_RIGHT_LOGICAL: f32 = 3.0;
const COUNTDOWN_GAP_LOGICAL: f32 = 6.0;
const CANCEL_BTN_HEIGHT_LOGICAL: f32 = 20.0;
const CANCEL_BTN_PAD_X_LOGICAL: f32 = 8.0;
const TOOLTIP_RADIUS_LOGICAL: f32 = 8.0;
const TOOLTIP_PAD_X_LOGICAL: f32 = 11.0;
const TOOLTIP_SHADOW_PAD_X_LOGICAL: f32 = 4.0;
const TOOLTIP_SHADOW_PAD_TOP_LOGICAL: f32 = 3.0;
const TOOLTIP_SHADOW_PAD_BOTTOM_LOGICAL: f32 = 6.0;

#[inline]
fn mul_div255(a: u8, b: u8) -> u8 {
    (((a as u32) * (b as u32) + 127) / 255) as u8
}

/// 将直通色按 Porter-Duff `Source-Over` 合成到预乘 BGRA 像素上，钳制 `C <= A` 以满足 `UpdateLayeredWindow` 预乘不变量
#[inline]
fn blend_over_premul(dst: &mut [u8], color: Rgba, coverage_0_255: u8) {
    let sa = mul_div255(color.a, coverage_0_255);
    if sa == 0 {
        return;
    }
    let sp_r = mul_div255(color.r, sa);
    let sp_g = mul_div255(color.g, sa);
    let sp_b = mul_div255(color.b, sa);
    let inv = 255 - sa;

    let out_b = sp_b.saturating_add(mul_div255(dst[0], inv));
    let out_g = sp_g.saturating_add(mul_div255(dst[1], inv));
    let out_r = sp_r.saturating_add(mul_div255(dst[2], inv));
    let out_a = sa.saturating_add(mul_div255(dst[3], inv));

    dst[0] = out_b.min(out_a);
    dst[1] = out_g.min(out_a);
    dst[2] = out_r.min(out_a);
    dst[3] = out_a;
}

/// 写入 `WS_EX_LAYERED` 隐形鼠标热区像素（`alpha = 1` 避免 `alpha = 0` 穿透鼠标；浅色 `pRGB=(1,1,1)` / 深色 `pRGB=(0,0,0)` 视觉零色差且满足 `C <= A`）
#[inline]
fn write_hit_transparent_pixel(dst: &mut [u8], dark_mode: bool) {
    if dst[3] == 0 {
        let c = if dark_mode { 0u8 } else { 1u8 };
        dst[0] = c;
        dst[1] = c;
        dst[2] = c;
        dst[3] = 1;
    }
}

/// 圆角矩形 `[x0, x1) × [y0, y1)` 的有向距离（负值位于内部）
#[inline]
fn rounded_rect_sdf(px: f32, py: f32, x0: f32, y0: f32, x1: f32, y1: f32, radius: f32) -> f32 {
    let cx = (x0 + x1) * 0.5;
    let cy = (y0 + y1) * 0.5;
    let hx = ((x1 - x0) * 0.5).max(0.0);
    let hy = ((y1 - y0) * 0.5).max(0.0);
    let r = radius.clamp(0.0, hx.min(hy));
    let qx = (px - cx).abs() - (hx - r);
    let qy = (py - cy).abs() - (hy - r);
    let outside = qx.max(0.0).hypot(qy.max(0.0));
    let inside = qx.max(qy).min(0.0);
    outside + inside - r
}

/// 在预乘 BGRA 画布上绘制抗锯齿圆角矩形（支持可选内描边；`hit_transparent_dark` 为 `Some` 时改为写入 `alpha = 1` 隐形热区）
#[allow(clippy::too_many_arguments)]
fn draw_rounded_rect(
    buf: &mut [u8],
    buf_w: usize,
    buf_h: usize,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    radius: f32,
    fill: Option<Rgba>,
    border: Option<(Rgba, f32)>,
    hit_transparent_dark: Option<bool>,
) {
    if buf_w == 0 || buf_h == 0 || x1 <= x0 || y1 <= y0 {
        return;
    }
    let min_x = (x0.floor() as i32 - 1).clamp(0, buf_w as i32) as usize;
    let max_x = (x1.ceil() as i32 + 1).clamp(0, buf_w as i32) as usize;
    let min_y = (y0.floor() as i32 - 1).clamp(0, buf_h as i32) as usize;
    let max_y = (y1.ceil() as i32 + 1).clamp(0, buf_h as i32) as usize;

    for y in min_y..max_y {
        let py = y as f32 + 0.5;
        let row_off = y * buf_w * 4;
        for x in min_x..max_x {
            let px = x as f32 + 0.5;
            let sd = rounded_rect_sdf(px, py, x0, y0, x1, y1, radius);
            let outer_cov = (0.5 - sd).clamp(0.0, 1.0);
            if outer_cov <= 0.0 {
                continue;
            }
            let pixel = &mut buf[row_off + x * 4..row_off + x * 4 + 4];
            if let Some(dark) = hit_transparent_dark {
                if outer_cov >= 0.5 {
                    write_hit_transparent_pixel(pixel, dark);
                }
                continue;
            }
            if let Some((border_col, border_w)) = border {
                let inner_cov = (0.5 - (sd + border_w)).clamp(0.0, 1.0);
                let border_cov = (outer_cov - inner_cov).max(0.0);
                if let Some(fill_col) = fill {
                    if inner_cov > 0.0 {
                        blend_over_premul(pixel, fill_col, (inner_cov * 255.0).round() as u8);
                    }
                }
                if border_cov > 0.0 {
                    blend_over_premul(pixel, border_col, (border_cov * 255.0).round() as u8);
                }
            } else if let Some(fill_col) = fill {
                blend_over_premul(pixel, fill_col, (outer_cov * 255.0).round() as u8);
            }
        }
    }
}

/// 用 SDF 衰减在预乘画布上绘制气泡柔和外阴影（`UpdateLayeredWindow` 分层窗无系统 DWM 阴影）
#[allow(clippy::too_many_arguments)]
fn draw_soft_shadow(
    buf: &mut [u8],
    buf_w: usize,
    buf_h: usize,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    radius: f32,
    offset_y: f32,
    spread: f32,
    max_alpha: u8,
) {
    if buf_w == 0 || buf_h == 0 || spread <= 0.0 || max_alpha == 0 {
        return;
    }
    let sy0 = y0 + offset_y;
    let sy1 = y1 + offset_y;
    let min_x = ((x0 - spread).floor() as i32).clamp(0, buf_w as i32) as usize;
    let max_x = ((x1 + spread).ceil() as i32).clamp(0, buf_w as i32) as usize;
    let min_y = ((sy0 - spread).floor() as i32).clamp(0, buf_h as i32) as usize;
    let max_y = ((sy1 + spread).ceil() as i32).clamp(0, buf_h as i32) as usize;

    let shadow_col = Rgba::new(0, 0, 0, max_alpha);
    for y in min_y..max_y {
        let py = y as f32 + 0.5;
        let row_off = y * buf_w * 4;
        for x in min_x..max_x {
            let px = x as f32 + 0.5;
            let sd = rounded_rect_sdf(px, py, x0, sy0, x1, sy1, radius);
            if sd >= spread {
                continue;
            }
            let t = if sd <= 0.0 {
                1.0
            } else {
                let u = 1.0 - (sd / spread);
                u * u
            };
            let cov = (t * 255.0).round() as u8;
            if cov > 0 {
                let pixel = &mut buf[row_off + x * 4..row_off + x * 4 + 4];
                blend_over_premul(pixel, shadow_col, cov);
            }
        }
    }
}

fn layout_metric_chips<F>(state: &FloatingBarViewState, compact_level: u8, mut measure_text: F) -> (Vec<ChipLayout>, f32)
where
    F: FnMut(&str) -> f32,
{
    let mut chips: Vec<ChipLayout> = Vec::with_capacity(4);
    let mut cursor_x = OUTER_PAD_X_LOGICAL;

    let specs: [(bool, f32, f32, &str, &'static str, bool); 4] = [
        (
            compact_level == 0,
            26.0,
            8.0,
            state.compact_count_text.as_str(),
            "上下文压缩",
            false,
        ),
        (
            compact_level <= 2,
            36.0,
            9.0,
            state.context_pct_text.as_str(),
            "上下文",
            false,
        ),
        (
            true,
            48.0,
            9.0,
            state.cache_countdown_text.as_str(),
            "缓存倒计时",
            state.cache_expiring,
        ),
        (
            compact_level <= 1,
            0.0,
            10.0,
            state.tps_text.as_str(),
            "实时速率",
            false,
        ),
    ];

    for (visible, min_w, pad_x, text, tip, warn) in specs {
        if !visible {
            continue;
        }
        if !chips.is_empty() {
            cursor_x += CHIP_SPACING_LOGICAL;
        }
        let text_w = measure_text(text);
        let chip_w = (text_w + pad_x * 2.0).max(min_w).ceil();
        chips.push(ChipLayout {
            x: cursor_x,
            width: chip_w,
            text: text.to_string(),
            tip,
            warn,
        });
        cursor_x += chip_w;
    }

    let total_w = (cursor_x + OUTER_PAD_X_LOGICAL).ceil().max(44.0);
    (chips, total_w)
}

fn layout_countdown_bar<F>(countdown_text: &str, mut measure_semibold: F) -> CountdownLayout
where
    F: FnMut(&str) -> f32,
{
    let text_w = measure_semibold(countdown_text).ceil();
    let cancel_text_w = measure_semibold("取消").ceil();
    let cancel_w = (cancel_text_w + CANCEL_BTN_PAD_X_LOGICAL * 2.0).ceil();
    let text_x = COUNTDOWN_PAD_LEFT_LOGICAL;
    let cancel_x = text_x + text_w + COUNTDOWN_GAP_LOGICAL;
    let cancel_y = (CHIP_HEIGHT_LOGICAL - CANCEL_BTN_HEIGHT_LOGICAL) * 0.5;
    let total_width = (cancel_x + cancel_w + COUNTDOWN_PAD_RIGHT_LOGICAL).ceil().max(80.0);
    CountdownLayout {
        total_width,
        text_x,
        text_w,
        cancel_x,
        cancel_y,
        cancel_w,
        cancel_h: CANCEL_BTN_HEIGHT_LOGICAL,
        text: countdown_text.to_string(),
    }
}

fn hit_test_chip(chips: &[ChipLayout], lx: f32, ly: f32) -> Option<usize> {
    if !(0.0..=CHIP_HEIGHT_LOGICAL).contains(&ly) {
        return None;
    }
    chips
        .iter()
        .position(|c| lx >= c.x && lx <= c.x + c.width)
}

fn hit_test_cancel(layout: &CountdownLayout, lx: f32, ly: f32) -> bool {
    lx >= layout.cancel_x
        && lx <= layout.cancel_x + layout.cancel_w
        && ly >= layout.cancel_y
        && ly <= layout.cancel_y + layout.cancel_h
}

/// 将 GDI 白字黑底位图按亮度转为灰阶覆盖率并预乘合成（绕过 GDI `DrawTextW` 不写 Alpha 通道的限制）；深色文字额外施加 0.84 伽马校正以保持笔画饱满度
fn composite_gdi_text_mask(
    dst: &mut [u8],
    dst_size: (usize, usize),
    mask_bgra: &[u8],
    mask_size: (usize, usize),
    dst_origin: (i32, i32),
    fg: Rgba,
) {
    let (dst_w, dst_h) = dst_size;
    let (mask_w, mask_h) = mask_size;
    let (dst_x, dst_y) = dst_origin;
    let fg_luma = (77u32 * fg.r as u32 + 150u32 * fg.g as u32 + 29u32 * fg.b as u32) >> 8;
    let darken_boost = fg_luma < 128;

    for sy in 0..mask_h {
        let dy = dst_y + sy as i32;
        if dy < 0 || dy >= dst_h as i32 {
            continue;
        }
        let dst_row = (dy as usize) * dst_w * 4;
        let src_row = sy * mask_w * 4;
        for sx in 0..mask_w {
            let dx = dst_x + sx as i32;
            if dx < 0 || dx >= dst_w as i32 {
                continue;
            }
            let s_idx = src_row + sx * 4;
            let b = mask_bgra[s_idx] as u32;
            let g = mask_bgra[s_idx + 1] as u32;
            let r = mask_bgra[s_idx + 2] as u32;
            let raw_cov = ((77 * r + 150 * g + 29 * b + 128) >> 8).min(255) as u8;
            if raw_cov == 0 {
                continue;
            }
            let cov = if darken_boost && raw_cov < 255 {
                let norm = raw_cov as f32 / 255.0;
                (norm.powf(0.84) * 255.0).round().clamp(0.0, 255.0) as u8
            } else {
                raw_cov
            };
            let d_idx = dst_row + (dx as usize) * 4;
            blend_over_premul(&mut dst[d_idx..d_idx + 4], fg, cov);
        }
    }
}

#[cfg(target_os = "windows")]
mod win {
    use super::*;
    use std::cell::RefCell;
    use std::ffi::OsStr;
    use std::mem;
    use std::os::windows::ffi::OsStrExt;
    use std::ptr;
    use std::rc::Rc;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::Once;
    use windows_sys::Win32::Foundation::{
        HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM,
    };
    use crate::platform::gdi::TopDownDibSection;
    use windows_sys::Win32::Graphics::Gdi::{
        CreateCompatibleDC, CreateFontW, DeleteDC, DeleteObject, DrawTextW, GetDC,
        GetTextExtentPoint32W, ReleaseDC, SelectObject, SetBkMode, SetTextColor, AC_SRC_ALPHA,
        AC_SRC_OVER, BLENDFUNCTION, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET,
        DEFAULT_PITCH, DT_CENTER, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, FF_DONTCARE, FW_NORMAL,
        FW_SEMIBOLD, HFONT, OUT_TT_PRECIS, TRANSPARENT,
    };
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        ReleaseCapture, SetCapture, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, GetWindowLongPtrW, KillTimer, LoadCursorW,
        RegisterClassExW, RegisterWindowMessageW, SetCursor, SetTimer, SetWindowDisplayAffinity,
        SetWindowLongPtrW, SetWindowPos, ShowWindow, UpdateLayeredWindow, CS_DBLCLKS,
        GWLP_USERDATA, HTCLIENT, HWND_TOPMOST, IDC_ARROW, IDC_HAND, MA_NOACTIVATE, SWP_NOACTIVATE,
        SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW, SW_HIDE, ULW_ALPHA, WDA_EXCLUDEFROMCAPTURE,
        WM_CAPTURECHANGED, WM_ERASEBKGND, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP,
        WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_NCDESTROY, WM_SETCURSOR, WM_TIMER, WNDCLASSEXW,
        WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT,
        WS_POPUP,
    };

    const WM_MOUSELEAVE: u32 = 0x02A3;
    const HOST_TIMER_ID: usize = 1;

    const BAR_CLASS_NAME: &str = "AgyKitNativeFloatingBar";
    const TIP_CLASS_NAME: &str = "AgyKitNativeFloatingTooltip";
    const HOST_CLASS_NAME: &str = "AgyKitNativeMsgHost";

    static REGISTER_CLASSES: Once = Once::new();
    static WM_TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);

    fn to_wide_null(s: &str) -> Vec<u16> {
        OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
    }

    fn create_ui_font(dpi: u32, semibold: bool) -> HFONT {
        let scale = (dpi.max(96) as f32) / 96.0;
        let height_px = -((12.0 * scale).round() as i32).max(10);
        let weight = if semibold { FW_SEMIBOLD } else { FW_NORMAL } as i32;
        let face = to_wide_null("Segoe UI");
        unsafe {
            CreateFontW(
                height_px,
                0,
                0,
                0,
                weight,
                0,
                0,
                0,
                DEFAULT_CHARSET.into(),
                OUT_TT_PRECIS.into(),
                CLIP_DEFAULT_PRECIS.into(),
                CLEARTYPE_QUALITY.into(),
                (DEFAULT_PITCH | FF_DONTCARE).into(),
                face.as_ptr(),
            )
        }
    }

    struct FontPair {
        dpi: u32,
        regular: HFONT,
        semibold: HFONT,
    }

    impl FontPair {
        fn new(dpi: u32) -> Self {
            Self {
                dpi,
                regular: create_ui_font(dpi, false),
                semibold: create_ui_font(dpi, true),
            }
        }

        fn ensure_dpi(&mut self, dpi: u32) {
            let norm = dpi.max(96);
            if self.dpi == norm {
                return;
            }
            self.destroy_fonts();
            self.dpi = norm;
            self.regular = create_ui_font(norm, false);
            self.semibold = create_ui_font(norm, true);
        }

        fn destroy_fonts(&mut self) {
            unsafe {
                if !self.regular.is_null() {
                    DeleteObject(self.regular);
                    self.regular = ptr::null_mut();
                }
                if !self.semibold.is_null() {
                    DeleteObject(self.semibold);
                    self.semibold = ptr::null_mut();
                }
            }
        }
    }

    impl Drop for FontPair {
        fn drop(&mut self) {
            self.destroy_fonts();
        }
    }

    fn with_text_measurer<R>(
        hfont: HFONT,
        dpi: u32,
        f: impl FnOnce(&mut dyn FnMut(&str) -> f32) -> R,
    ) -> R {
        let scale = (dpi.max(96) as f32) / 96.0;
        unsafe {
            let screen_dc = GetDC(ptr::null_mut());
            if screen_dc.is_null() {
                let mut fallback = |text: &str| -> f32 {
                    if text.is_empty() {
                        0.0
                    } else {
                        (text.chars().count() as f32) * 7.5
                    }
                };
                return f(&mut fallback);
            }
            let mem_dc = CreateCompatibleDC(screen_dc);
            if mem_dc.is_null() {
                ReleaseDC(ptr::null_mut(), screen_dc);
                let mut fallback = |text: &str| -> f32 {
                    if text.is_empty() {
                        0.0
                    } else {
                        (text.chars().count() as f32) * 7.5
                    }
                };
                return f(&mut fallback);
            }
            let old_font = SelectObject(mem_dc, hfont);
            let mut wide_buf: Vec<u16> = Vec::with_capacity(32);
            let mut measurer = |text: &str| -> f32 {
                if text.is_empty() {
                    return 0.0;
                }
                wide_buf.clear();
                wide_buf.extend(OsStr::new(text).encode_wide());
                let mut sz = SIZE { cx: 0, cy: 0 };
                let ok = GetTextExtentPoint32W(
                    mem_dc,
                    wide_buf.as_ptr(),
                    wide_buf.len() as i32,
                    &mut sz,
                ) != 0;
                if ok && sz.cx > 0 {
                    // 预留 1px 抗锯齿余量，防止末字被裁剪
                    (sz.cx as f32 + 1.0) / scale
                } else {
                    (text.chars().count() as f32) * 7.5
                }
            };
            let out = f(&mut measurer);
            SelectObject(mem_dc, old_font);
            DeleteDC(mem_dc);
            ReleaseDC(ptr::null_mut(), screen_dc);
            out
        }
    }

    fn measure_text_logical_px(hfont: HFONT, dpi: u32, text: &str) -> f32 {
        if text.is_empty() {
            return 0.0;
        }
        with_text_measurer(hfont, dpi, |m| m(text))
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_text_onto_premul(
        dst: &mut [u8],
        dst_w: usize,
        dst_h: usize,
        box_x: i32,
        box_y: i32,
        box_w: i32,
        box_h: i32,
        hfont: HFONT,
        text: &str,
        fg: Rgba,
    ) {
        if text.is_empty() || box_w <= 0 || box_h <= 0 || hfont.is_null() {
            return;
        }
        let wide: Vec<u16> = OsStr::new(text).encode_wide().collect();
        let w = box_w as usize;
        let h = box_h as usize;

        unsafe {
            let Some(mut dib) = TopDownDibSection::new(box_w, box_h) else {
                return;
            };
            dib.pixels_mut().fill(0);

            let old_font = SelectObject(dib.mem_dc(), hfont);
            SetBkMode(dib.mem_dc(), TRANSPARENT as i32);
            SetTextColor(dib.mem_dc(), 0x00FF_FFFF);

            let mut rc = RECT {
                left: 0,
                top: 0,
                right: box_w,
                bottom: box_h,
            };
            DrawTextW(
                dib.mem_dc(),
                wide.as_ptr(),
                wide.len() as i32,
                &mut rc,
                DT_SINGLELINE | DT_CENTER | DT_VCENTER | DT_NOPREFIX,
            );
            SelectObject(dib.mem_dc(), old_font);

            composite_gdi_text_mask(
                dst,
                (dst_w, dst_h),
                dib.pixels(),
                (w, h),
                (box_x, box_y),
                fg,
            );
        }
    }

    /// 将预乘 BGRA 内存缓冲原子提交给 `WS_EX_LAYERED` 窗口，并在不抢焦点前提下维持 `HWND_TOPMOST` 可见
    fn commit_layered_surface(
        hwnd: HWND,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        bgra_premul: &[u8],
    ) -> bool {
        if hwnd.is_null() || width <= 0 || height <= 0 {
            return false;
        }
        let expected = (width as usize) * (height as usize) * 4;
        if bgra_premul.len() < expected {
            return false;
        }
        unsafe {
            let Some(mut dib) = TopDownDibSection::new(width, height) else {
                return false;
            };
            dib.pixels_mut()[..expected].copy_from_slice(&bgra_premul[..expected]);

            let pt_dst = POINT { x, y };
            let sz = SIZE {
                cx: width,
                cy: height,
            };
            let pt_src = POINT { x: 0, y: 0 };
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            let ok = UpdateLayeredWindow(
                hwnd,
                dib.screen_dc(),
                &pt_dst,
                &sz,
                dib.mem_dc(),
                &pt_src,
                0,
                &blend,
                ULW_ALPHA,
            ) != 0;
            drop(dib);

            if ok {
                SetWindowPos(
                    hwnd,
                    HWND_TOPMOST,
                    x,
                    y,
                    width,
                    height,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
                );
            }
            ok
        }
    }

    #[derive(PartialEq, Eq)]
    struct BarRenderKey {
        state: FloatingBarViewState,
        width: i32,
        height: i32,
        dpi: u32,
        hovered_chip: Option<usize>,
        cancel_hovered: bool,
        cancel_pressed: bool,
    }

    struct OverlayInner {
        bar_hwnd: HWND,
        tip_hwnd: HWND,
        excluded_from_capture: bool,
        fonts: FontPair,
        state: FloatingBarViewState,
        anchor: Option<AnchorPlacement>,
        visible: bool,
        chips: Vec<ChipLayout>,
        countdown: Option<CountdownLayout>,
        hovered_chip: Option<usize>,
        cancel_hovered: bool,
        cancel_pressed: bool,
        tracking_leave: bool,
        tip_visible: bool,
        last_tip_key: Option<(String, bool, i32, i32, u32)>,
        last_render_key: Option<BarRenderKey>,
        on_open_main: Box<dyn Fn()>,
        on_cancel_auto_switch: Box<dyn Fn()>,
    }

    impl OverlayInner {
        fn current_dpi(&self) -> u32 {
            self.anchor
                .map(|a| ((a.scale_milli.max(1000) as f64) * 96.0 / 1000.0).round() as u32)
                .unwrap_or(96)
        }

        fn rebuild_layout(&mut self, dpi: u32) {
            self.fonts.ensure_dpi(dpi);
            if self.state.countdown_text.is_empty() {
                let hfont = self.fonts.regular;
                let (chips, _) = with_text_measurer(hfont, dpi, |m| {
                    layout_metric_chips(&self.state, self.state.compact_level, |s| m(s))
                });
                self.chips = chips;
                self.countdown = None;
                self.cancel_hovered = false;
                self.cancel_pressed = false;
                if let Some(idx) = self.hovered_chip {
                    if idx >= self.chips.len() {
                        self.hovered_chip = None;
                    }
                }
            } else {
                let hfont = self.fonts.semibold;
                self.countdown = Some(with_text_measurer(hfont, dpi, |m| {
                    layout_countdown_bar(&self.state.countdown_text, |s| m(s))
                }));
                self.chips.clear();
                self.hovered_chip = None;
            }
        }

        fn render_bar(&mut self, force: bool, move_window: bool) {
            let Some(anchor) = self.anchor else {
                return;
            };
            if self.bar_hwnd.is_null() || anchor.width <= 0 || anchor.height <= 0 {
                return;
            }
            let dpi = self.current_dpi();
            let render_key = BarRenderKey {
                state: self.state.clone(),
                width: anchor.width,
                height: anchor.height,
                dpi,
                hovered_chip: self.hovered_chip,
                cancel_hovered: self.cancel_hovered,
                cancel_pressed: self.cancel_pressed,
            };
            if !force && self.visible && self.last_render_key.as_ref() == Some(&render_key) {
                if move_window {
                    unsafe {
                        SetWindowPos(
                            self.bar_hwnd,
                            HWND_TOPMOST,
                            anchor.x,
                            anchor.y,
                            0,
                            0,
                            SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
                        );
                    }
                }
                return;
            }

            self.rebuild_layout(dpi);

            let scale = (anchor.scale_milli.max(1000) as f32) / 1000.0;
            let w = anchor.width as usize;
            let h = anchor.height as usize;
            let mut buf = vec![0u8; w * h * 4];
            let dark = self.state.dark_mode;

            if let Some(ref cd) = self.countdown {
                let warn_bg = if dark {
                    Rgba::rgb(0x45, 0x2E, 0x12)
                } else {
                    Rgba::rgb(0xFD, 0xE6, 0x8A)
                };
                let warn_border = if dark {
                    Rgba::rgb(0xF5, 0xB0, 0x41)
                } else {
                    Rgba::rgb(0xD9, 0x82, 0x18)
                };
                let text_col = if dark {
                    Rgba::rgb(0xF4, 0xF4, 0xF5)
                } else {
                    Rgba::rgb(0x18, 0x18, 0x1B)
                };
                let cancel_bg = if self.cancel_pressed {
                    if dark {
                        Rgba::rgb(0x32, 0x32, 0x38)
                    } else {
                        Rgba::rgb(0xE2, 0xE2, 0xE6)
                    }
                } else if self.cancel_hovered {
                    if dark {
                        Rgba::rgb(0x18, 0x18, 0x1B)
                    } else {
                        Rgba::rgb(0xFF, 0xFF, 0xFF)
                    }
                } else if dark {
                    Rgba::rgb(0x57, 0x3A, 0x17)
                } else {
                    Rgba::rgb(0xFC, 0xD3, 0x4D)
                };

                let pill_w = (cd.total_width * scale).min(w as f32);
                let pill_h = h as f32;
                let border_w = (1.0 * scale).max(1.0);
                draw_rounded_rect(
                    &mut buf,
                    w,
                    h,
                    0.0,
                    0.0,
                    pill_w,
                    pill_h,
                    pill_h * 0.5,
                    Some(warn_bg),
                    Some((warn_border, border_w)),
                    None,
                );

                let tx = (cd.text_x * scale).round() as i32;
                let tw = (cd.text_w * scale).ceil() as i32;
                draw_text_onto_premul(
                    &mut buf,
                    w,
                    h,
                    tx,
                    0,
                    tw.max(1),
                    anchor.height,
                    self.fonts.semibold,
                    &cd.text,
                    text_col,
                );

                let cx0 = cd.cancel_x * scale;
                let cy0 = cd.cancel_y * scale;
                let cx1 = (cd.cancel_x + cd.cancel_w) * scale;
                let cy1 = (cd.cancel_y + cd.cancel_h) * scale;
                draw_rounded_rect(
                    &mut buf,
                    w,
                    h,
                    cx0,
                    cy0,
                    cx1,
                    cy1,
                    (cy1 - cy0) * 0.5,
                    Some(cancel_bg),
                    None,
                    None,
                );
                draw_text_onto_premul(
                    &mut buf,
                    w,
                    h,
                    cx0.round() as i32,
                    cy0.round() as i32,
                    (cx1 - cx0).round().max(1.0) as i32,
                    (cy1 - cy0).round().max(1.0) as i32,
                    self.fonts.semibold,
                    "取消",
                    text_col,
                );
            } else {
                let hover_fill = if dark {
                    Rgba::new(0xFF, 0xFF, 0xFF, 24)
                } else {
                    Rgba::new(0x00, 0x00, 0x00, 16)
                };
                let warn_fill = if dark {
                    Rgba::rgb(0x45, 0x2E, 0x12)
                } else {
                    Rgba::rgb(0xFD, 0xE6, 0x8A)
                };
                let warn_hover_fill = if dark {
                    Rgba::rgb(0x57, 0x3A, 0x17)
                } else {
                    Rgba::rgb(0xFC, 0xD3, 0x4D)
                };
                let text_active = if dark {
                    Rgba::rgb(0xF4, 0xF4, 0xF5)
                } else {
                    Rgba::rgb(0x18, 0x18, 0x1B)
                };
                let text_sec = if dark {
                    Rgba::rgb(0xA1, 0xA1, 0xAA)
                } else {
                    Rgba::rgb(0x52, 0x52, 0x5B)
                };

                let pill_h = h as f32;
                let radius = CHIP_RADIUS_LOGICAL * scale;
                for (idx, chip) in self.chips.iter().enumerate() {
                    let hovered = self.hovered_chip == Some(idx);
                    let x0 = chip.x * scale;
                    let x1 = (chip.x + chip.width) * scale;
                    if chip.warn {
                        let fill = if hovered { warn_hover_fill } else { warn_fill };
                        draw_rounded_rect(
                            &mut buf,
                            w,
                            h,
                            x0,
                            0.0,
                            x1,
                            pill_h,
                            radius,
                            Some(fill),
                            None,
                            None,
                        );
                    } else if hovered {
                        draw_rounded_rect(
                            &mut buf,
                            w,
                            h,
                            x0,
                            0.0,
                            x1,
                            pill_h,
                            radius,
                            Some(hover_fill),
                            None,
                            None,
                        );
                    } else {
                        // 常态真透明热区：视觉零色差且接收鼠标 Hover / 双击事件
                        draw_rounded_rect(
                            &mut buf,
                            w,
                            h,
                            x0,
                            0.0,
                            x1,
                            pill_h,
                            radius,
                            None,
                            None,
                            Some(dark),
                        );
                    }

                    let fg = if chip.warn || hovered {
                        text_active
                    } else {
                        text_sec
                    };
                    draw_text_onto_premul(
                        &mut buf,
                        w,
                        h,
                        x0.round() as i32,
                        0,
                        (x1 - x0).round().max(1.0) as i32,
                        anchor.height,
                        self.fonts.regular,
                        &chip.text,
                        fg,
                    );
                }
            }

            if commit_layered_surface(self.bar_hwnd, anchor.x, anchor.y, anchor.width, anchor.height, &buf) {
                self.visible = true;
                self.last_render_key = Some(render_key);
            }
        }

        fn ensure_tip_hwnd(&mut self) -> HWND {
            if !self.tip_hwnd.is_null() {
                return self.tip_hwnd;
            }
            let hinst = unsafe { GetModuleHandleW(ptr::null()) } as HINSTANCE;
            let cls = to_wide_null(TIP_CLASS_NAME);
            let title = to_wide_null("");
            let hwnd = unsafe {
                CreateWindowExW(
                    WS_EX_LAYERED
                        | WS_EX_TOOLWINDOW
                        | WS_EX_NOACTIVATE
                        | WS_EX_TOPMOST
                        | WS_EX_TRANSPARENT,
                    cls.as_ptr(),
                    title.as_ptr(),
                    WS_POPUP,
                    0,
                    0,
                    1,
                    1,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    hinst,
                    ptr::null(),
                )
            };
            if !hwnd.is_null() {
                unsafe {
                    let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
                }
            }
            self.tip_hwnd = hwnd;
            hwnd
        }

        fn hide_tooltip_only(&mut self) {
            if self.tip_visible && !self.tip_hwnd.is_null() {
                unsafe {
                    ShowWindow(self.tip_hwnd, SW_HIDE);
                }
            }
            self.tip_visible = false;
            self.last_tip_key = None;
        }

        fn sync_tooltip_for_hover(&mut self) {
            if !self.visible || !self.state.countdown_text.is_empty() {
                self.hide_tooltip_only();
                return;
            }
            let (Some(anchor), Some(idx)) = (self.anchor, self.hovered_chip) else {
                self.hide_tooltip_only();
                return;
            };
            let Some(chip) = self.chips.get(idx).cloned() else {
                self.hide_tooltip_only();
                return;
            };
            let dpi = self.current_dpi();
            self.fonts.ensure_dpi(dpi);
            let text_w = measure_text_logical_px(self.fonts.regular, dpi, chip.tip);
            let tip_logical_w = (text_w + TOOLTIP_PAD_X_LOGICAL * 2.0).ceil().max(54.0);
            let center_logical_x = (chip.x + chip.width * 0.5) as f64;
            let (tx, ty, tw, th) = compute_tooltip_position(anchor, center_logical_x, tip_logical_w as f64);

            let tip_key = (chip.tip.to_string(), self.state.dark_mode, tx, ty, dpi);
            if self.tip_visible && self.last_tip_key.as_ref() == Some(&tip_key) {
                return;
            }

            let tip_hwnd = self.ensure_tip_hwnd();
            if tip_hwnd.is_null() {
                return;
            }

            let scale = (anchor.scale_milli.max(1000) as f32) / 1000.0;
            let pad_x = (TOOLTIP_SHADOW_PAD_X_LOGICAL * scale).round() as i32;
            let pad_top = (TOOLTIP_SHADOW_PAD_TOP_LOGICAL * scale).round() as i32;
            let pad_bot = (TOOLTIP_SHADOW_PAD_BOTTOM_LOGICAL * scale).round() as i32;
            let surf_w = tw + pad_x * 2;
            let surf_h = th + pad_top + pad_bot;
            if surf_w <= 0 || surf_h <= 0 {
                return;
            }

            let w = surf_w as usize;
            let h = surf_h as usize;
            let mut buf = vec![0u8; w * h * 4];
            let dark = self.state.dark_mode;

            let bx0 = pad_x as f32;
            let by0 = pad_top as f32;
            let bx1 = (pad_x + tw) as f32;
            let by1 = (pad_top + th) as f32;
            let radius = TOOLTIP_RADIUS_LOGICAL * scale;

            draw_soft_shadow(
                &mut buf,
                w,
                h,
                bx0,
                by0,
                bx1,
                by1,
                radius,
                (1.5 * scale).max(1.0),
                (3.5 * scale).max(2.0),
                if dark { 76 } else { 28 },
            );

            let bg = if dark {
                Rgba::rgb(0x27, 0x27, 0x2A)
            } else {
                Rgba::rgb(0xFF, 0xFF, 0xFF)
            };
            let border = if dark {
                Rgba::rgb(0x3F, 0x3F, 0x46)
            } else {
                Rgba::rgb(0xE4, 0xE4, 0xE7)
            };
            let fg = if dark {
                Rgba::rgb(0xF4, 0xF4, 0xF5)
            } else {
                Rgba::rgb(0x3F, 0x3F, 0x46)
            };

            let border_w = (1.0 * scale).max(1.0);
            draw_rounded_rect(
                &mut buf,
                w,
                h,
                bx0,
                by0,
                bx1,
                by1,
                radius,
                Some(bg),
                Some((border, border_w)),
                None,
            );

            draw_text_onto_premul(
                &mut buf,
                w,
                h,
                pad_x,
                pad_top,
                tw,
                th,
                self.fonts.regular,
                chip.tip,
                fg,
            );

            if commit_layered_surface(
                tip_hwnd,
                tx - pad_x,
                ty - pad_top,
                surf_w,
                surf_h,
                &buf,
            ) {
                self.tip_visible = true;
                self.last_tip_key = Some(tip_key);
            }
        }

        fn handle_mouse_move(&mut self, px: i32, py: i32) {
            if !self.tracking_leave && !self.bar_hwnd.is_null() {
                let mut tme = TRACKMOUSEEVENT {
                    cbSize: mem::size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: self.bar_hwnd,
                    dwHoverTime: 0,
                };
                unsafe {
                    if TrackMouseEvent(&mut tme) != 0 {
                        self.tracking_leave = true;
                    }
                }
            }
            let scale = self
                .anchor
                .map(|a| (a.scale_milli.max(1000) as f32) / 1000.0)
                .unwrap_or(1.0);
            let lx = (px as f32) / scale;
            let ly = (py as f32) / scale;

            if let Some(ref cd) = self.countdown {
                let hit = hit_test_cancel(cd, lx, ly);
                if hit != self.cancel_hovered {
                    self.cancel_hovered = hit;
                    self.render_bar(false, false);
                }
                self.hide_tooltip_only();
            } else {
                let next_hover = hit_test_chip(&self.chips, lx, ly);
                if next_hover != self.hovered_chip {
                    self.hovered_chip = next_hover;
                    self.render_bar(false, false);
                    self.sync_tooltip_for_hover();
                }
            }
        }

        fn handle_mouse_leave(&mut self) {
            self.tracking_leave = false;
            let changed = self.hovered_chip.is_some() || self.cancel_hovered;
            self.hovered_chip = None;
            self.cancel_hovered = false;
            if changed {
                self.render_bar(false, false);
            }
            self.hide_tooltip_only();
        }

        fn handle_lbutton_down(&mut self, px: i32, py: i32) {
            let Some(ref cd) = self.countdown else {
                return;
            };
            let scale = self
                .anchor
                .map(|a| (a.scale_milli.max(1000) as f32) / 1000.0)
                .unwrap_or(1.0);
            let lx = (px as f32) / scale;
            let ly = (py as f32) / scale;
            if hit_test_cancel(cd, lx, ly) {
                self.cancel_pressed = true;
                self.cancel_hovered = true;
                unsafe {
                    SetCapture(self.bar_hwnd);
                }
                self.render_bar(false, false);
            }
        }

        fn handle_lbutton_up(&mut self, px: i32, py: i32) -> bool {
            if !self.cancel_pressed {
                return false;
            }
            self.cancel_pressed = false;
            unsafe {
                ReleaseCapture();
            }
            let trigger = if let Some(ref cd) = self.countdown {
                let scale = self
                    .anchor
                    .map(|a| (a.scale_milli.max(1000) as f32) / 1000.0)
                    .unwrap_or(1.0);
                let lx = (px as f32) / scale;
                let ly = (py as f32) / scale;
                hit_test_cancel(cd, lx, ly)
            } else {
                false
            };
            self.render_bar(false, false);
            trigger
        }

        fn handle_lbutton_dblclk(&mut self, px: i32, py: i32) -> bool {
            if self.countdown.is_some() {
                return false;
            }
            let scale = self
                .anchor
                .map(|a| (a.scale_milli.max(1000) as f32) / 1000.0)
                .unwrap_or(1.0);
            let lx = (px as f32) / scale;
            let ly = (py as f32) / scale;
            if hit_test_chip(&self.chips, lx, ly).is_some() {
                self.hide_tooltip_only();
                true
            } else {
                false
            }
        }
    }

    unsafe extern "system" fn bar_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_MOUSEACTIVATE => return MA_NOACTIVATE as LRESULT,
            WM_ERASEBKGND => return 1,
            WM_NCDESTROY => {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                return DefWindowProcW(hwnd, msg, wparam, lparam);
            }
            _ => {}
        }

        let user_ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<OverlayInner>;
        if user_ptr.is_null() {
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        }
        let cell = &*user_ptr;

        match msg {
            WM_SETCURSOR => {
                let hit = (lparam & 0xFFFF) as u32;
                if hit == HTCLIENT {
                    let use_hand = cell
                        .try_borrow()
                        .map(|st| st.countdown.is_some() && (st.cancel_hovered || st.cancel_pressed))
                        .unwrap_or(false);
                    let cursor_id = if use_hand { IDC_HAND } else { IDC_ARROW };
                    let hcursor = LoadCursorW(ptr::null_mut(), cursor_id);
                    if !hcursor.is_null() {
                        SetCursor(hcursor);
                        return 1;
                    }
                }
            }
            WM_MOUSEMOVE => {
                let px = (lparam as i32 & 0xFFFF) as i16 as i32;
                let py = ((lparam as i32 >> 16) & 0xFFFF) as i16 as i32;
                if let Ok(mut st) = cell.try_borrow_mut() {
                    st.handle_mouse_move(px, py);
                }
                return 0;
            }
            WM_MOUSELEAVE => {
                if let Ok(mut st) = cell.try_borrow_mut() {
                    st.handle_mouse_leave();
                }
                return 0;
            }
            WM_LBUTTONDOWN => {
                let px = (lparam as i32 & 0xFFFF) as i16 as i32;
                let py = ((lparam as i32 >> 16) & 0xFFFF) as i16 as i32;
                if let Ok(mut st) = cell.try_borrow_mut() {
                    st.handle_lbutton_down(px, py);
                }
                return 0;
            }
            WM_LBUTTONUP => {
                let px = (lparam as i32 & 0xFFFF) as i16 as i32;
                let py = ((lparam as i32 >> 16) & 0xFFFF) as i16 as i32;
                let should_cancel = cell
                    .try_borrow_mut()
                    .map(|mut st| st.handle_lbutton_up(px, py))
                    .unwrap_or(false);
                if should_cancel {
                    if let Ok(st) = cell.try_borrow() {
                        (st.on_cancel_auto_switch)();
                    }
                }
                return 0;
            }
            WM_CAPTURECHANGED => {
                if let Ok(mut st) = cell.try_borrow_mut() {
                    if st.cancel_pressed {
                        st.cancel_pressed = false;
                        st.render_bar(false, false);
                    }
                }
                return 0;
            }
            WM_LBUTTONDBLCLK => {
                let px = (lparam as i32 & 0xFFFF) as i16 as i32;
                let py = ((lparam as i32 >> 16) & 0xFFFF) as i16 as i32;
                let should_open = cell
                    .try_borrow_mut()
                    .map(|mut st| st.handle_lbutton_dblclk(px, py))
                    .unwrap_or(false);
                if should_open {
                    if let Ok(st) = cell.try_borrow() {
                        (st.on_open_main)();
                    }
                }
                return 0;
            }
            _ => {}
        }
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }

    unsafe extern "system" fn tip_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_MOUSEACTIVATE => MA_NOACTIVATE as LRESULT,
            WM_ERASEBKGND => 1,
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }

    fn ensure_window_classes_registered() {
        REGISTER_CLASSES.call_once(|| unsafe {
            let hinst = GetModuleHandleW(ptr::null()) as HINSTANCE;
            let arrow = LoadCursorW(ptr::null_mut(), IDC_ARROW);

            let bar_cls_name = to_wide_null(BAR_CLASS_NAME);
            let bar_wc = WNDCLASSEXW {
                cbSize: mem::size_of::<WNDCLASSEXW>() as u32,
                style: CS_DBLCLKS,
                lpfnWndProc: Some(bar_wnd_proc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: hinst,
                hIcon: ptr::null_mut(),
                hCursor: arrow,
                hbrBackground: ptr::null_mut(),
                lpszMenuName: ptr::null(),
                lpszClassName: bar_cls_name.as_ptr(),
                hIconSm: ptr::null_mut(),
            };
            let _ = RegisterClassExW(&bar_wc);

            let tip_cls_name = to_wide_null(TIP_CLASS_NAME);
            let tip_wc = WNDCLASSEXW {
                cbSize: mem::size_of::<WNDCLASSEXW>() as u32,
                style: 0,
                lpfnWndProc: Some(tip_wnd_proc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: hinst,
                hIcon: ptr::null_mut(),
                hCursor: ptr::null_mut(),
                hbrBackground: ptr::null_mut(),
                lpszMenuName: ptr::null(),
                lpszClassName: tip_cls_name.as_ptr(),
                hIconSm: ptr::null_mut(),
            };
            let _ = RegisterClassExW(&tip_wc);

            let host_cls_name = to_wide_null(HOST_CLASS_NAME);
            let host_wc = WNDCLASSEXW {
                cbSize: mem::size_of::<WNDCLASSEXW>() as u32,
                style: 0,
                lpfnWndProc: Some(host_wnd_proc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: hinst,
                hIcon: ptr::null_mut(),
                hCursor: ptr::null_mut(),
                hbrBackground: ptr::null_mut(),
                lpszMenuName: ptr::null(),
                lpszClassName: host_cls_name.as_ptr(),
                hIconSm: ptr::null_mut(),
            };
            let _ = RegisterClassExW(&host_wc);

            let tb_msg_name = to_wide_null("TaskbarCreated");
            let tb_msg = RegisterWindowMessageW(tb_msg_name.as_ptr());
            WM_TASKBAR_CREATED.store(tb_msg, Ordering::Relaxed);
        });
    }

    struct HostCallbacks {
        on_timer: Box<dyn Fn()>,
        on_taskbar_created: Box<dyn Fn()>,
    }

    unsafe extern "system" fn host_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if msg == WM_NCDESTROY {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        }
        let user_ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const HostCallbacks;
        if !user_ptr.is_null() {
            let cbs = &*user_ptr;
            if msg == WM_TIMER && wparam == HOST_TIMER_ID {
                (cbs.on_timer)();
                return 0;
            }
            let tb_msg = WM_TASKBAR_CREATED.load(Ordering::Relaxed);
            if tb_msg != 0 && msg == tb_msg {
                (cbs.on_taskbar_created)();
                return 0;
            }
        }
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }

    /// 常驻隐形顶层消息宿主：
    /// 1. 接收 Windows 资源管理器重启后的 `TaskbarCreated` 广播以自动重建托盘图标；
    /// 2. 提供原生 `SetTimer` / `KillTimer`（`WM_TIMER`），在主窗口进入系统模态拖动循环期间仍持续驱动顶栏浮窗不冻结。
    pub struct NativeMessageHost {
        hwnd: HWND,
        timer_active: bool,
        _callbacks: Rc<HostCallbacks>,
    }

    impl NativeMessageHost {
        pub fn new(
            on_timer: impl Fn() + 'static,
            on_taskbar_created: impl Fn() + 'static,
        ) -> Option<Self> {
            ensure_window_classes_registered();
            let hinst = unsafe { GetModuleHandleW(ptr::null()) } as HINSTANCE;
            let cls = to_wide_null(HOST_CLASS_NAME);
            let title = to_wide_null("");
            let hwnd = unsafe {
                CreateWindowExW(
                    WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                    cls.as_ptr(),
                    title.as_ptr(),
                    WS_POPUP,
                    0,
                    0,
                    0,
                    0,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    hinst,
                    ptr::null(),
                )
            };
            if hwnd.is_null() {
                return None;
            }
            let callbacks = Rc::new(HostCallbacks {
                on_timer: Box::new(on_timer),
                on_taskbar_created: Box::new(on_taskbar_created),
            });
            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, Rc::as_ptr(&callbacks) as isize);
            }
            Some(Self {
                hwnd,
                timer_active: false,
                _callbacks: callbacks,
            })
        }

        pub fn start_timer(&mut self, interval_ms: u32) {
            if self.timer_active || self.hwnd.is_null() {
                return;
            }
            let ok = unsafe { SetTimer(self.hwnd, HOST_TIMER_ID, interval_ms.max(16), None) != 0 };
            if ok {
                self.timer_active = true;
            }
        }

        pub fn stop_timer(&mut self) {
            if !self.timer_active || self.hwnd.is_null() {
                return;
            }
            unsafe {
                let _ = KillTimer(self.hwnd, HOST_TIMER_ID);
            }
            self.timer_active = false;
        }
    }

    impl Drop for NativeMessageHost {
        fn drop(&mut self) {
            self.stop_timer();
            if !self.hwnd.is_null() {
                unsafe {
                    SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0);
                    DestroyWindow(self.hwnd);
                }
                self.hwnd = ptr::null_mut();
            }
        }
    }

    pub struct NativeFloatingOverlay {
        inner: Rc<RefCell<OverlayInner>>,
    }

    impl NativeFloatingOverlay {
        pub fn new(
            on_open_main: impl Fn() + 'static,
            on_cancel_auto_switch: impl Fn() + 'static,
        ) -> Result<Self, String> {
            ensure_window_classes_registered();
            let hinst = unsafe { GetModuleHandleW(ptr::null()) } as HINSTANCE;
            let cls = to_wide_null(BAR_CLASS_NAME);
            let title = to_wide_null("");
            let bar_hwnd = unsafe {
                CreateWindowExW(
                    WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST,
                    cls.as_ptr(),
                    title.as_ptr(),
                    WS_POPUP,
                    0,
                    0,
                    1,
                    1,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    hinst,
                    ptr::null(),
                )
            };
            if bar_hwnd.is_null() {
                return Err("CreateWindowExW 创建原生顶栏悬浮窗失败".to_string());
            }
            let excluded_from_capture =
                unsafe { SetWindowDisplayAffinity(bar_hwnd, WDA_EXCLUDEFROMCAPTURE) != 0 };

            let inner = Rc::new(RefCell::new(OverlayInner {
                bar_hwnd,
                tip_hwnd: ptr::null_mut(),
                excluded_from_capture,
                fonts: FontPair::new(96),
                state: FloatingBarViewState::default(),
                anchor: None,
                visible: false,
                chips: Vec::new(),
                countdown: None,
                hovered_chip: None,
                cancel_hovered: false,
                cancel_pressed: false,
                tracking_leave: false,
                tip_visible: false,
                last_tip_key: None,
                last_render_key: None,
                on_open_main: Box::new(on_open_main),
                on_cancel_auto_switch: Box::new(on_cancel_auto_switch),
            }));

            let raw_ptr = Rc::as_ptr(&inner) as isize;
            unsafe {
                SetWindowLongPtrW(bar_hwnd, GWLP_USERDATA, raw_ptr);
            }

            Ok(Self { inner })
        }

        pub fn bar_hwnd(&self) -> Option<isize> {
            let h = self.inner.borrow().bar_hwnd;
            (!h.is_null()).then_some(h as isize)
        }

        pub fn tooltip_hwnd(&self) -> Option<isize> {
            let h = self.inner.borrow().tip_hwnd;
            (!h.is_null()).then_some(h as isize)
        }

        pub fn is_excluded_from_capture(&self) -> bool {
            self.inner.borrow().excluded_from_capture
        }

        /// 按目标 DPI 测算紧凑等级 `0..=3` 对应的逻辑宽度（单次获取 DC 批量测量后即刻释放）
        pub fn measure_tier_widths(&self, state: &FloatingBarViewState, dpi: u32) -> [f64; 4] {
            let mut inner = self.inner.borrow_mut();
            let norm_dpi = dpi.max(96);
            inner.fonts.ensure_dpi(norm_dpi);
            let hfont = inner.fonts.regular;
            with_text_measurer(hfont, norm_dpi, |measure| {
                let w_compact = measure(&state.compact_count_text);
                let w_ctx = measure(&state.context_pct_text);
                let w_cache = measure(&state.cache_countdown_text);
                let w_tps = measure(&state.tps_text);
                let mut widths = [0.0f64; 4];
                for (lvl, slot) in widths.iter_mut().enumerate() {
                    let (_, total_w) = layout_metric_chips(state, lvl as u8, |s| {
                        if ptr::eq(s, state.compact_count_text.as_str()) {
                            w_compact
                        } else if ptr::eq(s, state.context_pct_text.as_str()) {
                            w_ctx
                        } else if ptr::eq(s, state.cache_countdown_text.as_str()) {
                            w_cache
                        } else if ptr::eq(s, state.tps_text.as_str()) {
                            w_tps
                        } else {
                            measure(s)
                        }
                    });
                    *slot = total_w.ceil() as f64;
                }
                widths
            })
        }

        /// 按目标 DPI 测算倒计时胶囊总逻辑宽度
        pub fn measure_countdown_width(&self, countdown_text: &str, dpi: u32) -> f64 {
            let mut inner = self.inner.borrow_mut();
            let norm_dpi = dpi.max(96);
            inner.fonts.ensure_dpi(norm_dpi);
            let hfont = inner.fonts.semibold;
            let layout = with_text_measurer(hfont, norm_dpi, |m| {
                layout_countdown_bar(countdown_text, |s| m(s))
            });
            layout.total_width.ceil() as f64
        }

        /// 同步状态并贴靠显示；仅在内容、尺寸、DPI 或悬停态变化时重绘，纯位置跟随仅移动窗口
        pub fn sync_and_place(&mut self, state: &FloatingBarViewState, anchor: AnchorPlacement) {
            let mut inner = self.inner.borrow_mut();
            let anchor_moved = inner.anchor != Some(anchor);
            let need_force = !inner.visible;
            let compact_changed = inner.state.compact_level != state.compact_level
                || inner.state.countdown_text.is_empty() != state.countdown_text.is_empty();
            inner.state = state.clone();
            inner.anchor = Some(anchor);
            if compact_changed {
                inner.hovered_chip = None;
                inner.hide_tooltip_only();
            }
            inner.render_bar(need_force, anchor_moved);
            if anchor_moved && inner.tip_visible {
                inner.sync_tooltip_for_hover();
            }
        }

        /// 更新视图状态；仅在当前可见时立即重绘
        pub fn update_state_if_visible(&mut self, state: &FloatingBarViewState) {
            let mut inner = self.inner.borrow_mut();
            if !inner.visible || inner.anchor.is_none() {
                inner.state = state.clone();
                return;
            }
            let compact_changed = inner.state.compact_level != state.compact_level
                || inner.state.countdown_text.is_empty() != state.countdown_text.is_empty();
            inner.state = state.clone();
            if compact_changed {
                inner.hovered_chip = None;
                inner.hide_tooltip_only();
            }
            inner.render_bar(false, false);
            if inner.tip_visible {
                inner.sync_tooltip_for_hover();
            }
        }

        pub fn hide_tooltip(&mut self) {
            self.inner.borrow_mut().hide_tooltip_only();
        }

        pub fn hide_bar_and_tooltip(&mut self) {
            let mut inner = self.inner.borrow_mut();
            inner.hide_tooltip_only();
            if inner.visible && !inner.bar_hwnd.is_null() {
                unsafe {
                    ShowWindow(inner.bar_hwnd, SW_HIDE);
                }
            }
            inner.visible = false;
            inner.hovered_chip = None;
            inner.cancel_hovered = false;
            inner.cancel_pressed = false;
            inner.tracking_leave = false;
            inner.last_render_key = None;
        }
    }

    impl Drop for NativeFloatingOverlay {
        fn drop(&mut self) {
            let (bar_hwnd, tip_hwnd) = {
                let mut inner = self.inner.borrow_mut();
                inner.visible = false;
                inner.tip_visible = false;
                let bh = inner.bar_hwnd;
                let th = inner.tip_hwnd;
                inner.bar_hwnd = ptr::null_mut();
                inner.tip_hwnd = ptr::null_mut();
                (bh, th)
            };
            unsafe {
                if !tip_hwnd.is_null() {
                    DestroyWindow(tip_hwnd);
                }
                if !bar_hwnd.is_null() {
                    SetWindowLongPtrW(bar_hwnd, GWLP_USERDATA, 0);
                    DestroyWindow(bar_hwnd);
                }
            }
        }
    }
}

#[cfg(not(target_os = "windows"))]
mod win {
    use super::*;

    pub struct NativeFloatingOverlay;

    impl NativeFloatingOverlay {
        pub fn new(
            _on_open_main: impl Fn() + 'static,
            _on_cancel_auto_switch: impl Fn() + 'static,
        ) -> Result<Self, String> {
            Ok(Self)
        }

        pub fn bar_hwnd(&self) -> Option<isize> {
            None
        }

        pub fn tooltip_hwnd(&self) -> Option<isize> {
            None
        }

        pub fn is_excluded_from_capture(&self) -> bool {
            false
        }

        pub fn measure_tier_widths(&self, state: &FloatingBarViewState, _dpi: u32) -> [f64; 4] {
            let mut widths = [0.0f64; 4];
            for (lvl, slot) in widths.iter_mut().enumerate() {
                let (_, total_w) = layout_metric_chips(state, lvl as u8, |s| {
                    (s.chars().count() as f32) * 7.5
                });
                *slot = total_w.ceil() as f64;
            }
            widths
        }

        pub fn measure_countdown_width(&self, countdown_text: &str, _dpi: u32) -> f64 {
            let layout = layout_countdown_bar(countdown_text, |s| {
                (s.chars().count() as f32) * 7.5
            });
            layout.total_width.ceil() as f64
        }

        pub fn sync_and_place(&mut self, _state: &FloatingBarViewState, _anchor: AnchorPlacement) {}
        pub fn update_state_if_visible(&mut self, _state: &FloatingBarViewState) {}
        pub fn hide_tooltip(&mut self) {}
        pub fn hide_bar_and_tooltip(&mut self) {}
    }

    pub struct NativeMessageHost;

    impl NativeMessageHost {
        pub fn new(
            _on_timer: impl Fn() + 'static,
            _on_taskbar_created: impl Fn() + 'static,
        ) -> Option<Self> {
            None
        }
        pub fn start_timer(&mut self, _interval_ms: u32) {}
        pub fn stop_timer(&mut self) {}
    }
}

pub use win::{NativeFloatingOverlay, NativeMessageHost};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn premul_blend_preserves_channel_le_alpha_invariant() {
        let mut px = [0u8; 4];
        blend_over_premul(&mut px, Rgba::new(250, 180, 90, 128), 200);
        assert!(px[0] <= px[3] && px[1] <= px[3] && px[2] <= px[3]);
        assert!(px[3] > 0);

        // 叠加上层半透明白色后依然严格满足 C <= A
        blend_over_premul(&mut px, Rgba::new(255, 255, 255, 180), 255);
        assert!(px[0] <= px[3] && px[1] <= px[3] && px[2] <= px[3]);
    }

    #[test]
    fn normal_transparent_chip_sets_alpha_one_inside_and_zero_outside() {
        let w = 60usize;
        let h = 26usize;
        let mut buf = vec![0u8; w * h * 4];
        draw_rounded_rect(
            &mut buf,
            w,
            h,
            4.0,
            0.0,
            56.0,
            26.0,
            13.0,
            None,
            None,
            Some(false),
        );

        // 胶囊中心为 alpha=1 且浅色 pRGB=(1,1,1)
        let center_idx = (13 * w + 30) * 4;
        assert_eq!(&buf[center_idx..center_idx + 4], &[1, 1, 1, 1]);

        // 左上角圆角外区域严格保持 alpha=0（真透明且鼠标穿透）
        assert_eq!(&buf[0..4], &[0, 0, 0, 0]);
    }

    #[test]
    fn rounded_rect_with_border_has_smooth_corner_and_valid_premul() {
        let w = 80usize;
        let h = 26usize;
        let mut buf = vec![0u8; w * h * 4];
        draw_rounded_rect(
            &mut buf,
            w,
            h,
            0.0,
            0.0,
            80.0,
            26.0,
            13.0,
            Some(Rgba::rgb(0xFD, 0xE6, 0x8A)),
            Some((Rgba::rgb(0xD9, 0x82, 0x18), 1.0)),
            None,
        );
        for chunk in buf.as_chunks::<4>().0 {
            assert!(chunk[0] <= chunk[3] && chunk[1] <= chunk[3] && chunk[2] <= chunk[3]);
        }
        // 内部中心像素应为填充色 #FDE68A (BGRA: 0x8A, 0xE6, 0xFD, 0xFF)
        let center_idx = (13 * w + 40) * 4;
        assert_eq!(&buf[center_idx..center_idx + 4], &[0x8A, 0xE6, 0xFD, 0xFF]);
    }

    #[test]
    fn metric_chip_layout_scales_down_monotonically_across_compact_levels() {
        let state = FloatingBarViewState {
            compact_count_text: "2".to_string(),
            context_pct_text: "48%".to_string(),
            cache_countdown_text: "4:12".to_string(),
            tps_text: "64 tok/s".to_string(),
            ..FloatingBarViewState::default()
        };
        let measure = |s: &str| (s.chars().count() as f32) * 7.0;
        let (c0, w0) = layout_metric_chips(&state, 0, measure);
        let (c1, w1) = layout_metric_chips(&state, 1, measure);
        let (c2, w2) = layout_metric_chips(&state, 2, measure);
        let (c3, w3) = layout_metric_chips(&state, 3, measure);

        assert_eq!(c0.len(), 4);
        assert_eq!(c1.len(), 3);
        assert_eq!(c2.len(), 2);
        assert_eq!(c3.len(), 1);
        assert!(w0 > w1 && w1 > w2 && w2 > w3);

        assert_eq!(hit_test_chip(&c0, c0[0].x + 5.0, 13.0), Some(0));
        assert_eq!(hit_test_chip(&c0, c0[2].x + 5.0, 13.0), Some(2));
        let gap_x = c0[0].x + c0[0].width + 2.0;
        assert_eq!(hit_test_chip(&c0, gap_x, 13.0), None);
    }

    #[test]
    fn countdown_layout_hit_tests_cancel_button_precisely() {
        let layout = layout_countdown_bar("Claude 耗尽 · 8s 后切至 work", |s| {
            (s.chars().count() as f32) * 8.0
        });
        assert!(!hit_test_cancel(&layout, layout.text_x + 4.0, 13.0));
        assert!(hit_test_cancel(&layout, layout.cancel_x + 5.0, 13.0));
        assert!(!hit_test_cancel(&layout, layout.cancel_x + 5.0, 1.0));
    }

    #[test]
    fn gdi_text_mask_composites_cleanly_over_transparent_hit_pixel() {
        let mut dst = vec![1, 1, 1, 1]; // 浅色隐形热区像素
        let mask = vec![200, 200, 200, 0]; // GDI 白字黑底像素 (A=0 无影响)
        composite_gdi_text_mask(
            &mut dst,
            (1, 1),
            &mask,
            (1, 1),
            (0, 0),
            Rgba::rgb(0x52, 0x52, 0x5B),
        );
        assert!(dst[3] >= 200);
        assert!(dst[0] <= dst[3] && dst[1] <= dst[3] && dst[2] <= dst[3]);
    }
}
