//! Antigravity 免 CDP 2B 本机直连遥测与顶栏悬浮窗数据引擎
//!
//! - 2B 免 CDP 直连：通过匹配存活 `language_server.exe` PID 读取 `%USERPROFILE%\.gemini\antigravity\daemon\hub_<port>.json`，
//!   直连本机 `127.0.0.1:<httpPort>` 只读拉取实时配额（`RetrieveUserQuotaSummary`）、认证态（`GetAuthStatus`）与会话列表（`ListConversations`）；
//! - 纯只读 SQLite 会话指标：强制 `SQLITE_OPEN_READ_ONLY` + `.db`/`.db-wal` 指纹缓存计算压缩次数、上下文占用%与 Token 速率；
//! - 彻底零 CDP 调试端口、零 `globalThis.fetch` 劫持、零官方页面 DOM 注入、不动任何官方按钮。

use crate::events::{self, AppEvent};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, UNIX_EPOCH};
use tokio::sync::Notify;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CapsuleRuntimeStatus {
    pub antigravity_running: bool,
    pub hub_connected: bool,
}

/// 顶栏 6 项原生跟随悬浮窗实时展示快照（纯当前对话指标 + Antigravity 当前真实登录账号）
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FloatingBarSnapshot {
    pub compact_count: u32,
    pub context_pct_text: String,
    /// 当前活跃对话最近一次有效模型回复的 Unix 秒级时间戳（None 表示尚无缓存）
    pub cache_updated_epoch_sec: Option<u64>,
    pub tps_text: String,
    /// 当前账号缩写（前 2 字符 + "**" + 后 2 字符，仅用于顶栏统一长度展示）
    pub account_short_name: String,
    /// 当前账号类别标签（Ultra / Pro / Pixel / Edu / Free）
    pub account_label: String,
}

/// 供原生登录捕获与本机导入直接消费的 2B 本地活跃账号实时快照（零 Google 云端请求）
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
}

type LastQuotaSyncRecord = (Instant, String, String, bool);
type SummaryActiveConvCache = Option<(String, Option<String>)>;

#[derive(Default)]
struct ServiceRuntimeState {
    hub_connected: bool,
}

#[derive(Default)]
struct AutoRotateState {
    last_attempt: Option<Instant>,
    consecutive_failures: u32,
    tripped: bool,
    last_no_candidate_key: Option<(String, String)>,
}

static STARTED: AtomicBool = AtomicBool::new(false);
static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);
static NATIVE_LOGIN_CAPTURE_ACTIVE: AtomicBool = AtomicBool::new(false);
static RUNTIME_STATE: OnceLock<Mutex<ServiceRuntimeState>> = OnceLock::new();
static WAKE_NOTIFY: OnceLock<Notify> = OnceLock::new();
static CONV_CACHE: OnceLock<Mutex<HashMap<String, (String, ConversationSnapshot)>>> = OnceLock::new();
static SUMMARY_ACTIVE_CONV_CACHE: OnceLock<Mutex<SummaryActiveConvCache>> = OnceLock::new();
static VERIFIED_LS_EMAIL: OnceLock<Mutex<Option<(Instant, String)>>> = OnceLock::new();
static LAST_QUOTA_SYNC: OnceLock<Mutex<Option<LastQuotaSyncRecord>>> = OnceLock::new();
static LAST_QUOTA_UNALIGNED_ATTEMPT: OnceLock<Mutex<Option<Instant>>> = OnceLock::new();
static LAST_FLOATING_SNAP: OnceLock<Mutex<FloatingBarSnapshot>> = OnceLock::new();
static AUTO_ROTATE_STATE: OnceLock<Mutex<AutoRotateState>> = OnceLock::new();

const LS_QUOTA_SYNC_INTERVAL: Duration = Duration::from_secs(3);
const LS_QUOTA_IDLE_BACKOFF_INTERVAL: Duration = Duration::from_secs(20);
const LS_QUOTA_UNALIGNED_BACKOFF_INTERVAL: Duration = Duration::from_secs(12);
const AUTO_ROTATE_COOLDOWN: Duration = Duration::from_secs(60);

fn runtime_state() -> &'static Mutex<ServiceRuntimeState> {
    RUNTIME_STATE.get_or_init(|| Mutex::new(ServiceRuntimeState { hub_connected: false }))
}

fn wake_notify() -> &'static Notify {
    WAKE_NOTIFY.get_or_init(Notify::new)
}

