//! 主窗口控制器（按需创建/销毁窗口、防 RefCell 重入、防拖拽打断、Slint 视图映射与全量交互回调）

use crate::events::AppEvent;
use crate::models::Account;
use crate::modules::antigravity_capsule::{
    self, CapsuleRuntimeStatus, FloatingBarSnapshot,
};
use crate::modules::config::{self, UserConfig};
use crate::modules::token_usage::UsageRange;
use crate::modules::{agy_command, logger};
use crate::platform::{floating_bar, tray::TrayController, window_state};
use crate::service;
use crate::ui::presenter::{
    self, AccountCardView, QuotaSlotView, UsageAccountGroupView, UsageOverviewView,
};
use slint::{CloseRequestResponse, ComponentHandle, Model, ModelRc, SharedString, Timer, TimerMode, VecModel};
use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};

slint::include_modules!();

thread_local! {
    static MAIN_CONTROLLER: RefCell<Option<Rc<RefCell<AppController>>>> = const { RefCell::new(None) };
}

/// 将任意后台回调安全切回 Slint 主线程并访问控制器实例（无需跨线程传递 Rc）
fn on_ui_thread<F>(f: F)
where
    F: FnOnce(&Rc<RefCell<AppController>>) + Send + 'static,
{
    let _ = slint::invoke_from_event_loop(move || {
        let ctrl = MAIN_CONTROLLER.with(|slot| slot.borrow().as_ref().cloned());
        if let Some(rc) = ctrl {
            f(&rc);
        }
    });
}

/// 响应式网格列数计算（1~4 列，与窗口逻辑宽度平滑联动）
pub fn compute_responsive_grid_cols(width_px: f64) -> usize {
    if !width_px.is_finite() || width_px <= 0.0 {
        return 4;
    }
    if width_px < 520.0 {
        1
    } else if width_px < 760.0 {
        2
    } else if width_px < 980.0 {
        3
    } else {
        4
    }
}

/// 1~4 列网格中根据源卡片索引与拖动步长 `(delta_col, delta_row)` 精准计算目标卡片索引
pub fn compute_grid_drag_target_index(
    source_idx: usize,
    total: usize,
    cols: usize,
    delta_col: i32,
    delta_row: i32,
) -> Option<usize> {
    if total == 0 || cols == 0 || source_idx >= total {
        return None;
    }
    let rows = total.div_ceil(cols);
    let src_row = (source_idx / cols) as i32;
    let src_col = (source_idx % cols) as i32;
    let dst_row = (src_row + delta_row).clamp(0, rows as i32 - 1) as usize;
    let dst_col = (src_col + delta_col).clamp(0, cols as i32 - 1) as usize;
    let candidate = (dst_row * cols + dst_col).min(total - 1);
    (candidate != source_idx).then_some(candidate)
}

/// 精准截取版本号前两段 `major.minor`（对 `1.0`、`1.0.0`、`1.0.0-beta.1` 均返回 `"1.0"`）
pub fn format_short_version(full: &str) -> String {
    let core = full.split('-').next().unwrap_or(full).trim();
    let mut parts = core.split('.');
    match (parts.next(), parts.next()) {
        (Some(major), Some(minor)) if !major.is_empty() && !minor.is_empty() => {
            format!("{}.{}", major, minor)
        }
        _ => core.to_string(),
    }
}

/// 当前对话大模型上下文缓存（Prompt Cache）安全倒计时窗口（5 分钟 = 300 秒）
const PROMPT_CACHE_TTL_SECS: u64 = 300;
/// 缓存临期胶囊背景色预警阈值（最后 1 分钟 = 60 秒）
const PROMPT_CACHE_WARN_SECS: u64 = 60;

fn current_unix_epoch_sec() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// 纯函数：根据当前对话最近一次有效模型回复时间戳与当前秒级时间，计算缓存倒计时文案与临期背景预警态
pub fn compute_cache_countdown_display(
    cache_updated_epoch_sec: Option<u64>,
    now_epoch_sec: u64,
) -> (String, bool) {
    let Some(ts) = cache_updated_epoch_sec.filter(|&t| t > 0) else {
        return ("--".to_string(), false);
    };
    let elapsed = now_epoch_sec.saturating_sub(ts);
    if elapsed >= PROMPT_CACHE_TTL_SECS {
        return ("已过期".to_string(), false);
    }
    let rem = PROMPT_CACHE_TTL_SECS - elapsed;
    let mins = rem / 60;
    let secs = rem % 60;
    (format!("{}:{:02}", mins, secs), rem <= PROMPT_CACHE_WARN_SECS)
}

/// 计算系统托盘的实际可见状态（方案 A：动态联动防失联）
/// - 未开启「隐藏托盘」时始终可见；
/// - 开启「隐藏托盘」后，仅当 Antigravity 运行中或正处于切号/原生登录重启过渡期时隐藏；
/// - 当 Antigravity 真正退出时自动显现托盘图标，避免用户失去呼出控制面板或退出 AgyKit 的入口。
pub fn compute_effective_tray_visible(
    hide_tray_setting: bool,
    antigravity_running: bool,
    switch_or_login_busy: bool,
) -> bool {
    if !hide_tray_setting {
        return true;
    }
    !antigravity_running && !switch_or_login_busy
}

/// 剥离 UI 列表不需要的大字段（三端黑盒快照与明文 token），切号与导出均按需实时读盘
fn strip_heavy_fields_for_ui(mut accounts: Vec<Account>) -> Vec<Account> {
    for acc in &mut accounts {
        acc.auth_snapshot = None;
        acc.token.access_token.clear();
        acc.token.id_token = None;
    }
    accounts
}

pub struct AppController {
    window: Option<AppWindow>,
    window_generation: u64,
    geometry_timer: Option<Timer>,
    countdown_timer: Option<Timer>,
    // 顶栏 6 项原生跟随悬浮窗与悬停气泡
    floating_bar: Option<FloatingBarWindow>,
    floating_tooltip: Option<FloatingTooltipWindow>,
    floating_bar_styled: bool,
    floating_tooltip_styled: bool,
    floating_bar_visible: bool,
    floating_bar_last_anchor: Option<floating_bar::AnchorPlacement>,
    floating_bar_sampled_bg: Option<(u8, u8, u8)>,
    floating_bar_target_hwnd: Option<isize>,
    floating_bar_slot: Option<floating_bar::TopBarSlotMetrics>,
    floating_bar_compact_level: u8,
    floating_bar_shrink_ticks: u8,
    floating_bar_probe_tick: u8,
    floating_bar_probing_fast: bool,
    floating_bar_snapshot: FloatingBarSnapshot,
    floating_bar_last_cache_render: (String, bool),
    floating_bar_hover: Option<(String, f32)>,
    floating_bar_timer: Option<Timer>,
    cached_antigravity_pids: Vec<u32>,
    last_pid_refresh: Instant,
    pid_refresh_in_flight: bool,
    tray: Option<TrayController>,
    tray_effectively_visible: bool,
    accounts: Vec<Account>,
    current_account_id: Option<String>,
    /// 上一次真正提交到 Slint `account_rows` 的卡片视图缓存，避免无变化或拖拽中误重建列表
    last_rendered_cards: Vec<AccountCardView>,
    /// 复用 Slint 行/管理列表模型，增量 `set_row_data` 更新并在关窗时清空释放内存
    account_rows_model: Rc<VecModel<AccountRowData>>,
    managed_accounts_model: Rc<VecModel<ManagedAccountItem>>,
    // 主窗口双标签页与 Token 用量统计视图模型（仅位于统计页时填充，切走或关窗即清空）
    active_tab: i32,
    usage_range: UsageRange,
    usage_refreshing: bool,
    usage_overview: UsageOverviewView,
    last_rendered_usage_groups: Vec<UsageAccountGroupView>,
    usage_collapsed_overrides: std::collections::HashMap<String, bool>,
    usage_last_current_id: Option<String>,
    usage_account_groups_model: Rc<VecModel<UsageAccountGroupItem>>,
    grid_cols: usize,
    last_rendered_grid_cols: usize,
    settings: UserConfig,
    capsule_status: CapsuleRuntimeStatus,
    initial_load_error: Option<String>,
    launching_client: bool,
    refreshing_quota: bool,
    saving_settings: bool,
    testing_telegram: bool,
    switching_account_id: Option<String>,
    toast_seq: u64,
    toast_visible: bool,
    toast_kind: ToastKind,
    toast_text: String,
    // 账号管理弹窗与原生客户端登录捕获态
    show_account_manager_modal: bool,
    native_login_pending: bool,
    adding_account: bool,
    // 设置弹窗态
    show_settings_modal: bool,
    // 窗口最大化图标态
    is_maximized: bool,
}

impl AppController {
    pub fn new(tray: Option<TrayController>, initial_tray_visible: bool) -> Rc<RefCell<Self>> {
        let settings = service::get_app_settings();
        let capsule_status = service::get_capsule_status_sync();
        let floating_bar_snapshot = antigravity_capsule::get_latest_floating_bar_snapshot();
        let (accounts, initial_load_error) = match service::list_accounts_sync() {
            Ok(list) => (strip_heavy_fields_for_ui(list), None),
            Err(err) => {
                logger::log_error(&format!("[UI] 启动读取账号列表失败（熔断保护）: {}", err));
                (Vec::new(), Some(err))
            }
        };
        let current_account_id = service::get_current_account_id_sync().ok().flatten();

        let saved_win_state = window_state::load_main_window_state().unwrap_or_default();
        let initial_grid_cols = compute_responsive_grid_cols(saved_win_state.width);

        Rc::new(RefCell::new(Self {
            window: None,
            window_generation: 0,
            geometry_timer: None,
            countdown_timer: None,
            floating_bar: None,
            floating_tooltip: None,
            floating_bar_styled: false,
            floating_tooltip_styled: false,
            floating_bar_visible: false,
            floating_bar_last_anchor: None,
            floating_bar_sampled_bg: None,
            floating_bar_target_hwnd: None,
            floating_bar_slot: None,
            floating_bar_compact_level: 0,
            floating_bar_shrink_ticks: 0,
            floating_bar_probe_tick: 0,
            floating_bar_probing_fast: false,
            floating_bar_snapshot,
            floating_bar_last_cache_render: (String::new(), false),
            floating_bar_hover: None,
            floating_bar_timer: None,
            cached_antigravity_pids: Vec::new(),
            last_pid_refresh: Instant::now() - Duration::from_secs(10),
            pid_refresh_in_flight: false,
            tray,
            tray_effectively_visible: initial_tray_visible,
            accounts,
            current_account_id: current_account_id.clone(),
            last_rendered_cards: Vec::new(),
            account_rows_model: Rc::new(VecModel::default()),
            managed_accounts_model: Rc::new(VecModel::default()),
            active_tab: 0,
            usage_range: UsageRange::Today,
            usage_refreshing: false,
            usage_overview: UsageOverviewView {
                actual_compact: "0".to_string(),
                actual_exact: "0".to_string(),
                calls_text: "正在扫描本地会话...".to_string(),
                uncached_text: "0".to_string(),
                cached_text: "0".to_string(),
                think_text: "0".to_string(),
                out_text: "0".to_string(),
                cache_hit_text: "--".to_string(),
                total_with_cache_text: "0".to_string(),
                sync_status_text: "等待后台同步".to_string(),
                ..UsageOverviewView::default()
            },
            last_rendered_usage_groups: Vec::new(),
            usage_collapsed_overrides: std::collections::HashMap::new(),
            usage_last_current_id: current_account_id,
            usage_account_groups_model: Rc::new(VecModel::default()),
            grid_cols: initial_grid_cols,
            last_rendered_grid_cols: 0,
            settings,
            capsule_status,
            initial_load_error,
            launching_client: false,
            refreshing_quota: false,
            saving_settings: false,
            testing_telegram: false,
            switching_account_id: None,
            toast_seq: 0,
            toast_visible: false,
            toast_kind: ToastKind::Info,
            toast_text: String::new(),
            show_account_manager_modal: false,
            native_login_pending: false,
            adding_account: false,
            show_settings_modal: false,
            is_maximized: saved_win_state.maximized,
        }))
    }

