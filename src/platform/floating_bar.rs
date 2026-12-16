//! Win32 顶栏悬浮窗跟随定位、顶栏 `⋮` 动态避让与背景亮度采样

/// Antigravity 44px 顶栏的默认垂直偏移（逻辑像素），使 26px 浮窗数字视觉中心与 `⋮` 中轴（~23.6px）对齐
pub const TOP_BAR_OFFSET_Y_LOGICAL: f64 = 11.5;
/// 未匹配到 `⋮` 工具栏集群时的安全右缘回退宽度（逻辑像素，避开 `⋮ 📄 ◫ — ❐ ×`）
pub const TOP_BAR_RIGHT_MARGIN_LOGICAL: f64 = 186.0;
/// 顶栏左侧 Logo + 导航按钮最小避让宽度（逻辑像素）
pub const TOP_BAR_LEFT_SAFE_LOGICAL: f64 = 120.0;
/// 悬浮窗固定逻辑高度（逻辑像素），底部留余量避免侵入下方对话卡片
pub const FLOATING_BAR_HEIGHT_LOGICAL: f64 = 26.0;
/// 可见状态下判定右侧空间可向右回收的最小变化阈值（逻辑像素）
pub const SHRINK_HYSTERESIS_LOGICAL: f64 = 6.0;

/// 顶栏条带扫描的逻辑纵向范围（`y = 8..38px`），覆盖 44px 顶栏主体并避开上下边界与下方卡片
const PROBE_STRIP_TOP_LOGICAL: f64 = 8.0;
const PROBE_STRIP_HEIGHT_LOGICAL: f64 = 30.0;
/// 26px 悬浮窗内数字视觉中心距顶缘的逻辑偏移（`Segoe UI` 12px 数字光学中心略高于几何中心 13.0px 约 0.8px）
const BAR_OPTICAL_CENTER_OFFSET_LOGICAL: f64 = 12.2;

/// 悬浮窗右缘与右侧按钮（`⋮` 或更新胶囊）的目标间距（逻辑像素）
const RIGHT_OBSTACLE_GAP_LOGICAL: f64 = 10.0;
/// 悬浮窗左缘与左侧标题右缘的最小间距（逻辑像素）
const LEFT_TITLE_GAP_LOGICAL: f64 = 12.0;
/// 顶栏相邻集群间的最小空白分隔阈值（逻辑像素）：防止 100% DPI 下窗口控制按钮 `— ❐ ×` 内部空白拆裂集群
const CLUSTER_BREAK_GAP_LOGICAL: f64 = 42.0;
/// 悬浮窗边缘与按钮/标题直接紧贴碰撞时的单次退让步长（逻辑像素）
const COLLISION_STEP_LEFT_LOGICAL: f64 = 48.0;
/// 紧凑等级向更全形态升级所需的额外宽裕滞回（逻辑像素），防止临界闪烁
const COMPACT_UPGRADE_HYSTERESIS_LOGICAL: f64 = 12.0;
/// 判定像素与顶栏背景色存在明显差异的单通道阈值
const BG_COLOR_DIFF_THRESHOLD: u8 = 12;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TargetClientGeometry {
    pub hwnd: isize,
    pub client_left: i32,
    pub client_top: i32,
    pub client_width: i32,
    pub client_height: i32,
    pub dpi: u32,
    /// 目标 Antigravity 主窗口是否处于前台（含焦点在悬浮窗/气泡自身）；
    /// 非前台时仍可保持浮窗显示，但已有槽位时跳过易受遮挡干扰的全栏像素重探
    pub is_foreground: bool,
}

/// 判定两个 `(left, top, right, bottom)` 矩形是否存在正面积重叠（紧贴边界返回 `false`）
pub fn rects_overlap(a: (i32, i32, i32, i32), b: (i32, i32, i32, i32)) -> bool {
    a.0 < b.2 && a.2 > b.0 && a.1 < b.3 && a.3 > b.1
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TopBarSlotMetrics {
    /// 悬浮窗右缘距客户区右缘的逻辑距离
    pub right_margin_logical: f64,
    /// 主对话栏净可用逻辑宽度（已扣除左侧标题与右侧按钮安全间距）
    pub available_width_logical: f64,
    /// 是否锚定在分栏/右侧辅助侧栏下中部主对话栏 `⋮` 左侧
    pub split_anchored: bool,
    /// 依据 `⋮` 实测纵向中心对齐的顶部逻辑偏移（未检测到时沿用上次值或回退 `TOP_BAR_OFFSET_Y_LOGICAL`）
    pub top_offset_logical: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TopBarProbeOutcome {
    Slot {
        metrics: TopBarSlotMetrics,
        bg_rgb: (u8, u8, u8),
        collided: bool,
    },
    /// 原处于分栏锚定态，但掩码扫描下未再发现中部 `⋮`（可能关闭辅助侧栏或分栏线快速左拖进入遮挡区），需隐藏 1 拍做无遮挡重扫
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

pub fn is_rgb_dark(r: u8, g: u8, b: u8) -> bool {
    let luma = 299u32 * (r as u32) + 587u32 * (g as u32) + 114u32 * (b as u32);
    luma < 128_000
}

/// 按可用逻辑宽度选择紧凑等级 `0..=3`（降级立即生效，向更全形态升级需额外 `12px` 滞回防闪烁）；最简形态也放不下时返回 `None`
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

/// 按客户区物理矩形、DPI 与右缘/顶部偏移计算悬浮窗物理贴靠坐标；窗口过窄或过矮时返回 `None`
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
    top_offset_logical: f64,
) -> Option<AnchorPlacement> {
    let scale = (dpi.max(96) as f64) / 96.0;
    let clamped_margin = right_margin_logical.max(40.0);
    let bar_w = (bar_logical_width.max(44.0) * scale).round() as i32;
    let bar_h = (bar_logical_height.max(22.0) * scale).round() as i32;
    let right_margin = (clamped_margin * scale).round() as i32;
    let offset_y = (top_offset_logical.clamp(0.0, 48.0) * scale).round() as i32;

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
        TOP_BAR_OFFSET_Y_LOGICAL,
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
    rgb: (u8, u8, u8),
    count: u32,
}

/// 从条带上行与中行提取精确 RGB 众数（避开底行边缘干扰），可排除悬浮窗水平区间以防琥珀预警/倒计时底色污染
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
    let sample_rows: &[usize] = if strip_h >= 3 {
        &[0, strip_h / 2]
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
            let rgb = (r, g, b);
            if let Some(entry) = buckets.iter_mut().find(|e| e.rgb == rgb) {
                entry.count += 1;
            } else {
                buckets.push(ColorBucket { rgb, count: 1 });
            }
        }
    }
    buckets.into_iter().max_by_key(|e| e.count).map(|e| e.rgb)
}

