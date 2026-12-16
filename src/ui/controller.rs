use crate::events::AppEvent;
use crate::models::Account;
use crate::modules::antigravity_capsule::{
    self, AutoSwitchCountdownSnapshot, CapsuleRuntimeStatus, FloatingBarSnapshot,
};
use crate::modules::config::{self, UserConfig};
use crate::modules::token_usage::UsageRange;
use crate::modules::logger;
use crate::platform::{
    floating_bar,
    native_floating_bar::{FloatingBarViewState, NativeFloatingOverlay, NativeMessageHost},
    tray::TrayController,
    window_state,
};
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

/// 切回 Slint 主线程访问控制器，避免跨线程传递 Rc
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

/// 版本号展示规则：正式发版（`patch == 0` 或仅两位 `major.minor`）显示 2 位（如 `1.3.0` → `"1.3"`）；
/// 内部调试补丁版（非零 `patch`）显示完整 3 位（如 `1.3.5` → `"1.3.5"`）。
pub fn format_short_version(full: &str) -> String {
    let core = full
        .split(['-', '+'])
        .next()
        .unwrap_or(full)
        .trim();
    let mut parts = core.split('.');
    match (parts.next(), parts.next(), parts.next()) {
        (Some(major), Some(minor), Some(patch))
            if !major.is_empty() && !minor.is_empty() && !patch.is_empty() =>
        {
            if patch == "0" {
                format!("{}.{}", major, minor)
            } else {
                format!("{}.{}.{}", major, minor, patch)
            }
        }
        (Some(major), Some(minor), None) if !major.is_empty() && !minor.is_empty() => {
            format!("{}.{}", major, minor)
        }
        _ => core.to_string(),
    }
}

const PROMPT_CACHE_TTL_SECS: u64 = 300;
const PROMPT_CACHE_WARN_SECS: u64 = 60;

fn current_unix_epoch_sec() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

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

/// 开启「隐藏托盘」后仅在客户端运行或切号/原生登录过渡期隐藏；
/// 客户端真正退出时自动恢复托盘，避免用户失去呼出主窗口或退出程序的入口。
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

/// 剥离 UI 列表不需要的大字段（三端黑盒快照及 OAuth 令牌）以降低常驻内存，切号等操作按需实时读盘
fn strip_heavy_fields_for_ui(mut accounts: Vec<Account>) -> Vec<Account> {
    for acc in &mut accounts {
        acc.auth_snapshot = None;
        acc.token.access_token = String::new();
        acc.token.refresh_token = String::new();
        acc.token.id_token = None;
    }
    accounts
}

/// 单槽合并待保存的设置意图，避免连点设置项时直接丢弃后续意图
struct PendingSettingsSave {
    config: UserConfig,
    telegram_bot_token: Option<String>,
    success_text: Option<&'static str>,
}

/// 合并待保存的设置意图：保留最新配置，且若前序排队携带新的 Telegram Token 而本次未传，不丢失该 Token
fn coalesce_pending_settings_save(
    slot: &mut Option<PendingSettingsSave>,
    next: UserConfig,
    telegram_bot_token: Option<String>,
    success_text: Option<&'static str>,
) {
    let merged_token = match (slot.take(), telegram_bot_token) {
        (_, Some(tok)) => Some(tok),
        (Some(prev), None) => prev.telegram_bot_token,
        (None, None) => None,
    };
    *slot = Some(PendingSettingsSave {
        config: next,
        telegram_bot_token: merged_token,
        success_text,
    });
}

pub struct AppController {
    window: Option<AppWindow>,
    window_generation: u64,
    geometry_timer: Option<Timer>,
    countdown_timer: Option<Timer>,
    floating_overlay: Option<NativeFloatingOverlay>,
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
    auto_switch_countdown: Option<AutoSwitchCountdownSnapshot>,
    native_msg_host: Option<NativeMessageHost>,
    floating_bar_tracking: bool,
    cached_antigravity_pids: Vec<u32>,
    last_pid_refresh: Instant,
    pid_refresh_in_flight: bool,
    tray: Option<TrayController>,
    tray_effectively_visible: bool,
    accounts: Vec<Account>,
    current_account_id: Option<String>,
    accounts_reload_seq: u64,
    last_reported_corrupted_ids: Vec<String>,
    /// 上次渲染的卡片视图缓存，用于差量跳过重建并在拖拽起手时构建预览卡
    last_rendered_cards: Vec<AccountCardView>,
    /// 复用 Slint 行/管理列表模型，增量 `set_row_data` 更新并在关窗时清空释放内存
    account_rows_model: Rc<VecModel<AccountRowData>>,
    managed_accounts_model: Rc<VecModel<ManagedAccountItem>>,
    active_tab: i32,
    usage_range: UsageRange,
    usage_loading: bool,
    usage_refreshing: bool,
    usage_clearing: bool,
    usage_overview: UsageOverviewView,
    last_rendered_usage_groups: Vec<UsageAccountGroupView>,
    usage_collapsed_overrides: std::collections::HashMap<String, bool>,
    usage_last_current_id: Option<String>,
    /// 仅在统计页激活时填充，切走或关窗即清空以释放内存
    usage_account_groups_model: Rc<VecModel<UsageAccountGroupItem>>,
    grid_cols: usize,
    last_rendered_grid_cols: usize,
    settings: UserConfig,
    last_committed_settings: UserConfig,
    pending_settings_save: Option<PendingSettingsSave>,
    capsule_status: CapsuleRuntimeStatus,
    launching_client: bool,
    refreshing_quota: bool,
    saving_settings: bool,
    testing_telegram: bool,
    telegram_token_loading: bool,
    telegram_token_load_seq: u64,
    switching_account_id: Option<String>,
    switching_stage: String,
    toast_seq: u64,
    toast_visible: bool,
    toast_kind: ToastKind,
    toast_text: String,
    show_account_manager_modal: bool,
    native_login_pending: bool,
    adding_account: bool,
    show_settings_modal: bool,
    is_maximized: bool,
}