    pub fn set_tray_visible(&self, visible: bool) -> Result<(), String> {
        if let Some(ref tray) = self.tray {
            tray.set_visible(visible)?;
        }
        Ok(())
    }

    fn reconcile_tray_visibility(&mut self) -> Result<(), String> {
        let switch_or_login_busy =
            crate::modules::account::ANTIGRAVITY_SWITCH_GATE.available_permits() == 0
                || service::is_native_login_capture_active();
        let desired = compute_effective_tray_visible(
            self.settings.hide_tray,
            self.capsule_status.antigravity_running,
            switch_or_login_busy,
        );
        if desired != self.tray_effectively_visible {
            self.set_tray_visible(desired)?;
            self.tray_effectively_visible = desired;
            logger::log_info(&format!(
                "[Tray] 动态同步托盘可见态: visible={} (hide_tray={}, client_running={}, busy={})",
                desired, self.settings.hide_tray, self.capsule_status.antigravity_running, switch_or_login_busy
            ));
        }
        Ok(())
    }

    fn resolve_dark_theme(&self) -> bool {
        match self.settings.theme.as_str() {
            "dark" => true,
            "light" => false,
            _ => window_state::detect_system_dark_mode(),
        }
    }

    fn resolve_floating_bar_theme(&self) -> ((u8, u8, u8), bool) {
        match self.floating_bar_sampled_bg {
            Some((r, g, b)) => ((r, g, b), floating_bar::is_rgb_dark(r, g, b)),
            None => {
                let dark = self.resolve_dark_theme();
                let rgb = if dark { (0x12, 0x12, 0x14) } else { (0xFA, 0xFA, 0xFA) };
                (rgb, dark)
            }
        }
    }

    fn refresh_floating_bar_cache_countdown_if_needed(&mut self) {
        let Some(ref bar) = self.floating_bar else {
            return;
        };
        let next = compute_cache_countdown_display(
            self.floating_bar_snapshot.cache_updated_epoch_sec,
            current_unix_epoch_sec(),
        );
        if next != self.floating_bar_last_cache_render {
            bar.set_cache_countdown_text(SharedString::from(next.0.as_str()));
            bar.set_cache_expiring(next.1);
            self.floating_bar_last_cache_render = next;
        }
    }

    fn sync_floating_bar_data(&mut self) {
        let (bar_rgb, is_dark) = self.resolve_floating_bar_theme();
        let next_cache = compute_cache_countdown_display(
            self.floating_bar_snapshot.cache_updated_epoch_sec,
            current_unix_epoch_sec(),
        );
        if let Some(ref bar) = self.floating_bar {
            bar.set_dark_mode(is_dark);
            bar.set_bar_bg(slint::Color::from_rgb_u8(bar_rgb.0, bar_rgb.1, bar_rgb.2));
            bar.set_compact_count_text(SharedString::from(
                self.floating_bar_snapshot.compact_count.to_string(),
            ));
            let ctx = if self.floating_bar_snapshot.context_pct_text.trim().is_empty() {
                "--%"
            } else {
                self.floating_bar_snapshot.context_pct_text.as_str()
            };
            bar.set_context_pct_text(SharedString::from(ctx));
            bar.set_cache_countdown_text(SharedString::from(next_cache.0.as_str()));
            bar.set_cache_expiring(next_cache.1);
            let tps = if self.floating_bar_snapshot.tps_text.trim().is_empty() {
                "-- tok/s"
            } else {
                self.floating_bar_snapshot.tps_text.as_str()
            };
            bar.set_tps_text(SharedString::from(tps));
            let short_name = self.floating_bar_snapshot.account_short_name.trim();
            let label = self.floating_bar_snapshot.account_label.trim();
            let account_display = if short_name.is_empty() || short_name == "--" {
                "--".to_string()
            } else if label.is_empty() {
                short_name.to_string()
            } else {
                format!("{} {}", short_name, label)
            };
            bar.set_account_display_text(SharedString::from(account_display));
            self.floating_bar_last_cache_render = next_cache;
        }
        if let Some(ref tip) = self.floating_tooltip {
            tip.set_dark_mode(is_dark);
            floating_bar::apply_tooltip_dwm_style(tip.window(), is_dark);
        }
    }

    fn hide_floating_tooltip(&mut self) {
        self.floating_bar_hover = None;
        if let Some(ref tip) = self.floating_tooltip {
            floating_bar::hide_without_activate(tip.window());
        }
    }

    fn hide_floating_bar_only(&mut self) {
        self.hide_floating_tooltip();
        if self.floating_bar_visible {
            if let Some(ref bar) = self.floating_bar {
                floating_bar::hide_without_activate(bar.window());
            }
            self.floating_bar_visible = false;
            self.floating_bar_last_anchor = None;
        }
        self.floating_bar_slot = None;
        self.floating_bar_shrink_ticks = 0;
        self.floating_bar_probe_tick = 0;
        self.floating_bar_probing_fast = false;
    }

    fn take_floating_windows_for_drop(&mut self) -> (Option<FloatingBarWindow>, Option<FloatingTooltipWindow>) {
        self.floating_bar_visible = false;
        self.floating_bar_styled = false;
        self.floating_tooltip_styled = false;
        self.floating_bar_last_anchor = None;
        self.floating_bar_sampled_bg = None;
        self.floating_bar_target_hwnd = None;
        self.floating_bar_slot = None;
        self.floating_bar_compact_level = 0;
        self.floating_bar_shrink_ticks = 0;
        self.floating_bar_probe_tick = 0;
        self.floating_bar_probing_fast = false;
        self.floating_bar_last_cache_render = (String::new(), false);
        self.floating_bar_hover = None;
        (self.floating_bar.take(), self.floating_tooltip.take())
    }

    fn refresh_antigravity_pids_if_needed(ctrl: &Rc<RefCell<Self>>, force: bool) {
        let should_spawn = {
            let mut st = ctrl.borrow_mut();
            if st.pid_refresh_in_flight {
                false
            } else if force || st.last_pid_refresh.elapsed() >= Duration::from_millis(1500) {
                st.pid_refresh_in_flight = true;
                st.last_pid_refresh = Instant::now();
                true
            } else {
                false
            }
        };
        if !should_spawn {
            return;
        }
        service::spawn(async {
            let pids = tokio::task::spawn_blocking(
                crate::modules::process::collect_antigravity_main_pids,
            )
            .await
            .unwrap_or_default();
            on_ui_thread(move |rc| {
                let mut st = rc.borrow_mut();
                st.pid_refresh_in_flight = false;
                st.cached_antigravity_pids = pids;
            });
        });
    }

    fn update_floating_tooltip(ctrl: &Rc<RefCell<Self>>, text: String, anchor_center_x: f32) {
        if text.trim().is_empty() {
            ctrl.borrow_mut().hide_floating_tooltip();
            return;
        }

        let (anchor, is_dark, existing_tip) = {
            let mut st = ctrl.borrow_mut();
            if !st.floating_bar_visible {
                st.hide_floating_tooltip();
                return;
            }
            let Some(anchor) = st.floating_bar_last_anchor else {
                return;
            };
            st.floating_bar_hover = Some((text.clone(), anchor_center_x));
            let (_, is_dark) = st.resolve_floating_bar_theme();
            (
                anchor,
                is_dark,
                st.floating_tooltip.as_ref().map(|t| t.clone_strong()),
            )
        };

        let tip = match existing_tip {
            Some(t) => t,
            None => match FloatingTooltipWindow::new() {
                Ok(t) => {
                    ctrl.borrow_mut().floating_tooltip = Some(t.clone_strong());
                    ctrl.borrow_mut().floating_tooltip_styled = false;
                    t
                }
                Err(err) => {
                    logger::log_warn(&format!("[FloatingBar] 创建悬停提示气泡失败: {}", err));
                    return;
                }
            },
        };

        tip.set_dark_mode(is_dark);
        tip.set_tip_text(SharedString::from(text.as_str()));
        let tip_w = (tip.get_content_width_px() as f64).max(54.0);
        let (tx, ty, tw, th) =
            floating_bar::compute_tooltip_position(anchor, anchor_center_x as f64, tip_w);

        let _ = tip.show();
        let need_style = !ctrl.borrow().floating_tooltip_styled;
        if need_style && floating_bar::configure_floating_tooltip(tip.window()) {
            ctrl.borrow_mut().floating_tooltip_styled = true;
        }
        floating_bar::apply_tooltip_dwm_style(tip.window(), is_dark);
        floating_bar::place_topmost_no_activate(tip.window(), tx, ty, tw, th);
    }