#[cfg(test)]
pub fn detect_dominant_bg_rgb(bgra: &[u8], strip_w: usize, strip_h: usize) -> Option<(u8, u8, u8)> {
    detect_dominant_bg_rgb_excluding(bgra, 0, strip_w, strip_h, None)
}

#[derive(Debug, Clone, Copy)]
struct TopBarSubSpan {
    left: i32,
    right: i32,
    three_dots_center_row: Option<f64>,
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
) -> Option<f64> {
    let (strip_w, strip_h) = strip_size;
    let (span_left, span_right) = span_x;
    let width_logical = ((span_right - span_left + 1) as f64) / scale;
    if !(1.0..=7.5).contains(&width_logical) || strip_h < 5 {
        return None;
    }
    let col_start = (span_left - strip_x).max(0) as usize;
    let col_end = (span_right - strip_x).min(strip_w as i32 - 1) as usize;
    if col_start > col_end {
        return None;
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
        return None;
    }
    let half_thresh = (peak_diff / 2).max(BG_COLOR_DIFF_THRESHOLD);
    let mut vertical_runs: usize = 0;
    let mut in_run = false;
    let mut first_row: Option<usize> = None;
    let mut last_row: usize = 0;
    for (row, d) in row_diffs.into_iter().enumerate() {
        if d >= half_thresh {
            if first_row.is_none() {
                first_row = Some(row);
            }
            last_row = row;
            if !in_run {
                vertical_runs += 1;
                in_run = true;
            }
        } else {
            in_run = false;
        }
    }
    if (2..=4).contains(&vertical_runs) {
        first_row.map(|first| (first + last_row) as f64 / 2.0)
    } else {
        None
    }
}

fn cluster_has_three_dots_toolbar(cluster: &TopBarCluster, scale: f64) -> Option<f64> {
    if cluster.spans.len() < 2 {
        return None;
    }
    for j in 0..(cluster.spans.len() - 1) {
        let cur = cluster.spans[j];
        let Some(center_row) = cur.three_dots_center_row else {
            continue;
        };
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
            return Some(center_row);
        }
    }
    None
}