impl AppController {
    pub fn new(tray: Option<TrayController>, initial_tray_visible: bool) -> Rc<RefCell<Self>> {
        let settings = crate::modules::config::get_user_config();
        let last_committed_settings = settings.clone();
        let capsule_status = antigravity_capsule::get_runtime_status();
        let floating_bar_snapshot = antigravity_capsule::get_latest_floating_bar_snapshot();

        let saved_win_state = window_state::load_main_window_state().unwrap_or_default();
        let initial_grid_cols = compute_responsive_grid_cols(saved_win_state.width);

        Rc::new(RefCell::new(Self {
            window: None,
            window_generation: 0,
            geometry_timer: None,
            countdown_timer: None,
            floating_overlay: None,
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
            auto_switch_countdown: None,
            native_msg_host: None,
            floating_bar_tracking: false,
            cached_antigravity_pids: Vec::new(),
            last_pid_refresh: Instant::now() - Duration::from_secs(10),
            pid_refresh_in_flight: false,
            tray,
            tray_effectively_visible: initial_tray_visible,
            accounts: Vec::new(),
            current_account_id: None,
            accounts_reload_seq: 0,
            last_reported_corrupted_ids: Vec::new(),
            last_rendered_cards: Vec::new(),
            account_rows_model: Rc::new(VecModel::default()),
            managed_accounts_model: Rc::new(VecModel::default()),
            active_tab: 0,
            usage_range: UsageRange::Today,
            usage_loading: false,
            usage_refreshing: false,
            usage_clearing: false,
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
            usage_last_current_id: None,
            usage_account_groups_model: Rc::new(VecModel::default()),
            grid_cols: initial_grid_cols,
            last_rendered_grid_cols: 0,
            settings,
            last_committed_settings,
            pending_settings_save: None,
            capsule_status,
            launching_client: false,
            refreshing_quota: false,
            saving_settings: false,
            testing_telegram: false,
            telegram_token_loading: false,
            telegram_token_load_seq: 0,
            switching_account_id: None,
            switching_stage: String::new(),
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
            crate::modules::account::ANTIGRAVITY_SWITCH_GATE.available_permits() == 0;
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

    fn resolve_floating_bar_dark_mode(&self) -> bool {
        match self.floating_bar_sampled_bg {
            Some((r, g, b)) => floating_bar::is_rgb_dark(r, g, b),
            None => self.resolve_dark_theme(),
        }
    }

    fn build_floating_bar_view_state(&self) -> FloatingBarViewState {
        let is_dark = self.resolve_floating_bar_dark_mode();
        let next_cache = compute_cache_countdown_display(
            self.floating_bar_snapshot.cache_updated_epoch_sec,
            current_unix_epoch_sec(),
        );

        let ctx = if self.floating_bar_snapshot.context_pct_text.trim().is_empty() {
            "--%"
        } else {
            self.floating_bar_snapshot.context_pct_text.as_str()
        };
        let tps = if self.floating_bar_snapshot.tps_text.trim().is_empty() {
            "0 tok/s"
        } else {
            self.floating_bar_snapshot.tps_text.as_str()
        };
        let countdown_text = match &self.auto_switch_countdown {
            Some(cd) => format!(
                "{} 耗尽 · {}s 后切至 {}",
                cd.exhausted_group, cd.remaining_secs, cd.target_display
            ),
            None => String::new(),
        };

        FloatingBarViewState {
            dark_mode: is_dark,
            compact_level: self.floating_bar_compact_level,
            compact_count_text: self.floating_bar_snapshot.compact_count.to_string(),
            context_pct_text: ctx.to_string(),
            cache_countdown_text: next_cache.0,
            cache_expiring: next_cache.1,
            tps_text: tps.to_string(),
            countdown_text,
        }
    }

    fn sync_floating_bar_data(&mut self) {
        if self.floating_overlay.is_none() {
            return;
        }
        let view = self.build_floating_bar_view_state();
        if let Some(ref mut overlay) = self.floating_overlay {
            overlay.update_state_if_visible(&view);
        }
    }

    fn hide_floating_tooltip(&mut self) {
        if let Some(ref mut overlay) = self.floating_overlay {
            overlay.hide_tooltip();
        }
    }

    fn hide_floating_bar_only(&mut self) {
        if let Some(ref mut overlay) = self.floating_overlay {
            overlay.hide_bar_and_tooltip();
        }
        self.floating_bar_visible = false;
        self.floating_bar_last_anchor = None;
        self.floating_bar_shrink_ticks = 0;
        self.floating_bar_probe_tick = 0;
        self.floating_bar_probing_fast = false;
    }

    fn take_floating_overlay_for_drop(&mut self) -> Option<NativeFloatingOverlay> {
        self.floating_bar_visible = false;
        self.floating_bar_last_anchor = None;
        self.floating_bar_sampled_bg = None;
        self.floating_bar_target_hwnd = None;
        self.floating_bar_slot = None;
        self.floating_bar_compact_level = 0;
        self.floating_bar_shrink_ticks = 0;
        self.floating_bar_probe_tick = 0;
        self.floating_bar_probing_fast = false;
        self.floating_overlay.take()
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

    fn sync_floating_bar_tick(ctrl: &Rc<RefCell<Self>>) {
        let should_track = {
            let st = ctrl.borrow();
            st.settings.capsule_enabled || st.auto_switch_countdown.is_some()
        };
        if !should_track {
            let overlay = {
                let mut st = ctrl.borrow_mut();
                st.stop_floating_bar_tracker();
                st.take_floating_overlay_for_drop()
            };
            drop(overlay);
            return;
        }

        Self::refresh_antigravity_pids_if_needed(ctrl, false);

        let (
            pids,
            bar_hwnd,
            tip_hwnd,
            excluded_from_capture,
            prev_target_hwnd,
            is_visible,
            last_anchor,
            sampled_bg,
            prev_slot,
            prev_compact_level,
            probing_fast,
            probe_tick,
            countdown_active,
        ) = {
            let st = ctrl.borrow();
            let bar_hwnd = st.floating_overlay.as_ref().and_then(|o| o.bar_hwnd());
            let tip_hwnd = st.floating_overlay.as_ref().and_then(|o| o.tooltip_hwnd());
            let excluded_from_capture = st
                .floating_overlay
                .as_ref()
                .is_some_and(|o| o.is_excluded_from_capture());
            (
                st.cached_antigravity_pids.clone(),
                bar_hwnd,
                tip_hwnd,
                excluded_from_capture,
                st.floating_bar_target_hwnd,
                st.floating_bar_visible,
                st.floating_bar_last_anchor,
                st.floating_bar_sampled_bg,
                st.floating_bar_slot,
                st.floating_bar_compact_level,
                st.floating_bar_probing_fast,
                st.floating_bar_probe_tick,
                st.auto_switch_countdown.is_some(),
            )
        };

        let mut last_target_hwnd = prev_target_hwnd;
        let geom_opt = floating_bar::resolve_foreground_antigravity_geometry(
            &pids,
            bar_hwnd,
            tip_hwnd,
            &mut last_target_hwnd,
        );
        ctrl.borrow_mut().floating_bar_target_hwnd = last_target_hwnd;

        let Some(geom) = geom_opt else {
            ctrl.borrow_mut().hide_floating_bar_only();
            return;
        };

        // 切换目标窗口时重置槽位与紧凑等级，避免沿用旧窗口布局并触发无遮挡全宽重探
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

        let should_probe = if geom.is_foreground {
            !is_visible || hwnd_changed || probing_fast || probe_tick.is_multiple_of(2)
        } else {
            effective_slot.is_none()
        };
        ctrl.borrow_mut().floating_bar_probe_tick = probe_tick.wrapping_add(1);

        let mut probed_unmasked_bg = false;
        if should_probe {
            let visible_bar_span = if is_visible && !hwnd_changed && !excluded_from_capture {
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
                                let next_top_offset = if (metrics.top_offset_logical
                                    - cur.top_offset_logical)
                                    .abs()
                                    >= 1.0
                                {
                                    metrics.top_offset_logical
                                } else {
                                    cur.top_offset_logical
                                };
                                floating_bar::TopBarSlotMetrics {
                                    right_margin_logical: next_right_margin,
                                    available_width_logical: avail,
                                    split_anchored: metrics.split_anchored,
                                    top_offset_logical: next_top_offset,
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

                        if visible_bar_span.is_none() || st.floating_bar_sampled_bg.is_none() {
                            if st.floating_bar_sampled_bg != Some(bg_rgb) {
                                st.floating_bar_sampled_bg = Some(bg_rgb);
                            }
                            if visible_bar_span.is_none() {
                                probed_unmasked_bg = true;
                            }
                        }
                    }
                }
            }
        }

        let Some(slot) = effective_slot else {
            ctrl.borrow_mut().hide_floating_bar_only();
            return;
        };

        // 先对已知/最小右端锚点做 Z 序遮挡判定，被更高窗口遮挡时直接跳过文本测量与跨进程标题读取
        let pre_occlusion_anchor = if is_visible && !hwnd_changed {
            last_anchor
        } else if !countdown_active {
            floating_bar::compute_top_bar_anchor_rect_with_right_margin(
                geom.client_left,
                geom.client_top,
                geom.client_width,
                geom.client_height,
                geom.dpi,
                44.0,
                floating_bar::FLOATING_BAR_HEIGHT_LOGICAL,
                slot.right_margin_logical,
                slot.top_offset_logical,
            )
        } else {
            None
        };
        if let Some(pre_anchor) = pre_occlusion_anchor {
            if floating_bar::is_rect_occluded_by_higher_window(
                geom.hwnd,
                pre_anchor,
                bar_hwnd,
                tip_hwnd,
            ) {
                ctrl.borrow_mut().hide_floating_bar_only();
                return;
            }
        }

        // 涉及 AppController 的回调须经 on_ui_thread 异步投递，避免 WndProc 内发生 RefCell 重入
        {
            let mut st = ctrl.borrow_mut();
            if st.floating_overlay.is_none() {
                match NativeFloatingOverlay::new(
                    || {
                        on_ui_thread(|rc| {
                            rc.borrow_mut().hide_floating_tooltip();
                            AppController::ensure_and_show_window(rc);
                        });
                    },
                    || {
                        service::cancel_auto_switch_countdown();
                    },
                ) {
                    Ok(overlay) => {
                        st.floating_overlay = Some(overlay);
                    }
                    Err(err) => {
                        logger::log_warn(&format!("[FloatingBar] 创建原生顶栏悬浮窗失败: {}", err));
                        return;
                    }
                }
            }
        }

        let mut view_state = ctrl.borrow().build_floating_bar_view_state();

        let (exact_w, effective_right_margin) = if countdown_active {
            let cd_w = ctrl
                .borrow()
                .floating_overlay
                .as_ref()
                .map(|o| o.measure_countdown_width(&view_state.countdown_text, geom.dpi))
                .unwrap_or(180.0);
            let scale = (geom.dpi.max(96) as f64) / 96.0;
            let client_logical_w = (geom.client_width as f64) / scale;
            let max_rm = (client_logical_w - cd_w - 12.0).max(40.0);
            (cd_w, slot.right_margin_logical.min(max_rm))
        } else {
            let tier_widths = ctrl
                .borrow()
                .floating_overlay
                .as_ref()
                .map(|o| o.measure_tier_widths(&view_state, geom.dpi))
                .unwrap_or([200.0, 168.0, 96.0, 52.0]);
            let Some((chosen_lvl, chosen_w)) = floating_bar::select_compact_level(
                slot.available_width_logical,
                cur_compact_level,
                tier_widths,
            ) else {
                let mut st = ctrl.borrow_mut();
                st.floating_bar_compact_level = 3;
                st.hide_floating_bar_only();
                return;
            };
            view_state.compact_level = chosen_lvl;
            if chosen_lvl != cur_compact_level {
                let mut st = ctrl.borrow_mut();
                st.floating_bar_compact_level = chosen_lvl;
                st.hide_floating_tooltip();
            }
            (chosen_w, slot.right_margin_logical)
        };

        let Some(final_anchor) = floating_bar::compute_top_bar_anchor_rect_with_right_margin(
            geom.client_left,
            geom.client_top,
            geom.client_width,
            geom.client_height,
            geom.dpi,
            exact_w,
            floating_bar::FLOATING_BAR_HEIGHT_LOGICAL,
            effective_right_margin,
            slot.top_offset_logical,
        ) else {
            let mut st = ctrl.borrow_mut();
            st.floating_bar_compact_level = 3;
            st.hide_floating_bar_only();
            return;
        };

        // 隐藏转可见或尺寸/位置变化时，对最终精确锚点补验一次 Z 序遮挡，防止左延区域穿模
        if Some(final_anchor) != pre_occlusion_anchor {
            let (cur_bar_hwnd, cur_tip_hwnd) = {
                let st = ctrl.borrow();
                (
                    st.floating_overlay.as_ref().and_then(|o| o.bar_hwnd()),
                    st.floating_overlay.as_ref().and_then(|o| o.tooltip_hwnd()),
                )
            };
            if floating_bar::is_rect_occluded_by_higher_window(
                geom.hwnd,
                final_anchor,
                cur_bar_hwnd,
                cur_tip_hwnd,
            ) {
                ctrl.borrow_mut().hide_floating_bar_only();
                return;
            }
        }

        if let Some(title) = floating_bar::read_window_title(geom.hwnd) {
            antigravity_capsule::update_foreground_window_context(
                geom.hwnd,
                title,
                slot.split_anchored,
            );
        }

        // 仅在未由无遮挡条带直接给出背景色时，每 4 拍轻量采样顶栏邻近背景 RGB 驱动深浅色切换
        let has_sampled_bg = ctrl.borrow().floating_bar_sampled_bg.is_some();
        if !probed_unmasked_bg
            && (!is_visible || hwnd_changed || probe_tick.is_multiple_of(4) || !has_sampled_bg)
        {
            if let Some(sampled) = floating_bar::sample_top_bar_bg_rgb(geom, final_anchor) {
                let mut st = ctrl.borrow_mut();
                if st.floating_bar_sampled_bg != Some(sampled) {
                    st.floating_bar_sampled_bg = Some(sampled);
                    view_state.dark_mode =
                        floating_bar::is_rgb_dark(sampled.0, sampled.1, sampled.2);
                }
            }
        }

        let mut st = ctrl.borrow_mut();
        if let Some(ref mut overlay) = st.floating_overlay {
            overlay.sync_and_place(&view_state, final_anchor);
            st.floating_bar_visible = true;
            st.floating_bar_last_anchor = Some(final_anchor);
        }
    }

    fn stop_floating_bar_tracker(&mut self) {
        self.floating_bar_tracking = false;
        if let Some(ref mut host) = self.native_msg_host {
            host.stop_timer();
        }
    }

    pub fn start_floating_bar_tracker(ctrl: &Rc<RefCell<Self>>) {
        let mut st = ctrl.borrow_mut();
        if st.floating_bar_tracking {
            return;
        }
        if let Some(ref mut host) = st.native_msg_host {
            host.start_timer(120);
            st.floating_bar_tracking = true;
        }
    }

    /// 仅在主窗口打开期间挂载 10s 定时器，驱动本地倒计时与过点「已重置」刷新，关窗即销毁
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
        win.set_usage_loading(self.usage_loading);
        win.set_usage_refreshing(self.usage_refreshing);
        win.set_usage_clearing(self.usage_clearing);
        win.set_usage_overview(to_slint_usage_overview(&self.usage_overview));
        win.set_client_running(self.capsule_status.antigravity_running);
        win.set_hub_connected(self.capsule_status.hub_connected);
        win.set_auto_rotate_tripped(self.capsule_status.auto_rotate_tripped);
        win.set_launching_client(self.launching_client);
        win.set_any_switching(self.switching_account_id.is_some());
        win.set_refreshing_quota(self.refreshing_quota);
        win.set_account_count(self.accounts.len() as i32);
        win.set_grid_cols(self.grid_cols as i32);

        let cards = presenter::build_account_cards(
            &self.accounts,
            self.current_account_id.as_deref(),
            self.switching_account_id.as_deref(),
            (!self.switching_stage.is_empty()).then_some(self.switching_stage.as_str()),
        );

        // 拖拽进行中或卡片内容与列数均未变化时不重建 `account_rows`，避免打断指针抓取与抖动
        let is_dragging = win.get_dragging_index() >= 0;
        let cards_changed = self.last_rendered_cards != cards;
        let cols_changed = self.last_rendered_grid_cols != self.grid_cols;
        if !is_dragging && (cards_changed || cols_changed) {
            sync_account_rows_model(&self.account_rows_model, &cards, self.grid_cols);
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
                self.last_rendered_cards = cards;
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
        win.set_setting_telegram_enabled(self.settings.telegram_enabled);
        win.set_setting_telegram_token_loading(self.telegram_token_loading);
        win.set_testing_telegram(self.testing_telegram);
        win.set_setting_hide_tray(self.settings.hide_tray);
        win.set_setting_launch_with_antigravity(self.settings.launch_with_antigravity);
        win.set_saving_settings(self.saving_settings);
    }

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
                crate::modules::token_usage::query_summary(range)
            })
            .await
            .ok();
            on_ui_thread(move |rc| {
                let mut st = rc.borrow_mut();
                let Some(summary) = summary else {
                    if st.usage_range == range && st.usage_loading {
                        st.usage_loading = false;
                        if let Some(ref win) = st.window {
                            win.set_usage_loading(false);
                        }
                    }
                    return;
                };
                if st.window.is_none() || st.active_tab != 1 || st.usage_range != summary.range {
                    return;
                }
                st.usage_loading = false;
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
                    win.set_usage_clearing(st.usage_clearing);
                    win.set_usage_loading(false);
                }
            });
        });
    }

    /// 异步读取磁盘账号列表并回写主线程，通过单调序号防止旧请求乱序覆盖最新状态
    fn reload_accounts_async(ctrl: &Rc<RefCell<Self>>) {
        let req_seq = {
            let mut st = ctrl.borrow_mut();
            st.accounts_reload_seq = st.accounts_reload_seq.wrapping_add(1);
            st.accounts_reload_seq
        };
        service::spawn(async move {
            let res = tokio::task::spawn_blocking(|| {
                let accounts = strip_heavy_fields_for_ui(service::list_accounts_sync()?);
                let current_id = service::get_current_account_id_sync().ok().flatten();
                let skipped_corrupted = service::get_skipped_corrupted_account_ids_sync();
                Ok::<(Vec<Account>, Option<String>, Vec<String>), String>((
                    accounts,
                    current_id,
                    skipped_corrupted,
                ))
            })
            .await;

            on_ui_thread(move |rc| match res {
                Ok(Ok((accounts, current_id, skipped_corrupted))) => {
                    let (should_reload_usage, corrupted_toast) = {
                        let mut st = rc.borrow_mut();
                        if st.accounts_reload_seq != req_seq {
                            return;
                        }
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
                        let toast_msg = if skipped_corrupted != st.last_reported_corrupted_ids {
                            st.last_reported_corrupted_ids = skipped_corrupted.clone();
                            if !skipped_corrupted.is_empty() {
                                let sample = skipped_corrupted
                                    .iter()
                                    .take(2)
                                    .map(|id| format!("{}.json", id))
                                    .collect::<Vec<_>>()
                                    .join("、");
                                Some(format!(
                                    "检测到 {} 个账号详情文件损坏已跳过（{}），可前往账号管理重新导入",
                                    skipped_corrupted.len(),
                                    sample
                                ))
                            } else {
                                None
                            }
                        } else {
                            None
                        };
                        st.sync_ui();
                        (st.window.is_some() && st.active_tab == 1, toast_msg)
                    };
                    if let Some(msg) = corrupted_toast {
                        AppController::show_toast(rc, ToastKind::Error, msg);
                    }
                    if should_reload_usage {
                        AppController::reload_usage_async(rc);
                    }
                }
                Ok(Err(err)) => {
                    if rc.borrow().accounts_reload_seq != req_seq {
                        return;
                    }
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

    fn clear_rendered_ui_models(&mut self) {
        self.last_rendered_cards = Vec::new();
        self.last_rendered_grid_cols = 0;
        self.account_rows_model.set_vec(Vec::new());
        self.managed_accounts_model.set_vec(Vec::new());
        self.last_rendered_usage_groups.clear();
        self.usage_account_groups_model.set_vec(Vec::new());
    }

    fn reset_transient_modal_states(&mut self, cancel_native_login: bool) {
        if cancel_native_login && self.native_login_pending {
            service::cancel_native_login_capture();
        }
        self.show_account_manager_modal = false;
        self.show_settings_modal = false;
        self.telegram_token_loading = false;
        self.telegram_token_load_seq = self.telegram_token_load_seq.wrapping_add(1);
    }

    /// 关窗即刻保存几何与复位弹窗，并在释放 `RefCell` 借用后按 generation 安全销毁旧窗口以彻底释放内存；
    /// 若系统托盘创建失败不可用，则退化为最小化到任务栏防失联（返回 `false` 阻止隐藏/销毁）
    fn request_close_and_destroy(ctrl: &Rc<RefCell<Self>>) -> bool {
        let no_tray_win = {
            let st = ctrl.borrow();
            if st.tray.is_none() {
                st.window.as_ref().map(|w| w.clone_strong())
            } else {
                None
            }
        };
        if let Some(win) = no_tray_win {
            window_state::minimize_window(win.window());
            Self::show_toast(
                ctrl,
                ToastKind::Info,
                "系统托盘不可用，已最小化至任务栏（可在设置页退出程序）",
            );
            return false;
        }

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
                    st.clear_rendered_ui_models();
                    st.usage_loading = false;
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
        true
    }

    /// 唤醒主窗口（已销毁则按需重建）；所有 show / 窗口置顶与几何应用均在 RefCell 借用外执行以防重入
    pub fn ensure_and_show_window(ctrl: &Rc<RefCell<Self>>) {
        let existing_win = {
            let st = ctrl.borrow();
            st.window.as_ref().map(|w| w.clone_strong())
        };

        if let Some(win) = existing_win {
            let maximized = window_state::is_maximized(win.window());
            {
                let mut st = ctrl.borrow_mut();
                if !st.saving_settings {
                    let latest = crate::modules::config::get_user_config();
                    st.settings = latest.clone();
                    st.last_committed_settings = latest;
                }
                st.is_maximized = maximized;
                st.sync_ui();
            }
            let _ = win.show();
            window_state::bring_to_front(win.window());
            Self::ensure_countdown_timer(ctrl);
            Self::reload_accounts_async(ctrl);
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

        let saved_state = window_state::load_main_window_state().unwrap_or_default();

        bind_window_callbacks(&win, ctrl);
        window_state::preset_initial_size(win.window(), &saved_state);
        let win_handle = win.clone_strong();

        let gen = {
            let mut st = ctrl.borrow_mut();
            st.window_generation = st.window_generation.wrapping_add(1);
            st.last_rendered_cards.clear();
            st.last_rendered_grid_cols = 0;
            st.grid_cols = compute_responsive_grid_cols(saved_state.width);
            st.is_maximized = saved_state.maximized;
            if st.active_tab == 1 {
                st.usage_loading = true;
            }
            win.set_account_rows(ModelRc::from(st.account_rows_model.clone()));
            win.set_managed_accounts(ModelRc::from(st.managed_accounts_model.clone()));
            win.set_usage_account_groups(ModelRc::from(st.usage_account_groups_model.clone()));
            st.window = Some(win);
            st.sync_ui();
            st.window_generation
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
                        let applied = window_state::apply_hwnd_geometry(w.window(), &saved_state);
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

        Self::ensure_countdown_timer(ctrl);
        Self::reload_accounts_async(ctrl);
        Self::reload_usage_async(ctrl);
    }

    pub fn handle_event(ctrl: &Rc<RefCell<Self>>, event: AppEvent) {
        match event {
            AppEvent::AccountsChanged => {
                // `reload_accounts_async` 写回最新当前账号与切号时间戳后会自动串行触发统计页刷新，消除竞态
                Self::reload_accounts_async(ctrl);
            }
            AppEvent::SwitchProgressChanged {
                account_id,
                stage_text,
            } => {
                let mut st = ctrl.borrow_mut();
                if st.switching_account_id.as_deref() == Some(account_id.as_str())
                    && st.switching_stage != stage_text
                {
                    st.switching_stage = stage_text;
                    st.sync_ui();
                }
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
            AppEvent::AutoSwitchCountdownChanged(next_cd) => {
                let (should_start, drop_overlay) = {
                    let mut st = ctrl.borrow_mut();
                    st.auto_switch_countdown = next_cd;
                    st.hide_floating_tooltip();
                    st.sync_floating_bar_data();
                    if st.auto_switch_countdown.is_some() {
                        (true, None)
                    } else if !st.settings.capsule_enabled {
                        st.stop_floating_bar_tracker();
                        (false, st.take_floating_overlay_for_drop())
                    } else {
                        (false, None)
                    }
                };
                if let Some(overlay) = drop_overlay {
                    drop(overlay);
                } else if should_start {
                    Self::start_floating_bar_tracker(ctrl);
                    Self::sync_floating_bar_tick(ctrl);
                } else {
                    Self::sync_floating_bar_tick(ctrl);
                }
            }
            AppEvent::TaskbarRecreated => {
                let mut st = ctrl.borrow_mut();
                let switch_or_login_busy =
                    crate::modules::account::ANTIGRAVITY_SWITCH_GATE.available_permits() == 0;
                let desired = compute_effective_tray_visible(
                    st.settings.hide_tray,
                    st.capsule_status.antigravity_running,
                    switch_or_login_busy,
                );
                st.tray = None;
                match TrayController::new(desired) {
                    Ok(t) => {
                        st.tray = Some(t);
                        st.tray_effectively_visible = desired;
                        logger::log_info(&format!(
                            "[Tray] 检测到任务栏重建（TaskbarCreated），已自动恢复托盘图标 (visible={})",
                            desired
                        ));
                    }
                    Err(err) => {
                        logger::log_warn(&format!(
                            "[Tray] 任务栏重建后恢复托盘图标失败: {}",
                            err
                        ));
                    }
                }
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
                let (win_to_drop, overlay_to_drop, host_to_drop) = {
                    let mut st = ctrl.borrow_mut();
                    st.geometry_timer = None;
                    st.countdown_timer = None;
                    st.stop_floating_bar_tracker();
                    st.reset_transient_modal_states(true);
                    st.clear_rendered_ui_models();
                    st.tray = None;
                    let overlay = st.take_floating_overlay_for_drop();
                    (st.window.take(), overlay, st.native_msg_host.take())
                };
                drop(host_to_drop);
                drop(overlay_to_drop);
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
        switching_stage: SharedString::from(view.switching_stage.as_str()),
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

fn sync_account_rows_model(
    model: &VecModel<AccountRowData>,
    cards: &[AccountCardView],
    cols: usize,
) {
    let cols = cols.clamp(1, 4);
    let new_len = cards.len().div_ceil(cols);
    let old_len = model.row_count();

    for (row_idx, chunk) in cards.chunks(cols).enumerate() {
        let next_count = chunk.len() as i32;
        let mut next_cards = Vec::with_capacity(cols);
        for view in chunk {
            next_cards.push(to_slint_card(view));
        }
        while next_cards.len() < cols {
            next_cards.push(AccountCardData::default());
        }

        if row_idx < old_len {
            let unchanged = model.row_data(row_idx).is_some_and(|existing| {
                existing.count == next_count
                    && existing.cards.row_count() == next_cards.len()
                    && next_cards
                        .iter()
                        .enumerate()
                        .all(|(i, c)| existing.cards.row_data(i).as_ref() == Some(c))
            });
            if !unchanged {
                model.set_row_data(
                    row_idx,
                    AccountRowData {
                        count: next_count,
                        cards: ModelRc::new(VecModel::from(next_cards)),
                    },
                );
            }
        } else {
            model.push(AccountRowData {
                count: next_count,
                cards: ModelRc::new(VecModel::from(next_cards)),
            });
        }
    }
    while model.row_count() > new_len {
        model.remove(model.row_count() - 1);
    }
}

fn dispatch_settings_save(
    next: UserConfig,
    telegram_bot_token: Option<String>,
    success_text: Option<&'static str>,
) {
    service::spawn(async move {
        let res = service::save_app_settings(next, telegram_bot_token).await;
        on_ui_thread(move |rc| {
            let (next_queued, tray_err, need_start_floating) = {
                let mut st = rc.borrow_mut();
                if let Ok(ref saved) = res {
                    st.last_committed_settings = saved.clone();
                }
                if let Some(queued) = st.pending_settings_save.take() {
                    (Some(queued), None, false)
                } else {
                    st.saving_settings = false;
                    match &res {
                        Ok(saved) => {
                            st.settings = saved.clone();
                            let need_start =
                                saved.capsule_enabled && !st.floating_bar_tracking;
                            let t_err = st.reconcile_tray_visibility().err();
                            st.sync_ui();
                            (None, t_err, need_start)
                        }
                        Err(_) => {
                            st.settings = st.last_committed_settings.clone();
                            let need_start =
                                st.settings.capsule_enabled && !st.floating_bar_tracking;
                            st.sync_ui();
                            (None, None, need_start)
                        }
                    }
                }
            };

            if let Some(queued) = next_queued {
                if let Err(err) = res {
                    logger::log_warn(&format!(
                        "[Settings] 合并队列中前序保存失败，继续尝试最新配置: {}",
                        err
                    ));
                }
                dispatch_settings_save(
                    queued.config,
                    queued.telegram_bot_token,
                    queued.success_text,
                );
                return;
            }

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

fn apply_settings_with_token(
    ctrl: &Rc<RefCell<AppController>>,
    next: UserConfig,
    telegram_bot_token: Option<String>,
    success_text: Option<&'static str>,
) {
    let should_dispatch = {
        let mut st = ctrl.borrow_mut();
        st.settings = next.clone();
        st.sync_ui();
        if st.saving_settings {
            coalesce_pending_settings_save(
                &mut st.pending_settings_save,
                next.clone(),
                telegram_bot_token.clone(),
                success_text,
            );
            false
        } else {
            st.saving_settings = true;
            true
        }
    };
    if should_dispatch {
        dispatch_settings_save(next, telegram_bot_token, success_text);
    }
}

fn apply_settings(
    ctrl: &Rc<RefCell<AppController>>,
    next: UserConfig,
    success_text: Option<&'static str>,
) {
    apply_settings_with_token(ctrl, next, None, success_text);
}

fn bind_window_callbacks(win: &AppWindow, ctrl: &Rc<RefCell<AppController>>) {
    {
        let weak = Rc::downgrade(ctrl);
        win.window().on_close_requested(move || {
            if let Some(rc) = weak.upgrade() {
                if !AppController::request_close_and_destroy(&rc) {
                    return CloseRequestResponse::KeepWindowShown;
                }
            }
            CloseRequestResponse::HideWindow
        });
    }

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
            // 同步最大化态，覆盖 Win11 贴边缩放（Aero Snap）等非标题栏按钮触发的场景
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

    // 标题栏 Win32 窗口操作须在 RefCell 借用外执行，防止同步消息回调重入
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
                let _ = AppController::request_close_and_destroy(&rc);
            }
        });
    }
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
                    st.usage_loading = false;
                    st.last_rendered_usage_groups.clear();
                    st.usage_account_groups_model.set_vec(Vec::new());
                } else {
                    st.usage_loading = true;
                }
                if let Some(ref w) = st.window {
                    w.set_active_tab(next_tab);
                    w.set_usage_loading(st.usage_loading);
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
                st.usage_loading = true;
                if let Some(ref w) = st.window {
                    w.set_usage_range(next_range.to_index());
                    w.set_usage_loading(true);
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
                if st.usage_refreshing || st.usage_clearing {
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
        win.on_usage_clear_clicked(move || {
            let Some(rc) = weak.upgrade() else { return };
            {
                let mut st = rc.borrow_mut();
                if st.usage_clearing || st.usage_refreshing {
                    return;
                }
                st.usage_clearing = true;
                if let Some(ref w) = st.window {
                    w.set_usage_clearing(true);
                }
            }
            service::spawn(async move {
                let res = crate::service::clear_token_usage().await;
                on_ui_thread(move |rc| {
                    {
                        let mut st = rc.borrow_mut();
                        st.usage_clearing = false;
                        if let Some(ref w) = st.window {
                            w.set_usage_clearing(false);
                        }
                    }
                    match res {
                        Ok(()) => {
                            AppController::reload_usage_async(rc);
                            AppController::show_toast(rc, ToastKind::Success, "已清空用量统计");
                        }
                        Err(err) => {
                            AppController::reload_usage_async(rc);
                            AppController::show_toast(
                                rc,
                                ToastKind::Error,
                                format!("清空用量统计失败：{}", err),
                            );
                        }
                    }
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

    {
        let weak = Rc::downgrade(ctrl);
        win.on_reset_auto_rotate_clicked(move || {
            let Some(rc) = weak.upgrade() else { return };
            service::reset_auto_rotate_circuit_breaker();
            {
                let mut st = rc.borrow_mut();
                st.capsule_status.auto_rotate_tripped = false;
                st.sync_ui();
            }
            AppController::show_toast(&rc, ToastKind::Success, "已恢复自动切号监控");
        });
    }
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
                let seq = {
                    let mut st = rc.borrow_mut();
                    if !st.saving_settings {
                        let latest = crate::modules::config::get_user_config();
                        st.settings = latest.clone();
                        st.last_committed_settings = latest;
                    }
                    st.show_settings_modal = true;
                    st.telegram_token_loading = true;
                    st.telegram_token_load_seq = st.telegram_token_load_seq.wrapping_add(1);
                    if let Some(ref w) = st.window {
                        w.set_setting_telegram_bot_token(SharedString::new());
                        w.set_setting_telegram_chat_id(SharedString::from(
                            st.settings.telegram_chat_id.as_str(),
                        ));
                    }
                    st.sync_ui();
                    st.telegram_token_load_seq
                };
                service::spawn(async move {
                    let tg_token =
                        tokio::task::spawn_blocking(crate::modules::config::get_telegram_bot_token)
                            .await
                            .unwrap_or_default();
                    on_ui_thread(move |rc| {
                        let mut st = rc.borrow_mut();
                        if st.telegram_token_load_seq != seq {
                            return;
                        }
                        st.telegram_token_loading = false;
                        if st.show_settings_modal {
                            if let Some(ref w) = st.window {
                                w.set_setting_telegram_bot_token(SharedString::from(
                                    tg_token.as_str(),
                                ));
                                w.set_setting_telegram_token_loading(false);
                            }
                        }
                    });
                });
            }
            service::schedule_capsule_status_probe(Duration::from_millis(0));
        });
    }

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
                st.switching_stage = "准备中...".to_string();
                st.sync_ui();
                email
            };
            service::spawn(async move {
                let res = service::switch_account(target_id).await;
                on_ui_thread(move |rc| {
                    {
                        let mut st = rc.borrow_mut();
                        st.switching_account_id = None;
                        st.switching_stage.clear();
                        st.sync_ui();
                    }
                    match res {
                        Ok(_) => AppController::show_toast(
                            rc,
                            ToastKind::Success,
                            format!("已切换至 {}，客户端已完成健康检查", target_email),
                        ),
                        Err(err) => {
                            AppController::reload_accounts_async(rc);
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
                let res = antigravity_capsule::request_force_quota_refresh().await;
                on_ui_thread(move |rc| {
                    {
                        let mut st = rc.borrow_mut();
                        st.refreshing_quota = false;
                        st.sync_ui();
                    }
                    match res {
                        Ok(msg) => {
                            AppController::reload_accounts_async(rc);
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
        let _ = crate::utils::open_external_url(&url);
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
                st.accounts_reload_seq = st.accounts_reload_seq.wrapping_add(1);
                if let Some(acc) = st.accounts.iter_mut().find(|a| a.id == acc_id) {
                    acc.enabled = next_enabled;
                }
                st.sync_ui();
            }
            service::spawn(async move {
                if let Err(err) = service::set_account_enabled(acc_id, next_enabled).await {
                    on_ui_thread(move |rc| {
                        AppController::reload_accounts_async(rc);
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
                st.accounts_reload_seq = st.accounts_reload_seq.wrapping_add(1);
                if let Some(acc) = st.accounts.iter_mut().find(|a| a.id == acc_id) {
                    acc.custom_label = Some(lbl.clone());
                }
                st.sync_ui();
            }
            service::spawn(async move {
                let res = service::update_account_label(acc_id, Some(lbl)).await;
                if let Err(err) = res {
                    on_ui_thread(move |rc| {
                        AppController::reload_accounts_async(rc);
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

    {
        let weak = Rc::downgrade(ctrl);
        win.on_drag_started(move |slot_idx| {
            let Some(rc) = weak.upgrade() else { return };
            let st = rc.borrow();
            let Some(ref w) = st.window else { return };
            let Ok(idx) = usize::try_from(slot_idx) else {
                return;
            };
            if idx >= st.accounts.len() {
                return;
            }
            let ghost_card = st
                .last_rendered_cards
                .get(idx)
                .map(to_slint_card)
                .unwrap_or_default();
            w.set_dragging_index(slot_idx);
            w.set_drag_over_index(slot_idx);
            w.set_dragging_account(ghost_card);
            w.set_drag_pointer_dx(0.0);
            w.set_drag_pointer_dy(0.0);
        });
    }
    {
        let weak = Rc::downgrade(ctrl);
        win.on_drag_pointer_moved(move |slot_idx, dx_px, dy_px| {
            let Some(rc) = weak.upgrade() else { return };
            let st = rc.borrow();
            let Some(ref w) = st.window else { return };
            if w.get_dragging_index() != slot_idx {
                return;
            }
            let Ok(source_idx) = usize::try_from(slot_idx) else {
                return;
            };
            if source_idx >= st.accounts.len() {
                return;
            }
            let stride_x = (w.get_drag_card_width() + 12.0).max(1.0);
            let stride_y = (w.get_drag_card_height() + 12.0).max(1.0);
            let delta_col = (dx_px / stride_x).round() as i32;
            let delta_row = (dy_px / stride_y).round() as i32;
            let target_idx = compute_grid_drag_target_index(
                source_idx,
                st.accounts.len(),
                st.grid_cols,
                delta_col,
                delta_row,
            );
            let next_over_idx = target_idx.map(|dst| dst as i32).unwrap_or(slot_idx);
            if w.get_drag_over_index() != next_over_idx {
                w.set_drag_over_index(next_over_idx);
            }
        });
    }
    {
        let weak = Rc::downgrade(ctrl);
        win.on_drag_finished(move || {
            let Some(rc) = weak.upgrade() else { return };
            let next_ids = {
                let mut st = rc.borrow_mut();
                let (from_raw, to_raw) = match st.window.as_ref() {
                    Some(w) => {
                        let f = w.get_dragging_index();
                        let t = w.get_drag_over_index();
                        w.set_dragging_index(-1);
                        w.set_drag_over_index(-1);
                        w.set_drag_card_width(0.0);
                        w.set_drag_card_height(0.0);
                        w.set_drag_pointer_dx(0.0);
                        w.set_drag_pointer_dy(0.0);
                        (f, t)
                    }
                    None => return,
                };
                let (Ok(from_idx), Ok(to_idx)) = (usize::try_from(from_raw), usize::try_from(to_raw))
                else {
                    st.sync_ui();
                    return;
                };
                if from_idx >= st.accounts.len()
                    || to_idx >= st.accounts.len()
                    || from_idx == to_idx
                {
                    // 拖放未改变顺序或列表已变更时也补一次 sync_ui，应用拖拽期间积压的后台刷新
                    st.sync_ui();
                    return;
                }
                let moved_acc = st.accounts.remove(from_idx);
                st.accounts.insert(to_idx, moved_acc);
                let ids: Vec<String> = st.accounts.iter().map(|a| a.id.clone()).collect();
                st.accounts_reload_seq = st.accounts_reload_seq.wrapping_add(1);
                st.sync_ui();
                ids
            };
            service::spawn(async move {
                if let Err(err) = service::reorder_accounts(next_ids).await {
                    on_ui_thread(move |rc| {
                        AppController::reload_accounts_async(rc);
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
            let target_id = id.to_string();
            let target_email = email.to_string();
            {
                let mut st = rc.borrow_mut();
                if st.switching_account_id.is_some() || st.native_login_pending {
                    return;
                }
                let prev_len = st.accounts.len();
                st.accounts.retain(|a| a.id != target_id);
                if st.accounts.len() == prev_len {
                    return;
                }
                if st.current_account_id.as_deref() == Some(target_id.as_str()) {
                    st.current_account_id = None;
                }
                st.accounts_reload_seq = st.accounts_reload_seq.wrapping_add(1);
                st.sync_ui();
            }
            service::spawn(async move {
                let res = service::delete_account(target_id).await;
                on_ui_thread(move |rc| match res {
                    Ok(()) => AppController::show_toast(
                        rc,
                        ToastKind::Success,
                        format!("已删除账号 {}", target_email),
                    ),
                    Err(err) => {
                        AppController::reload_accounts_async(rc);
                        AppController::show_toast(
                            rc,
                            ToastKind::Error,
                            format!("删除账号失败: {}", err),
                        );
                    }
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

    {
        let weak = Rc::downgrade(ctrl);
        win.on_close_settings_modal(move || {
            if let Some(rc) = weak.upgrade() {
                let mut st = rc.borrow_mut();
                st.show_settings_modal = false;
                st.telegram_token_loading = false;
                st.telegram_token_load_seq = st.telegram_token_load_seq.wrapping_add(1);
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
            if let Err(err) = crate::utils::open_external_url("https://github.com/li5bo5") {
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

pub fn run_desktop_app(raw_args: Vec<String>) {
    logger::init_logger();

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

    let cfg = crate::modules::config::get_user_config();
    let launch_antigravity_mode = raw_args
        .iter()
        .any(|arg| arg == crate::platform::single_instance::LAUNCH_ANTIGRAVITY_ARG);

    logger::log_info(&format!(
        "AgyKit v{} (Slint 纯 Rust 原生版) 启动... (follow_launch={})",
        env!("CARGO_PKG_VERSION"),
        launch_antigravity_mode,
    ));

    // 系统托盘须在主线程创建，随事件循环响应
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

    // 原生 Win32 消息宿主：负责 TaskbarCreated 托盘自愈及模态拖动期间持续触发的 WM_TIMER；try_borrow 防止重入
    {
        let weak_for_timer = Rc::downgrade(&ctrl);
        let host = NativeMessageHost::new(
            move || {
                if let Some(rc) = weak_for_timer.upgrade() {
                    if rc.try_borrow().is_ok() {
                        AppController::sync_floating_bar_tick(&rc);
                    }
                }
            },
            || {
                crate::events::emit(AppEvent::TaskbarRecreated);
            },
        );
        ctrl.borrow_mut().native_msg_host = host;
    }

    // 须在 MAIN_CONTROLLER 就绪后注册：注册时会立即冲刷启动早期暂存的事件
    crate::events::register_event_handler(std::sync::Arc::new(|event| {
        on_ui_thread(move |rc| AppController::handle_event(rc, event));
    }));

    if cfg.capsule_enabled {
        AppController::start_floating_bar_tracker(&ctrl);
    }

    let follow_launch = cfg.launch_with_antigravity;
    std::thread::spawn(move || {
        crate::modules::process::sync_startup_shortcuts(follow_launch);
        crate::modules::account::cleanup_legacy_local_account_hook_files();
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

    if launch_antigravity_mode {
        AppController::reload_accounts_async(&ctrl);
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

    // 必须用 run_event_loop_until_quit：主窗口关闭销毁后仍需保持托盘与后台服务常驻，直至显式退出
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
    fn format_short_version_distinguishes_release_and_debug_patch_versions() {
        assert_eq!(format_short_version("1.0"), "1.0");
        assert_eq!(format_short_version("1.0.0"), "1.0");
        assert_eq!(format_short_version("1.0.0-beta.1"), "1.0");
        assert_eq!(format_short_version("2.1.0"), "2.1");
        assert_eq!(format_short_version("1.3.5"), "1.3.5");
        assert_eq!(format_short_version("1.3.5-rc.1"), "1.3.5");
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
        assert_eq!(compute_grid_drag_target_index(1, 6, 4, 2, 2), Some(5));
    }

    #[test]
    fn tray_visibility_auto_recovers_when_antigravity_exits() {
        assert!(compute_effective_tray_visible(false, true, false));
        assert!(compute_effective_tray_visible(false, false, false));
        assert!(!compute_effective_tray_visible(true, true, false));
        assert!(!compute_effective_tray_visible(true, false, true));
        assert!(compute_effective_tray_visible(true, false, false));
    }

    #[test]
    fn cache_countdown_display_tracks_idle_normal_expiring_and_expired_states() {
        assert_eq!(compute_cache_countdown_display(None, 1000), ("--".to_string(), false));
        assert_eq!(compute_cache_countdown_display(Some(0), 1000), ("--".to_string(), false));
        assert_eq!(compute_cache_countdown_display(Some(1000), 1000), ("5:00".to_string(), false));
        assert_eq!(compute_cache_countdown_display(Some(1010), 1000), ("5:00".to_string(), false));
        assert_eq!(compute_cache_countdown_display(Some(1000), 1028), ("4:32".to_string(), false));
        assert_eq!(compute_cache_countdown_display(Some(1000), 1239), ("1:01".to_string(), false));
        assert_eq!(compute_cache_countdown_display(Some(1000), 1240), ("1:00".to_string(), true));
        assert_eq!(compute_cache_countdown_display(Some(1000), 1299), ("0:01".to_string(), true));
        assert_eq!(compute_cache_countdown_display(Some(1000), 1300), ("已过期".to_string(), false));
        assert_eq!(compute_cache_countdown_display(Some(1000), 1800), ("已过期".to_string(), false));
    }

    #[test]
    fn coalesce_pending_settings_preserves_queued_telegram_token_and_latest_config() {
        let mut slot: Option<PendingSettingsSave> = None;

        let cfg1 = UserConfig {
            telegram_enabled: true,
            telegram_chat_id: "12345".to_string(),
            ..Default::default()
        };
        coalesce_pending_settings_save(
            &mut slot,
            cfg1,
            Some("bot-token-1".to_string()),
            Some("保存 TG"),
        );

        let cfg2 = UserConfig {
            telegram_enabled: true,
            telegram_chat_id: "12345".to_string(),
            theme: "dark".to_string(),
            ..Default::default()
        };
        coalesce_pending_settings_save(&mut slot, cfg2, None, None);

        let merged = slot.as_ref().expect("应保留排队设置");
        assert_eq!(merged.config.theme, "dark");
        assert_eq!(merged.telegram_bot_token.as_deref(), Some("bot-token-1"));
        assert_eq!(merged.success_text, None);

        let cfg3 = UserConfig {
            hide_tray: true,
            ..Default::default()
        };
        coalesce_pending_settings_save(
            &mut slot,
            cfg3,
            Some("bot-token-2".to_string()),
            Some("最新提示"),
        );
        let merged2 = slot.as_ref().expect("应更新为最新 Token");
        assert!(merged2.config.hide_tray);
        assert_eq!(merged2.telegram_bot_token.as_deref(), Some("bot-token-2"));
        assert_eq!(merged2.success_text, Some("最新提示"));
    }
}