    fn sync_floating_bar_tick(ctrl: &Rc<RefCell<Self>>) {
        let enabled = ctrl.borrow().settings.capsule_enabled;
        if !enabled {
            let (bar, tip) = {
                let mut st = ctrl.borrow_mut();
                st.floating_bar_timer = None;
                st.take_floating_windows_for_drop()
            };
            if let Some(t) = tip {
                let _ = t.hide();
                drop(t);
            }
            if let Some(b) = bar {
                let _ = b.hide();
                drop(b);
            }
            return;
        }

        Self::refresh_antigravity_pids_if_needed(ctrl, false);

        // 读取当前 PID 列表、悬浮窗句柄与动态槽位状态
        let (
            pids,
            existing_bar,
            existing_tip,
            prev_target_hwnd,
            is_visible,
            last_anchor,
            sampled_bg,
            prev_slot,
            prev_compact_level,
            probing_fast,
            probe_tick,
        ) = {
            let st = ctrl.borrow();
            let bar = st.floating_bar.as_ref().map(|b| b.clone_strong());
            let tip = st.floating_tooltip.as_ref().map(|t| t.clone_strong());
            (
                st.cached_antigravity_pids.clone(),
                bar,
                tip,
                st.floating_bar_target_hwnd,
                st.floating_bar_visible,
                st.floating_bar_last_anchor,
                st.floating_bar_sampled_bg,
                st.floating_bar_slot,
                st.floating_bar_compact_level,
                st.floating_bar_probing_fast,
                st.floating_bar_probe_tick,
            )
        };

        let mut last_target_hwnd = prev_target_hwnd;
        let geom_opt = floating_bar::resolve_foreground_antigravity_geometry(
            &pids,
            existing_bar.as_ref().map(|b| b.window()),
            existing_tip.as_ref().map(|t| t.window()),
            &mut last_target_hwnd,
        );
        ctrl.borrow_mut().floating_bar_target_hwnd = last_target_hwnd;

        let Some(geom) = geom_opt else {
            ctrl.borrow_mut().hide_floating_bar_only();
            return;
        };

        // 切换目标 Antigravity 窗口时重置动态槽位与紧凑等级，并在首次显示前执行无遮挡全宽探测
        let hwnd_changed = prev_target_hwnd != Some(geom.hwnd);
        let (mut effective_slot, cur_compact_level) = if hwnd_changed {
            let mut st = ctrl.borrow_mut();
            st.floating_bar_slot = None;
            st.floating_bar_compact_level = 0;
            st.floating_bar_shrink_ticks = 0;
            st.floating_bar_probe_tick = 0;
            st.floating_bar_probing_fast = false;
            (None, 0u8)
        } else {
            (prev_slot, prev_compact_level)
        };

        let should_probe =
            !is_visible || hwnd_changed || probing_fast || probe_tick.is_multiple_of(2);
        ctrl.borrow_mut().floating_bar_probe_tick = probe_tick.wrapping_add(1);

        if should_probe {
            let visible_bar_span = if is_visible && !hwnd_changed {
                last_anchor.map(|a| (a.x, a.x + a.width))
            } else {
                None
            };
            if let Some(outcome) = floating_bar::probe_top_bar_slot(
                geom,
                sampled_bg,
                visible_bar_span,
                effective_slot,
            ) {
                match outcome {
                    floating_bar::TopBarProbeOutcome::NeedsUnobstructedReprobe => {
                        let mut st = ctrl.borrow_mut();
                        st.hide_floating_bar_only();
                        st.floating_bar_probing_fast = true;
                        return;
                    }
                    floating_bar::TopBarProbeOutcome::Slot {
                        metrics,
                        bg_rgb,
                        collided,
                    } => {
                        let scale = (geom.dpi.max(96) as f64) / 96.0;
                        let client_logical_w = (geom.client_width as f64) / scale;
                        let mut st = ctrl.borrow_mut();

                        let next_slot = match (visible_bar_span, effective_slot) {
                            (Some(_), Some(cur))
                                if cur.split_anchored == metrics.split_anchored =>
                            {
                                let next_right_margin = if metrics.right_margin_logical
                                    > cur.right_margin_logical + 2.0
                                {
                                    st.floating_bar_shrink_ticks = 0;
                                    metrics.right_margin_logical
                                } else if cur.right_margin_logical - metrics.right_margin_logical
                                    >= floating_bar::SHRINK_HYSTERESIS_LOGICAL
                                {
                                    st.floating_bar_shrink_ticks =
                                        st.floating_bar_shrink_ticks.saturating_add(1);
                                    let req = if st.floating_bar_probing_fast { 1 } else { 2 };
                                    if st.floating_bar_shrink_ticks >= req {
                                        st.floating_bar_shrink_ticks = 0;
                                        metrics.right_margin_logical
                                    } else {
                                        cur.right_margin_logical
                                    }
                                } else {
                                    st.floating_bar_shrink_ticks = 0;
                                    cur.right_margin_logical
                                };
                                let left_used = (client_logical_w
                                    - metrics.right_margin_logical
                                    - metrics.available_width_logical)
                                    .max(0.0);
                                let avail =
                                    (client_logical_w - next_right_margin - left_used).max(0.0);
                                floating_bar::TopBarSlotMetrics {
                                    right_margin_logical: next_right_margin,
                                    available_width_logical: avail,
                                    split_anchored: metrics.split_anchored,
                                }
                            }
                            _ => {
                                st.floating_bar_shrink_ticks = 0;
                                metrics
                            }
                        };

                        st.floating_bar_slot = Some(next_slot);
                        st.floating_bar_probing_fast = collided;
                        effective_slot = Some(next_slot);

                        if (st.floating_bar_sampled_bg.is_none() || visible_bar_span.is_none())
                            && st.floating_bar_sampled_bg != Some(bg_rgb)
                        {
                            st.floating_bar_sampled_bg = Some(bg_rgb);
                            st.sync_floating_bar_data();
                        }
                    }
                }
            }
        }

        let Some(slot) = effective_slot else {
            ctrl.borrow_mut().hide_floating_bar_only();
            return;
        };

        if let Some(title) = floating_bar::read_window_title(geom.hwnd) {
            antigravity_capsule::update_foreground_window_context(
                geom.hwnd,
                title,
                slot.split_anchored,
            );
        }

        // 主对话栏可用空白极窄（连最简 2 项也无法容下）时隐藏，避免创建多余窗口或遮挡左侧对话标题
        if slot.available_width_logical < 76.0 {
            let mut st = ctrl.borrow_mut();
            st.floating_bar_compact_level = 3;
            st.hide_floating_bar_only();
            return;
        }

        // 按需创建悬浮窗并绑定仅面板按钮点击 + hover 提示回调
        let bar = match existing_bar {
            Some(b) => b,
            None => match FloatingBarWindow::new() {
                Ok(b) => {
                    let weak_open = Rc::downgrade(ctrl);
                    b.on_open_main_clicked(move || {
                        if let Some(rc) = weak_open.upgrade() {
                            rc.borrow_mut().hide_floating_tooltip();
                            AppController::ensure_and_show_window(&rc);
                        }
                    });
                    let weak_hover = Rc::downgrade(ctrl);
                    b.on_hover_changed(move |tip, center_x| {
                        if let Some(rc) = weak_hover.upgrade() {
                            AppController::update_floating_tooltip(&rc, tip.to_string(), center_x);
                        }
                    });
                    {
                        let mut st = ctrl.borrow_mut();
                        st.floating_bar = Some(b.clone_strong());
                        st.floating_bar_styled = false;
                        st.sync_floating_bar_data();
                    }
                    b
                }
                Err(err) => {
                    logger::log_warn(&format!("[FloatingBar] 创建顶栏悬浮窗失败: {}", err));
                    return;
                }
            },
        };

        // 仅在悬浮窗可见期间按整秒变化增量刷新缓存倒计时，并确保测算各紧凑等级宽度前文案已同步
        ctrl.borrow_mut().refresh_floating_bar_cache_countdown_if_needed();

        // 同步测算 4 个紧凑等级的真实逻辑宽度，按可用空白自动择优（带 12px 升级滞回防抖）
        let mut tier_widths = [0.0f64; 4];
        for (lvl, slot_w) in tier_widths.iter_mut().enumerate() {
            bar.set_compact_level(lvl as i32);
            *slot_w = (bar.get_content_width_px() as f64).ceil();
        }
        let Some((chosen_lvl, exact_w)) = floating_bar::select_compact_level(
            slot.available_width_logical,
            cur_compact_level,
            tier_widths,
        ) else {
            let mut st = ctrl.borrow_mut();
            st.floating_bar_compact_level = 3;
            st.hide_floating_bar_only();
            return;
        };
        bar.set_compact_level(chosen_lvl as i32);
        if chosen_lvl != cur_compact_level {
            let mut st = ctrl.borrow_mut();
            st.floating_bar_compact_level = chosen_lvl;
            st.hide_floating_tooltip();
        }

        let Some(final_anchor) = floating_bar::compute_top_bar_anchor_rect_with_right_margin(
            geom.client_left,
            geom.client_top,
            geom.client_width,
            geom.client_height,
            geom.dpi,
            exact_w,
            floating_bar::FLOATING_BAR_HEIGHT_LOGICAL,
            slot.right_margin_logical,
        ) else {
            let mut st = ctrl.borrow_mut();
            st.floating_bar_compact_level = 3;
            st.hide_floating_bar_only();
            return;
        };

        // 降频采样紧邻 Antigravity 顶栏空白处 1px 背景 RGB（首次显示/窗口移动即时采样，稳态约 480ms 一次）
        let should_sample_bg = !is_visible
            || hwnd_changed
            || last_anchor != Some(final_anchor)
            || probe_tick.is_multiple_of(4);
        if should_sample_bg {
            if let Some(sampled) = floating_bar::sample_top_bar_bg_rgb(final_anchor) {
                let mut st = ctrl.borrow_mut();
                if st.floating_bar_sampled_bg != Some(sampled) {
                    st.floating_bar_sampled_bg = Some(sampled);
                    st.sync_floating_bar_data();
                }
            }
        }

        let (need_show, need_style, need_move) = {
            let st = ctrl.borrow();
            (
                !st.floating_bar_visible,
                !st.floating_bar_styled,
                st.floating_bar_last_anchor != Some(final_anchor),
            )
        };

        if need_show {
            let _ = bar.show();
        }
        if need_style && floating_bar::configure_floating_bar(bar.window()) {
            ctrl.borrow_mut().floating_bar_styled = true;
        }
        if need_show || need_move {
            floating_bar::place_topmost_no_activate(
                bar.window(),
                final_anchor.x,
                final_anchor.y,
                final_anchor.width,
                final_anchor.height,
            );
            let mut st = ctrl.borrow_mut();
            st.floating_bar_visible = true;
            st.floating_bar_last_anchor = Some(final_anchor);
        }
    }

    pub fn start_floating_bar_tracker(ctrl: &Rc<RefCell<Self>>) {
        if ctrl.borrow().floating_bar_timer.is_some() {
            return;
        }
        let timer = Timer::default();
        let weak = Rc::downgrade(ctrl);
        timer.start(TimerMode::Repeated, Duration::from_millis(120), move || {
            if let Some(rc) = weak.upgrade() {
                AppController::sync_floating_bar_tick(&rc);
            }
        });
        ctrl.borrow_mut().floating_bar_timer = Some(timer);
    }

    /// 仅在主窗口打开期间挂载 10s 轻量刷新定时器，驱动倒计时走字与过点自动“已重置”（关窗即销毁）
    fn ensure_countdown_timer(ctrl: &Rc<RefCell<Self>>) {
        if ctrl.borrow().countdown_timer.is_some() {
            return;
        }
        let timer = Timer::default();
        let weak = Rc::downgrade(ctrl);
        timer.start(TimerMode::Repeated, Duration::from_secs(10), move || {
            if let Some(rc) = weak.upgrade() {
                let mut st = rc.borrow_mut();
                if st.window.is_some() {
                    st.sync_ui();
                }
            }
        });
        ctrl.borrow_mut().countdown_timer = Some(timer);
    }

    fn sync_ui(&mut self) {
        self.sync_floating_bar_data();

        let Some(ref win) = self.window else {
            return;
        };

        let is_dark = self.resolve_dark_theme();
        win.invoke_set_dark_mode(is_dark);
        window_state::apply_main_window_dwm_style(win.window(), is_dark);

        win.set_app_version(SharedString::from(format!(
            "v{}",
            format_short_version(env!("CARGO_PKG_VERSION"))
        )));
        win.set_is_maximized(self.is_maximized);
        win.set_active_tab(self.active_tab);
        win.set_usage_range(self.usage_range.to_index());
        win.set_usage_refreshing(self.usage_refreshing);
        win.set_usage_overview(to_slint_usage_overview(&self.usage_overview));
        win.set_client_running(self.capsule_status.antigravity_running);
        win.set_launching_client(self.launching_client);
        win.set_any_switching(self.switching_account_id.is_some());
        win.set_refreshing_quota(self.refreshing_quota);
        win.set_account_count(self.accounts.len() as i32);
        win.set_grid_cols(self.grid_cols as i32);

        let cards = presenter::build_account_cards(
            &self.accounts,
            self.current_account_id.as_deref(),
            self.switching_account_id.as_deref(),
        );

        // 拖拽进行中或卡片内容与列数均未变化时不重建 `account_rows`，避免打断指针抓取与抖动
        let is_dragging = !win.get_dragging_account_id().is_empty();
        let cards_changed = self.last_rendered_cards != cards;
        let cols_changed = self.last_rendered_grid_cols != self.grid_cols;
        if !is_dragging && (cards_changed || cols_changed) {
            let rows = pack_rows(&cards, self.grid_cols);
            sync_vec_model(&self.account_rows_model, rows);
            if cards_changed {
                let managed: Vec<ManagedAccountItem> = cards
                    .iter()
                    .map(|c| ManagedAccountItem {
                        id: SharedString::from(c.id.as_str()),
                        email: SharedString::from(c.email.as_str()),
                        display_label: SharedString::from(c.display_label.as_str()),
                        label_verified: c.label_verified,
                        is_current: c.is_current,
                    })
                    .collect();
                sync_vec_model(&self.managed_accounts_model, managed);
                self.last_rendered_cards = cards.clone();
            }
            self.last_rendered_grid_cols = self.grid_cols;
        }

        win.set_toast_visible(self.toast_visible);
        win.set_toast_kind(self.toast_kind);
        win.set_toast_text(SharedString::from(self.toast_text.as_str()));

        win.set_show_account_manager_modal(self.show_account_manager_modal);
        win.set_native_login_pending(self.native_login_pending);
        win.set_adding_account(self.adding_account);

        win.set_show_settings_modal(self.show_settings_modal);
        win.set_setting_theme_mode(SharedString::from(self.settings.theme.as_str()));
        win.set_setting_quota_refresh_minutes(self.settings.quota_refresh_minutes as i32);
        win.set_setting_auto_switch_mode(SharedString::from(
            self.settings.auto_switch_mode.as_str(),
        ));
        win.set_setting_capsule_enabled(self.settings.capsule_enabled);
        win.set_setting_hook_account_enabled(self.settings.hook_account_enabled);
        win.set_setting_telegram_enabled(self.settings.telegram_enabled);
        win.set_testing_telegram(self.testing_telegram);
        win.set_setting_hide_tray(self.settings.hide_tray);
        win.set_setting_launch_with_antigravity(self.settings.launch_with_antigravity);
        win.set_saving_settings(self.saving_settings);
    }

