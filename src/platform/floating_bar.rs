//! Win32 顶栏悬浮窗原生跟随定位、右侧动态避让与底色实时采样模块
//!
//! 职责：
//! 1. 将悬浮窗配置为无任务栏图标、不抢焦点的置顶工具窗（`WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST`）；
//! 2. 实时追踪前台可见的官方 Antigravity 主窗口客户区坐标与 DPI；
//! 3. 基于 Win32 GDI 顶栏小条带像素扫描动态识别右侧官方按钮集群（含蓝色 `Update →` 更新按钮）的左边界，精准贴靠其左侧空白区；
//! 4. 实时采样紧邻顶栏空位的真实背景色 RGB，消除不同主题或浅灰顶栏（`#FAFAFA`）下的外框色差。

/// Antigravity 顶栏第 2 行垂直偏移（逻辑像素）：与官方 28px 右侧图标按钮圆心严格同线对齐
pub const TOP_BAR_OFFSET_Y_LOGICAL: f64 = 33.6;
/// 单栏模式下顶栏右侧常规图标按钮（⋮ / 文档 / 右侧栏）最小预留宽度（逻辑像素，含约 8px 自然分组间距）
pub const TOP_BAR_RIGHT_MARGIN_LOGICAL: f64 = 106.0;
/// 顶栏左侧 Logo + 导航按钮最小避让宽度（逻辑像素）
pub const TOP_BAR_LEFT_SAFE_LOGICAL: f64 = 120.0;
/// 悬浮窗固定逻辑高度（逻辑像素，与官方 28×28 顶栏按钮等高）
pub const FLOATING_BAR_HEIGHT_LOGICAL: f64 = 28.0;
/// 可见状态下判定右侧空间可向右回收的最小变化阈值（逻辑像素）
pub const SHRINK_HYSTERESIS_LOGICAL: f64 = 6.0;

/// 悬浮窗右缘与右侧官方按钮（`⋮` 或更新胶囊）之间的目标自然间距（逻辑像素）
const RIGHT_OBSTACLE_GAP_LOGICAL: f64 = 10.0;
/// 悬浮窗左缘与左侧对话标题右缘之间的最小呼吸间距（逻辑像素）
const LEFT_TITLE_GAP_LOGICAL: f64 = 12.0;
/// 顶栏相邻集群间的最小空白分隔阈值（逻辑像素）：连续空白达到该宽度即视为不同区域
const CLUSTER_BREAK_GAP_LOGICAL: f64 = 36.0;
/// 悬浮窗边缘与按钮/标题直接紧贴碰撞时的单次退让步长（逻辑像素）
const COLLISION_STEP_LEFT_LOGICAL: f64 = 48.0;
/// 紧凑等级向更全形态升级所需的额外宽裕滞回（逻辑像素），防止临界闪烁
const COMPACT_UPGRADE_HYSTERESIS_LOGICAL: f64 = 12.0;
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

/// 顶栏探测得到的主对话栏目标空白槽位度量（单栏与分栏统一）
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TopBarSlotMetrics {
    /// 悬浮窗右缘距窗口客户区右缘的逻辑距离（单栏约 >=106px，分栏常为 400~1200px）
    pub right_margin_logical: f64,
    /// 主对话栏标题右缘到 `⋮`/按钮左缘之间可供悬浮窗放置的净可用逻辑宽度（已扣除左右安全间距）
    pub available_width_logical: f64,
    /// 是否处于分栏模式（锚定在窗口中部主对话栏 `⋮` 左侧，而非窗口最右侧）
    pub split_anchored: bool,
}