/// 基于顶栏全宽 BGRA 像素条带聚类，识别单栏或分栏下主对话栏 `⋮` 的横向锚点、垂直中心与可用宽度
#[allow(clippy::too_many_arguments)]
pub fn resolve_top_bar_slot_from_strip(
    bgra: &[u8],
    strip_x: i32,
    strip_w: usize,
    strip_h: usize,
    strip_top_offset_logical: f64,
    client_left: i32,
    client_width: i32,
    dpi: u32,
    bg_rgb: (u8, u8, u8),
    visible_bar_span: Option<(i32, i32)>,
    prev_slot: Option<TopBarSlotMetrics>,
) -> TopBarProbeOutcome {
    let scale = (dpi.max(96) as f64) / 96.0;
    let client_right = client_left + client_width;
    let default_top_offset = prev_slot
        .map(|p| p.top_offset_logical)
        .unwrap_or(TOP_BAR_OFFSET_Y_LOGICAL);
    let fallback_metrics = TopBarSlotMetrics {
        right_margin_logical: TOP_BAR_RIGHT_MARGIN_LOGICAL,
        available_width_logical: ((client_width as f64) / scale
            - TOP_BAR_RIGHT_MARGIN_LOGICAL
            - TOP_BAR_LEFT_SAFE_LOGICAL
            - LEFT_TITLE_GAP_LOGICAL)
            .max(0.0),
        split_anchored: false,
        top_offset_logical: default_top_offset,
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

    // 2. 按 42px 逻辑空白聚合为顶栏区域集群，并标注 `⋮` 候选子区间及其纵向像素中心
    let mut clusters: Vec<TopBarCluster> = Vec::new();
    for (left, right) in raw_spans {
        let sub = TopBarSubSpan {
            left,
            right,
            three_dots_center_row: check_three_dots_glyph(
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

    // 3. 选择主对话栏左右边界（分栏/辅助侧栏时锁定中部 `⋮ 📄` 集群，单栏时锁定右端 `⋮ 📄 ◫ — ❐ ×`/更新按钮集群）
    let min_left_safe_x = client_left + (TOP_BAR_LEFT_SAFE_LOGICAL * scale).round() as i32;
    let right_gap_px = (RIGHT_OBSTACLE_GAP_LOGICAL * scale).round() as i32;
    let left_gap_px = (LEFT_TITLE_GAP_LOGICAL * scale).round() as i32;
    let default_single_right_obs =
        client_right - (TOP_BAR_RIGHT_MARGIN_LOGICAL * scale).round() as i32 + right_gap_px;
    let min_toolbar_x = client_left + (180.0 * scale).round() as i32;
    let split_right_tail_px = (180.0 * scale).round() as i32;

    let (left_obs, right_obs, split_anchored, matched_dots_center_row) = if clusters.is_empty() {
        (min_left_safe_x, default_single_right_obs, false, None)
    } else if clusters.len() == 1 {
        let c = &clusters[0];
        if c.left >= min_toolbar_x {
            if let Some(dots_row) = cluster_has_three_dots_toolbar(c, scale) {
                let is_split = (client_right - c.right) > split_right_tail_px;
                (min_left_safe_x, c.left, is_split, Some(dots_row))
            } else if c.left > client_left + client_width / 2 {
                (
                    min_left_safe_x,
                    c.left.min(default_single_right_obs),
                    false,
                    None,
                )
            } else {
                (
                    c.right.max(min_left_safe_x),
                    default_single_right_obs,
                    false,
                    None,
                )
            }
        } else {
            (
                c.right.max(min_left_safe_x),
                default_single_right_obs,
                false,
                None,
            )
        }
    } else {
        let found = clusters.iter().enumerate().find_map(|(idx, c)| {
            if c.left >= min_toolbar_x {
                cluster_has_three_dots_toolbar(c, scale).map(|row| (idx, row))
            } else {
                None
            }
        });
        let (target_idx, dots_row_opt) = match found {
            Some((idx, row)) => (idx, Some(row)),
            None => (clusters.len() - 1, None),
        };
        let target = &clusters[target_idx];
        let is_split = (client_right - target.right) > split_right_tail_px;
        let mut right_idx = target_idx;
        if !is_split {
            while right_idx > 0 {
                let prev_c = &clusters[right_idx - 1];
                let cur_c = &clusters[right_idx];
                let gap_logical = ((cur_c.left - prev_c.right - 1) as f64) / scale;
                let width_logical = ((prev_c.right - prev_c.left + 1) as f64) / scale;
                if prev_c.left > client_left + client_width / 2
                    && gap_logical <= 96.0
                    && width_logical <= 260.0
                {
                    right_idx -= 1;
                } else {
                    break;
                }
            }
        }
        let right_cluster = &clusters[right_idx];
        let r_obs = if dots_row_opt.is_some() || is_split {
            right_cluster.left
        } else {
            right_cluster.left.min(default_single_right_obs)
        };
        let l_obs = if right_idx > 0 {
            clusters[right_idx - 1].right.max(min_left_safe_x)
        } else {
            min_left_safe_x
        };
        (l_obs, r_obs, is_split, dots_row_opt)
    };
    let matched_three_dots = matched_dots_center_row.is_some();

    // 4. 分栏锚定态下若掩码扫描未再见中部 `⋮`，先隐藏 1 拍做无遮挡重扫（防关闭右侧栏或快拖分栏线误跳）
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

    let min_rm = if matched_three_dots || split_anchored {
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
    let top_offset_logical = match matched_dots_center_row {
        Some(center_row) => {
            let dots_center_y_logical = strip_top_offset_logical + (center_row + 0.5) / scale;
            let raw = dots_center_y_logical - BAR_OPTICAL_CENTER_OFFSET_LOGICAL;
            ((raw * 2.0).round() / 2.0).clamp(3.0, 20.0)
        }
        None => default_top_offset,
    };

    TopBarProbeOutcome::Slot {
        metrics: TopBarSlotMetrics {
            right_margin_logical,
            available_width_logical,
            split_anchored,
            top_offset_logical,
        },
        bg_rgb,
        collided,
    }
}

/// 计算悬停气泡在屏幕物理坐标中的 `(x, y, width, height)`（居中对齐锚点并钳制在悬浮窗水平范围内）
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
    use std::ffi::c_void;
    use std::mem;
    use std::ptr;
    use windows_sys::Win32::Foundation::{HWND, POINT, RECT};
    use crate::platform::gdi::TopDownDibSection;
    use windows_sys::Win32::Graphics::Gdi::{
        BitBlt, ClientToScreen, GetDC, GetMonitorInfoW, GetPixel, MonitorFromWindow, ReleaseDC,
        MONITORINFO, MONITOR_DEFAULTTONEAREST, SRCCOPY,
    };
    use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetClassNameW, GetClientRect, GetForegroundWindow, GetTopWindow, GetWindow,
        GetWindowLongPtrW, GetWindowRect, GetWindowTextW, GetWindowThreadProcessId, IsIconic,
        IsWindowVisible, GWL_EXSTYLE, GW_HWNDNEXT, GW_OWNER, WS_EX_TRANSPARENT,
    };

    const CLR_INVALID: u32 = 0xFFFF_FFFF;
    const DWMWA_EXTENDED_FRAME_BOUNDS: u32 = 9;
    const DWMWA_CLOAKED: u32 = 14;

    #[link(name = "dwmapi")]
    extern "system" {
        fn DwmGetWindowAttribute(
            hwnd: HWND,
            dw_attribute: u32,
            pv_attribute: *mut c_void,
            cb_attribute: u32,
        ) -> i32;
    }

    #[inline]
    fn rgb_close(a: (u8, u8, u8), b: (u8, u8, u8)) -> bool {
        a.0.abs_diff(b.0)
            .max(a.1.abs_diff(b.1))
            .max(a.2.abs_diff(b.2))
            <= 8
    }

    /// 在悬浮窗左右外缘中轴取 3 点单像素采样顶栏背景 RGB，用于感知浅/深色主题变化并作为条带探测回退底色
    pub fn sample_top_bar_bg_rgb(
        geom: TargetClientGeometry,
        anchor: AnchorPlacement,
    ) -> Option<(u8, u8, u8)> {
        if geom.client_width < 8 || geom.client_height < 6 {
            return None;
        }
        let min_x = geom.client_left + 2;
        let max_x = geom.client_left + geom.client_width - 3;
        let sample_y = (anchor.y + anchor.height / 2).clamp(
            geom.client_top + 1,
            geom.client_top + geom.client_height - 2,
        );
        let candidates = [anchor.x - 4, anchor.x - 10, anchor.x + anchor.width + 4];

        unsafe {
            let hdc = GetDC(ptr::null_mut());
            if hdc.is_null() {
                return None;
            }
            let mut samples: Vec<(u8, u8, u8)> = Vec::with_capacity(3);
            for cx in candidates {
                if cx < min_x || cx > max_x {
                    continue;
                }
                let colorref = GetPixel(hdc, cx, sample_y);
                if colorref == CLR_INVALID {
                    continue;
                }
                let r = (colorref & 0xFF) as u8;
                let g = ((colorref >> 8) & 0xFF) as u8;
                let b = ((colorref >> 16) & 0xFF) as u8;
                samples.push((r, g, b));
            }
            ReleaseDC(ptr::null_mut(), hdc);

            if samples.is_empty() {
                return None;
            }
            // 优先返回两点精确一致的原值 RGB，再回退近似匹配
            for i in 0..samples.len() {
                for j in (i + 1)..samples.len() {
                    if samples[i] == samples[j] {
                        return Some(samples[i]);
                    }
                }
            }
            for i in 0..samples.len() {
                for j in (i + 1)..samples.len() {
                    if rgb_close(samples[i], samples[j]) {
                        return Some(samples[i]);
                    }
                }
            }
            Some(samples[0])
        }
    }

    /// 通过单次 GDI `BitBlt` 抓取顶栏全宽条带（`y = 8..38px` 逻辑区间），探测主对话栏 `⋮` 锚点、垂直中心与可用宽度
    pub fn probe_top_bar_slot(
        geom: TargetClientGeometry,
        known_bg_rgb: Option<(u8, u8, u8)>,
        visible_bar_span: Option<(i32, i32)>,
        prev_slot: Option<TopBarSlotMetrics>,
    ) -> Option<TopBarProbeOutcome> {
        let scale = (geom.dpi.max(96) as f64) / 96.0;
        let strip_top_px = (PROBE_STRIP_TOP_LOGICAL * scale).round() as i32;
        let strip_h = (PROBE_STRIP_HEIGHT_LOGICAL * scale).round().max(12.0) as i32;
        if geom.client_height < strip_top_px + strip_h + 12 {
            return None;
        }
        let strip_y = geom.client_top + strip_top_px;
        let strip_top_offset_logical = (strip_top_px as f64) / scale;

        let client_right = geom.client_left + geom.client_width;
        let strip_x = geom.client_left + (8.0 * scale).round() as i32;
        let scan_right = client_right - (8.0 * scale).round() as i32;
        let strip_w = scan_right - strip_x + 1;
        if strip_w < 24 || strip_h < 4 {
            return None;
        }

        let w_usize = strip_w as usize;
        let h_usize = strip_h as usize;

        unsafe {
            let dib = TopDownDibSection::new(strip_w, strip_h)?;
            let blt_ok = BitBlt(
                dib.mem_dc(),
                0,
                0,
                strip_w,
                strip_h,
                dib.screen_dc(),
                strip_x,
                strip_y,
                SRCCOPY,
            ) != 0;

            if !blt_ok {
                return None;
            }
            let pixels = dib.pixels();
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
                    strip_top_offset_logical,
                    geom.client_left,
                    geom.client_width,
                    geom.dpi,
                    bg,
                    visible_bar_span,
                    prev_slot,
                )
            })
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

    fn is_window_cloaked(hwnd: HWND) -> bool {
        let mut cloaked: u32 = 0;
        let hr = unsafe {
            DwmGetWindowAttribute(
                hwnd,
                DWMWA_CLOAKED,
                (&mut cloaked as *mut u32).cast(),
                mem::size_of::<u32>() as u32,
            )
        };
        hr == 0 && cloaked != 0
    }

    fn visible_window_bounds(hwnd: HWND) -> Option<(i32, i32, i32, i32)> {
        let mut rect = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        let dwm_ok = unsafe {
            DwmGetWindowAttribute(
                hwnd,
                DWMWA_EXTENDED_FRAME_BOUNDS,
                (&mut rect as *mut RECT).cast(),
                mem::size_of::<RECT>() as u32,
            ) == 0
        };
        if !dwm_ok && unsafe { GetWindowRect(hwnd, &mut rect) } == 0 {
            return None;
        }
        if rect.right <= rect.left || rect.bottom <= rect.top {
            return None;
        }
        Some((rect.left, rect.top, rect.right, rect.bottom))
    }

    fn is_visible_unminimized_antigravity(hwnd: HWND, antigravity_pids: &[u32]) -> bool {
        if !is_antigravity_main_window(hwnd, antigravity_pids) {
            return false;
        }
        unsafe { IsWindowVisible(hwnd) != 0 && IsIconic(hwnd) == 0 && !is_window_cloaked(hwnd) }
    }

    fn find_topmost_visible_antigravity_window(antigravity_pids: &[u32]) -> Option<HWND> {
        let mut cur = unsafe { GetTopWindow(ptr::null_mut()) };
        let mut steps = 0usize;
        while !cur.is_null() && steps < 256 {
            if is_visible_unminimized_antigravity(cur, antigravity_pids) {
                return Some(cur);
            }
            cur = unsafe { GetWindow(cur, GW_HWNDNEXT) };
            steps += 1;
        }
        None
    }

    /// 沿 Win32 顶层 Z 序自顶向下检查：在 `target_hwnd` 之上是否存在其他可见实窗口遮挡了悬浮窗矩形
    /// （跳过悬浮窗与气泡自身、Cloaked 隐藏幽灵窗以及 `WS_EX_TRANSPARENT` 鼠标穿透层）
    pub fn is_rect_occluded_by_higher_window(
        target_hwnd: isize,
        anchor: AnchorPlacement,
        bar_hwnd: Option<isize>,
        tip_hwnd: Option<isize>,
    ) -> bool {
        if target_hwnd == 0 {
            return true;
        }
        let target = target_hwnd as HWND;
        let bar_hwnd = bar_hwnd.filter(|&h| h != 0).map(|h| h as HWND);
        let tip_hwnd = tip_hwnd.filter(|&h| h != 0).map(|h| h as HWND);
        let anchor_rect = (
            anchor.x,
            anchor.y,
            anchor.x + anchor.width,
            anchor.y + anchor.height,
        );

        let mut cur = unsafe { GetTopWindow(ptr::null_mut()) };
        let mut steps = 0usize;
        while !cur.is_null() && steps < 256 {
            if cur == target {
                return false;
            }
            if Some(cur) != bar_hwnd && Some(cur) != tip_hwnd {
                let is_visible = unsafe { IsWindowVisible(cur) != 0 && IsIconic(cur) == 0 };
                if is_visible && !is_window_cloaked(cur) {
                    let ex = unsafe { GetWindowLongPtrW(cur, GWL_EXSTYLE) } as u32;
                    let is_click_through = (ex & WS_EX_TRANSPARENT) != 0;
                    if !is_click_through {
                        if let Some(bounds) = visible_window_bounds(cur) {
                            if rects_overlap(bounds, anchor_rect) {
                                return true;
                            }
                        }
                    }
                }
            }
            cur = unsafe { GetWindow(cur, GW_HWNDNEXT) };
            steps += 1;
        }
        false
    }

    /// 探测当前可见的官方 Antigravity 主窗口客户区几何与 DPI：
    /// - 前台为 Antigravity 时立即锁定并标记 `is_foreground = true`；
    /// - 打开 AgyKit 主窗口或切换其他窗口时，只要上次/最靠前的 Antigravity 主窗口仍可见且未最小化即持续追踪（配合 Z 序遮挡检测实现常驻不消失且不穿模）。
    pub fn resolve_foreground_antigravity_geometry(
        antigravity_pids: &[u32],
        bar_hwnd: Option<isize>,
        tip_hwnd: Option<isize>,
        last_antigravity_hwnd: &mut Option<isize>,
    ) -> Option<TargetClientGeometry> {
        if antigravity_pids.is_empty() {
            *last_antigravity_hwnd = None;
            return None;
        }
        let fg = unsafe { GetForegroundWindow() };
        let bar_hwnd = bar_hwnd.filter(|&h| h != 0).map(|h| h as HWND);
        let tip_hwnd = tip_hwnd.filter(|&h| h != 0).map(|h| h as HWND);

        let (target_hwnd, is_foreground) = if !fg.is_null()
            && is_visible_unminimized_antigravity(fg, antigravity_pids)
        {
            *last_antigravity_hwnd = Some(fg as isize);
            (fg, true)
        } else if let Some(prev_raw) = *last_antigravity_hwnd {
            let prev = prev_raw as HWND;
            if is_visible_unminimized_antigravity(prev, antigravity_pids) {
                let fg_is_bar = !fg.is_null() && (Some(fg) == bar_hwnd || Some(fg) == tip_hwnd);
                (prev, fg_is_bar)
            } else {
                *last_antigravity_hwnd = None;
                let found = find_topmost_visible_antigravity_window(antigravity_pids)?;
                *last_antigravity_hwnd = Some(found as isize);
                (found, false)
            }
        } else {
            let found = find_topmost_visible_antigravity_window(antigravity_pids)?;
            *last_antigravity_hwnd = Some(found as isize);
            (found, false)
        };

        unsafe {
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
                is_foreground,
            })
        }
    }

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

    pub fn sample_top_bar_bg_rgb(
        _geom: TargetClientGeometry,
        _anchor: AnchorPlacement,
    ) -> Option<(u8, u8, u8)> {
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
    pub fn is_rect_occluded_by_higher_window(
        _target_hwnd: isize,
        _anchor: AnchorPlacement,
        _bar_hwnd: Option<isize>,
        _tip_hwnd: Option<isize>,
    ) -> bool {
        false
    }
    pub fn resolve_foreground_antigravity_geometry(
        _antigravity_pids: &[u32],
        _bar_hwnd: Option<isize>,
        _tip_hwnd: Option<isize>,
        _last_antigravity_hwnd: &mut Option<isize>,
    ) -> Option<TargetClientGeometry> {
        None
    }
    pub fn read_window_title(_hwnd: isize) -> Option<String> {
        None
    }
}

pub use win::{
    is_rect_occluded_by_higher_window, probe_top_bar_slot, read_window_title,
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

    fn paint_three_dots_at(
        buf: &mut [u8],
        strip_size: (usize, usize),
        x_start: usize,
        y_top: usize,
        rgb: (u8, u8, u8),
    ) {
        // 绘出 3 个纵向分离的圆点（模拟官方 ⋮ 图标，总高 12px，中心位于 y_top + 5.5）
        paint_rect(buf, strip_size, x_start..(x_start + 3), y_top..(y_top + 2), rgb);
        paint_rect(
            buf,
            strip_size,
            x_start..(x_start + 3),
            (y_top + 5)..(y_top + 7),
            rgb,
        );
        paint_rect(
            buf,
            strip_size,
            x_start..(x_start + 3),
            (y_top + 10)..(y_top + 12),
            rgb,
        );
    }

    fn paint_three_dots(
        buf: &mut [u8],
        strip_size: (usize, usize),
        x_start: usize,
        rgb: (u8, u8, u8),
    ) {
        // 默认绘在 30px 条带中轴（y=10..22 -> center_row=15.5 -> 顶栏逻辑中心 8+16=24.0 -> top_offset=12.0）
        paint_three_dots_at(buf, strip_size, x_start, 10, rgb);
    }

    #[test]
    fn anchor_rect_aligns_row1_across_100_125_150_dpi() {
        // 100% DPI (96), 客户区 1280×800 从 (100, 50) 起，悬浮窗 200×26，默认 top=11.5 -> 12px
        let p100 = compute_top_bar_anchor_rect(100, 50, 1280, 800, 96, 200.0, 26.0).unwrap();
        assert_eq!(p100.width, 200);
        assert_eq!(p100.height, 26);
        assert_eq!(p100.x, 100 + 1280 - 186 - 200);
        assert_eq!(p100.y, 50 + 12);

        // 125% DPI (120): 11.5 * 1.25 = 14.375 -> 14px
        let p125 = compute_top_bar_anchor_rect(0, 0, 1600, 1000, 120, 200.0, 26.0).unwrap();
        assert_eq!(p125.height, 33);
        assert_eq!(p125.y, 14);

        // 150% DPI (144): 11.5 * 1.5 = 17.25 -> 17px
        let p150 = compute_top_bar_anchor_rect(0, 0, 1920, 1200, 144, 200.0, 26.0).unwrap();
        assert_eq!(p150.width, 300);
        assert_eq!(p150.height, 39);
        assert_eq!(p150.x, 1920 - 279 - 300);
        assert_eq!(p150.y, 17);

        // 窄单胶囊（52px）保持原宽（下限为 44px）
        let p_narrow = compute_top_bar_anchor_rect_with_right_margin(
            0, 0, 1024, 600, 96, 52.0, 26.0, 186.0, 12.0,
        )
        .unwrap();
        assert_eq!(p_narrow.width, 52);
        assert_eq!(p_narrow.x, 1024 - 186 - 52);
    }

    #[test]
    fn anchor_rect_respects_dynamic_right_margin_and_top_offset() {
        let p = compute_top_bar_anchor_rect_with_right_margin(
            0, 0, 1280, 800, 96, 200.0, 26.0, 558.0, 11.5,
        )
        .unwrap();
        assert_eq!(p.x, 1280 - 558 - 200);
        assert_eq!(p.y, 12);
    }

    #[test]
    fn anchor_rect_hides_when_window_too_narrow_or_short() {
        assert!(compute_top_bar_anchor_rect(0, 0, 390, 600, 96, 200.0, 26.0).is_none());
        assert!(compute_top_bar_anchor_rect(0, 0, 1200, 48, 96, 200.0, 26.0).is_none());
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
            y: 12,
            width: 200,
            height: 26,
            scale_milli: 1000,
        };
        let (tx, ty, tw, th) = compute_tooltip_position(bar, 100.0, 80.0);
        assert_eq!((tx, ty, tw, th), (860, 44, 80, 26));
    }

    #[test]
    fn single_pane_row1_anchors_ten_px_left_of_three_dots_and_locks_vertical_center() {
        // 场景 1：单栏 44px 顶栏常规 6 图标 [⋮ 📄 ◫ — ❐ ×]（客户区 0..1024，条带 y=8..38）
        let bg = (250, 250, 250);
        let icon = (75, 75, 80);
        let strip_x = 8;
        let strip_w = 1008; // x = 8..1015
        let strip_h = 30;
        let mut buf = make_bgra_strip(strip_w, strip_h, bg);

        // 左侧面包屑 x = 16..140
        paint_rect(&mut buf, (strip_w, strip_h), 8..132, 10..20, icon);
        // 右侧 [⋮ 📄 ◫ — ❐ ×]，⋮ 位于 x = 840..842（y=10..22 -> 逻辑中心 24.0 -> top_offset=12.0）
        paint_three_dots(&mut buf, (strip_w, strip_h), 832, icon);
        paint_rect(&mut buf, (strip_w, strip_h), 852..862, 10..22, icon); // 📄
        paint_rect(&mut buf, (strip_w, strip_h), 878..888, 10..22, icon); // ◫
        paint_rect(&mut buf, (strip_w, strip_h), 914..924, 15..17, icon); // —
        paint_rect(&mut buf, (strip_w, strip_h), 960..970, 11..21, icon); // ❐
        paint_rect(&mut buf, (strip_w, strip_h), 1000..1008, 11..21, icon); // ×

        assert_eq!(detect_dominant_bg_rgb(&buf, strip_w, strip_h), Some(bg));

        let out1 = resolve_top_bar_slot_from_strip(
            &buf,
            strip_x,
            strip_w,
            strip_h,
            PROBE_STRIP_TOP_LOGICAL,
            0,
            1024,
            96,
            bg,
            None,
            None,
        );
        assert_eq!(
            out1,
            TopBarProbeOutcome::Slot {
                metrics: TopBarSlotMetrics {
                    right_margin_logical: 194.0,
                    available_width_logical: 679.0,
                    split_anchored: false,
                    top_offset_logical: 12.0,
                },
                bg_rgb: bg,
                collided: false,
            }
        );

        // 场景 2：单栏出现蓝色 Update 胶囊于 ⋮ 左侧（x = 748..820）
        let blue = (43, 117, 225);
        paint_rect(&mut buf, (strip_w, strip_h), 740..812, 8..24, blue);
        let out2 = resolve_top_bar_slot_from_strip(
            &buf,
            strip_x,
            strip_w,
            strip_h,
            PROBE_STRIP_TOP_LOGICAL,
            0,
            1024,
            96,
            bg,
            None,
            None,
        );
        assert_eq!(
            out2,
            TopBarProbeOutcome::Slot {
                metrics: TopBarSlotMetrics {
                    right_margin_logical: 286.0,
                    available_width_logical: 587.0,
                    split_anchored: false,
                    top_offset_logical: 12.0,
                },
                bg_rgb: bg,
                collided: false,
            }
        );

        // 场景 3：验证较矮顶栏（⋮ 位于 y_top=4..16，逻辑中心 18.0）时动态锁定 top_offset = 6.0
        let mut buf_compact = make_bgra_strip(strip_w, strip_h, bg);
        paint_rect(&mut buf_compact, (strip_w, strip_h), 8..132, 4..14, icon);
        paint_three_dots_at(&mut buf_compact, (strip_w, strip_h), 832, 4, icon);
        paint_rect(&mut buf_compact, (strip_w, strip_h), 852..862, 4..16, icon);
        let out3 = resolve_top_bar_slot_from_strip(
            &buf_compact,
            strip_x,
            strip_w,
            strip_h,
            PROBE_STRIP_TOP_LOGICAL,
            0,
            1024,
            96,
            bg,
            None,
            None,
        );
        match out3 {
            TopBarProbeOutcome::Slot { metrics, .. } => {
                assert_eq!(metrics.top_offset_logical, 6.0);
            }
            _ => panic!("expected Slot"),
        }
    }

    #[test]
    fn aux_right_pane_and_left_sidebar_anchors_left_of_middle_three_dots() {
        // 还原真实 4 集群布局：[左侧栏 A ◧ ← → 🔍] + [面包屑 AgyKit/1.3] + [中部 ⋮ 📄] + [最右 ⛶ ◨ — ❐ ×]
        let bg = (250, 250, 250);
        let icon = (75, 75, 80);
        let strip_x = 8;
        let strip_w = 1008; // x = 8..1015, client_width = 1024
        let strip_h = 30;
        let mut buf = make_bgra_strip(strip_w, strip_h, bg);

        paint_rect(&mut buf, (strip_w, strip_h), 2..98, 10..22, icon);
        paint_rect(&mut buf, (strip_w, strip_h), 160..208, 10..20, icon);
        paint_three_dots(&mut buf, (strip_w, strip_h), 468, icon);
        paint_rect(&mut buf, (strip_w, strip_h), 485..493, 10..22, icon);
        paint_rect(&mut buf, (strip_w, strip_h), 920..1006, 10..22, icon);

        let out = resolve_top_bar_slot_from_strip(
            &buf,
            strip_x,
            strip_w,
            strip_h,
            PROBE_STRIP_TOP_LOGICAL,
            0,
            1024,
            96,
            bg,
            None,
            None,
        );
        assert_eq!(
            out,
            TopBarProbeOutcome::Slot {
                metrics: TopBarSlotMetrics {
                    right_margin_logical: 558.0,
                    available_width_logical: 239.0,
                    split_anchored: true,
                    top_offset_logical: 12.0,
                },
                bg_rgb: bg,
                collided: false,
            }
        );
    }

    #[test]
    fn closing_right_pane_triggers_unobstructed_reprobe() {
        let bg = (250, 250, 250);
        let icon = (75, 75, 80);
        let strip_x = 8;
        let strip_w = 1008;
        let strip_h = 30;
        let mut buf = make_bgra_strip(strip_w, strip_h, bg);

        paint_rect(&mut buf, (strip_w, strip_h), 8..132, 10..20, icon);
        paint_three_dots(&mut buf, (strip_w, strip_h), 832, icon);
        paint_rect(&mut buf, (strip_w, strip_h), 852..862, 10..22, icon);
        paint_rect(&mut buf, (strip_w, strip_h), 960..1006, 10..22, icon);

        let prev = TopBarSlotMetrics {
            right_margin_logical: 558.0,
            available_width_logical: 239.0,
            split_anchored: true,
            top_offset_logical: 12.0,
        };
        let out = resolve_top_bar_slot_from_strip(
            &buf,
            strip_x,
            strip_w,
            strip_h,
            PROBE_STRIP_TOP_LOGICAL,
            0,
            1024,
            96,
            bg,
            Some((236, 466)),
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
        let strip_w = 1008;
        let strip_h = 30;

        let mut buf = make_bgra_strip(strip_w, strip_h, bg);
        paint_rect(&mut buf, (strip_w, strip_h), 8..180, 10..20, icon);
        paint_rect(&mut buf, (strip_w, strip_h), 824..888, 8..24, blue);
        paint_three_dots(&mut buf, (strip_w, strip_h), 902, icon);
        paint_rect(&mut buf, (strip_w, strip_h), 920..930, 10..22, icon);
        paint_rect(&mut buf, (strip_w, strip_h), 955..1006, 10..22, icon);

        let out = resolve_top_bar_slot_from_strip(
            &buf,
            strip_x,
            strip_w,
            strip_h,
            PROBE_STRIP_TOP_LOGICAL,
            0,
            1024,
            96,
            bg,
            Some((600, 830)),
            Some(TopBarSlotMetrics {
                right_margin_logical: 194.0,
                available_width_logical: 600.0,
                split_anchored: false,
                top_offset_logical: 12.0,
            }),
        );
        match out {
            TopBarProbeOutcome::Slot {
                metrics, collided, ..
            } => {
                assert!(collided);
                assert_eq!(metrics.right_margin_logical, 242.0);
            }
            _ => panic!("expected Slot with collision"),
        }
    }

    #[test]
    fn opening_right_pane_while_bar_visible_on_right_jumps_directly_in_one_frame() {
        let bg = (250, 250, 250);
        let icon = (75, 75, 80);
        let strip_x = 8;
        let strip_w = 1008;
        let strip_h = 30;
        let mut buf = make_bgra_strip(strip_w, strip_h, bg);

        paint_rect(&mut buf, (strip_w, strip_h), 160..208, 10..20, icon);
        paint_three_dots(&mut buf, (strip_w, strip_h), 468, icon);
        paint_rect(&mut buf, (strip_w, strip_h), 485..493, 10..22, icon);
        paint_rect(&mut buf, (strip_w, strip_h), 920..1006, 10..22, icon);

        let out = resolve_top_bar_slot_from_strip(
            &buf,
            strip_x,
            strip_w,
            strip_h,
            PROBE_STRIP_TOP_LOGICAL,
            0,
            1024,
            96,
            bg,
            Some((600, 830)),
            Some(TopBarSlotMetrics {
                right_margin_logical: 194.0,
                available_width_logical: 600.0,
                split_anchored: false,
                top_offset_logical: 12.0,
            }),
        );
        match out {
            TopBarProbeOutcome::Slot {
                metrics, collided, ..
            } => {
                assert!(metrics.split_anchored);
                assert!(!collided);
                assert_eq!(metrics.right_margin_logical, 558.0);
            }
            _ => panic!("expected direct split jump Slot"),
        }
    }

    #[test]
    fn select_compact_level_downgrades_immediately_and_upgrades_with_hysteresis() {
        let tiers = [202.0, 168.0, 96.0, 52.0];
        assert_eq!(select_compact_level(210.0, 0, tiers), Some((0, 202.0)));
        assert_eq!(select_compact_level(180.0, 0, tiers), Some((1, 168.0)));
        assert_eq!(select_compact_level(120.0, 1, tiers), Some((2, 96.0)));
        assert_eq!(select_compact_level(60.0, 2, tiers), Some((3, 52.0)));
        assert_eq!(select_compact_level(40.0, 3, tiers), None);
        assert_eq!(select_compact_level(208.0, 1, tiers), Some((1, 168.0)));
        assert_eq!(select_compact_level(214.0, 1, tiers), Some((0, 202.0)));
    }

    #[test]
    fn rects_overlap_detects_intersection_and_ignores_touching_edges() {
        let bar = (800, 12, 1020, 38);
        assert!(rects_overlap((750, 0, 900, 500), bar));
        assert!(rects_overlap((900, 20, 1200, 400), bar));
        // 居中打开的主窗口（y 从 140 开始）完全不遮挡顶栏 y=12..38
        assert!(!rects_overlap((400, 140, 1200, 760), bar));
        // 紧贴边界不构成重叠
        assert!(!rects_overlap((800, 38, 1020, 400), bar));
        assert!(!rects_overlap((1020, 0, 1300, 100), bar));
    }

    #[test]
    fn detect_dominant_bg_rgb_keeps_exact_mode_without_averaging_drift() {
        let strip_w = 100usize;
        let strip_h = 30usize;
        let true_bg = (250u8, 250u8, 250u8);
        let mut buf = make_bgra_strip(strip_w, strip_h, true_bg);
        // 在上中行混入 20% 相邻 2 色阶抗锯齿噪点，并在最底行填涂异色模拟下方卡片阴影
        paint_rect(&mut buf, (strip_w, strip_h), 0..20, 0..strip_h, (248, 248, 248));
        paint_rect(
            &mut buf,
            (strip_w, strip_h),
            0..strip_w,
            (strip_h - 1)..strip_h,
            (236, 236, 236),
        );
        assert_eq!(detect_dominant_bg_rgb(&buf, strip_w, strip_h), Some(true_bg));
    }

    #[test]
    fn separated_or_low_contrast_update_pill_never_gets_skipped_or_occluded() {
        let strip_x = 8;
        let strip_w = 1008; // x = 8..=1015, client_width = 1024
        let strip_h = 30;

        // 场景 A：浅色顶栏 + 低对比度更新胶囊（色差 14）且与 ⋮ 间距 60px（> 42px 拆为独立集群）
        let light_bg = (250, 250, 250);
        let low_contrast_pill = (236, 236, 236); // 色差 14
        let light_icon = (75, 75, 80);
        let mut buf_a = make_bgra_strip(strip_w, strip_h, light_bg);
        paint_rect(&mut buf_a, (strip_w, strip_h), 8..132, 10..20, light_icon); // x = 16..=139
        // 更新胶囊 col = 720..800 -> x = 728..=807（左缘 728）
        paint_rect(
            &mut buf_a,
            (strip_w, strip_h),
            720..800,
            6..24,
            low_contrast_pill,
        );
        // ⋮ 位于 col = 860 -> x = 868..=870（与更新胶囊间距 868 - 807 - 1 = 60px）
        paint_three_dots(&mut buf_a, (strip_w, strip_h), 860, light_icon);
        paint_rect(&mut buf_a, (strip_w, strip_h), 880..890, 10..22, light_icon);
        paint_rect(&mut buf_a, (strip_w, strip_h), 920..1006, 10..22, light_icon);

        let out_a = resolve_top_bar_slot_from_strip(
            &buf_a,
            strip_x,
            strip_w,
            strip_h,
            PROBE_STRIP_TOP_LOGICAL,
            0,
            1024,
            96,
            light_bg,
            None,
            None,
        );
        match out_a {
            TopBarProbeOutcome::Slot { metrics, .. } => {
                // 浮窗右缘目标 = 728 - 10 = 718 -> right_margin = 1024 - 718 = 306
                assert_eq!(metrics.right_margin_logical, 306.0);
                assert!(!metrics.split_anchored);
                let anchor = compute_top_bar_anchor_rect_with_right_margin(
                    0,
                    0,
                    1024,
                    800,
                    96,
                    200.0,
                    FLOATING_BAR_HEIGHT_LOGICAL,
                    metrics.right_margin_logical,
                    metrics.top_offset_logical,
                )
                .unwrap();
                assert_eq!(anchor.x + anchor.width, 728 - 10);
                assert!(!rects_overlap(
                    (anchor.x, anchor.y, anchor.x + anchor.width, anchor.y + anchor.height),
                    (728, 8, 808, 38),
                ));
            }
            _ => panic!("expected Slot for separated update pill with three dots"),
        }

        // 场景 B：暗色顶栏无 ⋮，仅低对比度更新胶囊（色差 14）与右侧 [— ❐ ×] 间距 58px
        let dark_bg = (24, 24, 27);
        let dark_pill = (38, 38, 41); // 色差 14
        let dark_icon = (190, 190, 196);
        let mut buf_b = make_bgra_strip(strip_w, strip_h, dark_bg);
        paint_rect(&mut buf_b, (strip_w, strip_h), 8..132, 10..20, dark_icon);
        // 更新胶囊 col = 740..816 -> x = 748..=823（左缘 748）
        paint_rect(&mut buf_b, (strip_w, strip_h), 740..816, 6..24, dark_pill);
        // [— ❐ ×] 从 col = 874 -> x = 882 开始（与更新胶囊间距 882 - 823 - 1 = 58px）
        paint_rect(&mut buf_b, (strip_w, strip_h), 874..884, 14..16, dark_icon);
        paint_rect(&mut buf_b, (strip_w, strip_h), 920..930, 10..20, dark_icon);
        paint_rect(&mut buf_b, (strip_w, strip_h), 966..976, 10..20, dark_icon);

        let out_b = resolve_top_bar_slot_from_strip(
            &buf_b,
            strip_x,
            strip_w,
            strip_h,
            PROBE_STRIP_TOP_LOGICAL,
            0,
            1024,
            96,
            dark_bg,
            None,
            None,
        );
        match out_b {
            TopBarProbeOutcome::Slot { metrics, .. } => {
                // 浮窗右缘目标 = 748 - 10 = 738 -> right_margin = 1024 - 738 = 286
                assert_eq!(metrics.right_margin_logical, 286.0);
                assert!(!metrics.split_anchored);
                let anchor = compute_top_bar_anchor_rect_with_right_margin(
                    0,
                    0,
                    1024,
                    800,
                    96,
                    200.0,
                    FLOATING_BAR_HEIGHT_LOGICAL,
                    metrics.right_margin_logical,
                    metrics.top_offset_logical,
                )
                .unwrap();
                assert_eq!(anchor.x + anchor.width, 748 - 10);
                assert!(!rects_overlap(
                    (anchor.x, anchor.y, anchor.x + anchor.width, anchor.y + anchor.height),
                    (748, 8, 824, 38),
                ));
            }
            _ => panic!("expected Slot for separated update pill without three dots"),
        }
    }
}
