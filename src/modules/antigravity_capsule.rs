use crate::events::{self, AppEvent};
use rusqlite::{Connection, OpenFlags};
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, UNIX_EPOCH};
use tokio::sync::Notify;

#[derive(Debug, Clone)]
pub struct CapsuleRuntimeStatus {
    pub antigravity_running: bool,
    pub hub_connected: bool,
    pub auto_rotate_tripped: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FloatingBarSnapshot {
    pub compact_count: u32,
    pub context_pct_text: String,
    /// 当前活跃对话最近一次有效模型回复的 Unix 秒级时间戳（`None` 表示尚无缓存）
    pub cache_updated_epoch_sec: Option<u64>,
    pub tps_text: String,
}

impl Default for FloatingBarSnapshot {
    fn default() -> Self {
        Self {
            compact_count: 0,
            context_pct_text: "0%".to_string(),
            cache_updated_epoch_sec: None,
            tps_text: "0 tok/s".to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutoSwitchCountdownSnapshot {
    pub remaining_secs: u8,
    pub target_display: String,
    pub exhausted_group: String,
}

#[derive(Debug, Clone, Default)]
pub struct LocalLiveAccountSnapshot {
    pub email: Option<String>,
    pub display_name: Option<String>,
    pub quota: Option<crate::models::QuotaData>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct HubDaemonInfo {
    pid: u32,
    #[serde(default)]
    http_port: u16,
    #[serde(default)]
    csrf_token: String,
}

#[derive(Default, Clone)]
struct ConversationSnapshot {
    context_tokens: u64,
    max_context_tokens: u64,
    compact_count: u32,
    last_tps: f64,
    cache_updated_epoch_sec: Option<u64>,
    has_active_step: bool,
    latest_step15_idx: Option<i64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct SummaryRunHint {
    is_running: bool,
    last_user_input_step_index: Option<i64>,
}

type LastQuotaSyncRecord = (Instant, String, String, bool);
type SummaryActiveConvCache = Option<(String, Option<String>)>;

#[derive(Debug, Clone, PartialEq, Eq)]
struct ForegroundWindowContext {
    hwnd: isize,
    title: String,
    split_anchored: bool,
    last_left_pane_conv_id: Option<String>,
}

#[derive(Debug, Clone)]
struct PendingLiveReset {
    account_id: String,
    baseline_quota: crate::models::QuotaData,
    first_buckets: Vec<&'static str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QuotaApplyMode {
    LiveSessionPoll,
    AuthoritativeClientOverwrite,
    FlushBeforeSwitch,
}

#[derive(Default)]
struct ServiceRuntimeState {
    hub_connected: bool,
}

#[derive(Default)]
struct AutoRotateState {
    last_attempt: Option<Instant>,
    consecutive_failures: u32,
    tripped: bool,
    tripped_at: Option<Instant>,
    last_no_candidate_key: Option<(String, String)>,
    pending_token: Option<(u64, Arc<AtomicBool>)>,
    next_seq: u64,
}

static STARTED: AtomicBool = AtomicBool::new(false);
static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);
static FORCE_QUOTA_REFRESH_IN_FLIGHT: AtomicBool = AtomicBool::new(false);
static RUNTIME_STATE: OnceLock<Mutex<ServiceRuntimeState>> = OnceLock::new();
static WAKE_NOTIFY: OnceLock<Notify> = OnceLock::new();
static CONV_CACHE: OnceLock<Mutex<HashMap<String, (String, ConversationSnapshot)>>> = OnceLock::new();
static SUMMARY_ACTIVE_CONV_CACHE: OnceLock<Mutex<SummaryActiveConvCache>> = OnceLock::new();
static APP_STORAGE_SPLIT_CACHE: OnceLock<Mutex<Option<(String, String)>>> = OnceLock::new();
static FOREGROUND_WIN_CTX: OnceLock<Mutex<Option<ForegroundWindowContext>>> = OnceLock::new();
static PENDING_LIVE_RESET: OnceLock<Mutex<Option<PendingLiveReset>>> = OnceLock::new();
static AUTHORITATIVE_SYNCED_ACCOUNT_ID: OnceLock<Mutex<Option<String>>> = OnceLock::new();
static VERIFIED_LS_EMAIL: OnceLock<Mutex<Option<(Instant, String)>>> = OnceLock::new();
static LAST_QUOTA_SYNC: OnceLock<Mutex<Option<LastQuotaSyncRecord>>> = OnceLock::new();
static LAST_FORCE_QUOTA_REFRESH: OnceLock<Mutex<Option<Instant>>> = OnceLock::new();
static LAST_QUOTA_UNALIGNED_ATTEMPT: OnceLock<Mutex<Option<Instant>>> = OnceLock::new();
static LAST_FLOATING_SNAP: OnceLock<Mutex<FloatingBarSnapshot>> = OnceLock::new();
static AUTO_ROTATE_STATE: OnceLock<Mutex<AutoRotateState>> = OnceLock::new();
static AUTO_ROTATE_CANCEL_NOTIFY: OnceLock<Notify> = OnceLock::new();
static QUOTA_SYNC_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

const LS_QUOTA_SYNC_INTERVAL: Duration = Duration::from_secs(3);
const LS_QUOTA_IDLE_BACKOFF_INTERVAL: Duration = Duration::from_secs(20);
const LS_QUOTA_UNALIGNED_BACKOFF_INTERVAL: Duration = Duration::from_secs(12);
const AUTO_ROTATE_COOLDOWN: Duration = Duration::from_secs(60);
const AUTO_ROTATE_HALF_OPEN_PROBE_INTERVAL: Duration = Duration::from_secs(15 * 60);
const AUTO_ROTATE_COUNTDOWN_SECS: u8 = 10;
const HUB_RPC_DEFAULT_TIMEOUT: Duration = Duration::from_secs(3);
const HUB_RPC_FORCE_REFRESH_TIMEOUT: Duration = Duration::from_secs(8);
const HUB_RPC_SWITCH_FLUSH_FORCE_TIMEOUT: Duration = Duration::from_secs(3);

struct ForceRefreshGuard;

impl Drop for ForceRefreshGuard {
    fn drop(&mut self) {
        FORCE_QUOTA_REFRESH_IN_FLIGHT.store(false, Ordering::SeqCst);
    }
}

fn try_acquire_force_refresh_guard() -> Option<ForceRefreshGuard> {
    FORCE_QUOTA_REFRESH_IN_FLIGHT
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .ok()
        .map(|_| ForceRefreshGuard)
}

fn is_timed_force_refresh_due(
    last_force: Option<Instant>,
    now: Instant,
    refresh_minutes: u32,
) -> bool {
    if refresh_minutes == 0 {
        return false;
    }
    let interval = Duration::from_secs(u64::from(refresh_minutes) * 60);
    last_force.is_some_and(|ts| now.saturating_duration_since(ts) >= interval)
}

fn runtime_state() -> &'static Mutex<ServiceRuntimeState> {
    RUNTIME_STATE.get_or_init(|| Mutex::new(ServiceRuntimeState { hub_connected: false }))
}

fn wake_notify() -> &'static Notify {
    WAKE_NOTIFY.get_or_init(Notify::new)
}

fn auto_rotate_cancel_notify() -> &'static Notify {
    AUTO_ROTATE_CANCEL_NOTIFY.get_or_init(Notify::new)
}

fn format_masked_account_name(email_or_name: &str) -> String {
    let raw = email_or_name.trim();
    if raw.is_empty() {
        return "--".to_string();
    }
    let core = raw.split('@').next().unwrap_or(raw).trim();
    if core.is_empty() {
        return "--".to_string();
    }
    let chars: Vec<char> = core.chars().collect();
    if chars.len() >= 4 {
        let prefix: String = chars[..2].iter().collect();
        let suffix: String = chars[chars.len() - 2..].iter().collect();
        format!("{}**{}", prefix, suffix)
    } else if chars.len() >= 2 {
        let first = chars[0];
        let last = chars[chars.len() - 1];
        format!("{}**{}", first, last)
    } else {
        format!("{}**{}", chars[0], chars[0])
    }
}

/// 用户主动取消倒计时并写入冷却时间，避免立即重新触发自动切号
pub fn cancel_pending_auto_rotate_by_user() {
    let cancelled = if let Ok(mut st) = AUTO_ROTATE_STATE
        .get_or_init(|| Mutex::new(AutoRotateState::default()))
        .lock()
    {
        if let Some((_, flag)) = st.pending_token.take() {
            flag.store(true, Ordering::SeqCst);
            st.last_attempt = Some(Instant::now());
            true
        } else {
            false
        }
    } else {
        false
    };
    if cancelled {
        auto_rotate_cancel_notify().notify_waiters();
        events::emit(AppEvent::AutoSwitchCountdownChanged(None));
        crate::modules::logger::log_info(
            "[AutoRotate] 用户在顶栏悬浮窗取消了本次自动切号倒计时，进入 60s 冷却",
        );
    }
}

/// 静默中止进行中的倒计时（手动切号、关闭策略、原生登录或退出时调用，不写入冷却时间）
pub fn abort_pending_auto_rotate_silent() {
    let aborted = if let Ok(mut st) = AUTO_ROTATE_STATE
        .get_or_init(|| Mutex::new(AutoRotateState::default()))
        .lock()
    {
        if let Some((_, flag)) = st.pending_token.take() {
            flag.store(true, Ordering::SeqCst);
            true
        } else {
            false
        }
    } else {
        false
    };
    if aborted {
        auto_rotate_cancel_notify().notify_waiters();
        events::emit(AppEvent::AutoSwitchCountdownChanged(None));
    }
}

/// 返回 `(allowed, is_half_open_probe)`：熔断满 15 分钟后允许一次半开自愈试探
fn can_auto_rotate_attempt(
    tripped: bool,
    tripped_at: Option<Instant>,
    now: Instant,
) -> (bool, bool) {
    if !tripped {
        return (true, false);
    }
    let ready_for_probe = tripped_at
        .is_some_and(|t| now.saturating_duration_since(t) >= AUTO_ROTATE_HALF_OPEN_PROBE_INTERVAL);
    (ready_for_probe, ready_for_probe)
}

fn is_auto_rotate_tripped() -> bool {
    AUTO_ROTATE_STATE
        .get_or_init(|| Mutex::new(AutoRotateState::default()))
        .lock()
        .map(|st| st.tripped)
        .unwrap_or(false)
}

pub fn reset_auto_rotate_circuit_breaker() {
    if let Ok(mut st) = AUTO_ROTATE_STATE
        .get_or_init(|| Mutex::new(AutoRotateState::default()))
        .lock()
    {
        st.consecutive_failures = 0;
        st.tripped = false;
        st.tripped_at = None;
        st.last_no_candidate_key = None;
    }
}

fn is_account_authoritatively_synced(account_id: &str) -> bool {
    AUTHORITATIVE_SYNCED_ACCOUNT_ID
        .get_or_init(|| Mutex::new(None))
        .lock()
        .ok()
        .is_some_and(|g| g.as_deref() == Some(account_id))
}

fn mark_account_authoritatively_synced(account_id: &str) {
    if let Ok(mut guard) = AUTHORITATIVE_SYNCED_ACCOUNT_ID
        .get_or_init(|| Mutex::new(None))
        .lock()
    {
        *guard = Some(account_id.to_string());
    }
}

fn clear_authoritative_synced_account() {
    if let Ok(mut guard) = AUTHORITATIVE_SYNCED_ACCOUNT_ID
        .get_or_init(|| Mutex::new(None))
        .lock()
    {
        *guard = None;
    }
}

pub fn invalidate_ls_quota_cache() {
    if let Ok(mut guard) = LAST_QUOTA_SYNC.get_or_init(|| Mutex::new(None)).lock() {
        *guard = None;
    }
    if let Ok(mut guard) = LAST_QUOTA_UNALIGNED_ATTEMPT
        .get_or_init(|| Mutex::new(None))
        .lock()
    {
        *guard = None;
    }
    if let Ok(mut guard) = VERIFIED_LS_EMAIL.get_or_init(|| Mutex::new(None)).lock() {
        *guard = None;
    }
    if let Ok(mut guard) = PENDING_LIVE_RESET.get_or_init(|| Mutex::new(None)).lock() {
        *guard = None;
    }
    clear_authoritative_synced_account();
}

pub fn update_foreground_window_context(hwnd: isize, window_title: String, split_anchored: bool) {
    let lock = FOREGROUND_WIN_CTX.get_or_init(|| Mutex::new(None));
    let changed = match lock.lock() {
        Ok(mut guard) => match guard.as_mut() {
            Some(cur) => {
                if cur.hwnd != hwnd
                    || cur.title != window_title
                    || cur.split_anchored != split_anchored
                {
                    if cur.hwnd != hwnd {
                        cur.last_left_pane_conv_id = None;
                    }
                    cur.hwnd = hwnd;
                    cur.title = window_title;
                    cur.split_anchored = split_anchored;
                    true
                } else {
                    false
                }
            }
            None => {
                *guard = Some(ForegroundWindowContext {
                    hwnd,
                    title: window_title,
                    split_anchored,
                    last_left_pane_conv_id: None,
                });
                true
            }
        },
        Err(_) => false,
    };
    if changed {
        wake_capsule_now();
    }
}

fn set_verified_ls_email(email: &str) {
    let trimmed = email.trim();
    if trimmed.is_empty() {
        return;
    }
    if let Ok(mut guard) = VERIFIED_LS_EMAIL.get_or_init(|| Mutex::new(None)).lock() {
        *guard = Some((Instant::now(), trimmed.to_string()));
    }
    crate::modules::token_usage::observe_live_account_email(trimmed);
}

pub fn get_verified_ls_email_public() -> Option<String> {
    let guard = VERIFIED_LS_EMAIL.get_or_init(|| Mutex::new(None)).lock().ok()?;
    let (ts, email) = guard.as_ref()?;
    (ts.elapsed() < Duration::from_secs(60)).then(|| email.clone())
}

pub fn get_latest_floating_bar_snapshot() -> FloatingBarSnapshot {
    LAST_FLOATING_SNAP
        .get_or_init(|| Mutex::new(FloatingBarSnapshot::default()))
        .lock()
        .ok()
        .map(|g| g.clone())
        .unwrap_or_default()
}

fn format_status_summary(
    agy_process_running: bool,
    hub_connected: bool,
    current_email: Option<&str>,
) -> String {
    let panel_text = if agy_process_running && hub_connected {
        "已连接"
    } else {
        "未连接"
    };
    let agy_text = if agy_process_running {
        "运行中"
    } else {
        "未运行"
    };
    let account_text = current_email
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("未选择");
    format!(
        "本地面板：{}\nAntigravity状态：{}\n当前账号：{}",
        panel_text, agy_text, account_text
    )
}

pub fn collect_status_summary() -> String {
    let status = get_runtime_status();
    let hub_connected = status.antigravity_running
        && (status.hub_connected || discover_active_hub_daemon().is_some());
    let current_email = crate::modules::get_current_account()
        .ok()
        .flatten()
        .map(|a| a.email);
    format_status_summary(
        status.antigravity_running,
        hub_connected,
        current_email.as_deref(),
    )
}

fn set_runtime_state(hub_connected: bool) {
    if let Ok(mut st) = runtime_state().lock() {
        st.hub_connected = hub_connected;
    }
}

pub fn get_runtime_status() -> CapsuleRuntimeStatus {
    let running = crate::modules::process::is_antigravity_running();
    let hub_connected = runtime_state()
        .lock()
        .map(|s| s.hub_connected)
        .unwrap_or(false);
    CapsuleRuntimeStatus {
        antigravity_running: running,
        hub_connected: running && hub_connected,
        auto_rotate_tripped: is_auto_rotate_tripped(),
    }
}

pub fn wake_capsule_now() {
    wake_notify().notify_one();
}

pub fn start_capsule_service() {
    if STARTED
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }
    STOP_REQUESTED.store(false, Ordering::SeqCst);
    crate::service::spawn(service_main_loop());
}

pub fn shutdown_capsule_sync() {
    STOP_REQUESTED.store(true, Ordering::SeqCst);
    abort_pending_auto_rotate_silent();
    wake_capsule_now();
}

fn parse_hub_daemon_json(raw: &str) -> Option<HubDaemonInfo> {
    let parsed: HubDaemonInfo = serde_json::from_str(raw.trim()).ok()?;
    if parsed.pid == 0 || parsed.http_port == 0 || parsed.csrf_token.trim().is_empty() {
        return None;
    }
    Some(parsed)
}

fn select_matching_hub_daemon(
    entries: Vec<(u128, HubDaemonInfo)>,
    active_ls_pids: &[u32],
) -> Option<HubDaemonInfo> {
    if active_ls_pids.is_empty() {
        return None;
    }
    let pid_set: HashSet<u32> = active_ls_pids.iter().copied().collect();
    entries
        .into_iter()
        .filter(|(_, info)| pid_set.contains(&info.pid))
        .max_by_key(|(mtime, _)| *mtime)
        .map(|(_, info)| info)
}

fn discover_active_hub_daemon() -> Option<HubDaemonInfo> {
    let active_pids = crate::modules::process::collect_antigravity_language_server_pids();
    if active_pids.is_empty() {
        return None;
    }
    let daemon_dir = crate::modules::antigravity_paths::daemon_dir()?;
    let entries = fs::read_dir(&daemon_dir).ok()?;

    let mut candidates = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.starts_with("hub_") || !name.ends_with(".json") || !path.is_file() {
            continue;
        }
        let Ok(raw) = fs::read_to_string(&path) else {
            continue;
        };
        let Some(info) = parse_hub_daemon_json(&raw) else {
            continue;
        };
        let mtime = fs::metadata(&path)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_millis())
            .unwrap_or(0);
        candidates.push((mtime, info));
    }

    select_matching_hub_daemon(candidates, &active_pids)
}

async fn call_hub_rpc_with_timeout(
    hub: &HubDaemonInfo,
    method_path: &str,
    body: serde_json::Value,
    timeout: Duration,
) -> Option<(u16, serde_json::Value)> {
    let client = crate::utils::http::loopback_client();
    let url = format!("http://127.0.0.1:{}{}", hub.http_port, method_path);
    let resp = client
        .post(&url)
        .timeout(timeout)
        .header("Content-Type", "application/json")
        .header("Connect-Protocol-Version", "1")
        .header("x-antigravity-csrf-token", hub.csrf_token.trim())
        .header("x-codeium-csrf-token", hub.csrf_token.trim())
        .json(&body)
        .send()
        .await
        .ok()?;
    let status = resp.status().as_u16();
    let json = if status == 200 {
        resp.json::<serde_json::Value>().await.ok()?
    } else {
        resp.json::<serde_json::Value>()
            .await
            .unwrap_or(serde_json::Value::Null)
    };
    Some((status, json))
}

async fn call_hub_rpc(
    hub: &HubDaemonInfo,
    method_path: &str,
    body: serde_json::Value,
) -> Option<(u16, serde_json::Value)> {
    call_hub_rpc_with_timeout(hub, method_path, body, HUB_RPC_DEFAULT_TIMEOUT).await
}