/// 顶栏条带单次探测结果
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TopBarProbeOutcome {
    /// 成功探测到主对话栏目标槽位、顶栏主背景 RGB 及是否发生紧贴碰撞
    Slot {
        metrics: TopBarSlotMetrics,
        bg_rgb: (u8, u8, u8),
        collided: bool,
    },
    /// 原处于分栏锚定态，但掩码扫描下未再发现中部 `⋮`（可能关闭分栏或分栏线快速左拖进入遮挡区），需隐藏 1 拍做无遮挡重扫
    NeedsUnobstructedReprobe,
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

/// 纯函数：按可用逻辑宽度与 12px 升级滞回选择最优紧凑等级 `0..=3`；若极窄连最简形态也放不下则返回 `None`
pub fn select_compact_level(
    avail_width_logical: f64,
    prev_level: u8,
    tier_widths: [f64; 4],
) -> Option<(u8, f64)> {
    if !avail_width_logical.is_finite() || avail_width_logical <= 0.0 {
        return None;
    }
    for (lvl, &w) in tier_widths.iter().enumerate() {
        let lvl_u8 = lvl as u8;
        let required = if lvl_u8 < prev_level {
            w + COMPACT_UPGRADE_HYSTERESIS_LOGICAL
        } else {
            w
        };
        if required <= avail_width_logical {
            return Some((lvl_u8, w));
        }
    }
    None
}

/// 纯函数：使用自定义右侧预留宽度，根据 Antigravity 客户区物理屏幕矩形与 DPI 计算顶栏贴靠坐标。
/// 支持分栏模式下较大的 `right_margin_logical`（如 500~1200px）；当窗口或主栏过窄放不下时返回 `None`。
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
    let clamped_margin = right_margin_logical.max(40.0);
    let bar_w = (bar_logical_width.max(72.0) * scale).round() as i32;
    let bar_h = (bar_logical_height.max(24.0) * scale).round() as i32;
    let right_margin = (clamped_margin * scale).round() as i32;
    let offset_y = (TOP_BAR_OFFSET_Y_LOGICAL * scale).round() as i32;

    if client_width < bar_w + right_margin + 16 || client_height < offset_y + bar_h + 16 {
        return None;
    }

    let x = client_left + client_width - right_margin - bar_w;
    if x < client_left + 8 {
        return None;
    }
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

/// 纯函数：从顶栏条带的首尾采样行中提取占比最高的主背景 RGB，可排除已显示悬浮窗所在水平区间以防琥珀预警态污染。
pub fn detect_dominant_bg_rgb_excluding(
    bgra: &[u8],
    strip_x: i32,
    strip_w: usize,
    strip_h: usize,
    excluded_x: Option<(i32, i32)>,
) -> Option<(u8, u8, u8)> {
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
            let x = strip_x + col as i32;
            if excluded_x.is_some_and(|(ex_l, ex_r)| x >= ex_l && x <= ex_r) {
                continue;
            }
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

#[cfg(test)]
pub fn detect_dominant_bg_rgb(bgra: &[u8], strip_w: usize, strip_h: usize) -> Option<(u8, u8, u8)> {
    detect_dominant_bg_rgb_excluding(bgra, 0, strip_w, strip_h, None)
}

#[derive(Debug, Clone, Copy)]
struct TopBarSubSpan {
    left: i32,
    right: i32,
    is_three_dots: bool,
}

#[derive(Debug, Clone)]
struct TopBarCluster {
    left: i32,
    right: i32,
    spans: Vec<TopBarSubSpan>,
}

fn check_three_dots_glyph(
    bgra: &[u8],
    strip_x: i32,
    strip_size: (usize, usize),
    span_x: (i32, i32),
    scale: f64,
    bg_rgb: (u8, u8, u8),
) -> bool {
    let (strip_w, strip_h) = strip_size;
    let (span_left, span_right) = span_x;
    let width_logical = ((span_right - span_left + 1) as f64) / scale;
    if !(1.0..=7.5).contains(&width_logical) || strip_h < 5 {
        return false;
    }
    let col_start = (span_left - strip_x).max(0) as usize;
    let col_end = (span_right - strip_x).min(strip_w as i32 - 1) as usize;
    if col_start > col_end {
        return false;
    }

    let mut peak_diff: u8 = 0;
    let mut row_diffs = Vec::with_capacity(strip_h);
    for row in 0..strip_h {
        let mut row_max: u8 = 0;
        let row_off = row * strip_w * 4;
        for col in col_start..=col_end {
            let idx = row_off + col * 4;
            let b = bgra[idx];
            let g = bgra[idx + 1];
            let r = bgra[idx + 2];
            let d = r
                .abs_diff(bg_rgb.0)
                .max(g.abs_diff(bg_rgb.1))
                .max(b.abs_diff(bg_rgb.2));
            if d > row_max {
                row_max = d;
            }
        }
        if row_max > peak_diff {
            peak_diff = row_max;
        }
        row_diffs.push(row_max);
    }

    if peak_diff < 36 {
        return false;
    }
    let half_thresh = (peak_diff / 2).max(BG_COLOR_DIFF_THRESHOLD);
    let mut vertical_runs: usize = 0;
    let mut in_run = false;
    for d in row_diffs {
        if d >= half_thresh {
            if !in_run {
                vertical_runs += 1;
                in_run = true;
            }
        } else {
            in_run = false;
        }
    }
    (2..=4).contains(&vertical_runs)
}

fn cluster_has_three_dots_toolbar(cluster: &TopBarCluster, scale: f64) -> bool {
    if cluster.spans.len() < 2 {
        return false;
    }
    for j in 0..(cluster.spans.len() - 1) {
        let cur = cluster.spans[j];
        if !cur.is_three_dots {
            continue;
        }
        if j > 0 {
            let prev = cluster.spans[j - 1];
            let gap_before = ((cur.left - prev.right - 1) as f64) / scale;
            if gap_before < 8.0 {
                continue;
            }
        }
        let next = cluster.spans[j + 1];
        let gap_after = ((next.left - cur.right - 1) as f64) / scale;
        let next_w = ((next.right - next.left + 1) as f64) / scale;
        if (8.0..=35.0).contains(&gap_after) && next_w >= 6.0 {
            return true;
        }
    }
    false
}

/// 纯函数：基于全宽顶栏第 2 行 BGRA 像素条带聚类，统一识别单栏与分栏下主对话栏的 `⋮` 锚点及可用空白宽度。
#[allow(clippy::too_many_arguments)]
pub fn resolve_top_bar_slot_from_strip(
    bgra: &[u8],
    strip_x: i32,
    strip_w: usize,
    strip_h: usize,
    client_left: i32,
    client_width: i32,
    dpi: u32,
    bg_rgb: (u8, u8, u8),
    visible_bar_span: Option<(i32, i32)>,
    prev_slot: Option<TopBarSlotMetrics>,
) -> TopBarProbeOutcome {
    let scale = (dpi.max(96) as f64) / 96.0;
    let client_right = client_left + client_width;
    let fallback_metrics = TopBarSlotMetrics {
        right_margin_logical: TOP_BAR_RIGHT_MARGIN_LOGICAL,
        available_width_logical: ((client_width as f64) / scale
            - TOP_BAR_RIGHT_MARGIN_LOGICAL
            - TOP_BAR_LEFT_SAFE_LOGICAL
            - LEFT_TITLE_GAP_LOGICAL)
            .max(0.0),
        split_anchored: false,
    };
    if strip_w == 0 || strip_h == 0 || bgra.len() < strip_w * strip_h * 4 {
        return TopBarProbeOutcome::Slot {
            metrics: fallback_metrics,
            bg_rgb,
            collided: false,
        };
    }

    let min_col_hits = if strip_h <= 2 { 1 } else { 2 };
    let merge_aa_gap_px = (2.0 * scale).round().max(1.0) as i32;
    let cluster_break_px = (CLUSTER_BREAK_GAP_LOGICAL * scale).round() as i32;
    let mask_pad_px = (2.0 * scale).round() as i32;
    let mask = visible_bar_span.map(|(bl, br)| (bl - mask_pad_px, br + mask_pad_px));

    // 1. 提取非掩码区内的所有占用子区间（合并 <=2px 抗锯齿缝隙）
    let mut raw_spans: Vec<(i32, i32)> = Vec::new();
    for col in 0..strip_w {
        let x = strip_x + col as i32;
        if mask.is_some_and(|(ml, mr)| x >= ml && x <= mr) {
            continue;
        }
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
        if hits >= min_col_hits {
            if let Some(last) = raw_spans.last_mut() {
                if x - last.1 - 1 <= merge_aa_gap_px {
                    last.1 = x;
                    continue;
                }
            }
            raw_spans.push((x, x));
        }
    }

    // 2. 按 36px 逻辑空白聚合为顶栏区域集群，并标注 `⋮` 候选子区间
    let mut clusters: Vec<TopBarCluster> = Vec::new();
    for (left, right) in raw_spans {
        let sub = TopBarSubSpan {
            left,
            right,
            is_three_dots: check_three_dots_glyph(
                bgra,
                strip_x,
                (strip_w, strip_h),
                (left, right),
                scale,
                bg_rgb,
            ),
        };
        if let Some(last_cluster) = clusters.last_mut() {
            if left - last_cluster.right - 1 < cluster_break_px {
                last_cluster.right = right;
                last_cluster.spans.push(sub);
                continue;
            }
        }
        clusters.push(TopBarCluster {
            left,
            right,
            spans: vec![sub],
        });
    }

    // 3. 选择主对话栏左右边界（分栏时锁定中部 `⋮` 集群，单栏时锁定右端图标/更新按钮集群）
    let min_left_safe_x = client_left + (TOP_BAR_LEFT_SAFE_LOGICAL * scale).round() as i32;
    let right_gap_px = (RIGHT_OBSTACLE_GAP_LOGICAL * scale).round() as i32;
    let left_gap_px = (LEFT_TITLE_GAP_LOGICAL * scale).round() as i32;
    let default_single_right_obs =
        client_right - (TOP_BAR_RIGHT_MARGIN_LOGICAL * scale).round() as i32 + right_gap_px;
    let min_toolbar_x = client_left + (240.0 * scale).round() as i32;
    let split_right_tail_px = (160.0 * scale).round() as i32;

    let (left_obs, right_obs, split_anchored) = if clusters.is_empty() {
        (min_left_safe_x, default_single_right_obs, false)
    } else if clusters.len() == 1 {
        let c = &clusters[0];
        if c.left >= min_toolbar_x
            && (client_right - c.right) > split_right_tail_px
            && cluster_has_three_dots_toolbar(c, scale)
        {
            (min_left_safe_x, c.left, true)
        } else if c.left > client_left + client_width / 2 {
            (min_left_safe_x, c.left.min(default_single_right_obs), false)
        } else {
            (c.right.max(min_left_safe_x), default_single_right_obs, false)
        }
    } else {
        let found_idx = clusters
            .iter()
            .position(|c| c.left >= min_toolbar_x && cluster_has_three_dots_toolbar(c, scale));
        let target_idx = found_idx.unwrap_or(clusters.len() - 1);
        let target = &clusters[target_idx];
        let is_split = target_idx + 1 < clusters.len()
            || (client_right - target.right) > split_right_tail_px;
        let r_obs = if is_split {
            target.left
        } else {
            target.left.min(default_single_right_obs)
        };
        let l_obs = if target_idx > 0 {
            clusters[target_idx - 1].right.max(min_left_safe_x)
        } else {
            min_left_safe_x
        };
        (l_obs, r_obs, is_split)
    };

    // 4. 分栏锚定态下若掩码扫描未再见中部 `⋮`，先隐藏 1 拍做无遮挡重扫（防关闭分栏或快拖分栏线误跳）
    if visible_bar_span.is_some()
        && prev_slot.is_some_and(|p| p.split_anchored)
        && !split_anchored
    {
        return TopBarProbeOutcome::NeedsUnobstructedReprobe;
    }

    // 5. 检查左右边缘是否紧贴当前悬浮窗（说明按钮或长标题已侵入遮挡区，需要退让并加速下拍复扫）
    let mut target_bar_right = right_obs - right_gap_px;
    let mut min_bar_left = left_obs + left_gap_px;
    let mut collided = false;
    if let (Some((bl, br)), Some((ml, mr))) = (visible_bar_span, mask) {
        let touch_px = (4.0 * scale).round() as i32;
        let step_px = (COLLISION_STEP_LEFT_LOGICAL * scale).round() as i32;
        if right_obs > mr && right_obs <= mr + touch_px {
            target_bar_right = br - step_px;
            collided = true;
        }
        if left_obs < ml && left_obs >= ml - touch_px {
            min_bar_left = bl + step_px;
            collided = true;
        }
    }

    let min_rm = if split_anchored {
        40.0
    } else {
        TOP_BAR_RIGHT_MARGIN_LOGICAL
    };
    let right_margin_logical = (((client_right - target_bar_right) as f64) / scale)
        .ceil()
        .max(min_rm);
    let effective_bar_right = client_right - (right_margin_logical * scale).round() as i32;
    let available_width_logical = (((effective_bar_right - min_bar_left) as f64) / scale)
        .floor()
        .max(0.0);

    TopBarProbeOutcome::Slot {
        metrics: TopBarSlotMetrics {
            right_margin_logical,
            available_width_logical,
            split_anchored,
        },
        bg_rgb,
        collided,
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
        GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindowVisible, SetWindowLongPtrW,
        SetWindowPos, ShowWindow, GWL_EXSTYLE, GW_OWNER, HWND_TOPMOST, SWP_FRAMECHANGED,
        SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW, SW_HIDE, WS_EX_APPWINDOW,
        WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT,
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

    /// 通过单次 Win32 GDI `BitBlt` 扫描全宽顶栏第 2 行，统一识别单栏/分栏下的主对话栏 `⋮` 锚点与可用空白宽度
    pub fn probe_top_bar_slot(
        geom: TargetClientGeometry,
        known_bg_rgb: Option<(u8, u8, u8)>,
        visible_bar_span: Option<(i32, i32)>,
        prev_slot: Option<TopBarSlotMetrics>,
    ) -> Option<TopBarProbeOutcome> {
        let scale = (geom.dpi.max(96) as f64) / 96.0;
        let offset_y = (TOP_BAR_OFFSET_Y_LOGICAL * scale).round() as i32;
        let bar_h = (FLOATING_BAR_HEIGHT_LOGICAL * scale).round() as i32;
        if geom.client_height < offset_y + bar_h + 16 {
            return None;
        }

        let pad_y = (3.0 * scale).round() as i32;
        let strip_y = geom.client_top + offset_y + pad_y;
        let strip_h = (bar_h - pad_y * 2).max(8);

        let client_right = geom.client_left + geom.client_width;
        let strip_x = geom.client_left + (8.0 * scale).round() as i32;
        let scan_right = client_right - (10.0 * scale).round() as i32;
        let strip_w = scan_right - strip_x + 1;
        if strip_w < 24 || strip_h < 4 {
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

            let outcome = if blt_ok {
                let pixels = std::slice::from_raw_parts(bits_ptr as *const u8, byte_len);
                let pad_px = (2.0 * scale).round() as i32;
                let excluded = visible_bar_span.map(|(bl, br)| (bl - pad_px, br + pad_px));
                let bg_rgb =
                    detect_dominant_bg_rgb_excluding(pixels, strip_x, w_usize, h_usize, excluded)
                        .or(known_bg_rgb);
                bg_rgb.map(|bg| {
                    resolve_top_bar_slot_from_strip(
                        pixels,
                        strip_x,
                        w_usize,
                        h_usize,
                        geom.client_left,
                        geom.client_width,
                        geom.dpi,
                        bg,
                        visible_bar_span,
                        prev_slot,
                    )
                })
            } else {
                None
            };

            SelectObject(mem_dc, old_obj);
            DeleteObject(hbmp);
            DeleteDC(mem_dc);
            ReleaseDC(ptr::null_mut(), screen_dc);
            outcome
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

    /// 读取指定原生窗口标题（用于实时感知当前前台对话切换）
    pub fn read_window_title(hwnd: isize) -> Option<String> {
        if hwnd == 0 {
            return None;
        }
        let mut buf = [0u16; 512];
        let len = unsafe { GetWindowTextW(hwnd as HWND, buf.as_mut_ptr(), buf.len() as i32) };
        if len <= 0 {
            return None;
        }
        Some(String::from_utf16_lossy(&buf[..len as usize]))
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
    pub fn probe_top_bar_slot(
        _geom: TargetClientGeometry,
        _known_bg_rgb: Option<(u8, u8, u8)>,
        _visible_bar_span: Option<(i32, i32)>,
        _prev_slot: Option<TopBarSlotMetrics>,
    ) -> Option<TopBarProbeOutcome> {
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
    pub fn read_window_title(_hwnd: isize) -> Option<String> {
        None
    }
}

pub use win::{
    apply_tooltip_dwm_style, configure_floating_bar, configure_floating_tooltip,
    hide_without_activate, place_topmost_no_activate, probe_top_bar_slot, read_window_title,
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

    fn paint_three_dots(buf: &mut [u8], strip_size: (usize, usize), x_start: usize, rgb: (u8, u8, u8)) {
        // 绘出 3 个纵向分离的圆点（模拟官方 ⋮ 图标）
        paint_rect(buf, strip_size, x_start..(x_start + 3), 4..6, rgb);
        paint_rect(buf, strip_size, x_start..(x_start + 3), 9..11, rgb);
        paint_rect(buf, strip_size, x_start..(x_start + 3), 14..16, rgb);
    }

    #[test]
    fn dynamic_margin_detects_update_pill_on_unobstructed_scan() {
        // 100% DPI，客户区 0..1000，深色顶栏
        let bg = (18, 17, 19);
        let blue = (43, 117, 225);
        let icon = (188, 191, 197);
        let strip_x = 8;
        let strip_w = 982;
        let strip_h = 20;
        let mut buf = make_bgra_strip(strip_w, strip_h, bg);

        // 左侧导航与标题 (x=16..220)
        paint_rect(&mut buf, (strip_w, strip_h), 8..212, 5..15, icon);
        // 右侧 Update 按钮 (x=876..956) 与 ⋮ (x=978..981)
        paint_rect(&mut buf, (strip_w, strip_h), 868..948, 2..18, blue);
        paint_three_dots(&mut buf, (strip_w, strip_h), 970, icon);

        assert_eq!(detect_dominant_bg_rgb(&buf, strip_w, strip_h), Some(bg));

        let outcome = resolve_top_bar_slot_from_strip(
            &buf, strip_x, strip_w, strip_h, 0, 1000, 96, bg, None, None,
        );
        // Update 左缘在 x=876（距右缘 124px），加上 10px 间距 = 134px；左标题右缘 219，加 12px = 231，可用宽度 = 866 - 231 = 635
        assert_eq!(
            outcome,
            TopBarProbeOutcome::Slot {
                metrics: TopBarSlotMetrics {
                    right_margin_logical: 134.0,
                    available_width_logical: 635.0,
                    split_anchored: false,
                },
                bg_rgb: bg,
                collided: false,
            }
        );
    }

    #[test]
    fn dynamic_margin_keeps_default_for_standard_three_icons() {
        let bg = (250, 250, 250);
        let icon = (80, 80, 85);
        let strip_x = 8;
        let strip_w = 982;
        let strip_h = 20;
        let mut buf = make_bgra_strip(strip_w, strip_h, bg);

        // 左侧标题 (x=16..180)
        paint_rect(&mut buf, (strip_w, strip_h), 8..172, 5..15, icon);
        // 常规 3 图标占据 x=906..982（距右缘 94px，加 10px = 104px <= 默认 106px）
        paint_three_dots(&mut buf, (strip_w, strip_h), 898, icon);
        paint_rect(&mut buf, (strip_w, strip_h), 920..932, 4..16, icon);
        paint_rect(&mut buf, (strip_w, strip_h), 962..974, 4..16, icon);

        let outcome = resolve_top_bar_slot_from_strip(
            &buf, strip_x, strip_w, strip_h, 0, 1000, 96, bg, None, None,
        );
        match outcome {
            TopBarProbeOutcome::Slot {
                metrics, collided, ..
            } => {
                assert!(!metrics.split_anchored);
                assert_eq!(metrics.right_margin_logical, TOP_BAR_RIGHT_MARGIN_LOGICAL);
                assert!(!collided);
            }
            _ => panic!("expected Slot"),
        }
    }

    #[test]
    fn split_pane_anchors_left_of_middle_three_dots_with_and_without_right_tabs() {
        let bg = (250, 250, 250);
        let icon = (75, 75, 80);
        let strip_x = 8;
        let strip_w = 1006; // x = 8..1014, client_width = 1024
        let strip_h = 20;

        // 场景 A：右侧分栏带 Swarm / Compact Tab（对应截图 1）
        let mut buf_tabs = make_bgra_strip(strip_w, strip_h, bg);
        paint_rect(&mut buf_tabs, (strip_w, strip_h), 3..197, 5..15, icon); // 标题 x=11..204
        paint_three_dots(&mut buf_tabs, (strip_w, strip_h), 447, icon); // ⋮ x=455..457
        paint_rect(&mut buf_tabs, (strip_w, strip_h), 464..474, 4..16, icon); // [📄] x=472..481
        paint_rect(&mut buf_tabs, (strip_w, strip_h), 490..740, 5..15, icon); // Swarm / Compact tabs
        paint_rect(&mut buf_tabs, (strip_w, strip_h), 973..982, 4..16, icon); // [⛶]
        paint_rect(&mut buf_tabs, (strip_w, strip_h), 993..1002, 4..16, icon); // [◨]

        let out_tabs = resolve_top_bar_slot_from_strip(
            &buf_tabs, strip_x, strip_w, strip_h, 0, 1024, 96, bg, None, None,
        );
        match out_tabs {
            TopBarProbeOutcome::Slot {
                metrics, collided, ..
            } => {
                assert!(metrics.split_anchored);
                // ⋮ 左缘 x=455 -> bar_right=445 -> right_margin = 1024 - 445 = 579
                assert_eq!(metrics.right_margin_logical, 579.0);
                // 标题右缘 x=204 -> min_bar_left=216 -> avail = 445 - 216 = 229
                assert_eq!(metrics.available_width_logical, 229.0);
                assert!(!collided);
            }
            _ => panic!("expected split Slot"),
        }

        // 场景 B：右侧分栏为空白顶栏（对应截图 2）
        let mut buf_empty_right = make_bgra_strip(strip_w, strip_h, bg);
        paint_rect(&mut buf_empty_right, (strip_w, strip_h), 7..94, 5..15, icon); // 标题 x=15..101 (min_left_safe=120)
        paint_three_dots(&mut buf_empty_right, (strip_w, strip_h), 444, icon); // ⋮ x=452..454
        paint_rect(&mut buf_empty_right, (strip_w, strip_h), 464..475, 4..16, icon); // [📄] x=472..482
        paint_rect(&mut buf_empty_right, (strip_w, strip_h), 966..976, 4..16, icon); // [⛶]
        paint_rect(&mut buf_empty_right, (strip_w, strip_h), 989..1000, 4..16, icon); // [◨]

        let out_empty = resolve_top_bar_slot_from_strip(
            &buf_empty_right,
            strip_x,
            strip_w,
            strip_h,
            0,
            1024,
            96,
            bg,
            None,
            None,
        );
        match out_empty {
            TopBarProbeOutcome::Slot { metrics, .. } => {
                assert!(metrics.split_anchored);
                // ⋮ 左缘 x=452 -> bar_right=442 -> right_margin = 1024 - 442 = 582
                assert_eq!(metrics.right_margin_logical, 582.0);
                // left_obs = max(101, 120) = 120 -> min_bar_left = 132 -> avail = 442 - 132 = 310
                assert_eq!(metrics.available_width_logical, 310.0);
            }
            _ => panic!("expected split Slot for empty right pane"),
        }
    }

    #[test]
    fn split_pane_requests_unobstructed_reprobe_when_middle_anchor_disappears_while_visible() {
        let bg = (250, 250, 250);
        let icon = (75, 75, 80);
        let strip_x = 8;
        let strip_w = 1006;
        let strip_h = 20;
        let mut buf = make_bgra_strip(strip_w, strip_h, bg);
        paint_rect(&mut buf, (strip_w, strip_h), 7..160, 5..15, icon);
        // 仅最右侧存在常规图标，中部 ⋮ 不见了（可能关闭分栏，也可能快拖进了悬浮窗掩码区）
        paint_three_dots(&mut buf, (strip_w, strip_h), 920, icon);
        paint_rect(&mut buf, (strip_w, strip_h), 942..954, 4..16, icon);
        paint_rect(&mut buf, (strip_w, strip_h), 986..998, 4..16, icon);

        let prev = TopBarSlotMetrics {
            right_margin_logical: 580.0,
            available_width_logical: 240.0,
            split_anchored: true,
        };
        let out = resolve_top_bar_slot_from_strip(
            &buf,
            strip_x,
            strip_w,
            strip_h,
            0,
            1024,
            96,
            bg,
            Some((220, 444)),
            Some(prev),
        );
        assert_eq!(out, TopBarProbeOutcome::NeedsUnobstructedReprobe);
    }

    #[test]
    fn collision_on_right_or_left_steps_away_immediately() {
        let bg = (18, 17, 19);
        let blue = (43, 117, 225);
        let icon = (188, 191, 197);
        let strip_x = 8;
        let strip_w = 982;
        let strip_h = 20;

        // 悬浮窗在 [580..894]，Update 按钮突然出现紧贴 bar_right=894（x=896..958）
        let mut buf = make_bgra_strip(strip_w, strip_h, bg);
        paint_rect(&mut buf, (strip_w, strip_h), 8..180, 5..15, icon);
        paint_rect(&mut buf, (strip_w, strip_h), 888..950, 2..18, blue);
        paint_three_dots(&mut buf, (strip_w, strip_h), 970, icon);

        let out = resolve_top_bar_slot_from_strip(
            &buf,
            strip_x,
            strip_w,
            strip_h,
            0,
            1000,
            96,
            bg,
            Some((580, 894)),
            Some(TopBarSlotMetrics {
                right_margin_logical: 106.0,
                available_width_logical: 600.0,
                split_anchored: false,
            }),
        );
        match out {
            TopBarProbeOutcome::Slot {
                metrics, collided, ..
            } => {
                assert!(collided);
                // bar_right=894 退让 48px -> 846 -> right_margin = 1000 - 846 = 154
                assert_eq!(metrics.right_margin_logical, 154.0);
            }
            _ => panic!("expected Slot with collision"),
        }
    }

    #[test]
    fn opening_split_pane_while_bar_visible_on_right_jumps_directly_in_one_frame() {
        let bg = (250, 250, 250);
        let icon = (75, 75, 80);
        let strip_x = 8;
        let strip_w = 1006; // x = 8..1014, client_width = 1024
        let strip_h = 20;
        let mut buf = make_bgra_strip(strip_w, strip_h, bg);
        paint_rect(&mut buf, (strip_w, strip_h), 3..197, 5..15, icon); // 标题 x=11..204
        paint_three_dots(&mut buf, (strip_w, strip_h), 447, icon); // 左侧主栏 ⋮ x=455..457
        paint_rect(&mut buf, (strip_w, strip_h), 464..474, 4..16, icon);
        paint_rect(&mut buf, (strip_w, strip_h), 973..982, 4..16, icon);
        paint_rect(&mut buf, (strip_w, strip_h), 993..1002, 4..16, icon);

        // 原单栏悬浮窗正位于右侧 [658..918]，不应将远在 x=455 的新 ⋮ 误判为右侧碰撞退让
        let out = resolve_top_bar_slot_from_strip(
            &buf,
            strip_x,
            strip_w,
            strip_h,
            0,
            1024,
            96,
            bg,
            Some((658, 918)),
            Some(TopBarSlotMetrics {
                right_margin_logical: 106.0,
                available_width_logical: 700.0,
                split_anchored: false,
            }),
        );
        match out {
            TopBarProbeOutcome::Slot {
                metrics, collided, ..
            } => {
                assert!(metrics.split_anchored);
                assert!(!collided);
                // 第 1 帧一步到位跳至 x=445（right_margin = 1024 - 445 = 579），绝非 918 - 48 = 870
                assert_eq!(metrics.right_margin_logical, 579.0);
            }
            _ => panic!("expected direct split jump Slot"),
        }
    }

    #[test]
    fn select_compact_level_downgrades_immediately_and_upgrades_with_hysteresis() {
        let tiers = [320.0, 220.0, 140.0, 90.0];
        // 空间充足 -> 全量 0 级
        assert_eq!(select_compact_level(340.0, 0, tiers), Some((0, 320.0)));
        // 缩窄到 250 -> 立刻降级到 1 级（4 项）
        assert_eq!(select_compact_level(250.0, 0, tiers), Some((1, 220.0)));
        // 缩窄到 180 -> 降级到 2 级（3 项）
        assert_eq!(select_compact_level(180.0, 1, tiers), Some((2, 140.0)));
        // 缩窄到 100 -> 降级到 3 级（2 项）
        assert_eq!(select_compact_level(100.0, 2, tiers), Some((3, 90.0)));
        // 极窄 80 -> 隐藏
        assert_eq!(select_compact_level(80.0, 3, tiers), None);
        // 升级滞回：当前 1 级，空间仅恢复到 326（< 320 + 12 = 332）时不升回 0 级
        assert_eq!(select_compact_level(326.0, 1, tiers), Some((1, 220.0)));
        // 空间达到 332（>= 320 + 12）时平稳升回 0 级
        assert_eq!(select_compact_level(332.0, 1, tiers), Some((0, 320.0)));
    }
}