    /// 异步读取指定周期 Token 用量聚合快照并回写统计页模型（仅当主窗口处于统计页时执行）
    fn reload_usage_async(ctrl: &Rc<RefCell<Self>>) {
        let (target_tab, range) = {
            let st = ctrl.borrow();
            if st.window.is_none() {
                return;
            }
            (st.active_tab, st.usage_range)
        };
        if target_tab != 1 {
            return;
        }
        service::spawn(async move {
            let summary = tokio::task::spawn_blocking(move || {
                service::query_token_usage_summary(range)
            })
            .await
            .ok();
            let Some(summary) = summary else {
                return;
            };
            on_ui_thread(move |rc| {
                let mut st = rc.borrow_mut();
                if st.window.is_none() || st.active_tab != 1 || st.usage_range != summary.range {
                    return;
                }
                let (overview, groups) = presenter::build_usage_view(
                    &summary,
                    &st.accounts,
                    st.current_account_id.as_deref(),
                    &st.usage_collapsed_overrides,
                );
                st.usage_overview = overview;
                if st.last_rendered_usage_groups != groups {
                    let slint_groups: Vec<UsageAccountGroupItem> =
                        groups.iter().map(to_slint_usage_account_group).collect();
                    st.usage_account_groups_model.set_vec(slint_groups);
                    st.last_rendered_usage_groups = groups;
                }
                if let Some(ref win) = st.window {
                    win.set_usage_overview(to_slint_usage_overview(&st.usage_overview));
                    win.set_usage_refreshing(st.usage_refreshing);
                }
            });
        });
    }

    /// 异步读取磁盘账号列表并回写主线程（避免 UI 线程同步读盘/解密）
    fn reload_accounts_async() {
        service::spawn(async move {
            let res = tokio::task::spawn_blocking(|| {
                let accounts = strip_heavy_fields_for_ui(service::list_accounts_sync()?);
                let current_id = service::get_current_account_id_sync().ok().flatten();
                Ok::<(Vec<Account>, Option<String>), String>((accounts, current_id))
            })
            .await;

            on_ui_thread(move |rc| match res {
                Ok(Ok((accounts, current_id))) => {
                    let should_reload_usage = {
                        let mut st = rc.borrow_mut();
                        if st.usage_last_current_id != current_id {
                            if let Some(ref new_id) = current_id {
                                if let Some(acc) = accounts.iter().find(|a| a.id == *new_id) {
                                    let key = acc.email.trim().to_ascii_lowercase();
                                    st.usage_collapsed_overrides.remove(&key);
                                }
                            }
                            st.usage_last_current_id = current_id.clone();
                        }
                        st.accounts = accounts;
                        st.current_account_id = current_id;
                        st.sync_ui();
                        st.window.is_some() && st.active_tab == 1
                    };
                    if should_reload_usage {
                        AppController::reload_usage_async(rc);
                    }
                }
                Ok(Err(err)) => {
                    logger::log_warn(&format!("[UI] 刷新账号列表失败（熔断保护）: {}", err));
                    AppController::show_toast(
                        rc,
                        ToastKind::Error,
                        format!("读取账号失败: {}", err),
                    );
                }
                Err(_) => {}
            });
        });
    }

    fn show_toast(ctrl: &Rc<RefCell<Self>>, kind: ToastKind, text: impl Into<String>) {
        let seq = {
            let mut st = ctrl.borrow_mut();
            st.toast_seq = st.toast_seq.wrapping_add(1);
            st.toast_visible = true;
            st.toast_kind = kind;
            st.toast_text = text.into();
            st.sync_ui();
            st.toast_seq
        };

        service::spawn(async move {
            tokio::time::sleep(Duration::from_millis(4500)).await;
            on_ui_thread(move |rc| {
                let mut st = rc.borrow_mut();
                if st.toast_seq == seq {
                    st.toast_visible = false;
                    st.sync_ui();
                }
            });
        });
    }

    fn reset_transient_modal_states(&mut self, cancel_native_login: bool) {
        if cancel_native_login && self.native_login_pending {
            service::cancel_native_login_capture();
        }
        self.show_account_manager_modal = false;
        self.show_settings_modal = false;
    }

    /// 关窗即刻保存几何与复位弹窗，并在释放 `RefCell` 借用后按 generation 安全销毁旧窗口以彻底释放内存
    fn request_close_and_destroy(ctrl: &Rc<RefCell<Self>>) {
        let (target_gen, win_for_save) = {
            let mut st = ctrl.borrow_mut();
            let w_handle = st.window.as_ref().map(|w| w.clone_strong());
            if let Some(ref win) = st.window {
                win.invoke_close_label_dropdown();
                win.set_manager_pending_delete_id(SharedString::new());
            }
            // 仅关闭主窗口时不强行打断正在进行的官方客户端原生登录捕获（用户可能只是关窗去登录官方端）
            st.reset_transient_modal_states(false);
            st.geometry_timer = None;
            st.countdown_timer = None;
            (st.window_generation, w_handle)
        };

        if let Some(win) = win_for_save {
            window_state::capture_and_save(win.window());
        }

        on_ui_thread(move |rc| {
            let win_to_drop = {
                let mut st = rc.borrow_mut();
                if st.window_generation == target_gen {
                    st.last_rendered_cards = Vec::new();
                    st.last_rendered_grid_cols = 0;
                    st.account_rows_model.set_vec(Vec::new());
                    st.managed_accounts_model.set_vec(Vec::new());
                    st.last_rendered_usage_groups.clear();
                    st.usage_account_groups_model.set_vec(Vec::new());
                    st.window.take()
                } else {
                    None
                }
            };
            // 释放 RefCell 借用后再 hide & drop，彻底杜绝同步 Win32 消息回调重入 panic
            if let Some(win) = win_to_drop {
                let _ = win.hide();
                drop(win);
            }
        });
    }

    /// 唤醒主窗口：若已销毁则按需即时重建，所有 `show()` / `SetWindowPos` / `bring_to_front` 均在借用外执行
    pub fn ensure_and_show_window(ctrl: &Rc<RefCell<Self>>) {
        let existing_win = {
            let st = ctrl.borrow();
            st.window.as_ref().map(|w| w.clone_strong())
        };

        if let Some(win) = existing_win {
            let maximized = window_state::is_maximized(win.window());
            {
                let mut st = ctrl.borrow_mut();
                st.settings = service::get_app_settings();
                st.is_maximized = maximized;
                st.sync_ui();
            }
            let _ = win.show();
            window_state::bring_to_front(win.window());
            Self::ensure_countdown_timer(ctrl);
            Self::reload_accounts_async();
            Self::reload_usage_async(ctrl);
            return;
        }

        let win = match AppWindow::new() {
            Ok(w) => w,
            Err(err) => {
                logger::log_error(&format!("[UI] 创建 Slint 主窗口失败: {}", err));
                return;
            }
        };

        bind_window_callbacks(&win, ctrl);
        window_state::preset_initial_size(win.window());
        let win_handle = win.clone_strong();

        let (gen, load_err) = {
            let mut st = ctrl.borrow_mut();
            let saved_state = window_state::load_main_window_state().unwrap_or_default();
            st.window_generation = st.window_generation.wrapping_add(1);
            st.last_rendered_cards.clear();
            st.last_rendered_grid_cols = 0;
            st.grid_cols = compute_responsive_grid_cols(saved_state.width);
            st.is_maximized = saved_state.maximized;
            win.set_account_rows(ModelRc::from(st.account_rows_model.clone()));
            win.set_managed_accounts(ModelRc::from(st.managed_accounts_model.clone()));
            win.set_usage_account_groups(ModelRc::from(st.usage_account_groups_model.clone()));
            st.window = Some(win);
            st.sync_ui();
            (st.window_generation, st.initial_load_error.take())
        };

        if let Err(err) = win_handle.show() {
            logger::log_error(&format!("[UI] 显示主窗口失败: {}", err));
        }

        let attempts = Rc::new(RefCell::new(0u8));
        let timer = Timer::default();
        let weak_ctrl = Rc::downgrade(ctrl);
        let attempts_cb = attempts.clone();
        timer.start(TimerMode::Repeated, Duration::from_millis(20), move || {
            let mut count = attempts_cb.borrow_mut();
            *count = count.saturating_add(1);
            let Some(rc) = weak_ctrl.upgrade() else { return };

            let target_win = {
                let st = rc.borrow();
                if st.window_generation != gen {
                    None
                } else {
                    st.window.as_ref().map(|w| w.clone_strong())
                }
            };

            let done = match target_win {
                None => true,
                Some(ref w) => {
                    if window_state::is_hwnd_ready(w.window()) {
                        let applied = window_state::apply_hwnd_geometry(w.window());
                        if applied {
                            let is_dark = rc.borrow().resolve_dark_theme();
                            window_state::apply_main_window_dwm_style(w.window(), is_dark);
                        }
                        applied
                    } else {
                        false
                    }
                }
            };

            if done || *count >= 25 {
                let maximized_opt = target_win
                    .as_ref()
                    .map(|w| window_state::is_maximized(w.window()));
                let mut st = rc.borrow_mut();
                if let Some(maximized) = maximized_opt {
                    st.is_maximized = maximized;
                    if let Some(ref w) = st.window {
                        w.set_is_maximized(maximized);
                    }
                }
                st.geometry_timer = None;
            }
        });
        ctrl.borrow_mut().geometry_timer = Some(timer);

        if let Some(err) = load_err {
            Self::show_toast(
                ctrl,
                ToastKind::Error,
                format!("账号存储熔断保护：{}", err),
            );
        }
        Self::ensure_countdown_timer(ctrl);
        Self::reload_accounts_async();
        Self::reload_usage_async(ctrl);
    }