/// 将账号名称或邮箱前缀统一缩写为「前 2 个字符 + ** + 后 2 个字符」（仅用于顶栏悬浮窗统一显示宽度）
pub fn format_masked_account_name(email_or_name: &str) -> String {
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

pub fn set_native_login_capture_active(active: bool) {
    NATIVE_LOGIN_CAPTURE_ACTIVE.store(active, Ordering::SeqCst);
    if !active {
        invalidate_ls_quota_cache();
        wake_capsule_now();
    }
}

pub fn reset_auto_rotate_circuit_breaker() {
    if let Ok(mut st) = AUTO_ROTATE_STATE
        .get_or_init(|| Mutex::new(AutoRotateState::default()))
        .lock()
    {
        st.consecutive_failures = 0;
        st.tripped = false;
        st.last_no_candidate_key = None;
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
}

fn set_verified_ls_email(email: &str) {
    let trimmed = email.trim();
    if trimmed.is_empty() {
        return;
    }
    if let Ok(mut guard) = VERIFIED_LS_EMAIL.get_or_init(|| Mutex::new(None)).lock() {
        *guard = Some((Instant::now(), trimmed.to_string()));
    }
}

pub fn get_verified_ls_email_public() -> Option<String> {
    let guard = VERIFIED_LS_EMAIL.get_or_init(|| Mutex::new(None)).lock().ok()?;
    let (ts, email) = guard.as_ref()?;
    (ts.elapsed() < Duration::from_secs(60)).then(|| email.clone())
}

pub fn get_latest_floating_bar_snapshot() -> FloatingBarSnapshot {
    LAST_FLOATING_SNAP
        .get_or_init(|| Mutex::new(default_floating_bar_snapshot()))
        .lock()
        .ok()
        .map(|g| g.clone())
        .unwrap_or_else(default_floating_bar_snapshot)
}

fn default_floating_bar_snapshot() -> FloatingBarSnapshot {
    let (short_name, label) = resolve_current_account_bar_display(false);
    FloatingBarSnapshot {
        compact_count: 0,
        context_pct_text: "0%".to_string(),
        cache_updated_epoch_sec: None,
        tps_text: "-- tok/s".to_string(),
        account_short_name: short_name,
        account_label: label,
    }
}

fn resolve_bar_account_display_from_sources(
    live_email: Option<&str>,
    accounts: &[crate::models::Account],
    current_account_id: Option<&str>,
) -> (String, String) {
    let label_states = crate::modules::quota::resolve_account_label_states(accounts);
    if let Some(email) = live_email.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(matched) = accounts
            .iter()
            .find(|a| a.email.eq_ignore_ascii_case(email))
        {
            let label = label_states
                .get(&matched.id)
                .map(|s| s.display_label.clone())
                .unwrap_or_else(|| "Free".to_string());
            return (format_masked_account_name(&matched.email), label);
        }
        return (format_masked_account_name(email), String::new());
    }
    let Some(cur) = current_account_id.and_then(|cid| accounts.iter().find(|a| a.id == cid)) else {
        return ("--".to_string(), String::new());
    };
    let label = label_states
        .get(&cur.id)
        .map(|s| s.display_label.clone())
        .unwrap_or_else(|| "Free".to_string());
    (format_masked_account_name(&cur.email), label)
}

fn resolve_current_account_bar_display(prefer_live_client: bool) -> (String, String) {
    let accounts = crate::modules::list_accounts().unwrap_or_default();
    let current_id = crate::modules::get_current_account_id().ok().flatten();
    let live_email = if prefer_live_client {
        get_verified_ls_email_public().or_else(|| {
            crate::modules::antigravity_paths::legacy_state_db_path()
                .ok()
                .and_then(|p| crate::modules::db::read_state_db_user_email(&p))
        })
    } else {
        None
    };
    resolve_bar_account_display_from_sources(live_email.as_deref(), &accounts, current_id.as_deref())
}

/// 统一格式化三维运行状态（供本地 `/status` Hook 与 Telegram 共用）
pub fn format_status_summary(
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

/// 采集当前三维运行状态（2B 免 CDP 直连检测，Hook 独立子进程也可直接发现本地 `hub_<port>.json`）
pub fn collect_status_summary(in_daemon: bool) -> String {
    let agy_process_running = crate::modules::process::is_antigravity_running();
    let hub_connected = if in_daemon {
        get_runtime_status().hub_connected || discover_active_hub_daemon().is_some()
    } else {
        agy_process_running && discover_active_hub_daemon().is_some()
    };
    let current_email = crate::modules::get_current_account()
        .ok()
        .flatten()
        .map(|a| a.email);
    format_status_summary(
        agy_process_running,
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

    // 复用全局唯一 Tokio 运行时，避免重复维护第二套线程与 Reactor 驱动
    crate::service::spawn(service_main_loop());
}

pub fn shutdown_capsule_sync() {
    STOP_REQUESTED.store(true, Ordering::SeqCst);
    wake_capsule_now();
}

// ======================= 2B 本机 daemon/hub_<port>.json 发现与直连 =======================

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

/// 扫描 `%USERPROFILE%\.gemini\antigravity\daemon\hub_*.json`，精准匹配当前存活的 `language_server.exe` PID
fn discover_active_hub_daemon() -> Option<HubDaemonInfo> {
    let active_pids = crate::modules::process::collect_antigravity_language_server_pids();
    if active_pids.is_empty() {
        return None;
    }
    let daemon_dir = dirs::home_dir()?
        .join(".gemini")
        .join("antigravity")
        .join("daemon");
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

async fn call_hub_rpc(
    hub: &HubDaemonInfo,
    method_path: &str,
    body: serde_json::Value,
) -> Option<(u16, serde_json::Value)> {
    let client = crate::utils::http::loopback_client();
    let url = format!("http://127.0.0.1:{}{}", hub.http_port, method_path);
    let resp = client
        .post(&url)
        .timeout(Duration::from_secs(3))
        .header("Content-Type", "application/json")
        .header("Connect-Protocol-Version", "1")
        .header("x-antigravity-csrf-token", hub.csrf_token.trim())
        .header("x-codeium-csrf-token", hub.csrf_token.trim())
        .json(&body)
        .send()
        .await
        .ok()?;
    let status = resp.status().as_u16();
    let json = resp.json::<serde_json::Value>().await.ok()?;
    Some((status, json))
}

async fn fetch_hub_quota_summary_bundle(hub: &HubDaemonInfo) -> Option<serde_json::Value> {
    let (q_res, auth_res, user_res, local_res) = tokio::join!(
        call_hub_rpc(
            hub,
            "/exa.language_server_pb.LanguageServerService/RetrieveUserQuotaSummary",
            serde_json::json!({})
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
    );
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

// ======================= 精简 Protobuf 解码（用于只读本地 gen_metadata） =======================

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

fn parse_timestamp_sec(buf: &[u8]) -> f64 {
    let m = parse_pb_map(buf);
    let sec = pb_first_varint(&m, 1).unwrap_or(0) as f64;
    let ns = pb_first_varint(&m, 2).unwrap_or(0) as f64;
    if sec > 0.0 {
        sec + ns / 1e9
    } else {
        0.0
    }
}

fn parse_duration_sec(buf: &[u8]) -> Option<f64> {
    let m = parse_pb_map(buf);
    if !m.contains_key(&1) && !m.contains_key(&2) {
        return None;
    }
    let sec = pb_first_varint(&m, 1).unwrap_or(0) as f64;
    let ns = pb_first_varint(&m, 2).unwrap_or(0) as f64;
    Some(sec + ns / 1e9)
}

// ======================= SQLite 会话库只读直读（压缩次数 / 上下文% / Token 速率） =======================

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

    let ttft_sec = pb_first_bytes(&m1, 11).and_then(parse_duration_sec);
    let stream_sec = pb_first_bytes(&m1, 12).and_then(parse_duration_sec);

    Some(ParsedGenRow {
        context_tokens: uncached_in.saturating_add(cached_in),
        max_context_tokens,
        gen_tokens,
        ttft_sec,
        stream_sec,
    })
}

fn parse_step15_speed_sample(meta_bytes: &[u8]) -> Option<(u64, f64)> {
    let sm = parse_pb_map(meta_bytes);
    let t1_sec = pb_first_bytes(&sm, 1).map(parse_timestamp_sec).unwrap_or(0.0);
    let t7_sec = pb_first_bytes(&sm, 7).map(parse_timestamp_sec).unwrap_or(0.0);
    if t1_sec <= 0.0 || t7_sec <= t1_sec {
        return None;
    }
    let dt = t7_sec - t1_sec;
    if dt < 0.05 {
        return None;
    }
    let usage_b = pb_first_bytes(&sm, 9)?;
    let u = parse_pb_map(usage_b);
    let th = pb_first_varint(&u, 9).unwrap_or(0);
    let ou = pb_first_varint(&u, 10).unwrap_or(0);
    let gen = if th + ou > 0 {
        th + ou
    } else {
        pb_first_varint(&u, 3).unwrap_or(0)
    };
    (gen > 0).then_some((gen, dt))
}

/// 解析 `step_type = 15` 元数据中有效模型回复对应的服务端缓存刷新秒级时间戳。
/// 仅当本次调用实际消耗输入/缓存 Token（`uncached_in + cached_in > 0`）时才视为刷新缓存，
/// 避免断网或额度耗尽报错的步骤误重置 5 分钟缓存倒计时。
fn parse_step15_cache_touch_sec(meta_bytes: &[u8]) -> Option<u64> {
    let sm = parse_pb_map(meta_bytes);
    let usage_b = pb_first_bytes(&sm, 9)?;
    let u = parse_pb_map(usage_b);
    let uncached_in = pb_first_varint(&u, 2).unwrap_or(0);
    let cached_in = pb_first_varint(&u, 5).unwrap_or(0);
    if uncached_in.saturating_add(cached_in) == 0 {
        return None;
    }
    let t1_sec = pb_first_bytes(&sm, 1).map(parse_timestamp_sec).unwrap_or(0.0);
    let t7_sec = pb_first_bytes(&sm, 7).map(parse_timestamp_sec).unwrap_or(0.0);
    let anchor = if t7_sec > 0.0 { t7_sec } else { t1_sec };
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

fn db_fingerprint(db_path: &Path) -> Option<String> {
    let meta = fs::metadata(db_path).ok()?;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let mut wal_str = "0:0".to_string();
    let wal_path = PathBuf::from(format!("{}-wal", db_path.display()));
    if let Ok(wmeta) = fs::metadata(&wal_path) {
        let wmtime = wmeta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_millis())
            .unwrap_or(0);
        wal_str = format!("{}:{}", wmtime, wmeta.len());
    }
    Some(format!("{}:{}:{}", mtime, meta.len(), wal_str))
}

fn db_latest_mtime_sec(db_path: &Path) -> f64 {
    let read_sec = |p: &Path| {
        fs::metadata(p)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0)
    };
    let base = read_sec(db_path);
    let wal = read_sec(&PathBuf::from(format!("{}-wal", db_path.display())));
    base.max(wal)
}

fn resolve_conversation_db(conv_id: &str) -> Option<PathBuf> {
    if conv_id.is_empty()
        || !conv_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return None;
    }
    let candidate = dirs::home_dir()?
        .join(".gemini")
        .join("antigravity")
        .join("conversations")
        .join(format!("{}.db", conv_id));
    candidate.is_file().then_some(candidate)
}

/// 从 `conversation_summaries.db` 按用户最近输入时间提取顶层活跃对话候选（排除子代理与后台无用户输入任务）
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

/// 只读定位用户最近发过消息的顶层对话 ID（受 `.db`/`.db-wal` 指纹缓存保护，彻底杜绝后台并行任务抢占顶栏）
fn find_latest_user_input_conversation_id_sync() -> Option<String> {
    let summary_db = dirs::home_dir()?
        .join(".gemini")
        .join("antigravity")
        .join("conversation_summaries.db");
    if !summary_db.is_file() {
        return None;
    }
    let fp = db_fingerprint(&summary_db)?;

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
    let conv_dir = dirs::home_dir()?
        .join(".gemini")
        .join("antigravity")
        .join("conversations");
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
        let mtime = db_latest_mtime_sec(&path);
        if best.as_ref().is_none_or(|(bt, _)| mtime > *bt) {
            best = Some((mtime, stem.to_string()));
        }
    }
    best.map(|(_, id)| id)
}

fn read_conversation_snapshot_sync(conv_id: &str) -> Option<(String, ConversationSnapshot)> {
    let db_path = resolve_conversation_db(conv_id)?;
    let fp = db_fingerprint(&db_path)?;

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
    // 逆序仅取最新 8 条生成记录即可获得最新非零上下文/速率，避免流式输出期间长对话全表重扫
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

    // 单次逆序主键读取最新 5 条模型响应元数据：同步提取最新有效缓存刷新时间戳与当前对话速率兜底
    if let Ok(mut stmt) = conn.prepare(
        "SELECT metadata FROM steps WHERE step_type = 15 AND metadata IS NOT NULL ORDER BY idx DESC LIMIT 5",
    ) {
        if let Ok(mut rows) = stmt.query([]) {
            while let Ok(Some(row)) = rows.next() {
                let Ok(meta_bytes) = row.get::<_, Vec<u8>>(0) else {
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
                if snap.cache_updated_epoch_sec.is_some() && snap.last_tps > 0.0 {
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

// ======================= 2B 配额解析与身份对齐校验 =======================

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
    for (k, v) in obj {
        let kl = k.to_ascii_lowercase().replace('_', "");
        if matches!(kl.as_str(), "hastoken" | "authenticated" | "isauthenticated" | "valid")
            && v.as_bool() == Some(false)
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

fn is_local_state_db_email_aligned(expected_email: &str) -> bool {
    let expected = expected_email.trim();
    if expected.is_empty() {
        return false;
    }
    crate::modules::antigravity_paths::legacy_state_db_path()
        .ok()
        .and_then(|p| crate::modules::db::read_state_db_user_email(&p))
        .is_some_and(|e| e.eq_ignore_ascii_case(expected))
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
            let Some(bucket_id) = b
                .get("bucketId")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let Some(frac) = b.get("remainingFraction").and_then(|v| v.as_f64()) else {
                continue;
            };
            let display_name = b
                .get("displayName")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let reset_time = b
                .get("resetTime")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let pct = crate::modules::quota::fraction_to_percentage(frac);
            incoming.push((bucket_id.to_string(), display_name, pct, reset_time));
        }
    }
    incoming
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct LiveUserTierInfo {
    subscription_tier: Option<String>,
    tier_id: Option<String>,
    has_paid_pro_lock: Option<bool>,
}

/// 从本机 2B `GetUserStatus` 响应提取最新套餐档位与模型 `Paid Pro` 锁态（零外部网络请求）
fn extract_live_user_tier_info(user_status: Option<&serde_json::Value>) -> LiveUserTierInfo {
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

    let has_paid_pro_lock = root
        .pointer("/cascadeModelConfigData/clientModelConfigs")
        .and_then(|v| v.as_array())
        .filter(|arr| !arr.is_empty())
        .map(|configs| {
            configs.iter().any(|cfg| {
                let disabled = cfg.get("disabled").and_then(|v| v.as_bool()) == Some(true);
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
                let explicit_tag_lock = disabled
                    && (tag_title == "paid pro"
                        || (tag_desc.contains("paid google ai pro")
                            && tag_desc.contains("not included")));
                if explicit_tag_lock {
                    return true;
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
                        return true;
                    }
                }
                false
            })
        });

    LiveUserTierInfo {
        subscription_tier,
        tier_id,
        has_paid_pro_lock,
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

/// 将本机 2B 最新返回的汇总桶与套餐态合并进账号配额：
/// - 清理官方已不再返回的僵尸汇总桶（如降级 Free 后残留的 `5h` 与 `3p-*`）；
/// - 若本次返回不含某模型组汇总桶，同步清理同组过期单模型缓存，防止兜底逻辑复活旧组数据；
/// - 同步覆写最新 `subscription_tier` / `tier_id` / `has_paid_pro_lock`。
fn merge_ls_summary_into_quota(
    prev_quota: Option<&crate::models::QuotaData>,
    incoming_buckets: Vec<(String, Option<String>, i32, String)>,
    live_tier: &LiveUserTierInfo,
) -> crate::models::QuotaData {
    let incoming_ids: HashSet<String> = incoming_buckets
        .iter()
        .map(|(id, _, _, _)| id.trim().to_ascii_lowercase())
        .collect();
    let incoming_has_5h = incoming_ids.iter().any(|id| is_five_hour_bucket_id(id));
    let incoming_has_gemini = incoming_ids.iter().any(|id| is_gemini_summary_bucket_id(id));
    let incoming_has_claude = incoming_ids.iter().any(|id| is_claude_summary_bucket_id(id));

    let mut next_quota = prev_quota.cloned().unwrap_or_default();
    next_quota.models.retain(|m| {
        let lower = m.name.trim().to_ascii_lowercase();
        if crate::modules::quota::is_summary_bucket(&lower) {
            return incoming_ids.contains(&lower);
        }
        if !incoming_has_claude
            && (lower.contains("claude")
                || lower.contains("sonnet")
                || lower.contains("opus")
                || lower.contains("gpt"))
        {
            return false;
        }
        if !incoming_has_gemini && lower.contains("gemini") && !lower.contains("image") {
            return false;
        }
        true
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

    next_quota.last_updated = chrono::Utc::now().timestamp();
    sync_model_caches_to_ls_summary(&mut next_quota);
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
    let live_tier = extract_live_user_tier_info(user_status);
    Some(merge_ls_summary_into_quota(None, incoming, &live_tier))
}

/// 通过 2B 本机 `daemon/hub_<port>.json` 直连探测当前官方客户端登录邮箱、显示名与初始配额（零 Google 云端请求）
pub async fn probe_local_live_account_snapshot() -> Option<LocalLiveAccountSnapshot> {
    let hub = tokio::task::spawn_blocking(discover_active_hub_daemon)
        .await
        .ok()
        .flatten()?;
    let bundle = fetch_hub_quota_summary_bundle(&hub).await?;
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

/// 切出当前热账号前通过 2B 主动抓取最后一次配额快照并落盘
pub async fn flush_current_hot_account_quota_before_switch() {
    let Some(cur) = crate::modules::get_current_account().ok().flatten() else {
        return;
    };
    let Some(hub) = tokio::task::spawn_blocking(discover_active_hub_daemon)
        .await
        .ok()
        .flatten()
    else {
        return;
    };
    let Some(bundle) = fetch_hub_quota_summary_bundle(&hub).await else {
        return;
    };
    let aligned = is_ls_quota_identity_aligned(&bundle, &cur.email)
        || (extract_single_aligned_ls_email(&bundle).is_none()
            && !bundle.get("authStatus").is_some_and(has_explicit_unauth_flag)
            && is_local_state_db_email_aligned(&cur.email));
    if !aligned {
        return;
    }
    let Some(items) = extract_quota_groups_array(bundle.get("quotaSummary")).cloned() else {
        return;
    };
    let user_status = bundle.get("userStatus").cloned();
    let acc_id = cur.id.clone();
    let _ = tokio::task::spawn_blocking(move || {
        apply_ls_summary_items_to_account(&acc_id, &items, user_status.as_ref());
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

fn sync_model_caches_to_ls_summary(quota: &mut crate::models::QuotaData) {
    let dq = crate::modules::quota::extract_display_quotas(quota);
    let min_opt = |a: Option<i32>, b: Option<i32>| match (a, b) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (x, y) => x.or(y),
    };
    let g_eff = min_opt(
        dq.gemini_weekly.as_ref().map(|m| m.percentage),
        dq.gemini_5h.as_ref().map(|m| m.percentage),
    );
    let c_eff = min_opt(
        dq.claude_weekly.as_ref().map(|m| m.percentage),
        dq.claude_5h.as_ref().map(|m| m.percentage),
    );

    for m in &mut quota.models {
        let lower = m.name.trim().to_ascii_lowercase();
        if crate::modules::quota::is_summary_bucket(&lower)
            || lower.contains("disabled")
            || lower.contains("sonar")
        {
            continue;
        }
        if lower.contains("gemini") && !lower.contains("image") {
            if let Some(eff) = g_eff {
                if m.percentage < eff {
                    m.percentage = eff;
                    m.reset_time.clear();
                }
            }
        } else if lower.contains("claude")
            || lower.contains("sonnet")
            || lower.contains("opus")
            || lower.contains("gpt")
        {
            if let Some(eff) = c_eff {
                if m.percentage < eff {
                    m.percentage = eff;
                    m.reset_time.clear();
                }
            }
        }
    }
}

fn apply_ls_summary_items_to_account(
    account_id: &str,
    items: &[serde_json::Value],
    user_status: Option<&serde_json::Value>,
) -> Option<(bool, crate::models::QuotaData)> {
    let target_acc = crate::modules::load_account(account_id).ok()?;
    let incoming_buckets = parse_ls_incoming_buckets(items);
    if incoming_buckets.is_empty() {
        return None;
    }

    let prev_quota = target_acc.quota.as_ref();
    let prev_snapshot = prev_quota.map(summary_buckets_snapshot).unwrap_or_default();
    let prev_tier = prev_quota.and_then(|q| q.subscription_tier.clone());
    let prev_tier_id = prev_quota.and_then(|q| q.tier_id.clone());
    let prev_lock = prev_quota.and_then(|q| q.has_paid_pro_lock);
    let prev_model_count = prev_quota.map(|q| q.models.len()).unwrap_or(0);

    let live_tier = extract_live_user_tier_info(user_status);
    let next_quota = merge_ls_summary_into_quota(prev_quota, incoming_buckets, &live_tier);
    let next_snapshot = summary_buckets_snapshot(&next_quota);

    let quota_changed = next_snapshot != prev_snapshot
        || next_quota.subscription_tier != prev_tier
        || next_quota.tier_id != prev_tier_id
        || next_quota.has_paid_pro_lock != prev_lock
        || next_quota.models.len() != prev_model_count;

    if quota_changed {
        let _ = crate::modules::update_account_quota(account_id, next_quota.clone());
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

    Some((quota_changed || label_auto_updated, next_quota))
}

fn is_quota_all_5h_full(quota: &crate::models::QuotaData) -> bool {
    let dq = crate::modules::quota::extract_display_quotas(quota);
    let g5 = dq.gemini_5h.as_ref().map(|m| m.percentage);
    let c5 = dq.claude_5h.as_ref().map(|m| m.percentage);
    (g5.is_some() || c5.is_some())
        && g5.is_none_or(|p| p >= 100)
        && c5.is_none_or(|p| p >= 100)
}

async fn maybe_trigger_auto_rotate_if_exhausted(
    current_id: &str,
    current_email: &str,
    quota: &crate::models::QuotaData,
) {
    if NATIVE_LOGIN_CAPTURE_ACTIVE.load(Ordering::SeqCst)
        || crate::modules::account::ANTIGRAVITY_SWITCH_GATE.available_permits() == 0
    {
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
        if st.tripped {
            return;
        }
        if st
            .last_attempt
            .is_some_and(|t| t.elapsed() < AUTO_ROTATE_COOLDOWN)
        {
            return;
        }
    }

    let current_id_owned = current_id.to_string();
    let candidate = tokio::task::spawn_blocking(move || {
        let accounts = crate::modules::list_accounts().ok()?;
        crate::modules::quota::select_best_auto_rotate_candidate(
            &accounts,
            &current_id_owned,
            exhausted_target,
            now_ts,
        )
    })
    .await
    .ok()
    .flatten();

    let Some(selection) = candidate else {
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
                "[AutoRotate] 当前账号 {} {} 组已归零 (mode={})，但满血池（Ultra/Pro/Pixel）暂无可用候选",
                current_email,
                exhausted_target.label(),
                mode
            ));
            crate::modules::telegram::notify_if_enabled(format!(
                "⚠️ 自动切号提醒：当前账号 {} {} 额度已归零（策略: {}），但满血池（Ultra/Pro/Pixel）中暂无对应组可用候选账号（已自动跳过 Edu/Free）。",
                current_email,
                exhausted_target.label(),
                mode
            ));
        }
        return;
    };

    if let Ok(mut st) = state_lock.lock() {
        st.last_attempt = Some(Instant::now());
        st.last_no_candidate_key = None;
    }

    let target_id = selection.account_id.clone();
    let target_email = selection.account_email.clone();
    let from_email = current_email.to_string();
    crate::modules::logger::log_info(&format!(
        "[AutoRotate] 检测到 {} {} 组余额归零 (mode={})，优选满血账号 {}（{}）",
        from_email,
        selection.target.label(),
        mode,
        target_email,
        selection.reason
    ));

    crate::service::spawn(async move {
        match crate::service::perform_switch_account_internal(
            target_id,
            crate::service::SwitchTriggerSource::AutoRotate,
        )
        .await
        {
            Ok(_) => {
                reset_auto_rotate_circuit_breaker();
                events::emit(AppEvent::AccountsChanged);
            }
            Err(err) => {
                crate::modules::logger::log_warn(&format!(
                    "[AutoRotate] 自动切号失败 ({} -> {}): {}",
                    from_email, target_email, err
                ));
                let tripped_now = AUTO_ROTATE_STATE
                    .get_or_init(|| Mutex::new(AutoRotateState::default()))
                    .lock()
                    .map(|mut st| {
                        st.consecutive_failures += 1;
                        if st.consecutive_failures >= 2 {
                            st.tripped = true;
                            true
                        } else {
                            false
                        }
                    })
                    .unwrap_or(false);
                if tripped_now {
                    crate::modules::telegram::notify_if_enabled(format!(
                        "🛑 自动切号已熔断：连续 2 次自动切号失败（最近错误：{}），已暂停自动切号防死循环，请人工处理或手动切号恢复。",
                        err
                    ));
                }
            }
        }
    });
}

async fn sync_hot_account_quota_via_hub(hub: &HubDaemonInfo, active_conv_fp: &str) -> bool {
    if crate::modules::account::ANTIGRAVITY_SWITCH_GATE.available_permits() == 0
        || NATIVE_LOGIN_CAPTURE_ACTIVE.load(Ordering::SeqCst)
    {
        return false;
    }

    let cur_acc = crate::modules::get_current_account().ok().flatten();
    let cur_email = cur_acc
        .as_ref()
        .map(|a| a.email.trim().to_string())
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

    let Some(bundle) = fetch_hub_quota_summary_bundle(hub).await else {
        if let Ok(mut guard) = LAST_QUOTA_UNALIGNED_ATTEMPT
            .get_or_init(|| Mutex::new(None))
            .lock()
        {
            *guard = Some(Instant::now());
        }
        return false;
    };

    let Some(acc) = cur_acc else {
        if let Some(ls_email) = extract_single_aligned_ls_email(&bundle) {
            set_verified_ls_email(&ls_email);
        }
        if let Ok(mut guard) = LAST_QUOTA_UNALIGNED_ATTEMPT
            .get_or_init(|| Mutex::new(None))
            .lock()
        {
            *guard = Some(Instant::now());
        }
        return true;
    };

    let direct_aligned = is_ls_quota_identity_aligned(&bundle, &cur_email);
    let single_ls_email = extract_single_aligned_ls_email(&bundle);
    let db_fallback_aligned = !direct_aligned
        && single_ls_email.is_none()
        && !bundle.get("authStatus").is_some_and(has_explicit_unauth_flag)
        && is_local_state_db_email_aligned(&cur_email);

    let (target_acc_id, target_email, aligned) = if direct_aligned || db_fallback_aligned {
        (acc.id.clone(), cur_email.clone(), true)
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
            (acc.id.clone(), cur_email.clone(), false)
        }
    } else {
        (acc.id.clone(), cur_email.clone(), false)
    };

    if !aligned {
        if let Ok(mut guard) = LAST_QUOTA_UNALIGNED_ATTEMPT
            .get_or_init(|| Mutex::new(None))
            .lock()
        {
            *guard = Some(Instant::now());
        }
        return true;
    }

    if let Ok(mut guard) = LAST_QUOTA_UNALIGNED_ATTEMPT
        .get_or_init(|| Mutex::new(None))
        .lock()
    {
        *guard = None;
    }

    set_verified_ls_email(&target_email);
    if let Some(items) = extract_quota_groups_array(bundle.get("quotaSummary")).cloned() {
        let user_status = bundle.get("userStatus").cloned();
        let acc_id = target_acc_id.clone();
        let synced = tokio::task::spawn_blocking(move || {
            apply_ls_summary_items_to_account(&acc_id, &items, user_status.as_ref())
        })
        .await
        .ok()
        .flatten();

        if let Some((changed, latest_q)) = synced {
            let all_5h_full = is_quota_all_5h_full(&latest_q);
            if let Ok(mut guard) = LAST_QUOTA_SYNC.get_or_init(|| Mutex::new(None)).lock() {
                *guard = Some((
                    Instant::now(),
                    target_email.clone(),
                    active_conv_fp.to_string(),
                    all_5h_full,
                ));
            }
            if changed {
                events::emit(AppEvent::AccountsChanged);
            }
            maybe_trigger_auto_rotate_if_exhausted(&target_acc_id, &target_email, &latest_q).await;
        }
    }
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
            set_runtime_state(false);
            let (short_name, label) =
                tokio::task::spawn_blocking(|| resolve_current_account_bar_display(false))
                    .await
                    .unwrap_or_else(|_| ("--".to_string(), String::new()));
            publish_floating_bar_snapshot_if_changed(FloatingBarSnapshot {
                compact_count: 0,
                context_pct_text: "0%".to_string(),
                cache_updated_epoch_sec: None,
                tps_text: "-- tok/s".to_string(),
                account_short_name: short_name,
                account_label: label,
            });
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

        // 1. 优先按用户最近发消息的顶层对话锁定（避免后台并行任务与子代理抢占顶栏），再回退 2B 与磁盘扫库
        let active_conv_id = match tokio::task::spawn_blocking(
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
                    None => {
                        tokio::task::spawn_blocking(find_most_recent_conversation_id_from_disk)
                            .await
                            .ok()
                            .flatten()
                    }
                },
                None => tokio::task::spawn_blocking(find_most_recent_conversation_id_from_disk)
                    .await
                    .ok()
                    .flatten(),
            },
        };

        let (conv_fp, conv_snap) = match active_conv_id {
            Some(cid) => tokio::task::spawn_blocking(move || read_conversation_snapshot_sync(&cid))
                .await
                .ok()
                .flatten()
                .unwrap_or_else(|| (String::new(), ConversationSnapshot::default())),
            None => (String::new(), ConversationSnapshot::default()),
        };

        // 2. 严格展示当前对话的压缩次数 / 上下文% / 缓存时间戳 / 当前对话速率与 Antigravity 当前登录账号
        let tps_text = if conv_snap.last_tps > 0.0 {
            format!("{:.1} tok/s", conv_snap.last_tps)
        } else {
            "-- tok/s".to_string()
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
        let (account_short_name, account_label) =
            tokio::task::spawn_blocking(|| resolve_current_account_bar_display(true))
                .await
                .unwrap_or_else(|_| ("--".to_string(), String::new()));

        publish_floating_bar_snapshot_if_changed(FloatingBarSnapshot {
            compact_count: conv_snap.compact_count,
            context_pct_text,
            cache_updated_epoch_sec: conv_snap.cache_updated_epoch_sec,
            tps_text,
            account_short_name,
            account_label,
        });

        // 3. 通过 2B 直连同步热账号双组实时配额与自动切号判定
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

        // 1. 正常完成响应（同时有 t1 与 t7，且存在 cached_in）：优先取 t7
        let mut usage_ok = Vec::new();
        usage_ok.extend_from_slice(&enc_var(2, 1200));
        usage_ok.extend_from_slice(&enc_var(5, 80_000));
        let mut meta_ok = Vec::new();
        meta_ok.extend_from_slice(&enc_len(1, &enc_ts(1_700_000_100)));
        meta_ok.extend_from_slice(&enc_len(7, &enc_ts(1_700_000_115)));
        meta_ok.extend_from_slice(&enc_len(9, &usage_ok));
        assert_eq!(parse_step15_cache_touch_sec(&meta_ok), Some(1_700_000_115));

        // 2. 仅有 t1（尚未写入 t7）且有输入 Token：回退取 t1
        let mut meta_t1 = Vec::new();
        meta_t1.extend_from_slice(&enc_len(1, &enc_ts(1_700_000_200)));
        meta_t1.extend_from_slice(&enc_len(9, &enc_var(2, 500)));
        assert_eq!(parse_step15_cache_touch_sec(&meta_t1), Some(1_700_000_200));

        // 3. 零输入/缓存 Token 的失败步骤：必须忽略返回 None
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
        // 后台持续跑任务的对话：last_modified_time 最新，但 last_user_input_time 更早
        conn.execute(
            "INSERT INTO conversation_summaries VALUES ('bg-task', '2026-12-03 01:19:15+00:00', '', 0, '2026-12-03 01:03:14+00:00')",
            [],
        )
        .unwrap();
        // 子代理对话：nesting_depth = 1，必须被过滤
        conn.execute(
            "INSERT INTO conversation_summaries VALUES ('sub-agent', '2026-12-03 01:20:00+00:00', 'fg-chat', 1, '2026-12-03 01:20:00+00:00')",
            [],
        )
        .unwrap();
        // 前台用户刚刚发消息的顶层对话：last_user_input_time 最新，应排第一
        conn.execute(
            "INSERT INTO conversation_summaries VALUES ('fg-chat', '2026-12-03 01:15:54+00:00', '', 0, '2026-12-03 01:15:54+00:00')",
            [],
        )
        .unwrap();

        let ids = query_latest_user_input_conversation_ids_from_conn(&conn);
        assert_eq!(ids, vec!["fg-chat".to_string(), "bg-task".to_string()]);
    }

    #[test]
    fn resolve_bar_account_display_prefers_live_antigravity_email() {
        let mut a1 = crate::models::Account::new(
            "acc-1".to_string(),
            "alpha12@gmail.com".to_string(),
            crate::models::TokenData::new("a".into(), "r".into(), 0, None, None, None),
        );
        a1.custom_label = Some("Pro".to_string());
        let mut a2 = crate::models::Account::new(
            "acc-2".to_string(),
            "beta99@gmail.com".to_string(),
            crate::models::TokenData::new("a".into(), "r".into(), 0, None, None, None),
        );
        a2.custom_label = Some("Pixel".to_string());
        let accounts = vec![a1, a2];

        // Antigravity 实时登录 beta99，即使本地 current_id 仍指 acc-1，也应优先展示 beta99 Pixel
        assert_eq!(
            resolve_bar_account_display_from_sources(
                Some("BETA99@gmail.com"),
                &accounts,
                Some("acc-1"),
            ),
            ("be**99".to_string(), "Pixel".to_string())
        );

        // Antigravity 登录了尚未导入本地列表的新号，直接展示缩写不串号
        assert_eq!(
            resolve_bar_account_display_from_sources(
                Some("fresh01@gmail.com"),
                &accounts,
                Some("acc-1"),
            ),
            ("fr**01".to_string(), String::new())
        );

        // 无实时登录邮箱时回退本地当前账号
        assert_eq!(
            resolve_bar_account_display_from_sources(None, &accounts, Some("acc-1")),
            ("al**12".to_string(), "Pro".to_string())
        );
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
        // 模拟账号此前处于 Pro 阶段，本地残留 4 个汇总桶与历史 claude 单模型缓存
        let mut prev = crate::models::QuotaData::new();
        prev.subscription_tier = Some("g1-pro-tier".to_string());
        prev.tier_id = Some("g1-pro-tier".to_string());
        prev.has_paid_pro_lock = Some(false);
        prev.add_model("gemini-weekly".into(), None, 80, "2026-12-01T00:00:00Z".into());
        prev.add_model("gemini-5h".into(), None, 50, "2026-12-01T00:00:00Z".into());
        prev.add_model("3p-weekly".into(), None, 60, "2026-12-01T00:00:00Z".into());
        prev.add_model("3p-5h".into(), None, 100, String::new());
        prev.add_model("claude-opus-5-5".into(), None, 90, String::new());

        // 账号降级为 Free（Starter Quota）后，官方 Usage 仅返回 gemini-weekly 1 个桶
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

        let live_tier = extract_live_user_tier_info(Some(&user_status));
        assert_eq!(live_tier.subscription_tier.as_deref(), Some("free-tier"));
        assert_eq!(live_tier.has_paid_pro_lock, Some(true));

        let merged = merge_ls_summary_into_quota(Some(&prev), incoming, &live_tier);
        let dq = crate::modules::quota::extract_display_quotas(&merged);
        assert!(dq.gemini_weekly.is_some());
        assert_eq!(dq.gemini_weekly.as_ref().unwrap().percentage, 100);
        // 历史僵尸 5h / Claude 汇总桶与 claude 单模型缓存必须全部清除
        assert!(dq.gemini_5h.is_none());
        assert!(dq.claude_weekly.is_none());
        assert!(dq.claude_5h.is_none());
        assert!(!crate::modules::quota::is_pro_quota(&merged));
        assert!(!crate::modules::quota::is_ultra_quota(&merged));

        // 原标签为 Pro/Pixel/Edu 时自动触发降级更新为 Free；已是 Free 或 None 不重复写入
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
        let info = extract_live_user_tier_info(Some(&user_status));
        assert_eq!(info.subscription_tier.as_deref(), Some("g1-pro-tier"));
        assert_eq!(info.has_paid_pro_lock, Some(false));
    }
}