async fn fetch_hub_quota_summary_bundle_with_timeout(
    hub: &HubDaemonInfo,
    force_refresh: bool,
    force_timeout: Duration,
) -> Option<serde_json::Value> {
    let (q_res, auth_res, user_res, local_res) = if force_refresh {
        // 强刷先等待 RetrieveUserQuotaSummary 完成，再读取 GetUserStatus 等本地状态，避免并发读到强刷前旧缓存
        let q_res = call_hub_rpc_with_timeout(
            hub,
            "/exa.language_server_pb.LanguageServerService/RetrieveUserQuotaSummary",
            serde_json::json!({ "forceRefresh": true }),
            force_timeout,
        )
        .await;
        let (auth_res, user_res, local_res) = tokio::join!(
            call_hub_rpc(
                hub,
                "/exa.language_server_pb.LanguageServerService/GetAuthStatus",
                serde_json::json!({})
            ),
            call_hub_rpc(
                hub,
                "/exa.language_server_pb.LanguageServerService/GetUserStatus",
                serde_json::json!({})
            ),
            call_hub_rpc(
                hub,
                "/exa.language_server_pb.LanguageServerService/GetLocalUserInfo",
                serde_json::json!({})
            ),
        );
        (q_res, auth_res, user_res, local_res)
    } else {
        tokio::join!(
            call_hub_rpc_with_timeout(
                hub,
                "/exa.language_server_pb.LanguageServerService/RetrieveUserQuotaSummary",
                serde_json::json!({}),
                HUB_RPC_DEFAULT_TIMEOUT,
            ),
            call_hub_rpc(
                hub,
                "/exa.language_server_pb.LanguageServerService/GetAuthStatus",
                serde_json::json!({})
            ),
            call_hub_rpc(
                hub,
                "/exa.language_server_pb.LanguageServerService/GetUserStatus",
                serde_json::json!({})
            ),
            call_hub_rpc(
                hub,
                "/exa.language_server_pb.LanguageServerService/GetLocalUserInfo",
                serde_json::json!({})
            ),
        )
    };
    let quota_status = q_res.as_ref().map(|(s, _)| *s).unwrap_or(0);
    if quota_status == 0 && auth_res.is_none() {
        return None;
    }
    Some(serde_json::json!({
        "quotaHttpStatus": quota_status,
        "quotaSummary": q_res.and_then(|(s, v)| (s == 200).then_some(v)),
        "authStatus": auth_res.and_then(|(s, v)| (s == 200).then_some(v)),
        "userStatus": user_res.and_then(|(s, v)| (s == 200).then_some(v)),
        "localUserInfo": local_res.and_then(|(s, v)| (s == 200).then_some(v)),
    }))
}

async fn fetch_hub_quota_summary_bundle(
    hub: &HubDaemonInfo,
    force_refresh: bool,
) -> Option<serde_json::Value> {
    fetch_hub_quota_summary_bundle_with_timeout(hub, force_refresh, HUB_RPC_FORCE_REFRESH_TIMEOUT)
        .await
}

async fn fetch_latest_active_conversation_id_via_hub(hub: &HubDaemonInfo) -> Option<String> {
    let (status, val) = call_hub_rpc(
        hub,
        "/product.v1.ConversationService/ListConversations",
        serde_json::json!({ "pageSize": 5, "includeArchived": false }),
    )
    .await?;
    if status != 200 {
        return None;
    }
    val.get("conversations")?
        .as_array()?
        .first()?
        .get("id")?
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

enum PbVal<'a> {
    Varint(u64),
    Bytes(&'a [u8]),
}

fn parse_pb_map(buf: &[u8]) -> HashMap<u32, Vec<PbVal<'_>>> {
    let mut fields: HashMap<u32, Vec<PbVal<'_>>> = HashMap::new();
    let mut i = 0usize;
    while i < buf.len() {
        let Ok((tag, next_i)) = crate::utils::protobuf::read_varint(buf, i) else {
            break;
        };
        i = next_i;
        let fn_num = (tag >> 3) as u32;
        let wt = (tag & 7) as u8;
        if fn_num == 0 {
            break;
        }
        match wt {
            0 => {
                let Ok((val, n_i)) = crate::utils::protobuf::read_varint(buf, i) else {
                    break;
                };
                i = n_i;
                fields.entry(fn_num).or_default().push(PbVal::Varint(val));
            }
            2 => {
                let Ok((len, n_i)) = crate::utils::protobuf::read_varint(buf, i) else {
                    break;
                };
                i = n_i;
                let Ok(len) = usize::try_from(len) else {
                    break;
                };
                if i.saturating_add(len) > buf.len() {
                    break;
                }
                fields
                    .entry(fn_num)
                    .or_default()
                    .push(PbVal::Bytes(&buf[i..i + len]));
                i += len;
            }
            5 => {
                if i + 4 > buf.len() {
                    break;
                }
                fields
                    .entry(fn_num)
                    .or_default()
                    .push(PbVal::Bytes(&buf[i..i + 4]));
                i += 4;
            }
            1 => {
                if i + 8 > buf.len() {
                    break;
                }
                fields
                    .entry(fn_num)
                    .or_default()
                    .push(PbVal::Bytes(&buf[i..i + 8]));
                i += 8;
            }
            _ => break,
        }
    }
    fields
}

fn pb_first_varint(map: &HashMap<u32, Vec<PbVal<'_>>>, key: u32) -> Option<u64> {
    map.get(&key)?.iter().find_map(|v| match v {
        PbVal::Varint(n) => Some(*n),
        _ => None,
    })
}

fn pb_first_bytes<'a>(map: &'a HashMap<u32, Vec<PbVal<'a>>>, key: u32) -> Option<&'a [u8]> {
    map.get(&key)?.iter().find_map(|v| match v {
        PbVal::Bytes(b) => Some(*b),
        _ => None,
    })
}

struct ParsedGenRow {
    context_tokens: u64,
    max_context_tokens: u64,
    gen_tokens: u64,
    ttft_sec: Option<f64>,
    stream_sec: Option<f64>,
}

fn parse_gen_row(data: &[u8]) -> Option<ParsedGenRow> {
    let top = parse_pb_map(data);
    let m1_bytes = pb_first_bytes(&top, 1)?;
    let m1 = parse_pb_map(m1_bytes);

    let usage = pb_first_bytes(&m1, 4)
        .map(parse_pb_map)
        .unwrap_or_default();
    let uncached_in = pb_first_varint(&usage, 2).unwrap_or(0);
    let cached_in = pb_first_varint(&usage, 5).unwrap_or(0);
    let total_gen = pb_first_varint(&usage, 3).unwrap_or(0);
    let think_tokens = pb_first_varint(&usage, 9).unwrap_or(0);
    let out_tokens = pb_first_varint(&usage, 10).unwrap_or(0);
    let gen_tokens = if think_tokens + out_tokens > 0 {
        think_tokens + out_tokens
    } else {
        total_gen
    };

    let mut max_context_tokens = 0u64;
    if let Some(m9_b) = pb_first_bytes(&m1, 9) {
        let m9 = parse_pb_map(m9_b);
        if let Some(m10_b) = pb_first_bytes(&m9, 10) {
            let m10 = parse_pb_map(m10_b);
            max_context_tokens = pb_first_varint(&m10, 4).unwrap_or(0);
        }
    }

    let ttft_sec = pb_first_bytes(&m1, 11).and_then(crate::utils::protobuf::parse_duration_sec);
    let stream_sec = pb_first_bytes(&m1, 12).and_then(crate::utils::protobuf::parse_duration_sec);

    Some(ParsedGenRow {
        context_tokens: uncached_in.saturating_add(cached_in),
        max_context_tokens,
        gen_tokens,
        ttft_sec,
        stream_sec,
    })
}

fn parse_step15_speed_sample(meta_bytes: &[u8]) -> Option<(u64, f64)> {
    let meta = crate::utils::protobuf::parse_planner_step_meta(meta_bytes);
    if !meta.has_usage || meta.created_sec <= 0.0 || meta.finished_sec <= meta.created_sec {
        return None;
    }
    let dt = meta.finished_sec - meta.created_sec;
    if dt < 0.05 {
        return None;
    }
    let gen = meta.effective_gen_tokens();
    (gen > 0).then_some((gen, dt))
}

/// 提取 `step_type = 15` 有效模型回复的缓存刷新时间戳（优先完成时间 `t7`，回退创建时间 `t1`）。
/// 仅当 `uncached_in + cached_in > 0` 时才视为刷新服务端缓存，避免断网或额度耗尽报错步骤误重置 5 分钟倒计时。
fn parse_step15_cache_touch_sec(meta_bytes: &[u8]) -> Option<u64> {
    let meta = crate::utils::protobuf::parse_planner_step_meta(meta_bytes);
    if !meta.has_usage || meta.uncached_in.saturating_add(meta.cached_in) == 0 {
        return None;
    }
    let anchor = if meta.finished_sec > 0.0 {
        meta.finished_sec
    } else {
        meta.created_sec
    };
    (anchor > 0.0).then_some(anchor.floor() as u64)
}

fn aggregate_gen_rows_snapshot(
    gen_rows: &[ParsedGenRow],
    compact_count: u32,
) -> ConversationSnapshot {
    let mut snap = ConversationSnapshot {
        compact_count,
        ..ConversationSnapshot::default()
    };

    for row in gen_rows {
        if row.max_context_tokens > 0 {
            snap.max_context_tokens = row.max_context_tokens;
        }
        if let (Some(ttft), Some(stream)) = (row.ttft_sec, row.stream_sec) {
            let total_dt = ttft + stream;
            if row.gen_tokens > 0 && total_dt >= 0.05 {
                snap.last_tps = ((row.gen_tokens as f64 / total_dt) * 10.0).round() / 10.0;
            }
        }
        if row.context_tokens > 0 {
            snap.context_tokens = row.context_tokens;
        }
    }
    snap
}

fn resolve_conversation_db(conv_id: &str) -> Option<PathBuf> {
    if conv_id.is_empty()
        || !conv_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return None;
    }
    let candidate = crate::modules::antigravity_paths::conversations_dir()?
        .join(format!("{}.db", conv_id));
    candidate.is_file().then_some(candidate)
}