    pub fn handle_event(ctrl: &Rc<RefCell<Self>>, event: AppEvent) {
        match event {
            AppEvent::AccountsChanged => {
                // `reload_accounts_async` 写回最新当前账号与切号时间戳后会自动串行触发统计页刷新，消除竞态
                Self::reload_accounts_async();
            }
            AppEvent::TokenUsageUpdated => {
                Self::reload_usage_async(ctrl);
            }
            AppEvent::CapsuleStatusChanged(status) => {
                {
                    let mut st = ctrl.borrow_mut();
                    st.capsule_status = status;
                    if let Err(err) = st.reconcile_tray_visibility() {
                        logger::log_warn(&format!("[Tray] 自动联动托盘显隐失败: {}", err));
                    }
                    st.sync_ui();
                }
                Self::refresh_antigravity_pids_if_needed(ctrl, true);
            }
            AppEvent::FloatingBarUpdated(snapshot) => {
                let mut st = ctrl.borrow_mut();
                st.floating_bar_snapshot = snapshot;
                st.sync_floating_bar_data();
            }
            AppEvent::SystemThemeChanged => {
                let mut st = ctrl.borrow_mut();
                if st.settings.theme == "system" {
                    st.sync_ui();
                }
            }
            AppEvent::ShowMainWindow => {
                Self::ensure_and_show_window(ctrl);
            }
            AppEvent::SwitchFromCli { account_id } => {
                service::spawn_delayed_cli_account_switch(account_id);
            }
            AppEvent::LaunchAntigravity => {
                service::spawn(async {
                    if let Err(err) = service::launch_antigravity_client().await {
                        logger::log_warn(&format!(
                            "[Launch] 跟随启动拉起 Antigravity 失败: {}",
                            err
                        ));
                    }
                });
            }
            AppEvent::QuitRequested => {
                let (win_to_drop, bar_to_drop, tip_to_drop) = {
                    let mut st = ctrl.borrow_mut();
                    st.geometry_timer = None;
                    st.countdown_timer = None;
                    st.floating_bar_timer = None;
                    st.reset_transient_modal_states(true);
                    st.last_rendered_cards = Vec::new();
                    st.last_rendered_grid_cols = 0;
                    st.account_rows_model.set_vec(Vec::new());
                    st.managed_accounts_model.set_vec(Vec::new());
                    st.last_rendered_usage_groups.clear();
                    st.usage_account_groups_model.set_vec(Vec::new());
                    st.tray = None;
                    let (bar, tip) = st.take_floating_windows_for_drop();
                    (st.window.take(), bar, tip)
                };
                if let Some(tip) = tip_to_drop {
                    let _ = tip.hide();
                    drop(tip);
                }
                if let Some(bar) = bar_to_drop {
                    let _ = bar.hide();
                    drop(bar);
                }
                if let Some(win) = win_to_drop {
                    window_state::capture_and_save(win.window());
                    let _ = win.hide();
                    drop(win);
                }
                crate::modules::telegram::shutdown_telegram();
                crate::modules::token_usage::shutdown_background_sync();
                crate::modules::antigravity_capsule::shutdown_capsule_sync();
                logger::shutdown_logger();
                let _ = slint::quit_event_loop();
            }
        }
    }
}

fn to_slint_usage_overview(v: &UsageOverviewView) -> UsageOverviewData {
    UsageOverviewData {
        has_data: v.has_data,
        baseline_ready: v.baseline_ready,
        actual_compact: SharedString::from(v.actual_compact.as_str()),
        actual_exact: SharedString::from(v.actual_exact.as_str()),
        calls_text: SharedString::from(v.calls_text.as_str()),
        uncached_text: SharedString::from(v.uncached_text.as_str()),
        cached_text: SharedString::from(v.cached_text.as_str()),
        think_text: SharedString::from(v.think_text.as_str()),
        out_text: SharedString::from(v.out_text.as_str()),
        cache_hit_text: SharedString::from(v.cache_hit_text.as_str()),
        cache_hit_ratio: v.cache_hit_ratio,
        think_share_text: SharedString::from(v.think_share_text.as_str()),
        total_with_cache_text: SharedString::from(v.total_with_cache_text.as_str()),
        sync_status_text: SharedString::from(v.sync_status_text.as_str()),
        error_text: SharedString::from(v.error_text.as_str()),
    }
}

fn to_slint_usage_account_group(v: &UsageAccountGroupView) -> UsageAccountGroupItem {
    let models: Vec<UsageModelItem> = v
        .models
        .iter()
        .map(|m| UsageModelItem {
            model_name: SharedString::from(m.model_name.as_str()),
            actual_text: SharedString::from(m.actual_text.as_str()),
            share_text: SharedString::from(m.share_text.as_str()),
            detail_text: SharedString::from(m.detail_text.as_str()),
            is_unknown: m.is_unknown,
        })
        .collect();
    UsageAccountGroupItem {
        account_key: SharedString::from(v.account_key.as_str()),
        title: SharedString::from(v.title.as_str()),
        badge: SharedString::from(v.badge.as_str()),
        is_current: v.is_current,
        is_unattributed: v.is_unattributed,
        collapsed: v.collapsed,
        actual_text: SharedString::from(v.actual_text.as_str()),
        share_text: SharedString::from(v.share_text.as_str()),
        share_ratio: v.share_ratio,
        summary_text: SharedString::from(v.summary_text.as_str()),
        models: ModelRc::from(Rc::new(VecModel::from(models))),
    }
}

fn to_slint_slot(slot: &QuotaSlotView) -> QuotaSlotData {
    QuotaSlotData {
        present: slot.present,
        percentage: slot.percentage,
        text: SharedString::from(slot.text.as_str()),
        reset_text: SharedString::from(slot.reset_text.as_str()),
        depleted: slot.depleted,
    }
}

fn to_slint_card(view: &AccountCardView) -> AccountCardData {
    AccountCardData {
        id: SharedString::from(view.id.as_str()),
        email: SharedString::from(view.email.as_str()),
        email_prefix: SharedString::from(view.email_prefix.as_str()),
        email_domain: SharedString::from(view.email_domain.as_str()),
        enabled: view.enabled,
        is_current: view.is_current,
        is_switching: view.is_switching,
        display_label: SharedString::from(view.display_label.as_str()),
        label_verified: view.label_verified,
        any_depleted: view.any_depleted,
        gemini_weekly: to_slint_slot(&view.gemini_weekly),
        gemini_5h: to_slint_slot(&view.gemini_5h),
        claude_weekly: to_slint_slot(&view.claude_weekly),
        claude_5h: to_slint_slot(&view.claude_5h),
    }
}

fn sync_vec_model<T: Clone + PartialEq + 'static>(model: &VecModel<T>, next: Vec<T>) {
    let old_len = model.row_count();
    let new_len = next.len();
    for (idx, item) in next.into_iter().enumerate() {
        if idx < old_len {
            if model.row_data(idx).as_ref() != Some(&item) {
                model.set_row_data(idx, item);
            }
        } else {
            model.push(item);
        }
    }
    while model.row_count() > new_len {
        model.remove(model.row_count() - 1);
    }
}

fn pack_rows(cards: &[AccountCardView], cols: usize) -> Vec<AccountRowData> {
    let cols = cols.clamp(1, 4);
    let mut rows = Vec::with_capacity(cards.len().div_ceil(cols));
    for chunk in cards.chunks(cols) {
        rows.push(AccountRowData {
            count: chunk.len() as i32,
            c0: chunk.first().map(to_slint_card).unwrap_or_default(),
            c1: chunk.get(1).map(to_slint_card).unwrap_or_default(),
            c2: chunk.get(2).map(to_slint_card).unwrap_or_default(),
            c3: chunk.get(3).map(to_slint_card).unwrap_or_default(),
        });
    }
    rows
}

fn apply_settings_with_token(
    ctrl: &Rc<RefCell<AppController>>,
    next: UserConfig,
    telegram_bot_token: Option<String>,
    success_text: Option<&'static str>,
) {
    let prev = {
        let mut st = ctrl.borrow_mut();
        if st.saving_settings {
            return;
        }
        let old = st.settings.clone();
        st.saving_settings = true;
        st.settings = next.clone();
        st.sync_ui();
        old
    };

    service::spawn(async move {
        let res = service::save_app_settings(next, telegram_bot_token).await;
        on_ui_thread(move |rc| {
            let (tray_err, need_start_floating) = {
                let mut st = rc.borrow_mut();
                st.saving_settings = false;
                match &res {
                    Ok(saved) => {
                        st.settings = saved.clone();
                        let need_start = saved.capsule_enabled && st.floating_bar_timer.is_none();
                        let t_err = st.reconcile_tray_visibility().err();
                        st.sync_ui();
                        (t_err, need_start)
                    }
                    Err(_) => {
                        st.settings = prev;
                        let need_start =
                            st.settings.capsule_enabled && st.floating_bar_timer.is_none();
                        st.sync_ui();
                        (None, need_start)
                    }
                }
            };
            if need_start_floating {
                AppController::start_floating_bar_tracker(rc);
            }
            match (res, tray_err) {
                (Ok(_), Some(err)) => AppController::show_toast(
                    rc,
                    ToastKind::Error,
                    format!("设置已保存，但更新托盘状态失败: {}", err),
                ),
                (Ok(_), None) => {
                    if let Some(msg) = success_text {
                        AppController::show_toast(rc, ToastKind::Success, msg);
                    }
                }
                (Err(err), _) => AppController::show_toast(
                    rc,
                    ToastKind::Error,
                    format!("保存设置失败: {}", err),
                ),
            }
        });
    });
}

fn apply_settings(
    ctrl: &Rc<RefCell<AppController>>,
    next: UserConfig,
    success_text: Option<&'static str>,
) {
    apply_settings_with_token(ctrl, next, None, success_text);
}

fn bind_window_callbacks(win: &AppWindow, ctrl: &Rc<RefCell<AppController>>) {
    // 窗口关闭：保存几何、重置弹窗并按 generation 销毁释放内存
    {
        let weak = Rc::downgrade(ctrl);
        win.window().on_close_requested(move || {
            if let Some(rc) = weak.upgrade() {
                AppController::request_close_and_destroy(&rc);
            }
            CloseRequestResponse::HideWindow
        });
    }

    // 窗口宽度变化：动态切换 1~4 列网格并同步 Win11 Aero Snap 最大化图标态
    {
        let weak = Rc::downgrade(ctrl);
        win.on_viewport_width_changed(move |width_px| {
            let Some(rc) = weak.upgrade() else { return };
            let win_opt = {
                let mut st = rc.borrow_mut();
                let next_cols = compute_responsive_grid_cols(width_px as f64);
                if st.grid_cols != next_cols {
                    st.grid_cols = next_cols;
                    st.sync_ui();
                }
                st.window.as_ref().map(|w| w.clone_strong())
            };
            if let Some(w) = win_opt {
                let now_max = window_state::is_maximized(w.window());
                let mut st = rc.borrow_mut();
                if st.is_maximized != now_max {
                    st.is_maximized = now_max;
                    w.set_is_maximized(now_max);
                }
            }
        });
    }

    // 标题栏操作（所有 Win32 窗口消息调用均在 RefCell 借用之外执行，并实时回写 Aero Snap 最大化态）
    {
        let weak_win = win.as_weak();
        let weak_ctrl = Rc::downgrade(ctrl);
        win.on_titlebar_drag(move || {
            if let Some(w) = weak_win.upgrade() {
                let now_max = window_state::start_drag(w.window());
                if let Some(rc) = weak_ctrl.upgrade() {
                    let mut st = rc.borrow_mut();
                    st.is_maximized = now_max;
                    w.set_is_maximized(now_max);
                }
            }
        });
    }
    {
        let weak_win = win.as_weak();
        win.on_minimize_clicked(move || {
            if let Some(w) = weak_win.upgrade() {
                window_state::minimize_window(w.window());
            }
        });
    }
    {
        let weak = Rc::downgrade(ctrl);
        win.on_toggle_maximize_clicked(move || {
            let Some(rc) = weak.upgrade() else { return };
            let win_opt = rc.borrow().window.as_ref().map(|w| w.clone_strong());
            let Some(w) = win_opt else { return };
            let next_max = window_state::toggle_maximize(w.window());
            let mut st = rc.borrow_mut();
            st.is_maximized = next_max;
            w.set_is_maximized(next_max);
        });
    }
    {
        let weak = Rc::downgrade(ctrl);
        win.on_close_clicked(move || {
            if let Some(rc) = weak.upgrade() {
                AppController::request_close_and_destroy(&rc);
            }
        });
    }
    // 主窗口双标签页切换（0=账号列表 / 1=用量统计；离开统计页时清空排行模型释放内存）
    {
        let weak = Rc::downgrade(ctrl);
        win.on_tab_changed(move |tab| {
            let Some(rc) = weak.upgrade() else { return };
            let next_tab = if tab == 1 { 1 } else { 0 };
            let should_load = {
                let mut st = rc.borrow_mut();
                if st.active_tab == next_tab {
                    return;
                }
                st.active_tab = next_tab;
                if next_tab == 0 {
                    st.last_rendered_usage_groups.clear();
                    st.usage_account_groups_model.set_vec(Vec::new());
                }
                if let Some(ref w) = st.window {
                    w.set_active_tab(next_tab);
                }
                next_tab == 1
            };
            if should_load {
                AppController::reload_usage_async(&rc);
            }
        });
    }
    {
        let weak = Rc::downgrade(ctrl);
        win.on_usage_range_changed(move |range_idx| {
            let Some(rc) = weak.upgrade() else { return };
            let next_range = UsageRange::from_index(range_idx);
            {
                let mut st = rc.borrow_mut();
                if st.usage_range == next_range {
                    return;
                }
                st.usage_range = next_range;
                if let Some(ref w) = st.window {
                    w.set_usage_range(next_range.to_index());
                }
            }
            AppController::reload_usage_async(&rc);
        });
    }
    {
        let weak = Rc::downgrade(ctrl);
        win.on_usage_refresh_clicked(move || {
            let Some(rc) = weak.upgrade() else { return };
            {
                let mut st = rc.borrow_mut();
                if st.usage_refreshing {
                    return;
                }
                st.usage_refreshing = true;
                if let Some(ref w) = st.window {
                    w.set_usage_refreshing(true);
                }
            }
            service::spawn(async move {
                let res = service::refresh_token_usage_now().await;
                on_ui_thread(move |rc| {
                    {
                        let mut st = rc.borrow_mut();
                        st.usage_refreshing = false;
                        if let Some(ref w) = st.window {
                            w.set_usage_refreshing(false);
                        }
                    }
                    if let Err(err) = res {
                        AppController::show_toast(
                            rc,
                            ToastKind::Error,
                            format!("同步 Token 用量失败：{}", err),
                        );
                    }
                    AppController::reload_usage_async(rc);
                });
            });
        });
    }
    {
        let weak = Rc::downgrade(ctrl);
        win.on_toggle_usage_account_collapsed(move |key| {
            let Some(rc) = weak.upgrade() else { return };
            let mut st = rc.borrow_mut();
            let target_key = key.as_str();
            if let Some(idx) = st
                .last_rendered_usage_groups
                .iter()
                .position(|g| g.account_key == target_key)
            {
                let next_collapsed = !st.last_rendered_usage_groups[idx].collapsed;
                st.last_rendered_usage_groups[idx].collapsed = next_collapsed;
                st.usage_collapsed_overrides
                    .insert(target_key.to_string(), next_collapsed);
                let item = to_slint_usage_account_group(&st.last_rendered_usage_groups[idx]);
                st.usage_account_groups_model.set_row_data(idx, item);
            }
        });
    }
    {
        let weak = Rc::downgrade(ctrl);
        win.on_dismiss_toast_clicked(move || {
            if let Some(rc) = weak.upgrade() {
                let mut st = rc.borrow_mut();
                st.toast_visible = false;
                st.sync_ui();
            }
        });
    }

    // 顶部操作：启动 Antigravity / 打开添加账号弹窗 / 打开设置弹窗
    {
        let weak = Rc::downgrade(ctrl);
        win.on_launch_client_clicked(move || {
            let Some(rc) = weak.upgrade() else { return };
            {
                let mut st = rc.borrow_mut();
                if st.capsule_status.antigravity_running || st.launching_client {
                    return;
                }
                st.launching_client = true;
                st.sync_ui();
            }
            service::spawn(async move {
                let res = service::launch_antigravity_client().await;
                on_ui_thread(move |rc| {
                    {
                        let mut st = rc.borrow_mut();
                        st.launching_client = false;
                        st.sync_ui();
                    }
                    match res {
                        Ok(_) => AppController::show_toast(
                            rc,
                            ToastKind::Success,
                            "已启动 Antigravity 客户端",
                        ),
                        Err(err) => AppController::show_toast(
                            rc,
                            ToastKind::Error,
                            format!("启动客户端失败: {}", err),
                        ),
                    }
                });
            });
        });
    }
    {
        let weak = Rc::downgrade(ctrl);
        win.on_open_account_manager_clicked(move || {
            if let Some(rc) = weak.upgrade() {
                let mut st = rc.borrow_mut();
                st.show_account_manager_modal = true;
                if let Some(ref w) = st.window {
                    w.set_manager_pending_delete_id(SharedString::new());
                }
                st.sync_ui();
            }
        });
    }
    {
        let weak = Rc::downgrade(ctrl);
        win.on_open_settings_clicked(move || {
            if let Some(rc) = weak.upgrade() {
                let tg_token = service::get_telegram_bot_token_sync();
                let mut st = rc.borrow_mut();
                st.settings = service::get_app_settings();
                st.show_settings_modal = true;
                if let Some(ref w) = st.window {
                    w.set_setting_telegram_bot_token(SharedString::from(tg_token.as_str()));
                    w.set_setting_telegram_chat_id(SharedString::from(
                        st.settings.telegram_chat_id.as_str(),
                    ));
                }
                st.sync_ui();
            }
            service::schedule_capsule_status_probe(Duration::from_millis(0));
        });
    }

    // 账号卡片操作：切号 / 删除 / 外链 / 标签 / 错误遮罩 / 拖拽排序
    {
        let weak = Rc::downgrade(ctrl);
        win.on_switch_account_clicked(move |id| {
            let Some(rc) = weak.upgrade() else { return };
            let target_id = id.to_string();
            let target_email = {
                let mut st = rc.borrow_mut();
                if st.switching_account_id.is_some()
                    || st.native_login_pending
                    || st.current_account_id.as_deref() == Some(target_id.as_str())
                {
                    return;
                }
                let email = st
                    .accounts
                    .iter()
                    .find(|a| a.id == target_id)
                    .map(|a| a.email.clone())
                    .unwrap_or_else(|| target_id.clone());
                st.switching_account_id = Some(target_id.clone());
                st.sync_ui();
                email
            };
            service::spawn(async move {
                let res = service::switch_account(target_id).await;
                on_ui_thread(move |rc| {
                    {
                        let mut st = rc.borrow_mut();
                        st.switching_account_id = None;
                        st.sync_ui();
                    }
                    match res {
                        Ok(_) => AppController::show_toast(
                            rc,
                            ToastKind::Success,
                            format!("已切换至 {}，客户端已完成健康检查", target_email),
                        ),
                        Err(err) => {
                            AppController::reload_accounts_async();
                            AppController::show_toast(rc, ToastKind::Error, err);
                        }
                    }
                });
            });
        });
    }
    {
        let weak = Rc::downgrade(ctrl);
        win.on_refresh_quota_clicked(move |_id| {
            let Some(rc) = weak.upgrade() else { return };
            {
                let mut st = rc.borrow_mut();
                if st.refreshing_quota
                    || st.switching_account_id.is_some()
                    || st.native_login_pending
                    || !st.capsule_status.antigravity_running
                {
                    return;
                }
                st.refreshing_quota = true;
                st.sync_ui();
            }
            service::spawn(async move {
                let res = service::refresh_active_account_quota().await;
                on_ui_thread(move |rc| {
                    {
                        let mut st = rc.borrow_mut();
                        st.refreshing_quota = false;
                        st.sync_ui();
                    }
                    match res {
                        Ok(msg) => {
                            AppController::reload_accounts_async();
                            let kind = if msg.contains("稍后") {
                                ToastKind::Info
                            } else {
                                ToastKind::Success
                            };
                            AppController::show_toast(rc, kind, msg);
                        }
                        Err(err) => AppController::show_toast(rc, ToastKind::Error, err),
                    }
                });
            });
        });
    }
    win.on_open_country_url(move |email| {
        let url = presenter::country_association_url(email.as_str());
        if presenter::is_safe_http_url(&url) {
            let _ = open::that(url);
        }
    });
    {
        let weak = Rc::downgrade(ctrl);
        win.on_toggle_account_enabled(move |id, next_enabled| {
            let Some(rc) = weak.upgrade() else { return };
            let acc_id = id.to_string();
            let blocked_active = {
                let st = rc.borrow();
                !next_enabled && st.current_account_id.as_deref() == Some(acc_id.as_str())
            };
            if blocked_active {
                AppController::show_toast(&rc, ToastKind::Info, "当前正在使用的账号无法停用");
                return;
            }
            {
                let mut st = rc.borrow_mut();
                if let Some(acc) = st.accounts.iter_mut().find(|a| a.id == acc_id) {
                    acc.enabled = next_enabled;
                }
                st.sync_ui();
            }
            service::spawn(async move {
                if let Err(err) = service::set_account_enabled(acc_id, next_enabled).await {
                    on_ui_thread(move |rc| {
                        AppController::reload_accounts_async();
                        AppController::show_toast(rc, ToastKind::Info, err);
                    });
                }
            });
        });
    }
    {
        let weak = Rc::downgrade(ctrl);
        win.on_change_account_label(move |id, label| {
            let acc_id = id.to_string();
            let lbl = label.to_string();
            if let Some(rc) = weak.upgrade() {
                let mut st = rc.borrow_mut();
                if let Some(acc) = st.accounts.iter_mut().find(|a| a.id == acc_id) {
                    acc.custom_label = Some(lbl.clone());
                }
                st.sync_ui();
            }
            service::spawn(async move {
                let res = service::update_account_label(acc_id, Some(lbl)).await;
                if let Err(err) = res {
                    on_ui_thread(move |rc| {
                        AppController::reload_accounts_async();
                        AppController::show_toast(
                            rc,
                            ToastKind::Error,
                            format!("保存标签失败: {}", err),
                        );
                    });
                }
            });
        });
    }

    // 卡片跨格拖拽排序（60fps 悬浮预览卡 + 平滑让位动画）
    {
        let weak = Rc::downgrade(ctrl);
        win.on_drag_started(move |source_id, slot_idx| {
            let Some(rc) = weak.upgrade() else { return };
            let st = rc.borrow();
            let Some(ref w) = st.window else { return };
            let src = source_id.as_str();
            let resolved_idx = st
                .accounts
                .iter()
                .position(|a| a.id == src)
                .map(|p| p as i32)
                .unwrap_or(slot_idx);
            let ghost_card = st
                .last_rendered_cards
                .iter()
                .find(|c| c.id == src)
                .map(to_slint_card)
                .unwrap_or_default();
            w.set_dragging_account_id(source_id);
            w.set_drag_over_account_id(SharedString::new());
            w.set_dragging_index(resolved_idx);
            w.set_drag_over_index(resolved_idx);
            w.set_dragging_account(ghost_card);
            w.set_drag_pointer_dx(0.0);
            w.set_drag_pointer_dy(0.0);
        });
    }
    {
        let weak = Rc::downgrade(ctrl);
        win.on_drag_pointer_moved(move |source_id, dx_px, dy_px| {
            let Some(rc) = weak.upgrade() else { return };
            let st = rc.borrow();
            let Some(ref w) = st.window else { return };
            let src = source_id.as_str();
            if w.get_dragging_account_id().as_str() != src {
                return;
            }
            let stride_x = (w.get_drag_card_width() + 12.0).max(1.0);
            let stride_y = (w.get_drag_card_height() + 12.0).max(1.0);
            let delta_col = (dx_px / stride_x).round() as i32;
            let delta_row = (dy_px / stride_y).round() as i32;
            let source_idx = st.accounts.iter().position(|a| a.id == src);
            let target_idx = source_idx.and_then(|idx| {
                compute_grid_drag_target_index(
                    idx,
                    st.accounts.len(),
                    st.grid_cols,
                    delta_col,
                    delta_row,
                )
            });
            let next_over_idx = target_idx
                .map(|dst| dst as i32)
                .or_else(|| source_idx.map(|i| i as i32))
                .unwrap_or(-1);
            let target_id = target_idx
                .and_then(|dst| st.accounts.get(dst))
                .map(|a| a.id.as_str())
                .unwrap_or("");
            if w.get_drag_over_index() != next_over_idx {
                w.set_drag_over_index(next_over_idx);
            }
            if w.get_drag_over_account_id().as_str() != target_id {
                w.set_drag_over_account_id(SharedString::from(target_id));
            }
        });
    }
    {
        let weak = Rc::downgrade(ctrl);
        win.on_drag_finished(move || {
            let Some(rc) = weak.upgrade() else { return };
            let next_ids = {
                let mut st = rc.borrow_mut();
                let (src, dst) = match st.window.as_ref() {
                    Some(w) => {
                        let s = w.get_dragging_account_id().to_string();
                        let d = w.get_drag_over_account_id().to_string();
                        w.set_dragging_account_id(SharedString::new());
                        w.set_drag_over_account_id(SharedString::new());
                        w.set_dragging_index(-1);
                        w.set_drag_over_index(-1);
                        w.set_drag_card_width(0.0);
                        w.set_drag_card_height(0.0);
                        w.set_drag_pointer_dx(0.0);
                        w.set_drag_pointer_dy(0.0);
                        (s, d)
                    }
                    None => return,
                };
                if src.is_empty() || dst.is_empty() || src == dst {
                    // 拖放未改变顺序时也补一次 sync_ui，应用拖拽期间积压的后台刷新
                    st.sync_ui();
                    return;
                }
                let mut ids: Vec<String> = st.accounts.iter().map(|a| a.id.clone()).collect();
                let Some(from_idx) = ids.iter().position(|x| x == &src) else {
                    st.sync_ui();
                    return;
                };
                let Some(to_idx) = ids.iter().position(|x| x == &dst) else {
                    st.sync_ui();
                    return;
                };
                let moved_id = ids.remove(from_idx);
                ids.insert(to_idx, moved_id);
                let moved_acc = st.accounts.remove(from_idx);
                st.accounts.insert(to_idx, moved_acc);
                st.sync_ui();
                ids
            };
            service::spawn(async move {
                if let Err(err) = service::reorder_accounts(next_ids).await {
                    on_ui_thread(move |rc| {
                        AppController::reload_accounts_async();
                        AppController::show_toast(
                            rc,
                            ToastKind::Error,
                            format!("保存账号排序失败: {}", err),
                        );
                    });
                }
            });
        });
    }

    // 账号管理弹窗事件（行内确认删除 / 官方客户端原生登录捕获 / 本机客户端导入）
    {
        let weak = Rc::downgrade(ctrl);
        win.on_close_account_manager_modal(move || {
            if let Some(rc) = weak.upgrade() {
                let keep_capturing = {
                    let mut st = rc.borrow_mut();
                    st.show_account_manager_modal = false;
                    if let Some(ref w) = st.window {
                        w.set_manager_pending_delete_id(SharedString::new());
                    }
                    st.sync_ui();
                    st.native_login_pending
                };
                if keep_capturing {
                    AppController::show_toast(
                        &rc,
                        ToastKind::Info,
                        "官方客户端登录捕获仍在后台等待中，登录完成后会自动导入；如需取消可再次打开「账号管理」",
                    );
                }
            }
        });
    }
    {
        let weak = Rc::downgrade(ctrl);
        win.on_delete_managed_account(move |id, email| {
            let Some(rc) = weak.upgrade() else { return };
            {
                let st = rc.borrow();
                if st.switching_account_id.is_some() || st.native_login_pending {
                    return;
                }
            }
            let target_id = id.to_string();
            let target_email = email.to_string();
            service::spawn(async move {
                let res = service::delete_account(target_id).await;
                on_ui_thread(move |rc| match res {
                    Ok(()) => AppController::show_toast(
                        rc,
                        ToastKind::Success,
                        format!("已删除账号 {}", target_email),
                    ),
                    Err(err) => AppController::show_toast(
                        rc,
                        ToastKind::Error,
                        format!("删除账号失败: {}", err),
                    ),
                });
            });
        });
    }
    {
        let weak = Rc::downgrade(ctrl);
        win.on_start_native_login(move || {
            let Some(rc) = weak.upgrade() else { return };
            {
                let mut st = rc.borrow_mut();
                if st.native_login_pending || st.switching_account_id.is_some() {
                    return;
                }
                st.native_login_pending = true;
                st.sync_ui();
            }
            AppController::show_toast(
                &rc,
                ToastKind::Info,
                "已备份原活跃账号并启动官方 Antigravity 客户端，请在官方端完成登录...",
            );
            service::spawn(async move {
                let res = service::start_native_login_capture().await;
                on_ui_thread(move |rc| {
                    {
                        let mut st = rc.borrow_mut();
                        st.native_login_pending = false;
                        if res.is_ok() {
                            st.show_account_manager_modal = false;
                        }
                        st.sync_ui();
                    }
                    match res {
                        Ok(acc) => AppController::show_toast(
                            rc,
                            ToastKind::Success,
                            format!("已捕获并导入官方登录账号 {}", acc.email),
                        ),
                        Err(err) => {
                            let kind = if err.contains("已取消") {
                                ToastKind::Info
                            } else {
                                ToastKind::Error
                            };
                            AppController::show_toast(rc, kind, err);
                        }
                    }
                });
            });
        });
    }
    {
        let weak = Rc::downgrade(ctrl);
        win.on_cancel_native_login(move || {
            if let Some(rc) = weak.upgrade() {
                if rc.borrow().native_login_pending {
                    service::cancel_native_login_capture();
                    AppController::show_toast(
                        &rc,
                        ToastKind::Info,
                        "正在取消原生登录并恢复原活跃账号...",
                    );
                }
            }
        });
    }
    {
        let weak = Rc::downgrade(ctrl);
        win.on_import_local(move || {
            let Some(rc) = weak.upgrade() else { return };
            {
                let mut st = rc.borrow_mut();
                if st.adding_account {
                    return;
                }
                st.adding_account = true;
                st.sync_ui();
            }
            service::spawn(async move {
                let res = service::import_from_local().await;
                on_ui_thread(move |rc| {
                    {
                        let mut st = rc.borrow_mut();
                        st.adding_account = false;
                        if res.is_ok() {
                            st.show_account_manager_modal = false;
                        }
                        st.sync_ui();
                    }
                    match res {
                        Ok(acc) => AppController::show_toast(
                            rc,
                            ToastKind::Success,
                            format!("已从本机客户端导入当前账号 {}", acc.email),
                        ),
                        Err(err) => AppController::show_toast(
                            rc,
                            ToastKind::Error,
                            format!("本机导入失败: {}", err),
                        ),
                    }
                });
            });
        });
    }

    // 设置弹窗事件
    {
        let weak = Rc::downgrade(ctrl);
        win.on_close_settings_modal(move || {
            if let Some(rc) = weak.upgrade() {
                let mut st = rc.borrow_mut();
                st.show_settings_modal = false;
                st.sync_ui();
            }
        });
    }
    {
        let weak = Rc::downgrade(ctrl);
        win.on_change_theme(move |mode| {
            if let Some(rc) = weak.upgrade() {
                let mut next = rc.borrow().settings.clone();
                next.theme = mode.to_string();
                apply_settings(&rc, next, None);
            }
        });
    }
    {
        let weak = Rc::downgrade(ctrl);
        win.on_change_quota_refresh_minutes(move |mins| {
            if let Some(rc) = weak.upgrade() {
                let normalized = match mins {
                    0 | 1 | 3 | 5 | 10 => mins as u32,
                    _ => 3,
                };
                let mut next = rc.borrow().settings.clone();
                next.quota_refresh_minutes = normalized;
                let msg = match normalized {
                    0 => Some("已关闭定时额度强刷"),
                    1 => Some("已开启每 1 分钟强刷活跃账号额度"),
                    3 => Some("已开启每 3 分钟强刷活跃账号额度"),
                    5 => Some("已开启每 5 分钟强刷活跃账号额度"),
                    10 => Some("已开启每 10 分钟强刷活跃账号额度"),
                    _ => None,
                };
                apply_settings(&rc, next, msg);
            }
        });
    }
    {
        let weak = Rc::downgrade(ctrl);
        win.on_change_auto_switch_mode(move |mode| {
            if let Some(rc) = weak.upgrade() {
                let mode_str = mode.to_string();
                let mut next = rc.borrow().settings.clone();
                next.auto_switch_mode = mode_str.clone();
                let msg = match mode_str.as_str() {
                    "gemini" => Some("已开启 Gemini 余额归零自动切号"),
                    "claude" => Some("已开启 Claude 余额归零自动切号"),
                    "both" => Some("已开启 Gemini + Claude 均归零自动切号"),
                    _ => Some("已关闭余额归零自动切号"),
                };
                apply_settings(&rc, next, msg);
            }
        });
    }
    {
        let weak = Rc::downgrade(ctrl);
        win.on_toggle_capsule(move |enabled| {
            if let Some(rc) = weak.upgrade() {
                let mut next = rc.borrow().settings.clone();
                next.capsule_enabled = enabled;
                apply_settings(
                    &rc,
                    next,
                    Some(if enabled {
                        "顶栏悬浮窗已开启，切换至 Antigravity 窗口即自动贴靠显示"
                    } else {
                        "顶栏悬浮窗已关闭（后台 2B 配额同步保持生效）"
                    }),
                );
            }
        });
    }
    {
        let weak = Rc::downgrade(ctrl);
        win.on_toggle_hook_account(move |enabled| {
            if let Some(rc) = weak.upgrade() {
                let mut next = rc.borrow().settings.clone();
                next.hook_account_enabled = enabled;
                apply_settings(
                    &rc,
                    next,
                    Some(if enabled {
                        "已启用对话框 /acc 零 Token Hook 拦截"
                    } else {
                        "已关闭并摘除对话框 /acc Hook 条目"
                    }),
                );
            }
        });
    }
    {
        let weak = Rc::downgrade(ctrl);
        win.on_save_telegram_config(move |enabled, token, chat_id| {
            let Some(rc) = weak.upgrade() else { return };
            let tok = token.trim().to_string();
            let cid = chat_id.trim().to_string();
            if enabled && (tok.is_empty() || cid.is_empty()) {
                AppController::show_toast(
                    &rc,
                    ToastKind::Info,
                    "请先填写 Bot Token 与数字 Chat ID，完成后点击「保存配置」",
                );
                return;
            }
            if enabled && config::parse_telegram_chat_ids(&cid).is_empty() {
                AppController::show_toast(
                    &rc,
                    ToastKind::Error,
                    "Chat ID 格式无效，请填写有效的数字 Chat ID（多个用逗号分隔）",
                );
                return;
            }
            let mut next = rc.borrow().settings.clone();
            next.telegram_enabled = enabled;
            next.telegram_chat_id = cid;
            apply_settings_with_token(
                &rc,
                next,
                Some(tok),
                Some(if enabled {
                    "Telegram 远程控制与通知已保存并启动"
                } else {
                    "Telegram 配置已保存（控制面已关闭，零后台驻留）"
                }),
            );
        });
    }
    {
        let weak = Rc::downgrade(ctrl);
        win.on_test_telegram_config(move |token, chat_id| {
            let Some(rc) = weak.upgrade() else { return };
            let tok = token.trim().to_string();
            let cid = chat_id.trim().to_string();
            if tok.is_empty() || config::parse_telegram_chat_ids(&cid).is_empty() {
                AppController::show_toast(
                    &rc,
                    ToastKind::Error,
                    "请先填写有效的 Bot Token 与数字 Chat ID 再测试推送",
                );
                return;
            }
            {
                let mut st = rc.borrow_mut();
                if st.testing_telegram {
                    return;
                }
                st.testing_telegram = true;
                st.sync_ui();
            }
            service::spawn(async move {
                let res = service::test_telegram_notification(tok, cid).await;
                on_ui_thread(move |rc| {
                    {
                        let mut st = rc.borrow_mut();
                        st.testing_telegram = false;
                        st.sync_ui();
                    }
                    match res {
                        Ok(msg) => AppController::show_toast(rc, ToastKind::Success, msg),
                        Err(err) => AppController::show_toast(
                            rc,
                            ToastKind::Error,
                            format!("Telegram 测试失败: {}", err),
                        ),
                    }
                });
            });
        });
    }
    {
        let weak = Rc::downgrade(ctrl);
        win.on_toggle_hide_tray(move |hide| {
            if let Some(rc) = weak.upgrade() {
                let mut next = rc.borrow().settings.clone();
                next.hide_tray = hide;
                apply_settings(
                    &rc,
                    next,
                    Some(if hide {
                        "已开启隐藏托盘（Antigravity 运行时隐藏，客户端退出时自动恢复显示）"
                    } else {
                        "系统托盘图标已恢复常显"
                    }),
                );
            }
        });
    }
    {
        let weak = Rc::downgrade(ctrl);
        win.on_toggle_launch_with_antigravity(move |follow| {
            if let Some(rc) = weak.upgrade() {
                let mut next = rc.borrow().settings.clone();
                next.launch_with_antigravity = follow;
                apply_settings(
                    &rc,
                    next,
                    Some(if follow {
                        "已开启跟随启动，并在桌面更新了 Antigravity 快捷方式"
                    } else {
                        "已关闭跟随启动，并已还原桌面 Antigravity 快捷方式"
                    }),
                );
            }
        });
    }
    {
        let weak = Rc::downgrade(ctrl);
        win.on_quit_app(move || {
            if let Some(rc) = weak.upgrade() {
                AppController::handle_event(&rc, AppEvent::QuitRequested);
            }
        });
    }
    {
        let weak = Rc::downgrade(ctrl);
        win.on_open_author_url(move || {
            if let Err(err) = open::that("https://github.com/li5bo5") {
                if let Some(rc) = weak.upgrade() {
                    AppController::show_toast(
                        &rc,
                        ToastKind::Error,
                        format!("打开 GitHub 链接失败: {}", err),
                    );
                }
            }
        });
    }
}