fn query_latest_user_input_conversation_ids_from_conn(conn: &Connection) -> Vec<String> {
    let Ok(mut stmt) = conn.prepare(
        "SELECT conversation_id FROM conversation_summaries \
         WHERE nesting_depth = 0 \
           AND COALESCE(parent_conversation_id, '') = '' \
           AND COALESCE(last_user_input_time, '') != '' \
         ORDER BY last_user_input_time DESC, last_modified_time DESC \
         LIMIT 5",
    ) else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map([], |row| row.get::<_, String>(0)) else {
        return Vec::new();
    };
    rows.filter_map(|r| r.ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

/// 任务空闲，或新一轮用户输入后尚未产生新 `step_type = 15` 响应时归零，避免残留上一轮旧速率
fn compute_live_task_tps(snap: &ConversationSnapshot, hint: &SummaryRunHint) -> f64 {
    let task_running = hint.is_running || snap.has_active_step;
    if !task_running {
        return 0.0;
    }
    if let Some(user_step_idx) = hint.last_user_input_step_index {
        match snap.latest_step15_idx {
            Some(s15_idx) if s15_idx > user_step_idx => {}
            _ => return 0.0,
        }
    }
    if snap.last_tps > 0.0 {
        snap.last_tps
    } else {
        0.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ActiveConversationResolution {
    Conversation {
        id: String,
        run_hint: SummaryRunHint,
    },
    BlankView,
    FallbackUnknownWindow,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum WindowTitleMatchOutcome {
    Matched {
        id: String,
        run_hint: SummaryRunHint,
    },
    Blank,
    Unknown,
}

fn strip_optional_wsl_title_badge(raw_title: &str) -> &str {
    let trimmed = raw_title.trim();
    if trimmed.ends_with(')') {
        if let Some((before, _)) = trimmed.rsplit_once(" (WSL: ") {
            return before.trim();
        }
    }
    trimmed
}

/// 复刻官方 Antigravity Electron 主进程（`dist/utils.js`）的 UTF-16 码元截断规则：`len > max ? sub(0..max) + "..." : s`
fn truncate_utf16_with_ellipsis(text: &str, max_u16: usize) -> String {
    let u16s: Vec<u16> = text.encode_utf16().collect();
    if u16s.len() > max_u16 {
        format!("{}...", String::from_utf16_lossy(&u16s[..max_u16]))
    } else {
        text.to_string()
    }
}

fn percent_decode_utf8(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = &input[i + 1..i + 3];
            if let Ok(val) = u8::from_str_radix(hex, 16) {
                out.push(val);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn extract_workspace_basenames(workspace_uris_raw: &str) -> Vec<String> {
    let trimmed = workspace_uris_raw.trim();
    if trimmed.is_empty() || trimmed == "[]" {
        return Vec::new();
    }
    let raw_items: Vec<String> = if trimmed.starts_with('[') {
        serde_json::from_str::<Vec<String>>(trimmed).unwrap_or_default()
    } else {
        trimmed
            .split([',', '\n'])
            .map(|s| s.trim().trim_matches('"').to_string())
            .filter(|s| !s.is_empty())
            .collect()
    };
    let mut names = Vec::new();
    for uri in raw_items {
        let decoded = percent_decode_utf8(&uri);
        let cleaned = decoded.trim_end_matches(['/', '\\']);
        if let Some(base) = cleaned.rsplit(['/', '\\']).next() {
            let b = base.trim();
            if !b.is_empty()
                && !names
                    .iter()
                    .any(|existing: &String| existing.eq_ignore_ascii_case(b))
            {
                names.push(b.to_string());
            }
        }
    }
    names
}

#[derive(Debug, Clone)]
struct SummaryConvRow {
    conversation_id: String,
    title: String,
    workspace_basenames: Vec<String>,
    run_hint: SummaryRunHint,
}

fn query_top_level_summary_rows_from_conn(conn: &Connection) -> Vec<SummaryConvRow> {
    let Ok(mut stmt) = conn.prepare(
        "SELECT conversation_id, COALESCE(title, ''), COALESCE(workspace_uris, ''), \
                COALESCE(status, ''), COALESCE(not_fully_idle, 0), COALESCE(last_user_input_step_index, -1) \
         FROM conversation_summaries \
         WHERE nesting_depth = 0 \
           AND COALESCE(parent_conversation_id, '') = '' \
         ORDER BY last_modified_time DESC, last_user_input_time DESC \
         LIMIT 200",
    ) else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, i64>(4)?,
            row.get::<_, i64>(5)?,
        ))
    }) else {
        return Vec::new();
    };
    rows.filter_map(|r| r.ok())
        .filter_map(|(cid, title, ws_raw, status, not_fully_idle, user_step_idx)| {
            let id = cid.trim().to_string();
            (!id.is_empty()).then(|| SummaryConvRow {
                conversation_id: id,
                title,
                workspace_basenames: extract_workspace_basenames(&ws_raw),
                run_hint: SummaryRunHint {
                    is_running: status.eq_ignore_ascii_case("CASCADE_RUN_STATUS_RUNNING")
                        || not_fully_idle != 0,
                    last_user_input_step_index: (user_step_idx >= 0).then_some(user_step_idx),
                },
            })
        })
        .collect()
}

/// 按官方窗口标题格式及 25 UTF-16 码元截断规则（兼容旧版仅截断对话名段）匹配活跃对话
fn match_window_title_against_summary_rows(
    rows: &[SummaryConvRow],
    raw_win_title: &str,
) -> WindowTitleMatchOutcome {
    const WIN_TITLE_MAX_U16: usize = 25;

    let win_title = strip_optional_wsl_title_badge(raw_win_title);
    if win_title.is_empty() {
        return WindowTitleMatchOutcome::Unknown;
    }
    if win_title.eq_ignore_ascii_case("Antigravity") {
        return WindowTitleMatchOutcome::Blank;
    }

    for row in rows {
        let conv_title = row.title.trim();
        if conv_title.is_empty() {
            continue;
        }
        if row.workspace_basenames.is_empty() {
            let full_doc = format!("{} - Antigravity", conv_title);
            let legacy_seg = format!(
                "{} - Antigravity",
                truncate_utf16_with_ellipsis(conv_title, WIN_TITLE_MAX_U16)
            );
            if win_title == full_doc
                || win_title == truncate_utf16_with_ellipsis(&full_doc, WIN_TITLE_MAX_U16)
                || win_title == legacy_seg
            {
                return WindowTitleMatchOutcome::Matched {
                    id: row.conversation_id.clone(),
                    run_hint: row.run_hint.clone(),
                };
            }
        } else {
            for ws in &row.workspace_basenames {
                let full_doc = format!("{} - {} - Antigravity", conv_title, ws);
                let legacy_seg = format!(
                    "{} - {} - Antigravity",
                    truncate_utf16_with_ellipsis(conv_title, WIN_TITLE_MAX_U16),
                    ws
                );
                if win_title == full_doc
                    || win_title == truncate_utf16_with_ellipsis(&full_doc, WIN_TITLE_MAX_U16)
                    || win_title == legacy_seg
                {
                    return WindowTitleMatchOutcome::Matched {
                        id: row.conversation_id.clone(),
                        run_hint: row.run_hint.clone(),
                    };
                }
            }
        }
    }

    // 命中已知工作区的空白新对话页（如 `"AgyKit - Antigravity"` 或其 25 码元截断），返回 Blank 归零
    for row in rows {
        for ws in &row.workspace_basenames {
            let blank_ws_doc = format!("{} - Antigravity", ws);
            if win_title == blank_ws_doc
                || win_title == truncate_utf16_with_ellipsis(&blank_ws_doc, WIN_TITLE_MAX_U16)
            {
                return WindowTitleMatchOutcome::Blank;
            }
        }
    }

    // 新建对话标题尚未写入 summary 时，按 `"<conv> - <ws> - Antigravity"` 回退到该工作区最新顶层对话
    if let Some((before_agy, _)) = win_title.rsplit_once(" - Antigravity") {
        if let Some((_conv_part, ws_part)) = before_agy.trim().rsplit_once(" - ") {
            let ws_trimmed = ws_part.trim();
            if !ws_trimmed.is_empty() {
                if let Some(hit) = rows.iter().find(|r| {
                    r.workspace_basenames
                        .iter()
                        .any(|w| w.eq_ignore_ascii_case(ws_trimmed))
                }) {
                    return WindowTitleMatchOutcome::Matched {
                        id: hit.conversation_id.clone(),
                        run_hint: hit.run_hint.clone(),
                    };
                }
            }
        }
        // 非对话页（如 `"Settings - Antigravity"`）或无历史记录的空白工作区页直接返回 Blank
        return WindowTitleMatchOutcome::Blank;
    }

    // 整体截断以 `...` 结尾但未命中任何已落盘对话（如全新长标题对话或设置页），返回 Blank 而不回退旧会话
    if win_title.ends_with("...") {
        return WindowTitleMatchOutcome::Blank;
    }

    WindowTitleMatchOutcome::Unknown
}

fn collect_layout_node_cascade_ids(node: &serde_json::Value, out: &mut Vec<String>) {
    match node.get("type").and_then(|v| v.as_str()) {
        Some("pane") => {
            if let Some(cid) = node
                .get("cascadeId")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                out.push(cid.to_string());
            }
        }
        Some("split") => {
            if let Some(children) = node.get("children").and_then(|v| v.as_array()) {
                for child in children {
                    collect_layout_node_cascade_ids(child, out);
                }
            }
        }
        _ => {}
    }
}

/// 从 `app_storage.json` 的分栏布局中定位所属分栏组并返回最左侧非 `_new` 主栏的 `cascadeId`（右侧分栏获焦时保持锁定左栏）
fn resolve_leftmost_split_conversation_id_from_storage_json(
    app_storage_raw: &str,
    candidate_cid: Option<&str>,
) -> Option<String> {
    let map: serde_json::Map<String, serde_json::Value> =
        serde_json::from_str(app_storage_raw).ok()?;

    let extract_split_ids = |layout_raw: &str| -> Option<Vec<String>> {
        let parsed: serde_json::Value = serde_json::from_str(layout_raw).ok()?;
        let root = parsed.get("rootNode")?;
        if root.get("type").and_then(|v| v.as_str()) != Some("split") {
            return None;
        }
        let mut ids = Vec::new();
        collect_layout_node_cascade_ids(root, &mut ids);
        (ids.len() >= 2).then_some(ids)
    };

    let mut candidate_groups: Vec<Vec<String>> = Vec::new();
    if let Some(idx_str) = map
        .get("antigravity-multi-conversation-layout-v3-index")
        .and_then(|v| v.as_str())
    {
        if let Ok(groups) = serde_json::from_str::<Vec<Vec<String>>>(idx_str) {
            for mut g in groups {
                g.sort();
                let key = format!("antigravity-multi-conversation-layout-v3-{}", g.join("+"));
                if let Some(raw_val) = map.get(&key).and_then(|v| v.as_str()) {
                    if let Some(ordered_ids) = extract_split_ids(raw_val) {
                        candidate_groups.push(ordered_ids);
                    }
                }
            }
        }
    }

    if candidate_groups.is_empty() {
        for (k, v) in &map {
            if k.starts_with("antigravity-multi-conversation-layout-v3-")
                && k != "antigravity-multi-conversation-layout-v3-index"
            {
                if let Some(raw_val) = v.as_str() {
                    if let Some(ordered_ids) = extract_split_ids(raw_val) {
                        candidate_groups.push(ordered_ids);
                    }
                }
            }
        }
    }

    if let Some(cid) = candidate_cid {
        for ids in &candidate_groups {
            if ids.iter().any(|x| x == cid) {
                return ids.iter().find(|x| x.as_str() != "_new").cloned();
            }
        }
    } else {
        // 右侧刚切到空白 `_new` 分栏导致标题无对话名时，匹配含 `_new` 的分栏组并取其最左非空对话
        for ids in candidate_groups.iter().rev() {
            if ids.iter().any(|x| x == "_new") {
                if let Some(left) = ids.iter().find(|x| x.as_str() != "_new") {
                    return Some(left.clone());
                }
            }
        }
    }
    None
}

fn read_cached_app_storage_json() -> Option<String> {
    let path = crate::modules::antigravity_paths::app_storage_json_path().ok()?;
    let meta = fs::metadata(&path).ok()?;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let fp = format!("{}:{}", mtime, meta.len());

    let cache = APP_STORAGE_SPLIT_CACHE.get_or_init(|| Mutex::new(None));
    if let Ok(guard) = cache.lock() {
        if let Some((cached_fp, raw)) = guard.as_ref() {
            if cached_fp == &fp {
                return Some(raw.clone());
            }
        }
    }
    let raw = fs::read_to_string(&path).ok()?;
    if let Ok(mut guard) = cache.lock() {
        *guard = Some((fp, raw.clone()));
    }
    Some(raw)
}

fn resolve_active_conversation_for_floating_bar_sync() -> ActiveConversationResolution {
    let ctx_opt = FOREGROUND_WIN_CTX
        .get_or_init(|| Mutex::new(None))
        .lock()
        .ok()
        .and_then(|g| g.clone());

    let Some(ctx) = ctx_opt else {
        return ActiveConversationResolution::FallbackUnknownWindow;
    };

    let Some(summary_db) = crate::modules::antigravity_paths::conversation_summaries_db_path()
    else {
        return ActiveConversationResolution::FallbackUnknownWindow;
    };
    if !summary_db.is_file() {
        return ActiveConversationResolution::FallbackUnknownWindow;
    }
    let Ok(conn) = Connection::open_with_flags(
        &summary_db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) else {
        return ActiveConversationResolution::FallbackUnknownWindow;
    };
    let _ = conn.busy_timeout(Duration::from_millis(200));

    let rows = query_top_level_summary_rows_from_conn(&conn);
    let title_matched_cid = match match_window_title_against_summary_rows(&rows, &ctx.title) {
        WindowTitleMatchOutcome::Matched { id, .. } => {
            resolve_conversation_db(&id).is_some().then_some(id)
        }
        WindowTitleMatchOutcome::Blank => None,
        WindowTitleMatchOutcome::Unknown => {
            return ActiveConversationResolution::FallbackUnknownWindow;
        }
    };

    let final_cid = if ctx.split_anchored {
        let split_left = read_cached_app_storage_json()
            .and_then(|raw| {
                resolve_leftmost_split_conversation_id_from_storage_json(
                    &raw,
                    title_matched_cid.as_deref(),
                )
            })
            .filter(|cid| resolve_conversation_db(cid).is_some());

        match (split_left, title_matched_cid) {
            (Some(left_cid), _) => Some(left_cid),
            // 右栏切到空白新对话但 `app_storage.json` 500ms 防抖尚未刷盘时，保持分栏前锁定的左栏对话
            (None, None) => ctx
                .last_left_pane_conv_id
                .filter(|cid| resolve_conversation_db(cid).is_some()),
            (None, Some(cid)) => Some(cid),
        }
    } else {
        title_matched_cid
    };

    if let Some(ref cid) = final_cid {
        if let Ok(mut guard) = FOREGROUND_WIN_CTX.get_or_init(|| Mutex::new(None)).lock() {
            if let Some(cur) = guard.as_mut() {
                if cur.hwnd == ctx.hwnd && (!ctx.split_anchored || cur.last_left_pane_conv_id.is_none()) {
                    cur.last_left_pane_conv_id = Some(cid.clone());
                }
            }
        }
        let run_hint = rows
            .iter()
            .find(|r| r.conversation_id == *cid)
            .map(|r| r.run_hint.clone())
            .unwrap_or_default();
        ActiveConversationResolution::Conversation {
            id: cid.clone(),
            run_hint,
        }
    } else {
        if !ctx.split_anchored {
            if let Ok(mut guard) = FOREGROUND_WIN_CTX.get_or_init(|| Mutex::new(None)).lock() {
                if let Some(cur) = guard.as_mut() {
                    if cur.hwnd == ctx.hwnd {
                        cur.last_left_pane_conv_id = None;
                    }
                }
            }
        }
        ActiveConversationResolution::BlankView
    }
}

fn query_summary_run_hint_sync(conv_id: &str) -> SummaryRunHint {
    let Some(summary_db) = crate::modules::antigravity_paths::conversation_summaries_db_path()
    else {
        return SummaryRunHint::default();
    };
    if !summary_db.is_file() {
        return SummaryRunHint::default();
    }
    let Ok(conn) = Connection::open_with_flags(
        &summary_db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) else {
        return SummaryRunHint::default();
    };
    let _ = conn.busy_timeout(Duration::from_millis(150));
    conn.query_row(
        "SELECT COALESCE(status, ''), COALESCE(not_fully_idle, 0), COALESCE(last_user_input_step_index, -1) \
         FROM conversation_summaries WHERE conversation_id = ?1 LIMIT 1",
        [conv_id],
        |row| {
            let status: String = row.get(0)?;
            let not_fully_idle: i64 = row.get(1)?;
            let user_step_idx: i64 = row.get(2)?;
            Ok(SummaryRunHint {
                is_running: status.eq_ignore_ascii_case("CASCADE_RUN_STATUS_RUNNING")
                    || not_fully_idle != 0,
                last_user_input_step_index: (user_step_idx >= 0).then_some(user_step_idx),
            })
        },
    )
    .unwrap_or_default()
}

/// 按最近用户输入时间定位顶层对话，避免后台任务或子代理持续写库时抢占顶栏
fn find_latest_user_input_conversation_id_sync() -> Option<String> {
    let summary_db = crate::modules::antigravity_paths::conversation_summaries_db_path()?;
    if !summary_db.is_file() {
        return None;
    }
    let fp = crate::modules::antigravity_paths::db_fingerprint(&summary_db)?;

    let cache = SUMMARY_ACTIVE_CONV_CACHE.get_or_init(|| Mutex::new(None));
    if let Ok(guard) = cache.lock() {
        if let Some((cached_fp, cached_id)) = guard.as_ref() {
            if cached_fp == &fp {
                return cached_id.clone();
            }
        }
    }

    let conn = Connection::open_with_flags(
        &summary_db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    let _ = conn.busy_timeout(Duration::from_millis(200));
    let selected = query_latest_user_input_conversation_ids_from_conn(&conn)
        .into_iter()
        .find(|cid| resolve_conversation_db(cid).is_some());

    if let Ok(mut guard) = cache.lock() {
        *guard = Some((fp, selected.clone()));
    }
    selected
}

fn find_most_recent_conversation_id_from_disk() -> Option<String> {
    let conv_dir = crate::modules::antigravity_paths::conversations_dir()?;
    let entries = fs::read_dir(&conv_dir).ok()?;
    let mut best: Option<(f64, String)> = None;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("db") || !path.is_file() {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let mtime = crate::modules::antigravity_paths::db_latest_mtime_sec(&path);
        if best.as_ref().is_none_or(|(bt, _)| mtime > *bt) {
            best = Some((mtime, stem.to_string()));
        }
    }
    best.map(|(_, id)| id)
}

fn read_conversation_snapshot_sync(conv_id: &str) -> Option<(String, ConversationSnapshot)> {
    let db_path = resolve_conversation_db(conv_id)?;
    let fp = crate::modules::antigravity_paths::db_fingerprint(&db_path)?;

    let cache = CONV_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = cache.lock() {
        if let Some((cached_fp, snap)) = guard.get(conv_id) {
            if cached_fp == &fp {
                return Some((fp, snap.clone()));
            }
        }
    }

    let conn = Connection::open_with_flags(
        &db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    let _ = conn.busy_timeout(Duration::from_millis(250));

    let mut gen_rows: Vec<ParsedGenRow> = Vec::new();
    // 逆序仅取最新 8 条以获取最新非零上下文与速率，避免长对话全表扫描大 Blob
    let mut stmt = conn
        .prepare("SELECT data FROM gen_metadata ORDER BY idx DESC LIMIT 8")
        .ok()?;
    let rows = stmt.query_map([], |row| row.get::<_, Vec<u8>>(0)).ok()?;
    for row_res in rows {
        let bytes = row_res.ok()?;
        if let Some(parsed) = parse_gen_row(&bytes) {
            gen_rows.push(parsed);
        }
    }
    gen_rows.reverse();

    let compact_count = conn
        .query_row(
            "SELECT COUNT(*) FROM steps WHERE step_type = 23",
            [],
            |row| row.get::<_, u32>(0),
        )
        .unwrap_or(0);

    let mut snap = aggregate_gen_rows_snapshot(&gen_rows, compact_count);

    snap.has_active_step = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM steps WHERE status IN (1, 2))",
            [],
            |row| row.get::<_, i64>(0),
        )
        .unwrap_or(0)
        != 0;

    // 逆序查最新 5 条 step_type = 15（模型响应），提取有效缓存时间戳、最新索引，并在 gen_metadata 缺速率时兜底
    if let Ok(mut stmt) = conn.prepare(
        "SELECT idx, metadata FROM steps WHERE step_type = 15 AND metadata IS NOT NULL ORDER BY idx DESC LIMIT 5",
    ) {
        if let Ok(mut rows) = stmt.query([]) {
            while let Ok(Some(row)) = rows.next() {
                let Ok(step_idx) = row.get::<_, i64>(0) else {
                    continue;
                };
                if snap.latest_step15_idx.is_none() {
                    snap.latest_step15_idx = Some(step_idx);
                }
                let Ok(meta_bytes) = row.get::<_, Vec<u8>>(1) else {
                    continue;
                };
                if snap.cache_updated_epoch_sec.is_none() {
                    snap.cache_updated_epoch_sec = parse_step15_cache_touch_sec(&meta_bytes);
                }
                if snap.last_tps <= 0.0 {
                    if let Some((gen, dt)) = parse_step15_speed_sample(&meta_bytes) {
                        snap.last_tps = ((gen as f64 / dt) * 10.0).round() / 10.0;
                    }
                }
                if snap.cache_updated_epoch_sec.is_some()
                    && snap.last_tps > 0.0
                    && snap.latest_step15_idx.is_some()
                {
                    break;
                }
            }
        }
    }

    if let Ok(mut guard) = cache.lock() {
        if guard.len() > 24 {
            guard.clear();
        }
        guard.insert(conv_id.to_string(), (fp.clone(), snap.clone()));
    }
    Some((fp, snap))
}

fn collect_emails_recursive(val: &serde_json::Value, out: &mut Vec<String>) {
    match val {
        serde_json::Value::Object(map) => {
            for (k, v) in map {
                let kl = k.to_ascii_lowercase().replace('_', "");
                if matches!(
                    kl.as_str(),
                    "email" | "useremail" | "accountemail" | "primaryemail" | "emailaddress"
                ) {
                    if let Some(s) = v.as_str().map(str::trim).filter(|s| s.contains('@')) {
                        if !out.iter().any(|existing| existing.eq_ignore_ascii_case(s)) {
                            out.push(s.to_string());
                        }
                    }
                }
                collect_emails_recursive(v, out);
            }
        }
        serde_json::Value::Array(arr) => {
            for item in arr {
                collect_emails_recursive(item, out);
            }
        }
        _ => {}
    }
}

fn has_explicit_unauth_flag(val: &serde_json::Value) -> bool {
    let Some(obj) = val.as_object() else {
        return false;
    };
    // Antigravity v2.42.0+ GetAuthStatus 返回 {"authResult":{"hasValidAuth":true,...}}；
    // 未登录或待验证时 proto3 会将 false 省略或显式置 false，只要 authResult 存在且非 true 即判未认证
    if let Some(auth_res) = obj.get("authResult").and_then(|v| v.as_object()) {
        if auth_res.get("hasValidAuth").and_then(|v| v.as_bool()) != Some(true) {
            return true;
        }
    }
    for (k, v) in obj {
        let kl = k.to_ascii_lowercase().replace('_', "");
        if matches!(
            kl.as_str(),
            "hastoken" | "authenticated" | "isauthenticated" | "valid" | "hasvalidauth"
        ) && v.as_bool() == Some(false)
        {
            return true;
        }
        if matches!(kl.as_str(), "signedout" | "loggedout") && v.as_bool() == Some(true) {
            return true;
        }
        if v.is_object() && has_explicit_unauth_flag(v) {
            return true;
        }
    }
    false
}

fn extract_quota_groups_array(val: Option<&serde_json::Value>) -> Option<&Vec<serde_json::Value>> {
    let v = val?;
    v.pointer("/response/groups")
        .or_else(|| v.get("groups"))
        .and_then(|g| g.as_array())
}

fn extract_single_aligned_ls_email(bundle: &serde_json::Value) -> Option<String> {
    if bundle.get("authStatus").is_some_and(has_explicit_unauth_flag) {
        return None;
    }
    let mut seen_emails = Vec::new();
    for key in ["authStatus", "userStatus", "localUserInfo"] {
        if let Some(sub) = bundle.get(key) {
            collect_emails_recursive(sub, &mut seen_emails);
        }
    }
    let first = seen_emails.first()?.clone();
    if seen_emails
        .iter()
        .all(|e| e.eq_ignore_ascii_case(&first))
    {
        Some(first)
    } else {
        None
    }
}

fn is_ls_quota_identity_aligned(bundle: &serde_json::Value, expected_email: &str) -> bool {
    let expected = expected_email.trim();
    !expected.is_empty()
        && extract_single_aligned_ls_email(bundle)
            .is_some_and(|e| e.eq_ignore_ascii_case(expected))
}

fn is_local_identity_email_aligned(expected_email: &str) -> bool {
    let expected = expected_email.trim();
    !expected.is_empty()
        && crate::modules::db::read_current_local_identity_email()
            .is_some_and(|e| e.eq_ignore_ascii_case(expected))
}

async fn is_bundle_aligned_with_local_fallback(
    bundle: &serde_json::Value,
    expected_email: &str,
    single_ls_email: Option<&str>,
) -> bool {
    if is_ls_quota_identity_aligned(bundle, expected_email) {
        return true;
    }
    if single_ls_email.is_none() && !bundle.get("authStatus").is_some_and(has_explicit_unauth_flag)
    {
        let email_for_local = expected_email.to_string();
        return tokio::task::spawn_blocking(move || {
            is_local_identity_email_aligned(&email_for_local)
        })
        .await
        .unwrap_or(false);
    }
    false
}

fn extract_display_name_recursive(val: &serde_json::Value) -> Option<String> {
    match val {
        serde_json::Value::Object(map) => {
            for (k, v) in map {
                let kl = k.to_ascii_lowercase().replace('_', "");
                if matches!(kl.as_str(), "name" | "displayname" | "fullname") {
                    if let Some(s) = v
                        .as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty() && !s.contains('@'))
                    {
                        return Some(s.to_string());
                    }
                }
            }
            for v in map.values() {
                if let Some(found) = extract_display_name_recursive(v) {
                    return Some(found);
                }
            }
            None
        }
        serde_json::Value::Array(arr) => arr.iter().find_map(extract_display_name_recursive),
        _ => None,
    }
}

fn parse_ls_incoming_buckets(
    items: &[serde_json::Value],
) -> Vec<(String, Option<String>, i32, String)> {
    let mut incoming = Vec::new();
    for g in items {
        let Some(bs) = g.get("buckets").and_then(|v| v.as_array()) else {
            continue;
        };
        for b in bs {
            if b.get("disabled").and_then(|v| v.as_bool()) == Some(true) {
                continue;
            }
            let Some(bucket_id) = b
                .get("bucketId")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let reset_time = b
                .get("resetTime")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .unwrap_or("")
                .to_string();
            let desc_lower = b
                .get("description")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            // Go protojson 在 remainingFraction == 0.0 时默认省略该字段：若存在非空 resetTime 或耗尽描述，按 0.0 解析
            let frac = match b.get("remainingFraction").and_then(|v| v.as_f64()) {
                Some(f) => f,
                None if !reset_time.is_empty()
                    || desc_lower.contains("hit your")
                    || desc_lower.contains("exhausted") =>
                {
                    0.0
                }
                None => continue,
            };
            let display_name = b
                .get("displayName")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let pct = crate::modules::quota::fraction_to_percentage(frac);
            incoming.push((bucket_id.to_string(), display_name, pct, reset_time));
        }
    }
    incoming
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct LiveModelQuotaFloors {
    gemini_short: Option<(i32, String)>,
    gemini_long: Option<(i32, String)>,
    claude_short: Option<(i32, String)>,
    claude_long: Option<(i32, String)>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct LiveUserTierInfo {
    subscription_tier: Option<String>,
    tier_id: Option<String>,
    has_paid_pro_lock: Option<bool>,
    quota_floors: LiveModelQuotaFloors,
}

fn update_floor_slot(slot: &mut Option<(i32, String)>, pct: i32, reset_time: &str) {
    let replace = match slot {
        None => true,
        Some((cur_pct, cur_rt)) => {
            pct < *cur_pct || (pct == *cur_pct && cur_rt.is_empty() && !reset_time.is_empty())
        }
    };
    if replace {
        *slot = Some((pct, reset_time.to_string()));
    }
}

#[derive(Debug, Default, Clone, Copy)]
struct SummaryGroupWindowHint {
    weekly_pct: Option<i32>,
    weekly_reset_ts: Option<i64>,
    five_hour_pct: Option<i32>,
    five_hour_reset_ts: Option<i64>,
}

#[derive(Debug, Default, Clone, Copy)]
struct SummaryWindowHints {
    gemini: SummaryGroupWindowHint,
    claude: SummaryGroupWindowHint,
}

fn parse_rfc3339_ts(raw: &str) -> Option<i64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    chrono::DateTime::parse_from_rfc3339(trimmed)
        .ok()
        .map(|dt| dt.timestamp())
}

fn extract_summary_window_hints(
    incoming: &[(String, Option<String>, i32, String)],
) -> SummaryWindowHints {
    let mut hints = SummaryWindowHints::default();
    for (bucket_id, _, pct, rt) in incoming {
        let lower = bucket_id.trim().to_ascii_lowercase();
        let ts = parse_rfc3339_ts(rt);
        match lower.as_str() {
            "gemini-weekly" | "gemini:weekly" => {
                hints.gemini.weekly_pct = Some(*pct);
                hints.gemini.weekly_reset_ts = ts;
            }
            "gemini-5h" | "gemini:5h" => {
                hints.gemini.five_hour_pct = Some(*pct);
                hints.gemini.five_hour_reset_ts = ts;
            }
            "3p-weekly" | "claude:weekly" => {
                hints.claude.weekly_pct = Some(*pct);
                hints.claude.weekly_reset_ts = ts;
            }
            "3p-5h" | "claude:5h" => {
                hints.claude.five_hour_pct = Some(*pct);
                hints.claude.five_hour_reset_ts = ts;
            }
            _ => {}
        }
    }
    hints
}

/// 归类 `GetUserStatus` 单模型实时额度下限所属窗口：
/// 大于 `5h 5min` 必为周窗口；落入 `<= 5h 5min` 时优先比对汇总桶 `weekly` / `5h` 真实 `resetTime`（120s 容差），
/// 防止周周期最后 5 小时内把周瓶颈误压到 `5h` 桶。
fn classify_live_floor_is_long(
    reset_ts: Option<i64>,
    now_ts: i64,
    hint: SummaryGroupWindowHint,
) -> bool {
    const FIVE_HOUR_WINDOW_THRESHOLD_SECS: i64 = 5 * 3600 + 300;
    const RESET_TIME_MATCH_TOLERANCE_SECS: i64 = 120;

    let Some(ts) = reset_ts else {
        return false;
    };
    if ts - now_ts > FIVE_HOUR_WINDOW_THRESHOLD_SECS {
        return true;
    }
    let matches_wk = hint
        .weekly_reset_ts
        .is_some_and(|wk_ts| (ts - wk_ts).abs() <= RESET_TIME_MATCH_TOLERANCE_SECS);
    if !matches_wk {
        return false;
    }
    let matches_h5 = hint
        .five_hour_reset_ts
        .is_some_and(|h5_ts| (ts - h5_ts).abs() <= RESET_TIME_MATCH_TOLERANCE_SECS);
    if !matches_h5 {
        return true;
    }
    match (hint.weekly_pct, hint.five_hour_pct) {
        (Some(wk_pct), Some(h5_pct)) => wk_pct <= h5_pct,
        _ => true,
    }
}

/// 从 `GetUserStatus` 提取套餐档位、Pro 模型锁态，以及按 5h/周窗口归类的模型实时额度下限
fn extract_live_user_tier_info_at(
    user_status: Option<&serde_json::Value>,
    now_ts: i64,
    window_hints: SummaryWindowHints,
) -> LiveUserTierInfo {
    let Some(root) = user_status.and_then(|v| v.get("userStatus").or(Some(v))) else {
        return LiveUserTierInfo::default();
    };
    let read_nonempty = |ptr: &str| -> Option<String> {
        root.pointer(ptr)
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };

    let tier_id = read_nonempty("/userTier/id");
    let tier_name = read_nonempty("/userTier/name");
    let teams_tier = read_nonempty("/planStatus/planInfo/teamsTier");
    let plan_name = read_nonempty("/planStatus/planInfo/planName");
    let subscription_tier = tier_id
        .clone()
        .or_else(|| teams_tier.clone())
        .or(tier_name)
        .or(plan_name);

    let mut quota_floors = LiveModelQuotaFloors::default();
    let has_paid_pro_lock = root
        .pointer("/cascadeModelConfigData/clientModelConfigs")
        .and_then(|v| v.as_array())
        .filter(|arr| !arr.is_empty())
        .map(|configs| {
            let mut any_explicit_lock = false;
            let mut has_unlocked_claude = false;

            for cfg in configs {
                let disabled = cfg.get("disabled").and_then(|v| v.as_bool()) == Some(true);
                let label_lower = cfg
                    .get("label")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase();
                let tag_title = cfg
                    .get("tagTitle")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase();
                let tag_desc = cfg
                    .get("tagDescription")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase();

                let mut is_tier_locked = false;
                if disabled
                    && (tag_title == "paid pro"
                        || (tag_desc.contains("paid google ai pro")
                            && tag_desc.contains("not included")))
                {
                    is_tier_locked = true;
                    any_explicit_lock = true;
                }
                if let (Some(tt), Some(allowed)) = (
                    teams_tier.as_deref(),
                    cfg.get("allowedTiers").and_then(|v| v.as_array()),
                ) {
                    let allowed_strs: Vec<&str> =
                        allowed.iter().filter_map(|v| v.as_str()).collect();
                    if !allowed_strs.is_empty()
                        && allowed_strs
                            .iter()
                            .any(|a| a.eq_ignore_ascii_case("TEAMS_TIER_PRO"))
                        && !allowed_strs.iter().any(|a| a.eq_ignore_ascii_case(tt))
                    {
                        is_tier_locked = true;
                        any_explicit_lock = true;
                    }
                }

                let is_claude_model = label_lower.contains("claude")
                    || label_lower.contains("opus")
                    || label_lower.contains("sonnet");
                let is_third_party_model = is_claude_model || label_lower.contains("gpt");
                let is_gemini_model = (label_lower.contains("gemini")
                    || label_lower.contains("orchestrator"))
                    && !label_lower.contains("image")
                    && !label_lower.starts_with("tab");

                if !disabled && is_claude_model {
                    has_unlocked_claude = true;
                }

                if !is_tier_locked && (is_gemini_model || is_third_party_model) {
                    if let Some(qi) = cfg.get("quotaInfo").and_then(|v| v.as_object()) {
                        let rt = qi
                            .get("resetTime")
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .unwrap_or("");
                        let reset_ts = chrono::DateTime::parse_from_rfc3339(rt)
                            .ok()
                            .map(|dt| dt.timestamp());
                        // 若模型非套餐锁但被标记 disabled，仅在携带未过期 resetTime 时视为额度耗尽禁用并参与下压
                        if disabled && !reset_ts.is_some_and(|ts| ts > now_ts) {
                            continue;
                        }
                        let frac_opt = match qi.get("remainingFraction").and_then(|v| v.as_f64()) {
                            Some(f) => Some(f),
                            None if reset_ts.is_some_and(|ts| ts > now_ts) => Some(0.0),
                            None => None,
                        };
                        if let Some(frac) = frac_opt {
                            let pct = crate::modules::quota::fraction_to_percentage(frac);
                            if pct < 100 {
                                let hint = if is_gemini_model {
                                    window_hints.gemini
                                } else {
                                    window_hints.claude
                                };
                                let is_long = classify_live_floor_is_long(reset_ts, now_ts, hint);
                                if is_gemini_model {
                                    if is_long {
                                        update_floor_slot(&mut quota_floors.gemini_long, pct, rt);
                                    } else {
                                        update_floor_slot(&mut quota_floors.gemini_short, pct, rt);
                                    }
                                } else if is_long {
                                    update_floor_slot(&mut quota_floors.claude_long, pct, rt);
                                } else {
                                    update_floor_slot(&mut quota_floors.claude_short, pct, rt);
                                }
                            }
                        }
                    }
                }
            }

            any_explicit_lock || !has_unlocked_claude
        });

    LiveUserTierInfo {
        subscription_tier,
        tier_id,
        has_paid_pro_lock,
        quota_floors,
    }
}

fn is_five_hour_bucket_id(bucket_id: &str) -> bool {
    matches!(
        bucket_id.trim().to_ascii_lowercase().as_str(),
        "gemini-5h" | "gemini:5h" | "3p-5h" | "claude:5h"
    )
}

fn is_gemini_summary_bucket_id(bucket_id: &str) -> bool {
    matches!(
        bucket_id.trim().to_ascii_lowercase().as_str(),
        "gemini-5h" | "gemini:5h" | "gemini-weekly" | "gemini:weekly"
    )
}

fn is_claude_summary_bucket_id(bucket_id: &str) -> bool {
    matches!(
        bucket_id.trim().to_ascii_lowercase().as_str(),
        "3p-5h" | "claude:5h" | "3p-weekly" | "claude:weekly"
    )
}

fn clamp_bucket_with_live_floor(
    quota: &mut crate::models::QuotaData,
    target_names: &[&str],
    floor: Option<&(i32, String)>,
) {
    let Some((floor_pct, floor_rt)) = floor else {
        return;
    };
    if let Some(slot) = quota.models.iter_mut().find(|m| {
        let lower = m.name.trim().to_ascii_lowercase();
        target_names.iter().any(|t| lower == *t)
    }) {
        if slot.percentage > *floor_pct {
            slot.percentage = *floor_pct;
            if slot.reset_time.trim().is_empty() && !floor_rt.is_empty() {
                slot.reset_time = floor_rt.clone();
            }
        }
    }
}

fn merge_ls_summary_into_quota(
    prev_quota: Option<&crate::models::QuotaData>,
    incoming_buckets: Vec<(String, Option<String>, i32, String)>,
    live_tier: &LiveUserTierInfo,
    now_ts: i64,
    clamp_with_prev_buckets: bool,
) -> crate::models::QuotaData {
    let incoming_ids: HashSet<String> = incoming_buckets
        .iter()
        .map(|(id, _, _, _)| id.trim().to_ascii_lowercase())
        .collect();
    let incoming_has_5h = incoming_ids.iter().any(|id| is_five_hour_bucket_id(id));
    let incoming_has_claude = incoming_ids.iter().any(|id| is_claude_summary_bucket_id(id));

    let mut next_quota = prev_quota.cloned().unwrap_or_default();
    // 清理历史非汇总单模型条目及服务端已不再返回的旧汇总桶（如 Pro 降级为 Free）
    next_quota.models.retain(|m| {
        let lower = m.name.trim().to_ascii_lowercase();
        crate::modules::quota::is_summary_bucket(&lower) && incoming_ids.contains(&lower)
    });

    for (bucket_id, display_name, pct, reset_time) in incoming_buckets {
        if let Some(existing) = next_quota
            .models
            .iter_mut()
            .find(|m| m.name.eq_ignore_ascii_case(&bucket_id))
        {
            existing.percentage = pct;
            if display_name.is_some() {
                existing.display_name = display_name;
            }
            existing.reset_time = reset_time;
        } else {
            next_quota.add_model(bucket_id, display_name, pct, reset_time);
        }
    }

    // 用 GetUserStatus 实时模型额度下压滞后的汇总桶（无 5h 桶时短窗口下限落到 weekly 桶）
    if next_quota
        .models
        .iter()
        .any(|m| matches!(m.name.to_ascii_lowercase().as_str(), "gemini-5h" | "gemini:5h"))
    {
        clamp_bucket_with_live_floor(
            &mut next_quota,
            &["gemini-5h", "gemini:5h"],
            live_tier.quota_floors.gemini_short.as_ref(),
        );
    } else {
        clamp_bucket_with_live_floor(
            &mut next_quota,
            &["gemini-weekly", "gemini:weekly"],
            live_tier.quota_floors.gemini_short.as_ref(),
        );
    }
    clamp_bucket_with_live_floor(
        &mut next_quota,
        &["gemini-weekly", "gemini:weekly"],
        live_tier.quota_floors.gemini_long.as_ref(),
    );

    if next_quota
        .models
        .iter()
        .any(|m| matches!(m.name.to_ascii_lowercase().as_str(), "3p-5h" | "claude:5h"))
    {
        clamp_bucket_with_live_floor(
            &mut next_quota,
            &["3p-5h", "claude:5h"],
            live_tier.quota_floors.claude_short.as_ref(),
        );
    } else {
        clamp_bucket_with_live_floor(
            &mut next_quota,
            &["3p-weekly", "claude:weekly"],
            live_tier.quota_floors.claude_short.as_ref(),
        );
    }
    clamp_bucket_with_live_floor(
        &mut next_quota,
        &["3p-weekly", "claude:weekly"],
        live_tier.quota_floors.claude_long.as_ref(),
    );

    // 同未到期周期（resetTime 差 <= 60s）且未恢复 100% 时单调防回弹，防止滞后汇总缓存反向抬高已下压的百分比；
    // 切号后首次同步或手动强刷（clamp_with_prev_buckets == false）时跳过该限制，直接以客户端实时额度覆盖软件旧值。
    if clamp_with_prev_buckets {
        if let Some(prev_q) = prev_quota {
            for slot in &mut next_quota.models {
                if slot.percentage >= 100 {
                    continue;
                }
                let Ok(next_rt_ts) = chrono::DateTime::parse_from_rfc3339(slot.reset_time.trim())
                    .map(|dt| dt.timestamp())
                else {
                    continue;
                };
                let Some(prev_slot) = prev_q
                    .models
                    .iter()
                    .find(|m| m.name.eq_ignore_ascii_case(&slot.name))
                else {
                    continue;
                };
                let Ok(prev_rt_ts) =
                    chrono::DateTime::parse_from_rfc3339(prev_slot.reset_time.trim())
                        .map(|dt| dt.timestamp())
                else {
                    continue;
                };
                if prev_rt_ts > now_ts
                    && (next_rt_ts - prev_rt_ts).abs() <= 60
                    && prev_slot.percentage < slot.percentage
                {
                    slot.percentage = prev_slot.percentage.clamp(0, 100);
                }
            }
        }
    }

    if live_tier.subscription_tier.is_some() {
        next_quota.subscription_tier = live_tier.subscription_tier.clone();
        next_quota.tier_id = live_tier.tier_id.clone();
    } else if !incoming_has_5h && !incoming_has_claude {
        next_quota.subscription_tier = Some("FREE".to_string());
        next_quota.tier_id = None;
    }
    if live_tier.has_paid_pro_lock.is_some() {
        next_quota.has_paid_pro_lock = live_tier.has_paid_pro_lock;
    }

    next_quota.last_updated = now_ts;
    next_quota
}

fn should_auto_downgrade_label_to_free(
    existing_custom_label: Option<&str>,
    quota: &crate::models::QuotaData,
) -> bool {
    let is_now_free = !crate::modules::quota::is_pro_quota(quota)
        && !crate::modules::quota::is_ultra_quota(quota);
    if !is_now_free {
        return false;
    }
    existing_custom_label
        .and_then(|raw| crate::modules::quota::normalize_custom_label(Some(raw)))
        .is_some_and(|label| label != "Free")
}

fn build_quota_data_from_ls_summary_items(
    items: &[serde_json::Value],
    user_status: Option<&serde_json::Value>,
) -> Option<crate::models::QuotaData> {
    let incoming = parse_ls_incoming_buckets(items);
    if incoming.is_empty() {
        return None;
    }
    let now_ts = chrono::Utc::now().timestamp();
    let window_hints = extract_summary_window_hints(&incoming);
    let live_tier = extract_live_user_tier_info_at(user_status, now_ts, window_hints);
    Some(merge_ls_summary_into_quota(
        None,
        incoming,
        &live_tier,
        now_ts,
        false,
    ))
}

/// 切号拉起客户端后由健康检查直接只读探测本机 LS：
/// 仅当 LS 自身返回对齐目标邮箱（不走 state.vscdb 回退）时返回 true；
/// 若同时已返回有效配额，立即以客户端实时数据权威覆盖软件记录并广播 UI 刷新。
pub async fn probe_and_sync_switched_account(account_id: &str, target_email: &str) -> bool {
    let Some(hub) = tokio::task::spawn_blocking(discover_active_hub_daemon)
        .await
        .ok()
        .flatten()
    else {
        return false;
    };
    let Some(bundle) = fetch_hub_quota_summary_bundle(&hub, false).await else {
        return false;
    };
    let Some(ls_email) = extract_single_aligned_ls_email(&bundle) else {
        return false;
    };
    if !ls_email.eq_ignore_ascii_case(target_email.trim()) {
        return false;
    }

    set_verified_ls_email(&ls_email);
    set_runtime_state(true);

    if let Some(items) = extract_quota_groups_array(bundle.get("quotaSummary")).cloned() {
        let _sync_guard = QUOTA_SYNC_LOCK.lock().await;
        let user_status = bundle.get("userStatus").cloned();
        let acc_id = account_id.to_string();
        let synced = tokio::task::spawn_blocking(move || {
            apply_ls_summary_items_to_account(
                &acc_id,
                &items,
                user_status.as_ref(),
                QuotaApplyMode::AuthoritativeClientOverwrite,
            )
        })
        .await
        .ok()
        .flatten();

        if let Some(outcome) = synced {
            mark_account_authoritatively_synced(account_id);
            clear_quota_unaligned_backoff();
            let all_5h_full = !outcome.pending_recheck
                && is_quota_all_5h_full(&outcome.latest_quota, chrono::Utc::now().timestamp());
            if let Ok(mut guard) = LAST_QUOTA_SYNC.get_or_init(|| Mutex::new(None)).lock() {
                *guard = Some((Instant::now(), ls_email, String::new(), all_5h_full));
            }
            if outcome.changed {
                events::emit(AppEvent::AccountsChanged);
            }
        }
    }

    true
}

pub async fn probe_local_live_account_snapshot() -> Option<LocalLiveAccountSnapshot> {
    let hub = tokio::task::spawn_blocking(discover_active_hub_daemon)
        .await
        .ok()
        .flatten()?;
    let bundle = fetch_hub_quota_summary_bundle(&hub, false).await?;
    let email = extract_single_aligned_ls_email(&bundle);
    let display_name = ["userStatus", "localUserInfo", "authStatus"]
        .iter()
        .find_map(|k| bundle.get(*k).and_then(extract_display_name_recursive));
    let quota = extract_quota_groups_array(bundle.get("quotaSummary")).and_then(|items| {
        build_quota_data_from_ls_summary_items(items, bundle.get("userStatus"))
    });

    if email.is_none() && quota.is_none() {
        return None;
    }
    if let Some(ref e) = email {
        set_verified_ls_email(e);
    }
    Some(LocalLiveAccountSnapshot {
        email,
        display_name,
        quota,
    })
}

pub async fn flush_current_hot_account_quota_before_switch() {
    let Some(cur) = tokio::task::spawn_blocking(|| crate::modules::get_current_account().ok().flatten())
        .await
        .ok()
        .flatten()
    else {
        return;
    };
    let Some(hub) = tokio::task::spawn_blocking(discover_active_hub_daemon)
        .await
        .ok()
        .flatten()
    else {
        return;
    };
    let Ok(_sync_guard) =
        tokio::time::timeout(HUB_RPC_SWITCH_FLUSH_FORCE_TIMEOUT, QUOTA_SYNC_LOCK.lock()).await
    else {
        crate::modules::logger::log_warn(
            "[Switch] 等待配额同步锁超时（3s），跳过切前刷盘以免阻断切号",
        );
        return;
    };
    let allow_force = crate::modules::config::get_user_config().quota_refresh_minutes > 0;
    let bundle_opt = if allow_force {
        let forced = fetch_hub_quota_summary_bundle_with_timeout(
            &hub,
            true,
            HUB_RPC_SWITCH_FLUSH_FORCE_TIMEOUT,
        )
        .await;
        if forced
            .as_ref()
            .and_then(|b| b.get("quotaSummary"))
            .is_some()
        {
            forced
        } else {
            fetch_hub_quota_summary_bundle(&hub, false).await
        }
    } else {
        fetch_hub_quota_summary_bundle(&hub, false).await
    };
    let Some(bundle) = bundle_opt else {
        return;
    };
    let single_ls_email = extract_single_aligned_ls_email(&bundle);
    if !is_bundle_aligned_with_local_fallback(&bundle, &cur.email, single_ls_email.as_deref()).await
    {
        return;
    }
    let Some(items) = extract_quota_groups_array(bundle.get("quotaSummary")).cloned() else {
        return;
    };
    let user_status = bundle.get("userStatus").cloned();
    let acc_id = cur.id.clone();
    let _ = tokio::task::spawn_blocking(move || {
        apply_ls_summary_items_to_account(
            &acc_id,
            &items,
            user_status.as_ref(),
            QuotaApplyMode::FlushBeforeSwitch,
        );
    })
    .await;
}

fn summary_buckets_snapshot(quota: &crate::models::QuotaData) -> Vec<(String, i32, String)> {
    let mut list: Vec<(String, i32, String)> = quota
        .models
        .iter()
        .filter(|m| crate::modules::quota::is_summary_bucket(&m.name))
        .map(|m| {
            (
                m.name.trim().to_ascii_lowercase(),
                m.percentage,
                m.reset_time.trim().to_string(),
            )
        })
        .collect();
    list.sort_by(|a, b| a.0.cmp(&b.0));
    list
}

const RESET_UNEXPIRED_MIN_LEAD_SECS: i64 = 60;
const RESET_FULL_RECOVERY_MAX_PREV_PCT: i32 = 97;
const RESET_SURGE_MIN_DELTA_PCT: i32 = 5;
const RESET_FULL_MIN_TIME_ADVANCE_SECS: i64 = 300;
const RESET_SURGE_MIN_TIME_ADVANCE_SECS: i64 = 600;
const RESET_SURGE_MIN_NEW_WINDOW_SECS: i64 = 6 * 86_400;
/// 谷歌提前重置仅针对 Gemini 周限额（Claude 额度独立计算，不参与检测与冷号联动）
const EARLY_RESET_WEEKLY_BUCKET_GROUPS: [(&str, &[&str]); 1] =
    [("gemini-weekly", &["gemini-weekly", "gemini:weekly"])];

fn effective_tier_rank(quota: &crate::models::QuotaData) -> u8 {
    if crate::modules::quota::is_ultra_quota(quota) {
        2
    } else if crate::modules::quota::is_pro_quota(quota) {
        1
    } else {
        0
    }
}

fn expand_triggered_buckets_to_model_groups(triggered: &[&'static str]) -> Vec<&'static str> {
    if triggered.iter().any(|b| is_gemini_summary_bucket_id(b)) {
        vec!["gemini-weekly", "gemini-5h"]
    } else {
        Vec::new()
    }
}

fn format_reset_group_labels(group_buckets: &[&str]) -> &'static str {
    if group_buckets.iter().any(|b| is_gemini_summary_bucket_id(b)) {
        "Gemini"
    } else {
        "Unknown"
    }
}

/// 检测未到期（`prev_reset_ts > now_ts + 60`）的周限额分桶是否在同套餐档位下发生真实重置：
/// 1. 原值 `<= 97%` 且恢复至 `100%`，且 `resetTime` 清空或明确推后 `> 5 分钟`；或
/// 2. 使用过程中单次突增 `> 5%`，且 `resetTime` 明确推进至新的 ~7 天周期（比原 `resetTime` 晚 `> 10 分钟` 且距今 `>= 6 天`）。
fn detect_early_reset_buckets(
    prev: &crate::models::QuotaData,
    next: &crate::models::QuotaData,
    now_ts: i64,
) -> Vec<&'static str> {
    if effective_tier_rank(prev) != effective_tier_rank(next) {
        return Vec::new();
    }
    let mut triggered = Vec::new();
    for &(canonical_bucket, aliases) in &EARLY_RESET_WEEKLY_BUCKET_GROUPS {
        let Some(prev_slot) = prev.models.iter().find(|m| {
            let trimmed = m.name.trim();
            aliases.iter().any(|a| trimmed.eq_ignore_ascii_case(a))
        }) else {
            continue;
        };
        let Some(next_slot) = next.models.iter().find(|m| {
            let trimmed = m.name.trim();
            aliases.iter().any(|a| trimmed.eq_ignore_ascii_case(a))
        }) else {
            continue;
        };
        let prev_pct = prev_slot.percentage.clamp(0, 100);
        let next_pct = next_slot.percentage.clamp(0, 100);
        let recovered_to_full =
            prev_pct <= RESET_FULL_RECOVERY_MAX_PREV_PCT && next_pct >= 100;
        let surged_in_use = next_pct - prev_pct > RESET_SURGE_MIN_DELTA_PCT;
        if !recovered_to_full && !surged_in_use {
            continue;
        }
        let Ok(prev_reset_ts) =
            chrono::DateTime::parse_from_rfc3339(prev_slot.reset_time.trim()).map(|dt| dt.timestamp())
        else {
            continue;
        };
        if prev_reset_ts - now_ts <= RESET_UNEXPIRED_MIN_LEAD_SECS {
            continue;
        }
        let next_rt = next_slot.reset_time.trim();
        let next_reset_ts_opt = if next_rt.is_empty() {
            None
        } else {
            chrono::DateTime::parse_from_rfc3339(next_rt)
                .ok()
                .map(|dt| dt.timestamp())
        };
        let is_valid_reset = if recovered_to_full {
            next_rt.is_empty()
                || next_reset_ts_opt
                    .is_some_and(|ts| ts > prev_reset_ts + RESET_FULL_MIN_TIME_ADVANCE_SECS)
        } else {
            next_reset_ts_opt.is_some_and(|ts| {
                ts > prev_reset_ts + RESET_SURGE_MIN_TIME_ADVANCE_SECS
                    && ts - now_ts >= RESET_SURGE_MIN_NEW_WINDOW_SECS
            })
        };
        if is_valid_reset {
            triggered.push(canonical_bucket);
        }
    }
    triggered
}

/// 提前重置二次复检状态机：首次命中时暂存 `baseline_quota` 并返回 `(空, true)` 以暂缓落盘、3s 后复检；
/// 下次轮询对同一账号复用 `baseline_quota` 再次命中才确认触发，否则自动取消防单次抖动误判。
fn evaluate_live_reset_confirmation(
    pending_slot: &mut Option<PendingLiveReset>,
    account_id: &str,
    prev_quota: &crate::models::QuotaData,
    next_quota: &crate::models::QuotaData,
    now_ts: i64,
) -> (Vec<&'static str>, bool) {
    if let Some(pending) = pending_slot.take() {
        if pending.account_id == account_id {
            let second_hits =
                detect_early_reset_buckets(&pending.baseline_quota, next_quota, now_ts);
            let confirmed: Vec<&'static str> = pending
                .first_buckets
                .into_iter()
                .filter(|b| second_hits.contains(b))
                .collect();
            return (confirmed, false);
        }
    }

    let first_hits = detect_early_reset_buckets(prev_quota, next_quota, now_ts);
    if !first_hits.is_empty() {
        *pending_slot = Some(PendingLiveReset {
            account_id: account_id.to_string(),
            baseline_quota: prev_quota.clone(),
            first_buckets: first_hits,
        });
        return (Vec::new(), true);
    }
    (Vec::new(), false)
}

/// 仅更新冷号已存在的对应汇总桶（不给 Free 账号凭空新增 5h 桶），
/// 并写入 `reset_time = now_rfc3339` 以便配额投影识别为 `is_reset = true` 且 `100%`。
fn apply_early_reset_buckets_to_cold_quota(
    cold_quota: &mut crate::models::QuotaData,
    buckets: &[&str],
    now_ts: i64,
) -> bool {
    let now_rfc3339 = chrono::DateTime::from_timestamp(now_ts, 0)
        .unwrap_or_else(chrono::Utc::now)
        .to_rfc3339();
    let mut changed = false;
    for &bucket in buckets {
        let aliases: &[&str] = match bucket {
            "gemini-weekly" => &["gemini-weekly", "gemini:weekly"],
            "gemini-5h" => &["gemini-5h", "gemini:5h"],
            _ => continue,
        };
        if let Some(slot) = cold_quota.models.iter_mut().find(|m| {
            let lower = m.name.trim().to_ascii_lowercase();
            aliases.iter().any(|a| lower == *a)
        }) {
            let reset_ts = chrono::DateTime::parse_from_rfc3339(slot.reset_time.trim())
                .ok()
                .map(|dt| dt.timestamp());
            let already_marked_reset = slot.percentage >= 100 && reset_ts.is_some_and(|ts| ts <= now_ts);
            if !already_marked_reset {
                slot.percentage = 100;
                slot.reset_time = now_rfc3339.clone();
                changed = true;
            }
        }
    }
    changed
}

fn propagate_early_reset_to_cold_accounts(
    hot_account_id: &str,
    hot_email: &str,
    triggered_buckets: &[&'static str],
    now_ts: i64,
) -> usize {
    let group_buckets = expand_triggered_buckets_to_model_groups(triggered_buckets);
    if group_buckets.is_empty() {
        return 0;
    }
    let mut updated_count = 0usize;
    if let Ok(accounts) = crate::modules::list_accounts() {
        for acc in accounts {
            if acc.id == hot_account_id {
                continue;
            }
            let Some(mut cold_quota) = acc.quota else {
                continue;
            };
            if apply_early_reset_buckets_to_cold_quota(&mut cold_quota, &group_buckets, now_ts) {
                if let Err(err) = crate::modules::update_account_quota(&acc.id, cold_quota) {
                    crate::modules::logger::log_warn(&format!(
                        "[HubTelemetry] 同步提前重置到冷号 {} 失败: {}",
                        acc.email, err
                    ));
                } else {
                    updated_count += 1;
                }
            }
        }
    }

    let group_text = format_reset_group_labels(&group_buckets);
    let scene_text = "周限额连续两次检查确认";
    crate::modules::logger::log_info(&format!(
        "[HubTelemetry] 账号 {} 检测到谷歌提前重置（{} · {}），已同步重置 {} 个休眠账号",
        hot_email, group_text, scene_text, updated_count
    ));
    crate::modules::telegram::notify_if_enabled(format!(
        "🔄 检测到谷歌重置额度（{} · {}）\n当前账号：{}\n已同步重置休眠账号：{} 个",
        group_text, scene_text, hot_email, updated_count
    ));
    updated_count
}

struct QuotaApplyOutcome {
    changed: bool,
    latest_quota: crate::models::QuotaData,
    pending_recheck: bool,
}

fn apply_ls_summary_items_to_account(
    account_id: &str,
    items: &[serde_json::Value],
    user_status: Option<&serde_json::Value>,
    mode: QuotaApplyMode,
) -> Option<QuotaApplyOutcome> {
    let target_acc = crate::modules::load_account(account_id).ok()?;
    let incoming_buckets = parse_ls_incoming_buckets(items);
    if incoming_buckets.is_empty() {
        return None;
    }

    let now_ts = chrono::Utc::now().timestamp();
    let prev_quota = target_acc.quota.as_ref();
    let prev_snapshot = prev_quota.map(summary_buckets_snapshot).unwrap_or_default();
    let prev_tier = prev_quota.and_then(|q| q.subscription_tier.clone());
    let prev_tier_id = prev_quota.and_then(|q| q.tier_id.clone());
    let prev_lock = prev_quota.and_then(|q| q.has_paid_pro_lock);
    let prev_model_count = prev_quota.map(|q| q.models.len()).unwrap_or(0);

    let window_hints = extract_summary_window_hints(&incoming_buckets);
    let live_tier = extract_live_user_tier_info_at(user_status, now_ts, window_hints);
    let clamp_with_prev_buckets = !matches!(mode, QuotaApplyMode::AuthoritativeClientOverwrite);
    let next_quota = merge_ls_summary_into_quota(
        prev_quota,
        incoming_buckets,
        &live_tier,
        now_ts,
        clamp_with_prev_buckets,
    );

    let mut confirmed_reset_buckets: Vec<&'static str> = Vec::new();
    let mut pending_recheck = false;

    if let Some(prev_q) = prev_quota {
        match mode {
            QuotaApplyMode::LiveSessionPoll | QuotaApplyMode::AuthoritativeClientOverwrite => {
                if let Ok(mut guard) = PENDING_LIVE_RESET.get_or_init(|| Mutex::new(None)).lock() {
                    let (confirmed, hold) = evaluate_live_reset_confirmation(
                        &mut guard,
                        account_id,
                        prev_q,
                        &next_quota,
                        now_ts,
                    );
                    confirmed_reset_buckets = confirmed;
                    pending_recheck = hold;
                }
            }
            QuotaApplyMode::FlushBeforeSwitch => {
                if let Ok(mut guard) = PENDING_LIVE_RESET.get_or_init(|| Mutex::new(None)).lock() {
                    *guard = None;
                }
            }
        }
    }

    // 仅常规后台轮询首次命中提前重置时暂缓落盘；权威覆盖模式（切号后首轮 / 手动强刷）直接以客户端实时额度落盘，
    // 仅在内存保留 PendingLiveReset 基准供 3 秒后复检联动其余休眠冷号
    if pending_recheck && matches!(mode, QuotaApplyMode::LiveSessionPoll) {
        return Some(QuotaApplyOutcome {
            changed: false,
            latest_quota: prev_quota.cloned().unwrap_or(next_quota),
            pending_recheck: true,
        });
    }

    let next_snapshot = summary_buckets_snapshot(&next_quota);
    let quota_changed = next_snapshot != prev_snapshot
        || next_quota.subscription_tier != prev_tier
        || next_quota.tier_id != prev_tier_id
        || next_quota.has_paid_pro_lock != prev_lock
        || next_quota.models.len() != prev_model_count;

    if quota_changed {
        let _ = crate::modules::update_account_quota(account_id, next_quota.clone());
    }

    let mut cold_propagated = 0usize;
    if !confirmed_reset_buckets.is_empty() {
        cold_propagated = propagate_early_reset_to_cold_accounts(
            account_id,
            &target_acc.email,
            &confirmed_reset_buckets,
            now_ts,
        );
    }

    let label_auto_updated =
        should_auto_downgrade_label_to_free(target_acc.custom_label.as_deref(), &next_quota);
    if label_auto_updated {
        if let Err(err) = crate::modules::account::update_account_preferences(
            account_id,
            Some("Free".to_string()),
        ) {
            crate::modules::logger::log_warn(&format!(
                "[HubTelemetry] 自动将降级账号 {} 标签更新为 Free 失败: {}",
                target_acc.email, err
            ));
        } else {
            crate::modules::logger::log_info(&format!(
                "[HubTelemetry] 检测到账号 {} 实际已降级为 Free，已自动将标签更新为 Free",
                target_acc.email
            ));
        }
    }

    Some(QuotaApplyOutcome {
        changed: quota_changed || label_auto_updated || cold_propagated > 0,
        latest_quota: next_quota,
        pending_recheck: false,
    })
}

/// 判断所有应生效的短周期额度桶是否均满额（100%），用于决定无对话活动时是否退避至 20s 慢轮询：
/// 存在 `gemini_5h` 时检查 `gemini_5h`，无 `gemini_5h` 时（如 Free 账号）回退检查 `gemini_weekly`；
/// 具备 Claude 能力时 `claude_5h` 必须存在且满额。
fn is_quota_all_5h_full(quota: &crate::models::QuotaData, now_ts: i64) -> bool {
    let dq = crate::modules::quota::extract_display_quotas(quota);
    let gemini_full = if let Some(ref g5) = dq.gemini_5h {
        crate::modules::quota::project_bucket(
            crate::modules::quota::BucketKind::FiveHour,
            g5,
            now_ts,
        )
        .percentage
            >= 100
    } else {
        dq.gemini_weekly.as_ref().is_some_and(|gw| {
            crate::modules::quota::project_bucket(
                crate::modules::quota::BucketKind::Weekly,
                gw,
                now_ts,
            )
            .percentage
                >= 100
        })
    };
    if !gemini_full {
        return false;
    }
    let expects_claude = dq.claude_weekly.is_some()
        || dq.claude_5h.is_some()
        || crate::modules::quota::has_claude_model_capability(quota);
    if expects_claude {
        dq.claude_5h.as_ref().is_some_and(|m| {
            crate::modules::quota::project_bucket(
                crate::modules::quota::BucketKind::FiveHour,
                m,
                now_ts,
            )
            .percentage
                >= 100
        })
    } else {
        true
    }
}

async fn maybe_trigger_auto_rotate_if_exhausted(
    current_id: &str,
    current_email: &str,
    quota: &crate::models::QuotaData,
) {
    if crate::modules::account::ANTIGRAVITY_SWITCH_GATE.available_permits() == 0 {
        return;
    }
    let cfg = crate::modules::config::get_user_config();
    let mode = cfg.auto_switch_mode.trim().to_ascii_lowercase();
    if mode == "off" || mode.is_empty() {
        return;
    }
    let now_ts = chrono::Utc::now().timestamp();
    let Some(exhausted_target) =
        crate::modules::quota::detect_exhausted_target_for_mode(quota, &mode, now_ts)
    else {
        return;
    };

    let state_lock = AUTO_ROTATE_STATE.get_or_init(|| Mutex::new(AutoRotateState::default()));
    {
        let Ok(st) = state_lock.lock() else {
            return;
        };
        let (allowed, _) = can_auto_rotate_attempt(st.tripped, st.tripped_at, Instant::now());
        if !allowed || st.pending_token.is_some() {
            return;
        }
        if st
            .last_attempt
            .is_some_and(|t| t.elapsed() < AUTO_ROTATE_COOLDOWN)
        {
            return;
        }
    }

    let selection_target = if mode == "both" {
        crate::modules::quota::ExhaustedQuotaTarget::Both
    } else {
        exhausted_target
    };
    let current_id_owned = current_id.to_string();
    let candidate = tokio::task::spawn_blocking(move || {
        let accounts = crate::modules::list_accounts().ok()?;
        let selection = crate::modules::quota::select_best_auto_rotate_candidate(
            &accounts,
            &current_id_owned,
            selection_target,
            now_ts,
        )?;
        let label_states = crate::modules::quota::resolve_account_label_states(&accounts);
        let short_name = format_masked_account_name(&selection.account_email);
        let label = label_states
            .get(&selection.account_id)
            .map(|s| s.display_label.as_str())
            .unwrap_or("");
        let target_display = if label.is_empty() {
            short_name
        } else {
            format!("{} {}", short_name, label)
        };
        Some((selection, target_display))
    })
    .await
    .ok()
    .flatten();

    let Some((selection, target_display)) = candidate else {
        let key = (
            current_email.to_string(),
            format!("{}:{}", mode, exhausted_target.label()),
        );
        let should_notify = state_lock
            .lock()
            .map(|mut st| {
                if st.last_no_candidate_key.as_ref() == Some(&key) {
                    false
                } else {
                    st.last_no_candidate_key = Some(key);
                    true
                }
            })
            .unwrap_or(false);
        if should_notify {
            crate::modules::logger::log_warn(&format!(
                "[AutoRotate] 当前账号 {} {} 组已归零 (mode={})，但已启用账号中暂无可用候选",
                current_email,
                exhausted_target.label(),
                mode
            ));
            crate::modules::telegram::notify_if_enabled(format!(
                "⚠️ 自动切号提醒：当前账号 {} {} 额度已归零（策略: {}），但已启用账号中暂无对应组可用候选账号。",
                current_email,
                exhausted_target.label(),
                mode
            ));
        }
        return;
    };

    if crate::service::account_switch_cooldown_remaining_secs().is_some() {
        return;
    }

    let cancel_flag = Arc::new(AtomicBool::new(false));
    let (seq, is_half_open_probe) = {
        let Ok(mut st) = state_lock.lock() else {
            return;
        };
        let (allowed, half_open) =
            can_auto_rotate_attempt(st.tripped, st.tripped_at, Instant::now());
        if !allowed
            || st.pending_token.is_some()
            || st
                .last_attempt
                .is_some_and(|t| t.elapsed() < AUTO_ROTATE_COOLDOWN)
            || crate::service::account_switch_cooldown_remaining_secs().is_some()
        {
            return;
        }
        st.next_seq = st.next_seq.wrapping_add(1);
        let s = st.next_seq;
        st.pending_token = Some((s, cancel_flag.clone()));
        st.last_no_candidate_key = None;
        (s, half_open)
    };

    let target_id = selection.account_id.clone();
    let target_email = selection.account_email.clone();
    let from_id = current_id.to_string();
    let from_email = current_email.to_string();
    let exhausted_label = exhausted_target.label().to_string();
    crate::modules::logger::log_info(&format!(
        "[AutoRotate] 检测到 {} {} 组余额归零 (mode={})，优选已启用账号 {}（{}），启动 {}s 顶栏倒计时",
        from_email,
        exhausted_label,
        mode,
        target_email,
        selection.reason,
        AUTO_ROTATE_COUNTDOWN_SECS
    ));

    crate::service::spawn(async move {
        let cancel_notify = auto_rotate_cancel_notify();
        let should_abort = |flag: &AtomicBool, expected_from_id: &str| -> bool {
            if flag.load(Ordering::SeqCst)
                || STOP_REQUESTED.load(Ordering::SeqCst)
                || crate::modules::account::ANTIGRAVITY_SWITCH_GATE.available_permits() == 0
                || crate::service::account_switch_cooldown_remaining_secs().is_some()
            {
                return true;
            }
            let cur_mode = crate::modules::config::get_user_config()
                .auto_switch_mode
                .trim()
                .to_ascii_lowercase();
            if cur_mode == "off" || cur_mode.is_empty() {
                return true;
            }
            crate::modules::get_current_account_id()
                .ok()
                .flatten()
                .as_deref()
                != Some(expected_from_id)
        };

        let clear_pending = |expected_seq: u64, mark_attempt: bool| {
            if let Ok(mut st) = AUTO_ROTATE_STATE
                .get_or_init(|| Mutex::new(AutoRotateState::default()))
                .lock()
            {
                if st.pending_token.as_ref().is_some_and(|(s, _)| *s == expected_seq) {
                    st.pending_token = None;
                }
                if mark_attempt {
                    st.last_attempt = Some(Instant::now());
                }
            }
        };

        for rem in (1..=AUTO_ROTATE_COUNTDOWN_SECS).rev() {
            if should_abort(&cancel_flag, &from_id) {
                clear_pending(seq, false);
                events::emit(AppEvent::AutoSwitchCountdownChanged(None));
                return;
            }
            events::emit(AppEvent::AutoSwitchCountdownChanged(Some(
                AutoSwitchCountdownSnapshot {
                    remaining_secs: rem,
                    target_display: target_display.clone(),
                    exhausted_group: exhausted_label.clone(),
                },
            )));
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                _ = cancel_notify.notified() => {}
            }
            if should_abort(&cancel_flag, &from_id) {
                clear_pending(seq, false);
                events::emit(AppEvent::AutoSwitchCountdownChanged(None));
                return;
            }
        }

        clear_pending(seq, true);
        events::emit(AppEvent::AutoSwitchCountdownChanged(None));

        match crate::service::perform_switch_account_internal(
            target_id,
            crate::service::SwitchTriggerSource::AutoRotate,
        )
        .await
        {
            Ok(_) => {
                reset_auto_rotate_circuit_breaker();
                let status = tokio::task::spawn_blocking(get_runtime_status).await.ok();
                if let Some(st) = status {
                    events::emit(AppEvent::CapsuleStatusChanged(st));
                }
            }
            Err(err) => {
                crate::modules::logger::log_warn(&format!(
                    "[AutoRotate] 自动切号失败 ({} -> {}, half_open={}): {}",
                    from_email, target_email, is_half_open_probe, err
                ));
                let tripped_newly = AUTO_ROTATE_STATE
                    .get_or_init(|| Mutex::new(AutoRotateState::default()))
                    .lock()
                    .map(|mut st| {
                        let was_tripped = st.tripped;
                        st.consecutive_failures = st.consecutive_failures.saturating_add(1);
                        if st.consecutive_failures >= 2 || was_tripped {
                            st.tripped = true;
                            st.tripped_at = Some(Instant::now());
                            !was_tripped
                        } else {
                            false
                        }
                    })
                    .unwrap_or(false);
                if tripped_newly {
                    let status = tokio::task::spawn_blocking(get_runtime_status).await.ok();
                    if let Some(st) = status {
                        events::emit(AppEvent::CapsuleStatusChanged(st));
                    }
                    crate::modules::telegram::notify_if_enabled(format!(
                        "🛑 自动切号已熔断：连续 2 次自动切号失败（最近错误：{}），已暂停自动切号（15 分钟后自动半开试探，也可在主面板一键恢复）。",
                        err
                    ));
                }
            }
        }
    });
}

enum HotQuotaBundleOutcome {
    Synced,
    NoManagedAccount,
    IdentityUnaligned,
    EmptyQuotaBuckets,
}

fn mark_quota_unaligned_backoff_now() {
    if let Ok(mut guard) = LAST_QUOTA_UNALIGNED_ATTEMPT
        .get_or_init(|| Mutex::new(None))
        .lock()
    {
        *guard = Some(Instant::now());
    }
}

fn clear_quota_unaligned_backoff() {
    if let Ok(mut guard) = LAST_QUOTA_UNALIGNED_ATTEMPT
        .get_or_init(|| Mutex::new(None))
        .lock()
    {
        *guard = None;
    }
}

async fn apply_hub_bundle_to_hot_account(
    bundle: &serde_json::Value,
    cur_brief: Option<(String, String)>,
    active_conv_fp: Option<&str>,
    force_authoritative: bool,
) -> HotQuotaBundleOutcome {
    let Some((cur_id, cur_email_raw)) = cur_brief else {
        if let Some(ls_email) = extract_single_aligned_ls_email(bundle) {
            set_verified_ls_email(&ls_email);
        }
        mark_quota_unaligned_backoff_now();
        return HotQuotaBundleOutcome::NoManagedAccount;
    };
    let cur_email = cur_email_raw.trim().to_string();

    let single_ls_email = extract_single_aligned_ls_email(bundle);
    let aligned_current =
        is_bundle_aligned_with_local_fallback(bundle, &cur_email, single_ls_email.as_deref()).await;

    let (target_acc_id, target_email, aligned) = if aligned_current {
        (cur_id, cur_email, true)
    } else if let Some(ref ls_email) = single_ls_email {
        let ls_email_owned = ls_email.clone();
        let matched_local = tokio::task::spawn_blocking(move || {
            let list = crate::modules::list_accounts().ok()?;
            let found = list
                .into_iter()
                .find(|a| a.email.eq_ignore_ascii_case(&ls_email_owned))?;
            if !found.enabled {
                let _ = crate::modules::account::set_account_enabled(&found.id, true);
            }
            let _ = crate::modules::account::restore_current_account_id(Some(found.id.clone()));
            Some((found.id, found.email))
        })
        .await
        .ok()
        .flatten();
        if let Some((id, em)) = matched_local {
            crate::modules::logger::log_info(&format!(
                "[HubTelemetry] 检测到官方客户端当前登录账号为 {}，已自动对齐本地活跃账号",
                em
            ));
            events::emit(AppEvent::AccountsChanged);
            (id, em, true)
        } else {
            (cur_id, cur_email, false)
        }
    } else {
        (cur_id, cur_email, false)
    };

    if !aligned {
        mark_quota_unaligned_backoff_now();
        return HotQuotaBundleOutcome::IdentityUnaligned;
    }

    set_verified_ls_email(&target_email);
    let Some(items) = extract_quota_groups_array(bundle.get("quotaSummary")).cloned() else {
        mark_quota_unaligned_backoff_now();
        return HotQuotaBundleOutcome::EmptyQuotaBuckets;
    };

    let user_status = bundle.get("userStatus").cloned();
    let acc_id = target_acc_id.clone();
    let apply_mode = if force_authoritative || !is_account_authoritatively_synced(&target_acc_id) {
        QuotaApplyMode::AuthoritativeClientOverwrite
    } else {
        QuotaApplyMode::LiveSessionPoll
    };
    let synced = tokio::task::spawn_blocking(move || {
        apply_ls_summary_items_to_account(&acc_id, &items, user_status.as_ref(), apply_mode)
    })
    .await
    .ok()
    .flatten();

    let Some(outcome) = synced else {
        mark_quota_unaligned_backoff_now();
        return HotQuotaBundleOutcome::EmptyQuotaBuckets;
    };

    mark_account_authoritatively_synced(&target_acc_id);
    clear_quota_unaligned_backoff();
    // 提前重置待二次复检时禁用 20s 满额退避，确保 3s 后立即执行复检
    let all_5h_full = !outcome.pending_recheck
        && is_quota_all_5h_full(&outcome.latest_quota, chrono::Utc::now().timestamp());
    if let Ok(mut guard) = LAST_QUOTA_SYNC.get_or_init(|| Mutex::new(None)).lock() {
        let conv_fp = match active_conv_fp {
            Some(fp) => fp.to_string(),
            None => guard
                .as_ref()
                .filter(|(_, cached_email, _, _)| cached_email.eq_ignore_ascii_case(&target_email))
                .map(|(_, _, fp, _)| fp.clone())
                .unwrap_or_default(),
        };
        *guard = Some((Instant::now(), target_email.clone(), conv_fp, all_5h_full));
    }
    if outcome.changed {
        events::emit(AppEvent::AccountsChanged);
    }
    maybe_trigger_auto_rotate_if_exhausted(&target_acc_id, &target_email, &outcome.latest_quota)
        .await;
    HotQuotaBundleOutcome::Synced
}

/// 持 `QUOTA_SYNC_LOCK` 直接发起强刷并复用统一对齐落盘与自动切号判定，消除与后台轮询竞态
pub async fn request_force_quota_refresh() -> Result<String, String> {
    if crate::modules::account::ANTIGRAVITY_SWITCH_GATE.available_permits() == 0 {
        return Err("正在切换账号或原生登录中，请稍后再试".to_string());
    }
    let Some(hub) = tokio::task::spawn_blocking(discover_active_hub_daemon)
        .await
        .ok()
        .flatten()
    else {
        return Err("客户端未运行".to_string());
    };
    let Some(_force_guard) = try_acquire_force_refresh_guard() else {
        return Err("正在刷新额度，请稍候".to_string());
    };
    let _sync_guard = QUOTA_SYNC_LOCK.lock().await;
    if crate::modules::account::ANTIGRAVITY_SWITCH_GATE.available_permits() == 0 {
        return Err("正在切换账号或原生登录中，请稍后再试".to_string());
    }

    let Some(bundle) = fetch_hub_quota_summary_bundle(&hub, true).await else {
        return Err("强刷请求超时或本地服务未响应".to_string());
    };
    let status = bundle
        .get("quotaHttpStatus")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    if status == 0 {
        return Err("强刷请求超时或本地服务未响应".to_string());
    }
    if status != 200 {
        return Err(format!("刷新额度失败（HTTP {}）", status));
    }

    if let Ok(mut guard) = LAST_FORCE_QUOTA_REFRESH
        .get_or_init(|| Mutex::new(None))
        .lock()
    {
        *guard = Some(Instant::now());
    }
    clear_quota_unaligned_backoff();

    let cur_brief = tokio::task::spawn_blocking(|| {
        crate::modules::account::get_current_account_brief().ok().flatten()
    })
    .await
    .ok()
    .flatten();

    set_runtime_state(true);
    match apply_hub_bundle_to_hot_account(&bundle, cur_brief, None, true).await {
        HotQuotaBundleOutcome::Synced => Ok("额度已刷新".to_string()),
        HotQuotaBundleOutcome::NoManagedAccount => Err("尚未导入或选择本地账号".to_string()),
        HotQuotaBundleOutcome::IdentityUnaligned => {
            Err("当前客户端登录账号未与本地账号库对齐".to_string())
        }
        HotQuotaBundleOutcome::EmptyQuotaBuckets => Err("本地服务未返回有效额度数据".to_string()),
    }
}

async fn sync_hot_account_quota_via_hub(hub: &HubDaemonInfo, active_conv_fp: &str) -> bool {
    if crate::modules::account::ANTIGRAVITY_SWITCH_GATE.available_permits() == 0 {
        return false;
    }

    let Ok(_sync_guard) = QUOTA_SYNC_LOCK.try_lock() else {
        return runtime_state()
            .lock()
            .map(|s| s.hub_connected)
            .unwrap_or(false);
    };

    let cur_brief = tokio::task::spawn_blocking(|| {
        crate::modules::account::get_current_account_brief().ok().flatten()
    })
    .await
    .ok()
    .flatten();
    let cur_email = cur_brief
        .as_ref()
        .map(|(_, email)| email.trim().to_string())
        .unwrap_or_default();

    let should_skip_by_interval = LAST_QUOTA_SYNC
        .get_or_init(|| Mutex::new(None))
        .lock()
        .ok()
        .is_some_and(|guard| {
            if let Some((ts, cached_email, cached_fp, all_5h_full)) = guard.as_ref() {
                if !cur_email.is_empty() && cached_email.eq_ignore_ascii_case(&cur_email) {
                    let interval = if *all_5h_full && cached_fp == active_conv_fp {
                        LS_QUOTA_IDLE_BACKOFF_INTERVAL
                    } else {
                        LS_QUOTA_SYNC_INTERVAL
                    };
                    return ts.elapsed() < interval;
                }
            }
            false
        });
    if should_skip_by_interval {
        return true;
    }

    let should_skip_unaligned_backoff = LAST_QUOTA_UNALIGNED_ATTEMPT
        .get_or_init(|| Mutex::new(None))
        .lock()
        .ok()
        .is_some_and(|guard| {
            guard.is_some_and(|ts| ts.elapsed() < LS_QUOTA_UNALIGNED_BACKOFF_INTERVAL)
        });
    if should_skip_unaligned_backoff {
        return runtime_state()
            .lock()
            .map(|s| s.hub_connected)
            .unwrap_or(false);
    }

    let refresh_mins = crate::modules::config::get_user_config().quota_refresh_minutes;
    let should_force = if refresh_mins > 0
        && cur_brief.is_some()
        && !FORCE_QUOTA_REFRESH_IN_FLIGHT.load(Ordering::SeqCst)
    {
        let now = Instant::now();
        LAST_FORCE_QUOTA_REFRESH
            .get_or_init(|| Mutex::new(None))
            .lock()
            .ok()
            .is_some_and(|mut guard| match *guard {
                Some(ts) => is_timed_force_refresh_due(Some(ts), now, refresh_mins),
                None => {
                    *guard = Some(now);
                    false
                }
            })
    } else {
        false
    };
    let force_guard = if should_force {
        try_acquire_force_refresh_guard()
    } else {
        None
    };
    let do_force = force_guard.is_some();
    let bundle_opt = fetch_hub_quota_summary_bundle(hub, do_force).await;
    if do_force {
        if let Ok(mut guard) = LAST_FORCE_QUOTA_REFRESH
            .get_or_init(|| Mutex::new(None))
            .lock()
        {
            *guard = Some(Instant::now());
        }
        if let Some(status) = bundle_opt
            .as_ref()
            .and_then(|b| b.get("quotaHttpStatus"))
            .and_then(|v| v.as_u64())
        {
            if status != 200 {
                crate::modules::logger::log_warn(&format!(
                    "[HubTelemetry] 定时额度强刷返回非 200 状态: HTTP {}",
                    status
                ));
            }
        }
    }
    drop(force_guard);

    let Some(bundle) = bundle_opt else {
        mark_quota_unaligned_backoff_now();
        return false;
    };

    let _ = apply_hub_bundle_to_hot_account(&bundle, cur_brief, Some(active_conv_fp), false).await;
    true
}

fn publish_floating_bar_snapshot_if_changed(next: FloatingBarSnapshot) {
    let changed = {
        let lock = LAST_FLOATING_SNAP.get_or_init(|| Mutex::new(FloatingBarSnapshot::default()));
        match lock.lock() {
            Ok(mut guard) => {
                if *guard == next {
                    false
                } else {
                    *guard = next.clone();
                    true
                }
            }
            Err(_) => false,
        }
    };
    if changed {
        events::emit(AppEvent::FloatingBarUpdated(next));
    }
}

async fn service_main_loop() {
    while !STOP_REQUESTED.load(Ordering::SeqCst) {
        let agy_running = tokio::task::spawn_blocking(crate::modules::process::is_antigravity_running)
            .await
            .unwrap_or(false);
        if !agy_running {
            if let Ok(mut guard) = FOREGROUND_WIN_CTX.get_or_init(|| Mutex::new(None)).lock() {
                *guard = None;
            }
            if let Ok(mut guard) = PENDING_LIVE_RESET.get_or_init(|| Mutex::new(None)).lock() {
                *guard = None;
            }
            clear_authoritative_synced_account();
            if let Ok(mut guard) = LAST_FORCE_QUOTA_REFRESH
                .get_or_init(|| Mutex::new(None))
                .lock()
            {
                *guard = None;
            }
            set_runtime_state(false);
            publish_floating_bar_snapshot_if_changed(FloatingBarSnapshot::default());
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(2)) => {}
                _ = wake_notify().notified() => {}
            }
            continue;
        }

        let hub_opt = tokio::task::spawn_blocking(discover_active_hub_daemon)
            .await
            .ok()
            .flatten();

        let active_conv = match tokio::task::spawn_blocking(
            resolve_active_conversation_for_floating_bar_sync,
        )
        .await
        .ok()
        {
            Some(ActiveConversationResolution::Conversation { id, run_hint }) => {
                Some((id, run_hint))
            }
            Some(ActiveConversationResolution::BlankView) => None,
            _ => {
                let fallback_id = match tokio::task::spawn_blocking(
                    find_latest_user_input_conversation_id_sync,
                )
                .await
                .ok()
                .flatten()
                {
                    Some(cid) => Some(cid),
                    None => match hub_opt.as_ref() {
                        Some(hub) => match fetch_latest_active_conversation_id_via_hub(hub).await {
                            Some(cid) => Some(cid),
                            None => tokio::task::spawn_blocking(
                                find_most_recent_conversation_id_from_disk,
                            )
                            .await
                            .ok()
                            .flatten(),
                        },
                        None => tokio::task::spawn_blocking(
                            find_most_recent_conversation_id_from_disk,
                        )
                        .await
                        .ok()
                        .flatten(),
                    },
                };
                match fallback_id {
                    Some(cid) => {
                        let cid_for_hint = cid.clone();
                        let hint = tokio::task::spawn_blocking(move || {
                            query_summary_run_hint_sync(&cid_for_hint)
                        })
                        .await
                        .unwrap_or_default();
                        Some((cid, hint))
                    }
                    None => None,
                }
            }
        };

        let (conv_fp, conv_snap, run_hint) = match active_conv {
            Some((cid, hint)) => {
                let (fp, snap) =
                    tokio::task::spawn_blocking(move || read_conversation_snapshot_sync(&cid))
                        .await
                        .ok()
                        .flatten()
                        .unwrap_or_else(|| (String::new(), ConversationSnapshot::default()));
                (fp, snap, hint)
            }
            None => (
                String::new(),
                ConversationSnapshot::default(),
                SummaryRunHint::default(),
            ),
        };

        let live_tps = compute_live_task_tps(&conv_snap, &run_hint);
        let tps_text = if live_tps > 0.0 {
            format!("{:.1} tok/s", live_tps)
        } else {
            "0 tok/s".to_string()
        };
        let context_pct_text = if conv_snap.max_context_tokens > 0 && conv_snap.context_tokens > 0 {
            let pct = ((conv_snap.context_tokens as f64 / conv_snap.max_context_tokens as f64)
                * 100.0)
                .round()
                .clamp(0.0, 999.0) as u32;
            format!("{}%", pct)
        } else {
            "0%".to_string()
        };

        publish_floating_bar_snapshot_if_changed(FloatingBarSnapshot {
            compact_count: conv_snap.compact_count,
            context_pct_text,
            cache_updated_epoch_sec: conv_snap.cache_updated_epoch_sec,
            tps_text,
        });

        if let Some(ref hub) = hub_opt {
            let ok = sync_hot_account_quota_via_hub(hub, &conv_fp).await;
            set_runtime_state(ok);
        } else {
            set_runtime_state(false);
        }

        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(1200)) => {}
            _ = wake_notify().notified() => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timed_force_refresh_due_respects_zero_anchor_and_interval() {
        let base = Instant::now();
        assert!(!is_timed_force_refresh_due(None, base, 3));
        assert!(!is_timed_force_refresh_due(Some(base), base + Duration::from_secs(600), 0));
        assert!(!is_timed_force_refresh_due(Some(base), base + Duration::from_secs(179), 3));
        assert!(is_timed_force_refresh_due(Some(base), base + Duration::from_secs(180), 3));
    }

    #[test]
    fn format_masked_account_name_uses_first_two_and_last_two_chars() {
        assert_eq!(format_masked_account_name("li5bo5@gmail.com"), "li**o5");
        assert_eq!(format_masked_account_name("abcdef@example.com"), "ab**ef");
        assert_eq!(format_masked_account_name("ab12"), "ab**12");
        assert_eq!(format_masked_account_name("abc@test.com"), "a**c");
        assert_eq!(format_masked_account_name("x"), "x**x");
        assert_eq!(format_masked_account_name("  "), "--");
    }

    #[test]
    fn parse_and_select_hub_daemon_matches_active_pid_by_latest_mtime() {
        let h1 = parse_hub_daemon_json(
            r#"{"pid":1001,"httpsPort":53259,"httpPort":53260,"lsVersion":"2.36","csrfToken":"tok-a"}"#,
        )
        .unwrap();
        let h2 = parse_hub_daemon_json(
            r#"{"pid":2002,"httpsPort":53300,"httpPort":53301,"lsVersion":"2.36","csrfToken":"tok-b"}"#,
        )
        .unwrap();
        let selected = select_matching_hub_daemon(vec![(100, h1), (200, h2)], &[1001]).unwrap();
        assert_eq!(selected.pid, 1001);
        assert_eq!(selected.http_port, 53260);
        assert!(select_matching_hub_daemon(vec![], &[1001]).is_none());
    }

    #[test]
    fn aggregate_gen_rows_computes_compacted_total_context() {
        let rows = vec![
            ParsedGenRow {
                context_tokens: 180_000,
                max_context_tokens: 200_000,
                gen_tokens: 400,
                ttft_sec: Some(0.5),
                stream_sec: Some(3.5),
            },
            ParsedGenRow {
                context_tokens: 60_000,
                max_context_tokens: 200_000,
                gen_tokens: 600,
                ttft_sec: Some(1.0),
                stream_sec: Some(5.0),
            },
        ];
        let snap = aggregate_gen_rows_snapshot(&rows, 1);
        assert_eq!(snap.compact_count, 1);
        assert_eq!(snap.context_tokens, 60_000);
        assert_eq!(snap.max_context_tokens, 200_000);
        assert_eq!(snap.last_tps, 100.0);
    }

    #[test]
    fn parse_step15_cache_touch_sec_requires_nonzero_tokens_and_prefers_t7() {
        let enc_ts = |sec: u64| -> Vec<u8> {
            let mut out = Vec::new();
            out.push(0x08);
            out.extend_from_slice(&crate::utils::protobuf::encode_varint(sec));
            out
        };
        let enc_len = |field_num: u32, payload: &[u8]| -> Vec<u8> {
            let mut out = Vec::new();
            let tag = ((field_num as u64) << 3) | 2;
            out.extend_from_slice(&crate::utils::protobuf::encode_varint(tag));
            out.extend_from_slice(&crate::utils::protobuf::encode_varint(payload.len() as u64));
            out.extend_from_slice(payload);
            out
        };
        let enc_var = |field_num: u32, val: u64| -> Vec<u8> {
            let mut out = Vec::new();
            let tag = (field_num as u64) << 3;
            out.extend_from_slice(&crate::utils::protobuf::encode_varint(tag));
            out.extend_from_slice(&crate::utils::protobuf::encode_varint(val));
            out
        };

        let mut usage_ok = Vec::new();
        usage_ok.extend_from_slice(&enc_var(2, 1200));
        usage_ok.extend_from_slice(&enc_var(5, 80_000));
        let mut meta_ok = Vec::new();
        meta_ok.extend_from_slice(&enc_len(1, &enc_ts(1_700_000_100)));
        meta_ok.extend_from_slice(&enc_len(7, &enc_ts(1_700_000_115)));
        meta_ok.extend_from_slice(&enc_len(9, &usage_ok));
        assert_eq!(parse_step15_cache_touch_sec(&meta_ok), Some(1_700_000_115));

        let mut meta_t1 = Vec::new();
        meta_t1.extend_from_slice(&enc_len(1, &enc_ts(1_700_000_200)));
        meta_t1.extend_from_slice(&enc_len(9, &enc_var(2, 500)));
        assert_eq!(parse_step15_cache_touch_sec(&meta_t1), Some(1_700_000_200));

        let mut meta_zero = Vec::new();
        meta_zero.extend_from_slice(&enc_len(7, &enc_ts(1_700_000_300)));
        meta_zero.extend_from_slice(&enc_len(9, &enc_var(3, 0)));
        assert_eq!(parse_step15_cache_touch_sec(&meta_zero), None);
    }

    #[test]
    fn query_latest_user_input_conversation_ignores_background_and_subagents() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE conversation_summaries (
                conversation_id TEXT PRIMARY KEY,
                last_modified_time DATETIME NOT NULL,
                parent_conversation_id TEXT NOT NULL DEFAULT '',
                nesting_depth INTEGER NOT NULL DEFAULT 0,
                last_user_input_time DATETIME NOT NULL DEFAULT ''
            );",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO conversation_summaries VALUES ('bg-task', '2026-12-03 01:19:15+00:00', '', 0, '2026-12-03 01:03:14+00:00')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO conversation_summaries VALUES ('sub-agent', '2026-12-03 01:20:00+00:00', 'fg-chat', 1, '2026-12-03 01:20:00+00:00')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO conversation_summaries VALUES ('fg-chat', '2026-12-03 01:15:54+00:00', '', 0, '2026-12-03 01:15:54+00:00')",
            [],
        )
        .unwrap();

        let ids = query_latest_user_input_conversation_ids_from_conn(&conn);
        assert_eq!(ids, vec!["fg-chat".to_string(), "bg-task".to_string()]);
    }

    #[test]
    fn ls_quota_identity_guard_blocks_stale_account_pollution() {
        let bundle = serde_json::json!({
            "authStatus": { "authenticated": true, "email": "old@gmail.com" },
            "quotaSummary": { "response": { "groups": [] } }
        });
        assert!(!is_ls_quota_identity_aligned(&bundle, "new@gmail.com"));
        assert!(is_ls_quota_identity_aligned(&bundle, "old@gmail.com"));
    }

    #[test]
    fn format_status_summary_covers_all_required_states() {
        assert_eq!(
            format_status_summary(true, true, Some("a@b.com")),
            "本地面板：已连接\nAntigravity状态：运行中\n当前账号：a@b.com"
        );
        assert_eq!(
            format_status_summary(false, false, None),
            "本地面板：未连接\nAntigravity状态：未运行\n当前账号：未选择"
        );
    }

    #[test]
    fn downgrade_from_pro_to_free_prunes_stale_buckets_and_marks_label_for_free() {
        let mut prev = crate::models::QuotaData::new();
        prev.subscription_tier = Some("g1-pro-tier".to_string());
        prev.tier_id = Some("g1-pro-tier".to_string());
        prev.has_paid_pro_lock = Some(false);
        prev.add_model("gemini-weekly".into(), None, 80, "2026-12-01T00:00:00Z".into());
        prev.add_model("gemini-5h".into(), None, 50, "2026-12-01T00:00:00Z".into());
        prev.add_model("3p-weekly".into(), None, 60, "2026-12-01T00:00:00Z".into());
        prev.add_model("3p-5h".into(), None, 100, String::new());
        prev.add_model("claude-opus-5-5".into(), None, 90, String::new());

        let incoming = vec![(
            "gemini-weekly".to_string(),
            Some("Weekly Limit Remaining".to_string()),
            100,
            "2026-12-10T06:00:00Z".to_string(),
        )];
        let user_status = serde_json::json!({
            "userStatus": {
                "userTier": { "id": "free-tier", "name": "Starter Quota" },
                "planStatus": { "planInfo": { "teamsTier": "TEAMS_TIER_FREE", "planName": "Free" } },
                "cascadeModelConfigData": {
                    "clientModelConfigs": [
                        { "label": "Gemini 4 Hydrogen (High)", "allowedTiers": ["TEAMS_TIER_FREE", "TEAMS_TIER_PRO"] },
                        { "label": "Claude Opus 5.5 (High)", "disabled": true, "tagTitle": "Paid Pro", "allowedTiers": ["TEAMS_TIER_PRO"] }
                    ]
                }
            }
        });

        let now = chrono::Utc::now().timestamp();
        let live_tier = extract_live_user_tier_info_at(
            Some(&user_status),
            now,
            extract_summary_window_hints(&incoming),
        );
        assert_eq!(live_tier.subscription_tier.as_deref(), Some("free-tier"));
        assert_eq!(live_tier.has_paid_pro_lock, Some(true));

        let merged = merge_ls_summary_into_quota(Some(&prev), incoming, &live_tier, now, true);
        let dq = crate::modules::quota::extract_display_quotas(&merged);
        assert!(dq.gemini_weekly.is_some());
        assert_eq!(dq.gemini_weekly.as_ref().unwrap().percentage, 100);
        assert!(dq.gemini_5h.is_none());
        assert!(dq.claude_weekly.is_none());
        assert!(dq.claude_5h.is_none());
        assert!(!crate::modules::quota::is_pro_quota(&merged));
        assert!(!crate::modules::quota::is_ultra_quota(&merged));

        assert!(should_auto_downgrade_label_to_free(Some("Pro"), &merged));
        assert!(should_auto_downgrade_label_to_free(Some("Pixel"), &merged));
        assert!(!should_auto_downgrade_label_to_free(Some("Free"), &merged));
        assert!(!should_auto_downgrade_label_to_free(None, &merged));
    }

    #[test]
    fn extract_live_user_tier_keeps_full_pro_unlocked() {
        let user_status = serde_json::json!({
            "userStatus": {
                "userTier": { "id": "g1-pro-tier", "name": "Google AI Pro" },
                "planStatus": { "planInfo": { "teamsTier": "TEAMS_TIER_PRO", "planName": "Pro" } },
                "cascadeModelConfigData": {
                    "clientModelConfigs": [
                        { "label": "Gemini 4 Neon (High)", "allowedTiers": ["TEAMS_TIER_PRO", "TEAMS_TIER_PRO_ULTIMATE"] },
                        { "label": "Claude Opus 5.5 (High)", "allowedTiers": ["TEAMS_TIER_PRO", "TEAMS_TIER_PRO_ULTIMATE"] }
                    ]
                }
            }
        });
        let info = extract_live_user_tier_info_at(
            Some(&user_status),
            chrono::Utc::now().timestamp(),
            SummaryWindowHints::default(),
        );
        assert_eq!(info.subscription_tier.as_deref(), Some("g1-pro-tier"));
        assert_eq!(info.has_paid_pro_lock, Some(false));
    }

    #[test]
    fn early_reset_probe_checks_weekly_only_with_97_full_or_gt5_surge_and_two_step_confirm() {
        let now = 1_700_000_000i64;
        let far_future = chrono::DateTime::from_timestamp(now + 4 * 86400, 0)
            .unwrap()
            .to_rfc3339();
        let near_future = chrono::DateTime::from_timestamp(now + 4 * 3600, 0)
            .unwrap()
            .to_rfc3339();
        let extended_future = chrono::DateTime::from_timestamp(now + 7 * 86400, 0)
            .unwrap()
            .to_rfc3339();

        let mut prev = crate::models::QuotaData::new();
        prev.subscription_tier = Some("g1-pro-tier".to_string());
        prev.has_paid_pro_lock = Some(false);
        prev.add_model("gemini-weekly".into(), None, 76, far_future.clone());
        prev.add_model("gemini-5h".into(), None, 20, near_future.clone());
        prev.add_model("3p-weekly".into(), None, 80, far_future.clone());
        prev.add_model("3p-5h".into(), None, 20, near_future.clone());

        let mut next = crate::models::QuotaData::new();
        next.subscription_tier = Some("g1-pro-tier".to_string());
        next.has_paid_pro_lock = Some(false);
        next.add_model("gemini-weekly".into(), None, 94, extended_future.clone());
        next.add_model("gemini-5h".into(), None, 100, String::new());
        next.add_model("3p-weekly".into(), None, 78, far_future.clone());
        next.add_model("3p-5h".into(), None, 100, String::new());

        let triggered = detect_early_reset_buckets(&prev, &next, now);
        assert_eq!(triggered, vec!["gemini-weekly"]);
        let expanded = expand_triggered_buckets_to_model_groups(&triggered);
        assert_eq!(expanded, vec!["gemini-weekly", "gemini-5h"]);

        let make_wk = |pct: i32, rt: &str| {
            let mut q = crate::models::QuotaData::new();
            q.subscription_tier = Some("g1-pro-tier".to_string());
            q.has_paid_pro_lock = Some(false);
            q.add_model("gemini-weekly".into(), None, pct, rt.to_string());
            q
        };
        assert_eq!(
            detect_early_reset_buckets(&make_wk(97, &far_future), &make_wk(100, &extended_future), now),
            vec!["gemini-weekly"]
        );
        assert!(
            detect_early_reset_buckets(&make_wk(98, &far_future), &make_wk(100, &extended_future), now)
                .is_empty()
        );
        assert!(
            detect_early_reset_buckets(&make_wk(80, &far_future), &make_wk(85, &far_future), now)
                .is_empty()
        );
        assert_eq!(
            detect_early_reset_buckets(&make_wk(80, &far_future), &make_wk(86, &extended_future), now),
            vec!["gemini-weekly"]
        );
        assert!(
            detect_early_reset_buckets(&make_wk(68, &far_future), &make_wk(74, &far_future), now)
                .is_empty()
        );
        assert!(
            detect_early_reset_buckets(&make_wk(68, &far_future), &make_wk(100, &far_future), now)
                .is_empty()
        );
        assert_eq!(
            detect_early_reset_buckets(&make_wk(68, &far_future), &make_wk(100, ""), now),
            vec!["gemini-weekly"]
        );
        let five_days = chrono::DateTime::from_timestamp(now + 5 * 86400, 0)
            .unwrap()
            .to_rfc3339();
        assert!(
            detect_early_reset_buckets(&make_wk(68, &far_future), &make_wk(86, &five_days), now)
                .is_empty()
        );

        let mut prev_claude_only = crate::models::QuotaData::new();
        prev_claude_only.subscription_tier = Some("g1-pro-tier".to_string());
        prev_claude_only.has_paid_pro_lock = Some(false);
        prev_claude_only.add_model("gemini-weekly".into(), None, 60, far_future.clone());
        prev_claude_only.add_model("3p-weekly".into(), None, 20, far_future.clone());
        let mut next_claude_only = crate::models::QuotaData::new();
        next_claude_only.subscription_tier = Some("g1-pro-tier".to_string());
        next_claude_only.has_paid_pro_lock = Some(false);
        next_claude_only.add_model("gemini-weekly".into(), None, 58, far_future.clone());
        next_claude_only.add_model("3p-weekly".into(), None, 100, extended_future.clone());
        assert!(detect_early_reset_buckets(&prev_claude_only, &next_claude_only, now).is_empty());

        let mut pending = None;
        let (c1, hold1) =
            evaluate_live_reset_confirmation(&mut pending, "acc-1", &prev, &next, now);
        assert!(c1.is_empty());
        assert!(hold1);
        assert!(pending.is_some());

        let (c2, hold2) =
            evaluate_live_reset_confirmation(&mut pending, "acc-1", &prev, &next, now + 3);
        assert_eq!(c2, vec!["gemini-weekly"]);
        assert!(!hold2);
        assert!(pending.is_none());

        let _ = evaluate_live_reset_confirmation(&mut pending, "acc-1", &prev, &next, now);
        let (c_blip, hold_blip) =
            evaluate_live_reset_confirmation(&mut pending, "acc-1", &prev, &prev, now + 3);
        assert!(c_blip.is_empty());
        assert!(!hold_blip);

        let mut prev_free = crate::models::QuotaData::new();
        prev_free.subscription_tier = Some("free-tier".to_string());
        prev_free.has_paid_pro_lock = Some(true);
        prev_free.add_model("gemini-weekly".into(), None, 0, far_future.clone());
        assert!(detect_early_reset_buckets(&prev_free, &next, now).is_empty());

        let mut cold_pro = crate::models::QuotaData::new();
        cold_pro.subscription_tier = Some("g1-pro-tier".to_string());
        cold_pro.add_model("gemini-weekly".into(), None, 0, far_future.clone());
        cold_pro.add_model("gemini-5h".into(), None, 40, near_future);
        cold_pro.add_model("3p-weekly".into(), None, 10, far_future.clone());
        assert!(apply_early_reset_buckets_to_cold_quota(
            &mut cold_pro,
            &expanded,
            now
        ));
        let dq_pro = crate::modules::quota::extract_display_quotas(&cold_pro);
        let gw_proj = crate::modules::quota::project_bucket(
            crate::modules::quota::BucketKind::Weekly,
            dq_pro.gemini_weekly.as_ref().unwrap(),
            now,
        );
        let g5_proj = crate::modules::quota::project_bucket(
            crate::modules::quota::BucketKind::FiveHour,
            dq_pro.gemini_5h.as_ref().unwrap(),
            now,
        );
        assert!(gw_proj.is_reset);
        assert_eq!(gw_proj.percentage, 100);
        assert!(g5_proj.is_reset);
        assert_eq!(g5_proj.percentage, 100);
        assert_eq!(dq_pro.claude_weekly.as_ref().unwrap().percentage, 10);

        let mut cold_free = crate::models::QuotaData::new();
        cold_free.subscription_tier = Some("free-tier".to_string());
        cold_free.has_paid_pro_lock = Some(true);
        cold_free.add_model("gemini-weekly".into(), None, 0, far_future);
        assert!(apply_early_reset_buckets_to_cold_quota(
            &mut cold_free,
            &expanded,
            now
        ));
        let dq_free = crate::modules::quota::extract_display_quotas(&cold_free);
        assert_eq!(dq_free.gemini_weekly.as_ref().unwrap().percentage, 100);
        assert!(dq_free.gemini_5h.is_none());
        assert!(dq_free.claude_weekly.is_none());
    }

    #[test]
    fn proto3_omitted_zero_fraction_and_live_user_status_clamping_persist_zero_quota() {
        let now = 1_700_000_000i64;
        let h5_future = chrono::DateTime::from_timestamp(now + 2 * 3600, 0)
            .unwrap()
            .to_rfc3339();

        let summary_groups = vec![serde_json::json!({
            "displayName": "Gemini Models",
            "buckets": [
                { "bucketId": "gemini-weekly", "remainingFraction": 0.76, "resetTime": "2026-11-20T00:00:00Z" },
                { "bucketId": "gemini-5h", "description": "You have hit your 5-hour limit.", "resetTime": h5_future }
            ]
        })];
        let parsed = parse_ls_incoming_buckets(&summary_groups);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[1].0, "gemini-5h");
        assert_eq!(parsed[1].2, 0);

        let lagging_incoming = vec![
            ("gemini-weekly".to_string(), None, 76, String::new()),
            ("gemini-5h".to_string(), None, 7, h5_future.clone()),
            ("3p-weekly".to_string(), None, 50, String::new()),
            ("3p-5h".to_string(), None, 100, String::new()),
        ];
        let user_status = serde_json::json!({
            "userStatus": {
                "userTier": { "id": "g1-pro-tier", "name": "Google AI Pro" },
                "planStatus": { "planInfo": { "teamsTier": "TEAMS_TIER_PRO", "planName": "Pro" } },
                "cascadeModelConfigData": {
                    "clientModelConfigs": [
                        {
                            "label": "Gemini 4 Carbon (High)",
                            "quotaInfo": { "resetTime": h5_future }
                        },
                        {
                            "label": "Claude Opus 5.5 (High)",
                            "quotaInfo": { "remainingFraction": 1.0 }
                        }
                    ]
                }
            }
        });
        let live_tier = extract_live_user_tier_info_at(
            Some(&user_status),
            now,
            extract_summary_window_hints(&lagging_incoming),
        );
        let merged = merge_ls_summary_into_quota(None, lagging_incoming, &live_tier, now, true);
        let dq = crate::modules::quota::extract_display_quotas(&merged);
        assert_eq!(dq.gemini_5h.as_ref().unwrap().percentage, 0);
        assert_eq!(dq.gemini_weekly.as_ref().unwrap().percentage, 76);

        let wk_rt = chrono::DateTime::from_timestamp(now + 4 * 86400, 0)
            .unwrap()
            .to_rfc3339();
        let mut prev_clamped = crate::models::QuotaData::new();
        prev_clamped.subscription_tier = Some("g1-pro-tier".to_string());
        prev_clamped.add_model("gemini-weekly".into(), None, 68, wk_rt.clone());
        prev_clamped.add_model("gemini-5h".into(), None, 65, h5_future.clone());

        let stale_summary = vec![
            ("gemini-weekly".to_string(), None, 74, wk_rt.clone()),
            ("gemini-5h".to_string(), None, 65, h5_future.clone()),
        ];
        let merged_no_bounce = merge_ls_summary_into_quota(
            Some(&prev_clamped),
            stale_summary,
            &LiveUserTierInfo::default(),
            now,
            true,
        );
        let dq_nb = crate::modules::quota::extract_display_quotas(&merged_no_bounce);
        assert_eq!(dq_nb.gemini_weekly.as_ref().unwrap().percentage, 68);

        let full_reset_summary = vec![
            ("gemini-weekly".to_string(), None, 100, String::new()),
            ("gemini-5h".to_string(), None, 100, String::new()),
        ];
        let merged_full = merge_ls_summary_into_quota(
            Some(&prev_clamped),
            full_reset_summary,
            &LiveUserTierInfo::default(),
            now,
            true,
        );
        let dq_full = crate::modules::quota::extract_display_quotas(&merged_full);
        assert_eq!(dq_full.gemini_weekly.as_ref().unwrap().percentage, 100);
    }

    #[test]
    fn disabled_exhausted_model_clamps_lagging_5h_while_tier_locked_model_is_ignored() {
        let now = chrono::Utc::now().timestamp();
        let h5_future = chrono::DateTime::from_timestamp(now + 4 * 3600, 0)
            .unwrap()
            .to_rfc3339();
        let lagging_incoming = vec![
            ("gemini-weekly".to_string(), None, 25, String::new()),
            ("gemini-5h".to_string(), None, 5, h5_future.clone()),
            ("3p-weekly".to_string(), None, 40, String::new()),
            ("3p-5h".to_string(), None, 20, h5_future.clone()),
        ];

        // 1. 非套餐锁但因耗尽被标记 disabled=true 且带未来 resetTime 的模型应将 5% 下压至 0%，GPT 归入 3p-5h
        let user_status_exhausted = serde_json::json!({
            "userStatus": {
                "userTier": { "id": "g1-pro-tier", "name": "Google AI Pro" },
                "planStatus": { "planInfo": { "teamsTier": "TEAMS_TIER_PRO", "planName": "Pro" } },
                "cascadeModelConfigData": {
                    "clientModelConfigs": [
                        {
                            "label": "Gemini 4 Neon (High)",
                            "disabled": true,
                            "quotaInfo": { "resetTime": h5_future }
                        },
                        {
                            "label": "GPT-OSS 120B",
                            "disabled": true,
                            "quotaInfo": { "resetTime": h5_future }
                        },
                        {
                            "label": "Claude Opus 5.5 (High)",
                            "quotaInfo": { "remainingFraction": 0.2 }
                        }
                    ]
                }
            }
        });
        let live_exhausted = extract_live_user_tier_info_at(
            Some(&user_status_exhausted),
            now,
            extract_summary_window_hints(&lagging_incoming),
        );
        assert_eq!(live_exhausted.has_paid_pro_lock, Some(false));
        let merged =
            merge_ls_summary_into_quota(None, lagging_incoming.clone(), &live_exhausted, now, true);
        let dq = crate::modules::quota::extract_display_quotas(&merged);
        assert_eq!(dq.gemini_5h.as_ref().unwrap().percentage, 0);
        assert_eq!(dq.claude_5h.as_ref().unwrap().percentage, 0);

        // 2. Paid Pro 套餐锁禁用模型（即便带 quotaInfo）不得误下压可用额度
        let user_status_locked = serde_json::json!({
            "userStatus": {
                "userTier": { "id": "g1-pro-tier", "name": "Google AI Pro" },
                "planStatus": { "planInfo": { "teamsTier": "TEAMS_TIER_FREE", "planName": "Free" } },
                "cascadeModelConfigData": {
                    "clientModelConfigs": [
                        {
                            "label": "Claude Opus 5.5 (High)",
                            "disabled": true,
                            "tagTitle": "Paid Pro",
                            "allowedTiers": ["TEAMS_TIER_PRO"],
                            "quotaInfo": { "resetTime": h5_future }
                        },
                        {
                            "label": "Gemini 4 Deprecated",
                            "disabled": true,
                            "quotaInfo": { "remainingFraction": 0.0 }
                        }
                    ]
                }
            }
        });
        let live_locked = extract_live_user_tier_info_at(
            Some(&user_status_locked),
            now,
            extract_summary_window_hints(&lagging_incoming),
        );
        assert_eq!(live_locked.has_paid_pro_lock, Some(true));
        let merged_locked =
            merge_ls_summary_into_quota(None, lagging_incoming, &live_locked, now, true);
        let dq_locked = crate::modules::quota::extract_display_quotas(&merged_locked);
        assert_eq!(dq_locked.gemini_5h.as_ref().unwrap().percentage, 5);
        assert_eq!(dq_locked.claude_5h.as_ref().unwrap().percentage, 20);
    }

    #[test]
    fn window_title_matching_and_split_left_pane_locking_work_accurately() {
        let rows = vec![
            SummaryConvRow {
                conversation_id: "conv-13".to_string(),
                title: "1.3".to_string(),
                workspace_basenames: extract_workspace_basenames(
                    r#"["file:///c%3A/Users/LIBO/Desktop/AgyKit"]"#,
                ),
                run_hint: SummaryRunHint {
                    is_running: true,
                    last_user_input_step_index: Some(100),
                },
            },
            SummaryConvRow {
                conversation_id: "conv-left".to_string(),
                title: "重建上下文与深度审阅超长对话标题测试一二三四五六七八九十".to_string(),
                workspace_basenames: extract_workspace_basenames(
                    r#"["file:///c%3A/Users/LIBO/Desktop/AgyKit"]"#,
                ),
                run_hint: SummaryRunHint::default(),
            },
            SummaryConvRow {
                conversation_id: "conv-noworkspace".to_string(),
                title: "自定义设置".to_string(),
                workspace_basenames: Vec::new(),
                run_hint: SummaryRunHint::default(),
            },
            SummaryConvRow {
                conversation_id: "conv-right".to_string(),
                title: "项目审查".to_string(),
                workspace_basenames: extract_workspace_basenames(
                    r#"["file:///c%3A/Users/LIBO/Desktop/AgyKit"]"#,
                ),
                run_hint: SummaryRunHint::default(),
            },
        ];

        assert_eq!(
            match_window_title_against_summary_rows(&rows, "1.3 - AgyKit - Antigravit..."),
            WindowTitleMatchOutcome::Matched {
                id: "conv-13".to_string(),
                run_hint: SummaryRunHint {
                    is_running: true,
                    last_user_input_step_index: Some(100),
                },
            }
        );

        let long_truncated = format!(
            "{} (WSL: Ubuntu)",
            truncate_utf16_with_ellipsis(
                "重建上下文与深度审阅超长对话标题测试一二三四五六七八九十 - AgyKit - Antigravity",
                25
            )
        );
        assert!(matches!(
            match_window_title_against_summary_rows(&rows, &long_truncated),
            WindowTitleMatchOutcome::Matched { ref id, .. } if id == "conv-left"
        ));

        let legacy_win_title = format!(
            "{} - AgyKit - Antigravity",
            truncate_utf16_with_ellipsis(&rows[1].title, 25)
        );
        assert!(matches!(
            match_window_title_against_summary_rows(&rows, &legacy_win_title),
            WindowTitleMatchOutcome::Matched { ref id, .. } if id == "conv-left"
        ));

        assert!(matches!(
            match_window_title_against_summary_rows(&rows, "自定义设置 - Antigravity"),
            WindowTitleMatchOutcome::Matched { ref id, .. } if id == "conv-noworkspace"
        ));

        assert_eq!(
            match_window_title_against_summary_rows(&rows, "AgyKit - Antigravity"),
            WindowTitleMatchOutcome::Blank
        );
        assert_eq!(
            match_window_title_against_summary_rows(&rows, "Antigravity"),
            WindowTitleMatchOutcome::Blank
        );

        let app_storage = serde_json::json!({
            "antigravity-multi-conversation-layout-v3-index": "[[\"conv-left\",\"conv-right\"]]",
            "antigravity-multi-conversation-layout-v3-conv-left+conv-right": serde_json::json!({
                "rootNode": {
                    "type": "split",
                    "id": "split-1",
                    "direction": "horizontal",
                    "children": [
                        { "type": "pane", "id": "pane-1", "cascadeId": "conv-left" },
                        { "type": "pane", "id": "pane-2", "cascadeId": "conv-right" }
                    ]
                },
                "focusedPaneId": "pane-2"
            }).to_string()
        })
        .to_string();
        assert_eq!(
            resolve_leftmost_split_conversation_id_from_storage_json(
                &app_storage,
                Some("conv-right")
            )
            .as_deref(),
            Some("conv-left")
        );
    }

    #[test]
    fn live_task_tps_returns_zero_when_idle_or_before_first_response() {
        let idle_snap = ConversationSnapshot {
            last_tps: 58.4,
            has_active_step: false,
            latest_step15_idx: Some(120),
            ..Default::default()
        };
        let idle_hint = SummaryRunHint {
            is_running: false,
            last_user_input_step_index: Some(118),
        };
        assert_eq!(compute_live_task_tps(&idle_snap, &idle_hint), 0.0);

        let new_turn_hint = SummaryRunHint {
            is_running: true,
            last_user_input_step_index: Some(125),
        };
        assert_eq!(compute_live_task_tps(&idle_snap, &new_turn_hint), 0.0);

        let running_snap = ConversationSnapshot {
            last_tps: 76.7,
            has_active_step: true,
            latest_step15_idx: Some(127),
            ..Default::default()
        };
        assert_eq!(compute_live_task_tps(&running_snap, &new_turn_hint), 76.7);
    }

    #[test]
    fn auto_rotate_circuit_breaker_allows_half_open_probe_after_15_minutes() {
        let base = Instant::now();
        assert_eq!(can_auto_rotate_attempt(false, None, base), (true, false));

        assert_eq!(
            can_auto_rotate_attempt(true, Some(base), base + Duration::from_secs(14 * 60 + 59)),
            (false, false)
        );

        assert_eq!(
            can_auto_rotate_attempt(true, Some(base), base + AUTO_ROTATE_HALF_OPEN_PROBE_INTERVAL),
            (true, true)
        );
    }

    #[test]
    fn is_quota_all_5h_full_rejects_missing_claude_5h_for_dual_group_and_accepts_single_group() {
        let now_ts = 1_750_000_000i64;
        let future_reset = chrono::DateTime::from_timestamp(now_ts + 3600, 0)
            .unwrap()
            .to_rfc3339();

        let mut dual_missing_claude_5h = crate::models::QuotaData::new();
        dual_missing_claude_5h.add_model(
            "gemini-5h".to_string(),
            None,
            100,
            future_reset.clone(),
        );
        dual_missing_claude_5h.add_model(
            "3p-weekly".to_string(),
            None,
            80,
            future_reset.clone(),
        );
        assert!(!is_quota_all_5h_full(&dual_missing_claude_5h, now_ts));

        dual_missing_claude_5h.add_model(
            "3p-5h".to_string(),
            None,
            100,
            future_reset.clone(),
        );
        assert!(is_quota_all_5h_full(&dual_missing_claude_5h, now_ts));

        let mut single_gemini = crate::models::QuotaData::new();
        single_gemini.add_model(
            "gemini-5h".to_string(),
            None,
            100,
            future_reset.clone(),
        );
        single_gemini.add_model("gemini-weekly".to_string(), None, 60, future_reset);
        assert!(is_quota_all_5h_full(&single_gemini, now_ts));

        let empty = crate::models::QuotaData::new();
        assert!(!is_quota_all_5h_full(&empty, now_ts));

        let mut free_full = crate::models::QuotaData::new();
        free_full.subscription_tier = Some("free-tier".to_string());
        free_full.add_model("gemini-weekly".to_string(), None, 100, String::new());
        assert!(is_quota_all_5h_full(&free_full, now_ts));

        let mut free_used = crate::models::QuotaData::new();
        free_used.subscription_tier = Some("free-tier".to_string());
        free_used.add_model(
            "gemini-weekly".to_string(),
            None,
            95,
            chrono::DateTime::from_timestamp(now_ts + 86400, 0)
                .unwrap()
                .to_rfc3339(),
        );
        assert!(!is_quota_all_5h_full(&free_used, now_ts));
    }

    #[test]
    fn weekly_reset_under_five_hours_clamps_weekly_instead_of_five_hour_bucket() {
        let now = 1_750_000_000i64;
        let wk_in_4h = chrono::DateTime::from_timestamp(now + 4 * 3600, 0)
            .unwrap()
            .to_rfc3339();
        let h5_in_4h50m = chrono::DateTime::from_timestamp(now + 4 * 3600 + 50 * 60, 0)
            .unwrap()
            .to_rfc3339();

        // 1. 周限额距重置仅剩 4h（< 5h 5min）且为 20%，5h 满额未使用（100%，无 resetTime）：不得误压 5h 桶
        let incoming_idle_5h = vec![
            ("gemini-weekly".to_string(), None, 20, wk_in_4h.clone()),
            ("gemini-5h".to_string(), None, 100, String::new()),
            ("3p-weekly".to_string(), None, 100, String::new()),
            ("3p-5h".to_string(), None, 100, String::new()),
        ];
        let user_status_wk_bottleneck = serde_json::json!({
            "userStatus": {
                "userTier": { "id": "g1-pro-tier", "name": "Google AI Pro" },
                "cascadeModelConfigData": {
                    "clientModelConfigs": [
                        {
                            "label": "Gemini 4 Carbon (High)",
                            "quotaInfo": { "remainingFraction": 0.20, "resetTime": wk_in_4h }
                        }
                    ]
                }
            }
        });
        let live_idle = extract_live_user_tier_info_at(
            Some(&user_status_wk_bottleneck),
            now,
            extract_summary_window_hints(&incoming_idle_5h),
        );
        let merged_idle =
            merge_ls_summary_into_quota(None, incoming_idle_5h, &live_idle, now, true);
        let dq_idle = crate::modules::quota::extract_display_quotas(&merged_idle);
        assert_eq!(dq_idle.gemini_weekly.as_ref().unwrap().percentage, 20);
        assert_eq!(dq_idle.gemini_5h.as_ref().unwrap().percentage, 100);
        assert!(dq_idle.gemini_5h.as_ref().unwrap().reset_time.is_empty());

        // 2. 周限额最后 4h 内实际已耗尽归零（汇总滞后仍为 5%），5h 仍为 80%：应精准下压 weekly 至 0% 且保留 5h=80%
        let incoming_lagging_wk = vec![
            ("gemini-weekly".to_string(), None, 5, wk_in_4h.clone()),
            ("gemini-5h".to_string(), None, 80, h5_in_4h50m),
        ];
        let user_status_wk_zero = serde_json::json!({
            "userStatus": {
                "userTier": { "id": "g1-pro-tier", "name": "Google AI Pro" },
                "cascadeModelConfigData": {
                    "clientModelConfigs": [
                        {
                            "label": "Gemini 4 Carbon (High)",
                            "quotaInfo": { "resetTime": wk_in_4h }
                        }
                    ]
                }
            }
        });
        let live_zero = extract_live_user_tier_info_at(
            Some(&user_status_wk_zero),
            now,
            extract_summary_window_hints(&incoming_lagging_wk),
        );
        let merged_zero =
            merge_ls_summary_into_quota(None, incoming_lagging_wk, &live_zero, now, true);
        let dq_zero = crate::modules::quota::extract_display_quotas(&merged_zero);
        assert_eq!(dq_zero.gemini_weekly.as_ref().unwrap().percentage, 0);
        assert_eq!(dq_zero.gemini_5h.as_ref().unwrap().percentage, 80);

        // 3. 若服务端把 5h 重置时间截齐到与周重置一致（均在 4h 后），按瓶颈侧（weekly=20% <= 5h=85%）归属 weekly
        let incoming_same_rt = vec![
            ("gemini-weekly".to_string(), None, 20, wk_in_4h.clone()),
            ("gemini-5h".to_string(), None, 85, wk_in_4h.clone()),
        ];
        let user_status_same_rt = serde_json::json!({
            "userStatus": {
                "userTier": { "id": "g1-pro-tier", "name": "Google AI Pro" },
                "cascadeModelConfigData": {
                    "clientModelConfigs": [
                        {
                            "label": "Gemini 4 Carbon (High)",
                            "quotaInfo": { "remainingFraction": 0.18, "resetTime": wk_in_4h }
                        }
                    ]
                }
            }
        });
        let live_same = extract_live_user_tier_info_at(
            Some(&user_status_same_rt),
            now,
            extract_summary_window_hints(&incoming_same_rt),
        );
        let merged_same =
            merge_ls_summary_into_quota(None, incoming_same_rt, &live_same, now, true);
        let dq_same = crate::modules::quota::extract_display_quotas(&merged_same);
        assert_eq!(dq_same.gemini_weekly.as_ref().unwrap().percentage, 18);
        assert_eq!(dq_same.gemini_5h.as_ref().unwrap().percentage, 85);
    }

    #[test]
    fn early_reset_detects_colon_alias_gemini_weekly() {
        let now = 1_750_000_000i64;
        let far_future = chrono::DateTime::from_timestamp(now + 4 * 86400, 0)
            .unwrap()
            .to_rfc3339();
        let extended_future = chrono::DateTime::from_timestamp(now + 7 * 86400, 0)
            .unwrap()
            .to_rfc3339();

        let mut prev = crate::models::QuotaData::new();
        prev.subscription_tier = Some("g1-pro-tier".to_string());
        prev.add_model("gemini:weekly".to_string(), None, 60, far_future);

        let mut next = crate::models::QuotaData::new();
        next.subscription_tier = Some("g1-pro-tier".to_string());
        next.add_model("gemini:weekly".to_string(), None, 100, extended_future);

        assert_eq!(
            detect_early_reset_buckets(&prev, &next, now),
            vec!["gemini-weekly"]
        );
    }

    #[test]
    fn v242_get_auth_status_has_valid_auth_detection_handles_true_false_and_omitted() {
        let authed_v242 = serde_json::json!({
            "authResult": { "hasValidAuth": true, "unified": true }
        });
        assert!(!has_explicit_unauth_flag(&authed_v242));

        let unauthed_false = serde_json::json!({
            "authResult": { "hasValidAuth": false, "unified": true }
        });
        assert!(has_explicit_unauth_flag(&unauthed_false));

        // proto3 默认省略 false 字段，authResult 存在但无 hasValidAuth:true 亦应判未认证
        let unauthed_omitted = serde_json::json!({
            "authResult": { "unified": false }
        });
        assert!(has_explicit_unauth_flag(&unauthed_omitted));

        // 切入已认证 bundle 应能从 userStatus 正常提取邮箱
        let bundle_ok = serde_json::json!({
            "authStatus": authed_v242,
            "userStatus": { "userStatus": { "email": "uni@gmail.com" } }
        });
        assert_eq!(
            extract_single_aligned_ls_email(&bundle_ok).as_deref(),
            Some("uni@gmail.com")
        );

        let bundle_unauth = serde_json::json!({
            "authStatus": unauthed_omitted,
            "userStatus": { "userStatus": { "email": "uni@gmail.com" } }
        });
        assert!(extract_single_aligned_ls_email(&bundle_unauth).is_none());
    }

    #[test]
    fn authoritative_client_overwrite_replaces_stale_software_quota_while_preserving_metadata() {
        let now = 1_750_000_000i64;
        let wk_rt = chrono::DateTime::from_timestamp(now + 4 * 86400, 0)
            .unwrap()
            .to_rfc3339();
        let h5_rt = chrono::DateTime::from_timestamp(now + 3 * 3600, 0)
            .unwrap()
            .to_rfc3339();

        let mut prev = crate::models::QuotaData::new();
        prev.subscription_tier = Some("g1-pro-tier".to_string());
        prev.is_gcp_tos = Some(false);
        prev.project_id = Some("proj-123".to_string());
        prev.add_model("gemini-weekly".into(), None, 40, wk_rt.clone());
        prev.add_model("gemini-5h".into(), None, 20, h5_rt.clone());

        // 切号后客户端真实剩余额度高于软件旧缓存（且未满 100%）：
        // clamp_with_prev_buckets = false 时必须无条件以客户端 76% / 85% 覆盖软件 40% / 20%，且保留 is_gcp_tos / project_id
        let live_incoming = vec![
            ("gemini-weekly".to_string(), None, 76, wk_rt.clone()),
            ("gemini-5h".to_string(), None, 85, h5_rt.clone()),
        ];
        let overwritten = merge_ls_summary_into_quota(
            Some(&prev),
            live_incoming.clone(),
            &LiveUserTierInfo::default(),
            now,
            false,
        );
        let dq_ow = crate::modules::quota::extract_display_quotas(&overwritten);
        assert_eq!(dq_ow.gemini_weekly.as_ref().unwrap().percentage, 76);
        assert_eq!(dq_ow.gemini_5h.as_ref().unwrap().percentage, 85);
        assert_eq!(overwritten.is_gcp_tos, Some(false));
        assert_eq!(overwritten.project_id.as_deref(), Some("proj-123"));

        // 常规连续轮询（clamp_with_prev_buckets = true）仍保留单调防回弹
        let clamped = merge_ls_summary_into_quota(
            Some(&prev),
            live_incoming,
            &LiveUserTierInfo::default(),
            now,
            true,
        );
        let dq_cl = crate::modules::quota::extract_display_quotas(&clamped);
        assert_eq!(dq_cl.gemini_weekly.as_ref().unwrap().percentage, 40);
        assert_eq!(dq_cl.gemini_5h.as_ref().unwrap().percentage, 20);
    }
}