/// 启动纯 Rust + Slint 桌面应用主流程
pub fn run_desktop_app(raw_args: Vec<String>) {
    logger::init_logger();

    // 1. 单实例检查与跨进程命令行转发（异常时降级继续启动而非静默退出）
    let _single_instance_guard =
        match crate::platform::single_instance::acquire_or_forward(&raw_args) {
            Ok(Some(guard)) => Some(guard),
            Ok(None) => return,
            Err(err) => {
                logger::log_warn(&format!(
                    "[SingleInstance] 单实例锁初始化异常，降级继续启动: {}",
                    err
                ));
                None
            }
        };

    let cfg = service::get_app_settings();
    let launch_antigravity_mode = raw_args
        .iter()
        .any(|arg| arg == crate::platform::single_instance::LAUNCH_ANTIGRAVITY_ARG);
    let initial_switch_account_id = agy_command::parse_switch_account_arg(&raw_args);

    logger::log_info(&format!(
        "AgyKit v{} (Slint 纯 Rust 原生版) 启动... (follow_launch={}, cli_switch={})",
        env!("CARGO_PKG_VERSION"),
        launch_antigravity_mode,
        initial_switch_account_id.is_some()
    ));

    // 2. 初始化极简系统托盘（位于主线程，随事件循环持续响应；若客户端未运行则自动显露防失联）
    let initial_running = crate::modules::process::is_antigravity_running();
    let initial_tray_visible = compute_effective_tray_visible(cfg.hide_tray, initial_running, false);
    let tray = match TrayController::new(initial_tray_visible) {
        Ok(t) => Some(t),
        Err(err) => {
            logger::log_error(&format!("[Tray] 创建系统托盘失败: {}", err));
            None
        }
    };

    let ctrl = AppController::new(tray, initial_tray_visible);
    MAIN_CONTROLLER.with(|slot| {
        *slot.borrow_mut() = Some(ctrl.clone());
    });

    // 3. 注册全局事件处理器（自动冲刷注册前暂存在事件总线中的早期管道转发事件）
    crate::events::register_event_handler(std::sync::Arc::new(|event| {
        on_ui_thread(move |rc| AppController::handle_event(rc, event));
    }));

    // 4. 启动顶栏原生跟随悬浮窗追踪器（按开关启停，关闭时不空转定时器）
    if cfg.capsule_enabled {
        AppController::start_floating_bar_tracker(&ctrl);
    }

    // 5. 启动期串行合并同步快捷方式（含剥离历史调试端口残留）、按开关同步纯 Hook、清理过期崩溃临时文件并拉起后台服务
    let follow_launch = cfg.launch_with_antigravity;
    let hook_enabled = cfg.hook_account_enabled;
    std::thread::spawn(move || {
        crate::modules::process::sync_startup_shortcuts(follow_launch);
        if let Err(err) = agy_command::sync_global_account_command_files(hook_enabled) {
            logger::log_warn(&format!("[AgyCommand] 同步全局 /account Hook 配置失败: {}", err));
        }
        if let Ok(data_dir) = crate::modules::data_paths::resolve_data_dir() {
            let max_age = Duration::from_secs(86_400);
            let _ = crate::modules::atomic_write::cleanup_stale_temp_files(&data_dir, max_age);
            let _ = crate::modules::atomic_write::cleanup_stale_temp_files(
                &data_dir.join("accounts"),
                max_age,
            );
        }
    });

    crate::modules::antigravity_capsule::start_capsule_service();
    service::start_background_schedulers();

    // 6. 处理启动模式：命令行切号 / 跟随启动（静默后台）或正常显窗
    if let Some(account_id) = initial_switch_account_id {
        service::spawn_delayed_cli_account_switch(account_id);
    } else if launch_antigravity_mode {
        service::spawn(async {
            if let Err(err) = service::launch_antigravity_client().await {
                logger::log_warn(&format!(
                    "[Launch] 跟随启动拉起 Antigravity 失败: {}",
                    err
                ));
            }
        });
    } else {
        AppController::ensure_and_show_window(&ctrl);
    }

    // 6. 持续运行 Slint 事件循环（关窗释放窗口后仍保持托盘与后台服务常驻，直至显式退出）
    if let Err(err) = slint::run_event_loop_until_quit() {
        logger::log_error(&format!("[UI] Slint 事件循环异常退出: {}", err));
    }

    MAIN_CONTROLLER.with(|slot| {
        *slot.borrow_mut() = None;
    });
    crate::modules::telegram::shutdown_telegram();
    crate::modules::token_usage::shutdown_background_sync();
    crate::modules::antigravity_capsule::shutdown_capsule_sync();
    logger::shutdown_logger();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_short_version_handles_two_three_and_prerelease() {
        assert_eq!(format_short_version("1.0"), "1.0");
        assert_eq!(format_short_version("1.0.0"), "1.0");
        assert_eq!(format_short_version("1.0.0-beta.1"), "1.0");
        assert_eq!(format_short_version("2.1.0"), "2.1");
    }

    #[test]
    fn compute_responsive_grid_cols_matches_breakpoints() {
        assert_eq!(compute_responsive_grid_cols(480.0), 1);
        assert_eq!(compute_responsive_grid_cols(519.9), 1);
        assert_eq!(compute_responsive_grid_cols(520.0), 2);
        assert_eq!(compute_responsive_grid_cols(560.0), 2);
        assert_eq!(compute_responsive_grid_cols(759.9), 2);
        assert_eq!(compute_responsive_grid_cols(760.0), 3);
        assert_eq!(compute_responsive_grid_cols(979.9), 3);
        assert_eq!(compute_responsive_grid_cols(980.0), 4);
        assert_eq!(compute_responsive_grid_cols(1600.0), 4);
    }

    #[test]
    fn compute_grid_drag_target_index_tracks_row_and_col_moves() {
        assert_eq!(compute_grid_drag_target_index(0, 6, 4, 0, 0), None);
        assert_eq!(compute_grid_drag_target_index(0, 6, 4, 1, 0), Some(1));
        assert_eq!(compute_grid_drag_target_index(0, 6, 4, 0, 1), Some(4));
        assert_eq!(compute_grid_drag_target_index(1, 6, 4, 2, 1), Some(5));
        assert_eq!(compute_grid_drag_target_index(5, 6, 4, -1, -1), Some(0));
        // 末行越界自动钳制到最后一个有效账号索引
        assert_eq!(compute_grid_drag_target_index(1, 6, 4, 2, 2), Some(5));
    }

    #[test]
    fn tray_visibility_auto_recovers_when_antigravity_exits() {
        // 未开启隐藏托盘：始终可见
        assert!(compute_effective_tray_visible(false, true, false));
        assert!(compute_effective_tray_visible(false, false, false));
        // 开启隐藏托盘且客户端运行中：隐藏
        assert!(!compute_effective_tray_visible(true, true, false));
        // 开启隐藏托盘且处于切号/原生登录重启过渡期：保持隐藏防闪烁
        assert!(!compute_effective_tray_visible(true, false, true));
        // 开启隐藏托盘但客户端已退出：自动取消隐藏恢复托盘防失联
        assert!(compute_effective_tray_visible(true, false, false));
    }

    #[test]
    fn cache_countdown_display_tracks_idle_normal_expiring_and_expired_states() {
        // 无缓存 / 零时间戳 -> "--" 且不预警
        assert_eq!(compute_cache_countdown_display(None, 1000), ("--".to_string(), false));
        assert_eq!(compute_cache_countdown_display(Some(0), 1000), ("--".to_string(), false));
        // 刚回复完成（含时钟轻微回拨保护） -> "5:00" 且不预警
        assert_eq!(compute_cache_countdown_display(Some(1000), 1000), ("5:00".to_string(), false));
        assert_eq!(compute_cache_countdown_display(Some(1010), 1000), ("5:00".to_string(), false));
        // 正常倒计时区间（剩余 > 60s）
        assert_eq!(compute_cache_countdown_display(Some(1000), 1028), ("4:32".to_string(), false));
        assert_eq!(compute_cache_countdown_display(Some(1000), 1239), ("1:01".to_string(), false));
        // 最后 1 分钟（1:00 ~ 0:01）触发胶囊背景预警
        assert_eq!(compute_cache_countdown_display(Some(1000), 1240), ("1:00".to_string(), true));
        assert_eq!(compute_cache_countdown_display(Some(1000), 1299), ("0:01".to_string(), true));
        // 到达或超过 300s -> "已过期" 且取消背景预警
        assert_eq!(compute_cache_countdown_display(Some(1000), 1300), ("已过期".to_string(), false));
        assert_eq!(compute_cache_countdown_display(Some(1000), 1800), ("已过期".to_string(), false));
    }
}
